# sjgl

`sjgl` 是一个基于 Rust 编写的全栈原生应用（许可证：`AGPL-3.0-or-later`），融合：

- **时间追踪**（源自 `solidtime`：多组织、成员/RBAC、客户/项目/任务/标签/费率/报表、并行计时器与双口径聚合）
- **自动项目排班**（`utf8proj 0.9.1` CPM + 多资源平衡 + 15 分钟 `SlotPacker` + 锁定块保护 + 变更 diff 预览与应用）
- **笔记与双向链接**（基于裁剪后的 `upstream/quiet-md` `fdl_core`：Markdown 源码/预览、历史修订、拼音搜索、`[[...]]` 双向链接、笔记内任务/工时锚点自动同步）
- **两栏式工作台**（参考 `pagico3`：CPUI 0.4.3 纯 CPU 原生桌面端 + 零外部 CDN 的离线内嵌 HTMX WebUI，全功能对等）
- **离线优先双向同步**（本地完整 SQLite ↔ Server `sync_seq` 增量推拉、墓碑软删传播、三方 `base/local/remote` 冲突可视化裁决、SSE 实时联动）
- **AI 与 MCP**（统一 23 工具 `ToolRegistry`、`stdio` + Streamable HTTP `/mcp`、OpenAI-compatible LLM API、分层确认 `PendingAction` 卡片）

## 架构决策概览（D1–D13）

| 编号 | 主题 | 摘要 |
| --- | --- | --- |
| D1 | 多组织模型 | 保留 `solidtime` 多组织/成员/RBAC/费率/报表，`axum 0.8 + sea-orm 1.1`（SQLite / PostgreSQL 可切换） |
| D2 | 双向同步 | 按 `org_id` 单调递增 `sync_seq` 增量推拉 + 墓碑软删 + `sync_conflicts` 三方快照可视化裁决 |
| D3 | `quiet-md` 集成 | `upstream/quiet-md` 固定提交 + `patches/` 最小裁剪（单 SQLite 符号红线，零 `rusqlite` 冲突） |
| D4 | 笔记存储 | `notes` / `note_revisions` / `note_links` / `note_entity_refs` 统一入库并参与同步与 `.md` 导入导出 |
| D5 | 自动排班 | `utf8proj 0.9.1` + 子日 15min `SlotPacker`，默认保护手动锁定块，预览 diff 后应用 |
| D6 | 两栏工作台 | 紧凑顶栏 + 100% 宽度「左主工作区 + 右侧可折叠上下文面板」 |
| D7 | HTMX WebUI | 零外部 CDN、零 Node/npm；`htmx.min.js`/CSS/JS 通过 `include_str!` 内嵌；`GET /` 支持 `Accept` 内容协商 |
| D8 | AI & MCP | 统一 `ToolRegistry` + `org_id`/RBAC 校验，读直通、写操作默认生成确认卡片（可按白名单放行 `WriteLow`） |
| D9 | 计时策略 | 组织级开关：默认允许多并行计时器与交叉时间块（自动分 lane、双口径聚合），可切换严格互斥 |
| D10 | 桌面集成 | `cpui 0.4.3` + `cpui-desktop`（`APP_ID = "io.sjgl.desktop"`、原生标题栏、托盘、全局热键、单实例、通知） |
| D11 | 导入导出 | 保留 `solidtime` 10 种导入器，新增 `pagico3` v3 SQLite、`quiet.md` 库、`SiYuan` 笔记本/ZIP 导入器（共 13 种） |
| D12 | 工程结构 | Cargo Workspace（Rust `edition = 2024`，toolchain `1.101.0`） |
| D13 | 笔记内录入 | `notes.auto_extract_tasks` 自动提取任务/工时行并附 `^t_<8hex>` / `^e_<8hex>` 短锚点，DB 幂等双向联动 |

## Workspace 目录结构

