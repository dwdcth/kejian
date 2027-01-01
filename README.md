# 刻简

**刻简**（`kejian`）是一个使用 **Rust** 编写的原生全栈工作台（Edition 2024 · Rust `1.101.0` · 许可证：`AGPL-3.0-or-later`），围绕 **时间追踪** 为核心，融合 **自动项目排班**、**所见即所得笔记（DocxXML 无损存储）**、**离线优先双向增量同步**、**AI / MCP** 与参考 [Lunatask](https://lunatask.app/) 的**自适应三栏工作台**。

- 桌面端基于 **CPUI 0.4.3** 纯 CPU 原生渲染（零 WebKitGTK / GTK / soup 动态库依赖）
- 服务端基于 **Axum 0.8 + SeaORM 1.1**（SQLite / PostgreSQL 可切换），内嵌零外部 CDN 的 **HTMX 离线 WebUI**
- 所有数据默认本地优先存储，可随时配对自建 `kejian-server` 进行多端双向同步与可视化冲突裁决

---

## 核心特性

### 1. 时间追踪与双口径报表（源自 `solidtime`）
- 完整保留多组织、成员、RBAC、客户、项目、任务、标签、费率与报表模型
- **组织级计时策略**：默认允许多并行计时器与交叉时间块（时间轴自动多泳道分 lane），也可切换为严格互斥模式
- **双口径聚合报表**：同时输出「任务累计时长」与「去重墙钟时长」，支持按项目 / 任务 / 日 / 周 / 月 / 年 / 成员 / 客户 / 可计费 / 描述 / 类型 / 标签共 12 种分组，一键复制 Markdown 汇总或存为笔记
- 实时本地时间线、周视图动态表头、容量超载跳转重排及逾期任务三键处置（改期 / 完成 / 放弃）

### 2. 自动项目排班（`utf8proj 0.9.1` + 15 分钟 `SlotPacker`）
- CPM 关键路径求解、多资源负载均衡与 **L001–L004** 可解释诊断码透传
- 自研 15 分钟粒度 `SlotPacker` 处理子日槽位、成员请假与固定日程
- 默认保护手动锁定块（`schedule_pinned`），支持甘特图真实日期与周末底色标注、变更 diff 预览、行内锁定/解锁、一键应用及导出 `.proj`

### 3. 所见即所得笔记（DocxXML 无损存储，体验对齐思源 / Notion）
- 基于最小裁剪的 `upstream/quiet-md`（`fdl_core`，**单一 SQLite 符号红线，零 `rusqlite` 冲突**），底层采用无损 DocxXML 并支持与 Markdown 双向互转
- **左侧目录树与标签视图**：文件夹层级树、多页签浏览、双击标题/页签/目录行内联重命名、全局右键快捷菜单、行内图片插入与拖拽缩放
- **`/` 斜杠命令与 `[[...]]` 双链**：光标锚定下拉菜单（支持滚轮、滚动条及 `Tab`/`Enter`/`Home`/`End`/`PageUp`/`PageDown`/`Ctrl+N/P`）、反向链接与未链接提及一键转双链、历史修订与 diff 恢复
- **Notion 风格块生态**：
  - 2–10 栏自由嵌套多栏布局（`Ctrl+Tab` / `Ctrl+Shift+Tab` 切换分栏，`Ctrl+Enter` / `Alt+Enter` 跳出容器块）
  - 内嵌数据库（Table / Kanban 双视图 + 实时公式引擎 `fdl_core::table::formula`）
  - LaTeX 数学公式渲染、折叠列表、实时目录（`<kejian-toc/>`）、倒计时卡片、页面图标与渐变封面
- **D13 笔记内任务/工时锚点联动**：保存时自动提取 `- [ ]` / `- [x]` 任务行与 `- @time` 工时行（支持关闭单篇开关或 `#nolink` 跳过），行尾短锚点 `^t_<8hex>` / `^e_<8hex>` 在预览区自动隐藏并渲染为 `▶` 开表 / `✓` 完成 / 工时胶囊

### 4. 自适应三栏工作台与离线 HTMX WebUI（参考 [Lunatask](https://lunatask.app/)）
- **桌面端（`kejian-ui`）**：紧凑顶栏 + 自适应「左导航 / 主工作区 / 右侧时间轴或上下文面板」（含宽容看板与国风习惯修为体系），原生标题栏 `decorations(true)`、托盘驻留（close-to-tray）、全局热键、单实例与桌面通知
- **高效交互**：`⌘/Ctrl+K` 全局命令与任务/笔记跳转面板、`⌘/Ctrl+L` 顶栏快速录入并带 **Short Syntax 实时解析预览条**、任务状态分段筛选与关键词搜索、项目分组行内快捷新建、全视图右键快捷菜单
- **Server WebUI（`kejian-server`）**：零外部 CDN、零 Node/npm 构建，`htmx.min.js`/CSS/JS 全部 `include_str!` 静态打进二进制；`GET /` 按 `Accept` 头协商 HTML/JSON（附 `Vary: Accept`），通过 SSE `/events` 实时联动

### 5. 离线优先双向增量同步
- 本地完整 SQLite ↔ `kejian-server` 一键「绑定远端」（自动校验 Bearer Token 并按原始 UUID 同步账号、组织与成员，重启自动恢复绑定）
- 按 `org_id` 单调递增 `sync_seq` 增量推拉、`has_more` 多页循环拉取，通过共享的 `CoreEntityApplier` **真实物化到业务表**（项目 / 任务 / 工时 / 文件夹 / DocxXML 笔记 / 墓碑软删）
- 离线不同字段与文本不同行自动 3-way 合并；同字段双边修改按**服务端原始冲突 ID** 镜像到本地，支持「保留本地 / 采用远端 / 字段级与行级合并」，提交远端权威裁决后多端收敛
- 私密笔记（`visibility = private`）与员工工时严格按身份与 RBAC 隔离

### 6. AI 助手与 MCP（23 工具）
- 统一 `ToolRegistry`（严格校验 `org_id` 与 RBAC），同时提供 **`stdio`** 与 **Streamable HTTP `/mcp`**
- 兼容任意 OpenAI-compatible LLM API（云端模型或本地 Ollama / vLLM），API Key 加密落库并仅脱敏回显
- 写操作采用分层确认：只读直通，写入默认生成可勾选预览卡片（可按白名单放行低风险 `WriteLow`，高风险恒需人工确认）
- AI 视图内置快捷提示词胶囊、回复一键复制或存为新笔记、待确认卡片全选/取消全选

### 7. 13 种数据导入与 4 种导出
- **导入**（均支持 Dry-Run 预览与幂等去重）：默认支持 **思源笔记（`siyuan`）**（直接选择思源工作空间 / `data` 目录、`.sy.zip` 导出包或 `storage/av/*.json`，自动导入笔记本树、跨本双链、内联多维数据库 `<kejian-db>` 与 `assets/` 本地图片并跳过系统杂项目录），同时保留 `solidtime` 全部 10 种导入器（Solidtime / Toggl / Clockify / Harvest / Generic）及 `quiet.md` 库等导入器
- **导出**：Solidtime 兼容 ZIP、工时明细 CSV、Markdown 目录与排班 `.proj`

---

## 快捷键与 Short Syntax 速查

| 快捷键 / 语法 | 作用 |
| --- | --- |
| `⌘/Ctrl+K` 或 `⌘/Ctrl+P` | 打开全局命令面板（跳转页面 / 笔记 / 任务 / 日记 / 排班） |
| `⌘/Ctrl+L` | 聚焦顶栏快速录入框（输入时实时预览解析结果） |
| `Alt+1` .. `Alt+8` | 切换时间轴 / 任务 / 排班 / 笔记 / 报表 / AI / 同步与冲突 / 设置 |
| `⌘/Ctrl+\` / `⌘/Ctrl+Shift+\` | 折叠或展开笔记目录边栏 / 右侧上下文面板 |
| `⌘/Ctrl+N` / `S` / `F` | 新建笔记 / 保存笔记 / 页内查找（`F3` / `Shift+F3`） |
| `Ctrl+Enter` / `Alt+Enter` | 跳出多栏、表格、代码块、引用等容器块到下方正文 |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | 在多栏布局中左右切换相邻分栏 |
| `⌘/Ctrl+Shift+4..9` / `M` | 切换待办/列表/折叠/代码/引用块 / 插入公式卡片 |
| `+项目 #tag 30m @今天 !周五` | Quick Capture 创建任务（支持中英文全角标点） |
| `@time 09:00-10:30 评审会` | 直接记录工时区间（顶栏与笔记内通用） |

---

## 架构决策概览（D1–D13）

| 编号 | 主题 | 摘要 |
| --- | --- | --- |
| D1 | 多组织模型 | 复用 `solidtime` 多组织/成员/RBAC/费率/报表，`axum 0.8 + sea-orm 1.1`（SQLite / PostgreSQL 可切换） |
| D2 | 双向同步 | 按 `org_id` 单调递增 `sync_seq` 推拉 + 墓碑软删 + 共享 `CoreEntityApplier` 物化 + 三方冲突裁决 |
| D3 | `quiet-md` 集成 | `upstream/quiet-md` 固定提交 + `patches/` 最小裁剪（单 SQLite 符号红线，零 `rusqlite`） |
| D4 | 笔记存储 | `notes` / `note_revisions` / `note_links` / `note_entity_refs` 统一入库并参与同步与无损 DocxXML 互转 |
| D5 | 自动排班 | `utf8proj 0.9.1` + 子日 15min `SlotPacker`，默认保护锁定块，预览 diff 后应用 |
| D6 | 工作台布局 | 参考 [Lunatask](https://lunatask.app/) 的紧凑顶栏 + 自适应三栏布局（左导航 / 主工作区 / 右侧时间轴或上下文面板） |
| D7 | HTMX WebUI | 零外部 CDN、零 Node/npm；`include_str!` 静态内嵌；`GET /` 支持 `Accept` 内容协商 |
| D8 | AI & MCP | 统一 23 工具 `ToolRegistry` + RBAC 校验，读直通、写确认（支持 `WriteLow` 白名单） |
| D9 | 计时策略 | 组织级开关：默认允许多并行计时器与交叉时间块（自动分 lane、双口径聚合），可切严格互斥 |
| D10 | 桌面集成 | `cpui 0.4.3` + `cpui-desktop`（`APP_ID = "io.kejian.desktop"`、原生标题栏、托盘、热键、单实例、通知） |
| D11 | 导入导出 | 默认思源笔记（含思源数据库 `av/*.json` 直接导入）+ `quiet.md` 库 + 10 种 `solidtime` 导入器等（共 13 种） |
| D12 | 工程结构 | Cargo Workspace（Rust `edition = 2024`，toolchain `1.101.0`） |
| D13 | 笔记内录入 | `notes.auto_extract_tasks` 自动提取任务/工时行并附 `^t_<8hex>` / `^e_<8hex>` 短锚点双向联动 |

---

## Workspace 目录结构

```text
├── Cargo.toml                     # Workspace（resolver = "3", edition = "2024"）
├── rust-toolchain.toml            # 固定 Rust 1.101.0
├── crates/
│   ├── kejian-core/                 # 领域模型、SeaORM 实体与迁移、RBAC、聚合、Short Syntax、KejianBackend
│   ├── kejian-sync/                 # change_log、推拉协议、三方合并/冲突裁决、共享 CoreEntityApplier、SSE 总线
│   ├── kejian-notes/                # fdl_core 封装、DocxXML/Markdown 互转、修订/反链/拼音搜索、D13 锚点联动
│   ├── kejian-sched/                # utf8proj 封装、依赖 DAG、15min SlotPacker、diff 预览、.proj 导出
│   ├── kejian-import/               # 13 种导入器、4 种导出与 zip_safe 防护
│   ├── kejian-ai/                   # ToolRegistry（23 工具）、OpenAI 兼容客户端、凭据加密、MCP（stdio/HTTP）
│   ├── kejian-server/               # axum 0.8 REST API + /sync/* + /mcp + /events(SSE) + 离线 HTMX WebUI
│   ├── kejian-ui/                   # CPUI 0.4.3 原生桌面壳、sync_engine.rs、离屏 PNG 回归与 TCP 同步 E2E 测试
│   └── kejian-cli/                  # 无头 CLI：serve / mcp-stdio / sync / import / export / sched / db-check
├── scripts/
│   └── package-macos-dmg.sh       # Linux 宿主交叉编译 macOS ARM64 Release .dmg 脚本
├── upstream/quiet-md/             # 固定提交的上游快照（仅作为 path 依赖，不进入 workspace members）
├── patches/                       # 可重放最小裁剪补丁与说明
├── docs/                          # SPEC.md、UPSTREAM.md
└── AGENTS.md                      # 工程红线与协作规范
```

---

## 快速开始

### 环境要求

- **Rust `1.101.0`**（见 [rust-toolchain.toml](rust-toolchain.toml)）
- 如果宿主机环境变量中设置了 `RUSTUP_TOOLCHAIN`，请在执行 `cargo`/`rustc` 前加上 `unset RUSTUP_TOOLCHAIN &&`

```bash
# 全工作区检查
unset RUSTUP_TOOLCHAIN && cargo check --workspace --all-targets

# 运行全部测试（使用内存库或临时目录，不触碰真实用户目录）
unset RUSTUP_TOOLCHAIN && cargo test --workspace
```

### 1. 启动桌面端

```bash
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-ui
```

首次启动会自动初始化默认本地 SQLite 组织，无需登录即可使用。

### 2. 启动 Server（含离线 HTMX WebUI、同步、SSE 与 MCP）

```bash
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-cli -- serve --addr 127.0.0.1:8787 --db ./kejian.sqlite
```

启动后在浏览器访问 `http://127.0.0.1:8787` 即可使用离线两栏 WebUI；桌面端进入「同步与冲突」页填入 Server URL 与 Bearer Token，点击 **绑定远端** 或 **立即同步** 即可开启双向增量同步。

### 3. 常用 CLI 命令

```bash
# 启动 MCP stdio 服务（stdout 保持纯净 JSON-RPC）
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-cli -- mcp-stdio --db ./kejian.sqlite --org <ORG_UUID> --user <USER_UUID>

# 手动增量同步（push / pull）
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-cli -- sync --db ./kejian.sqlite --org <ORG_UUID> \
  --remote http://127.0.0.1:8787 --token <TOKEN> pull --limit 200

# 导入（支持 --dry-run 预览；默认 siyuan，支持工作空间目录、.sy.zip 或 av/*.json）
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-cli -- import --db ./kejian.sqlite --org <ORG_UUID> \
  --user <USER_UUID> --kind siyuan --path ./siyuan-export.sy.zip --dry-run

# 导出（solidtime-zip / csv / md-dir / proj）
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-cli -- export --db ./kejian.sqlite --org <ORG_UUID> \
  --format solidtime-zip --out ./export.zip

# 自动排班求解（preview / apply）与数据库体检
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-cli -- sched --db ./kejian.sqlite --org <ORG_UUID> preview
unset RUSTUP_TOOLCHAIN && cargo run -p kejian-cli -- db-check --db ./kejian.sqlite
```

### 4. 在 Linux 宿主交叉打包 macOS ARM64 `.dmg`

需要提前安装 `cargo-zigbuild`、`zig`、`xorriso`、`7z`、`python3`（含 `Pillow`）、`/sbin/fsck.hfsplus`、`libdmg-hfsplus` 的 `dmg` 工具以及 macOS SDK：

```bash
MACOS_SDK=/path/to/MacOSX14.5.sdk \
DMG_BIN=/path/to/dmg \
bash scripts/package-macos-dmg.sh
```

可选通过 `AUDIT_SCRIPT=/path/to/audit_binary.py` 开启 Mach-O 动态库与架构审计。输出产物位于 `dist/kejian-0.1.0-arm64.dmg` 并附带 `.sha256` 校验文件。

---

## 测试与质量门禁

- **322 项测试全部通过**（`0 failed / 0 ignored`），零编译警告：
  - 覆盖核心领域/RBAC/双口径聚合/DAG/Short Syntax、同步 3-way 合并与冲突裁决、笔记 DocxXML/D13 锚点联动、排班 `SlotPacker`、13 种导入导出、AI 工具确认流与 23 工具 MCP、Server 安全/XSS/CSRF/SSE
  - **`crates/kejian-ui/tests/sync_e2e.rs`**：启动真实 TCP `kejian-server` 与两套独立桌面 SQLite 库，端到端实测配对、双向推拉、业务表物化、墓碑软删、DocxXML 同步、离线 3-way 自动合并、同字段冲突提交远端裁决收敛、多页 `has_more` 拉取、私密笔记隔离与错误态回写
  - **`crates/kejian-ui/tests/offscreen_shots.rs` / `rich_canvas.rs`**：无头离屏渲染全部 8 个视图（明/暗主题）、弹窗及富文本画布交互回归
- **单一 SQLite 符号红线**：`kejian-ui` 与 `kejian-server` 依赖树均确认零 `rusqlite`，避免与 `sea-orm(sqlx-sqlite)` 产生 C 符号冲突

---

## 相关文档

- [docs/SPEC.md](docs/SPEC.md) — 完整设计决策、Workspace 结构、Schema / 同步 / 冲突契约与里程碑门禁
- [docs/UPSTREAM.md](docs/UPSTREAM.md) — 上游依赖版本、固定 commit SHA 与升级流程
- [patches/README.md](patches/README.md) — `upstream/quiet-md` 裁剪补丁明细与重放说明
- [AGENTS.md](AGENTS.md) — 工程红线与协作规范

## 致谢与上游项目

感谢以下开源项目提供灵感与基础能力：

- [`solidtime`](https://github.com/solidtime-io/solidtime)（AGPL-3.0）— 多组织时间追踪业务模型
- [`quiet-md`](https://github.com/s1dashu/quiet-md)（MIT）— `fdl_core` 文档引擎与 DocxXML 能力
- [`utf8proj`](https://github.com/alanbld/utf8proj)（MIT OR Apache-2.0）— CPM 与资源平衡排班求解器
- [`Lunatask`](https://lunatask.app/) — 自适应三栏工作台、宽容看板与习惯追踪交互参考
- [`htmx`](https://htmx.org/)（BSD-2-Clause）— 零构建离线内嵌 WebUI
- `cpui` — 纯 CPU 原生跨平台桌面 UI 框架

## 许可证

`AGPL-3.0-or-later`（见 [LICENSE](LICENSE)）。
