//! `ai_providers` CRUD（仅返回脱敏视图 `LlmProviderView`，严禁泄露明文 API Key）。

use std::fmt;

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, Set, Unchanged,
};
use serde_json::json;
use kejian_core::auth;
use kejian_core::contracts::{Id, SyncOp};
use kejian_core::entities::ai_providers;
use kejian_core::error::{KejianError, KejianResult};
use kejian_sync::change_log::{NewChange, append_change};
use uuid::Uuid;

use crate::contracts::{LlmProviderView, UpsertProviderInput};
use crate::crypto;

/// 内部解密后的提供商配置（手写 `Debug` 隐去 `api_key`）。
#[derive(Clone)]
pub(crate) struct ResolvedProvider {
    pub id: Id,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
}

impl fmt::Debug for ResolvedProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedProvider")
            .field("id", &self.id)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// 校验 LLM `base_url`：仅允许 `http` / `https` 且必须有合法 host，
/// 拒绝 `file://` 等危险 scheme（允许 `127.0.0.1` / `localhost` 供本地 Ollama/vLLM 与测试使用）。
pub fn validate_base_url(raw: &str) -> KejianResult<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(trimmed)
        .map_err(|e| KejianError::BadRequest(format!("invalid LLM base_url: {e}")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(KejianError::BadRequest(format!(
                "unsupported LLM base_url scheme: {other}"
            )));
        }
    }
    if url.host_str().is_none_or(|h| h.is_empty()) {
        return Err(KejianError::BadRequest("LLM base_url must include a host".into()));
    }
    Ok(trimmed.to_string())
}

/// 模型行 → 脱敏视图（绝不包含明文或密文 API Key）。
pub fn to_view(m: &ai_providers::Model) -> LlmProviderView {
    LlmProviderView {
        id: m.id,
        organization_id: m.organization_id,
        name: m.name.clone(),
        base_url: m.base_url.clone(),
        model: m.model.clone(),
        api_key_hint: m.api_key_hint.clone(),
        has_api_key: m.api_key_encrypted.is_some(),
        enabled: m.enabled,
    }
}

/// 构造写入 `change_log` 的脱敏载荷（严禁包含明文或本机包裹后的密文 Key）。
fn redacted_change_payload(m: &ai_providers::Model) -> serde_json::Value {
    json!({
        "id": m.id,
        "organization_id": m.organization_id,
        "name": m.name,
        "base_url": m.base_url,
        "model": m.model,
        "api_key_hint": m.api_key_hint,
        "has_api_key": m.api_key_encrypted.is_some(),
        "enabled": m.enabled,
        "deleted": m.deleted_at.is_some(),
    })
}

async fn check_scope(
    db: &DatabaseConnection,
    user_id: Id,
    org_id: Option<Id>,
    write: bool,
) -> KejianResult<()> {
    if let Some(org) = org_id {
        let perm = if write {
            "organizations:update"
        } else {
            "organizations:view"
        };
        auth::require(db, user_id, org, perm).await?;
    }
    Ok(())
}

fn org_condition(org_id: Option<Id>, user_id: Id) -> Condition {
    match org_id {
        Some(org) => Condition::all().add(ai_providers::Column::OrganizationId.eq(org)),
        None => Condition::all()
            .add(ai_providers::Column::OrganizationId.is_null())
            .add(ai_providers::Column::LastModifiedBy.eq(user_id)),
    }
}

/// 列出指定作用域内的活跃提供商（`org_id = None` 仅个人本地配置且严格限本人；`Some(org)` 仅组织配置）。
pub async fn list_providers(
    db: &DatabaseConnection,
    org_id: Option<Id>,
    user_id: Id,
) -> KejianResult<Vec<LlmProviderView>> {
    check_scope(db, user_id, org_id, false).await?;
    let rows = ai_providers::Entity::find()
        .filter(org_condition(org_id, user_id))
        .filter(ai_providers::Column::DeletedAt.is_null())
        .order_by_asc(ai_providers::Column::Name)
        .order_by_asc(ai_providers::Column::Id)
        .all(db)
        .await?;
    Ok(rows.iter().map(to_view).collect())
}

/// 列出某组织成员当前可用的提供商（组织配置 + 本人个人配置）。
pub async fn list_available_providers(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
) -> KejianResult<Vec<LlmProviderView>> {
    check_scope(db, user_id, Some(org_id), false).await?;
    let rows = ai_providers::Entity::find()
        .filter(
            Condition::any()
                .add(ai_providers::Column::OrganizationId.eq(org_id))
                .add(
                    Condition::all()
                        .add(ai_providers::Column::OrganizationId.is_null())
                        .add(ai_providers::Column::LastModifiedBy.eq(user_id)),
                ),
        )
        .filter(ai_providers::Column::DeletedAt.is_null())
        .order_by_asc(ai_providers::Column::Name)
        .order_by_asc(ai_providers::Column::Id)
        .all(db)
        .await?;
    Ok(rows.iter().map(to_view).collect())
}

