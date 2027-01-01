//! sea-orm-migration 迁移链（`solidtime/rust/src/migration.rs` 迁入 + M0003/M0004 扩展）。
//!
//! - **M0001**（solidtime 语义保留）：核心业务表。唯一刻意偏差：
//!   `tasks.project_id` 可空——SPEC §4.2 收件箱语义（`project_id IS NULL` 即
//!   收件箱）。kejian 全新建库、solidtime 数据只经导入器进入，无存量库负担；
//!   SQLite 无法 ALTER 放宽 NOT NULL，必须在建表时即可空。
//! - **M0002**（solidtime 语义保留）：infra + reports（reports/audits/sessions/
//!   jobs/failed_jobs/oauth_auth_codes/oauth_refresh_tokens/password_reset_tokens）。
//! - **M0003**（SPEC §4）：同步列 ALTER（`updated_at` 已存在无需加；新增
//!   `sync_seq`/`sync_version`/`deleted_at`/`last_modified_by`/`last_device_id`）
//!   + `organizations` 策略/日历默认扩展列 + `tasks` 排班扩展列 + 索引。
//!   全部走 `ADD COLUMN`（带 DEFAULT），SQLite 与 PostgreSQL 兼容，
//!   **不需要重建表**。down 为 no-op（加列不可逆，SQLite 旧版无 DROP COLUMN）。
//! - **M0004**（SPEC §4）：全部新表（依赖/日历/请假/固定日程/笔记三件套/
//!   `note_entity_refs`（D13，`(organization_id, anchor_id)` 唯一）/同步四件套/
//!   AI 四件套/settings）。
//!
//! SQLite 红线提示（AGENTS.md §5）：序号类**前缀**查询必须
//! `GLOB prefix || '[0-9]*'`，禁止 `LIKE 'A-%'`（本模块 DDL 不涉及；
//! 查询侧守卫见 `backend::sqlite_glob_prefix`）。

use sea_orm_migration::prelude::*;

pub struct Migrator;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn audits_ddl_has_autoincrement() {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).sqlx_logging(false);
        let db = sea_orm::Database::connect(opts).await.unwrap();
        Migrator::up(&db, None).await.unwrap();
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT sql FROM sqlite_master WHERE tbl_name = 'audits'",
            ))
            .await
            .unwrap()
            .unwrap();
        let sql: String = row.try_get("", "sql").unwrap();
        assert!(
            sql.to_lowercase().contains("autoincrement") || sql.contains("INTEGER PRIMARY KEY"),
            "audits DDL: {sql}"
        );
    }

    #[tokio::test]
    async fn m0004_new_tables_exist_with_sync_columns() {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).sqlx_logging(false);
        let db = sea_orm::Database::connect(opts).await.unwrap();
        Migrator::up(&db, None).await.unwrap();
        // 带同步列的业务表。
        for table in [
            "task_dependencies",
            "resource_calendars",
            "member_leaves",
            "fixed_events",
            "notes",
            "note_revisions",
            "note_links",
            "note_entity_refs",
            "ai_providers",
            "ai_sessions",
            "ai_messages",
            "ai_pending_actions",
            "settings",
        ] {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    format!("SELECT sql FROM sqlite_master WHERE tbl_name = '{table}'"),
                ))
                .await
                .unwrap();
            let sql: String = row.expect(table).try_get("", "sql").unwrap();
            assert!(sql.contains("sync_seq"), "{table} lacks sync_seq: {sql}");
        }
        // 同步基础设施表（无同步列，但必须存在）。
        for table in [
            "change_log",
            "sync_state",
            "sync_conflicts",
            "sync_base_snapshots",
        ] {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    format!("SELECT sql FROM sqlite_master WHERE tbl_name = '{table}'"),
                ))
                .await
                .unwrap();
            let sql: String = row.expect(table).try_get("", "sql").unwrap();
            assert!(sql.contains(&format!("CREATE TABLE \"{table}\"")), "{table}: {sql}");
        }
        // D13：anchor_id org 内唯一索引。
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'note_entity_refs' AND sql IS NOT NULL",
            ))
            .await
            .unwrap()
            .unwrap();
        let sql: String = row.try_get("", "sql").unwrap();
        assert!(sql.to_lowercase().contains("unique"), "index: {sql}");
        assert!(sql.contains("anchor_id"), "index: {sql}");
    }

    #[tokio::test]
    async fn m0005_adds_nullable_color_column_preserving_existing_rows() {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).sqlx_logging(false);
        let db = sea_orm::Database::connect(opts).await.unwrap();
        Migrator::up(&db, Some(4)).await.unwrap();

        let org_id = uuid::Uuid::new_v4();
        let user_id = uuid::Uuid::new_v4();
        let member_id = uuid::Uuid::new_v4();
        let entry_id = uuid::Uuid::new_v4();
        db.execute_unprepared(&format!(
            "INSERT INTO users (id, name, email, password, week_start, timezone, is_placeholder) VALUES ('{user_id}', 'Alice', 'alice@example.com', 'hash', 'monday', 'UTC', 0)"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO organizations (id, user_id, name, personal_team, currency, number_format, currency_format, date_format, interval_format, time_format) VALUES ('{org_id}', '{user_id}', 'LegacyOrg', 1, 'CNY', 'point-comma', 'symbol-before', 'Y-m-d', 'hours-minutes', '24h')"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO members (id, user_id, organization_id, role) VALUES ('{member_id}', '{user_id}', '{org_id}', 'owner')"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO time_entries (id, description, start, billable, type, tags, user_id, member_id, is_imported, organization_id) VALUES ('{entry_id}', 'legacy row', '2026-12-28 09:00:00', 1, 'work', '[]', '{user_id}', '{member_id}', 0, '{org_id}')"
        ))
        .await
        .unwrap();

        Migrator::up(&db, None).await.unwrap();

        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!("SELECT description, color FROM time_entries WHERE id = '{entry_id}'"),
            ))
            .await
            .unwrap()
            .expect("legacy entry preserved");
        let desc: String = row.try_get("", "description").unwrap();
        let col: Option<String> = row.try_get("", "color").unwrap();
        assert_eq!(desc, "legacy row");
        assert_eq!(col, None);

        db.execute_unprepared(&format!(
            "UPDATE time_entries SET color = '#E11D48' WHERE id = '{entry_id}'"
        ))
        .await
        .unwrap();
        let row2 = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!("SELECT color FROM time_entries WHERE id = '{entry_id}'"),
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row2.try_get::<Option<String>>("", "color").unwrap().as_deref(), Some("#E11D48"));

        // 验证 M0005 down -> up 可逆降级与再升级（当前最新为 M0007，需回退 3 步）
        Migrator::down(&db, Some(3)).await.unwrap();
        let cols_down = db
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "PRAGMA table_info(time_entries)",
            ))
            .await
            .unwrap();
        assert!(
            cols_down
                .iter()
                .all(|r| r.try_get::<String>("", "name").unwrap() != "color"),
            "M0005 down must drop color column"
        );
        Migrator::up(&db, None).await.unwrap();
        let cols_up = db
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "PRAGMA table_info(time_entries)",
            ))
            .await
            .unwrap();
        assert!(
            cols_up
                .iter()
                .any(|r| r.try_get::<String>("", "name").unwrap() == "color"),
            "M0005 re-up must restore color column"
        );
    }

    #[tokio::test]
    async fn m0006_upgrades_from_m0005_preserving_tasks() {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).sqlx_logging(false);
        let db = sea_orm::Database::connect(opts).await.unwrap();
        Migrator::up(&db, Some(5)).await.unwrap();

        let org_id = uuid::Uuid::new_v4();
        let user_id = uuid::Uuid::new_v4();
        let task_id = uuid::Uuid::new_v4();
        db.execute_unprepared(&format!(
            "INSERT INTO users (id, name, email, password, week_start, timezone, is_placeholder) VALUES ('{user_id}', 'Bob', 'bob@example.com', 'hash', 'monday', 'UTC', 0)"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO organizations (id, user_id, name, personal_team, currency, employees_can_see_billable_rates, employees_can_manage_tasks, prevent_overlapping_time_entries, breaks_enabled, number_format, currency_format, date_format, interval_format, time_format) VALUES ('{org_id}', '{user_id}', 'Org', 1, 'CNY', 1, 1, 0, 0, '1,000.00', 'symbol_first', 'YYYY-MM-DD', 'h:mm', '24h')"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO tasks (id, name, organization_id) VALUES ('{task_id}', 'legacy task', '{org_id}')"
        ))
        .await
        .unwrap();

        Migrator::up(&db, Some(1)).await.unwrap();

        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!("SELECT name, recurrence_rule, difficulty FROM tasks WHERE id = '{task_id}'"),
            ))
            .await
            .unwrap()
            .expect("legacy task preserved");
        assert_eq!(row.try_get::<String>("", "name").unwrap(), "legacy task");
        assert_eq!(
            row.try_get::<Option<String>>("", "recurrence_rule").unwrap(),
            None
        );
        assert_eq!(row.try_get::<String>("", "difficulty").unwrap(), "normal");

        for table in ["habits", "habit_logs", "rewards", "gamification_profiles"] {
            let tbl = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    format!("SELECT sql FROM sqlite_master WHERE tbl_name = '{table}'"),
                ))
                .await
                .unwrap()
                .expect(table);
            let sql: String = tbl.try_get("", "sql").unwrap();
            assert!(sql.contains("sync_seq"), "{table} lacks sync_seq: {sql}");
        }

        Migrator::down(&db, Some(1)).await.unwrap();
        let cols_down = db
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "PRAGMA table_info(tasks)",
            ))
            .await
            .unwrap();
        assert!(
            cols_down.iter().all(|r| {
                let n = r.try_get::<String>("", "name").unwrap();
                n != "recurrence_rule" && n != "difficulty"
            }),
            "M0006 down must drop recurrence_rule & difficulty"
        );
        Migrator::up(&db, None).await.unwrap();
    }

    #[tokio::test]
    async fn m0007_adds_perf_indexes_and_fts5_preserving_notes() {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).sqlx_logging(false);
        let db = sea_orm::Database::connect(opts).await.unwrap();
        Migrator::up(&db, Some(6)).await.unwrap();

        let org_id = uuid::Uuid::new_v4();
        let user_id = uuid::Uuid::new_v4();
        let note_id = uuid::Uuid::new_v4();
        db.execute_unprepared(&format!(
            "INSERT INTO users (id, name, email, password, week_start, timezone, is_placeholder) VALUES ('{user_id}', 'Lin', 'lin@example.com', 'hash', 'monday', 'UTC', 0)"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO organizations (id, user_id, name, personal_team, currency, employees_can_see_billable_rates, employees_can_manage_tasks, prevent_overlapping_time_entries, breaks_enabled, number_format, currency_format, date_format, interval_format, time_format) VALUES ('{org_id}', '{user_id}', 'Org', 1, 'CNY', 1, 1, 0, 0, '1,000.00', 'symbol_first', 'YYYY-MM-DD', 'h:mm', '24h')"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO notes (id, organization_id, author_id, visibility, title, format, body, body_plain, pinned, archived, tags, auto_extract_tasks, sync_seq, sync_version) VALUES ('{note_id}', '{org_id}', '{user_id}', 'org', '系统架构速通笔记', 'markdown', '草履虫分流配置教程', '草履虫分流配置教程', 0, 0, '[]', 0, 0, 1)"
        ))
        .await
        .unwrap();

        Migrator::up(&db, None).await.unwrap();

        for idx in [
            "notes_org_active_sort_index",
            "note_links_org_target_title_index",
            "note_entity_refs_org_type_deleted_index",
            "note_revisions_org_note_created_index",
        ] {
            let found = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    format!("SELECT name FROM sqlite_master WHERE type = 'index' AND name = '{idx}'"),
                ))
                .await
                .unwrap();
            assert!(found.is_some(), "missing index {idx}");
        }

        let hits = db
            .query_all(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT n.id FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid WHERE notes_fts MATCH ?",
                vec!["\"草履虫分流\"".into()],
            ))
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);

        // 更新触发器同步刷新 FTS5
        db.execute_unprepared(&format!(
            "UPDATE notes SET title = '分布式存储调优' WHERE id = '{note_id}'"
        ))
        .await
        .unwrap();
        let updated_hits = db
            .query_all(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT n.id FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid WHERE notes_fts MATCH ?",
                vec!["\"分布式存储\"".into()],
            ))
            .await
            .unwrap();
        assert_eq!(updated_hits.len(), 1);

        // down(1) 可逆回滚 M0007
        Migrator::down(&db, Some(1)).await.unwrap();
        let fts_after = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'notes_fts'",
            ))
            .await
            .unwrap();
        assert!(fts_after.is_none(), "M0007 down must drop notes_fts");
    }
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(M0001NetSchema),
            Box::new(M0002InfraAndReports),
            Box::new(M0003SyncColumnsAndExtensions),
            Box::new(M0004KejianExtensions),
            Box::new(M0005TimeEntryColor),
            Box::new(M0006RecurrenceHabitsGamification),
            Box::new(M0007NotesPerfIndexesAndFts5),
        ]
    }
}

