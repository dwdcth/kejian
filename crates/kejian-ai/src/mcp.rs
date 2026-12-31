//! MCP JSON-RPC 2.0 服务层（`stdio` + Streamable HTTP `POST /mcp` 共用）。
//!
//! - 协议版本：`2024-11-05`
//! - 支持方法：`initialize`、`notifications/initialized`、`ping`、`tools/list`、`tools/call`
//! - 安全红线：
//!   1. `tools/list` 与 `tools/call` 一律校验 `ctx.user_id` 是 `ctx.organization_id` 活跃成员；
//!   2. 严格忽略/剥离 `arguments` 中任何伪造的 `organization_id` / `user_id`；
//!   3. `WriteHigh` 一律落库 `PendingAction`（严禁采信客户端伪造的 `_confirmed`），
//!      仅服务端 `pending::approve_pending` 可执行；非白名单 `WriteLow` 同理；
//!      一律拦截为 `ai_pending_actions` 并返回 `{ status: "pending_confirmation", pending_action }`，
//!      绝不静默执行未确认的高风险写操作。

use std::collections::HashSet;

use serde_json::{Value, json};
use kejian_core::auth;
use kejian_core::contracts::{RiskLevel, ToolContext};
use kejian_core::error::{KejianError, KejianResult};
use kejian_sync::SyncEventBus;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::pending;
use crate::registry::{ToolRegistry, sanitize_tool_args};

const PROTOCOL_VERSION: &str = "2024-11-05";
const MCP_SESSION_TITLE: &str = "MCP";
const MAX_STDIO_LINE_BYTES: usize = 4 * 1024 * 1024;

/// MCP JSON-RPC 2.0 服务器。
pub struct McpServer {
    registry: ToolRegistry,
    auto_allow_tools: HashSet<String>,
    bus: Option<SyncEventBus>,
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new(ToolRegistry::with_default_tools())
    }
}

impl McpServer {
    pub fn new(registry: ToolRegistry) -> Self {
        Self {
            registry,
            auto_allow_tools: HashSet::new(),
            bus: None,
        }
    }

