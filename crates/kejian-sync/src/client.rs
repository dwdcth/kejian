//! 同步客户端抽象与本地辅助：`SyncClient` trait、本地回环客户端、
//! 可注入传输的 HTTP 客户端（本 crate 不依赖任何 HTTP 库）。
//!
//! ## 客户端本地编辑流程（单机 / 离线）
//! 1. 先 pull（[`apply_pulled`] 把服务端记录写入本地 `sync_base_snapshots`，
//!    快照 `sync_version` = 所见服务端版本 = 下一次 push 的 base version）；
//! 2. 本地编辑用 [`stage_local_edit`] 覆盖快照载荷的若干字段（**不动**
//!    `sync_version`，保留 base 供服务端 3-way 判定）；
//! 3. [`build_push_request`] 由快照构造 `PushRequest`（`version` 即 base）；
//! 4. push 后再次 pull，把 `Merged` 的合并结果与新版本同步回本地。
//!
//! > 已知限制（Wave 2 `kejian-server`/`kejian-cli` 层补齐）：[`apply_pulled`]
//! > 是服务端权威覆盖（last-write-wins），会覆盖尚未 push 的本地离线编辑；
//! > 客户端侧应在推完再拉，或由上层先做本地 3-way 再调 [`apply_pulled`]。

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::Utc;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, EntityTrait, Set, TransactionTrait, Unchanged,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use kejian_core::{
    ChangeRecord, ConflictPayload, Id, PullResponse, PushOutcome, PushRequest, RemoteSyncStatus,
    Resolution, KejianError, KejianResult, SyncOp,
};

use crate::change_log;
use crate::engine::{self, ApplyContext, EntityApplier};
use crate::entities::{self, sync_base_snapshots};
use crate::events::SyncEventBus;

/// 远端 `GET /api/v1/auth/me` 返回的用户信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUser {
    pub id: Id,
    pub name: String,
    pub email: String,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub week_start: Option<String>,
}

/// 远端 `GET /api/v1/auth/me` 返回的组织摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteOrgSummary {
    pub id: Id,
    pub name: String,
    #[serde(default)]
    pub currency: Option<String>,
}

/// 远端 `GET /api/v1/auth/me` 返回的成员关系项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMembership {
    pub id: Id,
    pub organization: RemoteOrgSummary,
    #[serde(default)]
    pub role: Option<String>,
}

/// 远端 `GET /api/v1/auth/me` 应答。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMe {
    pub user: RemoteUser,
    #[serde(default)]
    pub current_organization_id: Option<Id>,
    #[serde(default)]
    pub organizations: Vec<RemoteMembership>,
}

/// 同步客户端抽象（dyn 安全：返回装箱 Future）。
///
/// `push` 发送本机待推变更并得到逐条结果；`pull` 以游标拉取服务端变更。
pub trait SyncClient: Send + Sync {
    fn push(
        &self,
        req: PushRequest,
    ) -> Pin<Box<dyn Future<Output = KejianResult<Vec<PushOutcome>>> + Send + '_>>;

    fn pull(
        &self,
        organization_id: Id,
        since_seq: i64,
        limit: u64,
        user_id: Option<Id>,
    ) -> Pin<Box<dyn Future<Output = KejianResult<PullResponse>> + Send + '_>>;
}

// ------------------------------------------------------------- LoopbackClient

/// 本地回环客户端：直连同一 [`DatabaseConnection`]，供桌面单机模式与
/// 回环测试使用（不经网络）。默认 RBAC 放行；可用 [`with_rbac`] 注入。
///
/// [`with_rbac`]: LoopbackClient::with_rbac
pub struct LoopbackClient {
    db: DatabaseConnection,
    bus: Arc<SyncEventBus>,
    rbac: Arc<dyn Fn(Id, &str) -> KejianResult<()> + Send + Sync>,
}

impl LoopbackClient {
    /// 创建默认放行 RBAC 的回环客户端。
    pub fn new(db: DatabaseConnection, bus: Arc<SyncEventBus>) -> Self {
        Self {
            db,
            bus,
            rbac: Arc::new(|_user_id, _entity_type| Ok(())),
        }
    }

