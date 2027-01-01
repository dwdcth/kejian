//! SiYuan notebook importer (`.sy` directory or exported ZIP guarded by [`crate::zip_safe`]).
//!
//! - Uses `kejian_notes::fdl_core::siyuan::markdown_text` for kramdown IAL / `#tag#` / embed SQL
//!   cleanup on Markdown content, paired with a full Lute AST JSON block-tree walker for `.sy`
//!   files.
//! - Converts block references `((block-id "anchor"))`, `NodeBlockRef`, and `block-ref`
//!   `NodeTextMark` nodes into `[[anchor]]` wiki-links.
//! - Preserves notebook/document hierarchy (`parent_note_id`) and document `ial` (`Properties`).
//! - Skips symlinks when walking directories, supports `dry_run` rollback and idempotent re-import.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::Utc;
use regex::Regex;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
    TransactionTrait,
};
use serde_json::Value;
use kejian_core::storage::Storage;
use kejian_core::{Id, KejianError, KejianResult};
use kejian_notes::entities::notes;
use kejian_notes::fs_sync::{ImportedNote, NoteFrontMatter, slugify};
use kejian_notes::image_store::{
    MAX_NOTE_ATTACHMENT_BYTES, MAX_NOTE_IMAGE_BYTES, detect_image_ext, sanitize_attachment_ext,
    save_note_attachment_with_name, save_note_image_with_name,
};
use kejian_notes::{NotesService, engine, fdl_core};
use uuid::Uuid;

use crate::contracts::{ImportKind, ImportOptions, ImportSummary};
use crate::util::deterministic_id;
use crate::zip_safe::{self, MAX_SINGLE_ENTRY_BYTES};

static SY_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\(\((?:(\d{14}-[a-z0-9]{7})(?:\s+(?:"([^"\n]*)"|'([^'\n]*)'))?|([A-Za-z0-9-]+)\s+(?:"([^"\n]*)"|'([^'\n]*)'))\)\)"#,
    )
    .unwrap()
});

struct RawSyDoc {
    rel_path: String,
    stem_path: String,
    doc_key: String,
    notebook_prefix: String,
    is_markdown: bool,
    title: String,
}

struct PreparedNote {
    imported: ImportedNote,
    format: &'static str, // "folder" | "markdown" | "docxml"
}

enum DocSegment {
    Markdown(String),
    InlineDbXml(String),
}

const MAX_IMPORT_ASSET_BYTES: usize = 24 * 1024 * 1024;

enum ImageRewrite {
    ImageUrl(String),
    DowngradedAttachment { url: String, display_name: String },
    Unchanged(String),
}

enum LocateAsset {
    Found(Vec<u8>),
    Missing,
    Rejected,
}

struct AssetImporter<'a> {
    org_id: Id,
    dry_run: bool,
    storage: Option<&'a Storage>,
    scan_root: Option<&'a Path>,
    assets_dirs: &'a [PathBuf],
    zip_assets: &'a BTreeMap<String, Vec<u8>>,
    zip_scoped_assets: &'a BTreeMap<(String, String), Vec<u8>>,
    imported_images: HashMap<(String, String), String>,
    imported_attachments: HashMap<(String, String), String>,
    seen_image_rels: HashSet<String>,
    seen_attachment_rels: HashSet<String>,
    warned: HashSet<String>,
    images_imported: i64,
    attachments_imported: i64,
}

impl<'a> AssetImporter<'a> {
    fn new(
        opts: &'a ImportOptions,
        scan_root: Option<&'a Path>,
        assets_dirs: &'a [PathBuf],
        zip_assets: &'a BTreeMap<String, Vec<u8>>,
        zip_scoped_assets: &'a BTreeMap<(String, String), Vec<u8>>,
    ) -> Self {
        Self {
            org_id: opts.organization_id,
            dry_run: opts.dry_run,
            storage: opts.storage.as_ref(),
            scan_root,
            assets_dirs,
            zip_assets,
            zip_scoped_assets,
            imported_images: HashMap::new(),
            imported_attachments: HashMap::new(),
            seen_image_rels: HashSet::new(),
            seen_attachment_rels: HashSet::new(),
            warned: HashSet::new(),
            images_imported: 0,
            attachments_imported: 0,
        }
    }

    fn warn_once(&mut self, warnings: &mut Vec<String>, msg: String) {
        if self.warned.insert(msg.clone()) {
            warnings.push(msg);
        }
    }

    fn locate_asset_bytes(
        &mut self,
        notebook_prefix: &str,
        norm_rel: &str,
        max_bytes: usize,
        warnings: &mut Vec<String>,
    ) -> LocateAsset {
        if !self.zip_assets.is_empty() || !self.zip_scoped_assets.is_empty() {
            let scoped = if !notebook_prefix.is_empty() {
                lookup_zip_scoped(self.zip_scoped_assets, notebook_prefix, norm_rel)
            } else {
                None
            };
            let picked = scoped.or_else(|| lookup_zip_global(self.zip_assets, norm_rel));
            return match picked {
                Some(b) if b.len() > max_bytes => {
                    self.warn_once(
                        warnings,
                        format!(
                            "跳过超限附件：assets/{norm_rel}（超过 {} MiB 上限）",
                            max_bytes / (1024 * 1024)
                        ),
                    );
                    LocateAsset::Rejected
                }
                Some(b) => LocateAsset::Found(b.clone()),
                None => LocateAsset::Missing,
            };
        }

        // 优先查当前笔记本专属 assets/ 目录（解决多笔记本同名附件冲突）
        let nb_dir = (!notebook_prefix.is_empty())
            .then(|| self.scan_root.map(|r| r.join(notebook_prefix)))
            .flatten();
        let mut preferred_match = None;
        let mut preferred_dir: Option<PathBuf> = None;
        if let Some(ref nb) = nb_dir {
            for dir in self.assets_dirs {
                if dir.parent() == Some(nb.as_path()) {
                    preferred_dir = Some(dir.clone());
                    match read_safe_asset_file(dir, norm_rel, max_bytes) {
                        Ok(Some(b)) => {
                            preferred_match = Some(b);
                            break;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.warn_once(
                                warnings,
                                format!("跳过不安全或超限附件：assets/{norm_rel}（{err}）"),
                            );
                            return LocateAsset::Rejected;
                        }
                    }
                }
            }
        }

        if let Some(b) = preferred_match {
            return LocateAsset::Found(b);
        }

        let mut located: Option<Vec<u8>> = None;
        let mut located_sha: Option<String> = None;
        for dir in self.assets_dirs {
            if preferred_dir.as_ref() == Some(dir) {
                continue;
            }
            match read_safe_asset_file(dir, norm_rel, max_bytes) {
                Ok(Some(b)) => {
                    let sha = fdl_core::hash::blob_sha(&b);
                    if let Some(ref first_sha) = located_sha {
                        if first_sha != &sha {
                            self.warn_once(
                                warnings,
                                format!(
                                    "存在同名但内容不同的本地附件：assets/{norm_rel}，已采用首个命中项"
                                ),
                            );
                        }
                    } else {
                        located_sha = Some(sha);
                        located = Some(b);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    self.warn_once(
                        warnings,
                        format!("跳过不安全或超限附件：assets/{norm_rel}（{err}）"),
                    );
                    return LocateAsset::Rejected;
                }
            }
        }
        match located {
            Some(b) => LocateAsset::Found(b),
            None => LocateAsset::Missing,
        }
    }

    fn save_attachment_bytes(
        &mut self,
        notebook_prefix: &str,
        norm_rel: &str,
        bytes: &[u8],
        warnings: &mut Vec<String>,
    ) -> Option<String> {
        let storage = self.storage?;
        if bytes.is_empty() {
            self.warn_once(warnings, format!("跳过空附件（0 字节）：assets/{norm_rel}"));
            return None;
        }
        if bytes.len() > MAX_NOTE_ATTACHMENT_BYTES {
            self.warn_once(
                warnings,
                format!(
                    "跳过超限附件：assets/{norm_rel}（超过 {} MiB 上限）",
                    MAX_NOTE_ATTACHMENT_BYTES / (1024 * 1024)
                ),
            );
            return None;
        }
        let ext = Path::new(norm_rel)
            .extension()
            .and_then(|e| e.to_str())
            .map(sanitize_attachment_ext)
            .unwrap_or_else(|| "bin".to_string());
        let content_sha = fdl_core::hash::blob_sha(bytes);
        let det_id = deterministic_id(
            self.org_id,
            "siyuan:attachment",
            &format!("{norm_rel}:{content_sha}"),
        );
        let filename = format!("siyuan-{}.{ext}", det_id.simple());
        let rel_storage = format!("{}/attachments/{filename}", self.org_id);
        let url = format!("/storage/local/{rel_storage}");
        let exists = storage.exists("local", &rel_storage);
        if !exists {
            if !self.dry_run
                && let Err(err) =
                    save_note_attachment_with_name(storage, self.org_id, &filename, bytes)
            {
                self.warn_once(
                    warnings,
                    format!("保存附件失败：assets/{norm_rel}（{err}）"),
                );
                return None;
            }
            if self.seen_attachment_rels.insert(rel_storage) {
                self.attachments_imported += 1;
            }
        }
        let cache_key = (notebook_prefix.to_string(), norm_rel.to_string());
        self.imported_attachments.insert(cache_key, url.clone());
        Some(url)
    }

    fn rewrite_image_or_attachment(
        &mut self,
        notebook_prefix: &str,
        raw_dest: &str,
        warnings: &mut Vec<String>,
    ) -> ImageRewrite {
        let Some(storage) = self.storage else {
            return ImageRewrite::Unchanged(raw_dest.to_string());
        };
        let Some(norm_rel) = normalize_asset_rel(raw_dest) else {
            return ImageRewrite::Unchanged(raw_dest.to_string());
        };
        let cache_key = (notebook_prefix.to_string(), norm_rel.clone());
        if let Some(url) = self.imported_images.get(&cache_key) {
            return ImageRewrite::ImageUrl(url.clone());
        }
        if let Some(url) = self.imported_attachments.get(&cache_key) {
            return ImageRewrite::DowngradedAttachment {
                url: url.clone(),
                display_name: friendly_asset_display_name(&norm_rel),
            };
        }

        let bytes = match self.locate_asset_bytes(
            notebook_prefix,
            &norm_rel,
            MAX_NOTE_ATTACHMENT_BYTES,
            warnings,
        ) {
            LocateAsset::Found(b) => b,
            LocateAsset::Missing => {
                self.warn_once(warnings, format!("未找到本地图片附件：assets/{norm_rel}"));
                return ImageRewrite::Unchanged(raw_dest.to_string());
            }
            LocateAsset::Rejected => {
                return ImageRewrite::Unchanged(raw_dest.to_string());
            }
        };

        if bytes.is_empty() {
            self.warn_once(warnings, format!("跳过空附件（0 字节）：assets/{norm_rel}"));
            return ImageRewrite::Unchanged(raw_dest.to_string());
        }

        if bytes.len() <= MAX_IMPORT_ASSET_BYTES
            && let Some(expected_ext) = expected_stored_ext(&bytes, &norm_rel)
        {
            let content_sha = fdl_core::hash::blob_sha(&bytes);
            let det_id = deterministic_id(
                self.org_id,
                "siyuan:asset",
                &format!("{norm_rel}:{content_sha}"),
            );
            let filename = format!("siyuan-{}.{expected_ext}", det_id.simple());
            let rel_storage = format!("{}/notes/{filename}", self.org_id);
            let url = format!("/storage/local/{rel_storage}");
            let exists = storage.exists("local", &rel_storage);
            if exists {
                self.imported_images.insert(cache_key, url.clone());
                return ImageRewrite::ImageUrl(url);
            }
            match prepare_image_for_store(&bytes, &norm_rel) {
                Ok((actual_ext, stored_bytes)) => {
                    debug_assert_eq!(actual_ext, expected_ext);
                    if !self.dry_run
                        && let Err(err) = save_note_image_with_name(
                            storage,
                            self.org_id,
                            &filename,
                            &stored_bytes,
                        )
                    {
                        self.warn_once(
                            warnings,
                            format!("保存图片附件失败：assets/{norm_rel}（{err}）"),
                        );
                        return ImageRewrite::Unchanged(raw_dest.to_string());
                    }
                    if self.seen_image_rels.insert(rel_storage) {
                        self.images_imported += 1;
                    }
                    self.imported_images.insert(cache_key, url.clone());
                    return ImageRewrite::ImageUrl(url);
                }
                Err(None) | Err(Some(_)) => {
                    // 无法按位图解析/转码的非空文件，降级为通用附件原样保存
                }
            }
        }

        if let Some(url) = self.save_attachment_bytes(notebook_prefix, &norm_rel, &bytes, warnings)
        {
            ImageRewrite::DowngradedAttachment {
                url,
                display_name: friendly_asset_display_name(&norm_rel),
            }
        } else {
            ImageRewrite::Unchanged(raw_dest.to_string())
        }
    }

    fn rewrite_attachment_dest(
        &mut self,
        notebook_prefix: &str,
        raw_dest: &str,
        warnings: &mut Vec<String>,
    ) -> String {
        if self.storage.is_none() {
            return raw_dest.to_string();
        }
        let Some(norm_rel) = normalize_asset_rel(raw_dest) else {
            return raw_dest.to_string();
        };
        let cache_key = (notebook_prefix.to_string(), norm_rel.clone());
        if let Some(url) = self.imported_attachments.get(&cache_key) {
            return url.clone();
        }
        let bytes = match self.locate_asset_bytes(
            notebook_prefix,
            &norm_rel,
            MAX_NOTE_ATTACHMENT_BYTES,
            warnings,
        ) {
            LocateAsset::Found(b) => b,
            LocateAsset::Missing => {
                self.warn_once(warnings, format!("未找到本地附件：assets/{norm_rel}"));
                return raw_dest.to_string();
            }
            LocateAsset::Rejected => {
                return raw_dest.to_string();
            }
        };
        self.save_attachment_bytes(notebook_prefix, &norm_rel, &bytes, warnings)
            .unwrap_or_else(|| raw_dest.to_string())
    }
}

fn friendly_asset_display_name(norm_rel: &str) -> String {
    let base = norm_rel.rsplit_once('/').map_or(norm_rel, |(_, f)| f);
    let cleaned = match base.rsplit_once('.') {
        Some((stem, ext))
            if !ext.is_empty()
                && ext.len() <= 16
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            if stem.len() > 23
                && stem.is_char_boundary(stem.len() - 23)
                && stem.as_bytes()[stem.len() - 23] == b'-'
                && is_siyuan_id(&stem[stem.len() - 22..])
            {
                format!("{}.{ext}", &stem[..stem.len() - 23])
            } else {
                base.to_string()
            }
        }
        _ => base.to_string(),
    };
    let out: String = cleaned
        .chars()
        .map(|c| match c {
            '[' => '(',
            ']' => ')',
            '\r' | '\n' => ' ',
            _ => c,
        })
        .collect();
    if out.trim().is_empty() {
        "附件".to_string()
    } else {
        out
    }
}

