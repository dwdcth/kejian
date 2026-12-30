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
    if payload.get("method").and_then(Value::as_str) == Some("tools/call")
        && let Some(tool_name) = payload
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
    {
        let registry = kejian_ai::ToolRegistry::with_default_tools();
        if let Some(tool) = registry.get(tool_name)
            && tool.risk() != kejian_core::RiskLevel::Read
            && auth.require_scope("create").is_err()
        {
            let id = payload.get("id").cloned().unwrap_or(Value::Null);
            return Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32003,
                    "message": "token lacks required scope: create"
                }
            }));
        }
    }
    let resp = ai_bridge::handle_mcp_json_rpc(&state, auth.user.id, payload).await;
    Json(resp)
}
