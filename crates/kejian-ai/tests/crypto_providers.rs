use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sea_orm::EntityTrait;
use kejian_ai::contracts::UpsertProviderInput;
use kejian_ai::crypto::{make_hint, open_api_key_with, seal_api_key_with};
use kejian_ai::providers::{delete_provider, list_providers, upsert_provider, validate_base_url};
use kejian_core::backend::KejianBackend;
use kejian_core::db_enums::Role;
use kejian_core::entities::ai_providers;
use kejian_core::error::KejianError;

#[test]
fn seal_open_roundtrip_and_unique_nonces() {
    let master = b"unit-test-master-key-0123456789";
    let secret = "sk-test-1234567890abcdef";
    let c1 = seal_api_key_with(master, secret).expect("seal 1");
    let c2 = seal_api_key_with(master, secret).expect("seal 2");
    assert!(c1.starts_with("v1:"));
    assert!(c2.starts_with("v1:"));
    assert_ne!(c1, c2, "fresh random nonce must produce distinct ciphertexts");
    assert!(!c1.contains(secret), "ciphertext must never contain plaintext");
    assert_eq!(open_api_key_with(master, &c1).expect("open 1"), secret);
    assert_eq!(open_api_key_with(master, &c2).expect("open 2"), secret);
}

#[test]
fn wrong_key_and_tampered_mac_rejected() {
    let master = b"correct-master-key";
    let secret = "sk-super-secret-value-xyz9";
    let sealed = seal_api_key_with(master, secret).expect("seal");

    let err_wrong = open_api_key_with(b"wrong-master-key", &sealed).unwrap_err();
    assert!(!err_wrong.to_string().contains(secret));

    let mut raw = BASE64
        .decode(sealed.strip_prefix("v1:").expect("v1 prefix"))
        .expect("base64");
    // Flip a ciphertext byte.
    raw[16] ^= 0x01;
    let tampered_ct = format!("v1:{}", BASE64.encode(&raw));
    let err_ct = open_api_key_with(master, &tampered_ct).unwrap_err();
    assert!(!err_ct.to_string().contains(secret));

    // Flip a tag byte.
    raw[16] ^= 0x01;
    let last = raw.len() - 1;
    raw[last] ^= 0x80;
    let tampered_tag = format!("v1:{}", BASE64.encode(&raw));
    assert!(open_api_key_with(master, &tampered_tag).is_err());

    // Reject unknown version prefix and truncation.
    assert!(open_api_key_with(master, "plain:sk-1234").is_err());
    assert!(open_api_key_with(master, "v1:AAAA").is_err());
}

#[test]
fn hint_redaction_never_exposes_full_key() {
    assert_eq!(make_hint("sk-1234567890abcdef"), "sk-…cdef");
    assert_eq!(make_hint("tok-1234567890wxyz"), "…wxyz");
    assert_eq!(make_hint("abcd"), "••••");
    let medium = make_hint("sk-1234");
    assert!(!medium.contains("sk-1234"));
    assert!(medium.starts_with('…'));
    for key in [
        "sk-1234567890abcdef",
        "sk-abc",
        "12345678",
        "short",
        "a",
    ] {
        let hint = make_hint(key);
        assert!(!hint.contains(key), "hint leaked full key for {key}");
    }
}

#[test]
fn url_validation_rejects_non_http_schemes() {
    assert_eq!(
        validate_base_url("http://127.0.0.1:11434/v1/").unwrap(),
        "http://127.0.0.1:11434/v1"
    );
    assert_eq!(
        validate_base_url("https://api.openai.com/v1").unwrap(),
        "https://api.openai.com/v1"
    );
    assert!(validate_base_url("file:///etc/passwd").is_err());
    assert!(validate_base_url("ftp://example.com/v1").is_err());
    assert!(validate_base_url("not-a-url").is_err());
}

