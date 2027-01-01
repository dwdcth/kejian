//! 笔记外链图片（HTTP/HTTPS）安全拉取、格式归一化、本地入库与磁盘缓存。
//!
//! 安全边界（方案 A，与 Web 端及主流桌面笔记一致）：
//! - 仅允许 `http://` / `https://` 协议，拒绝含 `user:pass@` 凭据、空白/控制字符或空主机名的 URL；不拦截局域网/NAS/代理 TUN `fake-ip`/`.local`；
//! - 禁用 reqwest 自动重定向，手动逐跳（最多 5 跳）复验 URL 协议与格式；
//! - 流式读取响应并硬截断于 12 MiB（15 秒超时），防大包/无限流 OOM；
//! - 入库前严格校验位图魔数（或光栅化 SVG / 转码 BMP/ICO/TIFF/超 8 MiB 位图），拒绝 HTML/JSON/文本；
//! - 入库文件名确定性幂等（`remote-{sha256_24}.{ext}`），支持跨设备同步与零重复下载。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use kejian_core::storage::Storage;
use kejian_core::Id;
use kejian_notes::image_store::{
    detect_image_ext, save_note_image_with_name, MAX_NOTE_IMAGE_BYTES,
};
use sha2::{Digest, Sha256};

const MAX_REMOTE_URL_LEN: usize = 2048;
const MAX_REMOTE_REDIRECTS: usize = 5;
const MAX_REMOTE_FETCH_BYTES: usize = 12 * 1024 * 1024;
const REMOTE_FETCH_TIMEOUT_SECS: u64 = 15;
const REMOTE_USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 判断 URL 是否为格式合法的 `http://` 或 `https://` 外链图片地址。
pub fn is_remote_image_url(url: &str) -> bool {
    if url.is_empty() || url.len() > MAX_REMOTE_URL_LEN {
        return false;
    }
    let bytes = url.as_bytes();
    let is_http = bytes
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
        || bytes
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"));
    if !is_http {
        return false;
    }
    !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// 校验外链图片 URL 协议、无账号凭据且包含非空主机名（兼容局域网/NAS/代理/本机地址）。
pub fn validate_remote_image_url(raw: &str) -> Result<reqwest::Url, String> {
    if !is_remote_image_url(raw) {
        return Err("无效的外链图片 URL".to_string());
    }
    let parsed = reqwest::Url::parse(raw).map_err(|e| format!("解析 URL 失败：{e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("仅支持 http/https 外链图片".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("禁止使用含账号凭据的 URL".to_string());
    }
    if parsed.host_str().filter(|h| !h.is_empty()).is_none() {
        return Err("外链 URL 缺少主机名".to_string());
    }
    Ok(parsed)
}

/// 返回 URL 的 SHA-256 小写十六进制摘要（64 字符）。
pub fn remote_url_hash_hex(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 默认本机外链图片磁盘缓存目录：`<数据目录>/cache/remote_images`。
pub fn default_cache_dir() -> PathBuf {
    kejian_core::config::data_dir()
        .join("cache")
        .join("remote_images")
}

fn cache_file_path(cache_dir: &Path, url: &str) -> PathBuf {
    let h = remote_url_hash_hex(url);
    cache_dir.join(format!("{}.img", &h[..32]))
}

/// 读取本机外链图片磁盘缓存。
pub fn read_cached_remote_image(cache_dir: &Path, url: &str) -> Option<Vec<u8>> {
    let path = cache_file_path(cache_dir, url);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_REMOTE_FETCH_BYTES as u64 {
        return None;
    }
    std::fs::read(path).ok()
}

/// 原子写入本机外链图片磁盘缓存。
pub fn write_cached_remote_image(cache_dir: &Path, url: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() || bytes.len() > MAX_REMOTE_FETCH_BYTES {
        return Err("外链图片缓存字节数越界".to_string());
    }
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("创建外链缓存目录失败：{e}"))?;
    let target = cache_file_path(cache_dir, url);
    let tmp = target.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入外链临时缓存失败：{e}"))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("落盘外链缓存失败：{e}")
    })?;
    Ok(())
}

