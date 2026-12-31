# patches/ — 上游裁剪 patch（最小、可重放）

## quiet-md/
- `0001-trim-cloud-git-sqlite-mermaid-e2ee-for-kejian.patch`
  - 基线：`https://github.com/s1dashu/quiet-md` @ `3dfcda41ac218eb246b3f60d8e014aa1f4f4d15e`
  - 目标：让 `fdl_core`（crates/core）可在 kejian Cargo Workspace 内与 `sea-orm(sqlx-sqlite)` 共存于同一二进制——
    1. 删除 `rusqlite`（bundled，第二套 `libsqlite3-sys`，符号冲突根源）、`gix`、`keyring`、`ureq`、`tungstenite`、`rustls`、`ml-kem`/dalek/bip43 等 e2ee 加密系、`pele-rs`（vendor 路径不存在于快照）依赖；
    2. 删除消费这些依赖的模块：`remote/` 全部、`git_export`、`git_push`、`mirror`、`proxy`、`api/sync`、`api/feishu`、相关集成测试；
    3. 数据表 `.sqlite` 文件支持重构为非默认 feature `table-file`（`rusqlite` optional），默认桩模块 `available() == false` 降级——所有调用点上游本就以 `available()` 分支设计，零改动；
    4. `mermaid`/`web-sqlite` 保留为空 feature（cfg 已知性，防 `unexpected_cfgs` 警告）；
    5. `git_export::{Commit, Source}` → 新文件 `history_types.rs`（`history_ops`/`store` 测试仍需）；
    6. `[lints] workspace = true` → 内联 crate 级 lints（快照脱离上游 workspace）；
    7. 20 个依赖真 SQLite 的测试加 `#[cfg(feature = "table-file")]`。
  - 重放：`git apply`（见 `upstream/quiet-md/README.md`）。
  - 验证：`cargo check -p fdl_core --no-default-features` 零错误零警告；`cargo test -p fdl_core --no-default-features` **1802 passed / 0 failed**。

## utf8proj/
- （空）当前直接依赖 crates.io `utf8proj-core`/`utf8proj-solver` **0.9.1**（已含 L001–L004 诊断码与资源平衡类型）。
  仅当 M3 实测缺口（子日粒度/固定块保护/自定义约束）时，才引入 `upstream/utf8proj` @ `92d96268159035cc2b53a34467dab6c64d1f0a98` + 本目录 patch，并同步更新 `docs/UPSTREAM.md`。