fn attachment_label_from_alt(alt: &str, display_name: &str) -> String {
    let trimmed = alt.trim();
    if !trimmed.is_empty()
        && !matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "image" | "image.png" | "image.jpg" | "image.jpeg" | "image.webp" | "image.gif"
        )
    {
        trimmed
            .chars()
            .map(|c| match c {
                '[' => '(',
                ']' => ')',
                '\r' | '\n' => ' ',
                _ => c,
            })
            .collect()
    } else {
        display_name.to_string()
    }
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_IMPORT_ASSET_BYTES {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    let mut head_len = trimmed.len().min(16 * 1024);
    while head_len > 0 && !trimmed.is_char_boundary(head_len) {
        head_len -= 1;
    }
    let head = trimmed[..head_len].to_ascii_lowercase();
    (head.starts_with("<svg")
        || head.starts_with("<?xml")
        || head.starts_with("<!--")
        || head.starts_with("<!doctype svg"))
        && head.contains("<svg")
}

fn looks_like_svg_or_svgz(bytes: &[u8], norm_rel: &str) -> bool {
    if looks_like_svg(bytes) {
        return true;
    }
    let lower = norm_rel.to_ascii_lowercase();
    bytes.starts_with(&[0x1f, 0x8b]) && (lower.ends_with(".svg") || lower.ends_with(".svgz"))
}

fn looks_like_avif_or_avis(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let box_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let box_end = if box_len >= 12 {
        box_len.min(bytes.len()).min(256)
    } else {
        bytes.len().min(256)
    };
    let is_brand = |b: &[u8]| matches!(b, b"avif" | b"avis" | b"mif1" | b"msf1");
    if is_brand(&bytes[8..12]) {
        return true;
    }
    let mut off = 16;
    while off + 4 <= box_end {
        if is_brand(&bytes[off..off + 4]) {
            return true;
        }
        off += 4;
    }
    false
}

fn is_other_supported_raster(bytes: &[u8]) -> bool {
    matches!(
        image::guess_format(bytes),
        Ok(image::ImageFormat::Bmp | image::ImageFormat::Ico | image::ImageFormat::Tiff)
    )
}

fn expected_stored_ext(raw_bytes: &[u8], norm_rel: &str) -> Option<&'static str> {
    if let Some((ext, _)) = detect_image_ext(raw_bytes) {
        return Some(if raw_bytes.len() <= MAX_NOTE_IMAGE_BYTES {
            ext
        } else {
            "png"
        });
    }
    if looks_like_svg_or_svgz(raw_bytes, norm_rel)
        || looks_like_avif_or_avis(raw_bytes)
        || is_other_supported_raster(raw_bytes)
    {
        return Some("png");
    }
    None
}

fn pixel_buf_to_rgba(pixels: &zenavif::PixelBuf) -> Result<image::DynamicImage, String> {
    let w = pixels.width();
    let h = pixels.height();
    if w == 0 || h == 0 || w > 8192 || h > 8192 || u64::from(w) * u64::from(h) > 33_554_432 {
        return Err(format!("AVIF/AVIS 尺寸越界：{w}×{h}"));
    }
    let layout = pixels.format().layout();
    let bpp = layout.bytes_per_pixel();
    let has_alpha = layout.order().has_alpha_slot();
    let view = pixels.as_view();
    let row_need = (w as usize).saturating_mul(bpp);
    let mut rgba = Vec::with_capacity((w as usize).saturating_mul(h as usize).saturating_mul(4));
    for y in 0..h {
        let row = view.row(y);
        if row.len() < row_need {
            return Err("AVIF/AVIS 行缓冲长度不足".into());
        }
        for x in 0..w as usize {
            let off = x * bpp;
            let px = match (bpp, has_alpha) {
                (1, _) => {
                    let g = row[off];
                    [g, g, g, 255]
                }
                (2, true) => {
                    let g = row[off];
                    [g, g, g, row[off + 1]]
                }
                (2, false) => {
                    let g = (u16::from_ne_bytes([row[off], row[off + 1]]) >> 8) as u8;
                    [g, g, g, 255]
                }
                (3, _) => [row[off], row[off + 1], row[off + 2], 255],
                (4, true) => [row[off], row[off + 1], row[off + 2], row[off + 3]],
                (4, false) => {
                    let g = (u16::from_ne_bytes([row[off], row[off + 1]]) >> 8) as u8;
                    let a = (u16::from_ne_bytes([row[off + 2], row[off + 3]]) >> 8) as u8;
                    [g, g, g, a]
                }
                (6, _) => [
                    (u16::from_ne_bytes([row[off], row[off + 1]]) >> 8) as u8,
                    (u16::from_ne_bytes([row[off + 2], row[off + 3]]) >> 8) as u8,
                    (u16::from_ne_bytes([row[off + 4], row[off + 5]]) >> 8) as u8,
                    255,
                ],
                (8, _) => [
                    (u16::from_ne_bytes([row[off], row[off + 1]]) >> 8) as u8,
                    (u16::from_ne_bytes([row[off + 2], row[off + 3]]) >> 8) as u8,
                    (u16::from_ne_bytes([row[off + 4], row[off + 5]]) >> 8) as u8,
                    (u16::from_ne_bytes([row[off + 6], row[off + 7]]) >> 8) as u8,
                ],
                _ => return Err(format!("不支持的 AVIF/AVIS 像素布局（{bpp} bpp）")),
            };
            rgba.extend_from_slice(&px);
        }
    }
    let img = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| "构建 RGBA 缓冲失败".to_string())?;
    Ok(image::DynamicImage::ImageRgba8(img))
}

fn decode_avif_or_avis(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    let cfg = zenavif::DecoderConfig::new()
        .threads(1)
        .prefer_8bit(true)
        .frame_size_limit(33_554_432);
    match zenavif::decode_with(bytes, &cfg, &zenavif::Unstoppable) {
        Ok(buf) => pixel_buf_to_rgba(&buf),
        Err(first_err) => {
            let mut anim = zenavif::AnimationDecoder::new(bytes, &cfg)
                .map_err(|e| format!("{first_err}；动图回退失败：{e}"))?;
            let frame = anim
                .next_frame(&zenavif::Unstoppable)
                .map_err(|e| format!("动图首帧解码失败：{e}"))?
                .ok_or_else(|| "AVIS/AVIF 序列无可用帧".to_string())?;
            pixel_buf_to_rgba(&frame.pixels)
        }
    }
}

fn decode_raster_bounded(
    bytes: &[u8],
    fmt: image::ImageFormat,
) -> Result<image::DynamicImage, String> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), fmt);
    reader.limits(limits);
    reader.decode().map_err(|e| format!("图片解码失败：{e}"))
}

fn encode_dynamic_to_png_bounded(img: image::DynamicImage) -> Result<Vec<u8>, String> {
    for max_dim in [4096_u32, 2560, 1920, 1280] {
        let scaled = if img.width() > max_dim || img.height() > max_dim {
            img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
        } else {
            img.clone()
        };
        let mut out = Vec::new();
        scaled
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .map_err(|e| format!("PNG 编码失败：{e}"))?;
        if out.len() <= MAX_NOTE_IMAGE_BYTES {
            return Ok(out);
        }
    }
    Err(format!(
        "转码后仍超过 {} MiB 上限",
        MAX_NOTE_IMAGE_BYTES / (1024 * 1024)
    ))
}

fn prepare_image_for_store(
    raw_bytes: &[u8],
    norm_rel: &str,
) -> Result<(&'static str, Vec<u8>), Option<String>> {
    if let Some((ext, _)) = detect_image_ext(raw_bytes) {
        if raw_bytes.len() <= MAX_NOTE_IMAGE_BYTES {
            return Ok((ext, raw_bytes.to_vec()));
        }
        let fmt = match ext {
            "png" => image::ImageFormat::Png,
            "jpg" => image::ImageFormat::Jpeg,
            "gif" => image::ImageFormat::Gif,
            "webp" => image::ImageFormat::WebP,
            _ => return Err(Some(format!("不支持的大图格式：{ext}"))),
        };
        return decode_raster_bounded(raw_bytes, fmt)
            .and_then(encode_dynamic_to_png_bounded)
            .map(|b| ("png", b))
            .map_err(Some);
    }
    if looks_like_svg_or_svgz(raw_bytes, norm_rel) {
        if let Ok(b) = kejian_notes::rasterize_svg_bytes_to_png(raw_bytes, 1600.0, 1600.0, 2.0)
            && b.len() <= MAX_NOTE_IMAGE_BYTES
        {
            return Ok(("png", b));
        }
        return match kejian_notes::rasterize_svg_bytes_to_png(raw_bytes, 1280.0, 1280.0, 1.0) {
            Ok(b) if b.len() <= MAX_NOTE_IMAGE_BYTES => Ok(("png", b)),
            Ok(_) => Err(Some(format!(
                "SVG 光栅化后仍超过 {} MiB 上限",
                MAX_NOTE_IMAGE_BYTES / (1024 * 1024)
            ))),
            Err(err) => Err(Some(err)),
        };
    }
    if looks_like_avif_or_avis(raw_bytes) {
        return decode_avif_or_avis(raw_bytes)
            .and_then(encode_dynamic_to_png_bounded)
            .map(|b| ("png", b))
            .map_err(Some);
    }
    if let Ok(fmt) = image::guess_format(raw_bytes)
        && matches!(
            fmt,
            image::ImageFormat::Bmp | image::ImageFormat::Ico | image::ImageFormat::Tiff
        )
    {
        return decode_raster_bounded(raw_bytes, fmt)
            .and_then(encode_dynamic_to_png_bounded)
            .map(|b| ("png", b))
            .map_err(Some);
    }
    Err(None)
}

