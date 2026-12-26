# sjgl 冻结架构与实施规格书（v1.0）

> 生成日期：2026-12-26 · 全部决策已与用户逐项确认。
> 许可证：`AGPL-3.0-or-later`（整合 `/mnt/s790/project/solidtime/rust`）。
> `APP_ID`：`io.sjgl.desktop` · 配置目录：`dirs::config_dir()/sjgl` · 数据目录：`dirs::data_local_dir()/sjgl`。

---

## 1. 已拍板决策清单（D1–D12，冻结）

| ID | 决策项 | 锁定结论 |
|---|---|---|
| D1 | 产品定位 | **保留多组织/团队能力**（复用 `solidtime/rust`：`axum 0.8 + sea-orm 1.1`，SQLite/PostgreSQL 可切换，保留组织/成员/RBAC/客户/项目/任务/标签/工时/费率/报表/导入导出）。 |
| D2 | 双向同步 | **本地完整 SQLite + 按 `org_id` 增量 `sync_seq` 双向同步 + 冲突可视化解决**。支持纯单机免登录默认本地组织开箱即用，随时绑定 Server；业务表统一含 `updated_at`、`deleted_at`（墓碑）、`sync_seq`；`sync_conflicts` 持久化 `base/local/remote` 快照与冲突字段，桌面端与 WebUI 均可可视化「保留本地 / 采用远端 / 按字段或行级 diff 合并」。 |
| D3 | `quiet-md` 集成 | **`upstream/quiet-md` + `patches/` 最小裁剪**（固定提交 `3dfcda41ac218eb246b3f60d8e014aa1f4f4d15e`），裁掉 `rusqlite`、`gix`、`keyring`、`ureq`、`tungstenite`、cloud/e2ee 等冲突或冗余依赖；一期复用 `fdl_core` 的模型、Markdown/DocxXML 互转、历史版本、拼音搜索、`links`、`siyuan` 解析。桌面端与 WebUI 一期采用「**Markdown 源码 + 实时预览**」双栏视图，保留 `editor::Core` 二期演进接口。 |
| D4 | 笔记存储与同步 | **主存统一入库**（`notes` + `note_revisions` 表，支持 `org_id`、`visibility: private \| org`、可选关联 `project_id`/`task_id`/`time_entry_id`、`[[...]]` 双向链接），与任务/工时共用 `sync_seq`、RBAC 与 `sync_conflicts` diff 裁决；支持导出/导入本地 `.md` 目录。 |
| D5 | 排班求解引擎 | **`utf8proj`（CPM + 多资源平衡 + 可解释诊断码 L001–L004）+ 自研薄层「小时/15min 时间块装箱器（Slot Packer）」**。优先直接依赖 crates.io；若缺口（如子日粒度/固定块保护/自定义约束）需改上游，采用 `upstream/utf8proj` + `patches/`（固定提交 `92d96268159035cc2b53a34467dab6c64d1f0a98`）。重算默认「保留手动锁定块 → 预览变更 diff → 确认应用」。 |
| D6 | 界面壳层 | 参考 `pagico3` **纯两栏式工作台**：顶部紧凑 Header（组织切换 · 模块 Tab · 全局自然语言快速录入 · 运行中计时胶囊 · 同步/冲突徽章）+ 下方 100% 宽度「**左主工作区 + 右侧可折叠上下文面板**」（时间轴右栏=今日面板/逾期处理/并行计时；项目下右栏=任务详情/诊断码/关联笔记；笔记下右栏=大纲/反向链接/关联任务）。 |
| D7 | Server WebUI | **HTMX + SSE（`sync_seq` 实时联动）+ 与桌面端全量功能对等**。参考 `rumi-ocr/server/src/web.rs`：单二进制 `include_str!`/`include_bytes!` 静态内嵌（vendored `htmx.min.js` + CSS + 轻量原生 JS 拖拽手势，零 CDN、零 Node 构建）、服务端模板渲染（`askama` 或 `minijinja`，自动 HTML 转义）、`GET /` `Accept` 内容协商（`text/html` vs `application/json` + `Vary: Accept` + `?format=json`）。 |
| D8 | AI 与 MCP | 共用统一 **`ToolRegistry`**（严格校验 `org_id` 与 RBAC）：对外 MCP 同时支持 **`stdio`**（CLI/本地 SQLite）和 **`Streamable HTTP /mcp`**（Server Bearer Token）。内置 **OpenAI-compatible LLM API**（支持云端及本地 Ollama/vLLM）。写操作采用**分层确认**：读直通 + 写操作默认生成可勾选变更预览卡片、人工确认后落库并写入审计；支持设置按工具白名单放开低风险直写（如记笔记/建待办/开计时）。 |
| D9 | 计时与重叠规则 | **组织级策略开关**：默认允许同一成员**多并行计时器 + 时间块交叉**（时间轴自动分 lane），聚合统计双口径输出（「任务累计时长」+「去重墙钟时长」）；组织可切换为严格互斥模式（兼容 `solidtime` 默认 `still-running`/重叠守卫）。 |
| D10 | 平台与桌面集成 | 跨平台代码规范（`decorations(true)` 原生标题栏、`cpui-desktop` 托盘 + close-to-tray + 单实例 + 全局快速录入热键 + `cpui-notify` 久跑/逾期提醒，兼容 `cargo-zigbuild`），**一期真机/无头验收以 Linux（Wayland + `cpui::Offscreen` 离屏 PNG 回归测试）为主**。 |
| D11 | `solidtime` 裁剪与导入 | **删除** `inertia.rs` 与 `ziggy_routes.json`；**保留** `oauth`/`twofactor`/`mail`（桌面默认不启 SMTP）/`storage`（S3 feature-gated）与原 10 个导入器；**新增** `pagico3` v3 SQLite 导入器、`quiet.md` 库导入器、`SiYuan` 数据库/笔记本导入器（复用 `fdl_core::siyuan` 并按需扩展）。 |
| D12 | 仓库与执行方式 | `/mnt/s790/project/sjgl` Cargo Workspace（edition 2024）；`wJ:p2` Claude Code 连续推进 **M0 → M6**，协调者每 10 分钟巡检纠偏，**暂不执行 `git commit`/`git push`**，终审独立验收通过后统一提交。 |
| D13 | 笔记内随时记录任务与时间（2026-12-26 增补，均选 A） | ① **自动提取开关**：`notes.auto_extract_tasks`（`bool`, default `true`）；保存笔记时自动提取 `- [ ]`/`- [x]` 任务行（复用 Short Syntax：`+项目 #tag 30m @日期 !deadline`）与 `- @time <HH:MM-HH:MM \| YYYY-MM-DD HH:MM-HH:MM \| @45m> <描述>` 工时行；普通清单加 `#nolink` 或关闭该笔记开关即跳过，避免误建垃圾任务。② **行尾短锚点**：已同步入库的任务/工时行尾自动附加 `^t_<8hex>` / `^e_<8hex>` 块 ID（导出 `.md` 仍可读；预览区隐藏锚点、渲染为状态/工时胶囊 + `▶` 开表按钮）。严禁文本模糊匹配重复创建——统一走 DB 锚点关联表 `note_entity_refs`（`anchor_id` per-org 唯一）保证幂等与双向联动；删除行不物理删历史任务/工时，仅解绑 ref。 |

