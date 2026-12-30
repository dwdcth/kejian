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
}