/// 读取单个提供商脱敏视图。
pub async fn get_provider_view(
    db: &DatabaseConnection,
    id: Id,
    org_id: Option<Id>,
    user_id: Id,
) -> KejianResult<LlmProviderView> {
    check_scope(db, user_id, org_id, false).await?;
    let row = ai_providers::Entity::find_by_id(id)
        .filter(org_condition(org_id, user_id))
        .filter(ai_providers::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound("ai_provider".into()))?;
    Ok(to_view(&row))
}

/// 新建或更新提供商（`api_key = None` 保留旧密钥；`Some("")` 清除密钥）。
/// 严禁把明文 API Key 写入日志或返回体。
pub async fn upsert_provider(
    db: &DatabaseConnection,
    user_id: Id,
    input: UpsertProviderInput,
    device_id: &str,
) -> KejianResult<LlmProviderView> {
    check_scope(db, user_id, input.organization_id, true).await?;
    let name = input.name.trim();
    if name.is_empty() {
        return Err(KejianError::BadRequest("provider name is required".into()));
    }
    let model = input.model.trim();
    if model.is_empty() {
        return Err(KejianError::BadRequest("provider model is required".into()));
    }
    let base_url = validate_base_url(&input.base_url)?;
    let now = Utc::now().naive_utc();

    let saved = match input.id {
        Some(id) => {
            let existing = ai_providers::Entity::find_by_id(id)
                .filter(ai_providers::Column::DeletedAt.is_null())
                .one(db)
                .await?
                .ok_or_else(|| KejianError::NotFound("ai_provider".into()))?;
            if existing.organization_id != input.organization_id {
                return Err(KejianError::NotFound("ai_provider".into()));
            }
            if existing.organization_id.is_none() && existing.last_modified_by != Some(user_id) {
                return Err(KejianError::Forbidden("not personal provider owner".into()));
            }

            let (api_key_encrypted, api_key_hint) = match input.api_key {
                None => (existing.api_key_encrypted.clone(), existing.api_key_hint.clone()),
                Some(ref raw) if raw.trim().is_empty() => (None, None),
                Some(ref raw) => {
                    let trimmed = raw.trim();
                    (Some(crypto::seal_api_key(trimmed)?), Some(crypto::make_hint(trimmed)))
                }
            };

            let am = ai_providers::ActiveModel {
                id: Unchanged(existing.id),
                organization_id: Unchanged(existing.organization_id),
                name: Set(name.to_string()),
                base_url: Set(base_url),
                model: Set(model.to_string()),
                api_key_encrypted: Set(api_key_encrypted),
                api_key_hint: Set(api_key_hint),
                enabled: Set(input.enabled),
                created_at: Unchanged(existing.created_at),
                updated_at: Set(Some(now)),
                sync_seq: Unchanged(existing.sync_seq),
                sync_version: Set(existing.sync_version + 1),
                deleted_at: Unchanged(existing.deleted_at),
                last_modified_by: Set(Some(user_id)),
                last_device_id: Set(Some(device_id.to_string())),
            };
            am.update(db).await?
        }
        None => {
            let (api_key_encrypted, api_key_hint) = match input.api_key {
                None => (None, None),
                Some(ref raw) if raw.trim().is_empty() => (None, None),
                Some(ref raw) => {
                    let trimmed = raw.trim();
                    (Some(crypto::seal_api_key(trimmed)?), Some(crypto::make_hint(trimmed)))
                }
            };
            let am = ai_providers::ActiveModel {
                id: Set(Uuid::new_v4()),
                organization_id: Set(input.organization_id),
                name: Set(name.to_string()),
                base_url: Set(base_url),
                model: Set(model.to_string()),
                api_key_encrypted: Set(api_key_encrypted),
                api_key_hint: Set(api_key_hint),
                enabled: Set(input.enabled),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(user_id)),
                last_device_id: Set(Some(device_id.to_string())),
            };
            am.insert(db).await?
        }
    };

    if let Some(org) = saved.organization_id {
        let payload = redacted_change_payload(&saved);
        let rec = append_change(
            db,
            None,
            NewChange {
                organization_id: org,
                entity_type: "ai_provider",
                entity_id: saved.id,
                op: SyncOp::Upsert,
                version: saved.sync_version,
                device_id,
                actor_user_id: Some(user_id),
                payload: &payload,
            },
        )
        .await?;
        kejian_sync::entities::upsert_snapshot(
            db,
            org,
            "ai_provider",
            saved.id,
            &payload,
            saved.sync_version,
        )
        .await?;
        let mut seq_am: ai_providers::ActiveModel = saved.clone().into();
        seq_am = seq_am.reset_all();
        seq_am.sync_seq = Set(rec.seq);
        seq_am.update(db).await?;
    }

    Ok(to_view(&saved))
}