#[tokio::test]
async fn providers_crud_redacts_api_key_and_enforces_org_scope() {
    let backend = KejianBackend::connect_memory().await.expect("memory db");
    let db = backend.db();
    kejian_ai::crypto::init_ephemeral_master_key();
    let (owner, org) = backend
        .bootstrap_local_user("Alice", "alice@example.com", "pw123456")
        .await
        .expect("owner");
    let bob = backend
        .repos()
        .register_user("Bob", "bob@example.com", "pw123456", "UTC", "monday", true)
        .await
        .expect("bob");
    backend
        .repos()
        .add_member(&bob, org.id, Role::Employee)
        .await
        .expect("bob member");
    let eve = backend
        .repos()
        .register_user("Eve", "eve@example.com", "pw123456", "UTC", "monday", true)
        .await
        .expect("eve");

    let secret = "sk-provider-secret-9876543210";
    let created = upsert_provider(
        db,
        owner.id,
        UpsertProviderInput {
            id: None,
            organization_id: Some(org.id),
            name: "Local Test".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "test-model".into(),
            api_key: Some(secret.into()),
            enabled: true,
        },
        "dev-test",
    )
    .await
    .expect("create provider");

    assert!(created.has_api_key);
    assert_eq!(created.api_key_hint.as_deref(), Some("sk-…3210"));
    let view_json = serde_json::to_string(&created).expect("serialize view");
    assert!(!view_json.contains(secret));

    // Stored column must be encrypted envelope, never plaintext.
    let raw_row = ai_providers::Entity::find_by_id(created.id)
        .one(db)
        .await
        .expect("query")
        .expect("exists");
    let enc = raw_row.api_key_encrypted.expect("encrypted");
    assert!(enc.starts_with("v1:"));
    assert!(!enc.contains(secret));

    // api_key = None preserves existing encrypted key.
    let updated = upsert_provider(
        db,
        owner.id,
        UpsertProviderInput {
            id: Some(created.id),
            organization_id: Some(org.id),
            name: "Renamed".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "test-model-2".into(),
            api_key: None,
            enabled: true,
        },
        "dev-test",
    )
    .await
    .expect("update keep key");
    assert!(updated.has_api_key);
    assert_eq!(updated.api_key_hint.as_deref(), Some("sk-…3210"));

    // Employee can view org providers, cannot mutate them.
    let visible = list_providers(db, Some(org.id), bob.id).await.expect("bob list");
    assert_eq!(visible.len(), 1);
    let err_emp = upsert_provider(
        db,
        bob.id,
        UpsertProviderInput {
            id: Some(created.id),
            organization_id: Some(org.id),
            name: "Hijack".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "m".into(),
            api_key: None,
            enabled: true,
        },
        "dev-test",
    )
    .await
    .unwrap_err();
    assert!(matches!(err_emp, KejianError::Forbidden(_)));

    // Non-member cannot list org providers.
    let err_non_member = list_providers(db, Some(org.id), eve.id).await.unwrap_err();
    assert!(matches!(err_non_member, KejianError::Forbidden(_)));

    // api_key = Some("") clears the stored key.
    let cleared = upsert_provider(
        db,
        owner.id,
        UpsertProviderInput {
            id: Some(created.id),
            organization_id: Some(org.id),
            name: "Renamed".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "test-model-2".into(),
            api_key: Some(String::new()),
            enabled: true,
        },
        "dev-test",
    )
    .await
    .expect("clear key");
    assert!(!cleared.has_api_key);
    assert!(cleared.api_key_hint.is_none());

    // Soft delete removes provider from listing.
    delete_provider(db, created.id, Some(org.id), owner.id, "dev-test")
        .await
        .expect("delete");
    assert!(
        list_providers(db, Some(org.id), owner.id)
            .await
            .expect("list after delete")
            .is_empty()
    );
}

