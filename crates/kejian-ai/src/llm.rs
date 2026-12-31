//! OpenAI-compatible LLM 客户端与多轮 tool-calling 对话编排（SPEC §5.5 / D8）。
//!
//! 安全与稳定性边界：
//! - 单次 HTTP 超时 60 秒（`LLM_TIMEOUT`）；
//! - 响应体硬上限 4 MiB（`MAX_RESPONSE_BYTES`：先检 `Content-Length` 再流式累加，防 OOM）；
//! - 禁用重定向（`redirect::Policy::none()`，防 SSRF 经 302 跳转至内网/非 HTTP 协议）；
//! - 最多 8 轮工具调用迭代（`MAX_TOOL_ITERATIONS`）；
//! - `Read` 与白名单内的 `WriteLow` 工具直接执行；非白名单 `WriteLow` 及全部
//!   `WriteHigh` 工具一律拦截落库 `ai_pending_actions`，并回传合成 `tool` 消息
//!   提示模型向用户说明待确认操作。

use std::collections::HashSet;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, NaiveDateTime, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set};
use serde_json::{Value, json};
use kejian_core::auth;
use kejian_core::contracts::{Id, RiskLevel, ToolContext};
use kejian_core::entities::ai_messages;
use kejian_core::error::{KejianError, KejianResult};
use kejian_sync::SyncEventBus;
use uuid::Uuid;

use crate::contracts::{ChatRequest, ChatResponse};
use crate::pending;
use crate::providers;
use crate::registry::{ToolRegistry, sanitize_tool_args};

/// HTTP 请求超时（秒）。
pub const LLM_TIMEOUT: Duration = Duration::from_secs(60);
/// 单次 LLM HTTP 响应体最大字节数（4 MiB）。
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// 单轮对话最大 tool-calling 迭代次数。
pub const MAX_TOOL_ITERATIONS: usize = 8;
/// 载入历史消息的最大条数，避免上下文无限膨胀。
const MAX_HISTORY_MESSAGES: usize = 50;

const SYSTEM_PROMPT: &str = "You are Kejian (刻简)'s assistant. You operate strictly inside the caller's \
authenticated organization. Kejian blends time tracking, project scheduling, notes, recurring tasks \
(recurrence_rule: daily|weekdays|weekly:1,3,5|monthly:15|interval:3d|after_done:7d), and a \
Chinese-style gamification loop: 品阶 (rank/level), 修为 (XP), 心力 (HP), 青蚨 (coins), 功课/日课 \
(habits: positive/negative/both), and 雅赏 (custom rewards). Read tools execute immediately (use \
get_gamification_status, list_habits, list_rewards to inspect progress). When helping users design \
goals, habits, or rewards, call plan_gamified_goals with balanced recurring tasks, positive/negative \
habits, and redeemable rewards. Any write tool that returns status=\"pending_confirmation\" has NOT \
been executed yet; explain the staged change clearly and ask the user to approve or reject it.";

/// AI 对话服务门面。
#[derive(Clone, Debug)]
pub struct AiService {
    client: reqwest::Client,
}

impl Default for AiService {
    fn default() -> Self {
        Self::new()
    }
}

impl AiService {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(LLM_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build hardened reqwest client");
        Self { client }
    }

    /// 执行一次多轮 tool-calling 对话。
    #[allow(clippy::too_many_lines)]
    pub async fn chat(
        &self,
        db: &DatabaseConnection,
        bus_opt: Option<&SyncEventBus>,
        registry: &ToolRegistry,
        req: ChatRequest,
        device_id: &str,
    ) -> KejianResult<ChatResponse> {
        auth::require(db, req.user_id, req.organization_id, "organizations:view").await?;
        let provider = providers::resolve_provider_for_chat(
            db,
            req.organization_id,
            req.user_id,
            req.provider_id,
        )
        .await?;
        let session = pending::ensure_session(
            db,
            req.organization_id,
            req.user_id,
            req.session_id,
            &req.message,
            device_id,
        )
        .await?;

        let (history, mut last_ts) =
            load_history_messages(db, req.organization_id, session.id).await?;
        persist_message(
            db,
            req.organization_id,
            session.id,
            "user",
            &req.message,
            None,
            req.user_id,
            device_id,
            &mut last_ts,
        )
        .await?;

        let mut messages = Vec::with_capacity(history.len() + 2);
        messages.push(json!({ "role": "system", "content": SYSTEM_PROMPT }));
        messages.extend(history);
        messages.push(json!({ "role": "user", "content": req.message }));

        let openai_tools = registry.openai_tools();
        let auto_allow: HashSet<&str> = req
            .auto_allow_tools
            .iter()
            .map(String::as_str)
            .collect();
        let ctx = ToolContext {
            organization_id: req.organization_id,
            user_id: req.user_id,
            db: db.clone(),
        };

        let mut executed_tools = Vec::new();
        let mut pending_actions = Vec::new();

        for _ in 0..MAX_TOOL_ITERATIONS {
            let response_json = self
                .call_chat_completions(&provider, &messages, &openai_tools)
                .await?;
            let message = response_json
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("message"))
                .ok_or_else(|| {
                    KejianError::Internal("LLM response missing choices[0].message".into())
                })?;

            let tool_calls = message
                .get("tool_calls")
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty())
                .cloned();
            let assistant_content = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let Some(calls) = tool_calls else {
                persist_message(
                    db,
                    req.organization_id,
                    session.id,
                    "assistant",
                    &assistant_content,
                    None,
                    req.user_id,
                    device_id,
                    &mut last_ts,
                )
                .await?;
                return Ok(ChatResponse {
                    session_id: session.id,
                    reply: assistant_content,
                    executed_tools,
                    pending_actions,
                });
            };

