//! `kejian-ai` 服务端薄桥接层：完整委托给 `kejian_ai` 真实实现（加密密钥存储、
//! 23 工具 `ToolRegistry` + RBAC、OpenAI-compatible 多轮 tool-calling、
//! 原子审批 `PendingAction`、MCP JSON-RPC 2.0）。

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};
use serde_json::{Value, json};
use kejian_ai::contracts::{
    ChatRequest, ChatResponse, LlmProviderView, ToolSpec, UpsertProviderInput,
};
use kejian_ai::{AiService, McpServer, ToolRegistry, pending, providers};
use kejian_core::auth::permissions_in_org;
use kejian_core::contracts::{Id, PendingAction, ToolContext};
use kejian_core::entities::{ai_messages, ai_sessions, settings};
use kejian_core::{KejianError, KejianResult};
use uuid::Uuid;

use crate::contracts::ServerState;

/// 暴露完整 23 个统一工具元信息（MCP 与设置页白名单共用）。
pub fn builtin_tool_specs() -> Vec<ToolSpec> {
    ToolRegistry::with_default_tools().specs()
}

/// 列出组织成员当前可用的 AI 提供商（脱敏视图，严禁明文密钥）。
pub async fn list_providers(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
) -> KejianResult<Vec<LlmProviderView>> {
    providers::list_available_providers(db, org_id, user_id).await
}

/// 新建/更新 AI 提供商（走 `kejian_ai::providers` 真实 `v1:` Encrypt-then-MAC 封装）。
pub async fn upsert_provider(
    db: &DatabaseConnection,
    org_id: Id,
    actor_id: Id,
    device_id: &str,
    mut input: UpsertProviderInput,
) -> KejianResult<LlmProviderView> {
    if input.organization_id.is_none() {
        input.organization_id = Some(org_id);
    }
    providers::upsert_provider(db, actor_id, input, device_id).await
}

/// 列出调用者可见的待确认 `PendingAction` 卡片（管理员可见全组织，普通成员仅本人会话）。
pub async fn list_pending_actions(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
) -> KejianResult<Vec<PendingAction>> {
    pending::list_pending_actions_for_user(db, org_id, user_id, None).await
}

/// 列出用户在该组织内的 AI 对话消息。
pub async fn list_session_messages(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
    session_id: Option<Id>,
) -> KejianResult<(Option<Id>, Vec<ai_messages::Model>)> {
    let sid = match session_id {
        Some(id) => Some(id),
        None => ai_sessions::Entity::find()
            .filter(ai_sessions::Column::OrganizationId.eq(org_id))
            .filter(ai_sessions::Column::UserId.eq(user_id))
            .filter(ai_sessions::Column::DeletedAt.is_null())
            .order_by_desc(ai_sessions::Column::UpdatedAt)
            .one(db)
            .await?
            .map(|s| s.id),
    };
    let Some(sid) = sid else {
        return Ok((None, Vec::new()));
    };
    let msgs = ai_messages::Entity::find()
        .filter(ai_messages::Column::OrganizationId.eq(org_id))
        .filter(ai_messages::Column::SessionId.eq(sid))
        .filter(ai_messages::Column::DeletedAt.is_null())
        .order_by_asc(ai_messages::Column::CreatedAt)
        .all(db)
        .await?;
    Ok((Some(sid), msgs))
}

/// 执行 OpenAI-compatible 多轮 tool-calling 对话（读直通 + 写拦截生成确认卡片）。
pub async fn chat(state: &ServerState, req: ChatRequest) -> KejianResult<ChatResponse> {
    let registry = ToolRegistry::with_default_tools().with_device_id(&state.device_id);
    AiService::new()
        .chat(&state.db, Some(&state.bus), &registry, req, &state.device_id)
        .await
}

/// 审批通过一条 `PendingAction` 并原子执行对应工具。
pub async fn approve_pending_action(
    state: &ServerState,
    org_id: Id,
    user_id: Id,
    action_id: Id,
) -> KejianResult<PendingAction> {
    let approved = pending::approve_pending(
        &state.db,
        Some(&state.bus),
        org_id,
        user_id,
        action_id,
        &state.device_id,
    )
    .await?;
    Ok(approved.action)
}

/// 拒绝一条 `PendingAction` 并广播 SSE 变更事件。
pub async fn reject_pending_action(
    state: &ServerState,
    org_id: Id,
    user_id: Id,
    action_id: Id,
) -> KejianResult<PendingAction> {
    pending::reject_pending(&state.db, Some(&state.bus), org_id, user_id, action_id, &state.device_id).await
}

/// MCP JSON-RPC 2.0 处理器（严格从已认证 `user_id` 校验 `org_id` 成员身份）。
pub async fn handle_mcp_json_rpc(state: &ServerState, user_id: Id, req_json: Value) -> Value {
    let id = req_json.get("id").cloned().unwrap_or(Value::Null);
    let method = req_json.get("method").and_then(Value::as_str).unwrap_or("");
    let args = req_json
        .get("params")
        .and_then(|p| p.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));

    let org_id = match resolve_tool_org(&state.db, user_id, &args).await {
        Ok(oid) => oid,
        Err(e) => {
            // `initialize`/`ping`/`tools/list` 允许无组织上下文的发现，tools/call 严格拦截。
            if method == "tools/call" {
                let code = match e {
                    KejianError::Forbidden(_) => -32003,
                    KejianError::BadRequest(_) => -32602,
                    _ => -32000,
                };
                return json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code, "message": e.to_string() }
                });
            }
            Uuid::nil()
        }
    };

    let registry = ToolRegistry::with_default_tools().with_device_id(&state.device_id);
    let mut server = McpServer::new(registry).with_event_bus(state.bus.as_ref().clone());
    if org_id != Uuid::nil()
        && let Ok(Some(row)) = settings::Entity::find()
            .filter(settings::Column::Key.eq("ai.auto_allow_tools"))
            .filter(settings::Column::Scope.eq("synced"))
            .filter(settings::Column::OrganizationId.eq(org_id))
            .filter(settings::Column::DeletedAt.is_null())
            .one(&state.db)
            .await
        && let Ok(allowed) = serde_json::from_value::<Vec<String>>(row.value_json)
    {
        server = server.with_auto_allow(allowed);
    }
    let ctx = ToolContext {
        organization_id: org_id,
        user_id,
        db: state.db.clone(),
    };
    server
        .handle_json_rpc(&ctx, req_json)
        .await
        .unwrap_or_else(|| json!({ "jsonrpc": "2.0", "id": Value::Null, "result": Value::Null }))
}

async fn resolve_tool_org(db: &DatabaseConnection, user_id: Id, args: &Value) -> KejianResult<Id> {
    if let Some(raw) = args.get("organization_id").and_then(Value::as_str) {
        let oid = Uuid::parse_str(raw)
            .map_err(|_| KejianError::BadRequest("invalid organization_id".into()))?;
        let perms = permissions_in_org(db, user_id, oid).await?;
        if perms.is_empty() {
            return Err(KejianError::Forbidden("not a member of organization".into()));
        }
        return Ok(oid);
    }
    let memberships = kejian_core::repository::Repositories { db }
        .memberships_of_user(user_id)
        .await?;
    memberships
        .into_iter()
        .next()
        .map(|(_, o)| o.id)
        .ok_or_else(|| KejianError::Forbidden("no organization membership".into()))
}
