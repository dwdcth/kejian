//! M0 门禁测试：**单一 `libsqlite3-sys` 红线**。
//!
//! 同一个测试二进制内同时真实使用：
//! - `sea-orm`（`sqlx-sqlite`，连接内存 SQLite 并执行 SQL）；
//! - patched `fdl_core`（`markdown::parse_file` ↔ `to_markdown` 往返——
//!   上游的 rusqlite 已在 patch 中裁除，这里不引入第二套 SQLite C 库）。
//!
//! 依赖树断言由 CI 侧 `cargo tree -i libsqlite3-sys` 复核（见 docs/UPSTREAM.md）。

use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};

/// sea-orm 侧：内存 SQLite 真连接 + SQL 执行 + sqlite_version() 探测。
async fn sea_orm_roundtrip() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite via sqlx-sqlite");
    let row = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT sqlite_version() AS v",
        ))
        .await
        .expect("query sqlite_version()")
        .expect("one row");
    let v: String = row.try_get("", "v").expect("version string");
    assert!(v.chars().next().is_some_and(|c| c.is_ascii_digit()), "sqlite_version: {v}");
    db
}

/// fdl_core 侧：Markdown → Document → Markdown 真实解析导出往返
/// （`export` 是上游的正式导出 API；`to_markdown` 只是 cfg(test) 辅助）。
fn fdl_core_roundtrip() {
    let src = "# 标题\n\n第一段正文，含 **加粗**。\n\n- 列表项\n";
    let doc = fdl_core::markdown::parse_file(src, "标题", None);
    let out = fdl_core::markdown::export(&doc, &Default::default());
    assert!(out.text.contains("第一段正文"), "roundtrip kept the paragraph: {}", out.text);
    assert!(out.text.contains("标题"), "roundtrip kept the title: {}", out.text);
}

#[tokio::test]
async fn sea_orm_and_fdl_core_link_in_one_binary() {
    let _db = sea_orm_roundtrip().await;
    fdl_core_roundtrip();
}