---

## 2. 参考资产路径（只读参考 / 拷贝来源）

- `solidtime/rust`：`/mnt/s790/project/solidtime/rust`（`axum 0.8 + sea-orm 1.1`、15 组集成测试基线、`entities.rs`、`migration.rs`、`repository.rs`、`routes.rs`、`aggregation.rs`、`permissions.rs`、`oauth.rs`、`twofactor.rs`、`mail.rs`、`storage.rs`、`audit.rs`、`scheduler.rs`）。
- `rumi-ocr`：`/mnt/s790/project/rumi-ocr`
  - 共享后端门面范式：[core/src/backend.rs](/mnt/s790/project/rumi-ocr/core/src/backend.rs)
  - 离线内嵌与内容协商：[server/src/web.rs](/mnt/s790/project/rumi-ocr/server/src/web.rs) + [server/src/http.rs](/mnt/s790/project/rumi-ocr/server/src/http.rs)
  - CPUI 0.4.3 异步总线与壳层：[ui/src/bus.rs](/mnt/s790/project/rumi-ocr/ui/src/bus.rs)、[ui/src/main.rs](/mnt/s790/project/rumi-ocr/ui/src/main.rs)、[ui/src/tray.rs](/mnt/s790/project/rumi-ocr/ui/src/tray.rs)、[ui/src/hotkey.rs](/mnt/s790/project/rumi-ocr/ui/src/hotkey.rs)