/// 清理指定缓存目录内的 `.img` 与 `.tmp*` 文件，返回 `(删除文件数, 释放字节数)`。
pub fn clear_remote_image_cache(cache_dir: &Path) -> (usize, u64) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return (0, 0);
    };
    let mut removed_files = 0usize;
    let mut freed_bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.ends_with(".img") || name.contains(".tmp.") {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                removed_files += 1;
                freed_bytes = freed_bytes.saturating_add(size);
            }
        }
    }
    (removed_files, freed_bytes)
}

/// 探测该外链 URL 是否已按确定性文件名 `remote-{hash24}.{ext}` 持久化进当前组织图库。
pub fn find_existing_persisted_remote_image(
    storage: &Storage,
    org_id: Id,
    url: &str,
) -> Option<(String, Vec<u8>)> {
    let hash = remote_url_hash_hex(url);
    let stem = &hash[..24];
    for ext in ["png", "jpg", "webp", "gif"] {
        let rel = format!("{org_id}/notes/remote-{stem}.{ext}");
        if let Ok(bytes) = storage.get("local", &rel)
            && !bytes.is_empty()
        {
            return Some((format!("/storage/local/{rel}"), bytes));
        }
    }
    None
}

fn looks_like_svg_or_svgz(bytes: &[u8], url_hint: &str) -> bool {
    let hint_path = url_hint
        .split(['?', '#'])
        .next()
        .unwrap_or(url_hint)
        .to_ascii_lowercase();
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return hint_path.ends_with(".svgz") || hint_path.ends_with(".svg");
    }
    let trimmed = bytes
        .strip_prefix(b"\xEF\xBB\xBF")
        .unwrap_or(bytes);
    let head_len = trimmed.len().min(512);
    let head = String::from_utf8_lossy(&trimmed[..head_len])
        .trim_start()
        .to_ascii_lowercase();
    head.starts_with("<svg")
        || (head.starts_with("<?xml") && head.contains("<svg"))
        || (head.starts_with("<!--") && head.contains("<svg"))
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
    reader.decode().map_err(|e| format!("外链图片解码失败：{e}"))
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

/// 校验并归一化下载到的外链图片字节（仅输出安全的 `png`/`jpg`/`gif`/`webp`，≤ 8 MiB）。
pub fn normalize_remote_image(
    raw_bytes: &[u8],
    url_hint: &str,
) -> Result<(&'static str, Vec<u8>), String> {
    if raw_bytes.is_empty() {
        return Err("外链图片内容为空".to_string());
    }
    if raw_bytes.len() > MAX_REMOTE_FETCH_BYTES {
        return Err("外链图片超过 12 MiB 下载上限".to_string());
    }
    if let Some((ext, _)) = detect_image_ext(raw_bytes) {
        if raw_bytes.len() <= MAX_NOTE_IMAGE_BYTES {
            return Ok((ext, raw_bytes.to_vec()));
        }
        let fmt = match ext {
            "png" => image::ImageFormat::Png,
            "jpg" => image::ImageFormat::Jpeg,
            "gif" => image::ImageFormat::Gif,
            "webp" => image::ImageFormat::WebP,
            _ => return Err(format!("不支持的外链大图格式：{ext}")),
        };
        let img = decode_raster_bounded(raw_bytes, fmt)?;
        return Ok(("png", encode_dynamic_to_png_bounded(img)?));
    }
    if looks_like_svg_or_svgz(raw_bytes, url_hint) {
        if let Ok(b) = kejian_notes::rasterize_svg_bytes_to_png(raw_bytes, 1600.0, 1600.0, 2.0)
            && b.len() <= MAX_NOTE_IMAGE_BYTES
        {
            return Ok(("png", b));
        }
        let b = kejian_notes::rasterize_svg_bytes_to_png(raw_bytes, 1280.0, 1280.0, 1.0)?;
        if b.len() <= MAX_NOTE_IMAGE_BYTES {
            return Ok(("png", b));
        }
        return Err("SVG 光栅化后仍超过 8 MiB 上限".to_string());
    }
    if let Ok(fmt) = image::guess_format(raw_bytes)
        && matches!(
            fmt,
            image::ImageFormat::Bmp | image::ImageFormat::Ico | image::ImageFormat::Tiff
        )
    {
        let img = decode_raster_bounded(raw_bytes, fmt)?;
        return Ok(("png", encode_dynamic_to_png_bounded(img)?));
    }
    Err("响应内容不是受支持的图片格式（可能为 HTML 登录页或防盗链提示）".to_string())
}