pub struct M0001NetSchema;

impl MigrationName for M0001NetSchema {
    fn name(&self) -> &str {
        "m0001_net_schema"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0001NetSchema {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Users::Table)
                    .col(ColumnDef::new(Users::Id).uuid().not_null().primary_key())
                    .col(ColumnDef::new(Users::Name).string().not_null())
                    .col(ColumnDef::new(Users::Email).string().not_null())
                    .col(ColumnDef::new(Users::PendingEmail).string().null())
                    .col(ColumnDef::new(Users::EmailVerifiedAt).timestamp().null())
                    .col(ColumnDef::new(Users::Password).string().null())
                    .col(ColumnDef::new(Users::TwoFactorSecret).text().null())
                    .col(ColumnDef::new(Users::TwoFactorRecoveryCodes).text().null())
                    .col(ColumnDef::new(Users::TwoFactorConfirmedAt).timestamp().null())
                    .col(ColumnDef::new(Users::RememberToken).string().null())
                    .col(
                        ColumnDef::new(Users::IsPlaceholder)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(Users::CurrentTeamId).uuid().null())
                    .col(ColumnDef::new(Users::ProfilePhotoPath).string().null())
                    .col(ColumnDef::new(Users::Timezone).string().not_null())
                    .col(ColumnDef::new(Users::WeekStart).string().not_null())
                    .col(ColumnDef::new(Users::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Users::UpdatedAt).timestamp().null())
                    .to_owned(),
            )
            .await?;
        // Partial unique index (both backends support it):
        // unique(email) WHERE is_placeholder = false
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE UNIQUE INDEX users_email_unique ON users (email) WHERE is_placeholder = false",
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(OauthClients::Table)
                    .col(
                        ColumnDef::new(OauthClients::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(OauthClients::OwnerId).uuid().null())
                    .col(ColumnDef::new(OauthClients::OwnerType).string().null())
                    .col(ColumnDef::new(OauthClients::Name).string().not_null())
                    .col(ColumnDef::new(OauthClients::Secret).string().null())
                    .col(ColumnDef::new(OauthClients::Provider).string().null())
                    .col(
                        ColumnDef::new(OauthClients::GrantTypes)
                            .text()
                            .not_null()
                            .default("[]"),
                    )
                    .col(
                        ColumnDef::new(OauthClients::RedirectUris)
                            .text()
                            .not_null()
                            .default("[]"),
                    )
                    .col(
                        ColumnDef::new(OauthClients::Revoked)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(OauthClients::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(OauthClients::UpdatedAt).timestamp().null())
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(OauthAccessTokens::Table)
                    .col(
                        ColumnDef::new(OauthAccessTokens::Id)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(OauthAccessTokens::TokenHash).string().null().unique_key())
                    .col(ColumnDef::new(OauthAccessTokens::TokenHint).string().null())
                    .col(ColumnDef::new(OauthAccessTokens::UserId).uuid().null())
                    .col(
                        ColumnDef::new(OauthAccessTokens::ClientId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(OauthAccessTokens::Name).string().null())
                    .col(ColumnDef::new(OauthAccessTokens::Scopes).text().null())
                    .col(
                        ColumnDef::new(OauthAccessTokens::Revoked)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(OauthAccessTokens::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(OauthAccessTokens::UpdatedAt).timestamp().null())
                    .col(ColumnDef::new(OauthAccessTokens::ExpiresAt).timestamp().null())
                    .col(ColumnDef::new(OauthAccessTokens::ReminderSentAt).timestamp().null())
                    .col(ColumnDef::new(OauthAccessTokens::ExpiredInfoSentAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("oauth_access_tokens_client_id_foreign")
                            .from(OauthAccessTokens::Table, OauthAccessTokens::ClientId)
                            .to(OauthClients::Table, OauthClients::Id),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Organizations::Table)
                    .col(
                        ColumnDef::new(Organizations::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Organizations::UserId).uuid().not_null())
                    .col(ColumnDef::new(Organizations::Name).string().not_null())
                    .col(ColumnDef::new(Organizations::PersonalTeam).boolean().not_null())
                    .col(ColumnDef::new(Organizations::BillableRate).integer().null())
                    .col(
                        ColumnDef::new(Organizations::Currency)
                            .string_len(3)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Organizations::EmployeesCanSeeBillableRates)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(Organizations::EmployeesCanManageTasks)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(Organizations::PreventOverlappingTimeEntries)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(Organizations::BreaksEnabled)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(Organizations::NumberFormat)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Organizations::CurrencyFormat)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Organizations::DateFormat)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Organizations::IntervalFormat)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Organizations::TimeFormat)
                            .string()
                            .not_null(),
                    )
                    .col(ColumnDef::new(Organizations::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Organizations::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("organizations_user_id_foreign")
                            .from(Organizations::Table, Organizations::UserId)
                            .to(Users::Table, Users::Id),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Members::Table)
                    .col(
                        ColumnDef::new(Members::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Members::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(Members::UserId).uuid().not_null())
                    .col(ColumnDef::new(Members::Role).string().null())
                    .col(ColumnDef::new(Members::BillableRate).integer().null())
                    .col(ColumnDef::new(Members::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Members::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("members_organization_id_foreign")
                            .from(Members::Table, Members::OrganizationId)
                            .to(Organizations::Table, Organizations::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("members_user_id_foreign")
                            .from(Members::Table, Members::UserId)
                            .to(Users::Table, Users::Id),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("members_organization_user_unique")
                    .table(Members::Table)
                    .col(Members::OrganizationId)
                    .col(Members::UserId)
                    .unique()
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Clients::Table)
                    .col(
                        ColumnDef::new(Clients::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Clients::Name).string().not_null())
                    .col(ColumnDef::new(Clients::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(Clients::ArchivedAt).timestamp().null())
                    .col(ColumnDef::new(Clients::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Clients::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("clients_organization_id_foreign")
                            .from(Clients::Table, Clients::OrganizationId)
                            .to(Organizations::Table, Organizations::Id),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Tags::Table)
                    .col(
                        ColumnDef::new(Tags::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Tags::Name).string().not_null())
                    .col(ColumnDef::new(Tags::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(Tags::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Tags::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("tags_organization_id_foreign")
                            .from(Tags::Table, Tags::OrganizationId)
                            .to(Organizations::Table, Organizations::Id),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Projects::Table)
                    .col(
                        ColumnDef::new(Projects::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Projects::Name).string().not_null())
                    .col(ColumnDef::new(Projects::Color).string().not_null())
                    .col(ColumnDef::new(Projects::BillableRate).integer().null())
                    .col(
                        ColumnDef::new(Projects::IsPublic)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(Projects::ClientId).uuid().null())
                    .col(ColumnDef::new(Projects::OrganizationId).uuid().not_null())
                    .col(
                        ColumnDef::new(Projects::IsBillable)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(Projects::EstimatedTime).big_integer().null())
                    .col(
                        ColumnDef::new(Projects::SpentTime)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Projects::ArchivedAt).timestamp().null())
                    .col(ColumnDef::new(Projects::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Projects::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("projects_client_id_foreign")
                            .from(Projects::Table, Projects::ClientId)
                            .to(Clients::Table, Clients::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("projects_organization_id_foreign")
                            .from(Projects::Table, Projects::OrganizationId)
                            .to(Organizations::Table, Organizations::Id),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Tasks::Table)
                    .col(
                        ColumnDef::new(Tasks::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Tasks::Name).string().not_null())
                    // 收件箱语义：project_id 可空（kejian 对 solidtime 的唯一
                    // 建表偏差，见模块文档）。
                    .col(ColumnDef::new(Tasks::ProjectId).uuid().null())
                    .col(ColumnDef::new(Tasks::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(Tasks::DoneAt).timestamp().null())
                    .col(ColumnDef::new(Tasks::EstimatedTime).big_integer().null())
                    .col(
                        ColumnDef::new(Tasks::SpentTime)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Tasks::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Tasks::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("tasks_project_id_foreign")
                            .from(Tasks::Table, Tasks::ProjectId)
                            .to(Projects::Table, Projects::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("tasks_organization_id_foreign")
                            .from(Tasks::Table, Tasks::OrganizationId)
                            .to(Organizations::Table, Organizations::Id),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(ProjectMembers::Table)
                    .col(
                        ColumnDef::new(ProjectMembers::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(ProjectMembers::BillableRate).integer().null())
                    .col(
                        ColumnDef::new(ProjectMembers::ProjectId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(ProjectMembers::UserId).uuid().not_null())
                    .col(ColumnDef::new(ProjectMembers::MemberId).uuid().not_null())
                    .col(ColumnDef::new(ProjectMembers::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(ProjectMembers::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("project_members_project_id_foreign")
                            .from(ProjectMembers::Table, ProjectMembers::ProjectId)
                            .to(Projects::Table, Projects::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("project_members_member_id_foreign")
                            .from(ProjectMembers::Table, ProjectMembers::MemberId)
                            .to(Members::Table, Members::Id),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("project_members_project_user_unique")
                    .table(ProjectMembers::Table)
                    .col(ProjectMembers::ProjectId)
                    .col(ProjectMembers::UserId)
                    .unique()
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(OrganizationInvitations::Table)
                    .col(
                        ColumnDef::new(OrganizationInvitations::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(OrganizationInvitations::Email)
                            .string()
                            .not_null(),
                    )
                    .col(ColumnDef::new(OrganizationInvitations::Role).string().null())
                    .col(
                        ColumnDef::new(OrganizationInvitations::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(OrganizationInvitations::AcceptedAt).timestamp().null())
                    .col(ColumnDef::new(OrganizationInvitations::UpdatedAt).timestamp().null())
                    .col(ColumnDef::new(OrganizationInvitations::CreatedAt).timestamp().null())
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(TimeEntries::Table)
                    .col(
                        ColumnDef::new(TimeEntries::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(TimeEntries::Description)
                            .string_len(5000)
                            .not_null(),
                    )
                    .col(ColumnDef::new(TimeEntries::Start).timestamp().not_null())
                    .col(ColumnDef::new(TimeEntries::End).timestamp().null())
                    .col(ColumnDef::new(TimeEntries::BillableRate).integer().null())
                    .col(
                        ColumnDef::new(TimeEntries::Billable)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(TimeEntries::Type)
                            .string()
                            .not_null()
                            .default("work"),
                    )
                    .col(
                        ColumnDef::new(TimeEntries::Tags)
                            .json()
                            .not_null()
                            .default("[]"),
                    )
                    .col(ColumnDef::new(TimeEntries::UserId).uuid().not_null())
                    .col(ColumnDef::new(TimeEntries::MemberId).uuid().not_null())
                    .col(
                        ColumnDef::new(TimeEntries::IsImported)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(TimeEntries::StillActiveEmailSentAt).timestamp().null())
                    .col(ColumnDef::new(TimeEntries::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(TimeEntries::UpdatedAt).timestamp().null())
                    .col(ColumnDef::new(TimeEntries::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(TimeEntries::ProjectId).uuid().null())
                    .col(ColumnDef::new(TimeEntries::ClientId).uuid().null())
                    .col(ColumnDef::new(TimeEntries::TaskId).uuid().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("time_entries_user_id_foreign")
                            .from(TimeEntries::Table, TimeEntries::UserId)
                            .to(Users::Table, Users::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("time_entries_organization_id_foreign")
                            .from(TimeEntries::Table, TimeEntries::OrganizationId)
                            .to(Organizations::Table, Organizations::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("time_entries_project_id_foreign")
                            .from(TimeEntries::Table, TimeEntries::ProjectId)
                            .to(Projects::Table, Projects::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("time_entries_task_id_foreign")
                            .from(TimeEntries::Table, TimeEntries::TaskId)
                            .to(Tasks::Table, Tasks::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("time_entries_member_id_foreign")
                            .from(TimeEntries::Table, TimeEntries::MemberId)
                            .to(Members::Table, Members::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("time_entries_client_id_foreign")
                            .from(TimeEntries::Table, TimeEntries::ClientId)
                            .to(Clients::Table, Clients::Id),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("time_entries_start_index")
                    .table(TimeEntries::Table)
                    .col(TimeEntries::Start)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("time_entries_end_index")
                    .table(TimeEntries::Table)
                    .col(TimeEntries::End)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("time_entries_billable_index")
                    .table(TimeEntries::Table)
                    .col(TimeEntries::Billable)
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(TimeEntries::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(OrganizationInvitations::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(ProjectMembers::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Tasks::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Projects::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Tags::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Clients::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Members::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Organizations::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(OauthAccessTokens::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(OauthClients::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Users::Table).to_owned())
            .await?;
        Ok(())
    }
}

// ——— infra + reports tables (net Laravel schema；solidtime 语义保留) ———

pub struct M0002InfraAndReports;

impl MigrationName for M0002InfraAndReports {
    fn name(&self) -> &str {
        "m0002_infra_and_reports"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0002InfraAndReports {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // reports (2024_08_01): properties is the ReportPropertiesDto JSON.
        manager
            .create_table(
                Table::create()
                    .table(Reports::Table)
                    .col(ColumnDef::new(Reports::Id).uuid().not_null().primary_key())
                    .col(ColumnDef::new(Reports::Name).string().not_null())
                    .col(ColumnDef::new(Reports::Description).string().null())
                    .col(ColumnDef::new(Reports::OrganizationId).uuid().not_null())
                    .col(
                        ColumnDef::new(Reports::IsPublic)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(Reports::PublicUntil).timestamp().null())
                    .col(ColumnDef::new(Reports::ShareSecret).string().null())
                    .col(
                        ColumnDef::new(Reports::Properties)
                            .json()
                            .not_null()
                            .default("{}"),
                    )
                    .col(ColumnDef::new(Reports::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Reports::UpdatedAt).timestamp().null())
                    .foreign_key(
                        ForeignKey::create()
                            .name("reports_organization_id_foreign")
                            .from(Reports::Table, Reports::OrganizationId)
                            .to(Organizations::Table, Organizations::Id),
                    )
                    .to_owned(),
            )
            .await?;

        // audits (2024_09_02, owen-it/laravel-auditing)。`big_integer` 在
        // SQLite 渲染为 INTEGER（rowid 别名 + AUTOINCREMENT 合法），在
        // PostgreSQL 渲染为 BIGSERIAL（int8，与实体 i64 匹配）。
        manager
            .create_table(
                Table::create()
                    .table(Audits::Table)
                    .col(
                        ColumnDef::new(Audits::Id)
                            .big_integer()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Audits::UserType).string().null())
                    .col(ColumnDef::new(Audits::UserId).string().null())
                    .col(ColumnDef::new(Audits::Event).string().not_null())
                    .col(ColumnDef::new(Audits::AuditableType).string().not_null())
                    .col(ColumnDef::new(Audits::AuditableId).string().not_null())
                    .col(ColumnDef::new(Audits::OldValues).json().null())
                    .col(ColumnDef::new(Audits::NewValues).json().null())
                    .col(ColumnDef::new(Audits::Url).string().null())
                    .col(ColumnDef::new(Audits::IpAddress).string().null())
                    .col(ColumnDef::new(Audits::UserAgent).string().null())
                    .col(ColumnDef::new(Audits::Tags).string().null())
                    .col(ColumnDef::new(Audits::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Audits::UpdatedAt).timestamp().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("audits_auditable_index")
                    .table(Audits::Table)
                    .col(Audits::AuditableType)
                    .col(Audits::AuditableId)
                    .to_owned(),
            )
            .await?;

        // sessions (2024_01_16)
        manager
            .create_table(
                Table::create()
                    .table(Sessions::Table)
                    .col(
                        ColumnDef::new(Sessions::Id)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Sessions::UserId).uuid().null())
                    .col(ColumnDef::new(Sessions::IpAddress).string().null())
                    .col(ColumnDef::new(Sessions::UserAgent).text().null())
                    .col(ColumnDef::new(Sessions::Payload).text().not_null())
                    .col(ColumnDef::new(Sessions::LastActivity).integer().not_null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("sessions_user_id_index")
                    .table(Sessions::Table)
                    .col(Sessions::UserId)
                    .to_owned(),
            )
            .await?;

        // jobs (2024_04_11)
        manager
            .create_table(
                Table::create()
                    .table(Jobs::Table)
                    .col(
                        ColumnDef::new(Jobs::Id)
                            .big_integer()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Jobs::Queue).string().not_null())
                    .col(ColumnDef::new(Jobs::Payload).text().not_null())
                    .col(ColumnDef::new(Jobs::Attempts).integer().not_null())
                    .col(ColumnDef::new(Jobs::ReservedAt).integer().null())
                    .col(ColumnDef::new(Jobs::AvailableAt).integer().not_null())
                    .col(ColumnDef::new(Jobs::CreatedAt).integer().not_null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("jobs_queue_index")
                    .table(Jobs::Table)
                    .col(Jobs::Queue)
                    .to_owned(),
            )
            .await?;

        // failed_jobs
        manager
            .create_table(
                Table::create()
                    .table(FailedJobs::Table)
                    .col(
                        ColumnDef::new(FailedJobs::Uuid)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(FailedJobs::Connection).text().not_null())
                    .col(ColumnDef::new(FailedJobs::Queue).text().not_null())
                    .col(ColumnDef::new(FailedJobs::Payload).text().not_null())
                    .col(ColumnDef::new(FailedJobs::Exception).text().null())
                    .col(
                        ColumnDef::new(FailedJobs::FailedAt)
                            .timestamp()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .to_owned(),
            )
            .await?;

        // oauth_auth_codes (Passport)
        manager
            .create_table(
                Table::create()
                    .table(OauthAuthCodes::Table)
                    .col(
                        ColumnDef::new(OauthAuthCodes::Id)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(OauthAuthCodes::UserId).uuid().not_null())
                    .col(ColumnDef::new(OauthAuthCodes::ClientId).uuid().not_null())
                    .col(ColumnDef::new(OauthAuthCodes::Scopes).text().null())
                    .col(
                        ColumnDef::new(OauthAuthCodes::Revoked)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(OauthAuthCodes::ExpiresAt)
                            .timestamp()
                            .null(),
                    )
                    .col(ColumnDef::new(OauthAuthCodes::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(OauthAuthCodes::UpdatedAt).timestamp().null())
                    .to_owned(),
            )
            .await?;

        // oauth_refresh_tokens (Passport)
        manager
            .create_table(
                Table::create()
                    .table(OauthRefreshTokens::Table)
                    .col(
                        ColumnDef::new(OauthRefreshTokens::Id)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(OauthRefreshTokens::AccessTokenId)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(OauthRefreshTokens::Revoked)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(OauthRefreshTokens::ExpiresAt)
                            .timestamp()
                            .null(),
                    )
                    .to_owned(),
            )
            .await?;

        // password_reset_tokens
        manager
            .create_table(
                Table::create()
                    .table(PasswordResetTokens::Table)
                    .col(
                        ColumnDef::new(PasswordResetTokens::Email)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(PasswordResetTokens::Token)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(PasswordResetTokens::CreatedAt)
                            .timestamp()
                            .null(),
                    )
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Reports::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Audits::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Sessions::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Jobs::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(FailedJobs::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(OauthAuthCodes::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(OauthRefreshTokens::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(PasswordResetTokens::Table).to_owned())
            .await?;
        Ok(())
    }
}

// ——— M0003：同步列 + organizations/tasks 扩展列（全部 ADD COLUMN）———

pub struct M0003SyncColumnsAndExtensions;

impl MigrationName for M0003SyncColumnsAndExtensions {
    fn name(&self) -> &str {
        "m0003_sync_columns_and_extensions"
    }
}

/// 带同步列的组织内业务表（M0001/M0002 建立的）。
const SYNCED_TABLES: [&str; 10] = [
    "organizations",
    "members",
    "clients",
    "tags",
    "projects",
    "tasks",
    "project_members",
    "organization_invitations",
    "time_entries",
    "reports",
];

#[async_trait::async_trait]
impl MigrationTrait for M0003SyncColumnsAndExtensions {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite 的 ALTER TABLE ADD COLUMN 带 NOT NULL 必须给 DEFAULT，
        // PostgreSQL 同样接受。表名/列名全部来自本文件静态白名单（非用户
        // 输入，无需引号转义），两方言共用同一段 DDL。
        for table in SYNCED_TABLES {
            for (column, ddl) in [
                ("sync_seq", "bigint NOT NULL DEFAULT 0"),
                ("sync_version", "bigint NOT NULL DEFAULT 0"),
                ("deleted_at", "timestamp NULL"),
                ("last_modified_by", "uuid NULL"),
                ("last_device_id", "text NULL"),
            ] {
                let sql = format!("ALTER TABLE {table} ADD COLUMN {column} {ddl}");
                manager.get_connection().execute_unprepared(&sql).await?;
            }
        }

        // —— organizations 扩展（D9 并行计时策略 + 排班默认，SPEC §4.1）——
        for (column, ddl) in [
            ("allow_overlapping_entries", "boolean NOT NULL DEFAULT true"),
            (
                "allow_multiple_running_timers",
                "boolean NOT NULL DEFAULT true",
            ),
            (
                "default_daily_capacity_minutes",
                "integer NOT NULL DEFAULT 480",
            ),
            ("workday_start", "text NOT NULL DEFAULT '09:00'"),
            ("workday_end", "text NOT NULL DEFAULT '18:00'"),
            ("workdays_mask", "integer NOT NULL DEFAULT 31"),
        ] {
            let sql = format!("ALTER TABLE organizations ADD COLUMN {column} {ddl}");
            manager.get_connection().execute_unprepared(&sql).await?;
        }

        // —— tasks 扩展（SPEC §4.2）——
        for (column, ddl) in [
            ("status", "text NOT NULL DEFAULT 'todo'"),
            ("due_at", "timestamp with time zone NULL"),
            ("scheduled_start", "timestamp with time zone NULL"),
            ("scheduled_end", "timestamp with time zone NULL"),
            ("schedule_pinned", "boolean NOT NULL DEFAULT false"),
            ("estimate_minutes", "integer NULL"),
            ("remaining_minutes", "integer NULL"),
            ("priority", "integer NOT NULL DEFAULT 0"),
            ("assignee_id", "uuid NULL"),
            ("parent_id", "uuid NULL"),
            ("order_key", "text NULL"),
        ] {
            let sql = format!("ALTER TABLE tasks ADD COLUMN {column} {ddl}");
            manager.get_connection().execute_unprepared(&sql).await?;
        }

        // —— 查询索引 ——
        manager
            .create_index(
                Index::create()
                    .name("tasks_org_status_index")
                    .table(Tasks::Table)
                    .col(Tasks::OrganizationId)
                    .col(Tasks::Status)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("tasks_org_project_index")
                    .table(Tasks::Table)
                    .col(Tasks::OrganizationId)
                    .col(Tasks::ProjectId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("tasks_parent_index")
                    .table(Tasks::Table)
                    .col(Tasks::ParentId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("tasks_assignee_index")
                    .table(Tasks::Table)
                    .col(Tasks::AssigneeId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("tasks_due_at_index")
                    .table(Tasks::Table)
                    .col(Tasks::DueAt)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("time_entries_org_member_index")
                    .table(TimeEntries::Table)
                    .col(TimeEntries::OrganizationId)
                    .col(TimeEntries::MemberId)
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    /// 加列迁移不可逆（SQLite 旧版无 `DROP COLUMN`，且无重建表必要）。
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

// ——— M0004：全部新表 ———

pub struct M0004KejianExtensions;

impl MigrationName for M0004KejianExtensions {
    fn name(&self) -> &str {
        "m0004_kejian_extensions"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0004KejianExtensions {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // —— task_dependencies（SPEC §4.3，环检测在服务层 dag 模块）——
        manager
            .create_table(
                Table::create()
                    .table(TaskDependencies::Table)
                    .col(
                        ColumnDef::new(TaskDependencies::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::PredecessorType)
                            .string_len(16)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::PredecessorId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::SuccessorType)
                            .string_len(16)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::SuccessorId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::DepType)
                            .string_len(2)
                            .not_null()
                            .default("FS"),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::LagMinutes)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(TaskDependencies::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(TaskDependencies::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(TaskDependencies::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(TaskDependencies::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(TaskDependencies::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(TaskDependencies::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(TaskDependencies::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("task_dependencies_org_index")
                    .table(TaskDependencies::Table)
                    .col(TaskDependencies::OrganizationId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("task_dependencies_predecessor_index")
                    .table(TaskDependencies::Table)
                    .col(TaskDependencies::PredecessorType)
                    .col(TaskDependencies::PredecessorId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("task_dependencies_successor_index")
                    .table(TaskDependencies::Table)
                    .col(TaskDependencies::SuccessorType)
                    .col(TaskDependencies::SuccessorId)
                    .to_owned(),
            )
            .await?;

        // —— resource_calendars（SPEC §4.4）——
        manager
            .create_table(
                Table::create()
                    .table(ResourceCalendars::Table)
                    .col(
                        ColumnDef::new(ResourceCalendars::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(ResourceCalendars::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(ResourceCalendars::MemberId).uuid().null())
                    .col(ColumnDef::new(ResourceCalendars::Name).string().not_null())
                    .col(
                        ColumnDef::new(ResourceCalendars::Timezone)
                            .string()
                            .not_null()
                            .default("UTC"),
                    )
                    .col(
                        ColumnDef::new(ResourceCalendars::WorkdaysMask)
                            .integer()
                            .not_null()
                            .default(31),
                    )
                    .col(
                        ColumnDef::new(ResourceCalendars::ShiftStart)
                            .string_len(5)
                            .not_null()
                            .default("09:00"),
                    )
                    .col(
                        ColumnDef::new(ResourceCalendars::ShiftEnd)
                            .string_len(5)
                            .not_null()
                            .default("18:00"),
                    )
                    .col(
                        ColumnDef::new(ResourceCalendars::CapacityPercent)
                            .integer()
                            .not_null()
                            .default(100),
                    )
                    .col(ColumnDef::new(ResourceCalendars::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(ResourceCalendars::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(ResourceCalendars::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(ResourceCalendars::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(ResourceCalendars::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(ResourceCalendars::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(ResourceCalendars::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("resource_calendars_org_member_index")
                    .table(ResourceCalendars::Table)
                    .col(ResourceCalendars::OrganizationId)
                    .col(ResourceCalendars::MemberId)
                    .to_owned(),
            )
            .await?;

        // —— member_leaves（SPEC §4.4）——
        manager
            .create_table(
                Table::create()
                    .table(MemberLeaves::Table)
                    .col(
                        ColumnDef::new(MemberLeaves::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(MemberLeaves::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(MemberLeaves::MemberId).uuid().not_null())
                    .col(
                        ColumnDef::new(MemberLeaves::Start)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(MemberLeaves::End)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(ColumnDef::new(MemberLeaves::Reason).string().null())
                    .col(ColumnDef::new(MemberLeaves::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(MemberLeaves::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(MemberLeaves::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(MemberLeaves::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(MemberLeaves::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(MemberLeaves::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(MemberLeaves::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("member_leaves_org_member_index")
                    .table(MemberLeaves::Table)
                    .col(MemberLeaves::OrganizationId)
                    .col(MemberLeaves::MemberId)
                    .to_owned(),
            )
            .await?;

        // —— fixed_events（SPEC §4.5）——
        manager
            .create_table(
                Table::create()
                    .table(FixedEvents::Table)
                    .col(
                        ColumnDef::new(FixedEvents::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(FixedEvents::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(FixedEvents::MemberId).uuid().null())
                    .col(ColumnDef::new(FixedEvents::Title).string().not_null())
                    .col(
                        ColumnDef::new(FixedEvents::Start)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(FixedEvents::End)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(ColumnDef::new(FixedEvents::Category).string().null())
                    .col(ColumnDef::new(FixedEvents::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(FixedEvents::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(FixedEvents::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(FixedEvents::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(FixedEvents::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(FixedEvents::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(FixedEvents::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("fixed_events_org_member_index")
                    .table(FixedEvents::Table)
                    .col(FixedEvents::OrganizationId)
                    .col(FixedEvents::MemberId)
                    .to_owned(),
            )
            .await?;

        // —— notes（SPEC §4.6 / D13）——
        manager
            .create_table(
                Table::create()
                    .table(Notes::Table)
                    .col(
                        ColumnDef::new(Notes::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Notes::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(Notes::AuthorId).uuid().not_null())
                    .col(
                        ColumnDef::new(Notes::Visibility)
                            .string_len(16)
                            .not_null()
                            .default("private"),
                    )
                    .col(ColumnDef::new(Notes::Title).string().not_null())
                    .col(ColumnDef::new(Notes::Slug).string().null())
                    .col(
                        ColumnDef::new(Notes::Format)
                            .string_len(16)
                            .not_null()
                            .default("markdown"),
                    )
                    .col(ColumnDef::new(Notes::Body).text().not_null())
                    .col(ColumnDef::new(Notes::BodyPlain).text().not_null().default(""))
                    .col(ColumnDef::new(Notes::ProjectId).uuid().null())
                    .col(ColumnDef::new(Notes::TaskId).uuid().null())
                    .col(ColumnDef::new(Notes::TimeEntryId).uuid().null())
                    .col(ColumnDef::new(Notes::ParentNoteId).uuid().null())
                    .col(
                        ColumnDef::new(Notes::Pinned)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(Notes::Archived)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(Notes::Tags)
                            .json()
                            .not_null()
                            .default("[]"),
                    )
                    .col(
                        ColumnDef::new(Notes::AutoExtractTasks)
                            .boolean()
                            .not_null()
                            .default(true),
                    )
                    .col(ColumnDef::new(Notes::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Notes::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(Notes::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Notes::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Notes::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(Notes::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(Notes::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("notes_org_archived_index")
                    .table(Notes::Table)
                    .col(Notes::OrganizationId)
                    .col(Notes::Archived)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("notes_org_project_index")
                    .table(Notes::Table)
                    .col(Notes::OrganizationId)
                    .col(Notes::ProjectId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("notes_org_task_index")
                    .table(Notes::Table)
                    .col(Notes::OrganizationId)
                    .col(Notes::TaskId)
                    .to_owned(),
            )
            .await?;

        // —— note_revisions ——
        manager
            .create_table(
                Table::create()
                    .table(NoteRevisions::Table)
                    .col(
                        ColumnDef::new(NoteRevisions::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(NoteRevisions::NoteId).uuid().not_null())
                    .col(
                        ColumnDef::new(NoteRevisions::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(NoteRevisions::AuthorId).uuid().not_null())
                    .col(ColumnDef::new(NoteRevisions::Body).text().not_null())
                    .col(ColumnDef::new(NoteRevisions::Summary).string().null())
                    .col(ColumnDef::new(NoteRevisions::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(NoteRevisions::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(NoteRevisions::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(NoteRevisions::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(NoteRevisions::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(NoteRevisions::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(NoteRevisions::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("note_revisions_note_index")
                    .table(NoteRevisions::Table)
                    .col(NoteRevisions::NoteId)
                    .to_owned(),
            )
            .await?;

        // —— note_links ——
        manager
            .create_table(
                Table::create()
                    .table(NoteLinks::Table)
                    .col(
                        ColumnDef::new(NoteLinks::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(NoteLinks::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(NoteLinks::SourceNoteId).uuid().not_null())
                    .col(ColumnDef::new(NoteLinks::TargetNoteId).uuid().null())
                    .col(ColumnDef::new(NoteLinks::TargetTitle).string().null())
                    .col(ColumnDef::new(NoteLinks::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(NoteLinks::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(NoteLinks::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(NoteLinks::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(NoteLinks::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(NoteLinks::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(NoteLinks::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("note_links_source_index")
                    .table(NoteLinks::Table)
                    .col(NoteLinks::SourceNoteId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("note_links_target_index")
                    .table(NoteLinks::Table)
                    .col(NoteLinks::TargetNoteId)
                    .to_owned(),
            )
            .await?;

        // —— note_entity_refs（D13：anchor_id org 内唯一）——
        manager
            .create_table(
                Table::create()
                    .table(NoteEntityRefs::Table)
                    .col(
                        ColumnDef::new(NoteEntityRefs::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(NoteEntityRefs::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(NoteEntityRefs::NoteId).uuid().not_null())
                    .col(
                        ColumnDef::new(NoteEntityRefs::AnchorId)
                            .string_len(16)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(NoteEntityRefs::EntityType)
                            .string_len(16)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(NoteEntityRefs::EntityId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(NoteEntityRefs::LineHash).string().null())
                    .col(ColumnDef::new(NoteEntityRefs::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(NoteEntityRefs::UpdatedAt).timestamp().null())
                    .col(ColumnDef::new(NoteEntityRefs::DeletedAt).timestamp().null())
                    .col(
                        ColumnDef::new(NoteEntityRefs::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("note_entity_refs_org_anchor_unique")
                    .table(NoteEntityRefs::Table)
                    .col(NoteEntityRefs::OrganizationId)
                    .col(NoteEntityRefs::AnchorId)
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("note_entity_refs_note_index")
                    .table(NoteEntityRefs::Table)
                    .col(NoteEntityRefs::NoteId)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("note_entity_refs_entity_index")
                    .table(NoteEntityRefs::Table)
                    .col(NoteEntityRefs::EntityType)
                    .col(NoteEntityRefs::EntityId)
                    .to_owned(),
            )
            .await?;

        // —— change_log（SPEC §4.7；seq 自增 PK）——
        manager
            .create_table(
                Table::create()
                    .table(ChangeLog::Table)
                    .col(
                        ColumnDef::new(ChangeLog::Seq)
                            .big_integer()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(ChangeLog::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(ChangeLog::EntityType)
                            .string_len(32)
                            .not_null(),
                    )
                    .col(ColumnDef::new(ChangeLog::EntityId).uuid().not_null())
                    .col(
                        ColumnDef::new(ChangeLog::Op)
                            .string_len(8)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(ChangeLog::Version)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(ChangeLog::ChangedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(ColumnDef::new(ChangeLog::DeviceId).string().not_null())
                    .col(ColumnDef::new(ChangeLog::ActorUserId).uuid().null())
                    .col(
                        ColumnDef::new(ChangeLog::PayloadJson)
                            .json()
                            .not_null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("change_log_org_seq_index")
                    .table(ChangeLog::Table)
                    .col(ChangeLog::OrganizationId)
                    .col(ChangeLog::Seq)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("change_log_entity_index")
                    .table(ChangeLog::Table)
                    .col(ChangeLog::OrganizationId)
                    .col(ChangeLog::EntityType)
                    .col(ChangeLog::EntityId)
                    .col(ChangeLog::Version)
                    .to_owned(),
            )
            .await?;

        // —— sync_state（SPEC §4.8）——
        manager
            .create_table(
                Table::create()
                    .table(SyncState::Table)
                    .col(
                        ColumnDef::new(SyncState::OrganizationId)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(SyncState::RemoteUrl).string().null())
                    .col(
                        ColumnDef::new(SyncState::LastPulledSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(SyncState::LastPushedSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(SyncState::DeviceId).text().not_null())
                    .col(ColumnDef::new(SyncState::LastSyncAt).timestamp_with_time_zone().null())
                    .col(ColumnDef::new(SyncState::LastError).string().null())
                    .to_owned(),
            )
            .await?;
        // —— sync_conflicts（SPEC §4.8）——
        manager
            .create_table(
                Table::create()
                    .table(SyncConflicts::Table)
                    .col(
                        ColumnDef::new(SyncConflicts::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(SyncConflicts::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SyncConflicts::EntityType)
                            .string_len(32)
                            .not_null(),
                    )
                    .col(ColumnDef::new(SyncConflicts::EntityId).uuid().not_null())
                    .col(ColumnDef::new(SyncConflicts::BaseJson).json().null())
                    .col(ColumnDef::new(SyncConflicts::LocalJson).json().not_null())
                    .col(
                        ColumnDef::new(SyncConflicts::RemoteJson)
                            .json()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SyncConflicts::ConflictFieldsJson)
                            .json()
                            .not_null()
                            .default("[]"),
                    )
                    .col(
                        ColumnDef::new(SyncConflicts::Status)
                            .string_len(24)
                            .not_null()
                            .default("open"),
                    )
                    .col(ColumnDef::new(SyncConflicts::ResolvedBy).uuid().null())
                    .col(ColumnDef::new(SyncConflicts::ResolvedAt).timestamp_with_time_zone().null())
                    .col(ColumnDef::new(SyncConflicts::CreatedAt).timestamp().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("sync_conflicts_org_status_index")
                    .table(SyncConflicts::Table)
                    .col(SyncConflicts::OrganizationId)
                    .col(SyncConflicts::EntityType)
                    .col(SyncConflicts::EntityId)
                    .col(SyncConflicts::Status)
                    .to_owned(),
            )
            .await?;

        // —— sync_base_snapshots（SPEC §4.8）——
        manager
            .create_table(
                Table::create()
                    .table(SyncBaseSnapshots::Table)
                    .col(ColumnDef::new(SyncBaseSnapshots::OrganizationId)
                        .uuid()
                        .not_null())
                    .col(ColumnDef::new(SyncBaseSnapshots::EntityId)
                        .uuid()
                        .not_null())
                    .col(
                        ColumnDef::new(SyncBaseSnapshots::EntityType)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SyncBaseSnapshots::PayloadJson)
                            .json()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SyncBaseSnapshots::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(SyncBaseSnapshots::CapturedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    // 复合主键走表级（SQLite 拒绝两个列级 PRIMARY KEY）。
                    .primary_key(
                        Index::create()
                            .col(SyncBaseSnapshots::OrganizationId)
                            .col(SyncBaseSnapshots::EntityId),
                    )
                    .to_owned(),
            )
            .await?;
        // —— ai_providers（SPEC §4.9）——
        manager
            .create_table(
                Table::create()
                    .table(AiProviders::Table)
                    .col(
                        ColumnDef::new(AiProviders::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(AiProviders::OrganizationId).uuid().null())
                    .col(ColumnDef::new(AiProviders::Name).string().not_null())
                    .col(ColumnDef::new(AiProviders::BaseUrl).string().not_null())
                    .col(ColumnDef::new(AiProviders::Model).string().not_null())
                    .col(ColumnDef::new(AiProviders::ApiKeyEncrypted).text().null())
                    .col(ColumnDef::new(AiProviders::ApiKeyHint).string().null())
                    .col(
                        ColumnDef::new(AiProviders::Enabled)
                            .boolean()
                            .not_null()
                            .default(true),
                    )
                    .col(ColumnDef::new(AiProviders::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(AiProviders::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(AiProviders::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(AiProviders::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(AiProviders::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(AiProviders::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(AiProviders::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;

        // —— ai_sessions ——
        manager
            .create_table(
                Table::create()
                    .table(AiSessions::Table)
                    .col(
                        ColumnDef::new(AiSessions::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(AiSessions::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(AiSessions::UserId).uuid().not_null())
                    .col(ColumnDef::new(AiSessions::Title).string().null())
                    .col(ColumnDef::new(AiSessions::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(AiSessions::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(AiSessions::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(AiSessions::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(AiSessions::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(AiSessions::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(AiSessions::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;

        // —— ai_messages ——
        manager
            .create_table(
                Table::create()
                    .table(AiMessages::Table)
                    .col(
                        ColumnDef::new(AiMessages::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(AiMessages::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(AiMessages::SessionId).uuid().not_null())
                    .col(
                        ColumnDef::new(AiMessages::Role)
                            .string_len(16)
                            .not_null(),
                    )
                    .col(ColumnDef::new(AiMessages::Content).text().not_null())
                    .col(ColumnDef::new(AiMessages::ToolCallsJson).json().null())
                    .col(ColumnDef::new(AiMessages::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(AiMessages::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(AiMessages::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(AiMessages::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(AiMessages::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(AiMessages::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(AiMessages::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ai_messages_session_index")
                    .table(AiMessages::Table)
                    .col(AiMessages::SessionId)
                    .to_owned(),
            )
            .await?;

        // —— ai_pending_actions（SPEC §4.9）——
        manager
            .create_table(
                Table::create()
                    .table(AiPendingActions::Table)
                    .col(
                        ColumnDef::new(AiPendingActions::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(AiPendingActions::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(AiPendingActions::SessionId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(AiPendingActions::ToolName)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(AiPendingActions::ArgsJson)
                            .json()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(AiPendingActions::PreviewDiffJson)
                            .json()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(AiPendingActions::Status)
                            .string_len(16)
                            .not_null()
                            .default("pending"),
                    )
                    .col(ColumnDef::new(AiPendingActions::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(AiPendingActions::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(AiPendingActions::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(AiPendingActions::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(AiPendingActions::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(AiPendingActions::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(AiPendingActions::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ai_pending_actions_session_status_index")
                    .table(AiPendingActions::Table)
                    .col(AiPendingActions::SessionId)
                    .col(AiPendingActions::Status)
                    .to_owned(),
            )
            .await?;

        // —— settings（SPEC §4.10）——
        manager
            .create_table(
                Table::create()
                    .table(Settings::Table)
                    .col(
                        ColumnDef::new(Settings::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Settings::Key).string().not_null())
                    .col(
                        ColumnDef::new(Settings::Scope)
                            .string_len(8)
                            .not_null()
                            .default("local"),
                    )
                    .col(ColumnDef::new(Settings::OrganizationId).uuid().null())
                    .col(
                        ColumnDef::new(Settings::ValueJson)
                            .json()
                            .not_null()
                            .default("{}"),
                    )
                    .col(ColumnDef::new(Settings::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Settings::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(Settings::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Settings::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Settings::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(Settings::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(Settings::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("settings_key_scope_org_unique")
                    .table(Settings::Table)
                    .col(Settings::Key)
                    .col(Settings::Scope)
                    .col(Settings::OrganizationId)
                    .unique()
                    .to_owned(),
            )
            .await?;
        // 组织为 NULL 的行两方言唯一索引都不去重，补一个 partial unique
        // （SQLite 与 PostgreSQL 语法一致）。
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE UNIQUE INDEX settings_key_scope_personal_unique ON settings (key, scope) WHERE organization_id IS NULL",
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 各表 Iden 枚举类型不同，无法共居一个数组——逐条 drop
        //（先子后父，逆建表序）。
        manager
            .drop_table(Table::drop().table(TaskDependencies::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(ResourceCalendars::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(MemberLeaves::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(FixedEvents::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Notes::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(NoteRevisions::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(NoteLinks::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(NoteEntityRefs::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(ChangeLog::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(SyncState::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(SyncConflicts::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(SyncBaseSnapshots::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(AiProviders::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(AiSessions::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(AiMessages::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(AiPendingActions::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Settings::Table).to_owned())
            .await?;
        Ok(())
    }
}

pub struct M0005TimeEntryColor;

impl MigrationName for M0005TimeEntryColor {
    fn name(&self) -> &str {
        "m0005_time_entry_color"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0005TimeEntryColor {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE time_entries ADD COLUMN color text NULL")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE time_entries DROP COLUMN color")
            .await?;
        Ok(())
    }
}

pub struct M0006RecurrenceHabitsGamification;

impl MigrationName for M0006RecurrenceHabitsGamification {
    fn name(&self) -> &str {
        "m0006_recurrence_habits_gamification"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0006RecurrenceHabitsGamification {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        conn.execute_unprepared("ALTER TABLE tasks ADD COLUMN recurrence_rule text NULL")
            .await?;
        conn.execute_unprepared(
            "ALTER TABLE tasks ADD COLUMN difficulty text NOT NULL DEFAULT 'normal'",
        )
        .await?;

        manager
            .create_table(
                Table::create()
                    .table(Habits::Table)
                    .col(ColumnDef::new(Habits::Id).uuid().not_null().primary_key())
                    .col(ColumnDef::new(Habits::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(Habits::UserId).uuid().not_null())
                    .col(ColumnDef::new(Habits::ProjectId).uuid().null())
                    .col(ColumnDef::new(Habits::Title).string().not_null())
                    .col(
                        ColumnDef::new(Habits::Kind)
                            .string_len(16)
                            .not_null()
                            .default("positive"),
                    )
                    .col(
                        ColumnDef::new(Habits::CadenceRule)
                            .string_len(64)
                            .not_null()
                            .default("daily"),
                    )
                    .col(
                        ColumnDef::new(Habits::Difficulty)
                            .string_len(16)
                            .not_null()
                            .default("normal"),
                    )
                    .col(ColumnDef::new(Habits::TargetTime).string_len(16).null())
                    .col(ColumnDef::new(Habits::Color).string_len(16).null())
                    .col(ColumnDef::new(Habits::Streak).integer().not_null().default(0))
                    .col(
                        ColumnDef::new(Habits::BestStreak)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Habits::PositiveCount)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Habits::NegativeCount)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Habits::Archived)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(Habits::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Habits::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(Habits::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Habits::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Habits::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(Habits::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(Habits::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("habits_org_user_index")
                    .table(Habits::Table)
                    .col(Habits::OrganizationId)
                    .col(Habits::UserId)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(HabitLogs::Table)
                    .col(ColumnDef::new(HabitLogs::Id).uuid().not_null().primary_key())
                    .col(ColumnDef::new(HabitLogs::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(HabitLogs::HabitId).uuid().not_null())
                    .col(ColumnDef::new(HabitLogs::UserId).uuid().not_null())
                    .col(ColumnDef::new(HabitLogs::LogDate).string_len(10).not_null())
                    .col(ColumnDef::new(HabitLogs::Direction).string_len(16).not_null())
                    .col(
                        ColumnDef::new(HabitLogs::DeltaXp)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(HabitLogs::DeltaHp)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(HabitLogs::DeltaCoins)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(HabitLogs::Note).text().null())
                    .col(ColumnDef::new(HabitLogs::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(HabitLogs::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(HabitLogs::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(HabitLogs::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(HabitLogs::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(HabitLogs::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(HabitLogs::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("habit_logs_org_habit_date_index")
                    .table(HabitLogs::Table)
                    .col(HabitLogs::OrganizationId)
                    .col(HabitLogs::HabitId)
                    .col(HabitLogs::LogDate)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Rewards::Table)
                    .col(ColumnDef::new(Rewards::Id).uuid().not_null().primary_key())
                    .col(ColumnDef::new(Rewards::OrganizationId).uuid().not_null())
                    .col(ColumnDef::new(Rewards::UserId).uuid().not_null())
                    .col(ColumnDef::new(Rewards::Title).string().not_null())
                    .col(ColumnDef::new(Rewards::Description).text().null())
                    .col(
                        ColumnDef::new(Rewards::CostCoins)
                            .integer()
                            .not_null()
                            .default(20),
                    )
                    .col(
                        ColumnDef::new(Rewards::RedeemedCount)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Rewards::Color).string_len(16).null())
                    .col(
                        ColumnDef::new(Rewards::Archived)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(Rewards::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(Rewards::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(Rewards::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Rewards::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Rewards::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(Rewards::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(Rewards::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("rewards_org_user_index")
                    .table(Rewards::Table)
                    .col(Rewards::OrganizationId)
                    .col(Rewards::UserId)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(GamificationProfiles::Table)
                    .col(
                        ColumnDef::new(GamificationProfiles::Id)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::OrganizationId)
                            .uuid()
                            .not_null(),
                    )
                    .col(ColumnDef::new(GamificationProfiles::UserId).uuid().not_null())
                    .col(
                        ColumnDef::new(GamificationProfiles::Enabled)
                            .boolean()
                            .not_null()
                            .default(true),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::ForgivingMode)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::Level)
                            .integer()
                            .not_null()
                            .default(1),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::Xp)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::Hp)
                            .integer()
                            .not_null()
                            .default(50),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::MaxHp)
                            .integer()
                            .not_null()
                            .default(50),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::Coins)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::TotalFocusXpMinutes)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::StreakFreezeCount)
                            .integer()
                            .not_null()
                            .default(1),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::LastSettledDate)
                            .string_len(10)
                            .null(),
                    )
                    .col(ColumnDef::new(GamificationProfiles::CreatedAt).timestamp().null())
                    .col(ColumnDef::new(GamificationProfiles::UpdatedAt).timestamp().null())
                    .col(
                        ColumnDef::new(GamificationProfiles::SyncSeq)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(GamificationProfiles::SyncVersion)
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(GamificationProfiles::DeletedAt).timestamp().null())
                    .col(ColumnDef::new(GamificationProfiles::LastModifiedBy).uuid().null())
                    .col(ColumnDef::new(GamificationProfiles::LastDeviceId).text().null())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("gamification_profiles_org_user_unique")
                    .table(GamificationProfiles::Table)
                    .col(GamificationProfiles::OrganizationId)
                    .col(GamificationProfiles::UserId)
                    .unique()
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(GamificationProfiles::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Rewards::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(HabitLogs::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Habits::Table).to_owned())
            .await?;
        let conn = manager.get_connection();
        conn.execute_unprepared("ALTER TABLE tasks DROP COLUMN difficulty")
            .await?;
        conn.execute_unprepared("ALTER TABLE tasks DROP COLUMN recurrence_rule")
            .await?;
        Ok(())
    }
}

pub struct M0007NotesPerfIndexesAndFts5;

impl MigrationName for M0007NotesPerfIndexesAndFts5 {
    fn name(&self) -> &str {
        "m0007_notes_perf_indexes_and_fts5"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0007NotesPerfIndexesAndFts5 {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        for sql in [
            "CREATE INDEX IF NOT EXISTS notes_org_active_sort_index ON notes (organization_id, deleted_at, archived, pinned DESC, updated_at DESC)",
            "CREATE INDEX IF NOT EXISTS note_links_org_target_title_index ON note_links (organization_id, target_title)",
            "CREATE INDEX IF NOT EXISTS note_entity_refs_org_type_deleted_index ON note_entity_refs (organization_id, entity_type, deleted_at)",
            "CREATE INDEX IF NOT EXISTS note_revisions_org_note_created_index ON note_revisions (organization_id, note_id, deleted_at, created_at DESC)",
        ] {
            conn.execute_unprepared(sql).await?;
        }
        if conn.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
            for sql in [
                "CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5(title, body_plain, content='notes', content_rowid='rowid', tokenize='trigram')",
                "CREATE TRIGGER IF NOT EXISTS notes_fts_ai AFTER INSERT ON notes BEGIN INSERT INTO notes_fts(rowid, title, body_plain) VALUES (new.rowid, new.title, new.body_plain); END",
                "CREATE TRIGGER IF NOT EXISTS notes_fts_ad AFTER DELETE ON notes BEGIN INSERT INTO notes_fts(notes_fts, rowid, title, body_plain) VALUES ('delete', old.rowid, old.title, old.body_plain); END",
                "CREATE TRIGGER IF NOT EXISTS notes_fts_au AFTER UPDATE OF title, body_plain ON notes BEGIN INSERT INTO notes_fts(notes_fts, rowid, title, body_plain) VALUES ('delete', old.rowid, old.title, old.body_plain); INSERT INTO notes_fts(rowid, title, body_plain) VALUES (new.rowid, new.title, new.body_plain); END",
                "INSERT INTO notes_fts(notes_fts) VALUES ('rebuild')",
                "PRAGMA wal_checkpoint(PASSIVE)",
            ] {
                conn.execute_unprepared(sql).await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
            for sql in [
                "DROP TRIGGER IF EXISTS notes_fts_au",
                "DROP TRIGGER IF EXISTS notes_fts_ad",
                "DROP TRIGGER IF EXISTS notes_fts_ai",
                "DROP TABLE IF EXISTS notes_fts",
            ] {
                conn.execute_unprepared(sql).await?;
            }
        }
        for sql in [
            "DROP INDEX IF EXISTS note_revisions_org_note_created_index",
            "DROP INDEX IF EXISTS note_entity_refs_org_type_deleted_index",
            "DROP INDEX IF EXISTS note_links_org_target_title_index",
            "DROP INDEX IF EXISTS notes_org_active_sort_index",
        ] {
            conn.execute_unprepared(sql).await?;
        }
        Ok(())
    }
}

// ——— Iden 枚举 ————————————————————————————————————————————

#[derive(DeriveIden)]
enum Users {
    Table,
    Id,
    Name,
    Email,
    PendingEmail,
    EmailVerifiedAt,
    Password,
    TwoFactorSecret,
    TwoFactorRecoveryCodes,
    TwoFactorConfirmedAt,
    RememberToken,
    IsPlaceholder,
    CurrentTeamId,
    ProfilePhotoPath,
    Timezone,
    WeekStart,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum OauthClients {
    Table,
    Id,
    OwnerId,
    OwnerType,
    Name,
    Secret,
    Provider,
    GrantTypes,
    RedirectUris,
    Revoked,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum OauthAccessTokens {
    Table,
    Id,
    TokenHash,
    TokenHint,
    UserId,
    ClientId,
    Name,
    Scopes,
    Revoked,
    CreatedAt,
    UpdatedAt,
    ExpiresAt,
    ReminderSentAt,
    ExpiredInfoSentAt,
}

#[derive(DeriveIden)]
enum Organizations {
    Table,
    Id,
    UserId,
    Name,
    PersonalTeam,
    BillableRate,
    Currency,
    EmployeesCanSeeBillableRates,
    EmployeesCanManageTasks,
    PreventOverlappingTimeEntries,
    BreaksEnabled,
    NumberFormat,
    CurrencyFormat,
    DateFormat,
    IntervalFormat,
    TimeFormat,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Members {
    Table,
    Id,
    OrganizationId,
    UserId,
    Role,
    BillableRate,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Clients {
    Table,
    Id,
    Name,
    OrganizationId,
    ArchivedAt,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Tags {
    Table,
    Id,
    Name,
    OrganizationId,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Projects {
    Table,
    Id,
    Name,
    Color,
    BillableRate,
    IsPublic,
    ClientId,
    OrganizationId,
    IsBillable,
    EstimatedTime,
    SpentTime,
    ArchivedAt,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Tasks {
    Table,
    Id,
    Name,
    ProjectId,
    OrganizationId,
    DoneAt,
    EstimatedTime,
    SpentTime,
    Status,
    DueAt,
    AssigneeId,
    ParentId,
    CreatedAt,
    UpdatedAt,
}

// 说明：M0003 对 tasks 扩展列（scheduled_* / schedule_pinned / estimate_/
// remaining_minutes / priority）走
// 裸 SQL ALTER（SQLite 双方言重建路径），故不在此 enum 保留对应变体。

#[derive(DeriveIden)]
enum ProjectMembers {
    Table,
    Id,
    BillableRate,
    ProjectId,
    UserId,
    MemberId,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum OrganizationInvitations {
    Table,
    Id,
    Email,
    Role,
    OrganizationId,
    AcceptedAt,
    UpdatedAt,
    CreatedAt,
}

#[derive(DeriveIden)]
enum TimeEntries {
    Table,
    Id,
    Description,
    Start,
    End,
    BillableRate,
    Billable,
    Type,
    Tags,
    UserId,
    MemberId,
    IsImported,
    StillActiveEmailSentAt,
    CreatedAt,
    UpdatedAt,
    OrganizationId,
    ProjectId,
    ClientId,
    TaskId,
}

#[derive(DeriveIden)]
enum OauthAuthCodes {
    Table,
    Id,
    UserId,
    ClientId,
    Scopes,
    Revoked,
    ExpiresAt,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum OauthRefreshTokens {
    Table,
    Id,
    AccessTokenId,
    Revoked,
    ExpiresAt,
}

#[derive(DeriveIden)]
enum Reports {
    Table,
    Id,
    Name,
    Description,
    OrganizationId,
    IsPublic,
    PublicUntil,
    ShareSecret,
    Properties,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Audits {
    Table,
    Id,
    UserType,
    UserId,
    Event,
    AuditableType,
    AuditableId,
    OldValues,
    NewValues,
    Url,
    IpAddress,
    UserAgent,
    Tags,
    CreatedAt,
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Sessions {
    Table,
    Id,
    UserId,
    IpAddress,
    UserAgent,
    Payload,
    LastActivity,
}

#[derive(DeriveIden)]
enum Jobs {
    Table,
    Id,
    Queue,
    Payload,
    Attempts,
    ReservedAt,
    AvailableAt,
    CreatedAt,
}

#[derive(DeriveIden)]
enum FailedJobs {
    Table,
    Uuid,
    Connection,
    Queue,
    Payload,
    Exception,
    FailedAt,
}

#[derive(DeriveIden)]
enum PasswordResetTokens {
    Table,
    Email,
    Token,
    CreatedAt,
}

#[derive(DeriveIden)]
enum TaskDependencies {
    Table,
    Id,
    OrganizationId,
    PredecessorType,
    PredecessorId,
    SuccessorType,
    SuccessorId,
    DepType,
    LagMinutes,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum ResourceCalendars {
    Table,
    Id,
    OrganizationId,
    MemberId,
    Name,
    Timezone,
    WorkdaysMask,
    ShiftStart,
    ShiftEnd,
    CapacityPercent,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum MemberLeaves {
    Table,
    Id,
    OrganizationId,
    MemberId,
    Start,
    End,
    Reason,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum FixedEvents {
    Table,
    Id,
    OrganizationId,
    MemberId,
    Title,
    Start,
    End,
    Category,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum Notes {
    Table,
    Id,
    OrganizationId,
    AuthorId,
    Visibility,
    Title,
    Slug,
    Format,
    Body,
    BodyPlain,
    ProjectId,
    TaskId,
    TimeEntryId,
    ParentNoteId,
    Pinned,
    Archived,
    Tags,
    AutoExtractTasks,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum NoteRevisions {
    Table,
    Id,
    NoteId,
    OrganizationId,
    AuthorId,
    Body,
    Summary,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum NoteLinks {
    Table,
    Id,
    OrganizationId,
    SourceNoteId,
    TargetNoteId,
    TargetTitle,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum NoteEntityRefs {
    Table,
    Id,
    OrganizationId,
    NoteId,
    AnchorId,
    EntityType,
    EntityId,
    LineHash,
    CreatedAt,
    UpdatedAt,
    DeletedAt,
    SyncSeq,
}

#[derive(DeriveIden)]
enum ChangeLog {
    Table,
    Seq,
    OrganizationId,
    EntityType,
    EntityId,
    Op,
    Version,
    ChangedAt,
    DeviceId,
    ActorUserId,
    PayloadJson,
}

#[derive(DeriveIden)]
enum SyncState {
    Table,
    OrganizationId,
    RemoteUrl,
    LastPulledSeq,
    LastPushedSeq,
    DeviceId,
    LastSyncAt,
    LastError,
}

#[derive(DeriveIden)]
enum SyncConflicts {
    Table,
    Id,
    OrganizationId,
    EntityType,
    EntityId,
    BaseJson,
    LocalJson,
    RemoteJson,
    ConflictFieldsJson,
    Status,
    ResolvedBy,
    ResolvedAt,
    CreatedAt,
}

#[derive(DeriveIden)]
enum SyncBaseSnapshots {
    Table,
    OrganizationId,
    EntityId,
    EntityType,
    PayloadJson,
    SyncVersion,
    CapturedAt,
}

#[derive(DeriveIden)]
enum AiProviders {
    Table,
    Id,
    OrganizationId,
    Name,
    BaseUrl,
    Model,
    ApiKeyEncrypted,
    ApiKeyHint,
    Enabled,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum AiSessions {
    Table,
    Id,
    OrganizationId,
    UserId,
    Title,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum AiMessages {
    Table,
    Id,
    OrganizationId,
    SessionId,
    Role,
    Content,
    ToolCallsJson,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum AiPendingActions {
    Table,
    Id,
    OrganizationId,
    SessionId,
    ToolName,
    ArgsJson,
    PreviewDiffJson,
    Status,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum Settings {
    Table,
    Id,
    Key,
    Scope,
    OrganizationId,
    ValueJson,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum Habits {
    Table,
    Id,
    OrganizationId,
    UserId,
    ProjectId,
    Title,
    Kind,
    CadenceRule,
    Difficulty,
    TargetTime,
    Color,
    Streak,
    BestStreak,
    PositiveCount,
    NegativeCount,
    Archived,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum HabitLogs {
    Table,
    Id,
    OrganizationId,
    HabitId,
    UserId,
    LogDate,
    Direction,
    DeltaXp,
    DeltaHp,
    DeltaCoins,
    Note,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum Rewards {
    Table,
    Id,
    OrganizationId,
    UserId,
    Title,
    Description,
    CostCoins,
    RedeemedCount,
    Color,
    Archived,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}

#[derive(DeriveIden)]
enum GamificationProfiles {
    Table,
    Id,
    OrganizationId,
    UserId,
    Enabled,
    ForgivingMode,
    Level,
    Xp,
    Hp,
    MaxHp,
    Coins,
    TotalFocusXpMinutes,
    StreakFreezeCount,
    LastSettledDate,
    CreatedAt,
    UpdatedAt,
    SyncSeq,
    SyncVersion,
    DeletedAt,
    LastModifiedBy,
    LastDeviceId,
}