- 技能/设计参考（可只读参考本机技能文件）：
  - `/home/banshan/.agents/skills/cpui-desktop-dev/SKILL.md`
  - `/home/banshan/.agents/skills/cpui-ui-design/SKILL.md`
- 外部上游：
  - `https://github.com/s1dashu/quiet-md` @ `3dfcda41ac218eb246b3f60d8e014aa1f4f4d15e` (MIT)
  - `https://github.com/alanbld/utf8proj` @ `92d96268159035cc2b53a34467dab6c64d1f0a98` (Apache-2.0)

---

## 3. Workspace 目录结构

```text
/mnt/s790/project/sjgl/
├── Cargo.toml                  # Workspace (edition = 2024, resolver = "3")
├── AGENTS.md
├── LICENSE                     # AGPL-3.0-or-later
├── docs/
│   ├── SPEC.md                 # 本文档
│   └── UPSTREAM.md             # upstream 版本、commit SHA、patch 列表与升级步骤
├── upstream/
│   ├── quiet-md/               # 固定 SHA 的 quiet-md 精简/源码快照 + 已应用 patches
│   └── utf8proj/               # （按需）当 crates.io 版本不足时引入
├── patches/
│   ├── quiet-md/               # 0001-*.patch ... (可重放)
│   └── utf8proj/               # （按需）
└── crates/
    ├── sjgl-core/              # 领域模型、SeaORM 实体与迁移、RBAC、solidtime 业务服务、
    │                           #   并行计时策略+双口径聚合、QuickCapture 自然语言解析、
    │                           #   工作流(触发器/条件/动作可选骨架)、SjglBackend 统一门面
    ├── sjgl-sync/              # change_log、sync_seq 游标、推拉协议、tombstone、
    │                           #   sync_conflicts 三方快照/字段 diff/裁决器、同步客户端与服务端内核
    ├── sjgl-notes/             # 封装 patched fdl_core（model/markdown/docxml/search/pinyin/links/diff）、
    │                           #   notes/note_revisions 服务、双向链接索引、.md 目录导出/导入
    ├── sjgl-sched/             # 封装 utf8proj-core/utf8proj-solver + 任务依赖(task_edges/project_edges)、
    │                           #   工作日历/请假/成员容量 + 小时/15min 时间块装箱器(Slot Packer)、
    │                           #   计划块锁定保护、变更 diff 预览与应用、.proj 导出
    ├── sjgl-import/            # 保留 solidtime 10 个导入器 + 新增 pagico3 v3 SQLite /
    │                           #   quiet.md 库 / SiYuan 数据库与笔记本导入器
    ├── sjgl-ai/                # 统一 ToolRegistry（RBAC+org_id）、OpenAI-compatible LLM 客户端、
    │                           #   分层确认 PendingAction、MCP 协议层（stdio + Streamable HTTP）
    ├── sjgl-server/            # axum 0.8 REST API(/api/v1/*) + /sync/* + /mcp + /events(SSE) +
    │                           #   HTMX 离线内嵌两栏 WebUI（Accept 协商）
    ├── sjgl-ui/                # CPUI 0.4.3 纯 CPU 原生桌面壳（两栏工作台 + 托盘/热键/通知/单实例 +
    │                           #   本地 SQLite + 后台同步线程 + 离屏 PNG 测试）
    └── sjgl-cli/               # CLI：serve / mcp-stdio / sync / import / export / sched / db-check
```

---

## 4. 核心数据模型增量（在 `solidtime` SeaORM 基础上扩展）

所有业务表统一具备同步列（新增迁移 `M0003+`，兼容 SQLite 与 PostgreSQL）：
- `updated_at`（UTC timestamp，毫秒或微秒精度）
- `deleted_at`（nullable UTC timestamp，墓碑软删）
- `sync_seq`（i64，本地未推送为 0，由服务端在接收写入时单调递增分配）
- `sync_version`（i64，乐观并发版本号，每次实质修改 +1）
- `last_modified_by`（nullable user_id）
- `last_device_id`（nullable string）