/// 软删提供商，同时清除加密 API Key。
pub async fn delete_provider(
    db: &DatabaseConnection,
    id: Id,
    org_id: Option<Id>,
    user_id: Id,
    device_id: &str,
) -> KejianResult<()> {
    check_scope(db, user_id, org_id, true).await?;
    let existing = ai_providers::Entity::find_by_id(id)
        .filter(ai_providers::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound("ai_provider".into()))?;
    if existing.organization_id != org_id {
        return Err(KejianError::NotFound("ai_provider".into()));
    }
    if existing.organization_id.is_none() && existing.last_modified_by != Some(user_id) {
        return Err(KejianError::Forbidden("not personal provider owner".into()));
    }
    let now = Utc::now().naive_utc();
    let am = ai_providers::ActiveModel {
        id: Unchanged(existing.id),
        organization_id: Unchanged(existing.organization_id),
        api_key_encrypted: Set(None),
        api_key_hint: Set(None),
        enabled: Set(false),
        updated_at: Set(Some(now)),
        sync_version: Set(existing.sync_version + 1),
        deleted_at: Set(Some(now)),
        last_modified_by: Set(Some(user_id)),
        last_device_id: Set(Some(device_id.to_string())),
        ..Default::default()
    };
    let updated = am.update(db).await?;
    if let Some(org) = updated.organization_id {
        let raw_payload = redacted_change_payload(&updated);
        let payload = kejian_sync::change_log::make_tombstone(Some(&raw_payload), Utc::now());
        let rec = append_change(
            db,
            None,
            NewChange {
                organization_id: org,
                entity_type: "ai_provider",
                entity_id: updated.id,
                op: SyncOp::Delete,
                version: updated.sync_version,
                device_id,
                actor_user_id: Some(user_id),
                payload: &payload,
            },
        )
        .await?;
        kejian_sync::entities::upsert_snapshot(
            db,
            org,
            "ai_provider",
            updated.id,
            &payload,
            updated.sync_version,
        )
        .await?;
        let mut seq_am: ai_providers::ActiveModel = updated.into();
        seq_am = seq_am.reset_all();
        seq_am.sync_seq = Set(rec.seq);
        seq_am.update(db).await?;
    }
    Ok(())
}

/// 解析对话使用的启用提供商并解密 API Key（仅 crate 内使用，永不直接对外返回）。
pub(crate) async fn resolve_provider_for_chat(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
    provider_id: Option<Id>,
) -> KejianResult<ResolvedProvider> {
    auth::require(db, user_id, org_id, "organizations:view").await?;
    let row = match provider_id {
        Some(pid) => ai_providers::Entity::find_by_id(pid)
            .filter(
                Condition::any()
                    .add(ai_providers::Column::OrganizationId.eq(org_id))
                    .add(
                        Condition::all()
                            .add(ai_providers::Column::OrganizationId.is_null())
                            .add(ai_providers::Column::LastModifiedBy.eq(user_id)),
                    ),
            )
            .filter(ai_providers::Column::DeletedAt.is_null())
            .filter(ai_providers::Column::Enabled.eq(true))
            .one(db)
            .await?
            .ok_or_else(|| KejianError::NotFound("enabled ai_provider".into()))?,
        None => {
            let org_provider = ai_providers::Entity::find()
                .filter(ai_providers::Column::OrganizationId.eq(org_id))
                .filter(ai_providers::Column::DeletedAt.is_null())
                .filter(ai_providers::Column::Enabled.eq(true))
                .order_by_asc(ai_providers::Column::CreatedAt)
                .one(db)
                .await?;
            match org_provider {
                Some(p) => p,
                None => ai_providers::Entity::find()
                    .filter(ai_providers::Column::OrganizationId.is_null())
                    .filter(ai_providers::Column::LastModifiedBy.eq(user_id))
                    .filter(ai_providers::Column::DeletedAt.is_null())
                    .filter(ai_providers::Column::Enabled.eq(true))
                    .order_by_asc(ai_providers::Column::CreatedAt)
                    .one(db)
                    .await?
                    .ok_or_else(|| KejianError::NotFound("no enabled ai_provider configured".into()))?,
            }
        }
    };
    let base_url = validate_base_url(&row.base_url)?;
    let api_key = match row.api_key_encrypted.as_deref() {
        Some(enc) => Some(crypto::open_api_key(enc)?),
        None => None,
    };
    Ok(ResolvedProvider {
        id: row.id,
        base_url,
        model: row.model,
        api_key,
    })
}