struct SyRenderCtx<'a, 'b> {
    av_map: &'a BTreeMap<String, Value>,
    id_titles: &'a HashMap<String, String>,
    assets: &'a mut AssetImporter<'b>,
    notebook_prefix: &'a str,
    used_av_ids: &'a mut HashSet<String>,
}

/// Import a SiYuan export ZIP or standalone Attribute View JSON supplied as raw bytes.
pub async fn import_bytes(
    db: &DatabaseConnection,
    bytes: &[u8],
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    if bytes.is_empty() {
        return Err(KejianError::BadRequest("SiYuan ZIP 数据为空".into()));
    }
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &bytes[idx..]);
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut zip_assets: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut zip_scoped_assets: BTreeMap<(String, String), Vec<u8>> = BTreeMap::new();
    let mut zip_conflict_warnings: Vec<String> = Vec::new();
    if trimmed.starts_with(b"{")
        && let Ok(val) = serde_json::from_slice::<Value>(bytes)
        && crate::siyuan_av::is_av_json(&val)
    {
        let key = val["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("av");
        files.insert(format!("{key}.json"), bytes.to_vec());
    } else {
        let entries = zip_safe::read_zip_entries(bytes)?;
        for entry in entries {
            if let Some((prefix, asset_rel)) = extract_zip_asset_scoped(&entry.name) {
                if let Some(existing) = zip_assets.get(&asset_rel) {
                    if existing != &entry.bytes {
                        let msg = format!(
                            "ZIP 内存在同名但内容不同的附件：assets/{asset_rel}，已采用首个命中项"
                        );
                        if !zip_conflict_warnings.contains(&msg) {
                            zip_conflict_warnings.push(msg);
                        }
                    }
                } else {
                    zip_assets.insert(asset_rel.clone(), entry.bytes.clone());
                }
                zip_scoped_assets
                    .entry((prefix, asset_rel))
                    .or_insert(entry.bytes);
                continue;
            }
            if is_zip_noise_entry(&entry.name) {
                continue;
            }
            files.insert(entry.name, entry.bytes);
        }
    }
    let mut summary = ImportSummary::new(ImportKind::Siyuan, opts.dry_run);
    summary.warnings.extend(zip_conflict_warnings);
    let mut assets = AssetImporter::new(opts, None, &[], &zip_assets, &zip_scoped_assets);
    let prepared = build_notes_from_files(files, opts.organization_id, &mut assets, &mut summary);
    summary.images_imported = assets.images_imported;
    summary.attachments_imported = assets.attachments_imported;
    persist_notes(db, prepared, opts, &mut summary).await?;
    Ok(summary)
}

/// Import a SiYuan workspace, `data` directory, notebook directory, `.sy.zip`, `.sy`, `.md`, or standalone `av/*.json` file from disk.
pub async fn import_path(
    db: &DatabaseConnection,
    path: &Path,
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    if path.is_symlink() {
        return Err(KejianError::BadRequest("SiYuan 导入路径禁止符号链接".into()));
    }
    if path.is_file() {
        let bytes = read_bounded_file(path, MAX_SINGLE_ENTRY_BYTES)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(ext.as_deref(), Some("sy" | "md" | "json")) {
            let mut summary = ImportSummary::new(ImportKind::Siyuan, opts.dry_run);
            let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            let mut assets_dirs: Vec<PathBuf> = Vec::new();
            let key = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "note.md".to_string());
            if ext.as_deref() == Some("json") {
                let val = serde_json::from_slice::<Value>(&bytes).map_err(|e| {
                    KejianError::BadRequest(format!("解析思源数据库 JSON 失败：{e}"))
                })?;
                if !crate::siyuan_av::is_av_json(&val) {
                    return Err(KejianError::BadRequest(
                        "JSON 文件不是合法的思源数据库（缺少 keyValues 数组）".into(),
                    ));
                }
            }
            files.insert(key, bytes);
            if matches!(ext.as_deref(), Some("sy" | "md")) {
                // 单篇 .sy/.md 导入时，向上最多 3 层探测同库 assets/（仅 .sy 额外探测 storage/av）
                let mut cur = path.parent();
                for _ in 0..3 {
                    let Some(dir) = cur else { break };
                    if ext.as_deref() == Some("sy") {
                        let av_dir = dir.join("storage").join("av");
                        if is_real_dir(&av_dir) {
                            read_av_dir(&av_dir, "storage/av", &mut files, &mut summary);
                        }
                    }
                    let adir = dir.join("assets");
                    if is_real_dir(&adir) && !assets_dirs.contains(&adir) {
                        assets_dirs.push(adir);
                    }
                    cur = dir.parent();
                }
            }
            let empty_zip_assets = BTreeMap::new();
            let empty_zip_scoped = BTreeMap::new();
            let mut assets = AssetImporter::new(
                opts,
                path.parent(),
                &assets_dirs,
                &empty_zip_assets,
                &empty_zip_scoped,
            );
            let prepared =
                build_notes_from_files(files, opts.organization_id, &mut assets, &mut summary);
            summary.images_imported = assets.images_imported;
            summary.attachments_imported = assets.attachments_imported;
            persist_notes(db, prepared, opts, &mut summary).await?;
            return Ok(summary);
        }
        return import_bytes(db, &bytes, opts).await;
    }
    if !path.is_dir() {
        return Err(KejianError::BadRequest(format!(
            "SiYuan 路径不存在或不是目录：{}",
            path.display()
        )));
    }

    let scan_root = resolve_siyuan_dir_root(path);
    let mut summary = ImportSummary::new(ImportKind::Siyuan, opts.dry_run);
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut assets_dirs: Vec<PathBuf> = Vec::new();
    let root_assets = scan_root.join("assets");
    if is_real_dir(&root_assets) {
        assets_dirs.push(root_assets);
    }
    // 用户直接选中单个笔记本目录 data/<box> 时，仅当父目录确为 data/ 或含 storage/av 时探测同级资源
    if is_real_file(&scan_root.join(".siyuan").join("conf.json"))
        && let Some(parent) = scan_root.parent()
        && (parent.file_name().is_some_and(|n| n == "data")
            || is_real_dir(&parent.join("storage").join("av")))
    {
        let sibling_av = parent.join("storage").join("av");
        if is_real_dir(&sibling_av) {
            read_av_dir(&sibling_av, "storage/av", &mut files, &mut summary);
        }
        let sibling_assets = parent.join("assets");
        if is_real_dir(&sibling_assets) && !assets_dirs.contains(&sibling_assets) {
            assets_dirs.push(sibling_assets);
        }
    }

    walk_siyuan_dir(
        &scan_root,
        &scan_root,
        &mut files,
        &mut assets_dirs,
        &mut summary,
    )?;
    let empty_zip_assets = BTreeMap::new();
    let empty_zip_scoped = BTreeMap::new();
    let mut assets = AssetImporter::new(
        opts,
        Some(&scan_root),
        &assets_dirs,
        &empty_zip_assets,
        &empty_zip_scoped,
    );
    let prepared = build_notes_from_files(files, opts.organization_id, &mut assets, &mut summary);
    summary.images_imported = assets.images_imported;
    summary.attachments_imported = assets.attachments_imported;
    persist_notes(db, prepared, opts, &mut summary).await?;
    Ok(summary)
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_file())
}

fn dir_has_notebook_child(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_type()
            .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
            && is_real_file(&entry.path().join(".siyuan").join("conf.json"))
    })
}

fn resolve_siyuan_dir_root(path: &Path) -> PathBuf {
    if !is_real_file(&path.join(".siyuan").join("conf.json")) && !dir_has_notebook_child(path) {
        let data_dir = path.join("data");
        if is_real_dir(&data_dir)
            && (dir_has_notebook_child(&data_dir)
                || is_real_dir(&data_dir.join("storage").join("av")))
        {
            return data_dir;
        }
    }
    path.to_path_buf()
}

fn is_siyuan_top_noise_dir(name: &str) -> bool {
    matches!(
        name,
        "plugins"
            | "widgets"
            | "templates"
            | "snippets"
            | "public"
            | "emojis"
            | "repo"
            | "conf"
            | "sync"
            | "workspace"
    )
}

fn is_zip_noise_entry(name: &str) -> bool {
    let rel = name.strip_prefix("data/").unwrap_or(name);
    let top = rel.split('/').next().unwrap_or("");
    is_siyuan_top_noise_dir(top) || matches!(top, "history" | "temp")
}

fn extract_zip_asset_scoped(name: &str) -> Option<(String, String)> {
    let segs: Vec<&str> = name.split('/').collect();
    let idx = segs.iter().position(|seg| seg.eq_ignore_ascii_case("assets"))?;
    let prefix = segs[..idx].join("/");
    let rest = segs[idx + 1..].join("/");
    let norm_rel = normalize_asset_rel_path(&rest)?;
    Some((prefix, norm_rel))
}

fn contains_siyuan_id(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 22 {
        return false;
    }
    (0..=b.len() - 22).any(|i| {
        let w = &b[i..i + 22];
        w[14] == b'-'
            && w[..14].iter().all(u8::is_ascii_digit)
            && w[15..]
                .iter()
                .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
    })
}

fn starts_with_ignore_ascii_case(hay: &str, needle: &str) -> bool {
    let mut h = hay.chars();
    for nc in needle.chars() {
        match h.next() {
            Some(hc) if hc.eq_ignore_ascii_case(&nc) => {}
            _ => return false,
        }
    }
    true
}

fn lookup_zip_scoped<'a>(
    map: &'a BTreeMap<(String, String), Vec<u8>>,
    prefix: &str,
    norm_rel: &str,
) -> Option<&'a Vec<u8>> {
    if let Some(v) = map.get(&(prefix.to_string(), norm_rel.to_string())) {
        return Some(v);
    }
    if let Some((_, v)) = map
        .iter()
        .find(|((p, r), _)| p == prefix && r.eq_ignore_ascii_case(norm_rel))
    {
        return Some(v);
    }
    if contains_siyuan_id(norm_rel) {
        let matches: Vec<&Vec<u8>> = map
            .iter()
            .filter(|((p, r), _)| p == prefix && starts_with_ignore_ascii_case(r, norm_rel))
            .map(|(_, v)| v)
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }
    None
}