    /// 注入自定义 RBAC 回调（与 [`crate::engine::push_changes`] 的 `rbac`
    /// 同语义：`Fn(user_id, entity_type) -> KejianResult<()>`）。
    pub fn with_rbac(
        mut self,
        rbac: Arc<dyn Fn(Id, &str) -> KejianResult<()> + Send + Sync>,
    ) -> Self {
        self.rbac = rbac;
        self
    }
}

impl SyncClient for LoopbackClient {
    fn push(
        &self,
        req: PushRequest,
    ) -> Pin<Box<dyn Future<Output = KejianResult<Vec<PushOutcome>>> + Send + '_>> {
        Box::pin(async move {
            engine::push_changes(
                &self.db,
                Some(self.bus.as_ref()),
                &req,
                self.rbac.as_ref(),
                None,
            )
            .await
        })
    }

    fn pull(
        &self,
        organization_id: Id,
        since_seq: i64,
        limit: u64,
        user_id: Option<Id>,
    ) -> Pin<Box<dyn Future<Output = KejianResult<PullResponse>> + Send + '_>> {
        Box::pin(async move {
            change_log::pull_changes(&self.db, organization_id, since_seq, limit, user_id).await
        })
    }
}

// ----------------------------------------------------------- HttpSyncClient

/// 与传输层无关的 HTTP 请求（由调用方提供的 transport 实际发送）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// `"GET"` / `"POST"`。
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// 与传输层无关的 HTTP 响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// 注入式 HTTP 传输函数：`HttpRequest -> Future<HttpResponse>`。
///
/// 真实实现（reqwest / hyper / 单元测试假实现）放在 `kejian-server` /
/// `kejian-cli` / 测试层，本 crate 不引任何 HTTP 库。
pub type HttpTransport<'a> = dyn Fn(
        HttpRequest,
    ) -> Pin<Box<dyn Future<Output = KejianResult<HttpResponse>> + Send>>
    + Send
    + Sync
    + 'a;

/// 远程 HTTP 同步客户端（预留实现）：把 push/pull 映射到
/// `POST /api/v1/sync/push` 与 `GET /api/v1/sync/pull?org_id=…&since_seq=…
/// &limit=…`（**身份一律由 Bearer Token 派生**，无 `user_id` 参数），
/// JSON 编解码用 [`serde_json`]。
pub struct HttpSyncClient<'a> {
    base_url: String,
    bearer_token: String,
    transport: &'a HttpTransport<'a>,
}

