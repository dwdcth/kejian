//! 共享 SeaORM 测试基座——内存 SQLite（可经 `SJGL_TEST_DATABASE_URL` 切后端）。
#![allow(dead_code)]

use sea_orm::entity::prelude::*;
use sea_orm::{ConnectOptions, Database, DatabaseConnection, Set};
use sea_orm_migration::MigratorTrait;
use uuid::Uuid;

pub async fn test_db() -> DatabaseConnection {
    let url = std::env::var("KEJIAN_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("SJGL_TEST_DATABASE_URL"))
        .unwrap_or_else(|_| "sqlite::memory:".into());
    let mut opts = ConnectOptions::new(url);
    opts.max_connections(1).sqlx_logging(false);
    let db = Database::connect(opts).await.expect("connect db");
    kejian_core::migration::Migrator::up(&db, None)
        .await
        .expect("migrate");
    db
}

pub struct Seed {
    pub org_id: Uuid,
    pub user_id: Uuid,
    pub member_id: Uuid,
    pub token: String,
}

/// 种子：已验证用户 + 个人组织 + owner 成员 + Bearer token。
/// 组织默认**并行计时策略**（allow_multiple_running_timers=true、
/// allow_overlapping_entries=true、prevent_overlapping_time_entries=false）。
pub async fn seed(db: &DatabaseConnection, email: &str) -> Seed {
    use kejian_core::entities::{members, oauth_access_tokens, oauth_clients, organizations, users};

    let user_id = Uuid::new_v4();
    let now = chrono::Utc::now().naive_utc();
    let user = users::ActiveModel {
        id: Set(user_id),
        name: Set("Jane".into()),
        email: Set(email.into()),
        email_verified_at: Set(Some(now)),
        is_placeholder: Set(false),
        timezone: Set("UTC".into()),
        week_start: Set("monday".into()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    };
    user.insert(db).await.unwrap();

    let org_id = Uuid::new_v4();
    let org = organizations::ActiveModel {
        id: Set(org_id),
        user_id: Set(user_id),
        name: Set("Org".into()),
        personal_team: Set(true),
        currency: Set("EUR".into()),
        number_format: Set("point-comma".into()),
        currency_format: Set("iso-code-after-with-space".into()),
        date_format: Set("hyphen-separated-yyyy-mm-dd".into()),
        interval_format: Set("hours-minutes".into()),
        time_format: Set("24-hours".into()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    };
    org.insert(db).await.unwrap();

    let member_id = Uuid::new_v4();
    let member = members::ActiveModel {
        id: Set(member_id),
        organization_id: Set(org_id),
        user_id: Set(user_id),
        role: Set(Some("owner".into())),
        billable_rate: Set(Some(5000)),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    };
    member.insert(db).await.unwrap();

    let client_row_id = Uuid::new_v4();
    let oauth_client = oauth_clients::ActiveModel {
        id: Set(client_row_id),
        name: Set("Personal Access Client".into()),
        grant_types: Set("[\"personal_access\"]".into()),
        redirect_uris: Set("[]".into()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    };
    oauth_client.insert(db).await.unwrap();

    let token = format!("test-token-{}", Uuid::new_v4());
    let token_row = oauth_access_tokens::ActiveModel {
        id: Set(kejian_core::oauth::new_token_id()),
        token_hash: Set(Some(kejian_core::oauth::hash_token(&token))),
        token_hint: Set(Some(kejian_core::oauth::token_hint(&token))),
        user_id: Set(Some(user_id)),
        client_id: Set(client_row_id),
        revoked: Set(false),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    };
    token_row.insert(db).await.unwrap();

    Seed {
        org_id,
        user_id,
        member_id,
        token,
    }
}

/// 额外成员（指定角色）。
pub async fn add_member(
    db: &DatabaseConnection,
    org_id: Uuid,
    email: &str,
    role: &str,
) -> (Uuid, Uuid) {
    use kejian_core::entities::{members, users};
    let user_id = Uuid::new_v4();
    let now = chrono::Utc::now().naive_utc();
    users::ActiveModel {
        id: Set(user_id),
        name: Set(format!("User-{email}")),
        email: Set(email.into()),
        email_verified_at: Set(Some(now)),
        is_placeholder: Set(false),
        timezone: Set("UTC".into()),
        week_start: Set("monday".into()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let member_id = Uuid::new_v4();
    members::ActiveModel {
        id: Set(member_id),
        organization_id: Set(org_id),
        user_id: Set(user_id),
        role: Set(Some(role.into())),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    (user_id, member_id)
}

/// UTC 固定时刻工具。
pub fn ts(s: &str) -> chrono::DateTime<chrono::Utc> {
    kejian_core::requests::parse_utc_fixed(s).expect("test timestamp")
}