            let calls_val = Value::Array(calls.clone());
            persist_message(
                db,
                req.organization_id,
                session.id,
                "assistant",
                &assistant_content,
                Some(calls_val.clone()),
                req.user_id,
                device_id,
                &mut last_ts,
            )
            .await?;
            messages.push(json!({
                "role": "assistant",
                "content": if assistant_content.is_empty() { Value::Null } else { Value::String(assistant_content) },
                "tool_calls": calls_val,
            }));

            for tc in calls {
                let call_id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("call_0")
                    .to_string();
                let func = tc.get("function");
                let name = func
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let raw_args = func
                    .and_then(|f| f.get("arguments"))
                    .cloned()
                    .unwrap_or(Value::String("{}".into()));
                let parsed_args = parse_tool_arguments(&raw_args);

                let tool_output = match parsed_args {
                    Err(err_msg) => json!({ "status": "error", "error": err_msg }),
                    Ok(args) => {
                        let clean_args = sanitize_tool_args(args);
                        match registry.get(&name) {
                            None => json!({
                                "status": "error",
                                "error": format!("unknown tool: {name}"),
                            }),
                            Some(tool) => {
                                let allow_direct = match tool.risk() {
                                    RiskLevel::Read => true,
                                    RiskLevel::WriteLow => auto_allow.contains(name.as_str()),
                                    RiskLevel::WriteHigh => false,
                                };
                                if allow_direct {
                                    match tool.call(&ctx, clean_args).await {
                                        Ok(val) => {
                                            executed_tools.push(name.clone());
                                            val
                                        }
                                        Err(e) => json!({
                                            "status": "error",
                                            "error": e.to_string(),
                                            "http_status": e.http_status(),
                                        }),
                                    }
                                } else {
                                    match registry.preview_diff(&ctx, &name, &clean_args).await {
                                        Err(e) => json!({
                                            "status": "error",
                                            "error": e.to_string(),
                                            "http_status": e.http_status(),
                                        }),
                                        Ok(preview) => {
                                            let staged = pending::stage_pending_action(
                                                db,
                                                bus_opt,
                                                req.organization_id,
                                                session.id,
                                                &name,
                                                clean_args,
                                                preview.clone(),
                                                req.user_id,
                                                device_id,
                                            )
                                            .await?;
                                            let action_id = staged.id;
                                            pending_actions.push(staged);
                                            json!({
                                                "status": "pending_confirmation",
                                                "pending_action_id": action_id,
                                                "tool": name,
                                                "preview": preview,
                                                "message": "该写操作已拦截并等待用户确认，尚未执行。请向用户说明操作内容并等待批准或拒绝。",
                                            })
                                        }
                                    }
                                }
                            }
                        }
                    }
                };

                let tool_content = serde_json::to_string(&tool_output)?;
                persist_message(
                    db,
                    req.organization_id,
                    session.id,
                    "tool",
                    &tool_content,
                    Some(json!({ "tool_call_id": call_id, "name": name })),
                    req.user_id,
                    device_id,
                    &mut last_ts,
                )
                .await?;
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": tool_content,
                }));
            }
        }

        let fallback = format!(
            "已达到单轮工具调用上限（{MAX_TOOL_ITERATIONS} 次），请确认待处理操作或拆分请求后重试。"
        );
        persist_message(
            db,
            req.organization_id,
            session.id,
            "assistant",
            &fallback,
            None,
            req.user_id,
            device_id,
            &mut last_ts,
        )
        .await?;
        Ok(ChatResponse {
            session_id: session.id,
            reply: fallback,
            executed_tools,
            pending_actions,
        })
    }

    async fn call_chat_completions(
        &self,
        provider: &providers::ResolvedProvider,
        messages: &[Value],
        tools: &Value,
    ) -> KejianResult<Value> {
        let base = providers::validate_base_url(&provider.base_url)?;
        let endpoint = format!("{base}/chat/completions");
        let mut body = json!({
            "model": provider.model,
            "messages": messages,
        });
        if tools.as_array().is_some_and(|a| !a.is_empty())
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("tools".to_string(), tools.clone());
            obj.insert("tool_choice".to_string(), Value::String("auto".to_string()));
        }

        let mut req = self.client.post(&endpoint).json(&body);
        if let Some(ref key) = provider.api_key {
            req = req.bearer_auth(key);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| KejianError::Internal(format!("LLM request failed: {e}")))?;

        let status = resp.status();
        if let Some(len) = resp.content_length()
            && len > MAX_RESPONSE_BYTES as u64
        {
            return Err(KejianError::BadRequest(format!(
                "LLM response exceeds {MAX_RESPONSE_BYTES} byte limit"
            )));
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| KejianError::Internal(format!("failed reading LLM response: {e}")))?
        {
            if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(KejianError::BadRequest(format!(
                    "LLM response exceeds {MAX_RESPONSE_BYTES} byte limit"
                )));
            }
            buf.extend_from_slice(&chunk);
        }

        if !status.is_success() {
            let snippet = String::from_utf8_lossy(&buf)
                .chars()
                .take(400)
                .collect::<String>();
            return Err(KejianError::Internal(format!(
                "LLM provider returned HTTP {}: {snippet}",
                status.as_u16()
            )));
        }

        serde_json::from_slice(&buf)
            .map_err(|e| KejianError::Internal(format!("invalid LLM JSON response: {e}")))
    }
}

