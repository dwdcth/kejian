//! 存储抽象（`solidtime/rust/src/storage.rs` 迁入）。
//!
//! 磁盘：本地文件系统（默认，`<数据目录>/storage/app`）与 S3 兼容后端
//!（`object_store`，feature `storage-s3`，默认关——D11）。PHP disks:
//! local | public | private。含路径穿越防护（CWE-22）。

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum StorageDisk {
    Local { root: PathBuf },
    /// S3 兼容后端（`object_store` crate，`storage-s3` feature）。
    /// 配置：STORAGE_S3_BUCKET / STORAGE_S3_ENDPOINT / STORAGE_S3_*。
    #[cfg(feature = "storage-s3")]
    S3 {
        bucket: String,
        endpoint: Option<String>,
        access_key: String,
        secret_key: String,
        region: String,
    },
    /// feature 关闭时的占位（只经 `from_env` 的不可达路径构造）。
    #[cfg(not(feature = "storage-s3"))]
    S3Unavailable,
}

#[derive(Clone, Debug)]
pub struct Storage {
    pub local_disk: StorageDisk,
    pub public_disk: StorageDisk,
    pub private_disk: StorageDisk,
}

impl Default for Storage {
    fn default() -> Self {
        let base = std::env::var("STORAGE_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|_| crate::config::data_dir().join("storage/app"));
        #[cfg(feature = "storage-s3")]
        let s3 = Self::s3_from_env();
        #[cfg(feature = "storage-s3")]
        if let Some(s3) = &s3 {
            return Storage {
                local_disk: StorageDisk::Local { root: base },
                public_disk: s3.clone(),
                private_disk: s3.clone(),
            };
        }
        Storage {
            local_disk: StorageDisk::Local { root: base.clone() },
            public_disk: StorageDisk::Local {
                root: base.join("public"),
            },
            private_disk: StorageDisk::Local {
                root: base.join("private"),
            },
        }
    }
}

impl Storage {
    pub fn disk(&self, name: &str) -> &StorageDisk {
        match name {
            "public" => &self.public_disk,
            "private" => &self.private_disk,
            _ => &self.local_disk,
        }
    }