新增/扩展表与字段：
1. **`organizations` 扩展**：
   - `allow_overlapping_entries` (`bool`, default `true`)
   - `allow_multiple_running_timers` (`bool`, default `true`)
   - `default_daily_capacity_minutes` (`i32`, default `480`)
   - `workday_start` / `workday_end`（如 `"09:00"` / `"18:00"`）
   - `workdays_mask`（位掩码，默认 Mon–Fri）
2. **`tasks` 扩展（融合 `pagico3` 与排班字段）**：
   - `status`（`todo` | `doing` | `done` | `dropped`）
   - `due_at`（硬截止，可空）与 `scheduled_start` / `scheduled_end`（计划块起止，可空）
   - `schedule_pinned`（`bool`，手动拖拽锁定，排班重算时保护）
   - `estimate_minutes`（可空）
   - `remaining_minutes`（可基于关联 `time_entries` 自动扣减）
   - `priority`（`i32`，用于求解器竞争消解）
   - `assignee_id`（nullable member/user_id，支持多成员排班）
   - `parent_id`（nullable task_id，子任务）
   - `order_key`（`f64` 或分数字符串，拖拽排序）
   - `tags`（关联/JSON）
   - `project_id` 可空（**收件箱语义：`project_id IS NULL` 即收件箱**）
3. **`task_dependencies`（任务/项目依赖 DAG）**：
   - `id`, `organization_id`, `predecessor_type` (`task`|`project`), `predecessor_id`, `successor_type`, `successor_id`, `dep_type` (`FS`|`SS`|`FF`|`SF`), `lag_minutes` (`i32`), 写入时做**环检测**拒绝成环，外加同步列。
4. **`resource_calendars` / `member_leaves`**：
   - 工作日/班次/假期/请假区间/可用容量百分比，直接喂给 `utf8proj` 与时间块装箱器。
5. **`fixed_events`（固定日程/会议块）**：
   - 阻塞时间轴空闲槽位，供装箱器自动避让。
6. **`notes` & `note_revisions` & `note_links`**：
   - `notes`: `id`, `organization_id`, `author_id`, `visibility` (`private`|`org`), `title`, `slug`, `format` (`markdown`|`docxml`), `body`, `body_plain`（供全文/拼音检索）, `project_id?`, `task_id?`, `time_entry_id?`, `parent_note_id?`, `pinned`, `archived`, `tags`, `auto_extract_tasks`（D13，`bool` default `true`）, 同步列。
   - `note_revisions`: `id`, `note_id`, `organization_id`, `author_id`, `body`, `summary`, `created_at`（支持历史预览与恢复）。
   - `note_links`: `source_note_id`, `target_note_id`（或 `target_title`），由 `fdl_core` 链接解析刷新，支持反向链接面板。
   - `note_entity_refs`（D13）：`id`, `organization_id`, `note_id`, `anchor_id`（`^t_<8hex>`/`^e_<8hex>`，**per-org 唯一**）, `entity_type` (`task`|`time_entry`), `entity_id`, `line_hash`, `updated_at`, `deleted_at`, `sync_seq`——笔记行 ↔ 实体的幂等关联，删行仅软删解绑。
7. **`change_log`（服务端与本地变更日志）**：
   - `seq` (PK autoincrement), `organization_id`, `entity_type`, `entity_id`, `op` (`upsert`|`delete`), `version`, `changed_at`, `device_id`, `actor_user_id`, `payload_json`。
8. **`sync_state` & `sync_conflicts`**：
   - `sync_state`: `remote_url`, `organization_id`, `last_pulled_seq`, `last_pushed_seq`, `device_id`, `last_sync_at`, `last_error`。
   - `sync_conflicts`: `id`, `organization_id`, `entity_type`, `entity_id`, `base_json`, `local_json`, `remote_json`, `conflict_fields_json`, `status` (`open`|`resolved_local`|`resolved_remote`|`resolved_merged`), `resolved_by`, `resolved_at`, `created_at`。
   - `sync_base_snapshots`：记录最近一次与服务端达成一致的实体快照，用于精确 3-way 冲突检测与字段级自动无冲突合并（不同字段各改各的自动合并，同一字段两边都改才产生 `sync_conflicts`！）。
