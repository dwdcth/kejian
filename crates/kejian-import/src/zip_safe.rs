//! Safe ZIP reading helpers guarding against Zip Slip, symlinks, and Zip Bombs.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};

use kejian_core::{KejianError, KejianResult};
use zip::ZipArchive;

/// Maximum number of entries accepted from a single ZIP archive.
pub const MAX_ENTRIES: usize = 10_000;
/// Maximum cumulative uncompressed byte size across all entries (128 MiB).
pub const MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum uncompressed byte size for any single entry (32 MiB).
pub const MAX_SINGLE_ENTRY_BYTES: u64 = 32 * 1024 * 1024;

const UNIX_FILE_TYPE_MASK: u32 = 0o170000;
const UNIX_SYMLINK_MODE: u32 = 0o120000;

/// Validated archive entry (regular file only, relative normalized path).
#[derive(Debug, Clone)]
pub struct SafeZipEntry {
    /// Forward-slash normalized relative path (e.g. `clients.csv` or `dir/doc.sy`).
    pub name: String,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Validate a ZIP entry name against Zip Slip and malformed path patterns.
///
/// Rejects empty names, null bytes, leading `/` or `\`, Windows drive prefixes
/// (`C:...`), and any `..` path component.
pub fn validate_entry_name(raw_name: &str) -> KejianResult<String> {
    if raw_name.is_empty() {
        return Err(KejianError::BadRequest("ZIP 条目名为空".into()));
    }
    if raw_name.contains('\0') {
        return Err(KejianError::BadRequest("ZIP 条目名包含空字节".into()));
    }
    if raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return Err(KejianError::BadRequest(format!(
            "ZIP 条目包含非法绝对路径：{raw_name}"
        )));
    }
    // Check Windows drive prefix such as "C:" or "C:\foo".
    let bytes = raw_name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(KejianError::BadRequest(format!(
            "ZIP 条目包含非法盘符路径：{raw_name}"
        )));
    }

    let normalized = raw_name.replace('\\', "/");
    let path = Path::new(&normalized);
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() {
                    continue;
                }
                parts.push(s.into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(KejianError::BadRequest(format!(
                    "ZIP 条目包含非法父目录跳转：{raw_name}"
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(KejianError::BadRequest(format!(
                    "ZIP 条目包含非法绝对路径：{raw_name}"
                )));
            }
        }
    }

    if parts.is_empty() {
        // Bare "." or similar; directories are filtered before calling when trailing `/`.
        return Err(KejianError::BadRequest(format!(
            "ZIP 条目路径无效：{raw_name}"
        )));
    }
    Ok(parts.join("/"))
}

/// Check Unix mode bits to reject symlinks even when compressed metadata lies.
pub fn ensure_not_symlink(raw_name: &str, unix_mode: Option<u32>) -> KejianResult<()> {
    if let Some(mode) = unix_mode
        && (mode & UNIX_FILE_TYPE_MASK) == UNIX_SYMLINK_MODE
    {
        return Err(KejianError::BadRequest(format!(
            "ZIP 条目禁止符号链接：{raw_name}"
        )));
    }
    Ok(())
}

/// Read all regular files from an in-memory ZIP archive with strict Zip Slip,
/// symlink, entry count, single-entry size, and total uncompressed size guards.
pub fn read_zip_entries(data: &[u8]) -> KejianResult<Vec<SafeZipEntry>> {
    read_zip_entries_with_limits(data, MAX_ENTRIES, MAX_SINGLE_ENTRY_BYTES, MAX_TOTAL_BYTES)
}

/// Same as [`read_zip_entries`] with configurable limits (used in tests and specialized checks).
pub fn read_zip_entries_with_limits(
    data: &[u8],
    max_entries: usize,
    max_single_bytes: u64,
    max_total_bytes: u64,
) -> KejianResult<Vec<SafeZipEntry>> {
    let cursor = Cursor::new(data);
    let mut archive = ZipArchive::new(cursor)
        .map_err(|e| KejianError::BadRequest(format!("Invalid ZIP: {e}")))?;

    if archive.len() > max_entries {
        return Err(KejianError::BadRequest(format!(
            "ZIP 条目数量超过上限（{} > {}）",
            archive.len(),
            max_entries
        )));
    }

    let mut total_bytes: u64 = 0;
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for idx in 0..archive.len() {
        let file = archive
            .by_index(idx)
            .map_err(|e| KejianError::BadRequest(format!("读取 ZIP 条目 #{idx} 失败：{e}")))?;
        let raw_name = file.name().to_string();
        ensure_not_symlink(&raw_name, file.unix_mode())?;
        if file.is_symlink() {
            return Err(KejianError::BadRequest(format!(
                "ZIP 条目禁止符号链接：{raw_name}"
            )));
        }

        // Validate directory entry names too so malicious dir paths cannot slip through.
        let is_dir = file.is_dir() || raw_name.ends_with('/') || raw_name.ends_with('\\');
        if is_dir {
            let trimmed = raw_name.trim_end_matches(['/', '\\']);
            if !trimmed.is_empty() {
                let _ = validate_entry_name(trimmed)?;
            }
            continue;
        }

        let name = validate_entry_name(&raw_name)?;
        if !seen_names.insert(name.clone()) {
            return Err(KejianError::BadRequest(format!(
                "ZIP 包含重复条目路径：{name}"
            )));
        }

        // Bounded read prevents decompression bombs even when header sizes are forged.
        let remaining = max_total_bytes.saturating_sub(total_bytes);
        let read_limit = max_single_bytes.min(remaining);
        let cap = read_limit.saturating_add(1);
        let mut buf = Vec::new();
        file.take(cap)
            .read_to_end(&mut buf)
            .map_err(|e| KejianError::BadRequest(format!("解压 ZIP 条目 \"{name}\" 失败：{e}")))?;

        let read_len = buf.len() as u64;
        if read_len > max_single_bytes {
            return Err(KejianError::BadRequest(format!(
                "ZIP 条目 \"{name}\" 解压大小超过单文件上限（{max_single_bytes} 字节）"
            )));
        }
        total_bytes = total_bytes.saturating_add(read_len);
        if total_bytes > max_total_bytes {
            return Err(KejianError::BadRequest(format!(
                "ZIP 解压总大小超过上限（{max_total_bytes} 字节）"
            )));
        }

        let path = PathBuf::from(&name);
        out.push(SafeZipEntry { name, path, bytes: buf });
    }

    Ok(out)
}

/// Convert validated entries into a lookup map keyed by normalized relative path.
pub fn read_zip_map(data: &[u8]) -> KejianResult<HashMap<String, Vec<u8>>> {
    let entries = read_zip_entries(data)?;
    Ok(entries.into_iter().map(|e| (e.name, e.bytes)).collect())
}
