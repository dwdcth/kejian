//! `kejian-ui`：CPUI 0.4.3 纯 CPU 原生桌面壳（纯两栏工作台）。
//!
//! - 无永久左侧边栏（D6）：顶栏切换 8 大模块，下方 100% 宽度「主工作区 + 可折叠右侧上下文面板」。
//! - 零 WebKit / GTK / GDK / soup 动态库依赖；默认原生 `decorations(true)` 标题栏。
//! - 后台 Tokio 工作线程通过 [`bus::UiBus`]（`mpsc` + `cpui::Waker`）回传结果，UI 线程绝不阻塞 IO。

pub mod app;
pub mod bus;
pub mod config;
pub mod hotkey;
pub mod icon;
pub mod notify;
pub mod platform;
pub mod remote_image;
pub mod rich_canvas;
pub mod state;
pub mod sync_engine;
pub mod theme;
pub mod timeline_canvas;
pub mod tray;
pub mod views;
pub mod worker;

/// 桌面应用唯一标识（与 `Options::app_id`、`Tray`、`GlobalShortcuts`、`SingleInstance` 严格一致）。
pub const APP_ID: &str = "io.kejian.desktop";