9. **`ai_providers` & `ai_sessions` & `ai_messages` & `ai_pending_actions`**：
   - 保存 OpenAI-compatible 提供商配置（API key 本地加密/脱敏回显，不回传明文）、对话记录、待人工确认的写操作预览卡片（`tool_name`, `args_json`, `preview_diff_json`, `status: pending|applied|rejected|expired`）、工具免确认白名单。
10. **`settings`（两层）**：
    - `key`, `scope` (`local`|`synced`), `organization_id?`, `value_json`, `updated_at`（`local` 不同步：主题/窗口尺寸/托盘/热键/同步 URL/Token/端口；`synced` 随组织同步：默认容量/工作时段/快速语法开关/AI 免确认策略默认值）。

---

## 5. 关键子系统契约

### 5.1 双向同步与冲突可视化（`sjgl-sync`）
- **端点**：
  - `POST /api/v1/sync/push`：接收 `{ device_id, organization_id, changes: [...] }`，按 RBAC 逐条校验权限：
    - 校验 `base_version` == 服务端当前 `sync_version`（无冲突直接应用并分配新 `sync_seq`）；
    - 若版本分叉且存在 `base_json`：尝试**字段级 3-way merge**（仅一边改动的字段自动合并）；若同一字段双边都改（或文本类笔记正文冲突），返回 `conflict` 详情，同时在本地/服务端持久化 `sync_conflicts`（状态 `open`），绝不静默丢数据！
  - `GET /api/v1/sync/pull?org_id=...&since_seq=...&limit=...`：返回有序 `changes` + `next_seq` + `has_more`（对 `notes` 仅返回 `visibility='org'` 或当前用户 `private` 的笔记）。
  - `GET /api/v1/sync/conflicts` / `POST /api/v1/sync/conflicts/{id}/resolve`：支持 `keep_local`、`keep_remote`、`merge`（传入字段选择或手工合并后的笔记正文）。
- **实时性**：服务端每提交一条 `change_log`，通过 `tokio::sync::broadcast` 推到 `GET /events`（SSE），携带 `{ org_id, seq, entity_type, entity_id, op }`，驱动 HTMX WebUI 局部刷新 & 桌面端触发增量拉取。

### 5.2 笔记引擎（`sjgl-notes` + `upstream/quiet-md`）
- 在 `upstream/quiet-md` 通过最小 patch 为 `fdl_core` 添加/调整 feature，确保默认构建：
  - **零 `rusqlite` / `sqlite-wasm-rs` / `gix` / `keyring` / `ureq` / `tungstenite` / `ml-kem` / `pele-rs` 路径冲突**；
  - 保留 `model`、`markdown`、`docxml`、`diff`/`changes`、`search`、`spell`（拼音搜索）、`links`、`siyuan`（如依赖轻量）。
- Markdown 渲染为 HTML 时经过安全转义/白名单 sanitizer（如 `ammonia`），严禁 raw `<script>` / `javascript:` 注入 WebUI。
- 笔记编辑一期：源码编辑 + 实时 HTML/结构预览 + 历史版本 diff 抽屉 + `[[双向链接]]` + 反向链接 + 拼音/关键词搜索 + 导出/导入 `.md` 目录。保留 `fdl_core::editor::Core` trait/adapter 接口，供二期接入 CPUI 富文本画布。

### 5.2.1 笔记内任务/工时提取与双向联动（D13）
- `parse_note_directives(markdown) -> Vec<NoteDirective>`：纯函数，提取任务行与 `- @time` 工时行；**严格忽略围栏代码块内容与 `#nolink` 行**；复用 Short Syntax 解析（`+项目 #tag 30m @日期 !deadline`）。
- `sync_note_directives(note_id)`：事务同步引擎——
  - 无锚点行：创建正式 `tasks`/`time_entries`（未显式 `+项目` 时继承笔记 `project_id`/`task_id`），回写 `^t_<8hex>`/`^e_<8hex>` 锚点到正文行尾；
  - 已有锚点行：双向更新（`- [x]` ↔ `status=done`、标题变化同步；冲突走既有冲突规则，**不重复建实体**）；
  - 删除行：不物理删历史任务/工时，仅软删解绑 `note_entity_refs`（防误删工时数据）。