impl<'a> HttpSyncClient<'a> {
    /// `base_url` 如 `http://127.0.0.1:8787`；`bearer_token` 放进
    /// `Authorization: Bearer <token>`。
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
        transport: &'a HttpTransport<'a>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            bearer_token: bearer_token.into(),
            transport,
        }
    }

    fn headers(&self, content_type: &str) -> Vec<(String, String)> {
        vec![
            (
                "Authorization".to_owned(),
                format!("Bearer {}", self.bearer_token),
            ),
            ("Content-Type".to_owned(), content_type.to_owned()),
        ]
    }

    /// 拉取当前 Bearer Token 对应的远端账号与所属组织列表（`GET /api/v1/auth/me`）。
    pub async fn fetch_me(&self) -> KejianResult<RemoteMe> {
        let http_req = HttpRequest {
            method: "GET",
            url: format!("{}/api/v1/auth/me", self.base_url),
            headers: self.headers("application/json"),
            body: Vec::new(),
        };
        let resp = (self.transport)(http_req).await?;
        if !(200..300).contains(&resp.status) {
            return Err(map_http_error(resp.status, &resp.body));
        }
        Ok(serde_json::from_slice::<RemoteMe>(&resp.body)?)
    }

    /// 在远端账号下幂等创建保留本地 UUID 的组织（`POST /api/v1/organizations`）。
    pub async fn create_remote_organization(
        &self,
        id: Id,
        name: &str,
        currency: Option<&str>,
    ) -> KejianResult<()> {
        let body = serde_json::to_vec(&serde_json::json!({
            "id": id,
            "name": name,
            "currency": currency,
        }))?;
        let http_req = HttpRequest {
            method: "POST",
            url: format!("{}/api/v1/organizations", self.base_url),
            headers: self.headers("application/json"),
            body,
        };
        let resp = (self.transport)(http_req).await?;
        if !(200..300).contains(&resp.status) {
            return Err(map_http_error(resp.status, &resp.body));
        }
        Ok(())
    }

    /// 获取指定组织的远端同步统计与待拉取变更数（`GET /api/v1/sync/status?org_id=...&since_seq=...`）。
    pub async fn fetch_sync_status(
        &self,
        org_id: Id,
        since_seq: i64,
    ) -> KejianResult<RemoteSyncStatus> {
        let http_req = HttpRequest {
            method: "GET",
            url: format!(
                "{}/api/v1/sync/status?org_id={org_id}&since_seq={}",
                self.base_url,
                since_seq.max(0)
            ),
            headers: self.headers("application/json"),
            body: Vec::new(),
        };
        let resp = (self.transport)(http_req).await?;
        if !(200..300).contains(&resp.status) {
            return Err(map_http_error(resp.status, &resp.body));
        }
        Ok(serde_json::from_slice::<RemoteSyncStatus>(&resp.body)?)
    }

    /// 拉取指定组织在远端尚未裁决的冲突列表（`GET /api/v1/sync/conflicts?org_id=...&status=open`）。
    pub async fn list_open_conflicts(&self, org_id: Id) -> KejianResult<Vec<ConflictPayload>> {
        let http_req = HttpRequest {
            method: "GET",
            url: format!(
                "{}/api/v1/sync/conflicts?org_id={org_id}&status=open",
                self.base_url
            ),
            headers: self.headers("application/json"),
            body: Vec::new(),
        };
        let resp = (self.transport)(http_req).await?;
        if !(200..300).contains(&resp.status) {
            return Err(map_http_error(resp.status, &resp.body));
        }
        let v: Value = serde_json::from_slice(&resp.body)?;
        let Some(arr) = v.get("data").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| Id::parse_str(s).ok())
                .ok_or_else(|| KejianError::Internal("conflict missing id".into()))?;
            let organization_id = item
                .get("organization_id")
                .and_then(Value::as_str)
                .and_then(|s| Id::parse_str(s).ok())
                .ok_or_else(|| KejianError::Internal("conflict missing organization_id".into()))?;
            if organization_id != org_id {
                return Err(KejianError::Forbidden(format!(
                    "remote conflict {id} organization_id mismatch: expected {org_id}, got {organization_id}"
                )));
            }
            let entity_id = item
                .get("entity_id")
                .and_then(Value::as_str)
                .and_then(|s| Id::parse_str(s).ok())
                .ok_or_else(|| KejianError::Internal("conflict missing entity_id".into()))?;
            let entity_type = item
                .get("entity_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let conflict_fields = item
                .get("conflict_fields")
                .and_then(Value::as_array)
                .map(|fs| {
                    fs.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            out.push(ConflictPayload {
                id,
                organization_id,
                entity_type,
                entity_id,
                base_json: item.get("base_json").filter(|x| !x.is_null()).cloned(),
                local_json: item.get("local_json").cloned().unwrap_or(Value::Null),
                remote_json: item.get("remote_json").cloned().unwrap_or(Value::Null),
                conflict_fields,
                status: item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("open")
                    .to_owned(),
            });
        }
        Ok(out)
    }

    /// 将冲突裁决提交到远端权威执行（`POST /api/v1/sync/conflicts/{id}/resolve`）。
    pub async fn resolve_remote_conflict(
        &self,
        org_id: Id,
        conflict_id: Id,
        resolution: &Resolution,
    ) -> KejianResult<ChangeRecord> {
        let mut payload = serde_json::to_value(resolution)?;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("organization_id".to_owned(), Value::String(org_id.to_string()));
        }
        let http_req = HttpRequest {
            method: "POST",
            url: format!(
                "{}/api/v1/sync/conflicts/{conflict_id}/resolve",
                self.base_url
            ),
            headers: self.headers("application/json"),
            body: serde_json::to_vec(&payload)?,
        };
        let resp = (self.transport)(http_req).await?;
        if !(200..300).contains(&resp.status) {
            return Err(map_http_error(resp.status, &resp.body));
        }
        let v: Value = serde_json::from_slice(&resp.body)?;
        let change_val = v
            .get("change")
            .ok_or_else(|| KejianError::Internal("resolve response missing change".into()))?;
        Ok(serde_json::from_value::<ChangeRecord>(change_val.clone())?)
    }
}