    /// PHP `Storage::disk(...)->put(path, contents)`。
    pub fn put(&self, disk_name: &str, path: &str, contents: &[u8]) -> Result<(), String> {
        let full = self.resolve(disk_name, path)?;
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("storage: {e}"))?;
        }
        std::fs::write(full, contents).map_err(|e| format!("storage: {e}"))
    }

    /// PHP `Storage::disk(...)->get(path)`。
    pub fn get(&self, disk_name: &str, path: &str) -> Result<Vec<u8>, String> {
        let full = self.resolve(disk_name, path)?;
        std::fs::read(full).map_err(|e| format!("storage: {e}"))
    }

    /// PHP `Storage::disk(...)->delete(path)`。
    pub fn delete(&self, disk_name: &str, path: &str) -> Result<(), String> {
        let full = self.resolve(disk_name, path)?;
        std::fs::remove_file(full).map_err(|e| format!("storage: {e}"))
    }

    /// PHP `Storage::disk(...)->exists(path)`。
    pub fn exists(&self, disk_name: &str, path: &str) -> bool {
        self.resolve(disk_name, path)
            .map(|p| p.exists())
            .unwrap_or(false)
    }

    /// 解析本地磁盘文件的真实规范路径，拒绝符号链接、非普通文件与路径穿越（CWE-22）。
    pub fn resolve_local_file(&self, disk_name: &str, path: &str) -> Result<PathBuf, String> {
        let full = self.resolve(disk_name, path)?;
        let root = match self.disk(disk_name) {
            StorageDisk::Local { root } => root,
            _ => return Err("storage: non-local disk unsupported".into()),
        };
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|e| format!("storage: stat failed: {e}"))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err("storage: symlink or non-file rejected".into());
        }
        let root_canon = std::fs::canonicalize(root)
            .map_err(|e| format!("storage: canonicalize root failed: {e}"))?;
        let full_canon = std::fs::canonicalize(&full)
            .map_err(|e| format!("storage: canonicalize file failed: {e}"))?;
        if !full_canon.starts_with(&root_canon) {
            return Err("storage: path traversal rejected".into());
        }
        Ok(full_canon)
    }

    /// PHP temporaryUrl（5-10 分钟预签名）。本地磁盘：签名路径占位；
    /// S3：预签名 URL（M5 补）。
    pub fn temporary_url(&self, disk_name: &str, path: &str, _minutes: i64) -> String {
        format!("/storage/{disk_name}/{path}")
    }

    fn resolve(&self, disk_name: &str, path: &str) -> Result<PathBuf, String> {
        match self.disk(disk_name) {
            StorageDisk::Local { root } => {
                // 绝对路径直接拒绝（join 会丢弃 root 前缀，绕过穿越校验）。
                let rel = std::path::Path::new(path);
                if rel.is_absolute()
                    || rel.components().any(|c| {
                        matches!(
                            c,
                            std::path::Component::Prefix(_)
                                | std::path::Component::RootDir
                                | std::path::Component::ParentDir
                        )
                    })
                {
                    return Err("storage: path traversal rejected".into());
                }
                let full = root.join(path);
                // 路径穿越防护（CWE-22）：词法归一化后必须仍位于 root 内
                //（put 时 root 可能尚未建）。CurDir（"./"）在前后两侧都丢弃。
                let normalize = |p: &PathBuf| -> Option<PathBuf> {
                    let mut normalized = PathBuf::new();
                    for component in p.components() {
                        match component {
                            std::path::Component::ParentDir => {
                                if !normalized.pop() {
                                    return None;
                                }
                            }
                            std::path::Component::CurDir => {}
                            other => normalized.push(other.as_os_str()),
                        }
                    }
                    Some(normalized)
                };
                let normalized = normalize(&full)
                    .ok_or_else(|| "storage: path traversal rejected".to_string())?;
                let root_normalized = normalize(root)
                    .ok_or_else(|| "storage: path traversal rejected".to_string())?;
                if !normalized.starts_with(&root_normalized) {
                    return Err("storage: path traversal rejected".into());
                }
                // 符号链接逃逸（CWE-22）：词法归一化拦不住 `link/../../outside`
                // 这类经 symlink 解析后跳出 root 的路径——`root` 已存在时对
                // 目标做 canonicalize 前缀复验；目标尚不存在（put 新文件）时
                // 沿 ancestors 找最深已存在祖先复验（全链不存在则跳过，写入
                // 会新建目录，届时无 symlink 可逃逸）。
                // 逐组件 symlink_metadata 拒绝路径链上任何 symlink（含悬空 symlink 指向 root 外尚不存在的目标）。
                let mut probe_cur = root.clone();
                for component in rel.components() {
                    if let std::path::Component::Normal(seg) = component {
                        probe_cur.push(seg);
                        if let Ok(meta) = std::fs::symlink_metadata(&probe_cur)
                            && meta.file_type().is_symlink()
                        {
                            return Err("storage: symlink escape rejected".into());
                        }
                    }
                }
                if let Ok(root_canon) = std::fs::canonicalize(root) {
                    let probe = std::fs::canonicalize(&full)
                        .or_else(|_| {
                            // 目标不存在：退到最深已存在的祖先目录。
                            full.ancestors()
                                .skip(1)
                                .find_map(|a| std::fs::canonicalize(a).ok())
                                .ok_or_else(|| std::io::Error::other("no existing ancestor"))
                        })
                        .map_err(|_| "storage: symlink escape rejected".to_string())?;
                    if !probe.starts_with(&root_canon) {
                        return Err("storage: symlink escape rejected".into());
                    }
                }
                Ok(full)
            }
            #[cfg(feature = "storage-s3")]
            StorageDisk::S3 {
                bucket,
                endpoint,
                access_key,
                secret_key,
                region,
            } => {
                // PORT NOTE：S3 put/get 异步——同步接口保持与 PHP 对齐，
                // S3 调用方走 async 方法。
                let _ = (bucket, endpoint, access_key, secret_key, region);
                Err("S3 disk requires async methods (get_async/put_async)".into())
            }
            #[cfg(not(feature = "storage-s3"))]
            StorageDisk::S3Unavailable => {
                Err("S3 storage requires the storage-s3 feature".into())
            }
        }
    }

    /// 异步 put（S3 路径）。feature 门控。
    #[cfg(feature = "storage-s3")]
    pub async fn put_async(
        &self,
        disk_name: &str,
        path: &str,
        contents: &[u8],
    ) -> Result<(), String> {
        match self.disk(disk_name) {
            StorageDisk::S3 {
                bucket,
                endpoint,
                access_key,
                secret_key,
                region,
            } => {
                use object_store::ObjectStore;
                use object_store::aws::AmazonS3Builder;
                let mut builder = AmazonS3Builder::new()
                    .with_bucket_name(bucket)
                    .with_access_key_id(access_key)
                    .with_secret_access_key(secret_key)
                    .with_region(region);
                if let Some(endpoint) = endpoint {
                    builder = builder.with_endpoint(endpoint);
                }
                let store = builder.build().map_err(|e| format!("s3: {e}"))?;
                let path_obj: object_store::path::Path =
                    path.try_into().map_err(|e| format!("s3 path: {e}"))?;
                store
                    .put(&path_obj, contents.to_vec().into())
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("s3 put: {e}"))
            }
            StorageDisk::Local { .. } => self.put(disk_name, path, contents),
        }
    }

    /// 异步 get（S3 路径）。feature 门控。
    #[cfg(feature = "storage-s3")]
    pub async fn get_async(&self, disk_name: &str, path: &str) -> Result<Vec<u8>, String> {
        match self.disk(disk_name) {
            StorageDisk::S3 {
                bucket,
                endpoint,
                access_key,
                secret_key,
                region,
            } => {
                use object_store::ObjectStore;
                use object_store::aws::AmazonS3Builder;
                let mut builder = AmazonS3Builder::new()
                    .with_bucket_name(bucket)
                    .with_access_key_id(access_key)
                    .with_secret_access_key(secret_key)
                    .with_region(region);
                if let Some(endpoint) = endpoint {
                    builder = builder.with_endpoint(endpoint);
                }
                let store = builder.build().map_err(|e| format!("s3: {e}"))?;
                let path_obj: object_store::path::Path =
                    path.try_into().map_err(|e| format!("s3 path: {e}"))?;
                let data = store.get(&path_obj).await.map_err(|e| format!("s3 get: {e}"))?;
                let bytes = data.bytes().await.map_err(|e| format!("s3 read: {e}"))?;
                Ok(bytes.to_vec())
            }
            StorageDisk::Local { .. } => self.get(disk_name, path),
        }
    }

    /// 从 env 构建 S3 磁盘（feature 开启时）。
    #[cfg(feature = "storage-s3")]
    pub fn s3_from_env() -> Option<StorageDisk> {
        let bucket = std::env::var("STORAGE_S3_BUCKET").ok()?;
        Some(StorageDisk::S3 {
            bucket,
            endpoint: std::env::var("STORAGE_S3_ENDPOINT").ok(),
            access_key: std::env::var("STORAGE_S3_ACCESS_KEY").unwrap_or_default(),
            secret_key: std::env::var("STORAGE_S3_SECRET_KEY").unwrap_or_default(),
            region: std::env::var("STORAGE_S3_REGION").unwrap_or_else(|_| "us-east-1".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_storage() -> (Storage, PathBuf) {
        // 直接构造——STORAGE_ROOT 是进程级全局，测试并行跑。
        let dir = std::env::temp_dir().join(format!("kejian-store-{}", uuid::Uuid::new_v4()));
        let storage = Storage {
            local_disk: StorageDisk::Local { root: dir.clone() },
            public_disk: StorageDisk::Local { root: dir.join("public") },
            private_disk: StorageDisk::Local { root: dir.join("private") },
        };
        (storage, dir)
    }

    #[test]
    fn put_get_delete_roundtrip() {
        let (storage, dir) = test_storage();
        storage.put("private", "exports/test.txt", b"hello").unwrap();
        assert!(storage.exists("private", "exports/test.txt"));
        assert_eq!(
            storage.get("private", "exports/test.txt").unwrap(),
            b"hello"
        );
        storage.delete("private", "exports/test.txt").unwrap();
        assert!(!storage.exists("private", "exports/test.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_path_traversal() {
        let (storage, dir) = test_storage();
        assert!(storage.put("private", "../escape.txt", b"x").is_err());
        assert!(storage.put("private", "/etc/passwd", b"x").is_err(), "绝对路径拒绝");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
