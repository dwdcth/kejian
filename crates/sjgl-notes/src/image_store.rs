//! 笔记内图片存储与安全校验。
//!
//! 仅允许基于魔数（magic bytes）识别的 PNG / JPEG / GIF / WebP 位图，
//! 拒绝 SVG / HTML / 空文件 / 超限文件（防 XSS 与 DoS）。存储路径经
//! `sjgl_core::storage::Storage` 的 `"local"` 磁盘落盘，URL 解析端严格
//! 拒绝路径穿越（CWE-22）。

use sjgl_core::error::{SjglError, SjglResult};
use sjgl_core::storage::Storage;
use sjgl_core::Id;

/// 单张笔记图片最大字节数（8 MiB）。
pub const MAX_NOTE_IMAGE_BYTES: usize = 8 * 1024 * 1024;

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
) -> SjglResult<(String, &'static str)> {
    if bytes.is_empty() {
        return Err(SjglError::BadRequest("图片内容不能为空".to_string()));
    }
    if bytes.len() > MAX_NOTE_IMAGE_BYTES {
        return Err(SjglError::BadRequest(format!(
            "图片大小超过上限（最大 {} MiB）",
            MAX_NOTE_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    let (ext, mime) = detect_image_ext(bytes).ok_or_else(|| {
        SjglError::BadRequest("不支持的图片格式，仅支持 PNG/JPEG/GIF/WebP".to_string())
    })?;

    let rel = format!("{org_id}/notes/{}.{ext}", uuid::Uuid::new_v4().simple());
    storage
        .put("local", &rel, bytes)
        .map_err(SjglError::Internal)?;

    Ok((format!("/storage/local/{rel}"), mime))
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