fn map_http_error(status: u16, body: &[u8]) -> KejianError {
    let message = String::from_utf8_lossy(body).trim().to_owned();
    match status {
        401 => KejianError::Unauthorized,
        403 => KejianError::Forbidden(message),
        404 => KejianError::NotFound(message),
        400 | 422 => KejianError::BadRequest(message),
        _ => KejianError::Internal(format!("同步 HTTP {status}：{message}")),
    }
}

impl SyncClient for HttpSyncClient<'_> {
    fn push(
        &self,
        req: PushRequest,
    ) -> Pin<Box<dyn Future<Output = KejianResult<Vec<PushOutcome>>> + Send + '_>> {
        Box::pin(async move {
            let body = serde_json::to_vec(&req)?;
            let http_req = HttpRequest {
                method: "POST",
                url: format!("{}/api/v1/sync/push", self.base_url),
                headers: self.headers("application/json"),
                body,
            };
            let resp = (self.transport)(http_req).await?;
            if !(200..300).contains(&resp.status) {
                return Err(map_http_error(resp.status, &resp.body));
            }
            #[derive(serde::Deserialize)]
            #[serde(untagged)]
            enum PushWireResponse {
                Bare(Vec<PushOutcome>),
                Wrapped { outcomes: Vec<PushOutcome> },
            }
            match serde_json::from_slice::<PushWireResponse>(&resp.body)? {
                PushWireResponse::Bare(outcomes) => Ok(outcomes),
                PushWireResponse::Wrapped { outcomes } => Ok(outcomes),
            }
        })
    }

    fn pull(
        &self,
        organization_id: Id,
        since_seq: i64,
        limit: u64,
        user_id: Option<Id>,
    ) -> Pin<Box<dyn Future<Output = KejianResult<PullResponse>> + Send + '_>> {
        Box::pin(async move {
            // 审查 P0（IDOR）：HTTP 侧绝不在 URL 携带 `user_id`——服务端
            // 必须从 Bearer Token/Session 派生身份；此参数仅 Loopback 直连
            // 时有效（函数签名保留以统一 trait）。
            let _ = user_id;
            let url = format!(
                "{}/api/v1/sync/pull?org_id={}&since_seq={}&limit={}",
                self.base_url, organization_id, since_seq, limit
            );
            let http_req = HttpRequest {
                method: "GET",
                url,
                headers: self.headers("application/json"),
                body: Vec::new(),
            };
            let resp = (self.transport)(http_req).await?;
            if !(200..300).contains(&resp.status) {
                return Err(map_http_error(resp.status, &resp.body));
            }
            Ok(serde_json::from_slice::<PullResponse>(&resp.body)?)
        })
    }
}

// --------------------------------------------------------- 客户端本地助手