- `update_note_line_from_entity(entity_type, entity_id)`：任务板/时间轴改完成态或停表回填耗时时，同步回写笔记行（`- [ ]`→`- [x]`、更新工时胶囊信息）。
- **M3 测试门禁**：围栏代码块忽略、`#nolink` 跳过、重复保存幂等（不重复建任务/工时）、`- [x]`↔`done` 双向回写、`@time` 解析与项目继承、删行不误删 `time_entries`、多端同步不撞锚点。

### 5.3 自动求解与排班（`sjgl-sched` + `utf8proj`）
- `Scheduler::preview(&ScheduleRequest) -> SchedulePreview`（纯函数，无副作用）：
  1. 将组织内活跃项目/任务、`task_dependencies`、`resource_calendars`、`member_leaves` 转为 `utf8proj_core::Project`；
  2. 调用 `utf8proj_solver::CpmSolver::with_leveling()` 计算 CPM、关键路径、时差、资源平衡与可解释诊断码；
  3. 对未锁定任务（`!schedule_pinned`）调用自研 `SlotPacker`（15 分钟槽位，尊重工作日历、请假、`fixed_events`、已锁定计划块及已完成实际工时），按优先级与 `deadline` 装箱生成建议的 `(scheduled_start, scheduled_end, assignee_id)`；
  4. 返回 `changes`（新旧时间对比）、`warnings` / `diagnostics`（环依赖/超载/逾期不可行）、`critical_path`、`unscheduled_tasks`。
- `Scheduler::apply(&preview_id_or_changes)`：在事务内更新未锁定任务并写入 `change_log` + 审计。
- 若发现 `utf8proj` crates.io 版本无法满足关键需求，立即拉入 `upstream/utf8proj`（`@ 92d96268159035cc2b53a34467dab6c64d1f0a98`）+ `patches/utf8proj/*.patch`。

### 5.4 导入器（`sjgl-import`）
- 保留 `solidtime/rust` 全部 10 个导入器（Solidtime ZIP、Toggl CSV/JSON ZIP、Clockify、Harvest、generic CSV 等）与导出 ZIP/CSV。
- 新增 3 个导入器（全部支持 `--dry-run` / 预览报告 + 幂等 ID 映射防重复导入）：
  1. **`pagico3` v3 SQLite 导入器**：读取 `tasks`、`time_records`、`projects`、`project_edges`（映射到 `task_dependencies`），`project_id IS NULL` 保持收件箱语义。
  2. **`quiet.md` 库导入器**：读取 Quiet.md 目录库，利用 `fdl_core` 解析文档正文/标题/附件引用/历史并导入 `notes` + `note_revisions`。
  3. **`SiYuan` 导入器**：解析 SiYuan 笔记本导出包/工作空间 `.sy` JSON 与资源（利用 `fdl_core::siyuan` 模块，如缺失结构则补齐解析），保留目录层级、`((块引用))` 转换及文档属性。

### 5.5 AI & MCP（`sjgl-ai`）
- `ToolRegistry` 统一工具清单（每项标 `RiskLevel::Read | WriteLow | WriteHigh`、JSON Schema、RBAC 权限校验）：
  - 读工具：`list_orgs`, `list_projects`, `list_tasks`, `get_today_summary`, `list_time_entries`, `aggregate_time`, `search_notes`, `get_note`, `preview_schedule`, `list_sync_conflicts`。
  - 写工具（Low 默认可按白名单放开）：`start_timer`, `stop_timer`, `create_task`, `create_note`, `append_note`, `log_time_entry`。
  - 写工具（High 默认必须确认卡片）：`update_task`, `delete_task`, `update_note`, `apply_schedule`, `create_project`, `add_dependency`, `resolve_conflict`。
- MCP 协议实现 JSON-RPC 2.0：`sjgl-cli mcp-stdio`（stdin/stdout）与 `POST /mcp`（Streamable HTTP，Bearer API Token）。
- OpenAI-compatible 客户端（`reqwest` 或 `ureq` rustls）：多轮 tool-calling 循环，自动拦截写操作生成 `ai_pending_actions` 卡片（用户勾选确认后统一执行并写入 `change_log` + 审计）。

