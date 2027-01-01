//! 笔记内图片存储与安全校验。
//!
//! 仅允许基于魔数（magic bytes）识别的 PNG / JPEG / GIF / WebP 位图，
//! 拒绝 SVG / HTML / 空文件 / 超限文件（防 XSS 与 DoS）。存储路径经
//! `kejian_core::storage::Storage` 的 `"local"` 磁盘落盘，URL 解析端严格
//! 拒绝路径穿越（CWE-22）。

use kejian_core::error::{KejianError, KejianResult};
use kejian_core::storage::Storage;
use kejian_core::Id;

/// 单张笔记图片最大字节数（8 MiB）。
pub const MAX_NOTE_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// 单个通用笔记附件最大字节数（50 MiB）。
pub const MAX_NOTE_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;

/// 仅凭魔数嗅探图片格式，返回 `(扩展名, MIME)`。
///
/// 严格拒绝 SVG、HTML、纯文本、空字节及未知二进制内容。
pub fn detect_image_ext(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("png", "image/png"));
    }
    if bytes.starts_with(b"\xFF\xD8\xFF") {
        return Some(("jpg", "image/jpeg"));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(("gif", "image/gif"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("webp", "image/webp"));
    }
    None
}

/// 校验并持久化笔记图片到 `local` 磁盘，返回 `(访问URL, MIME)`。
///
/// 存储相对路径格式：`{org_id}/notes/{uuid}.{ext}`，返回值 URL 形如
/// `/storage/local/{org_id}/notes/{uuid}.{ext}`。
pub fn save_note_image(
    storage: &Storage,
    org_id: Id,
    bytes: &[u8],
) -> KejianResult<(String, &'static str)> {
    if bytes.is_empty() {
        return Err(KejianError::BadRequest("图片内容不能为空".to_string()));
    }
    if bytes.len() > MAX_NOTE_IMAGE_BYTES {
        return Err(KejianError::BadRequest(format!(
            "图片大小超过上限（最大 {} MiB）",
            MAX_NOTE_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    let (ext, mime) = detect_image_ext(bytes).ok_or_else(|| {
        KejianError::BadRequest("不支持的图片格式，仅支持 PNG/JPEG/GIF/WebP".to_string())
    })?;

    let rel = format!("{org_id}/notes/{}.{ext}", uuid::Uuid::new_v4().simple());
    storage
        .put("local", &rel, bytes)
        .map_err(KejianError::Internal)?;

    Ok((format!("/storage/local/{rel}"), mime))
}

/// 校验笔记图片文件名安全性（禁止路径分隔符、`..`、NUL 与非白名单扩展名）。
pub fn is_safe_note_image_filename(filename: &str) -> bool {
    if filename.is_empty()
        || filename.len() > 128
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
    {
        return false;
    }
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty()
        || !stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return false;
    }
    matches!(ext, "png" | "jpg" | "gif" | "webp")
}

/// 按指定安全文件名校验并持久化笔记图片到 `local` 磁盘，用于跨设备幂等同步。
///
/// 会同时验证文件名安全性、魔数嗅探结果及两者扩展名一致。
pub fn save_note_image_with_name(
    storage: &Storage,
    org_id: Id,
    filename: &str,
    bytes: &[u8],
) -> KejianResult<(String, &'static str)> {
    if !is_safe_note_image_filename(filename) {
        return Err(KejianError::BadRequest("非法的图片文件名".to_string()));
    }
    if bytes.is_empty() {
        return Err(KejianError::BadRequest("图片内容不能为空".to_string()));
    }
    if bytes.len() > MAX_NOTE_IMAGE_BYTES {
        return Err(KejianError::BadRequest(format!(
            "图片大小超过上限（最大 {} MiB）",
            MAX_NOTE_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    let (ext, mime) = detect_image_ext(bytes).ok_or_else(|| {
        KejianError::BadRequest("不支持的图片格式，仅支持 PNG/JPEG/GIF/WebP".to_string())
    })?;
    let name_ext = filename.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if name_ext != ext {
        return Err(KejianError::BadRequest(format!(
            "图片扩展名与内容格式不匹配（期望 .{ext}）"
        )));
    }

    let rel = format!("{org_id}/notes/{filename}");
    storage
        .put("local", &rel, bytes)
        .map_err(KejianError::Internal)?;

    Ok((format!("/storage/local/{rel}"), mime))
}

/// 从笔记正文（Markdown 或 DocxXML）提取当前组织引用的全部安全图片文件名（保序去重）。
pub fn extract_note_image_filenames(body: &str, org_id: Id) -> Vec<String> {
    let prefix = format!("/storage/local/{org_id}/notes/");
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(idx) = rest.find(&prefix) {
        let after = &rest[idx + prefix.len()..];
        let name_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || *b == b'.')
            .count();
        let candidate = &after[..name_len];
        if is_safe_note_image_filename(candidate) && !out.iter().any(|x| x == candidate) {
            out.push(candidate.to_string());
        }
        rest = &after[name_len..];
    }
    out
}

/// 从 `/storage/local/<rel>` URL 提取安全的相对路径。
///
/// 拒绝空串、前导 `'/'`、反斜杠 `'\\'`、NUL 字节及任何 `..` 路径段。
pub fn storage_rel_from_url(url: &str) -> Option<&str> {
    let rel = url.strip_prefix("/storage/local/")?;
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        return None;
    }
    if rel.split('/').any(|seg| seg == "..") {
        return None;
    }
    Some(rel)
}

/// 归一化通用附件扩展名（仅保留小写 ASCII 字母数字，最长 16 位；空则退回 `"bin"`）。
pub fn sanitize_attachment_ext(raw_ext: &str) -> String {
    let cleaned: String = raw_ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() {
        "bin".to_string()
    } else {
        cleaned
    }
}

/// 校验通用笔记附件文件名安全性（禁止路径分隔符、`..`、NUL 与非法字符）。
pub fn is_safe_note_attachment_filename(filename: &str) -> bool {
    if filename.is_empty()
        || filename.len() > 128
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
    {
        return false;
    }
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty()
        || !stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return false;
    }
    (1..=16).contains(&ext.len())
        && ext
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// 为通用附件返回安全的下载 MIME（HTML/SVG/XML/JS 等可执行内容一律返回 `application/octet-stream`）。
pub fn attachment_mime_for_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

/// 按安全文件名将通用附件持久化到 `local` 磁盘（`{org_id}/attachments/{filename}`）。
pub fn save_note_attachment_with_name(
    storage: &Storage,
    org_id: Id,
    filename: &str,
    bytes: &[u8],
) -> KejianResult<(String, &'static str)> {
    if !is_safe_note_attachment_filename(filename) {
        return Err(KejianError::BadRequest("非法的附件文件名".to_string()));
    }
    if bytes.is_empty() {
        return Err(KejianError::BadRequest("附件内容不能为空".to_string()));
    }
    if bytes.len() > MAX_NOTE_ATTACHMENT_BYTES {
        return Err(KejianError::BadRequest(format!(
            "附件大小超过上限（最大 {} MiB）",
            MAX_NOTE_ATTACHMENT_BYTES / (1024 * 1024)
        )));
    }
    let ext = filename.rsplit_once('.').map(|(_, e)| e).unwrap_or("bin");
    let rel = format!("{org_id}/attachments/{filename}");
    storage
        .put("local", &rel, bytes)
        .map_err(KejianError::Internal)?;
    Ok((format!("/storage/local/{rel}"), attachment_mime_for_ext(ext)))
}

/// 从笔记正文（Markdown 或 DocxXML）提取当前组织引用的全部安全附件文件名（保序去重）。
pub fn extract_note_attachment_filenames(body: &str, org_id: Id) -> Vec<String> {
    let prefix = format!("/storage/local/{org_id}/attachments/");
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(idx) = rest.find(&prefix) {
        let after = &rest[idx + prefix.len()..];
        let name_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || *b == b'.')
            .count();
        let candidate = &after[..name_len];
        if is_safe_note_attachment_filename(candidate) && !out.iter().any(|x| x == candidate) {
            out.push(candidate.to_string());
        }
        rest = &after[name_len..];
    }
    out
}

/// 从行内 Markdown 文本提取的图片引用（保持原文无损）。
#[derive(Debug, Clone, PartialEq)]
pub struct InlineMarkdownImage<'a> {
    pub byte_start: usize,
    pub byte_end: usize,
    pub url_start: usize,
    pub url_end: usize,
    pub alt: &'a str,
    pub url: &'a str,
    pub width_hint: Option<f32>,
}

fn is_escaped_at(s: &str, idx: usize) -> bool {
    let bytes = s.as_bytes();
    let mut backslashes = 0usize;
    let mut i = idx;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes % 2 == 1
}

fn split_alt_width_hint(alt: &str) -> (&str, Option<f32>) {
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let Some((clean, size)) = alt.rsplit_once('|') else {
        return (alt, None);
    };
    let (w, h) = size.split_once('x').map_or((size, None), |(w, h)| (w, Some(h)));
    if !digits(w) || h.is_some_and(|h| !digits(h)) {
        return (alt, None);
    }
    (clean.trim_end(), w.parse::<f32>().ok().filter(|v| *v > 0.0))
}

/// 解析从 `start` 字节位置开始的行内 Markdown 图片 `![alt](url ...)`。
///
/// 规则：
/// - `start` 处必须以 `![` 开头且前导反斜杠数量为偶数（忽略转义 `\![`）；
/// - `alt` 与目标区均禁止跨 `\n`；
/// - 支持 `<...>` 尖括号目标（含空格与括号）以及括号平衡的普通目标；
/// - 支持可选 `"title"` / `'title'` / `(title)`（空白分隔后）；
/// - 支持 Obsidian 风格 `alt|300` / `alt|300x200` 宽度提示；
/// - 空 URL 返回 `None`。
pub fn parse_inline_markdown_image_at(s: &str, start: usize) -> Option<InlineMarkdownImage<'_>> {
    if !s.is_char_boundary(start) || is_escaped_at(s, start) {
        return None;
    }
    let rest = s.get(start..)?.strip_prefix("![")?;
    let bytes = rest.as_bytes();
    let mut alt_end = None;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\n' {
            return None;
        }
        if bytes[i] == b']' && bytes[i + 1] == b'(' && !is_escaped_at(rest, i) {
            alt_end = Some(i);
            break;
        }
        i += 1;
    }
    let alt_end = alt_end?;
    let raw_alt = &rest[..alt_end];
    let after_open = &rest[alt_end + 2..];
    let tb = after_open.as_bytes();
    let mut k = 0usize;
    while k < tb.len() && (tb[k] == b' ' || tb[k] == b'\t') {
        k += 1;
    }
    if k >= tb.len() || tb[k] == b'\n' {
        return None;
    }

    let (url, url_rel_start, url_rel_end, mut pos) = if tb[k] == b'<' {
        let raw_start = k + 1;
        let mut p = raw_start;
        let mut found_end = None;
        while p < tb.len() {
            match tb[p] {
                b'\n' => return None,
                b'\\' if p + 1 < tb.len() => p += 2,
                b'<' => return None,
                b'>' => {
                    found_end = Some(p);
                    break;
                }
                _ => p += 1,
            }
        }
        let raw_end = found_end?;
        let raw = &after_open[raw_start..raw_end];
        let trimmed = raw.trim();
        let lead_ws = raw.len() - raw.trim_start().len();
        let u_start = raw_start + lead_ws;
        let u_end = u_start + trimmed.len();
        (trimmed, u_start, u_end, raw_end + 1)
    } else {
        let raw_start = k;
        let mut p = raw_start;
        let mut depth = 0usize;
        while p < tb.len() {
            match tb[p] {
                b'\n' => return None,
                b'\\' if p + 1 < tb.len() && tb[p + 1].is_ascii_punctuation() => p += 2,
                b'(' => {
                    depth += 1;
                    p += 1;
                }
                b')' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    p += 1;
                }
                b' ' | b'\t' if depth == 0 => break,
                _ => p += 1,
            }
        }
        if depth != 0 {
            return None;
        }
        let raw = &after_open[raw_start..p];
        let trimmed = raw.trim();
        let lead_ws = raw.len() - raw.trim_start().len();
        let u_start = raw_start + lead_ws;
        let u_end = u_start + trimmed.len();
        (trimmed, u_start, u_end, p)
    };

    if url.is_empty() {
        return None;
    }

    let ws_before = pos;
    while pos < tb.len() && (tb[pos] == b' ' || tb[pos] == b'\t') {
        pos += 1;
    }
    if pos >= tb.len() || tb[pos] == b'\n' {
        return None;
    }
    if tb[pos] != b')' {
        if pos == ws_before {
            return None;
        }
        let close_q = match tb[pos] {
            b'"' => b'"',
            b'\'' => b'\'',
            b'(' => b')',
            _ => return None,
        };
        pos += 1;
        let mut closed = false;
        while pos < tb.len() {
            if tb[pos] == b'\n' {
                return None;
            }
            if tb[pos] == b'\\' && pos + 1 < tb.len() {
                pos += 2;
                continue;
            }
            if tb[pos] == close_q {
                pos += 1;
                closed = true;
                break;
            }
            pos += 1;
        }
        if !closed {
            return None;
        }
        while pos < tb.len() && (tb[pos] == b' ' || tb[pos] == b'\t') {
            pos += 1;
        }
        if pos >= tb.len() || tb[pos] != b')' {
            return None;
        }
    }

    let dest_base = start + 2 + alt_end + 2;
    let byte_end = dest_base + pos + 1;
    let (alt, width_hint) = split_alt_width_hint(raw_alt);
    Some(InlineMarkdownImage {
        byte_start: start,
        byte_end,
        url_start: dest_base + url_rel_start,
        url_end: dest_base + url_rel_end,
        alt,
        url,
        width_hint,
    })
}

