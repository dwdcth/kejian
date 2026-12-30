//! `kejian-ai`：统一 `ToolRegistry`（RBAC + org_id）、OpenAI-compatible 客户端、
//! 分层确认 `PendingAction`、MCP `stdio` 与 Streamable HTTP。

pub mod contracts;
pub mod crypto;
pub mod llm;
pub mod mcp;
pub mod pending;
pub mod providers;
pub mod registry;

pub use contracts::{
    ChatRequest, ChatResponse, LlmProviderView, ToolSpec, UpsertProviderInput,
};
pub use llm::{AiService, LLM_TIMEOUT, MAX_RESPONSE_BYTES, MAX_TOOL_ITERATIONS};
pub use mcp::McpServer;
pub use pending::{
    ApprovedAction, approve_pending, approve_pending_with_registry, ensure_named_session,
    ensure_session, expire_stale_pending, list_pending_actions, list_pending_actions_for_user,
    reject_pending, stage_pending_action,
};
pub use providers::{
    delete_provider, get_provider_view, list_available_providers, list_providers, to_view,
    upsert_provider, validate_base_url,
};
pub use registry::ToolRegistry;
