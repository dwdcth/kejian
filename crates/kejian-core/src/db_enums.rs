//! 数据库值域枚举（从 `solidtime/rust/src/enums.rs` 迁入）。
//!
//! 与冻结契约 `enums.rs`（`TaskStatus`/`NoteVisibility`/`EntityType`/`DepType`/
//! `ConflictStatus`/`NoteFormat`）**不同**：这里放的是 solidtime 原生表列的
//! 值域（`members.role`、`time_entries.type`、周起始、聚合分组键），M0 冻结
//! 契约不可改，故独立成模块。

use serde::{Deserialize, Serialize};
use std::fmt;

/// `time_entries.type`：`work | break`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TimeEntryType {
    #[serde(rename = "work")]
    Work,
    #[serde(rename = "break")]
    Break,
}

impl TimeEntryType {
    pub fn value(&self) -> &'static str {
        match self {
            TimeEntryType::Work => "work",
            TimeEntryType::Break => "break",
        }
    }

    pub fn from_value(s: &str) -> Option<Self> {
        match s {
            "work" => Some(TimeEntryType::Work),
            "break" => Some(TimeEntryType::Break),
            _ => None,
        }
    }
}

impl fmt::Display for TimeEntryType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.value())
    }
}

/// `members.role` / 邀请角色：owner/admin/manager/employee/placeholder。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Role {
    #[serde(rename = "owner")]
    Owner,
    #[serde(rename = "admin")]
    Admin,
    #[serde(rename = "manager")]
    Manager,
    #[serde(rename = "employee")]
    Employee,
    #[serde(rename = "placeholder")]
    Placeholder,
}

impl Role {
    pub fn value(&self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Admin => "admin",
            Role::Manager => "manager",
            Role::Employee => "employee",
            Role::Placeholder => "placeholder",
        }
    }

    pub fn from_value(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Role::Owner),
            "admin" => Some(Role::Admin),
            "manager" => Some(Role::Manager),
            "employee" => Some(Role::Employee),
            "placeholder" => Some(Role::Placeholder),
            _ => None,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.value())
    }
}

/// 周起始（`users.week_start`、报表周分组）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WeekdayEnum {
    #[serde(rename = "monday")]
    Monday,
    #[serde(rename = "tuesday")]
    Tuesday,
    #[serde(rename = "wednesday")]
    Wednesday,
    #[serde(rename = "thursday")]
    Thursday,
    #[serde(rename = "friday")]
    Friday,
    #[serde(rename = "saturday")]
    Saturday,
    #[serde(rename = "sunday")]
    Sunday,
}

impl WeekdayEnum {
    pub fn value(&self) -> &'static str {
        match self {
            WeekdayEnum::Monday => "monday",
            WeekdayEnum::Tuesday => "tuesday",
            WeekdayEnum::Wednesday => "wednesday",
            WeekdayEnum::Thursday => "thursday",
            WeekdayEnum::Friday => "friday",
            WeekdayEnum::Saturday => "saturday",
            WeekdayEnum::Sunday => "sunday",
        }
    }

    pub fn from_value(s: &str) -> Option<Self> {
        Some(match s {
            "monday" => WeekdayEnum::Monday,
            "tuesday" => WeekdayEnum::Tuesday,
            "wednesday" => WeekdayEnum::Wednesday,
            "thursday" => WeekdayEnum::Thursday,
            "friday" => WeekdayEnum::Friday,
            "saturday" => WeekdayEnum::Saturday,
            "sunday" => WeekdayEnum::Sunday,
            _ => return None,
        })
    }

    /// Carbon uses PHP date('w') numbering: Sunday = 0, Monday = 1, ...
    pub fn carbon_week_day(&self) -> u32 {
        match self {
            WeekdayEnum::Sunday => 0,
            WeekdayEnum::Monday => 1,
            WeekdayEnum::Tuesday => 2,
            WeekdayEnum::Wednesday => 3,
            WeekdayEnum::Thursday => 4,
            WeekdayEnum::Friday => 5,
            WeekdayEnum::Saturday => 6,
        }
    }
}

/// 时间聚合分组键（`TimeEntryAggregationService`；12 键全量保留）。
pub mod time_entry_aggregation_type {
    /// 时间型分组键（可做 gap 填充）。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TimeEntryAggregationTypeInterval {
        Day,
        Week,
        Month,
        Year,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TimeEntryAggregationType {
        Day,
        Week,
        Month,
        Year,
        User,
        Project,
        Task,
        Client,
        Billable,
        Description,
        Tag,
        Type,
    }

    impl TimeEntryAggregationType {
        pub fn value(&self) -> &'static str {
            use TimeEntryAggregationType as T;
            match self {
                T::Day => "day",
                T::Week => "week",
                T::Month => "month",
                T::Year => "year",
                T::User => "user",
                T::Project => "project",
                T::Task => "task",
                T::Client => "client",
                T::Billable => "billable",
                T::Description => "description",
                T::Tag => "tag",
                T::Type => "type",
            }
        }

        pub fn from_value(s: &str) -> Option<Self> {
            use TimeEntryAggregationType as T;
            Some(match s {
                "day" => T::Day,
                "week" => T::Week,
                "month" => T::Month,
                "year" => T::Year,
                "user" => T::User,
                "project" => T::Project,
                "task" => T::Task,
                "client" => T::Client,
                "billable" => T::Billable,
                "description" => T::Description,
                "tag" => T::Tag,
                "type" => T::Type,
                _ => return None,
            })
        }

        pub fn to_interval(&self) -> Option<TimeEntryAggregationTypeInterval> {
            use TimeEntryAggregationType as T;
            use TimeEntryAggregationTypeInterval as I;
            match self {
                T::Day => Some(I::Day),
                T::Week => Some(I::Week),
                T::Month => Some(I::Month),
                T::Year => Some(I::Year),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_and_type_roundtrip() {
        for r in [
            Role::Owner,
            Role::Admin,
            Role::Manager,
            Role::Employee,
            Role::Placeholder,
        ] {
            assert_eq!(Role::from_value(r.value()), Some(r));
        }
        for t in [TimeEntryType::Work, TimeEntryType::Break] {
            assert_eq!(TimeEntryType::from_value(t.value()), Some(t));
        }
        assert_eq!(Role::from_value("nope"), None);
    }

    #[test]
    fn weekday_carbon_numbering() {
        assert_eq!(WeekdayEnum::Sunday.carbon_week_day(), 0);
        assert_eq!(WeekdayEnum::Monday.carbon_week_day(), 1);
        assert_eq!(WeekdayEnum::Saturday.carbon_week_day(), 6);
    }
}