/// 暂存本地离线编辑：把 `overlay` 的顶层字段覆盖到本地快照载荷上。
///
/// **不改** `sync_version`——它保持“客户端最后见到的服务端版本”，即下次
/// push 的 base version。快照不存在时以 `sync_version = 0` 新建。
pub async fn stage_local_edit<C>(
    db: &C,
    organization_id: Id,
    entity_type: &str,
    entity_id: Id,
    overlay: &Value,
) -> KejianResult<()>
where
    C: ConnectionTrait,
{
    let overlay_obj = overlay
        .as_object()
        .ok_or_else(|| KejianError::BadRequest("stage_local_edit 的 overlay 必须是 JSON 对象".to_owned()))?;
    match entities::load_snapshot(db, organization_id, entity_id).await? {
        Some(m) => {
            let mut payload = m.payload_json.clone();
            if payload.is_object() {
                if let Some(obj) = payload.as_object_mut() {
                    for (k, v) in overlay_obj {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            } else {
                payload = overlay.clone();
            }
            let am = sync_base_snapshots::ActiveModel {
                organization_id: Unchanged(m.organization_id),
                entity_id: Unchanged(m.entity_id),
                entity_type: Unchanged(m.entity_type),
                payload_json: Set(payload),
                sync_version: Unchanged(m.sync_version),
                captured_at: Set(Utc::now()),
            };
            sync_base_snapshots::Entity::update(am).exec(db).await?;
        }
        None => {
            let am = sync_base_snapshots::ActiveModel {
                organization_id: Set(organization_id),
                entity_id: Set(entity_id),
                entity_type: Set(entity_type.to_owned()),
                payload_json: Set(overlay.clone()),
                sync_version: Set(0),
                captured_at: Set(Utc::now()),
            };
            sync_base_snapshots::Entity::insert(am).exec(db).await?;
        }
    }
    Ok(())
}

/// 由本地快照构造 push 请求：每个 `entity_id` 生成一条 `op = upsert` 的
/// [`ChangeRecord`]，其 `version` 取快照 `sync_version`（base version）。
pub async fn build_push_request<C>(
    db: &C,
    organization_id: Id,
    device_id: &str,
    actor_user_id: Option<Id>,
    entity_ids: &[Id],
) -> KejianResult<PushRequest>
where
    C: ConnectionTrait,
{
    let mut changes = Vec::with_capacity(entity_ids.len());
    for &entity_id in entity_ids {
        let snap = entities::load_snapshot(db, organization_id, entity_id)
            .await?
            .ok_or_else(|| {
                KejianError::NotFound(format!("本地缺少 sync_base_snapshots：{entity_id}"))
            })?;
        changes.push(ChangeRecord {
            seq: 0,
            organization_id,
            entity_type: snap.entity_type,
            entity_id,
            op: SyncOp::Upsert,
            version: snap.sync_version,
            changed_at: Utc::now(),
            device_id: device_id.to_owned(),
            actor_user_id,
            payload_json: snap.payload_json,
        });
    }
    Ok(PushRequest {
        device_id: device_id.to_owned(),
        organization_id,
        changes,
    })
}

/// 把一次 pull 应答应用到本地库：逐条覆盖 `sync_base_snapshots`
/// （`sync_version` = 记录携带的新服务端版本），可选镜像进本地
/// `change_log`（本地单调 seq），并推进 `sync_state.last_pulled_seq`。
///
/// 墓碑记录同样覆盖快照（载荷为 `deleted = true` 的最小标记），使本地
/// 后续 push/pull 能按墓碑语义裁决。
pub async fn apply_pulled<C>(
    db: &C,
    organization_id: Id,
    resp: &PullResponse,
    mirror_local_log: bool,
    device_id: &str,
) -> KejianResult<()>
where
    C: ConnectionTrait,
{
    for rec in &resp.changes {
        if rec.organization_id != organization_id {
            return Err(KejianError::BadRequest(format!(
                "pull 记录 organization_id 不匹配：{}",
                rec.organization_id
            )));
        }
        if rec.op == SyncOp::Upsert && rec.payload_json.is_null() {
            // 跳过空载荷占位 upsert，防止把本地基线快照打回 NULL。
            continue;
        }
        entities::upsert_snapshot(
            db,
            organization_id,
            &rec.entity_type,
            rec.entity_id,
            &rec.payload_json,
            rec.version,
        )
        .await?;
        if mirror_local_log {
            let _ = change_log::insert_change_row(
                db,
                change_log::NewChange {
                    organization_id,
                    entity_type: &rec.entity_type,
                    entity_id: rec.entity_id,
                    op: rec.op,
                    version: rec.version,
                    device_id,
                    actor_user_id: rec.actor_user_id,
                    payload: &rec.payload_json,
                },
            )
            .await?;
        }
    }
    change_log::upsert_sync_state(
        db,
        organization_id,
        device_id,
        Some(resp.next_seq),
        None,
        None,
    )
    .await?;
    Ok(())
}

/// 将一次 pull 应答同事务应用到本地 `sync_base_snapshots`、业务实体表（经 [`EntityApplier`]）
/// 与可选的 `change_log`，并推进 `sync_state.last_pulled_seq`。
///
/// 位于 `skip_business_entities` 中的实体（如当前存在未裁决冲突）会跳过快照与业务表覆盖，
/// 避免在人工裁决前覆盖本地编辑。
pub async fn apply_pulled_with_applier(
    db: &DatabaseConnection,
    organization_id: Id,
    resp: &PullResponse,
    mirror_local_log: bool,
    device_id: &str,
    applier: Option<&dyn EntityApplier>,
    skip_business_entities: &HashSet<Id>,
) -> KejianResult<()> {
    let txn = db.begin().await?;
    for rec in &resp.changes {
        if rec.organization_id != organization_id {
            return Err(KejianError::BadRequest(format!(
                "pull 记录 organization_id 不匹配：{}",
                rec.organization_id
            )));
        }
        if rec.op == SyncOp::Upsert && rec.payload_json.is_null() {
            continue;
        }
        if skip_business_entities.contains(&rec.entity_id) {
            continue;
        }
        entities::upsert_snapshot(
            &txn,
            organization_id,
            &rec.entity_type,
            rec.entity_id,
            &rec.payload_json,
            rec.version,
        )
        .await?;
        if let Some(ap) = applier {
            ap.apply(
                &txn,
                ApplyContext {
                    organization_id,
                    entity_type: &rec.entity_type,
                    entity_id: rec.entity_id,
                    op: rec.op,
                    payload: &rec.payload_json,
                    new_version: rec.version,
                    new_seq: rec.seq,
                    device_id: &rec.device_id,
                    actor_user_id: rec.actor_user_id,
                },
            )
            .await?;
        }
        if mirror_local_log {
            let _ = change_log::insert_change_row(
                &txn,
                change_log::NewChange {
                    organization_id,
                    entity_type: &rec.entity_type,
                    entity_id: rec.entity_id,
                    op: rec.op,
                    version: rec.version,
                    device_id,
                    actor_user_id: rec.actor_user_id,
                    payload: &rec.payload_json,
                },
            )
            .await?;
        }
    }
    txn.commit().await?;
    change_log::upsert_sync_state(
        db,
        organization_id,
        device_id,
        Some(resp.next_seq),
        None,
        None,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn list_open_conflicts_rejects_mismatched_org() {
        let req_org = Id::new_v4();
        let other_org = Id::new_v4();
        let conflict_id = Id::new_v4();
        let entity_id = Id::new_v4();
        let body = serde_json::json!({
            "data": [{
                "id": conflict_id,
                "organization_id": other_org,
                "entity_type": "note",
                "entity_id": entity_id,
                "conflict_fields": ["title"],
                "status": "open",
            }]
        })
        .to_string();
        let transport: Arc<HttpTransport> = Arc::new(move |_req| {
            let b = body.clone().into_bytes();
            Box::pin(async move {
                Ok(HttpResponse {
                    status: 200,
                    body: b,
                })
            })
        });
        let client = HttpSyncClient::new("http://example.invalid", "tok", transport.as_ref());
        let err = client.list_open_conflicts(req_org).await.unwrap_err();
        assert!(matches!(err, KejianError::Forbidden(_)), "expected Forbidden, got {err:?}");
    }
}