/// 扫描文本中全部非转义的行内 Markdown 图片（按出现顺序、互不重叠）。
pub fn find_inline_markdown_images(s: &str) -> Vec<InlineMarkdownImage<'_>> {
    if !s.contains("![") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = s[cursor..].find("![") {
        let start = cursor + rel;
        if let Some(img) = parse_inline_markdown_image_at(s, start) {
            cursor = img.byte_end;
            out.push(img);
        } else {
            cursor = start + 2;
        }
    }
    out
}

fn non_code_spans_in_line(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' && !is_escaped_at(line, i) {
            let mut run = 0usize;
            while i + run < bytes.len() && bytes[i + run] == b'`' {
                run += 1;
            }
            let delim = &bytes[i..i + run];
            let mut j = i + run;
            let mut close = None;
            while j < bytes.len() {
                if bytes[j] == b'`' {
                    let mut r2 = 0usize;
                    while j + r2 < bytes.len() && bytes[j + r2] == b'`' {
                        r2 += 1;
                    }
                    if r2 == run && &bytes[j..j + r2] == delim {
                        close = Some(j + r2);
                        break;
                    }
                    j += r2;
                } else {
                    j += 1;
                }
            }
            if let Some(end) = close {
                if i > seg_start {
                    spans.push((seg_start, i));
                }
                i = end;
                seg_start = end;
                continue;
            }
            i += run;
            continue;
        }
        i += 1;
    }
    if seg_start < bytes.len() {
        spans.push((seg_start, bytes.len()));
    }
    spans
}

