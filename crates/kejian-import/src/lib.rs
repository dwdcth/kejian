//! `kejian-import`：保留 solidtime 10 个导入器 + 新增 `SiYuan`（含思源数据库）/ `quiet.md` 库 / `pagico3` v3 SQLite 导入器（dry-run 与幂等去重）。

pub mod contracts;
pub mod pagico3;
pub mod quiet_md;
pub mod siyuan;
mod siyuan_av;
pub mod solidtime;
mod util;
pub mod zip_safe;

use std::path::Path;

use sea_orm::DatabaseConnection;
use kejian_core::{KejianError, KejianResult};

pub use contracts::{ImportDescriptor, ImportKind, ImportOptions, ImportSummary};

/// 从内存字节执行导入（适用于 HTTP 上传 CSV/ZIP）。
pub async fn run_import_bytes(
    db: &DatabaseConnection,
    kind: ImportKind,
    bytes: &[u8],
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    match kind {
        ImportKind::Solidtime
        | ImportKind::TogglTimeEntries
        | ImportKind::TogglDataImporter
        | ImportKind::ClockifyTimeEntries
        | ImportKind::ClockifyProjects
        | ImportKind::HarvestProjects
        | ImportKind::HarvestTimeEntries
        | ImportKind::HarvestClients
        | ImportKind::GenericProjects
        | ImportKind::GenericTimeEntries => solidtime::import_bytes(db, kind, bytes, opts).await,
        ImportKind::Pagico3 => pagico3::import_bytes(db, bytes, opts).await,
        ImportKind::QuietMd => quiet_md::import_bytes(db, bytes, opts).await,
        ImportKind::Siyuan => siyuan::import_bytes(db, bytes, opts).await,
    }
}

/// 从本地文件或目录执行导入（适用于 CLI / 桌面端）。
pub async fn run_import_path(
    db: &DatabaseConnection,
    kind: ImportKind,
    path: &Path,
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    match kind {
        ImportKind::Solidtime
        | ImportKind::TogglTimeEntries
        | ImportKind::TogglDataImporter
        | ImportKind::ClockifyTimeEntries
        | ImportKind::ClockifyProjects
        | ImportKind::HarvestProjects
        | ImportKind::HarvestTimeEntries
        | ImportKind::HarvestClients
        | ImportKind::GenericProjects
        | ImportKind::GenericTimeEntries => {
            if !path.is_file() {
                return Err(KejianError::BadRequest(format!(
                    "导入路径不是文件：{}",
                    path.display()
                )));
            }
            const MAX_IMPORT_FILE_BYTES: u64 = 128 * 1024 * 1024;
            use std::io::Read;
            let file = std::fs::File::open(path)?;
            let mut bytes = Vec::new();
            file.take(MAX_IMPORT_FILE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_IMPORT_FILE_BYTES {
                return Err(KejianError::BadRequest(format!(
                    "导入文件超过 128 MiB 上限：{}",
                    path.display()
                )));
            }
            solidtime::import_bytes(db, kind, &bytes, opts).await
        }
        ImportKind::Pagico3 => pagico3::import_path(db, path, opts).await,
        ImportKind::QuietMd => quiet_md::import_path(db, path, opts).await,
        ImportKind::Siyuan => siyuan::import_path(db, path, opts).await,
    }
}

/// 导出 Solidtime 兼容 ZIP（9 个实体 CSV + `meta.json`，共 10 个文件）。
pub async fn export_solidtime_zip(
    db: &DatabaseConnection,
    organization_id: kejian_core::Id,
) -> KejianResult<Vec<u8>> {
    solidtime::export_solidtime_zip(db, organization_id).await
}

/// 导出工时明细 CSV。
pub async fn export_detailed_csv(
    db: &DatabaseConnection,
    organization_id: kejian_core::Id,
) -> KejianResult<String> {
    solidtime::export_detailed_csv(db, organization_id).await
}