/// 按确定性幂等文件名 `remote-{sha256_24}.{ext}` 将归一化图片持久化到当前组织图库。
pub fn persist_remote_image_to_library(
    storage: &Storage,
    org_id: Id,
    url: &str,
    ext: &str,
    bytes: &[u8],
) -> Result<String, String> {
    let hash = remote_url_hash_hex(url);
    let filename = format!("remote-{}.{ext}", &hash[..24]);
    let (local_url, _) = save_note_image_with_name(storage, org_id, &filename, bytes)
        .map_err(|e| format!("外链图片入库失败：{e}"))?;
    Ok(local_url)
}

fn shared_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(REMOTE_FETCH_TIMEOUT_SECS))
                .user_agent(REMOTE_USER_AGENT)
                .build()
                .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 下载外链图片字节（逐跳校验协议与格式、防盗链同源 Referer 重试一次、流式限长 12 MiB）。
pub async fn fetch_remote_image_bytes(url: &str) -> Result<Vec<u8>, String> {
    let client = shared_client()?;
    let mut current_url = url.to_string();
    for _hop in 0..=MAX_REMOTE_REDIRECTS {
        let parsed = validate_remote_image_url(&current_url)?;

        let mut resp = client
            .get(parsed.clone())
            .header(
                reqwest::header::ACCEPT,
                "image/webp,image/png,image/jpeg,image/gif,*/*;q=0.8",
            )
            .send()
            .await
            .map_err(|e| format!("下载外链图片失败：{e}"))?;
        let status = resp.status();

        if matches!(status.as_u16(), 403 | 404 | 418)
            && let Some(host) = parsed.host_str()
        {
            let referer = format!("{}://{host}/", parsed.scheme());
            resp = client
                .get(parsed.clone())
                .header(
                    reqwest::header::ACCEPT,
                    "image/webp,image/png,image/jpeg,image/gif,*/*;q=0.8",
                )
                .header(reqwest::header::REFERER, referer)
                .send()
                .await
                .map_err(|e| format!("重试下载外链图片失败：{e}"))?;
        }
        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "重定向响应缺少 Location".to_string())?;
            let next = parsed
                .join(loc)
                .map_err(|e| format!("解析重定向地址失败：{e}"))?;
            current_url = next.to_string();
            continue;
        }
        if !status.is_success() {
            return Err(format!("外链图片 HTTP 状态异常：{status}"));
        }
        if let Some(cl) = resp.content_length()
            && cl > MAX_REMOTE_FETCH_BYTES as u64
        {
            return Err("外链图片声明大小超过 12 MiB 上限".to_string());
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("读取外链图片流失败：{e}"))?
        {
            if buf.len().saturating_add(chunk.len()) > MAX_REMOTE_FETCH_BYTES {
                return Err("外链图片超过 12 MiB 下载上限".to_string());
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            return Err("外链图片响应为空".to_string());
        }
        return Ok(buf);
    }
    Err("外链图片重定向次数过多".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kejian_core::storage::StorageDisk;

    const MIN_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00\x00\x02\x00\x01\xe5'\xde\xfc\x00\x00\x00\x00IEND\xaeB`\x82";

    fn encode_tiny_webp() -> Vec<u8> {
        use image::ImageEncoder;
        let rgb = vec![12u8, 120, 210, 12, 120, 210, 12, 120, 210, 12, 120, 210];
        let mut out = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut out)
            .write_image(&rgb, 2, 2, image::ExtendedColorType::Rgb8)
            .expect("encode webp");
        out
    }

    #[test]
    fn url_validation_guards_work() {
        assert!(is_remote_image_url("https://cdn.example.com/img/1.png"));
        assert!(is_remote_image_url("HTTP://example.com/a.webp"));
        assert!(!is_remote_image_url("/storage/local/org/notes/a.png"));
        assert!(!is_remote_image_url("file:///etc/passwd"));
        assert!(!is_remote_image_url("javascript:alert(1)"));
        assert!(!is_remote_image_url("data:image/png;base64,aaaa"));
        assert!(!is_remote_image_url("https://example.com/bad url.png"));
        assert!(!is_remote_image_url("https://example.com/\n.png"));

        // 方案 A：公网、局域网、Tailscale、.local、本机图床均放行
        for allowed in [
            "https://cdn.example.com/img/1.png",
            "http://192.168.1.10:9000/a.png",
            "http://100.64.0.1/a.png",
            "http://nas.local/a.webp",
            "http://127.0.0.1:8788/a.png",
            "http://localhost:8080/a.png",
        ] {
            assert!(
                validate_remote_image_url(allowed).is_ok(),
                "expected allowed URL: {allowed}"
            );
        }

        // 协议、凭据、格式与空主机名仍严格拦截
        for blocked in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:image/png;base64,AAAA",
            "http://user:pass@example.com/a.png",
            "https://user@example.com/a.png",
            "https://example.com/has space.png",
            "https://example.com/ctrl\tchar.png",
            "http://",
            "http://:80/no-host.png",
        ] {
            assert!(
                validate_remote_image_url(blocked).is_err(),
                "expected blocked URL: {blocked}"
            );
        }
    }

    #[test]
    fn disk_cache_normalize_and_library_persist_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache_dir = tmp.path().join("cache");
        let url = "https://cdn.example.com/img/4/4366/4366615/sample.png";

        // 磁盘缓存读写与清理
        assert!(read_cached_remote_image(&cache_dir, url).is_none());
        write_cached_remote_image(&cache_dir, url, MIN_PNG).expect("write cache");
        assert_eq!(read_cached_remote_image(&cache_dir, url).as_deref(), Some(MIN_PNG));
        let (removed, freed) = clear_remote_image_cache(&cache_dir);
        assert_eq!(removed, 1);
        assert_eq!(freed, MIN_PNG.len() as u64);
        assert!(read_cached_remote_image(&cache_dir, url).is_none());

        // 格式归一化（PNG、WebP 放行，HTML 拦截）
        let (ext_p, bytes_p) = normalize_remote_image(MIN_PNG, url).expect("normalize png");
        assert_eq!(ext_p, "png");
        assert_eq!(bytes_p, MIN_PNG);
        let webp = encode_tiny_webp();
        let (ext_w, bytes_w) = normalize_remote_image(&webp, "https://e.com/x.webp").expect("normalize webp");
        assert_eq!(ext_w, "webp");
        assert_eq!(bytes_w, webp);
        assert!(normalize_remote_image(b"<html>403 Forbidden</html>", url).is_err());

        // 入库幂等复用
        let storage = Storage {
            local_disk: StorageDisk::Local {
                root: tmp.path().join("storage"),
            },
            public_disk: StorageDisk::Local {
                root: tmp.path().join("public"),
            },
            private_disk: StorageDisk::Local {
                root: tmp.path().join("private"),
            },
        };
        let org_id = uuid::Uuid::new_v4();
        assert!(find_existing_persisted_remote_image(&storage, org_id, url).is_none());
        let local_url = persist_remote_image_to_library(&storage, org_id, url, ext_p, &bytes_p)
            .expect("persist remote image");
        assert!(local_url.starts_with(&format!("/storage/local/{org_id}/notes/remote-")));
        assert!(local_url.ends_with(".png"));
        let (found_url, found_bytes) =
            find_existing_persisted_remote_image(&storage, org_id, url).expect("reuse existing");
        assert_eq!(found_url, local_url);
        assert_eq!(found_bytes, MIN_PNG);
    }
}
