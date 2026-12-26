# docs/UPSTREAM.md — 上游版本、commit、patch 与升级步骤

更新时间：2026-12-26（M0）

## 1. quiet-md（fdl_core 文档引擎）

| 项 | 值 |
|---|---|
| 上游 | `https://github.com/s1dashu/quiet-md`（MIT） |
| 固定 commit | `3dfcda41ac218eb246b3f60d8e014aa1f4f4d15e`（clone 时恰为 HEAD） |
| 快照位置 | `upstream/quiet-md/crates/core`（已应用 patch）+ `shared-mock/library{,-zh}`（build.rs 内嵌「开始指南」的构建产物，共 ~2 MB）+ `LICENSE` |
| patch | `patches/quiet-md/0001-trim-cloud-git-sqlite-mermaid-e2ee-for-sjgl.patch`（97 文件，+1961/−35896） |

### 裁剪内容（动机：单一 `libsqlite3-sys` 红线 + 最小依赖面）
- **删除依赖**：`rusqlite`(bundled)、`gix`、`keyring`/`keyring-core`/`apple-native-keyring-store`、`ureq`、`tungstenite`、`rustls`、`ml-kem`/`chacha20poly1305`/`hkdf`/`hmac`(主段)/`sha3`/`x25519-dalek`/`ed25519-dalek`/`bip39`/`zeroize`/`getrandom`(native)/`qrcode`/`pele-rs`。
- **保留依赖**（无冲突）：`flate2`（zip 导出 deflate/CRC）、`sha2`（store 摘要/control）、`sha1_smol`、`pinyin`、`html5ever` 系、`icu_segmenter` 系、其余纯 Rust。
- **删除模块**：`remote/`（cloud/Feishu/e2ee/ureq_http）、`git_export`、`git_push`、`mirror`、`proxy`、`api/sync`、`api/feishu`、集成测试 `cloud_*.rs`、`board_mermaid.rs`。
- **feature 重构**：
  - `default = []`（原 `["mermaid"]`）；`mermaid = []`、`web-sqlite = []` 保留为空 cfg 锚（防 `unexpected_cfgs` 警告）；
  - 新增 `table-file = ["dep:rusqlite"]`：数据表 `.sqlite` 文件读写。默认关闭时 `table::sqlite` 以桩模块应答（`available() == false`、读返回 `Err`、`is_table_file` 仅查文件头 magic）——上游调用点本就以 `available()` 分支设计，零改动。**sjgl 永不开启**（会引入第二套 bundled SQLite C 库，与 `sea-orm`→`sqlx-sqlite`→`libsqlite3-sys` 符号冲突）。
- **类型搬迁**：`git_export::{Commit, Source}` → `src/history_types.rs`（`history_ops`/`store` 测试仍需这两个纯数据类型）。
- **杂项**：`[lints] workspace = true` → 内联 crate 级 lints；删除仅被已删模块调用的 `disk::write_atomic_stream`、`merge::pair`；20 个依赖真 SQLite 的测试加 `#[cfg(feature = "table-file")]`。

### 验证记录（2026-12-26，rustc 1.100.1 上游锁定 / workspace 用 1.101.0）
- `cargo check -p fdl_core --no-default-features`：零错误零警告；
- `cargo test -p fdl_core --no-default-features`：**1802 passed / 0 failed**（多测试二进制合计）。

### 升级步骤
1. 在临时目录 clone 新版 quiet-md，checkout 目标 commit；
2. `git apply patches/quiet-md/0001-*.patch`，处理冲突（重点：`crates/core/Cargo.toml`、`table/mod.rs`、`store.rs`、`objects/tests.rs`）；
3. 重跑上节两条验证命令，全绿后替换 `upstream/quiet-md/crates/core` 与 `shared-mock/`，更新本文件与 patch。

## 2. utf8proj（排班求解引擎）