fn collect_html_img_src_ranges(slice: &str, base: usize, from_url: &str, out: &mut Vec<(usize, usize)>) {
    let bytes = slice.as_bytes();
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"img")
            && matches!(bytes.get(i + 4), Some(b' ' | b'\t' | b'\r' | b'\n'))
        {
            let mut p = i + 4;
            let mut quote: Option<u8> = None;
            let mut tag_end = None;
            while p < bytes.len() {
                let b = bytes[p];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    tag_end = Some(p);
                    break;
                }
                p += 1;
            }
            let Some(end) = tag_end else {
                break;
            };
            // 解析属性列表中的 src="..." / src='...' / src=...
            let mut a = i + 4;
            while a < end {
                while a < end && bytes[a].is_ascii_whitespace() {
                    a += 1;
                }
                if a >= end || bytes[a] == b'/' {
                    break;
                }
                let name_start = a;
                while a < end
                    && (bytes[a].is_ascii_alphanumeric() || bytes[a] == b'-' || bytes[a] == b'_')
                {
                    a += 1;
                }
                let name = &slice[name_start..a];
                while a < end && bytes[a].is_ascii_whitespace() {
                    a += 1;
                }
                if a < end && bytes[a] == b'=' {
                    a += 1;
                    while a < end && bytes[a].is_ascii_whitespace() {
                        a += 1;
                    }
                    let (v_start, v_end) = if a < end && (bytes[a] == b'"' || bytes[a] == b'\'') {
                        let q = bytes[a];
                        let vs = a + 1;
                        let mut ve = vs;
                        while ve < end && bytes[ve] != q {
                            ve += 1;
                        }
                        a = (ve + 1).min(end);
                        (vs, ve)
                    } else {
                        let vs = a;
                        while a < end && !bytes[a].is_ascii_whitespace() && bytes[a] != b'/' {
                            a += 1;
                        }
                        (vs, a)
                    };
                    if name.eq_ignore_ascii_case("src") {
                        let raw = &slice[v_start..v_end];
                        let trimmed = raw.trim();
                        if trimmed == from_url || trimmed.replace("&amp;", "&") == from_url {
                            let lead = raw.len() - raw.trim_start().len();
                            out.push((base + v_start + lead, base + v_start + lead + trimmed.len()));
                        }
                    }
                }
            }
            i = end + 1;
            continue;
        }
        i += 1;
    }
}