#[tokio::test]
async fn personal_provider_isolated_to_owner() {
    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
    let db = backend.db();
    let (alice, org) = backend
        .bootstrap_local_user("Alice", "p-alice@example.com", "pw123456")
        .await
        .expect("bootstrap alice");
    let repos = backend.repos();
    let bob = repos
        .register_user("Bob", "p-bob@example.com", "pw123456", "UTC", "monday", true)
        .await
        .expect("register bob");
    repos
        .add_member(&bob, org.id, Role::Admin)
        .await
        .expect("add bob");

    let personal = upsert_provider(
        db,
        alice.id,
        UpsertProviderInput {
            id: None,
            organization_id: None,
            name: "Alice Local LLM".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "local".into(),
            api_key: Some("sk-alice-private-key-9999".into()),
            enabled: true,
        },
        "dev-alice",
    )
    .await
    .expect("create personal provider");

    assert_eq!(
        list_providers(db, None, alice.id).await.unwrap().len(),
        1
    );
    assert!(
        list_providers(db, None, bob.id).await.unwrap().is_empty(),
        "bob must not see alice's personal provider"
    );
    assert!(
        kejian_ai::providers::list_available_providers(db, org.id, bob.id)
            .await
            .unwrap()
            .is_empty(),
        "bob's available providers must exclude alice's personal provider"
    );
    assert!(matches!(
        kejian_ai::providers::get_provider_view(db, personal.id, None, bob.id)
            .await
            .unwrap_err(),
        KejianError::NotFound(_)
    ));
    assert!(matches!(
        delete_provider(db, personal.id, None, bob.id, "dev-bob")
            .await
            .unwrap_err(),
        KejianError::Forbidden(_)
    ));
}

#[tokio::test]
async fn recover_stale_executing_resets_only_old_rows() {
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};
    use kejian_core::entities::ai_pending_actions;

    let backend = KejianBackend::connect_memory().await.expect("memory db");
    let db = backend.db();
    let (alice, org) = backend
        .bootstrap_local_user("Alice", "stale@example.com", "pw123456")
        .await
        .expect("bootstrap");
    let session = kejian_ai::pending::ensure_session(db, org.id, alice.id, None, "Test", "dev")
        .await
        .expect("session");

    let old_id = uuid::Uuid::new_v4();
    let fresh_id = uuid::Uuid::new_v4();
    let now = chrono::Utc::now().naive_utc();
    let stale_ts = now - chrono::Duration::minutes(10);

    for (id, ts) in [(old_id, stale_ts), (fresh_id, now)] {
        ai_pending_actions::ActiveModel {
            id: Set(id),
            organization_id: Set(org.id),
            session_id: Set(session.id),
            tool_name: Set("create_task".into()),
            args_json: Set(serde_json::json!({"name": "x"})),
            preview_diff_json: Set(serde_json::json!({})),
            status: Set("executing".into()),
            created_at: Set(Some(ts)),
            updated_at: Set(Some(ts)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(alice.id)),
            last_device_id: Set(Some("dev".into())),
        }
        .insert(db)
        .await
        .expect("insert executing action");
    }

    let recovered = kejian_ai::pending::recover_stale_executing(db, org.id)
        .await
        .expect("recover");
    assert_eq!(recovered, 1);

    let old_row = ai_pending_actions::Entity::find_by_id(old_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let fresh_row = ai_pending_actions::Entity::find_by_id(fresh_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old_row.status, "pending");
    assert_eq!(fresh_row.status, "executing");
}

#[test]
fn corrupt_master_key_file_rejected_without_overwrite() {
    let dir = std::env::temp_dir().join(format!("kejian-key-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key_path = dir.join("master.key");
    std::fs::write(&key_path, b"short").unwrap();

    let err = kejian_ai::crypto::load_or_create_key_file(&key_path).unwrap_err();
    assert!(
        err.to_string().contains("corrupted"),
        "unexpected error: {err}"
    );
    assert_eq!(
        std::fs::read(&key_path).unwrap(),
        b"short",
        "must never overwrite a corrupted master key file"
    );

    // 正常原子创建并复用同一随机密钥
    let fresh_path = dir.join("fresh.key");
    let k1 = kejian_ai::crypto::load_or_create_key_file(&fresh_path).unwrap();
    let k2 = kejian_ai::crypto::load_or_create_key_file(&fresh_path).unwrap();
    assert_eq!(k1.len(), 32);
    assert_eq!(k1, k2);

    let _ = std::fs::remove_dir_all(&dir);
}
