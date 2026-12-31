//! RBAC 角色与权限表（`solidtime/rust/src/permissions.rs` 迁入，纯函数无 IO）。
//!
//! 来源：app/Service/PermissionStore.rs（Phase A draft）全量角色/权限矩阵 +
//! CurrencyService 子集（货币名/符号）。

use crate::db_enums::Role;
use crate::error::{KejianError, KejianResult};

pub struct RoleDefinition {
    pub name: &'static str,
    pub permissions: &'static [&'static str],
    pub description: &'static str,
}

pub fn role_definitions() -> [(&'static str, RoleDefinition); 5] {
    [
        (
            "owner",
            RoleDefinition {
                name: "Owner",
                permissions: &[
                    "charts:view:own", "charts:view:all",
                    "projects:view", "projects:view:all", "projects:create", "projects:update", "projects:delete",
                    "project-members:view", "project-members:create", "project-members:update", "project-members:delete",
                    "tasks:view", "tasks:view:all", "tasks:create", "tasks:create:all", "tasks:update", "tasks:update:all", "tasks:delete", "tasks:delete:all",
                    "time-entries:view:all", "time-entries:create:all", "time-entries:update:all", "time-entries:delete:all",
                    "time-entries:view:own", "time-entries:create:own", "time-entries:update:own", "time-entries:delete:own",
                    "tags:view", "tags:create", "tags:update", "tags:delete",
                    "clients:view", "clients:view:all", "clients:create", "clients:update", "clients:delete",
                    "organizations:view", "organizations:update", "organizations:delete",
                    "import", "export",
                    "invitations:view", "invitations:create", "invitations:resend", "invitations:remove",
                    "members:view", "members:invite-placeholder", "members:change-ownership", "members:make-placeholder", "members:merge-into", "members:update", "members:delete",
                    "billing",
                    "reports:view", "reports:create", "reports:update", "reports:delete",
                    "invoices:view", "invoices:create", "invoices:update", "invoices:download", "invoices:delete",
                    "invoice-settings:view", "invoice-settings:update",
                ],
                description: "Owner users can perform any action. There is only one owner per organization.",
            },
        ),
        (
            "admin",
            RoleDefinition {
                name: "Administrator",
                permissions: &[
                    "charts:view:own", "charts:view:all",
                    "projects:view", "projects:view:all", "projects:create", "projects:update", "projects:delete",
                    "project-members:view", "project-members:create", "project-members:update", "project-members:delete",
                    "tasks:view", "tasks:view:all", "tasks:create", "tasks:create:all", "tasks:update", "tasks:update:all", "tasks:delete", "tasks:delete:all",
                    "time-entries:view:all", "time-entries:create:all", "time-entries:update:all", "time-entries:delete:all",
                    "time-entries:view:own", "time-entries:create:own", "time-entries:update:own", "time-entries:delete:own",
                    "tags:view", "tags:create", "tags:update", "tags:delete",
                    "clients:view", "clients:view:all", "clients:create", "clients:update", "clients:delete",
                    "organizations:view", "organizations:update",
                    "import", "export",
                    "invitations:view", "invitations:create", "invitations:resend", "invitations:remove",
                    "members:view", "members:invite-placeholder", "members:make-placeholder", "members:merge-into", "members:delete", "members:update",
                    "reports:view", "reports:create", "reports:update", "reports:delete",
                    "invoices:view", "invoices:create", "invoices:update", "invoices:download", "invoices:delete",
                    "invoice-settings:view", "invoice-settings:update",
                ],
                description: "Administrator users can perform any action, except accessing the billing dashboard.",
            },
        ),
        (
            "manager",
            RoleDefinition {
                name: "Manager",
                permissions: &[
                    "charts:view:own", "charts:view:all",
                    "projects:view", "projects:view:all", "projects:create", "projects:update", "projects:delete",
                    "project-members:view", "project-members:create", "project-members:update", "project-members:delete",
                    "tasks:view", "tasks:view:all", "tasks:create", "tasks:create:all", "tasks:update", "tasks:update:all", "tasks:delete", "tasks:delete:all",
                    "time-entries:view:all", "time-entries:create:all", "time-entries:update:all", "time-entries:delete:all",
                    "time-entries:view:own", "time-entries:create:own", "time-entries:update:own", "time-entries:delete:own",
                    "tags:view", "tags:create", "tags:update", "tags:delete",
                    "clients:view", "clients:view:all", "clients:create", "clients:update", "clients:delete",
                    "organizations:view",
                    "invitations:view", "members:view",
                    "reports:view", "reports:create", "reports:update", "reports:delete",
                    "invoices:view", "invoices:create", "invoices:update", "invoices:download", "invoices:delete",
                    "invoice-settings:view", "invoice-settings:update",
                ],
                description: "Managers have full access to all projects, time entries, etc. but cannot manage the organization (add/remove member, edit the organization, etc.).",
            },
        ),
        (
            "employee",
            RoleDefinition {
                name: "Employee",
                permissions: &[
                    "charts:view:own",
                    "projects:view",
                    "tags:view",
                    "tasks:view",
                    "clients:view",
                    "time-entries:view:own", "time-entries:create:own", "time-entries:update:own", "time-entries:delete:own",
                    "organizations:view",
                ],
                description: "Employees have the ability to read, create, and update their own time entries; they can see the projects they are members of and the clients they are assigned to.",
            },
        ),
        (
            "placeholder",
            RoleDefinition {
                name: "Placeholder",
                permissions: &[],
                description: "Placeholders are used for importing data. They cannot log in and have no permissions.",
            },
        ),
    ]
}

pub fn permissions_for_role(role: &str) -> Vec<&'static str> {
    role_definitions()
        .into_iter()
        .find(|(key, _)| *key == role)
        .map(|(_, def)| def.permissions.to_vec())
        .unwrap_or_default()
}