fn parse_tool_arguments(raw: &Value) -> Result<Value, String> {
    match raw {
        Value::Object(_) => Ok(raw.clone()),
        Value::String(s) if s.trim().is_empty() => Ok(json!({})),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .map_err(|e| format!("invalid tool arguments JSON: {e}")),
        Value::Null => Ok(json!({})),
        _ => Err("tool arguments must be a JSON object or JSON string".to_string()),
    }
}

async fn load_history_messages(
    db: &DatabaseConnection,
    org_id: Id,
    session_id: Id,
) -> KejianResult<(Vec<Value>, Option<NaiveDateTime>)> {
    let mut rows = ai_messages::Entity::find()
        .filter(ai_messages::Column::OrganizationId.eq(org_id))
        .filter(ai_messages::Column::SessionId.eq(session_id))
        .filter(ai_messages::Column::DeletedAt.is_null())
        .order_by_asc(ai_messages::Column::CreatedAt)
        .order_by_asc(ai_messages::Column::Id)
        .all(db)
        .await?;
    let last_ts = rows.last().and_then(|m| m.created_at);
    if rows.len() > MAX_HISTORY_MESSAGES {
        let drop_n = rows.len() - MAX_HISTORY_MESSAGES;
        rows.drain(0..drop_n);
    }

    let mut out = Vec::with_capacity(rows.len());
    for m in rows {
        match m.role.as_str() {
            "user" | "system" => out.push(json!({ "role": m.role, "content": m.content })),
            "assistant" => {
                if let Some(tc) = m.tool_calls_json
                    && tc.is_array()
                {
                    out.push(json!({
                        "role": "assistant",
                        "content": if m.content.is_empty() { Value::Null } else { Value::String(m.content) },
                        "tool_calls": tc,
                    }));
                } else {
                    out.push(json!({ "role": "assistant", "content": m.content }));
                }
            }
            "tool" => {
                if let Some(call_id) = m
                    .tool_calls_json
                    .as_ref()
                    .and_then(|v| v.get("tool_call_id"))
                    .and_then(Value::as_str)
                {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": m.content,
                    }));
                }
            }
            _ => {}
        }
    }
    Ok((out, last_ts))
}

#[allow(clippy::too_many_arguments)]
async fn persist_message(
    db: &DatabaseConnection,
    org_id: Id,
    session_id: Id,
    role: &str,
    content: &str,
    tool_calls_json: Option<Value>,
    user_id: Id,
    device_id: &str,
    last_ts: &mut Option<NaiveDateTime>,
) -> KejianResult<ai_messages::Model> {
    let mut now = Utc::now().naive_utc();
    if let Some(prev) = *last_ts
        && now <= prev
    {
        now = prev + ChronoDuration::microseconds(1);
    }
    *last_ts = Some(now);
    let am = ai_messages::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org_id),
        session_id: Set(session_id),
        role: Set(role.to_string()),
        content: Set(content.to_string()),
        tool_calls_json: Set(tool_calls_json),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(user_id)),
        last_device_id: Set(Some(device_id.to_string())),
    };
    Ok(am.insert(db).await?)
}