fn lookup_zip_global<'a>(
    map: &'a BTreeMap<String, Vec<u8>>,
    norm_rel: &str,
) -> Option<&'a Vec<u8>> {
    if let Some(v) = map.get(norm_rel) {
        return Some(v);
    }
    if let Some((_, v)) = map.iter().find(|(r, _)| r.eq_ignore_ascii_case(norm_rel)) {
        return Some(v);
    }
    if contains_siyuan_id(norm_rel) {
        let matches: Vec<&Vec<u8>> = map
            .iter()
            .filter(|(r, _)| starts_with_ignore_ascii_case(r, norm_rel))
            .map(|(_, v)| v)
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }
    None
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_asset_rel_path(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.contains('\0')
            || seg.contains(':')
        {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn normalize_asset_rel(raw_dest: &str) -> Option<String> {
    let mut s = raw_dest.trim();
    if s.starts_with('<') && s.ends_with('>') && s.len() >= 2 {
        s = s[1..s.len() - 1].trim();
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("mailto:")
        || lower.starts_with("siyuan://")
        || lower.starts_with("/storage/local/")
    {
        return None;
    }
    let s = s.split('#').next().unwrap_or(s);
    let s = s.split('?').next().unwrap_or(s);
    let replaced = s.replace('\\', "/");
    let mut p = replaced.as_str();
    loop {
        if let Some(rest) = p.strip_prefix("./") {
            p = rest;
        } else if let Some(rest) = p.strip_prefix('/') {
            p = rest;
        } else {
            break;
        }
    }
    if p.len() < 7 || !p.is_char_boundary(7) || !p[..7].eq_ignore_ascii_case("assets/") {
        return None;
    }
    let rest = &p[7..];
    let decoded = percent_decode_utf8(rest);
    normalize_asset_rel_path(&decoded)
}

fn read_safe_asset_file(
    assets_dir: &Path,
    norm_rel: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    if !is_real_dir(assets_dir) {
        return Ok(None);
    }
    let segs: Vec<&str> = norm_rel.split('/').collect();
    let mut cur = assets_dir.to_path_buf();
    let mut last_meta = None;
    for (idx, seg) in segs.iter().enumerate() {
        let is_last = idx + 1 == segs.len();
        let exact = cur.join(seg);
        let (next_path, meta) = match std::fs::symlink_metadata(&exact) {
            Ok(m) => (exact, m),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Ok(rd) = std::fs::read_dir(&cur) else {
                    return Ok(None);
                };
                let mut entries: Vec<_> = rd.flatten().collect();
                entries.sort_by_key(|e| e.file_name());
                let mut found = None;
                for entry in &entries {
                    if !entry.file_name().to_string_lossy().eq_ignore_ascii_case(seg) {
                        continue;
                    }
                    let Ok(m) = entry.file_type() else { continue };
                    if m.is_symlink() {
                        continue;
                    }
                    let p = entry.path();
                    if let Ok(sm) = std::fs::symlink_metadata(&p) {
                        found = Some((p, sm));
                        break;
                    }
                }
                if found.is_none() && is_last && contains_siyuan_id(seg) {
                    let mut prefix_matches = Vec::new();
                    for entry in &entries {
                        let fname = entry.file_name().to_string_lossy().into_owned();
                        if !starts_with_ignore_ascii_case(&fname, seg) {
                            continue;
                        }
                        let Ok(m) = entry.file_type() else { continue };
                        if m.is_symlink() || !m.is_file() {
                            continue;
                        }
                        let p = entry.path();
                        if let Ok(sm) = std::fs::symlink_metadata(&p) {
                            prefix_matches.push((p, sm));
                        }
                    }
                    if prefix_matches.len() == 1 {
                        found = prefix_matches.pop();
                    }
                }
                match found {
                    Some(pair) => pair,
                    None => return Ok(None),
                }
            }
            Err(err) => return Err(format!("读取文件信息失败：{err}")),
        };
        if meta.file_type().is_symlink() {
            return Err("禁止符号链接".into());
        }
        cur = next_path;
        last_meta = Some(meta);
    }
    if !last_meta.is_some_and(|m| m.file_type().is_file()) {
        return Ok(None);
    }
    let file = std::fs::File::open(&cur).map_err(|e| format!("打开文件失败：{e}"))?;
    let mut buf = Vec::new();
    let limit = max_bytes as u64;
    file.take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取文件失败：{e}"))?;
    if buf.len() as u64 > limit {
        return Err(format!("超过 {} MiB 上限", max_bytes / (1024 * 1024)));
    }
    Ok(Some(buf))
}

fn rewrite_base_attachments(
    base: &mut fdl_core::table::Base,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
) {
    for table in &mut base.tables {
        let field_ids: Vec<fdl_core::table::FieldId> =
            table.fields.iter().map(|f| f.id).collect();
        for rec in &mut table.records {
            for fid in &field_ids {
                if let Some(fdl_core::table::Value::Files(files)) = rec.cells.get_mut(fid) {
                    for att in files.iter_mut() {
                        att.path = match assets.rewrite_image_or_attachment(
                            notebook_prefix,
                            &att.path,
                            warnings,
                        ) {
                            ImageRewrite::ImageUrl(u)
                            | ImageRewrite::DowngradedAttachment { url: u, .. }
                            | ImageRewrite::Unchanged(u) => u,
                        };
                    }
                }
            }
        }
    }
}

fn read_bounded_file(path: &Path, limit: u64) -> KejianResult<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(KejianError::BadRequest(format!(
            "文件 {} 超过大小上限（{limit} 字节）",
            path.display()
        )));
    }
    Ok(buf)
}

fn read_av_dir(
    av_dir: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, Vec<u8>>,
    summary: &mut ImportSummary,
) {
    let Ok(entries) = std::fs::read_dir(av_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            summary
                .warnings
                .push(format!("已跳过符号链接：{}", entry.path().display()));
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().ends_with(".json") {
            continue;
        }
        let rel = format!("{prefix}/{name}");
        if files.contains_key(&rel) {
            continue;
        }
        match read_bounded_file(&entry.path(), MAX_SINGLE_ENTRY_BYTES) {
            Ok(bytes) => {
                files.insert(rel, bytes);
            }
            Err(err) => summary.warnings.push(format!("跳过数据库文件 {rel}：{err}")),
        }
    }
}

fn walk_siyuan_dir(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
    assets_dirs: &mut Vec<PathBuf>,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let rd = std::fs::read_dir(dir)
        .map_err(|e| KejianError::BadRequest(format!("读取目录 {} 失败：{e}", dir.display())))?;
    let mut entries = Vec::new();
    for entry in rd {
        entries.push(entry?);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            summary
                .warnings
                .push(format!("已跳过符号链接：{}", entry.path().display()));
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");

        if ft.is_dir() {
            if name == "storage" {
                let av_dir = path.join("av");
                if let Ok(meta) = std::fs::symlink_metadata(&av_dir)
                    && !meta.file_type().is_symlink()
                    && meta.file_type().is_dir()
                {
                    read_av_dir(&av_dir, &format!("{rel}/av"), files, summary);
                }
                continue;
            }
            if name.eq_ignore_ascii_case("assets") {
                if !assets_dirs.contains(&path) {
                    assets_dirs.push(path);
                }
                continue;
            }
            if name == "history" || name == "temp" {
                continue;
            }
            if dir == root && is_siyuan_top_noise_dir(&name) {
                continue;
            }
            if name == ".siyuan" {
                let conf = path.join("conf.json");
                if let Ok(meta) = std::fs::symlink_metadata(&conf)
                    && !meta.file_type().is_symlink()
                    && meta.file_type().is_file()
                    && let Ok(bytes) = read_bounded_file(&conf, MAX_SINGLE_ENTRY_BYTES)
                {
                    files.insert(format!("{rel}/conf.json"), bytes);
                }
                continue;
            }
            if name.starts_with('.') {
                continue;
            }
            walk_siyuan_dir(root, &path, files, assets_dirs, summary)?;
            continue;
        }

        if !ft.is_file() {
            continue;
        }

        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".sy") || lower.ends_with(".md") || lower.ends_with(".json") {
            match read_bounded_file(&path, MAX_SINGLE_ENTRY_BYTES) {
                Ok(bytes) => {
                    files.insert(rel, bytes);
                }
                Err(err) => {
                    summary.warnings.push(format!("跳过文件 {rel}：{err}"));
                }
            }
        }
    }
    Ok(())
}

fn is_siyuan_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 22
        && b[14] == b'-'
        && b[..14].iter().all(u8::is_ascii_digit)
        && b[15..]
            .iter()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
}

fn node_type(n: &Value) -> &str {
    n["Type"].as_str().unwrap_or_default()
}

fn node_str<'a>(n: &'a Value, key: &str) -> &'a str {
    n[key].as_str().unwrap_or_default()
}

fn node_prop<'a>(n: &'a Value, key: &str) -> &'a str {
    n["Properties"][key].as_str().unwrap_or_default()
}

fn node_children(n: &Value) -> &[Value] {
    n["Children"].as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn node_child<'a>(n: &'a Value, ty: &str) -> Option<&'a Value> {
    node_children(n).iter().find(|k| node_type(k) == ty)
}

fn is_syntax_node(ty: &str) -> bool {
    ty.contains("Marker")
        || ty.contains("IAL")
        || matches!(
            ty,
            "NodeOpenBrace"
                | "NodeCloseBrace"
                | "NodeOpenBracket"
                | "NodeCloseBracket"
                | "NodeOpenParen"
                | "NodeCloseParen"
                | "NodeBang"
                | "NodeLess"
                | "NodeGreater"
        )
}

/// Minimal dependency-free standard base64 decoder (for SiYuan `CodeBlockInfo`).
fn decode_base64(input: &str) -> Option<String> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Some(String::new());
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let mut iter = cleaned.chunks_exact(4);
    for chunk in &mut iter {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    if !iter.remainder().is_empty() {
        return None;
    }
    String::from_utf8(out).ok()
}

/// Extract SiYuan notebook names from `<prefix>/.siyuan/conf.json`.
fn parse_notebook_names(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for (rel, bytes) in files {
        let prefix = if rel == ".siyuan/conf.json" {
            String::new()
        } else if let Some(p) = rel.strip_suffix("/.siyuan/conf.json") {
            p.to_string()
        } else {
            continue;
        };
        if let Ok(val) = serde_json::from_slice::<Value>(bytes)
            && let Some(name) = val["name"].as_str().map(str::trim).filter(|s| !s.is_empty())
        {
            names.insert(prefix, name.to_string());
        }
    }
    names
}

fn stem_without_ext(rel: &str) -> String {
    rel.strip_suffix(".sy")
        .or_else(|| rel.strip_suffix(".SY"))
        .or_else(|| rel.strip_suffix(".md"))
        .or_else(|| rel.strip_suffix(".MD"))
        .unwrap_or(rel)
        .to_string()
}

fn file_stem_name(rel: &str) -> String {
    let fname = rel.rsplit_once('/').map_or(rel, |(_, f)| f);
    Path::new(fname)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名文档".into())
}