fn rewrite_richtext_inline_image_url(
    rt: &mut fdl_core::model::RichText,
    from_url: &str,
    to_url: &str,
) -> bool {
    if !rt.text.contains("![") {
        return false;
    }
    let mut reps: Vec<(usize, usize, fdl_core::model::Marks)> = Vec::new();
    for (range, marks) in rt.spans() {
        if marks.code {
            continue;
        }
        let slice = &rt.text[range.clone()];
        if !slice.contains("![") {
            continue;
        }
        for img in find_inline_markdown_images(slice) {
            if img.url == from_url {
                reps.push((
                    range.start + img.url_start,
                    range.start + img.url_end,
                    marks.clone(),
                ));
            }
        }
    }
    if reps.is_empty() {
        return false;
    }
    for (us, ue, marks) in reps.into_iter().rev() {
        let mut ins = fdl_core::model::RichText::default();
        ins.push(to_url, marks);
        rt.replace(us..ue, &ins);
    }
    true
}

fn rewrite_blocks_image_url(
    blocks: &mut [fdl_core::model::Block],
    from_url: &str,
    to_url: &str,
) -> bool {
    let mut changed = false;
    for blk in blocks {
        match &mut blk.kind {
            fdl_core::model::BlockKind::Image { src, .. } => {
                if src == from_url {
                    *src = to_url.to_string();
                    changed = true;
                }
            }
            fdl_core::model::BlockKind::Code { .. } => {}
            fdl_core::model::BlockKind::Table(table) => {
                for row in &mut table.rows {
                    for cell in row {
                        if rewrite_blocks_image_url(&mut cell.blocks, from_url, to_url) {
                            changed = true;
                        }
                    }
                }
            }
            _ => {
                if rewrite_richtext_inline_image_url(&mut blk.text, from_url, to_url) {
                    changed = true;
                }
            }
        }
        if rewrite_blocks_image_url(&mut blk.children, from_url, to_url) {
            changed = true;
        }
    }
    changed
}

