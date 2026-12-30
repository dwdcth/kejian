//! `kejian-server`：axum REST `/api/v1/*` + `/sync/*` + `/mcp` + `/events` SSE +
//! 离线内嵌 HTMX 两栏 WebUI（`Accept` 内容协商）。

pub mod ai_bridge;
pub mod auth_mw;
pub mod contracts;
pub mod error;
pub mod html;
pub mod note_sink;
pub mod routes_api;
pub mod routes_mcp;
pub mod routes_sync;
pub mod routes_web;
pub mod sched_store;
pub mod sync_applier;
pub mod views;
pub mod web;

use std::net::SocketAddr;

use axum::extract::DefaultBodyLimit;
use axum::routing::get;
use axum::Router;
use kejian_core::KejianResult;

pub use contracts::ServerState;

/// 请求体大小上限（64 MiB，容纳大型导入 ZIP / Pagico3 / SiYuan 包上传）。
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 构造完整 Axum 路由（含静态资源、内容协商、REST、同步、SSE、MCP、WebUI）。
pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/assets/htmx.min.js", get(web::asset_htmx))
        .route("/assets/app.css", get(web::asset_css))
        .route("/assets/app.js", get(web::asset_js))
        .route("/assets/editor.js", get(web::asset_editor))
        .route("/favicon.svg", get(web::favicon_svg))
        .merge(routes_web::router())
        .merge(routes_api::router())
        .merge(routes_sync::router())
        .merge(routes_mcp::router())
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

/// 启动 HTTP 服务（支持 Ctrl-C / SIGTERM 优雅关停）。
pub async fn serve(state: ServerState, addr: SocketAddr) -> KejianResult<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, build_router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(kejian_core::KejianError::Io)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
