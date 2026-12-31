//! 数据表 files (`.sqlite`): behind the `table-file` feature, backed by `rusqlite`
//! (bundled SQLite — which collides with the kejian workspace's single-SQLite rule,
//! so kejian never turns it on); without it, the same names answer "not available",
//! the way the web build's `sqlite_remote.rs` always did.

#[cfg(feature = "table-file")]
#[path = "sqlite_real.rs"]
mod real;
#[cfg(feature = "table-file")]
pub use real::*;

/// The real implementation's `available()` answers `true`; the stub below answers
/// `false`, and every caller already branches on it.
#[cfg(not(feature = "table-file"))]
mod stub {
    use crate::table_model::Base;
    use crate::table::ops::Dirty;
    use anyhow::{Result, bail};
    use std::path::Path;

    const OFF: &str = "数据表 files need fdl_core's `table-file` feature (rusqlite: a second SQLite, off in kejian)";

    pub const fn available() -> bool { false }

    pub fn create(_path: &Path, _base: &Base) -> Result<()> { bail!("{OFF}") }
    pub fn save(_path: &Path, _base: &Base, _dirty: &Dirty) -> Result<()> { bail!("{OFF}") }
    pub fn stamp(_path: &Path) -> Option<u64> { None }
    /// Only the header magic is checked (no SQLite to ask); the file can't be read.
    pub fn is_table_file(path: &Path) -> bool {
        use std::io::Read;
        let mut head = [0u8; 16];
        crate::vfs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"SQLite format 3\0"
    }
    pub fn all_text(_path: &Path) -> Result<String> { bail!("{OFF}") }
    pub fn rewrite_notes(_path: &Path, _f: impl Fn(&str) -> Option<String>) -> Result<usize> { bail!("{OFF}") }
    pub fn replace_text(_path: &Path, _from: &str, _to: &str) -> Result<usize> { bail!("{OFF}") }
    pub fn load(_path: &Path) -> Result<Base> { bail!("{OFF}") }
    pub fn load_marked(_path: &Path) -> Result<(Base, Dirty)> { bail!("{OFF}") }
}
#[cfg(not(feature = "table-file"))]
pub use stub::*;