/// PHP getPermissionsByUser(): role permissions, extended with task
/// management for employees when the organization allows it.
pub fn permissions_for_member(role: Role, employees_can_manage_tasks: bool) -> Vec<String> {
    let mut permissions: Vec<String> = permissions_for_role(role.value())
        .into_iter()
        .map(String::from)
        .collect();
    if role == Role::Employee && employees_can_manage_tasks {
        permissions.extend(
            ["tasks:create", "tasks:update", "tasks:delete"]
                .iter()
                .map(|s| s.to_string()),
        );
    }
    permissions
}

pub fn has_permission(permissions: &[String], permission: &str) -> bool {
    permissions.iter().any(|p| p == permission)
}

/// 权限断言（越权 → `KejianError::Forbidden`）。`KejianBackend` / `ToolRegistry`
/// 的统一守卫。
pub fn require_permission(
    permissions: &[String],
    permission: &str,
) -> KejianResult<()> {
    if has_permission(permissions, permission) {
        Ok(())
    } else {
        Err(KejianError::Forbidden(format!("缺少权限：{permission}")))
    }
}

/// CurrencyService subset (self-hosted): common ISO-4217 names, matching the
/// currencies list served by /api/v1/currencies.
pub fn currency_name(code: &str) -> &'static str {
    match code {
        "EUR" => "Euro",
        "USD" => "US Dollar",
        "GBP" => "Pound Sterling",
        "CHF" => "Swiss Franc",
        "JPY" => "Yen",
        "CNY" => "Yuan Renminbi",
        "SEK" => "Swedish Krona",
        "NOK" => "Norwegian Krone",
        "DKK" => "Danish Krone",
        "PLN" => "Zloty",
        "CZK" => "Czech Koruna",
        "INR" => "Indian Rupee",
        "AUD" => "Australian Dollar",
        "CAD" => "Canadian Dollar",
        "BRL" => "Brazilian Real",
        _ => "",
    }
}

/// 支持的常用 ISO-4217 币种（代码、中文名）。
pub const SUPPORTED_CURRENCIES: &[(&str, &str)] = &[
    ("CNY", "人民币"),
    ("USD", "美元"),
    ("EUR", "欧元"),
    ("HKD", "港币"),
    ("TWD", "新台币"),
    ("JPY", "日元"),
    ("GBP", "英镑"),
    ("KRW", "韩元"),
    ("CHF", "瑞士法郎"),
    ("AUD", "澳元"),
    ("CAD", "加元"),
    ("SGD", "新加坡元"),
];

