//! Streamable HTTP MCP 端点（`POST /mcp`，严格要求 Bearer Token 鉴权）。

use axum::Json;
use axum::extract::State;
use axum::routing::post;
use axum::Router;
use serde_json::Value;

use crate::ai_bridge;
use crate::auth_mw::BearerAuthUser;
use crate::contracts::ServerState;

pub fn router() -> Router<ServerState> {
    Router::new().route("/mcp", post(handle_mcp))
}

async fn handle_mcp(
    State(state): State<ServerState>,
    BearerAuthUser(auth): BearerAuthUser,
    Json(payload): Json<Value>,
) -> Json<Value> {
    let resp = ai_bridge::handle_mcp_json_rpc(&state, auth.user.id, payload).await;
    Json(resp)
}
