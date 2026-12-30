//! 认证 / OAuth / 审计 / 会话（solidtime auth_register_login / oauth /
//! audit_mail / session_auth 的服务层迁入）。

mod common;

use common::{seed, test_db};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, PaginatorTrait};
use kejian_core::auth;
use kejian_core::entities::audits;
use kejian_core::error::KejianError;
use kejian_core::oauth::Passport;
use kejian_core::repository::Repositories;
use kejian_core::session::MemorySessionStore;

fn repos(db: &DatabaseConnection) -> Repositories<'_> {
    Repositories { db }
}

#[tokio::test]
async fn register_login_and_bearer_flow() {
    let db = test_db().await;
    let r = repos(&db);

    let user = r
        .register_user("Jane Doe", "jane@example.test", "s3cret-pw", "UTC", "monday", true)
        .await
        .unwrap();
    assert!(user.email_verified_at.is_some());
    assert!(user.current_team_id.is_some(), "注册即兜底个人组织");

    // 重复邮箱。
    let dup = r
        .register_user("Jane Two", "jane@example.test", "x", "UTC", "monday", true)
        .await
        .unwrap_err();
    assert!(matches!(dup, KejianError::BadRequest(_)));

    // 密码错误 / 正确。
    assert!(r.login_user("jane@example.test", "wrong").await.unwrap().is_none());
    let ok = r
        .login_user("  JANE@example.test ", "s3cret-pw")
        .await
        .unwrap()
        .expect("登录成功");
    assert_eq!(ok.id, user.id);

    // token 签发 → Bearer 解析（verified 校验通过）。
    let token = r.issue_token(&user, "cli").await.unwrap();
    let via_header = auth::authenticate_bearer(&db, &format!("Bearer {token}"))
        .await
        .unwrap();
    assert_eq!(via_header.id, user.id);
    // 坏 token。
    assert!(matches!(
        auth::authenticate_bearer(&db, "Bearer nope").await.unwrap_err(),
        KejianError::Unauthorized
    ));
    assert!(matches!(
        auth::authenticate_bearer(&db, "").await.unwrap_err(),
        KejianError::Unauthorized
    ));

    // 未验证用户被 verified 守卫拦下。
    let unverified = r
        .register_user("Bob", "bob@example.test", "pw", "UTC", "monday", false)
        .await
        .unwrap();
    assert!(matches!(
        auth::require_verified(&unverified).unwrap_err(),
        KejianError::Forbidden(_)
    ));
}

#[tokio::test]
async fn oauth_personal_token_and_code_flow() {
    let db = test_db().await;
    let s = seed(&db, "oauth@example.test").await;
    let passport = Passport { db: &db };

    // PAT。
    let issued = passport
        .create_personal_access_token(s.user_id, "desktop", &["read".into()])
        .await
        .unwrap();
    assert!(issued.access_token.starts_with("kejian-"));
    assert!(issued.token_id.starts_with("tok-"));
    assert_ne!(issued.token_id, issued.access_token);
    let user = auth::user_by_token(&db, &issued.access_token)
        .await
        .unwrap()
        .expect("PAT 有效");
    assert_eq!(user.id, s.user_id);
    // token_id 绝不能当作 Bearer 凭证使用。
    assert!(auth::user_by_token(&db, &issued.token_id)
        .await
        .unwrap()
        .is_none());
    // seed 的 Bearer 与新 PAT 同表（oauth_access_tokens），列表共 2 条且不回显明文。
    let list = passport.list_api_tokens(s.user_id).await.unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().all(|t| t.id != issued.access_token));

    // 按公开 token_id 吊销后失效。
    passport.revoke_token(&issued.token_id).await.unwrap();
    assert!(auth::user_by_token(&db, &issued.access_token)
        .await
        .unwrap()
        .is_none());

    // 授权码流：签码 → 换 token（码一次性）。
    use kejian_core::entities::oauth_clients;
    let client = oauth_clients::ActiveModel {
        id: sea_orm::Set(uuid::Uuid::new_v4()),
        name: sea_orm::Set("Web App".into()),
        grant_types: sea_orm::Set("[\"authorization_code\"]".into()),
        redirect_uris: sea_orm::Set("https://app.example.test/cb".into()),
        revoked: sea_orm::Set(false),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let code = passport
        .issue_auth_code(s.user_id, client.id, &["read".into(), "create".into()])
        .await
        .unwrap();
    let exchanged = passport
        .exchange_auth_code(&code, client.id)
        .await
        .unwrap();
    assert!(exchanged.refresh_token.is_some());
    let user2 = auth::user_by_token(&db, &exchanged.access_token)
        .await
        .unwrap()
        .expect("换到的 token 有效");
    assert_eq!(user2.id, s.user_id);

    // 码一次性消费。
    let replay = passport.exchange_auth_code(&code, client.id).await;
    assert!(matches!(replay.unwrap_err(), KejianError::BadRequest(_)));

    // scope 校验表。
    assert!(kejian_core::oauth::valid_scope("read"));
    assert!(!kejian_core::oauth::valid_scope("admin"));
}

