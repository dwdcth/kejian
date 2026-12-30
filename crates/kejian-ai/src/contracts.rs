//! 跨 crate 冻结契约（Wave 2 定稿，供 `kejian-server`/`kejian-ui`/`kejian-cli` 调用）。

use serde::{Deserialize, Serialize};
use kejian_core::contracts::{Id, PendingAction, RiskLevel};

/// 提供商脱敏视图（严禁包含明文 API Key）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmProviderView {
    pub id: Id,
    pub organization_id: Option<Id>,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key_hint: Option<String>,
    pub has_api_key: bool,
    pub enabled: bool,
}

/// 新建/更新提供商入参（`api_key = None` 时保留旧密钥，空串表示清除）。
#[derive(Debug, Clone, Deserialize)]
pub struct UpsertProviderInput {
    pub id: Option<Id>,
    pub organization_id: Option<Id>,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub enabled: bool,
}

/// 对话请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub organization_id: Id,
    pub user_id: Id,
    pub session_id: Option<Id>,
    pub provider_id: Option<Id>,
    pub message: String,
    /// 允许免确认直写的 `WriteLow` 工具名白名单（`WriteHigh` 恒需人工确认）。
    #[serde(default)]
    pub auto_allow_tools: Vec<String>,
}

/// 对话响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResponse {
    pub session_id: Id,
    pub reply: String,
    /// 本轮触发的读/白名单直写工具名。
    pub executed_tools: Vec<String>,
    /// 本轮被拦截并落库 `ai_pending_actions` 等待人工确认的写操作卡片。
    pub pending_actions: Vec<PendingAction>,
}

/// 工具元信息（供 MCP `tools/list` 与设置页白名单展示）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub risk: RiskLevel,
    pub args_schema: serde_json::Value,
}