    pub fn with_auto_allow(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.auto_allow_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_event_bus(mut self, bus: SyncEventBus) -> Self {
        self.bus = Some(bus);
        self
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// 处理单条 JSON-RPC 2.0 消息（通知返回 `None`）。
    pub async fn handle_json_rpc(&self, ctx: &ToolContext, value: Value) -> Option<Value> {
        let Some(obj) = value.as_object() else {
            return Some(json_rpc_error(Value::Null, -32600, "Invalid Request"));
        };
        let id_opt = obj.get("id").cloned();
        let jsonrpc = obj.get("jsonrpc").and_then(Value::as_str);
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(json_rpc_error(
                id_opt.unwrap_or(Value::Null),
                -32600,
                "Invalid Request: missing method",
            ));
        };
        if jsonrpc != Some("2.0") {
            return Some(json_rpc_error(
                id_opt.unwrap_or(Value::Null),
                -32600,
                "Invalid Request: jsonrpc must be '2.0'",
            ));
        }

        // 通知类消息不回包。
        if matches!(method, "notifications/initialized" | "notifications/cancelled") {
            return None;
        }
        let Some(id) = id_opt else {
            return None;
        };

        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str);
                let negotiated = match requested {
                    Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => v,
                    _ => PROTOCOL_VERSION,
                };
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": "kejian-mcp",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }
                }))
            }
            "ping" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            })),
            "resources/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "resources": [] }
            })),
            "prompts/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "prompts": [] }
            })),
            "tools/list" => Some(self.handle_tools_list(ctx, id).await),
            "tools/call" => Some(self.handle_tools_call(ctx, id, params).await),
            _ => Some(json_rpc_error(id, -32601, &format!("Method not found: {method}"))),
        }
    }

    async fn handle_tools_list(&self, ctx: &ToolContext, id: Value) -> Value {
        if let Err(err) =
            auth::require(&ctx.db, ctx.user_id, ctx.organization_id, "organizations:view").await
        {
            return kejian_err_to_rpc(id, &err);
        }
        let tools: Vec<Value> = self
            .registry
            .specs()
            .into_iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "inputSchema": spec.args_schema,
                    "annotations": {
                        "riskLevel": spec.risk,
                    }
                })
            })
            .collect();
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tools }
        })
    }

    async fn handle_tools_call(&self, ctx: &ToolContext, id: Value, params: Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return json_rpc_error(id, -32602, "Invalid params: missing tool name");
        };
        let raw_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        if !raw_args.is_object() && !raw_args.is_null() {
            return json_rpc_error(id, -32602, "Invalid params: arguments must be an object");
        }
        let Some(tool) = self.registry.get(name) else {
            return json_rpc_error(id, -32602, &format!("Unknown tool: {name}"));
        };

        // 成员资格先验拦截（非成员直接以 JSON-RPC 错误拒绝）。
        if let Err(err) =
            auth::require(&ctx.db, ctx.user_id, ctx.organization_id, "organizations:view").await
        {
            return kejian_err_to_rpc(id, &err);
        }

        // 严禁采信 args 内伪造的 organization_id / user_id / _confirmed。
        // WriteHigh 一律落 PendingAction，仅服务端 approve_pending 状态机放行。
        let clean_args = sanitize_tool_args(raw_args);

        let execute_now = match tool.risk() {
            RiskLevel::Read => true,
            RiskLevel::WriteLow => self.auto_allow_tools.contains(name),
            RiskLevel::WriteHigh => false,
        };

        if execute_now {
            let res = if name == "resolve_conflict" {
                crate::registry::execute_resolve_conflict(
                    ctx,
                    self.bus.as_ref(),
                    clean_args,
                    self.registry.device_id(),
                )
                .await
            } else {
                tool.call(ctx, clean_args).await
            };
            return match res {
                Ok(val) => mcp_tool_ok(id, val),
                Err(err) => mcp_tool_err(id, &err),
            };
        }

        // 未确认写操作：先做权限/归属校验与 diff 预览，再落库 PendingAction。
        let preview = match self.registry.preview_diff(ctx, name, &clean_args).await {
            Ok(p) => p,
            Err(err) => return mcp_tool_err(id, &err),
        };
        let session = match pending::ensure_named_session(
            &ctx.db,
            ctx.organization_id,
            ctx.user_id,
            MCP_SESSION_TITLE,
            self.registry.device_id(),
        )
        .await
        {
            Ok(s) => s,
            Err(err) => return kejian_err_to_rpc(id, &err),
        };
        let staged = match pending::stage_pending_action(
            &ctx.db,
            self.bus.as_ref(),
            ctx.organization_id,
            session.id,
            name,
            clean_args,
            preview,
            ctx.user_id,
            self.registry.device_id(),
        )
        .await
        {
            Ok(a) => a,
            Err(err) => return kejian_err_to_rpc(id, &err),
        };

        mcp_tool_ok(
            id,
            json!({
                "status": "pending_confirmation",
                "pending_action": staged,
            }),
        )
    }

    /// 运行换行分隔 JSON-RPC 2.0 `stdio` 服务循环（供 `kejian-cli mcp-stdio` 调用）。
    pub async fn run_stdio(&self, ctx: ToolContext) -> KejianResult<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut reader = BufReader::new(stdin);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let mut oversized = false;
            loop {
                let avail = reader.fill_buf().await?;
                if avail.is_empty() {
                    break;
                }
                if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                    let take = pos + 1;
                    if !oversized && buf.len().saturating_add(take) <= MAX_STDIO_LINE_BYTES {
                        buf.extend_from_slice(&avail[..take]);
                    } else {
                        oversized = true;
                    }
                    reader.consume(take);
                    break;
                }
                let len = avail.len();
                if !oversized && buf.len().saturating_add(len) <= MAX_STDIO_LINE_BYTES {
                    buf.extend_from_slice(avail);
                } else {
                    oversized = true;
                }
                reader.consume(len);
            }
            if buf.is_empty() && !oversized {
                break;
            }
            let response = if oversized {
                Some(json_rpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: line exceeds 4 MiB limit",
                ))
            } else {
                match std::str::from_utf8(&buf) {
                    Ok(line) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(val) => self.handle_json_rpc(&ctx, val).await,
                            Err(err) => Some(json_rpc_error(
                                Value::Null,
                                -32700,
                                &format!("Parse error: {err}"),
                            )),
                        }
                    }
                    Err(_) => Some(json_rpc_error(
                        Value::Null,
                        -32700,
                        "Parse error: invalid UTF-8 input",
                    )),
                }
            };
            if let Some(resp) = response {
                let mut encoded = serde_json::to_string(&resp)?;
                encoded.push('\n');
                stdout.write_all(encoded.as_bytes()).await?;
                stdout.flush().await?;
            }
        }
        Ok(())
    }
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn kejian_err_to_rpc(id: Value, err: &KejianError) -> Value {
    let code = match err {
        KejianError::Unauthorized => -32001,
        KejianError::Forbidden(_) => -32003,
        KejianError::NotFound(_) => -32004,
        KejianError::BadRequest(_) | KejianError::DependencyCycle(_) => -32602,
        _ => -32000,
    };
    json_rpc_error(id, code, &err.to_string())
}

fn mcp_tool_ok(id: Value, structured: Value) -> Value {
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".to_string());
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "structuredContent": structured,
            "isError": false,
        }
    })
}

fn mcp_tool_err(id: Value, err: &KejianError) -> Value {
    let structured = json!({
        "status": "error",
        "http_status": err.http_status(),
        "error": err.to_string(),
    });
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": err.to_string() }],
            "structuredContent": structured,
            "isError": true,
        }
    })
}