### 5.6 桌面端（`sjgl-ui`, CPUI 0.4.3）与 HTMX WebUI（`sjgl-server`）
- **统一两栏架构（桌面与 Web 完全同构）**：
  - 顶栏：组织切换 · 主视图切换（`时间轴` / `任务与收件箱` / `项目排班` / `笔记` / `报表` / `AI 助手` / `同步与冲突` / `团队与设置`）· 全局快速录入框（支持 Short Syntax：`#tag +项目 30m @日期 !deadline`）· 运行中计时胶囊（`N ⏱`，支持 Stop-all）· 冲突/同步状态徽章。
  - 左主区 + 可折叠右栏上下文面板：
    - `时间轴`：左=日/周时间轴（实际块实心、计划块半透明、固定日程灰底、交叉自动分 lane、now 指示线、拖拽/缩放/边缘吸附/±5min）；右=今日面板（运行中、今日任务并集、逾期集中三键「改期/完成/放弃」、Σ预估 vs 可用时间超载提示、双口径当日统计）。
    - `任务与收件箱`：左=收件箱（`project_id IS NULL`）置顶 + 按项目/状态分组 + 行内录入；右=任务详情/依赖/工时/关联笔记。
    - `项目排班`：左=甘特图 + 项目/任务 DAG 依赖视图 + 「预览排班」/「应用排班」/ 导出 `.proj`；右=任务/依赖编辑器 + `utf8proj` 诊断码列表（L001–L004 等）+ 成员容量与请假入口。
    - `笔记`：左=列表/搜索（含拼音）+ Markdown 源码编辑与实时预览双栏；右=大纲 / `[[反向链接]]` / 关联任务与项目 / 历史版本 diff 抽屉。**D13：预览区任务行渲染 `▶` 开表 / `✓` 完成胶囊与 `@time` 工时胶囊（隐藏行尾锚点）；笔记级「自动提取任务」开关；工具栏一键「▶ 为当前笔记开表」。**
    - `报表`：时间聚合（12 分组键、双口径累计/去重墙钟、计费金额、导出 CSV/ZIP）。
    - `AI 助手`：对话 + 自然语言快速整理（长文→笔记+任务拆解+估时）+ 可勾选变更预览确认卡片。
    - `同步与冲突`：同步状态/手动同步/Server 绑定 + **冲突可视化裁决器**（并排 diff `base/local/remote`，字段级勾选保留或笔记正文手工合并）。
    - `团队与设置`：组织/成员/角色/邀请/API Token/2FA/导入导出（含 Pagico3/Quiet.md/SiYuan）/策略开关（并行计时/重叠允许）/AI 提供商与免确认白名单/外观主题/快捷键/托盘。
- **CPUI 桌面端额外要求**：
  - 按 `cpui-ui-design` 拆分为 `theme.rs`（明/暗三层表面梯度 + 强调色预设）、`app.rs`、`views/<page>.rs`、`views/modals.rs`、`bus.rs`（`UiBus` + `Waker`）、`tray.rs`、`hotkey.rs`、`notify.rs`。
  - 编写 `#[cfg(test)]` 离屏 PNG 渲染回归测试（1280×800，覆盖全部主视图浅色/深色与冲突/AI 确认弹窗），导出到临时目录供验收审查。

---

## 6. 里程碑路线与验收门禁（M0 → M6）

> 每个里程碑完成后必须跑绿该阶段测试并零警告，严禁带红灯跳阶段。

- **M0：Workspace 骨架 + `upstream/` patch 零冲突验证**
  - 初始化 Cargo Workspace、拉取并精简 `upstream/quiet-md`（生成 `patches/quiet-md/*.patch` 与 `docs/UPSTREAM.md`）、确认 `utf8proj` 依赖可用（如不足则同样建 `upstream/utf8proj`）。
  - 门禁：`cargo check --workspace` 零错误；验证单个测试二进制同时链接 `sea-orm(sqlx-sqlite)` + `fdl_core` **无 `libsqlite3-sys` 符号冲突**。
