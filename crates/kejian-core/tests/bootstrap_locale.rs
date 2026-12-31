//! 验证单机引导默认空间名（去掉 `'s Organization`）、默认币种与存量旧库自动迁移。

use kejian_core::backend::KejianBackend;
use kejian_core::entities::organizations;
use sea_orm::{ActiveModelTrait, Set};

#[tokio::test]
async fn bootstrap_uses_clean_org_name_and_locale_currency() {
    let backend = KejianBackend::connect("sqlite::memory:", "test-locale-dev")
        .await
        .expect("connect");

    // 1. 新建本地用户：无 `'s Organization` 后缀，默认跟随简体中文为 CNY
    let (_user, org) = backend
        .bootstrap_local_user_with_locale("本地用户", "local@example.test", "local-pass", Some("CNY"))
        .await
        .expect("bootstrap");
    assert_eq!(org.name, "本地用户");
    assert_eq!(org.currency, "CNY");
    assert_eq!(org.currency_format, "symbol-before");

    // 2. 模拟存量旧库遗留的 `'s Organization` + 默认 `EUR`
    let mut legacy: organizations::ActiveModel = org.clone().into();
    legacy = legacy.reset_all();
    legacy.name = Set("本地用户's Organization".into());
    legacy.currency = Set("EUR".into());
    let legacy = legacy.update(backend.db()).await.expect("simulate legacy");
    assert_eq!(legacy.name, "本地用户's Organization");
    assert_eq!(legacy.currency, "EUR");

    // 再次 bootstrap 自动平滑修复
    let (_user2, fixed) = backend
        .bootstrap_local_user_with_locale("本地用户", "local@example.test", "local-pass", Some("CNY"))
        .await
        .expect("re-bootstrap");
    assert_eq!(fixed.name, "本地用户");
    assert_eq!(fixed.currency, "CNY");

    // 3. 用户显式手动选择 EUR 后，再次 bootstrap 不得被覆盖回 CNY
    let manual = backend
        .set_org_currency(fixed.id, "EUR", true)
        .await
        .expect("set manual EUR");
    assert_eq!(manual.currency, "EUR");

    let (_user3, kept) = backend
        .bootstrap_local_user_with_locale("本地用户", "local@example.test", "local-pass", Some("CNY"))
        .await
        .expect("bootstrap keeps manual currency");
    assert_eq!(kept.currency, "EUR");

    // 4. 恢复跟随系统语言后再次 bootstrap 会更新为系统语言币种
    let _ = backend
        .set_org_currency(fixed.id, "EUR", false)
        .await
        .expect("unmark customized");
    let (_user4, auto_fixed) = backend
        .bootstrap_local_user_with_locale("本地用户", "local@example.test", "local-pass", Some("CNY"))
        .await
        .expect("bootstrap auto-updates");
    assert_eq!(auto_fixed.currency, "CNY");
}

#[tokio::test]
async fn bootstrap_strips_empty_prefix_legacy_org_name_to_personal_space() {
    let backend = KejianBackend::connect("sqlite::memory:", "test-empty-org")
        .await
        .expect("connect");
    let (_user, org) = backend
        .bootstrap_local_user_with_locale("   ", "empty@example.test", "local-pass", Some("CNY"))
        .await
        .expect("bootstrap empty");
    assert_eq!(org.name, "个人空间");
    assert_eq!(org.currency, "CNY");

    let mut legacy: organizations::ActiveModel = org.into();
    legacy = legacy.reset_all();
    legacy.name = Set("'s Organization".into());
    legacy.update(backend.db()).await.expect("simulate empty legacy");

    let (_user2, fixed) = backend
        .bootstrap_local_user_with_locale("   ", "empty@example.test", "local-pass", Some("CNY"))
        .await
        .expect("re-bootstrap empty");
    assert_eq!(fixed.name, "个人空间");
}