| 项 | 值 |
|---|---|
| 上游 | `https://github.com/alanbld/utf8proj`（MIT OR Apache-2.0） |
| 依赖方式 | **crates.io 直引**：`utf8proj-core = "0.9.1"`、`utf8proj-solver = "0.9.1"` |
| 备用 commit | `92d96268159035cc2b53a34467dab6c64d1f0a98`（clone 时恰为 main HEAD；仅在需要改动上游时引入 `upstream/utf8proj` + `patches/utf8proj/`） |

### 决策依据
- crates.io 索引核实：`utf8proj`（主包）未发布；`utf8proj-core`/`utf8proj-solver` 最新 **0.9.1**（上游仓库 workspace 已是 0.17.0，发布滞后）。
- 已下载 0.9.1 源码核实：`DiagnosticCode::L001OverallocationResolved`/`L002UnresolvableConflict`/`L003DurationIncreased`/`L004MilestoneDelayed` 与 leveling 类型（`W004ApproximateLeveling` 等）**在 0.9.1 均已存在**，满足 SPEC D5 的可解释诊断码需求。
- M3（sjgl-sched）若实测缺口（子日粒度 / 固定块保护 / 自定义约束），按 SPEC §5.3 切换 `upstream/utf8proj` 快照 + patch，并回写本文件。

### 0.9.1 实测结论（M3a，2026-12-26）：**可用，不切 upstream**
sjgl-sched 集成时确认 6 处缺口并全部绕开，无需改上游：
1. **子日粒度缺失**：CPM 把分钟工期按天取整（duration `as_days().ceil()`）——分钟级精度由自研 `SlotPacker` 兜底（D5 原始设计）；
2. **`CpmSolver::with_leveling()` 丢弃全部诊断**——改用 `CpmSolver::new()` + 显式 `level_resources()`，L001–L004 完整透传；
3. **`find_available_slot` 挂死风险**（无上界循环）——`Resource.capacity` 钳为 `max(1.0, 日容量/窗)`；
4. **成员级请假/固定日程不被 CPM 消费**——全部由 SlotPacker 处理；
5. **W004 有定义但 0.9.1 的 `level_resources` 不 emit**——透传机制就绪，上游补发后自动生效；
6. **DSL `m` 时长单位语义分裂**——`.proj` 导出只发 `h` 小数（`1.5h`/`0.25h`）。

## 3. htmx（WebUI 离线内嵌）

| 项 | 值 |
|---|---|
| 来源 | `https://unpkg.com/htmx.org@2.0.7/dist/htmx.min.js`（BSD-2-Clause，2026-12-26 下载） |
| 位置 | `crates/sjgl-server/web/vendor/htmx.min.js` |
| 大小 / SHA256 | 51,076 字节 / `60231ae6ba9db3825eb15a261122d5f55921c4d53b66bf637dc18b4ee27c79f9` |
| 引用方式 | `include_str!` 静态打进二进制（D7：零外部 CDN、零 Node 构建） |

## 4. 参考仓库（只读，永不修改）
- `/mnt/s790/project/solidtime/rust`：axum 0.8 + sea-orm 1.1 业务源码（M1 迁移源）。
- `/mnt/s790/project/rumi-ocr`：共享后端门面范式（`core/src/backend.rs`）、离线内嵌与内容协商（`server/src/web.rs`/`http.rs`）、CPUI 0.4.3 壳层范式（`ui/src/bus.rs`/`main.rs`/`tray.rs`/`hotkey.rs`）。

## 5. 单一 SQLite 红线验证（M0 门禁）
- `cargo tree -i libsqlite3-sys` → 唯一 `libsqlite3-sys v0.30.1`，唯一路径 `sqlx-sqlite v0.8.6 ← sqlx ← sea-orm v1.1.20`（fdl_core 默认构建不含任何 sqlite crate）；
- `cargo tree -d | grep -c libsqlite3-sys` → **0**（无重复版本）；
- `crates/sjgl-core/tests/m0_single_sqlite.rs`：同一测试二进制内 sea-orm 内存 SQLite 真实执行 `sqlite_version()` + fdl_core `markdown::parse_file`/`export` 往返——**链接并运行成功**（若存在两套 C 库会在链接期报多重定义）。