fn load_av_map(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    for (rel, bytes) in files {
        if rel.contains("/.siyuan/") || rel.starts_with(".siyuan/") {
            continue;
        }
        if !rel.to_ascii_lowercase().ends_with(".json") {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        if !crate::siyuan_av::is_av_json(&val) {
            continue;
        }
        let stem = file_stem_name(rel);
        let json_id = val["id"].as_str().map(str::trim).unwrap_or_default();
        if !json_id.is_empty() {
            map.entry(json_id.to_string())
                .or_insert_with(|| val.clone());
        }
        if !stem.is_empty() {
            map.entry(stem).or_insert(val);
        }
    }
    map
}

fn collect_unique_avs(av_map: &BTreeMap<String, Value>) -> Vec<(String, Value)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (key, val) in av_map {
        let canonical = val["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(key.as_str())
            .to_string();
        if seen.insert(canonical.clone()) {
            out.push((canonical, val.clone()));
        }
    }
    out
}

fn build_notes_from_files(
    mut files: BTreeMap<String, Vec<u8>>,
    org: Id,
    assets: &mut AssetImporter<'_>,
    summary: &mut ImportSummary,
) -> Vec<PreparedNote> {
    let notebooks = parse_notebook_names(&files);
    let av_map = load_av_map(&files);
    let mut raw_docs: Vec<RawSyDoc> = Vec::new();
    let mut id_titles: HashMap<String, String> = HashMap::new();

    for (rel, bytes) in &files {
        if rel.contains("/.siyuan/") || rel.starts_with(".siyuan/") {
            continue;
        }
        let lower = rel.to_ascii_lowercase();
        let is_sy = lower.ends_with(".sy");
        let is_md = lower.ends_with(".md");
        if !is_sy && !is_md {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            summary.warnings.push(format!("跳过非 UTF-8 文件：{rel}"));
            continue;
        };

        let stem_path = stem_without_ext(rel);
        let stem_name = file_stem_name(rel);
        let nb_prefix = notebooks
            .keys()
            .filter(|p| p.is_empty() || rel.starts_with(&format!("{p}/")))
            .max_by_key(|p| p.len())
            .cloned()
            .unwrap_or_default();

        if is_sy {
            let Ok(json) = serde_json::from_str::<Value>(text) else {
                summary.warnings.push(format!("解析 SiYuan .sy JSON 失败：{rel}"));
                continue;
            };
            if node_type(&json) != "NodeDocument" {
                summary
                    .warnings
                    .push(format!("跳过非 NodeDocument 的 .sy 文件：{rel}"));
                continue;
            }
            let sy_id = if is_siyuan_id(&stem_name) {
                stem_name.clone()
            } else {
                let raw_id = node_str(&json, "ID");
                if !raw_id.is_empty() {
                    raw_id.to_string()
                } else {
                    stem_path.clone()
                }
            };
            let title = Some(node_prop(&json, "title").trim().to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| stem_name.clone());
            id_titles.insert(sy_id.clone(), title.clone());
            // Also index root document ID if distinct from filename stem.
            let root_id = node_str(&json, "ID");
            if !root_id.is_empty() {
                id_titles.entry(root_id.to_string()).or_insert_with(|| title.clone());
            }
            // Index heading text by block id for nicer wiki-link fallbacks.
            index_block_titles(&json, &title, &mut id_titles);

            raw_docs.push(RawSyDoc {
                rel_path: rel.clone(),
                stem_path,
                doc_key: sy_id,
                notebook_prefix: nb_prefix,
                is_markdown: false,
                title,
            });
        } else {
            let doc_key = if is_siyuan_id(&stem_name) {
                stem_name.clone()
            } else {
                stem_path.clone()
            };
            let title = stem_name;
            id_titles.insert(doc_key.clone(), title.clone());
            raw_docs.push(RawSyDoc {
                rel_path: rel.clone(),
                stem_path,
                doc_key,
                notebook_prefix: nb_prefix,
                is_markdown: true,
                title,
            });
        }
    }

    // Sort shallower documents before their nested child docs; prefer .sy over .md on stem collision.
    raw_docs.sort_by_key(|d| {
        (
            d.stem_path.matches('/').count(),
            d.stem_path.clone(),
            d.is_markdown,
            d.rel_path.clone(),
        )
    });

    let mut stem_to_uuid: HashMap<String, Uuid> = HashMap::new();
    let mut used_doc_ids: HashSet<Uuid> = HashSet::new();
    let mut unique_docs: Vec<RawSyDoc> = Vec::with_capacity(raw_docs.len());
    for doc in raw_docs {
        let uuid = deterministic_id(org, "siyuan", &doc.doc_key);
        if stem_to_uuid.contains_key(&doc.stem_path) || !used_doc_ids.insert(uuid) {
            summary
                .warnings
                .push(format!("检测到重复文档（{}），已跳过重复项", doc.rel_path));
            continue;
        }
        stem_to_uuid.insert(doc.stem_path.clone(), uuid);
        unique_docs.push(doc);
    }
    let raw_docs = unique_docs;

    // Create notebook folder notes when notebook metadata names a subfolder.
    let mut folder_ids: HashMap<String, Uuid> = HashMap::new();
    let mut prepared = Vec::new();
    for (prefix, nb_name) in &notebooks {
        let has_docs = raw_docs.iter().any(|d| &d.notebook_prefix == prefix);
        if !has_docs {
            continue;
        }
        let key = if prefix.is_empty() {
            format!("nb:{nb_name}")
        } else {
            format!("nb:{prefix}")
        };
        let fid = deterministic_id(org, "siyuan:notebook", &key);
        folder_ids.insert(prefix.clone(), fid);
        prepared.push(PreparedNote {
            imported: ImportedNote {
                meta: NoteFrontMatter {
                    id: Some(fid),
                    title: Some(nb_name.clone()),
                    visibility: "private".into(),
                    auto_extract_tasks: false,
                    ..Default::default()
                },
                title: nb_name.clone(),
                body: String::new(),
                file: PathBuf::from(prefix),
            },
            format: "folder",
        });
    }

    let mut used_av_ids: HashSet<String> = HashSet::new();
    for doc in raw_docs {
        let note_id = stem_to_uuid[&doc.stem_path];
        let parent_dir = doc
            .stem_path
            .rsplit_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default();
        let parent_note_id = stem_to_uuid
            .get(&parent_dir)
            .copied()
            .or_else(|| folder_ids.get(&doc.notebook_prefix).copied());

        let raw_bytes = files.remove(&doc.rel_path);
        let (body, tags, format) = if doc.is_markdown {
            let raw = raw_bytes
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("");
            let converted = convert_markdown_refs_and_ial(raw, &id_titles);
            let rewritten = rewrite_markdown_images(
                &converted,
                &doc.notebook_prefix,
                assets,
                &mut summary.warnings,
            );
            (rewritten, Vec::new(), "markdown")
        } else if let Some(ref bytes) = raw_bytes
            && let Ok(tree) = serde_json::from_slice::<Value>(bytes)
        {
            let mut ctx = SyRenderCtx {
                av_map: &av_map,
                id_titles: &id_titles,
                assets,
                notebook_prefix: &doc.notebook_prefix,
                used_av_ids: &mut used_av_ids,
            };
            let (segments, tags, extra_attrs) =
                render_sy_document(&tree, &mut ctx, &mut summary.warnings);
            let (body, fmt) = assemble_segments(&doc.title, segments, extra_attrs);
            (body, tags, fmt)
        } else {
            (String::new(), Vec::new(), "markdown")
        };

        prepared.push(PreparedNote {
            imported: ImportedNote {
                meta: NoteFrontMatter {
                    id: Some(note_id),
                    title: Some(doc.title.clone()),
                    visibility: "private".into(),
                    tags,
                    parent_note_id,
                    auto_extract_tasks: true,
                    ..Default::default()
                },
                title: doc.title,
                body,
                file: PathBuf::from(&doc.rel_path),
            },
            format,
        });
    }
    drop(files);

    // 独立思源数据库导入（未附带任何 .sy/.md 文档时，为每个唯一 AV 生成一篇 DocxXML 笔记）
    if prepared.iter().all(|p| p.format == "folder") && !av_map.is_empty() {
        for (av_id, val) in collect_unique_avs(&av_map) {
            let title = val["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&av_id)
                .to_string();
            let Some(mut base) = crate::siyuan_av::convert_av_to_base(
                &av_id,
                None,
                &av_map,
                &id_titles,
                &mut summary.warnings,
                Some(&mut used_av_ids),
            ) else {
                continue;
            };
            rewrite_base_attachments(&mut base, "", assets, &mut summary.warnings);
            let xml = match kejian_notes::database::serialize_inline_db(&base) {
                Ok(x) => x,
                Err(err) => {
                    summary
                        .warnings
                        .push(format!("序列化思源数据库 {av_id} 失败：{err}"));
                    continue;
                }
            };
            let (body, fmt) =
                assemble_segments(&title, vec![DocSegment::InlineDbXml(xml)], Vec::new());
            let note_id = deterministic_id(org, "siyuan:av", &av_id);
            prepared.push(PreparedNote {
                imported: ImportedNote {
                    meta: NoteFrontMatter {
                        id: Some(note_id),
                        title: Some(title.clone()),
                        visibility: "private".into(),
                        auto_extract_tasks: false,
                        ..Default::default()
                    },
                    title,
                    body,
                    file: PathBuf::from(format!("{av_id}.json")),
                },
                format: fmt,
            });
        }
    } else if !av_map.is_empty() {
        let orphan_folder_id = deterministic_id(org, "siyuan:av:orphan-folder", "orphans");
        let mut orphan_folder_added = false;
        let candidates = collect_unique_avs(&av_map);
        for (av_id, val) in candidates {
            if used_av_ids.contains(&av_id) {
                continue;
            }
            let title = val["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&av_id)
                .to_string();
            let Some(mut base) = crate::siyuan_av::convert_av_to_base(
                &av_id,
                None,
                &av_map,
                &id_titles,
                &mut summary.warnings,
                Some(&mut used_av_ids),
            ) else {
                continue;
            };
            rewrite_base_attachments(&mut base, "", assets, &mut summary.warnings);
            let xml = match kejian_notes::database::serialize_inline_db(&base) {
                Ok(x) => x,
                Err(err) => {
                    summary
                        .warnings
                        .push(format!("序列化思源数据库 {av_id} 失败：{err}"));
                    continue;
                }
            };
            if !orphan_folder_added {
                prepared.push(PreparedNote {
                    imported: ImportedNote {
                        meta: NoteFrontMatter {
                            id: Some(orphan_folder_id),
                            title: Some("未引用思源数据库".into()),
                            visibility: "private".into(),
                            auto_extract_tasks: false,
                            ..Default::default()
                        },
                        title: "未引用思源数据库".into(),
                        body: String::new(),
                        file: PathBuf::from("storage/av"),
                    },
                    format: "folder",
                });
                orphan_folder_added = true;
            }
            let (body, fmt) =
                assemble_segments(&title, vec![DocSegment::InlineDbXml(xml)], Vec::new());
            let note_id = deterministic_id(org, "siyuan:av", &av_id);
            prepared.push(PreparedNote {
                imported: ImportedNote {
                    meta: NoteFrontMatter {
                        id: Some(note_id),
                        title: Some(title.clone()),
                        visibility: "private".into(),
                        parent_note_id: Some(orphan_folder_id),
                        auto_extract_tasks: false,
                        ..Default::default()
                    },
                    title,
                    body,
                    file: PathBuf::from(format!("storage/av/{av_id}.json")),
                },
                format: fmt,
            });
        }
    }

    prepared
}

fn format_extra_attrs_md(extra_attrs: &[(String, String)]) -> String {
    let mut md = String::from("## 属性\n\n| 属性 | 值 |\n| --- | --- |\n");
    for (k, v) in extra_attrs {
        let safe_v = v.replace('|', "\\|").replace('\n', " ");
        md.push_str(&format!("| {k} | {safe_v} |\n"));
    }
    md
}

fn assemble_segments(
    title: &str,
    segments: Vec<DocSegment>,
    extra_attrs: Vec<(String, String)>,
) -> (String, &'static str) {
    let has_db = segments
        .iter()
        .any(|s| matches!(s, DocSegment::InlineDbXml(_)));
    if !has_db {
        let mut body = segments
            .into_iter()
            .filter_map(|s| match s {
                DocSegment::Markdown(m) if !m.trim().is_empty() => Some(m),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        if !extra_attrs.is_empty() {
            if !body.is_empty() && !body.ends_with("\n\n") {
                if !body.ends_with('\n') {
                    body.push('\n');
                }
                body.push('\n');
            }
            body.push_str(&format_extra_attrs_md(&extra_attrs));
        }
        return (body, "markdown");
    }

    let mut doc = engine::parse_markdown("", title, None);
    doc.blocks.clear();
    for seg in segments {
        match seg {
            DocSegment::Markdown(md) => {
                if !md.trim().is_empty() {
                    let part = engine::parse_markdown(&md, title, None);
                    doc.blocks.extend(part.blocks);
                }
            }
            DocSegment::InlineDbXml(xml) => {
                doc.blocks.push(fdl_core::model::Block::new(
                    fdl_core::model::BlockKind::Raw {
                        tag: kejian_notes::INLINE_DB_TAG.to_string(),
                        xml,
                    },
                    fdl_core::model::RichText::default(),
                ));
            }
        }
    }
    if !extra_attrs.is_empty() {
        let attr_doc = engine::parse_markdown(&format_extra_attrs_md(&extra_attrs), title, None);
        doc.blocks.extend(attr_doc.blocks);
    }
    (engine::render_docxml(&doc), "docxml")
}

fn index_block_titles(node: &Value, doc_title: &str, out: &mut HashMap<String, String>) {
    let id = node_str(node, "ID");
    if !id.is_empty() {
        let label = match node_type(node) {
            "NodeHeading" => {
                let h = extract_plain(node).trim().to_string();
                if h.is_empty() {
                    doc_title.to_string()
                } else {
                    h
                }
            }
            _ => doc_title.to_string(),
        };
        out.entry(id.to_string()).or_insert(label);
    }
    for child in node_children(node) {
        index_block_titles(child, doc_title, out);
    }
}

/// Convert `((block-id "anchor"))` -> `[[anchor]]` outside code fences/spans, then run
/// `fdl_core::siyuan::markdown_text` to strip kramdown IAL and normalize `#tag#` & embeds.
pub fn convert_markdown_refs_and_ial(text: &str, id_titles: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<String> = None;

    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let trimmed = body.trim_start();
        if let Some(ref f) = fence {
            let marker = f.chars().next().unwrap_or('`');
            if trimmed.starts_with(f.as_str())
                && trimmed.trim_start_matches(marker).trim().is_empty()
            {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let ch = trimmed.chars().next().unwrap_or('`');
            fence = Some(trimmed.chars().take_while(|&c| c == ch).collect());
            out.push_str(line);
            continue;
        }
        let rewritten = rewrite_outside_code_spans(body, |segment| {
            SY_REF_RE
                .replace_all(segment, |caps: &regex::Captures| {
                    let target_id = caps
                        .get(1)
                        .or_else(|| caps.get(4))
                        .map_or("", |m| m.as_str());
                    let anchor = caps
                        .get(2)
                        .or_else(|| caps.get(3))
                        .or_else(|| caps.get(5))
                        .or_else(|| caps.get(6))
                        .map(|m| m.as_str())
                        .filter(|s| !s.is_empty());
                    let label = anchor
                        .or_else(|| id_titles.get(target_id).map(String::as_str))
                        .unwrap_or(target_id);
                    format!("[[{label}]]")
                })
                .into_owned()
        });
        out.push_str(&rewritten);
        out.push_str(&line[body.len()..]);
    }

    fdl_core::siyuan::markdown_text(&out).unwrap_or(out)
}

fn rewrite_markdown_images(
    text: &str,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<String> = None;

    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let trimmed = body.trim_start();
        if let Some(ref f) = fence {
            let marker = f.chars().next().unwrap_or('`');
            if trimmed.starts_with(f.as_str())
                && trimmed.trim_start_matches(marker).trim().is_empty()
            {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let ch = trimmed.chars().next().unwrap_or('`');
            fence = Some(trimmed.chars().take_while(|&c| c == ch).collect());
            out.push_str(line);
            continue;
        }
        let rewritten = rewrite_outside_code_spans_mut(body, |segment| {
            rewrite_inline_md_images(segment, notebook_prefix, assets, warnings)
        });
        out.push_str(&rewritten);
        out.push_str(&line[body.len()..]);
    }
    out
}

fn rewrite_outside_code_spans_mut(line: &str, mut f: impl FnMut(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find('`') {
        out.push_str(&f(&rest[..i]));
        let ticks = rest[i..].chars().take_while(|&c| c == '`').count();
        let after = &rest[i + ticks..];
        let closer = "`".repeat(ticks);
        match after.find(&closer) {
            Some(j) => {
                out.push_str(&rest[i..i + ticks + j + ticks]);
                rest = &after[j + ticks..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(&f(rest));
    out
}

fn rewrite_inline_md_images(
    segment: &str,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
) -> String {
    let bytes = segment.as_bytes();
    let mut out = String::with_capacity(segment.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // 寻找匹配 alt 的 ']'
            let mut j = i + 2;
            let mut bracket_depth = 1usize;
            while j < bytes.len() && bracket_depth > 0 {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                match bytes[j] {
                    b'[' => bracket_depth += 1,
                    b']' => bracket_depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if bracket_depth == 0 && j < bytes.len() && bytes[j] == b'(' {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let (dest_start, dest_end, replace_start, replace_end) =
                    if k < bytes.len() && bytes[k] == b'<' {
                        let inner_start = k + 1;
                        let mut m = inner_start;
                        while m < bytes.len() && bytes[m] != b'>' && bytes[m] != b'\n' {
                            m += 1;
                        }
                        if m < bytes.len() && bytes[m] == b'>' {
                            (inner_start, m, k, m + 1)
                        } else {
                            out.push('!');
                            i += 1;
                            continue;
                        }
                    } else {
                        let mut m = k;
                        let mut paren_depth = 0usize;
                        while m < bytes.len() {
                            let b = bytes[m];
                            if b == b'\\' && m + 1 < bytes.len() {
                                m += 2;
                                continue;
                            }
                            if b == b'(' {
                                paren_depth += 1;
                            } else if b == b')' {
                                if paren_depth == 0 {
                                    break;
                                }
                                paren_depth -= 1;
                            } else if b == b'\n' || b == b'\r' {
                                break;
                            } else if b.is_ascii_whitespace() && paren_depth == 0 {
                                let mut peek = m;
                                while peek < bytes.len()
                                    && matches!(bytes[peek], b' ' | b'\t')
                                {
                                    peek += 1;
                                }
                                if peek >= bytes.len()
                                    || matches!(bytes[peek], b')' | b'"' | b'\'' | b'\n' | b'\r')
                                {
                                    break;
                                }
                                m = peek;
                                continue;
                            }
                            m += 1;
                        }
                        (k, m, k, m)
                    };
                let mut close = replace_end;
                while close < bytes.len() && bytes[close] != b')' {
                    if bytes[close] == b'\\' && close + 1 < bytes.len() {
                        close += 2;
                        continue;
                    }
                    close += 1;
                }
                if close < bytes.len() && bytes[close] == b')' && dest_end > dest_start {
                    let alt = &segment[i + 2..j - 1];
                    let raw_dest = &segment[dest_start..dest_end];
                    match assets.rewrite_image_or_attachment(notebook_prefix, raw_dest, warnings) {
                        ImageRewrite::ImageUrl(rewritten) => {
                            out.push_str(&segment[i..replace_start]);
                            out.push_str(&rewritten);
                            out.push_str(&segment[replace_end..=close]);
                        }
                        ImageRewrite::DowngradedAttachment { url, display_name } => {
                            let label = attachment_label_from_alt(alt, &display_name);
                            out.push_str(&format!("[📎 {label}]({url})"));
                        }
                        ImageRewrite::Unchanged(_) => {
                            out.push_str(&segment[i..=close]);
                        }
                    }
                    i = close + 1;
                    continue;
                }
            }
        } else if bytes[i] == b'['
            && (i == 0 || bytes[i - 1] != b'[')
            && !(i + 1 < bytes.len() && bytes[i + 1] == b'[')
        {
            let mut j = i + 1;
            let mut bracket_depth = 1usize;
            while j < bytes.len() && bracket_depth > 0 {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                match bytes[j] {
                    b'[' => bracket_depth += 1,
                    b']' => bracket_depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if bracket_depth == 0 && j < bytes.len() && bytes[j] == b'(' {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let (dest_start, dest_end, replace_start, replace_end) =
                    if k < bytes.len() && bytes[k] == b'<' {
                        let inner_start = k + 1;
                        let mut m = inner_start;
                        while m < bytes.len() && bytes[m] != b'>' && bytes[m] != b'\n' {
                            m += 1;
                        }
                        if m < bytes.len() && bytes[m] == b'>' {
                            (inner_start, m, k, m + 1)
                        } else {
                            out.push('[');
                            i += 1;
                            continue;
                        }
                    } else {
                        let mut m = k;
                        let mut paren_depth = 0usize;
                        while m < bytes.len() {
                            let b = bytes[m];
                            if b == b'\\' && m + 1 < bytes.len() {
                                m += 2;
                                continue;
                            }
                            if b == b'(' {
                                paren_depth += 1;
                            } else if b == b')' {
                                if paren_depth == 0 {
                                    break;
                                }
                                paren_depth -= 1;
                            } else if b == b'\n' || b == b'\r' {
                                break;
                            } else if b.is_ascii_whitespace() && paren_depth == 0 {
                                let mut peek = m;
                                while peek < bytes.len()
                                    && matches!(bytes[peek], b' ' | b'\t')
                                {
                                    peek += 1;
                                }
                                if peek >= bytes.len()
                                    || matches!(bytes[peek], b')' | b'"' | b'\'' | b'\n' | b'\r')
                                {
                                    break;
                                }
                                m = peek;
                                continue;
                            }
                            m += 1;
                        }
                        (k, m, k, m)
                    };
                let mut close = replace_end;
                while close < bytes.len() && bytes[close] != b')' {
                    if bytes[close] == b'\\' && close + 1 < bytes.len() {
                        close += 2;
                        continue;
                    }
                    close += 1;
                }
                if close < bytes.len() && bytes[close] == b')' && dest_end > dest_start {
                    let inner_label = &segment[i + 1..j - 1];
                    let raw_dest = &segment[dest_start..dest_end];
                    let rewritten_label =
                        rewrite_inline_md_images(inner_label, notebook_prefix, assets, warnings);
                    let rewritten =
                        assets.rewrite_attachment_dest(notebook_prefix, raw_dest, warnings);
                    out.push('[');
                    out.push_str(&rewritten_label);
                    out.push_str(&segment[j - 1..replace_start]);
                    if rewritten != raw_dest {
                        out.push_str(&rewritten);
                    } else {
                        out.push_str(&segment[replace_start..replace_end]);
                    }
                    out.push_str(&segment[replace_end..=close]);
                    i = close + 1;
                    continue;
                }
            }
        }
        let ch = segment[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn rewrite_outside_code_spans(line: &str, f: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find('`') {
        out.push_str(&f(&rest[..i]));
        let ticks = rest[i..].chars().take_while(|&c| c == '`').count();
        let after = &rest[i + ticks..];
        let closer = "`".repeat(ticks);
        match after.find(&closer) {
            Some(j) => {
                out.push_str(&rest[i..i + ticks + j + ticks]);
                rest = &after[j + ticks..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(&f(rest));
    out
}

fn extract_plain(node: &Value) -> String {
    let mut out = String::new();
    fn walk(n: &Value, out: &mut String) {
        match node_type(n) {
            "NodeTextMark" => {
                let types = node_str(n, "TextMarkType");
                if types.split_whitespace().any(|t| t == "inline-math") {
                    out.push_str(node_str(n, "TextMarkInlineMathContent"));
                } else {
                    out.push_str(node_str(n, "TextMarkTextContent"));
                }
            }
            "NodeBr" | "NodeHardBreak" => out.push('\n'),
            ty if is_syntax_node(ty) => {}
            _ => {
                if node_children(n).is_empty() {
                    out.push_str(node_str(n, "Data"));
                } else {
                    for child in node_children(n) {
                        walk(child, out);
                    }
                }
            }
        }
    }
    walk(node, &mut out);
    out.replace('\u{200b}', "")
}

/// Render a `NodeDocument` Lute JSON tree into `(segments, tags, extra_ial_attributes)`.
fn render_sy_document(
    doc: &Value,
    ctx: &mut SyRenderCtx<'_, '_>,
    warnings: &mut Vec<String>,
) -> (Vec<DocSegment>, Vec<String>, Vec<(String, String)>) {
    let mut tags = Vec::new();
    let mut extra_attrs = Vec::new();

    if let Some(props) = doc["Properties"].as_object() {
        let mut keys: Vec<&String> = props.keys().collect();
        keys.sort();
        for key in keys {
            let Some(val) = props[key].as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            match key.as_str() {
                "id" | "title" | "updated" | "created" | "scroll" | "fold" | "icon"
                | "title-img" | "type" => {}
                "tags" => {
                    for tag in val.split(',') {
                        let t = tag.trim().trim_matches('#').trim();
                        if !t.is_empty() && !tags.iter().any(|x| x == t) {
                            tags.push(t.to_string());
                        }
                    }
                }
                k if k.starts_with("custom-sy-")
                    || k.starts_with("custom-riff-")
                    || k.starts_with("custom-dailynote-")
                    || k == "custom-avs" => {}
                k => {
                    extra_attrs.push((k.to_string(), val.to_string()));
                }
            }
        }
    }

    let mut segments = Vec::new();
    let mut md_buf = Vec::new();
    render_blocks_segmented(node_children(doc), ctx, warnings, 0, &mut md_buf, &mut segments);
    flush_md_buf(&mut md_buf, &mut segments);
    (segments, tags, extra_attrs)
}

fn flush_md_buf(md_buf: &mut Vec<String>, segments: &mut Vec<DocSegment>) {
    if !md_buf.is_empty() {
        let text = md_buf.join("\n\n").trim_end().to_string();
        md_buf.clear();
        if !text.is_empty() {
            segments.push(DocSegment::Markdown(text));
        }
    }
}

fn contains_attribute_view(node: &Value) -> bool {
    node_type(node) == "NodeAttributeView"
        || node_children(node).iter().any(contains_attribute_view)
}

fn render_blocks_segmented(
    nodes: &[Value],
    ctx: &mut SyRenderCtx<'_, '_>,
    warnings: &mut Vec<String>,
    list_depth: usize,
    md_buf: &mut Vec<String>,
    segments: &mut Vec<DocSegment>,
) {
    for node in nodes {
        match node_type(node) {
            "NodeAttributeView" => {
                let raw_id = node_str(node, "AttributeViewID");
                let av_id = if raw_id.is_empty() {
                    node_prop(node, "custom-sy-av-id")
                } else {
                    raw_id
                };
                let view_id = {
                    let v = node_prop(node, "custom-sy-av-view");
                    (!v.is_empty()).then_some(v)
                };
                if !av_id.is_empty()
                    && let Some(mut base) = crate::siyuan_av::convert_av_to_base(
                        av_id,
                        view_id,
                        ctx.av_map,
                        ctx.id_titles,
                        warnings,
                        Some(ctx.used_av_ids),
                    )
                {
                    rewrite_base_attachments(&mut base, ctx.notebook_prefix, ctx.assets, warnings);
                    match kejian_notes::database::serialize_inline_db(&base) {
                        Ok(xml) => {
                            flush_md_buf(md_buf, segments);
                            segments.push(DocSegment::InlineDbXml(xml));
                        }
                        Err(err) => {
                            warnings.push(format!("序列化思源数据库 {av_id} 失败：{err}"));
                            md_buf.push(format!("> [思源数据库 {av_id} 序列化失败：{err}]"));
                        }
                    }
                } else {
                    warnings.push(format!(
                        "未找到思源数据库 {av_id}（请确保导入包或目录包含 storage/av/{av_id}.json）"
                    ));
                    md_buf.push(format!("> [未找到思源数据库 {av_id}]"));
                }
            }
            "NodeSuperBlock" => {
                let inner: Vec<Value> = node_children(node)
                    .iter()
                    .filter(|k| !is_syntax_node(node_type(k)))
                    .cloned()
                    .collect();
                render_blocks_segmented(&inner, ctx, warnings, list_depth, md_buf, segments);
            }
            "NodeCallout" if contains_attribute_view(node) => {
                let callout_type = node_str(node, "CalloutType");
                let callout_title = node_str(node, "CalloutTitle").trim();
                let header = if !callout_title.is_empty() {
                    format!("> [!{}] {callout_title}", callout_type.to_ascii_uppercase())
                } else if !callout_type.is_empty() {
                    format!("> [!{}]", callout_type.to_ascii_uppercase())
                } else {
                    "> [!NOTE]".to_string()
                };
                md_buf.push(header);
                let inner: Vec<Value> = node_children(node)
                    .iter()
                    .filter(|k| !is_syntax_node(node_type(k)))
                    .cloned()
                    .collect();
                render_blocks_segmented(&inner, ctx, warnings, list_depth, md_buf, segments);
            }
            "NodeList" if contains_attribute_view(node) => {
                let mut ord_idx = node["ListData"]["Start"].as_u64().unwrap_or(1);
                for item in node_children(node) {
                    if node_type(item) != "NodeListItem" {
                        continue;
                    }
                    let typ = item["ListData"]["Typ"]
                        .as_i64()
                        .or_else(|| node["ListData"]["Typ"].as_i64())
                        .unwrap_or(0);
                    if !contains_attribute_view(item) {
                        let mut single = node.clone();
                        single["Children"] = Value::Array(vec![item.clone()]);
                        if typ == 1 {
                            single["ListData"]["Start"] = Value::from(ord_idx);
                            ord_idx += 1;
                        }
                        let md = render_list(
                            &single,
                            ctx.id_titles,
                            ctx.notebook_prefix,
                            ctx.assets,
                            warnings,
                            list_depth,
                        );
                        if !md.is_empty() {
                            md_buf.push(md);
                        }
                    } else {
                        let prefix = match typ {
                            1 => {
                                let p = format!("{ord_idx}. ");
                                ord_idx += 1;
                                p
                            }
                            3 => {
                                let done = node_children(item).iter().any(|k| {
                                    node_type(k) == "NodeTaskListItemMarker"
                                        && k["TaskListItemChecked"].as_bool() == Some(true)
                                });
                                if done { "- [x] " } else { "- [ ] " }.to_string()
                            }
                            _ => "- ".to_string(),
                        };
                        let body_nodes: Vec<Value> = node_children(item)
                            .iter()
                            .filter(|k| !is_syntax_node(node_type(k)))
                            .cloned()
                            .collect();
                        if let Some(first) = body_nodes.first() {
                            if node_type(first) == "NodeParagraph" {
                                let t = render_inlines(
                                    node_children(first),
                                    ctx.id_titles,
                                    ctx.notebook_prefix,
                                    ctx.assets,
                                    warnings,
                                );
                                let rewritten = convert_markdown_refs_and_ial(&t, ctx.id_titles);
                                let indent = "  ".repeat(list_depth);
                                md_buf.push(format!("{indent}{prefix}{}", rewritten.trim()));
                                if body_nodes.len() > 1 {
                                    render_blocks_segmented(
                                        &body_nodes[1..],
                                        ctx,
                                        warnings,
                                        list_depth + 1,
                                        md_buf,
                                        segments,
                                    );
                                }
                            } else {
                                render_blocks_segmented(
                                    &body_nodes,
                                    ctx,
                                    warnings,
                                    list_depth,
                                    md_buf,
                                    segments,
                                );
                            }
                        }
                    }
                }
            }
            _ if contains_attribute_view(node) => {
                let inner: Vec<Value> = node_children(node)
                    .iter()
                    .filter(|k| !is_syntax_node(node_type(k)))
                    .cloned()
                    .collect();
                render_blocks_segmented(&inner, ctx, warnings, list_depth, md_buf, segments);
            }
            _ => {
                render_blocks(
                    std::slice::from_ref(node),
                    ctx.id_titles,
                    ctx.notebook_prefix,
                    ctx.assets,
                    warnings,
                    list_depth,
                    md_buf,
                );
            }
        }
    }
}

fn render_blocks(
    nodes: &[Value],
    id_titles: &HashMap<String, String>,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
    list_depth: usize,
    out: &mut Vec<String>,
) {
    for node in nodes {
        match node_type(node) {
            "NodeHeading" => {
                let level = node["HeadingLevel"].as_u64().unwrap_or(1).clamp(1, 6) as usize;
                let text = render_inlines(
                    node_children(node),
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                );
                let rewritten = convert_markdown_refs_and_ial(&text, id_titles);
                let hashes = "#".repeat(level);
                out.push(format!("{hashes} {}", rewritten.trim()));
            }
            "NodeParagraph" => {
                let text = render_inlines(
                    node_children(node),
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                );
                let rewritten = convert_markdown_refs_and_ial(&text, id_titles);
                let trimmed = rewritten.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            "NodeList" => {
                let md = render_list(node, id_titles, notebook_prefix, assets, warnings, list_depth);
                if !md.is_empty() {
                    out.push(md);
                }
            }
            "NodeBlockquote" => {
                let mut inner = Vec::new();
                render_blocks(
                    node_children(node),
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                    0,
                    &mut inner,
                );
                let quoted = inner
                    .join("\n\n")
                    .lines()
                    .map(|l| {
                        if l.is_empty() {
                            ">".to_string()
                        } else {
                            format!("> {l}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !quoted.is_empty() {
                    out.push(quoted);
                }
            }
            "NodeCallout" => {
                let callout_type = node_str(node, "CalloutType");
                let callout_title = node_str(node, "CalloutTitle").trim();
                let mut inner = Vec::new();
                render_blocks(
                    node_children(node),
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                    0,
                    &mut inner,
                );
                let header = if !callout_title.is_empty() {
                    format!("> [!{}] {callout_title}", callout_type.to_ascii_uppercase())
                } else if !callout_type.is_empty() {
                    format!("> [!{}]", callout_type.to_ascii_uppercase())
                } else {
                    "> [!NOTE]".to_string()
                };
                let mut lines = vec![header];
                for line in inner.join("\n\n").lines() {
                    lines.push(if line.is_empty() {
                        ">".into()
                    } else {
                        format!("> {line}")
                    });
                }
                out.push(lines.join("\n"));
            }
            "NodeCodeBlock" => {
                let raw_info = Some(node_str(node, "CodeBlockInfo"))
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        node_child(node, "NodeCodeBlockFenceInfoMarker")
                            .map(|m| node_str(m, "CodeBlockInfo"))
                    })
                    .unwrap_or_default();
                let decoded_info = decode_base64(raw_info).unwrap_or_else(|| raw_info.to_string());
                let lang = decoded_info.split_whitespace().next().unwrap_or("");
                let code = node_child(node, "NodeCodeBlockCode")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default()
                    .trim_end_matches('\n');
                out.push(format!("```{lang}\n{code}\n```"));
            }
            "NodeMathBlock" => {
                let math = node_child(node, "NodeMathBlockContent")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default()
                    .trim();
                out.push(format!("$$\n{math}\n$$"));
            }
            "NodeTable" => {
                let md = render_table(node, id_titles, notebook_prefix, assets, warnings);
                if !md.is_empty() {
                    out.push(md);
                }
            }
            "NodeThematicBreak" => {
                out.push("---".to_string());
            }
            "NodeSuperBlock" => {
                let inner: Vec<Value> = node_children(node)
                    .iter()
                    .filter(|k| !is_syntax_node(node_type(k)))
                    .cloned()
                    .collect();
                render_blocks(
                    &inner,
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                    list_depth,
                    out,
                );
            }
            "NodeBlockQueryEmbed" => {
                let script = node_child(node, "NodeBlockQueryEmbedScript")
                    .map(|s| node_str(s, "Data"))
                    .unwrap_or_else(|| node_str(node, "Data"))
                    .trim();
                if !script.is_empty() {
                    out.push(format!("```sql\n{script}\n```"));
                }
            }
            "NodeHTMLBlock" | "NodeYamlFrontMatter" => {
                let raw = node_str(node, "Data").trim();
                if !raw.is_empty() {
                    out.push(raw.to_string());
                }
            }
            ty if is_syntax_node(ty) => {}
            _ => {
                if !node_children(node).is_empty() {
                    render_blocks(
                        node_children(node),
                        id_titles,
                        notebook_prefix,
                        assets,
                        warnings,
                        list_depth,
                        out,
                    );
                } else {
                    let data = node_str(node, "Data").trim();
                    if !data.is_empty() {
                        out.push(convert_markdown_refs_and_ial(data, id_titles));
                    }
                }
            }
        }
    }
}

fn render_list(
    list: &Value,
    id_titles: &HashMap<String, String>,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
    depth: usize,
) -> String {
    let start = list["ListData"]["Start"].as_u64().unwrap_or(1);
    let mut lines = Vec::new();
    let indent = "  ".repeat(depth);
    let mut ord_idx = start;

    for item in node_children(list) {
        if node_type(item) != "NodeListItem" {
            continue;
        }
        let typ = item["ListData"]["Typ"]
            .as_i64()
            .or_else(|| list["ListData"]["Typ"].as_i64())
            .unwrap_or(0);
        let prefix = match typ {
            1 => {
                let p = format!("{ord_idx}. ");
                ord_idx += 1;
                p
            }
            3 => {
                let done = node_children(item).iter().any(|k| {
                    node_type(k) == "NodeTaskListItemMarker"
                        && k["TaskListItemChecked"].as_bool() == Some(true)
                });
                if done { "- [x] " } else { "- [ ] " }.to_string()
            }
            _ => "- ".to_string(),
        };

        let body_nodes: Vec<&Value> = node_children(item)
            .iter()
            .filter(|k| !is_syntax_node(node_type(k)))
            .collect();
        if let Some(first) = body_nodes.first() {
            let first_text = if node_type(first) == "NodeParagraph" {
                let t = render_inlines(
                    node_children(first),
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                );
                convert_markdown_refs_and_ial(&t, id_titles)
            } else {
                String::new()
            };
            let rest_start = usize::from(node_type(first) == "NodeParagraph");
            if !first_text.is_empty() || rest_start == 1 {
                lines.push(format!("{indent}{prefix}{}", first_text.trim()));
            }
            for child in &body_nodes[rest_start..] {
                if node_type(child) == "NodeList" {
                    let sub = render_list(child, id_titles, notebook_prefix, assets, warnings, depth + 1);
                    if !sub.is_empty() {
                        lines.push(sub);
                    }
                } else {
                    let mut sub_blocks = Vec::new();
                    render_blocks(
                        std::slice::from_ref(*child),
                        id_titles,
                        notebook_prefix,
                        assets,
                        warnings,
                        depth + 1,
                        &mut sub_blocks,
                    );
                    for block in sub_blocks {
                        for l in block.lines() {
                            lines.push(format!("{indent}  {l}"));
                        }
                    }
                }
            }
        }
    }
    lines.join("\n")
}

fn render_table(
    table: &Value,
    id_titles: &HashMap<String, String>,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
) -> String {
    let mut header_rows: Vec<Vec<String>> = Vec::new();
    let mut body_rows: Vec<Vec<String>> = Vec::new();

    let mut extract_row = |row: &Value| -> Vec<String> {
        node_children(row)
            .iter()
            .filter(|c| node_type(c) == "NodeTableCell")
            .map(|cell| {
                let t = render_inlines(
                    node_children(cell),
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                );
                convert_markdown_refs_and_ial(&t, id_titles)
                    .trim()
                    .replace('|', "\\|")
                    .replace('\n', " ")
            })
            .collect()
    };

    for child in node_children(table) {
        match node_type(child) {
            "NodeTableHead" => {
                for r in node_children(child) {
                    if node_type(r) == "NodeTableRow" {
                        header_rows.push(extract_row(r));
                    }
                }
            }
            "NodeTableRow" => {
                body_rows.push(extract_row(child));
            }
            _ => {}
        }
    }

    let mut all_rows = Vec::new();
    if let Some(first_hdr) = header_rows.first() {
        all_rows.push(first_hdr.clone());
        all_rows.extend(header_rows.into_iter().skip(1));
        all_rows.extend(body_rows);
    } else if !body_rows.is_empty() {
        all_rows = body_rows;
    } else {
        return String::new();
    }

    let cols = all_rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let fmt_row = |row: &[String]| -> String {
        let mut padded = Vec::with_capacity(cols);
        for i in 0..cols {
            padded.push(row.get(i).map(String::as_str).unwrap_or(""));
        }
        format!("| {} |", padded.join(" | "))
    };
    let sep = format!("| {} |", vec!["---"; cols].join(" | "));
    let mut lines = vec![fmt_row(&all_rows[0]), sep];
    for row in &all_rows[1..] {
        lines.push(fmt_row(row));
    }
    lines.join("\n")
}

fn render_inlines(
    nodes: &[Value],
    id_titles: &HashMap<String, String>,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
) -> String {
    let mut out = String::new();
    for node in nodes {
        match node_type(node) {
            "NodeText" => {
                out.push_str(&node_str(node, "Data").replace('\u{200b}', ""));
            }
            "NodeTextMark" => {
                out.push_str(&render_text_mark(
                    node,
                    id_titles,
                    notebook_prefix,
                    assets,
                    warnings,
                ));
            }
            "NodeStrong" => {
                out.push_str(&format!(
                    "**{}**",
                    render_inlines(
                        node_children(node),
                        id_titles,
                        notebook_prefix,
                        assets,
                        warnings
                    )
                ));
            }
            "NodeEmphasis" => {
                out.push_str(&format!(
                    "*{}*",
                    render_inlines(
                        node_children(node),
                        id_titles,
                        notebook_prefix,
                        assets,
                        warnings
                    )
                ));
            }
            "NodeStrikethrough" => {
                out.push_str(&format!(
                    "~~{}~~",
                    render_inlines(
                        node_children(node),
                        id_titles,
                        notebook_prefix,
                        assets,
                        warnings
                    )
                ));
            }
            "NodeCodeSpan" => {
                let code = node_child(node, "NodeCodeSpanContent")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                out.push_str(&format!("`{code}`"));
            }
            "NodeInlineMath" => {
                let math = node_child(node, "NodeInlineMathContent")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                out.push_str(&format!("${math}$"));
            }
            "NodeTag" => {
                out.push_str(&format!("#{}", extract_plain(node)));
            }
            "NodeLink" => {
                let href = node_child(node, "NodeLinkDest")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                let label = node_child(node, "NodeLinkText")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or(href);
                let final_href = assets.rewrite_attachment_dest(notebook_prefix, href, warnings);
                out.push_str(&format!("[{label}]({final_href})"));
            }
            "NodeImage" => {
                let dest = node_child(node, "NodeLinkDest")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                let alt = node_child(node, "NodeLinkText")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                let title = node_child(node, "NodeLinkTitle")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default()
                    .trim();
                let outcome = if !title.is_empty()
                    && dest.len() >= 7
                    && dest.is_char_boundary(7)
                    && dest[..7].eq_ignore_ascii_case("assets/")
                {
                    let mut probe_warnings = Vec::new();
                    let first = assets.rewrite_image_or_attachment(
                        notebook_prefix,
                        dest,
                        &mut probe_warnings,
                    );
                    if !matches!(first, ImageRewrite::Unchanged(_)) {
                        first
                    } else {
                        let combined = format!("{dest} {title}");
                        let mut combined_warnings = Vec::new();
                        let second = assets.rewrite_image_or_attachment(
                            notebook_prefix,
                            &combined,
                            &mut combined_warnings,
                        );
                        if !matches!(second, ImageRewrite::Unchanged(_)) {
                            second
                        } else {
                            for w in probe_warnings {
                                if !warnings.contains(&w) {
                                    warnings.push(w);
                                }
                            }
                            first
                        }
                    }
                } else {
                    assets.rewrite_image_or_attachment(notebook_prefix, dest, warnings)
                };
                match outcome {
                    ImageRewrite::ImageUrl(final_dest) => {
                        out.push_str(&format!("![{alt}]({final_dest})"));
                    }
                    ImageRewrite::DowngradedAttachment { url, display_name } => {
                        let label = attachment_label_from_alt(alt, &display_name);
                        out.push_str(&format!("[📎 {label}]({url})"));
                    }
                    ImageRewrite::Unchanged(final_dest) => {
                        out.push_str(&format!("![{alt}]({final_dest})"));
                    }
                }
            }
            "NodeBlockRef" => {
                let ref_id = node_child(node, "NodeBlockRefID")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                let anchor = node_child(node, "NodeBlockRefText")
                    .or_else(|| node_child(node, "NodeBlockRefDynText"))
                    .map(extract_plain)
                    .filter(|s| !s.is_empty());
                let target = anchor
                    .or_else(|| id_titles.get(ref_id).cloned())
                    .unwrap_or_else(|| ref_id.to_string());
                out.push_str(&format!("[[{target}]]"));
            }
            "NodeSoftBreak" | "NodeHardBreak" | "NodeBr" => {
                out.push('\n');
            }
            ty if is_syntax_node(ty) => {}
            _ => {
                if node_children(node).is_empty() {
                    out.push_str(&node_str(node, "Data").replace('\u{200b}', ""));
                } else {
                    out.push_str(&render_inlines(
                        node_children(node),
                        id_titles,
                        notebook_prefix,
                        assets,
                        warnings,
                    ));
                }
            }
        }
    }
    out
}

fn render_text_mark(
    node: &Value,
    id_titles: &HashMap<String, String>,
    notebook_prefix: &str,
    assets: &mut AssetImporter<'_>,
    warnings: &mut Vec<String>,
) -> String {
    let types: Vec<&str> = node_str(node, "TextMarkType").split_whitespace().collect();
    let has = |t: &str| types.contains(&t);
    let raw_text = node_str(node, "TextMarkTextContent").replace('\u{200b}', "");

    if has("inline-math") {
        let math = node_str(node, "TextMarkInlineMathContent").trim();
        return format!("${math}$");
    }
    if has("block-ref") {
        let ref_id = node_str(node, "TextMarkBlockRefID");
        let label = if !raw_text.is_empty() {
            raw_text.as_str()
        } else {
            id_titles
                .get(ref_id)
                .map(String::as_str)
                .unwrap_or(ref_id)
        };
        return format!("[[{label}]]");
    }
    if has("a") {
        let href = node_str(node, "TextMarkAHref");
        let label = if raw_text.is_empty() { href } else { &raw_text };
        let final_href = assets.rewrite_attachment_dest(notebook_prefix, href, warnings);
        return format!("[{label}]({final_href})");
    }

    let mut text = if has("tag") {
        format!("#{raw_text}")
    } else {
        raw_text
    };
    if has("code") || has("kbd") {
        text = format!("`{text}`");
    }
    if has("strong") {
        text = format!("**{text}**");
    }
    if has("em") {
        text = format!("*{text}*");
    }
    if has("s") {
        text = format!("~~{text}~~");
    }
    text
}

fn note_unchanged(existing: &notes::Model, imported: &ImportedNote, want_fmt: &str) -> bool {
    existing.deleted_at.is_none()
        && existing.format == want_fmt
        && existing.title == imported.title
        && existing.body == imported.body
        && existing.tags_list() == imported.meta.tags
        && existing.parent_note_id == imported.meta.parent_note_id
}

async fn persist_notes(
    db: &DatabaseConnection,
    docs: Vec<PreparedNote>,
    opts: &ImportOptions,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let org = opts.organization_id;
    let author = opts.actor_user_id;

    if opts.dry_run {
        let tx = db.begin().await?;
        let mut seen_ids = HashSet::new();
        for doc in &docs {
            let note_id = doc.imported.meta.id.unwrap_or_else(Uuid::new_v4);
            if !seen_ids.insert(note_id) {
                summary
                    .warnings
                    .push(format!("跳过重复文档 ID（{}）", doc.imported.title));
                continue;
            }
            let existing = notes::Entity::find_by_id(note_id)
                .filter(notes::Column::OrganizationId.eq(org))
                .one(&tx)
                .await?;
            match existing {
                Some(ref m) if note_unchanged(m, &doc.imported, doc.format) => {
                    summary.skipped_existing += 1;
                }
                Some(m) => {
                    let mut am: notes::ActiveModel = m.clone().into();
                    am.title = Set(doc.imported.title.clone());
                    am.format = Set(doc.format.into());
                    am.body = Set(doc.imported.body.clone());
                    am.body_plain =
                        Set(engine::plain_text(&doc.imported.body, &doc.imported.title));
                    am.tags = Set(serde_json::json!(doc.imported.meta.tags));
                    am.parent_note_id = Set(doc.imported.meta.parent_note_id);
                    am.deleted_at = Set(None);
                    am.update(&tx).await?;
                    if m.body != doc.imported.body {
                        summary.note_revisions_created += 1;
                    }
                }
                None => {
                    let now = Some(Utc::now().naive_utc());
                    notes::ActiveModel {
                        id: Set(note_id),
                        organization_id: Set(org),
                        author_id: Set(author),
                        visibility: Set(doc.imported.meta.visibility.clone()),
                        title: Set(doc.imported.title.clone()),
                        slug: Set(Some(slugify(&doc.imported.title))),
                        format: Set(doc.format.into()),
                        body: Set(doc.imported.body.clone()),
                        body_plain: Set(engine::plain_text(
                            &doc.imported.body,
                            &doc.imported.title,
                        )),
                        project_id: Set(None),
                        task_id: Set(None),
                        time_entry_id: Set(None),
                        parent_note_id: Set(doc.imported.meta.parent_note_id),
                        pinned: Set(false),
                        archived: Set(false),
                        tags: Set(serde_json::json!(doc.imported.meta.tags)),
                        auto_extract_tasks: Set(doc.imported.meta.auto_extract_tasks),
                        created_at: Set(now),
                        updated_at: Set(now),
                        sync_seq: Set(0),
                        sync_version: Set(1),
                        deleted_at: Set(None),
                        last_modified_by: Set(None),
                        last_device_id: Set(None),
                    }
                    .insert(&tx)
                    .await?;
                    summary.notes_created += 1;
                    summary.note_revisions_created += 1;
                }
            }
        }
        tx.rollback().await?;
        return Ok(());
    }

    let tx = db.begin().await?;
    let mut touched: Vec<(Id, &str, &str)> = Vec::new();
    let mut any_changed = false;
    let mut seen_ids = HashSet::new();

    for doc in &docs {
        let note_id = doc.imported.meta.id.unwrap_or_else(Uuid::new_v4);
        if !seen_ids.insert(note_id) {
            summary
                .warnings
                .push(format!("跳过重复文档 ID（{}）", doc.imported.title));
            continue;
        }
        let existing = notes::Entity::find_by_id(note_id)
            .filter(notes::Column::OrganizationId.eq(org))
            .one(&tx)
            .await?;

        let saved_id = match existing {
            Some(ref m) if note_unchanged(m, &doc.imported, doc.format) => {
                summary.skipped_existing += 1;
                m.id
            }
            Some(m) => {
                any_changed = true;
                let body_changed = m.body != doc.imported.body;
                let updated =
                    NotesService::upsert_imported_note_tx(&tx, &doc.imported, org, author).await?;
                if updated.parent_note_id != doc.imported.meta.parent_note_id
                    || updated.format != doc.format
                {
                    let mut am: notes::ActiveModel = updated.into();
                    am.parent_note_id = Set(doc.imported.meta.parent_note_id);
                    am.format = Set(doc.format.into());
                    am.update(&tx).await?;
                }
                if body_changed {
                    summary.note_revisions_created += 1;
                }
                note_id
            }
            None => {
                any_changed = true;
                let created =
                    NotesService::upsert_imported_note_tx(&tx, &doc.imported, org, author).await?;
                if created.format != doc.format {
                    let mut am: notes::ActiveModel = created.clone().into();
                    am.format = Set(doc.format.into());
                    am.update(&tx).await?;
                }
                summary.notes_created += 1;
                summary.note_revisions_created += 1;
                created.id
            }
        };
        if doc.format != "folder" {
            touched.push((
                saved_id,
                doc.imported.title.as_str(),
                doc.imported.body.as_str(),
            ));
        }
    }

    if any_changed && !touched.is_empty() {
        let _ = NotesService::refresh_note_links_batch_tx(&tx, org, &touched).await?;
    }
    tx.commit().await?;

    Ok(())
}