/// 无损改写笔记正文中的图片 URL（兼容 Markdown 与 DocxXML，严禁误改普通链接或代码段）。
///
/// 无匹配变更时返回 `None`。
pub fn rewrite_note_image_url(
    body: &str,
    format: kejian_core::enums::NoteFormat,
    from_url: &str,
    to_url: &str,
) -> Option<String> {
    if from_url.is_empty() || from_url == to_url {
        return None;
    }
    if format == kejian_core::enums::NoteFormat::Docxml || crate::engine::looks_like_docxml(body) {
        let mut doc = crate::engine::parse_docxml(body).ok()?;
        if rewrite_blocks_image_url(&mut doc.blocks, from_url, to_url) {
            return Some(crate::engine::render_docxml(&doc));
        }
        return None;
    }
    if !body.contains("![") && !body.to_ascii_lowercase().contains("<img") {
        return None;
    }
    let outside: std::collections::HashSet<usize> = crate::fence::lines_outside_fences(body)
        .into_iter()
        .map(|(idx, _)| idx)
        .collect();
    let mut out = String::with_capacity(body.len());
    let mut changed = false;
    for (line_idx, chunk) in body.split_inclusive('\n').enumerate() {
        if !outside.contains(&line_idx) {
            out.push_str(chunk);
            continue;
        }
        let mut reps: Vec<(usize, usize)> = Vec::new();
        for (ns, ne) in non_code_spans_in_line(chunk) {
            let slice = &chunk[ns..ne];
            let mut md_ranges = Vec::new();
            for img in find_inline_markdown_images(slice) {
                if img.url == from_url {
                    let r = (ns + img.url_start, ns + img.url_end);
                    md_ranges.push(r);
                    reps.push(r);
                }
            }
            if slice.contains('<') && slice.to_ascii_lowercase().contains("<img") {
                let mut html_reps = Vec::new();
                collect_html_img_src_ranges(slice, ns, from_url, &mut html_reps);
                for hr in html_reps {
                    if !md_ranges.iter().any(|&(ms, me)| hr.0 < me && hr.1 > ms) {
                        reps.push(hr);
                    }
                }
            }
        }
        if reps.is_empty() {
            out.push_str(chunk);
            continue;
        }
        reps.sort_by_key(|&(s, e)| (s, e));
        reps.dedup();
        // 按升序拼接，防重叠
        let mut line_out = String::with_capacity(chunk.len());
        let mut cursor = 0usize;
        for (s, e) in reps {
            if s < cursor || e > chunk.len() {
                continue;
            }
            line_out.push_str(&chunk[cursor..s]);
            line_out.push_str(to_url);
            cursor = e;
            changed = true;
        }
        line_out.push_str(&chunk[cursor..]);
        out.push_str(&line_out);
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kejian_core::storage::StorageDisk;

    const MIN_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00\x00\x02\x00\x01\xe5'\xde\xfc\x00\x00\x00\x00IEND\xaeB`\x82";

    #[test]
    fn filename_validation_and_named_save_work() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = Storage {
            local_disk: StorageDisk::Local {
                root: tmp.path().to_path_buf(),
            },
            public_disk: StorageDisk::Local {
                root: tmp.path().join("public"),
            },
            private_disk: StorageDisk::Local {
                root: tmp.path().join("private"),
            },
        };
        let org_id = uuid::Uuid::new_v4();

        assert!(is_safe_note_image_filename("abc123_def-4.png"));
        assert!(!is_safe_note_image_filename("../evil.png"));
        assert!(!is_safe_note_image_filename("sub/evil.png"));
        assert!(!is_safe_note_image_filename("evil.svg"));
        assert!(!is_safe_note_image_filename(".png"));
        assert!(!is_safe_note_image_filename("a..b.png"));

        let (url, mime) = save_note_image_with_name(&storage, org_id, "img1.png", MIN_PNG)
            .expect("save valid png");
        assert_eq!(url, format!("/storage/local/{org_id}/notes/img1.png"));
        assert_eq!(mime, "image/png");
        assert_eq!(
            storage.get("local", &format!("{org_id}/notes/img1.png")).unwrap(),
            MIN_PNG
        );
        // 扩展名与魔数不匹配应拒绝
        assert!(save_note_image_with_name(&storage, org_id, "img1.jpg", MIN_PNG).is_err());
        // 路径穿越应拒绝
        assert!(save_note_image_with_name(&storage, org_id, "../bad.png", MIN_PNG).is_err());
    }

    #[test]
    fn extract_filenames_handles_markdown_docxml_dedup_and_org_isolation() {
        let org_a = uuid::Uuid::new_v4();
        let org_b = uuid::Uuid::new_v4();
        let body = format!(
            "![a](/storage/local/{org_a}/notes/one.png)\n\
             <image src=\"/storage/local/{org_a}/notes/two_2.webp\"/>\n\
             repeat ![a2](/storage/local/{org_a}/notes/one.png)\n\
             other ![b](/storage/local/{org_b}/notes/other.png)\n\
             bad ![x](/storage/local/{org_a}/notes/bad.svg)\n\
             trav ![y](/storage/local/{org_a}/notes/../secret.png)"
        );
        let found = extract_note_image_filenames(&body, org_a);
        assert_eq!(found, vec!["one.png".to_string(), "two_2.webp".to_string()]);
    }

    #[test]
    fn attachment_helpers_validate_store_mime_and_extract() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = Storage {
            local_disk: StorageDisk::Local {
                root: tmp.path().to_path_buf(),
            },
            public_disk: StorageDisk::Local {
                root: tmp.path().join("public"),
            },
            private_disk: StorageDisk::Local {
                root: tmp.path().join("private"),
            },
        };
        let org_a = uuid::Uuid::new_v4();
        let org_b = uuid::Uuid::new_v4();

        assert_eq!(sanitize_attachment_ext(".PDF"), "pdf");
        assert_eq!(sanitize_attachment_ext("tar.gz!"), "targz");
        assert_eq!(sanitize_attachment_ext("..."), "bin");

        assert!(is_safe_note_attachment_filename("siyuan-abc123.pdf"));
        assert!(is_safe_note_attachment_filename("siyuan-abc123.7z"));
        assert!(is_safe_note_attachment_filename("siyuan-abc123.html"));
        assert!(!is_safe_note_attachment_filename("../evil.pdf"));
        assert!(!is_safe_note_attachment_filename("a/b.pdf"));
        assert!(!is_safe_note_attachment_filename("a.PDF"));
        assert!(!is_safe_note_attachment_filename(".pdf"));
        assert!(!is_safe_note_attachment_filename("a..b.pdf"));

        let (pdf_url, pdf_mime) =
            save_note_attachment_with_name(&storage, org_a, "doc_1.pdf", b"%PDF-1.4 ok")
                .expect("save pdf");
        assert_eq!(pdf_url, format!("/storage/local/{org_a}/attachments/doc_1.pdf"));
        assert_eq!(pdf_mime, "application/pdf");

        let (html_url, html_mime) =
            save_note_attachment_with_name(&storage, org_a, "page.html", b"<html>hi</html>")
                .expect("save html as octet-stream");
        assert_eq!(
            html_url,
            format!("/storage/local/{org_a}/attachments/page.html")
        );
        assert_eq!(html_mime, "application/octet-stream");
        assert_eq!(attachment_mime_for_ext("svg"), "application/octet-stream");
        assert_eq!(attachment_mime_for_ext("js"), "application/octet-stream");
        assert!(save_note_attachment_with_name(&storage, org_a, "empty.bin", b"").is_err());
        assert!(save_note_attachment_with_name(&storage, org_a, "../x.pdf", b"x").is_err());

        let resolved = storage
            .resolve_local_file("local", &format!("{org_a}/attachments/doc_1.pdf"))
            .expect("resolve local file");
        assert!(resolved.ends_with(format!("{org_a}/attachments/doc_1.pdf")));

        let body = format!(
            "[a](/storage/local/{org_a}/attachments/doc_1.pdf)\n\
             [b](/storage/local/{org_a}/attachments/page.html)\n\
             [dup](/storage/local/{org_a}/attachments/doc_1.pdf)\n\
             [other](/storage/local/{org_b}/attachments/other.zip)\n\
             [bad](/storage/local/{org_a}/attachments/../secret.pdf)"
        );
        assert_eq!(
            extract_note_attachment_filenames(&body, org_a),
            vec!["doc_1.pdf".to_string(), "page.html".to_string()]
        );
    }

    #[test]
    fn inline_markdown_image_parser_covers_common_and_edge_cases() {
        let s1 = "![](/storage/local/org/notes/a.webp)[https://example.com/u/demo](https://example.com/u/demo)";
        let imgs1 = find_inline_markdown_images(s1);
        assert_eq!(imgs1.len(), 1);
        assert_eq!(imgs1[0].alt, "");
        assert_eq!(imgs1[0].url, "/storage/local/org/notes/a.webp");
        assert_eq!(imgs1[0].width_hint, None);
        assert_eq!(&s1[imgs1[0].byte_end..], "[https://example.com/u/demo](https://example.com/u/demo)");

        let s2 = "前 ![](a.webp) 中 ![图|240x120](<./my dir/b (1).webp> \"标题 )\") 后";
        let imgs2 = find_inline_markdown_images(s2);
        assert_eq!(imgs2.len(), 2);
        assert_eq!(imgs2[0].url, "a.webp");
        assert_eq!(imgs2[1].alt, "图");
        assert_eq!(imgs2[1].url, "./my dir/b (1).webp");
        assert_eq!(imgs2[1].width_hint, Some(240.0));

        // 转义、空 URL、未闭合、跨行、缺空格尾随垃圾、单引号标题、嵌套括号
        assert!(find_inline_markdown_images(r"\![alt](a.webp)").is_empty());
        assert_eq!(find_inline_markdown_images(r"\\![alt](a.webp)").len(), 1);
        assert!(find_inline_markdown_images("![alt]()").is_empty());
        assert!(find_inline_markdown_images("![alt](a.webp").is_empty());
        assert!(find_inline_markdown_images("![a\nb](c.webp)").is_empty());
        assert!(find_inline_markdown_images("![a](<./x.webp>extra)").is_empty());
        let s3 = "![t](https://e.com/a_(1).webp 'sig') ![p](x.webp (paren))";
        let imgs3 = find_inline_markdown_images(s3);
        assert_eq!(imgs3.len(), 2);
        assert_eq!(imgs3[0].url, "https://e.com/a_(1).webp");
        assert_eq!(imgs3[1].url, "x.webp");
        assert_eq!(&s2[imgs2[1].url_start..imgs2[1].url_end], "./my dir/b (1).webp");
    }

    #[test]
    fn rewrite_note_image_url_updates_images_only_in_markdown_and_docxml() {
        let remote = "https://cdn.example.com/img/1.png?a=1&b=2";
        let local = "/storage/local/org1/notes/remote-0123456789abcdef01234567.png";
        let md = format!(
            "独立图\n![]({remote})\n\
             行内 ![]({remote})[原文链接]({remote})\n\
             表格 | ![图](<{remote}>) | `{remote}` |\n\
             HTML <img src=\"https://cdn.example.com/img/1.png?a=1&amp;b=2\" alt=\"h\">\n\
             ```md\n![]({remote})\n```\n"
        );
        let rewritten = rewrite_note_image_url(&md, kejian_core::enums::NoteFormat::Markdown, remote, local)
            .expect("should rewrite");
        assert!(rewritten.contains(&format!("![]({local})")));
        assert!(rewritten.contains(&format!("![图](<{local}>)")));
        assert!(rewritten.contains(&format!("<img src=\"{local}\" alt=\"h\">")));
        // 普通超链接、行内代码、代码块必须原样保留
        assert!(rewritten.contains(&format!("[原文链接]({remote})")));
        assert!(rewritten.contains(&format!("`{remote}`")));
        assert!(rewritten.contains(&format!("```md\n![]({remote})\n```")));
        assert_eq!(
            rewrite_note_image_url(&rewritten, kejian_core::enums::NoteFormat::Markdown, remote, local),
            None
        );

        // DocxXML 分支：改写独立图、表格图与行内图，跳过代码块
        let src_md = format!(
            "前缀 ![]({remote}) [链接]({remote})\n\n\
             ![图]({remote})\n\n\
             | 列 |\n| --- |\n| ![表图]({remote}) |\n\n\
             ```md\n![]({remote})\n```\n"
        );
        let xml = crate::engine::markdown_to_docxml(&src_md, "doc");
        let xml_rewritten =
            rewrite_note_image_url(&xml, kejian_core::enums::NoteFormat::Docxml, remote, local)
                .expect("should rewrite docxml");
        let doc = crate::engine::parse_docxml(&xml_rewritten).expect("parse rewritten xml");
        let mut saw_block_image = false;
        let mut saw_table_image = false;
        let mut saw_code_untouched = false;
        let mut saw_inline_image = false;
        for blk in &doc.blocks {
            match &blk.kind {
                fdl_core::model::BlockKind::Image { src, .. } => {
                    assert_eq!(src, local);
                    saw_block_image = true;
                }
                fdl_core::model::BlockKind::Table(table) => {
                    for row in &table.rows {
                        for cell in row {
                            for cb in &cell.blocks {
                                if let fdl_core::model::BlockKind::Image { src, .. } = &cb.kind {
                                    assert_eq!(src, local);
                                    saw_table_image = true;
                                } else if cb.text.text.contains(local) {
                                    assert!(!cb.text.text.contains(remote));
                                    saw_table_image = true;
                                }
                            }
                        }
                    }
                }
                fdl_core::model::BlockKind::Code { .. } => {
                    assert!(blk.text.text.contains(&format!("![]({remote})")));
                    assert!(!blk.text.text.contains(local));
                    saw_code_untouched = true;
                }
                _ => {
                    if blk.text.text.contains(local) {
                        saw_inline_image = true;
                    }
                }
            }
        }
        assert!(saw_block_image, "expected rewritten BlockKind::Image");
        assert!(saw_table_image, "expected rewritten table cell image");
        assert!(saw_code_untouched, "expected untouched BlockKind::Code");
        assert!(saw_inline_image, "expected rewritten inline image");
        let md_out = crate::engine::render_markdown(&doc);
        assert!(md_out.contains(&format!("[链接]({remote})")));
        assert_eq!(
            rewrite_note_image_url(&xml_rewritten, kejian_core::enums::NoteFormat::Docxml, remote, local),
            None
        );
    }
}