- **M1：`sjgl-core` 迁移 + 扩展 Schema + 并行计时/策略**
  - 从 `/mnt/s790/project/solidtime/rust` 迁移核心模块（删除 `inertia.rs`/`ziggy_routes.json`），拆出 `SjglBackend` 门面，完成 M0003+ 扩展迁移（同步列/tasks/task_dependencies/calendars/fixed_events/notes/change_log/sync_conflicts/ai_*/settings，**含 D13：`notes.auto_extract_tasks` 列与 `note_entity_refs` 表**），实现组织级并行计时开关 + 双口径聚合（累计 vs 去重墙钟）+ Short Syntax 解析器。
  - 门禁：原有 `solidtime` 核心测试全部迁入并绿灯 + 新增并行计时/重叠策略/双口径聚合/DAG 环检测/Short Syntax 单测。
- **M2：`sjgl-sync` 双向增量同步 + 3-way 合并 + 冲突可视化内核**
  - 实现 `change_log`、push/pull、RBAC 写入校验、tombstone、3-way 字段级合并、`sync_conflicts` 生成与裁决（`keep_local`/`keep_remote`/`merge`）、SSE 事件广播通道。
  - 门禁：双内存/临时 SQLite 实例回环集成测试（离线互改不同字段自动合并；同字段双改生成冲突不丢数据；笔记正文冲突 diff 裁决；删除墓碑传播；RBAC 越权拒绝；断续分页拉取 `sync_seq`）。
- **M3：`sjgl-notes` + `sjgl-sched` + `sjgl-import`**
  - `sjgl-notes` 封装 patched `fdl_core`（CRUD/修订/diff/拼音搜索/双向链接/sanitize HTML/`.md` 导入导出）+ **D13：`parse_note_directives`/`sync_note_directives`/`update_note_line_from_entity` 与全套测试门禁**。
  - `sjgl-sched` 封装 `utf8proj` + `SlotPacker`（锁定块保护、预览 diff、应用、`.proj` 导出）。
  - `sjgl-import` 迁入 10 个 `solidtime` 导入器 + 新增 `pagico3` v3、`quiet.md`、`SiYuan` 导入器（带 dry-run 与幂等去重）。
  - 门禁：各 crate 单测与端到端样本导入/往返测试全绿（测试自造临时样本文件）。
- **M4：`sjgl-ai` + MCP（`stdio` + `Streamable HTTP`）**
  - `ToolRegistry`（RBAC + 风险分层）、OpenAI-compatible 客户端（支持 mock HTTP 服务测试）、`ai_pending_actions` 确认/拒绝/白名单直写、MCP JSON-RPC 2.0 `stdio` 与 HTTP 处理器。
  - 门禁：mock LLM 端到端 tool-calling 确认流测试 + MCP 协议契约测试（工具枚举/读调用/写拦截/RBAC 拒绝）。
- **M5：`sjgl-server` REST + Sync + MCP + SSE + 离线 HTMX 两栏 WebUI**
  - 完整 Axum 路由、vendored `htmx.min.js` + `include_str!` 模板/CSS/轻量 JS、`Accept` 内容协商、SSE 实时刷新、全量两栏视图（含冲突可视化裁决、AI 预览卡片、甘特/时间轴/笔记双栏、团队管理、导入导出；**D13：笔记预览区渲染任务行 `▶`/`✓` 与 `@time` 工时胶囊（隐藏锚点）、笔记级自动提取开关、一键「为当前笔记开表」**）。
  - 门禁：API/HTMX/SSE/Accept 协商/XSS 转义/BodyLimit 集成测试全绿；确认零外部 CDN URL。
- **M6：`sjgl-ui` CPUI 0.4.3 两栏桌面壳 + `sjgl-cli` + 全面验收**
  - 完成 CPUI 桌面壳（全部 8 大视图两栏化 + 明/暗主题 + `UiBus` + 托盘/close-to-tray/热键/单实例/通知 + 后台同步循环）、`sjgl-cli` 子命令、`cargo test --workspace` 全绿、离屏 PNG 导出（1280×800 全部主视图明/暗 + 关键弹窗）并核验 `ldd` 零 `webkit`/`gtk`/`soup`。
  - 门禁：全 workspace 零错误零新增警告构建 + 全测试二次复跑无抖动 + `ldd` 审计报告 + 离屏 PNG 产物清单。