#[tokio::test]
async fn audit_trail_and_disabled_flag() {
    let db = test_db().await;
    let s = seed(&db, "audit@example.test").await;
    let r = repos(&db);

    let task = r
        .task_insert(kejian_core::entities::tasks::ActiveModel {
            id: sea_orm::Set(uuid::Uuid::new_v4()),
            name: sea_orm::Set("audited".into()),
            organization_id: sea_orm::Set(s.org_id),
            ..Default::default()
        })
        .await
        .unwrap();

    let user = r
        .register_user("A U", "auditor@example.test", "pw", "UTC", "monday", true)
        .await
        .unwrap();
    kejian_core::audit::record(
        &db,
        &kejian_core::audit::AuditEntry {
            user: Some(&user),
            event: "created",
            auditable_table: "tasks",
            auditable_id: task.id,
            old_values: None,
            new_values: Some(serde_json::json!({"name": "audited"})),
            url: None,
            ip_address: None,
            user_agent: None,
            disabled: false,
        },
    )
    .await
    .unwrap();

    let trail = kejian_core::audit::audits_for(&db, "tasks", task.id)
        .await
        .unwrap();
    assert_eq!(trail.len(), 1);
    assert_eq!(trail[0].auditable_type, "task", "morph key 映射");
    let uid_str = user.id.to_string();
    assert_eq!(trail[0].user_id.as_deref(), Some(uid_str.as_str()));

    // disabled（导入器路径）→ no-op。
    kejian_core::audit::record(
        &db,
        &kejian_core::audit::AuditEntry {
            user: None,
            event: "updated",
            auditable_table: "tasks",
            auditable_id: task.id,
            old_values: None,
            new_values: None,
            url: None,
            ip_address: None,
            user_agent: None,
            disabled: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(kejian_core::audit::audits_for(&db, "tasks", task.id).await.unwrap().len(), 1);

    // 表内实体直查（编译期锚点）。
    assert_eq!(audits::Entity::find().count(&db).await.unwrap(), 1);
}

#[tokio::test]
async fn memory_session_store_roundtrip() {
    let db = test_db().await;
    let s = seed(&db, "sess@example.test").await;
    let store = MemorySessionStore::new();

    let sid = store.login(s.user_id);
    // SessionUser 等价物：会话 → 用户 id → 回库验证非 placeholder。
    let uid = store.user_id(&sid).expect("session resolves to uid");
    let user = kejian_core::entities::users::Entity::find_by_id(uid)
        .one(&db)
        .await
        .unwrap()
        .expect("session resolves to user");
    assert_eq!(user.id, s.user_id);
    assert!(!user.is_placeholder);

    store.logout(&sid);
    assert!(store.user_id(&sid).is_none());
}
