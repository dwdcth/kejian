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

/// CurrencyService subset (self-hosted): common ISO-4217 symbols; the code
/// itself is the fallback (PHP behavior).
pub fn currency_symbol(code: &str) -> String {
    match code {
        "USD" => "$", "EUR" => "€", "GBP" => "£", "JPY" => "¥", "CNY" => "¥",
        "CHF" => "CHF", "SEK" | "NOK" | "DKK" | "ISK" | "CZK" => "kr",
        "INR" => "₹", "RUB" => "₽", "BRL" => "R$", "PLN" => "zł",
        "AUD" | "CAD" | "NZD" | "SGD" | "HKD" => "$",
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
        assert_eq!(currency_symbol("XYZ"), "XYZ");
    }
}