```text
├── Cargo.toml             # Workspace（resolver = "3", edition = "2024"）
├── rust-toolchain.toml    # 固定 Rust 1.101.0
├── crates/
│   ├── sjgl-core/         # 领域模型、SeaORM 实体与迁移、RBAC、聚合、Short Syntax、SjglBackend
│   ├── sjgl-sync/         # change_log、sync_seq 游标、推拉协议、三方合并与冲突裁决、SSE 事件总线
│   ├── sjgl-notes/        # fdl_core 封装、笔记/修订/反链/拼音搜索、D13 指令解析、.md 同步
│   ├── sjgl-sched/        # utf8proj 封装、依赖 DAG、15min SlotPacker、diff 预览、.proj 导出
│   ├── sjgl-import/       # solidtime 10 种 + pagico3 / quiet.md / SiYuan 导入器与 zip_safe 防护
│   ├── sjgl-ai/           # ToolRegistry、LLM 客户端、凭据加密、PendingAction、MCP（stdio/HTTP）
│   ├── sjgl-server/       # axum 0.8 REST API + /sync/* + /mcp + /events(SSE) + HTMX 离线 WebUI
│   ├── sjgl-ui/           # CPUI 0.4.3 原生桌面壳（非阻塞后台同步、离屏 PNG 回归测试）
│   └── sjgl-cli/          # 无头 CLI：serve / mcp-stdio / sync / import / export / sched / db-check
├── upstream/quiet-md/     # 固定提交的上游快照（仅作为 path 依赖，不进入 workspace members）
├── patches/               # 可重放最小裁剪补丁与说明
├── docs/                  # SPEC.md、UPSTREAM.md
└── AGENTS.md              # 项目工程红线与协作规范
```

## 环境与构建

> 工具链固定为 **`1.101.0`**（见 [rust-toolchain.toml](rust-toolchain.toml)）。如果宿主机环境变量中设置了 `RUSTUP_TOOLCHAIN`，请在执行 `cargo`/`rustc` 前加上 `unset RUSTUP_TOOLCHAIN &&`。

```bash
# 全工作区类型与语法检查
unset RUSTUP_TOOLCHAIN && cargo check --workspace --all-targets

# 全工作区测试（全部使用内存库或临时目录，不触碰真实用户目录）
unset RUSTUP_TOOLCHAIN && cargo test --workspace

# 构建桌面端与 CLI
unset RUSTUP_TOOLCHAIN && cargo build -p sjgl-ui -p sjgl-cli
```

## 快速上手

### 1. 桌面端

```bash
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-ui
```

首次启动自动初始化默认本地 SQLite 组织，无需登录即可使用；如需双向同步，在「同步与冲突」页填入远端 `sjgl-server` 地址与 Bearer Token。

### 2. CLI 与无头服务端

```bash
# 启动 HTTP + HTMX WebUI + Sync + SSE + MCP Server
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-cli -- serve --addr 127.0.0.1:8787 --db ./sjgl.db

# 启动 MCP stdio 服务（stdout 保持纯净 JSON-RPC）
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-cli -- mcp-stdio --db ./sjgl.db --org <ORG_UUID> --user <USER_UUID>

# 增量双向同步（push / pull）
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-cli -- sync --db ./sjgl.db --org <ORG_UUID> \
  --remote http://127.0.0.1:8787 --token <TOKEN> pull --limit 200

# 导入（支持 --dry-run 预览；共 13 种格式）
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-cli -- import --db ./sjgl.db --org <ORG_UUID> \
  --user <USER_UUID> --kind pagico3 --path ./pagico.db --dry-run

# 导出（solidtime-zip / csv / md-dir / proj）
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-cli -- export --db ./sjgl.db --org <ORG_UUID> \
  --format solidtime-zip --out ./export.zip

# 自动排班求解（preview / apply）与数据库体检
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-cli -- sched --db ./sjgl.db --org <ORG_UUID> preview
unset RUSTUP_TOOLCHAIN && cargo run -p sjgl-cli -- db-check --db ./sjgl.db
```

## 相关文档

- [docs/SPEC.md](docs/SPEC.md) — 完整设计决策、Workspace 结构、Schema/同步/冲突契约与里程碑门禁
- [docs/UPSTREAM.md](docs/UPSTREAM.md) — 上游依赖版本、固定 commit SHA 与升级流程
- [patches/README.md](patches/README.md) — `upstream/quiet-md` 裁剪补丁明细与重放说明
- [AGENTS.md](AGENTS.md) — 绝对工程红线（单 SQLite、CPUI、HTMX 安全、离线内嵌）

## 许可证

`AGPL-3.0-or-later`（见 [LICENSE](LICENSE)）。
