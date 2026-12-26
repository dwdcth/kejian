# sjgl — AI 协作与工程红线

`sjgl` 是融合 **时间追踪（solidtime）+ 项目自动排班（utf8proj）+ 笔记（quiet-md）+ 两栏式工作台（pagico3 参考）+ AI/MCP + 本地桌面/Server 双向同步（含冲突可视化解决）** 的 Rust 原生全栈应用（许可证：`AGPL-3.0-or-later`）。

接手必读：[docs/SPEC.md](docs/SPEC.md) —— 全部已拍板设计决策（D1–D12）、Workspace 结构、Schema/同步/冲突裁决、Upstream Patch 规范、M0–M6 里程碑与验收门禁。

## 绝对红线

1. **禁止修改外部参考仓库**：`/mnt/s790/project/solidtime` 和 `/mnt/s790/project/rumi-ocr` 仅作只读参考与拷贝源，绝不修改其任何文件。
2. **禁止 `git push` / `git commit`**：除非协调者明确通知，所有改动留在工作区，留待终审独立验收后统一处理。
3. **禁止并发冲突与残留调试物**：不留 `todo!()`、`unimplemented!()`、`dbg!()`、临时 `DIAG-` 打印或无意义 `println!`；所有测试必须使用临时目录或内存库（`sqlite::memory:`），绝不触碰真实 `~` 用户数据目录。
4. **`upstream/` 与 `patches/` 维护规范**：
   - `upstream/quiet-md`（固定提交 `3dfcda41ac218eb246b3f60d8e014aa1f4f4d15e`）与按需引入的 `upstream/utf8proj`（固定提交 `92d96268159035cc2b53a34467dab6c64d1f0a98`）均须保留最小、可复现的 `patches/*.patch` 文件与 `patches/README.md` 说明，禁止直接无记录地大改上游源码。
   - **单 SQLite 符号红线**：同一二进制内严禁同时链接两套冲突的 `libsqlite3-sys`（`fdl_core` 原带 `rusqlite 0.43 bundled`，与 `sea-orm` 的 `sqlx-sqlite` 冲突，必须在 `upstream/quiet-md` patch 中裁剪 `rusqlite` / `gix` / `keyring` / `ureq` / `tungstenite` / cloud 等非必需依赖）。
5. **SQLite 前缀查询坑（来自 pagico3 事故）**：`LIKE 'A-%'` 中 `-` 是字面字符，前缀序号匹配必须用 `GLOB prefix || '[0-9]*'`，禁止用 `_ =` 吞掉初始化/序号查询错误。
6. **CPUI 0.4.3 桌面端红线**：
   - 默认保持 `decorations(true)` 原生标题栏，严禁在 macOS 上自绘右侧 `[−][□][×]`。
   - `APP_ID = "io.sjgl.desktop"` 在 `Options::app_id`、`Tray`、`GlobalShortcuts`、`SingleInstance` 必须完全一致。
   - Close-to-tray 严禁调用 `hide_window()`；走关闭 `Window::MAIN` + `reopen_main` 状态位。
   - `ui.file_dialog_result("key")` 必须在视图顶层每帧无条件轮询。
   - 循环渲染交互控件外层必须包 `ui.key(stable_id, |ui| ...)`。
   - 虚拟化 `ui.table` 的 `.show` 闭包内禁止直接改状态，统一延迟收集动作。
   - 避免 `E0502`/`E0499`：先提取 `let t = ui.theme();` 或 `accent` 值再调 `ui.text(...)`。
   - `Shortcut::parse` 用连字符 `-`（如 `"alt-q"`），解析配置串时统一把 `+` 转 `-`、`cmd/command/meta->super`、`option->alt`、`control->ctrl`。
   - 任一弹窗打开时禁止 `Esc` 顺带触发隐藏主窗。
   - 零 `webkit` / `gtk` / `gdk` / `soup` 动态库依赖。
7. **HTMX WebUI 安全与离线红线**：
   - 零外部 CDN、零 Node/npm 构建步骤；`htmx.min.js`、CSS、原生 JS 全部通过 `include_str!` / `include_bytes!` 静态打进二进制。
   - `GET /` 按 `Accept` 头中 `text/html` 与 `application/json` 最高 `q` 值协商（支持 `?format=json`），响应附 `Vary: Accept`；`/api` 恒 JSON、`/web` 恒 HTML。
   - 严禁把用户输入/笔记/任务标题未转义拼入 HTML（模板层强制自动转义，Markdown 渲染必须 sanitize，JS 禁用危险 `innerHTML`）。
   - 大文件上传（导入/备份）需显式放大 `axum::extract::DefaultBodyLimit`。
   - 非 HTTPS 局域网环境复制功能提供 `<textarea>` + `document.execCommand('copy')` 降级。
8. **每阶段必须自测绿灯**：每个里程碑完成后执行对应 `cargo check` / `cargo test`（确认零警告、无失败），再进入下一里程碑；禁止跳过测试硬闯。
9. **Claude Code 审查时间上限**：所有派发给 Claude Code 的代码审查均须明确标注 **最长 30 分钟硬上限**（单轨子代理软上限 ~20 分钟，输出停滞即收口、2 分钟无响应即截断合并），避免卡死。