/// ISO-4217 币种代码对应的中文显示名。
pub fn currency_label_zh(code: &str) -> &'static str {
    match code.trim().to_ascii_uppercase().as_str() {
        "CNY" => "人民币",
        "USD" => "美元",
        "EUR" => "欧元",
        "HKD" => "港币",
        "TWD" => "新台币",
        "JPY" => "日元",
        "GBP" => "英镑",
        "KRW" => "韩元",
        "CHF" => "瑞士法郎",
        "AUD" => "澳元",
        "CAD" => "加元",
        "SGD" => "新加坡元",
        "INR" => "印度卢比",
        "BRL" => "巴西雷亚尔",
        "RUB" => "俄罗斯卢布",
        _ => "其他币种",
    }
}

/// 根据 BCP-47 / POSIX 语言区域标签推导默认币种（空串或未知标签默认跟随简体中文为 CNY）。
pub fn currency_for_locale(locale: &str) -> &'static str {
    let cleaned = locale
        .trim()
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .replace('_', "-")
        .to_ascii_lowercase();
    if cleaned.is_empty() || cleaned == "c" || cleaned == "posix" {
        return "CNY";
    }
    if cleaned.starts_with("zh-tw") || cleaned.starts_with("zh-hant-tw") {
        return "TWD";
    }
    if cleaned.starts_with("zh-hk")
        || cleaned.starts_with("zh-mo")
        || cleaned.starts_with("zh-hant-hk")
        || cleaned.starts_with("zh-hant-mo")
    {
        return "HKD";
    }
    if cleaned == "zh"
        || cleaned.starts_with("zh-cn")
        || cleaned.starts_with("zh-hans")
        || cleaned.starts_with("zh-sg")
    {
        return "CNY";
    }
    if cleaned == "ja" || cleaned.starts_with("ja-") {
        return "JPY";
    }
    if cleaned == "ko" || cleaned.starts_with("ko-") {
        return "KRW";
    }
    if cleaned.ends_with("-ch") || cleaned.contains("-ch-") {
        return "CHF";
    }
    if cleaned.starts_with("pt-br") {
        return "BRL";
    }
    if cleaned == "ru" || cleaned.starts_with("ru-") {
        return "RUB";
    }
    if cleaned.starts_with("en-gb") {
        return "GBP";
    }
    if cleaned.starts_with("en-au") {
        return "AUD";
    }
    if cleaned.starts_with("en-ca") || cleaned.starts_with("fr-ca") {
        return "CAD";
    }
    if cleaned.starts_with("en-in") || cleaned == "hi" || cleaned.starts_with("hi-") {
        return "INR";
    }
    if cleaned.starts_with("en-sg") {
        return "SGD";
    }
    if cleaned == "en" || cleaned.starts_with("en-") {
        return "USD";
    }
    let primary = cleaned.split('-').next().unwrap_or("");
    if matches!(
        primary,
        "de" | "fr" | "es" | "it" | "nl" | "pt" | "fi" | "el" | "sk" | "sl" | "et" | "lv" | "lt"
    ) {
        return "EUR";
    }
    "CNY"
}

/// 从环境变量探测系统语言标签（依次读取 `LC_ALL`、`LC_MESSAGES`、`LANG`、`LANGUAGE`）。
pub fn detect_env_locale() -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        if let Ok(raw) = std::env::var(var) {
            let first = raw.split(':').next().unwrap_or("").trim();
            if first.is_empty() {
                continue;
            }
            let base = first.split(['.', '@']).next().unwrap_or("").trim();
            if !base.is_empty()
                && !base.eq_ignore_ascii_case("c")
                && !base.eq_ignore_ascii_case("posix")
            {
                return Some(first.to_string());
            }
        }
    }
    None
}

/// 根据环境变量语言探测默认币种（无有效环境变量时回退 `"CNY"`）。
pub fn default_currency_for_env_locale() -> &'static str {
    detect_env_locale()
        .as_deref()
        .map(currency_for_locale)
        .unwrap_or("CNY")
}

