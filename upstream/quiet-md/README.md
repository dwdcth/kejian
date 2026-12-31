# upstream/quiet-md — 固定快照（已应用 kejian 裁剪 patch）

- **来源**：`https://github.com/s1dashu/quiet-md`（MIT）
- **固定提交**：`3dfcda41ac218eb246b3f60d8e014aa1f4f4d15e`
- **本目录内容**：该提交下 `crates/core`（`fdl_core` 文档引擎）**应用 `patches/quiet-md/0001-*.patch` 之后**的快照 + 上游 `LICENSE`。仓库其余部分（GPUI 桌面壳、cloud、web、vendor 等）未纳入。
- **重放方式**：
  ```bash
  git clone https://github.com/s1dashu/quiet-md && cd quiet-md
  git checkout 3dfcda41ac218eb246b3f60d8e014aa1f4f4d15e
  git apply /path/to/kejian/patches/quiet-md/0001-trim-cloud-git-sqlite-mermaid-e2ee-for-kejian.patch
  # 得到的 crates/core 应与本快照一致：diff -r crates/core ../../upstream/quiet-md/crates/core
  ```
- **裁剪要点**（详见 `docs/UPSTREAM.md`）：
  - 删除 `remote/`（cloud 同步、Feishu、e2ee、ureq/tungstenite/rustls/keyring）、`git_export`/`git_push`/`mirror`（gix）、`proxy`、`api/sync`、`api/feishu` 及相关测试；
  - 数据表 `.sqlite` 文件支持移入非默认 feature `table-file`（optional `rusqlite`），默认以桩模块应答（`available() == false`），**保证 kejian 单一 `libsqlite3-sys` 红线**；
  - Mermaid（`pele-rs`，vendor 路径不在快照内）改为空 feature `mermaid = []`，cfg 代码永不编译；
  - `git_export::{Commit, Source}` 历史类型内联为 `history_types.rs`；
  - `[lints] workspace = true` 内联为 crate 级 lints；
  - 20 个依赖真 SQLite 数据表文件的测试以 `#[cfg(feature = "table-file")]` 门控；其余 **1802 项测试全绿**。