/// CurrencyService subset (self-hosted): common ISO-4217 symbols; the code
/// itself is the fallback (PHP behavior).
pub fn currency_symbol(code: &str) -> String {
    match code {
        "USD" => "$", "EUR" => "€", "GBP" => "£", "JPY" => "¥", "CNY" => "¥",
        "CHF" => "CHF", "SEK" | "NOK" | "DKK" | "ISK" | "CZK" => "kr",
        "INR" => "₹", "RUB" => "₽", "BRL" => "R$", "PLN" => "zł",
        "HKD" => "HK$", "TWD" => "NT$", "KRW" => "₩",
        "AUD" => "A$", "CAD" => "C$", "SGD" => "S$", "NZD" => "$",
        _ => return code.to_string(),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_has_all_employee_permissions() {
        let owner = permissions_for_member(Role::Owner, false);
        let employee = permissions_for_member(Role::Employee, false);
        for p in &employee {
            assert!(owner.contains(p), "owner missing {p}");
        }
        assert!(has_permission(&owner, "organizations:delete"));
        assert!(!has_permission(&employee, "organizations:delete"));
    }

    #[test]
    fn employee_task_grant_respects_org_flag() {
        let off = permissions_for_member(Role::Employee, false);
        let on = permissions_for_member(Role::Employee, true);
        assert!(!has_permission(&off, "tasks:create"));
        assert!(has_permission(&on, "tasks:create"));
    }

    #[test]
    fn require_permission_maps_to_forbidden() {
        let employee = permissions_for_member(Role::Employee, false);
        assert!(require_permission(&employee, "time-entries:create:own").is_ok());
        let err = require_permission(&employee, "members:delete").unwrap_err();
        assert_eq!(err.http_status(), 403);
    }

    #[test]
    fn currency_helpers() {
        assert_eq!(currency_name("CNY"), "Yuan Renminbi");
        assert_eq!(currency_symbol("EUR"), "€");
        assert_eq!(currency_symbol("HKD"), "HK$");
        assert_eq!(currency_symbol("TWD"), "NT$");
        assert_eq!(currency_symbol("KRW"), "₩");
        assert_eq!(currency_symbol("AUD"), "A$");
        assert_eq!(currency_symbol("CAD"), "C$");
        assert_eq!(currency_symbol("SGD"), "S$");
        assert_eq!(currency_symbol("XYZ"), "XYZ");
        assert_eq!(currency_label_zh("CNY"), "人民币");
        assert_eq!(currency_label_zh("USD"), "美元");
        assert_eq!(currency_label_zh("XYZ"), "其他币种");
    }

    #[test]
    fn currency_for_locale_covers_major_regions() {
        assert_eq!(currency_for_locale(""), "CNY");
        assert_eq!(currency_for_locale("C"), "CNY");
        assert_eq!(currency_for_locale("POSIX"), "CNY");
        assert_eq!(currency_for_locale("zh_CN.UTF-8"), "CNY");
        assert_eq!(currency_for_locale("zh-Hans-CN"), "CNY");
        assert_eq!(currency_for_locale("zh-SG"), "CNY");
        assert_eq!(currency_for_locale("zh-TW"), "TWD");
        assert_eq!(currency_for_locale("zh-Hant-TW"), "TWD");
        assert_eq!(currency_for_locale("zh-HK"), "HKD");
        assert_eq!(currency_for_locale("zh_MO.UTF-8"), "HKD");
        assert_eq!(currency_for_locale("ja_JP.UTF-8"), "JPY");
        assert_eq!(currency_for_locale("ko-KR"), "KRW");
        assert_eq!(currency_for_locale("en_US.UTF-8"), "USD");
        assert_eq!(currency_for_locale("en"), "USD");
        assert_eq!(currency_for_locale("en-GB"), "GBP");
        assert_eq!(currency_for_locale("en-AU"), "AUD");
        assert_eq!(currency_for_locale("en-CA"), "CAD");
        assert_eq!(currency_for_locale("fr-CA"), "CAD");
        assert_eq!(currency_for_locale("en-IN"), "INR");
        assert_eq!(currency_for_locale("en-SG"), "SGD");
        assert_eq!(currency_for_locale("de-CH"), "CHF");
        assert_eq!(currency_for_locale("pt-BR"), "BRL");
        assert_eq!(currency_for_locale("ru-RU"), "RUB");
        assert_eq!(currency_for_locale("de_DE.UTF-8"), "EUR");
        assert_eq!(currency_for_locale("fr-FR"), "EUR");
        assert_eq!(currency_for_locale("es-ES"), "EUR");
        assert_eq!(currency_for_locale("unknown-XX"), "CNY");
    }
}
