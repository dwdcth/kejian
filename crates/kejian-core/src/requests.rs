//! 请求 DTO 与校验（`solidtime/rust/src/requests.rs` 迁入；JSON 资源构造
//! 移至 `resources.rs`）。纯数据层，无 HTTP 依赖。

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde::Deserialize;
use uuid::Uuid;

pub const NONE_SENTINEL: &str = "none";

pub fn parse_utc_fixed(s: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ")
        .ok()
        .map(|n| Utc.from_utc_datetime(&n))
}

// ——— GET /time-entries query（TimeEntryIndexRequest 子集）———

#[derive(Clone, Debug, Deserialize)]
pub struct TimeEntryIndexQuery {
    pub member_id: Option<Uuid>,
    pub member_ids: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub active: Option<String>,
    pub billable: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    /// 默认 100（PHP getter），控制器上限 1000。
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct TimeEntryFilter {
    pub member_id: Option<Uuid>,
    pub member_ids: Vec<Uuid>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub active: Option<bool>,
    pub billable: Option<bool>,
    pub type_: Option<String>,
}

impl TimeEntryIndexQuery {
    /// 校验（Laravel `in:true,false` / enum / format 规则等价）。
    pub fn validate(&self) -> Result<(), String> {
        if let Some(active) = &self.active
            && active != "true"
            && active != "false"
        {
            return Err("active must be true or false".into());
        }
        if let Some(billable) = &self.billable
            && billable != "true"
            && billable != "false"
        {
            return Err("billable must be true or false".into());
        }
        if let Some(t) = &self.type_
            && t != "work"
            && t != "break"
        {
            return Err("type is invalid".into());
        }
        for (label, v) in [("start", &self.start), ("end", &self.end)] {
            if let Some(v) = v
                && parse_utc_fixed(v).is_none()
            {
                return Err(format!("{label} has invalid format"));
            }
        }
        if let Some(limit) = self.limit
            && !(1..=500).contains(&limit)
        {
            return Err("limit must be between 1 and 500".into());
        }
        if let Some(offset) = self.offset
            && offset < 0
        {
            return Err("offset must be at least 0".into());
        }
        Ok(())
    }

    pub fn get_limit(&self) -> i64 {
        self.limit.unwrap_or(100)
    }

    pub fn get_offset(&self) -> i64 {
        self.offset.unwrap_or(0)
    }

    pub fn filter(&self) -> TimeEntryFilter {
        TimeEntryFilter {
            member_id: self.member_id,
            member_ids: self
                .member_ids
                .as_deref()
                .map(|s| {
                    s.split(',')
                        .filter_map(|p| Uuid::parse_str(p.trim()).ok())
                        .collect()
                })
                .unwrap_or_default(),
            start: self.start.as_deref().and_then(parse_utc_fixed),
            end: self.end.as_deref().and_then(parse_utc_fixed),
            active: self.active.as_deref().map(|v| v == "true"),
            billable: self.billable.as_deref().map(|v| v == "true"),
            type_: self.type_.clone(),
        }
    }
}

// ——— POST /time-entries body（TimeEntryStoreRequest）———

#[derive(Clone, Debug, Deserialize)]
pub struct TimeEntryStoreBody {
    pub member_id: Uuid,
    pub project_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
    /// Format "Y-m-d\TH:i:s\Z"
    pub start: String,
    /// Format "Y-m-d\TH:i:s\Z"
    pub end: Option<String>,
    pub billable: bool,
    #[serde(rename = "type", default)]
    pub type_: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<Uuid>>,
    #[serde(default)]
    pub color: Option<String>,
}

// ——— 分页（Laravel paginate JSON 信封）———

// 部署默认 500（官方 .env.production）；env 可覆盖。
pub const PAGINATION_PER_PAGE_DEFAULT: i64 = 500;

#[derive(Clone, Debug, Deserialize)]
pub struct PageQuery {
    pub page: Option<i64>,
}

impl PageQuery {
    pub fn page(&self) -> i64 {
        self.page.unwrap_or(1).max(1)
    }

    pub fn limit_offset(&self) -> (i64, i64) {
        let limit = PAGINATION_PER_PAGE_DEFAULT;
        (limit, self.page().saturating_sub(1).saturating_mul(limit))
    }
}

/// 分页链接绝对基址（Laravel 用 APP_URL）。
fn app_url() -> String {
    std::env::var("KEJIAN_APP_URL")
        .or_else(|_| std::env::var("APP_URL"))
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string()
}

pub fn paginated(
    data: Vec<serde_json::Value>,
    total: i64,
    page: i64,
    per_page: i64,
) -> serde_json::Value {
    paginated_with_path(data, total, page, per_page, "")
}

pub fn paginated_with_path(
    data: Vec<serde_json::Value>,
    total: i64,
    page: i64,
    per_page: i64,
    base_path: &str,
) -> serde_json::Value {
    let last_page = if per_page == 0 {
        1
    } else {
        (total + per_page - 1) / per_page
    }
    .max(1);
    let from = if data.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::json!((page - 1) * per_page + 1)
    };
    let to = if data.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::json!((page - 1) * per_page + data.len() as i64)
    };
    let base = app_url();
    let abs = |p: i64| format!("{base}{base_path}?page={p}");

    // Laravel linkCollection()（Laravel 11+）：每项带 `page`
    //（越界 prev/next 箭头为 null）。
    let mut links = vec![serde_json::json!({
        "url": if page > 1 { serde_json::json!(abs(page - 1)) } else { serde_json::Value::Null },
        "label": "&laquo; Previous",
        "active": false,
        "page": null,
    })];
    for p in 1..=last_page {
        links.push(serde_json::json!({
            "url": abs(p),
            "label": p.to_string(),
            "active": p == page,
            "page": p,
        }));
    }
    links.push(serde_json::json!({
        "url": if page < last_page { serde_json::json!(abs(page + 1)) } else { serde_json::Value::Null },
        "label": "Next &raquo;",
        "active": false,
        "page": null,
    }));

    serde_json::json!({
        "data": data,
        "links": {
            "first": abs(1),
            "last": abs(last_page),
            "prev": if page > 1 { serde_json::json!(abs(page - 1)) } else { serde_json::Value::Null },
            "next": if page < last_page { serde_json::json!(abs(page + 1)) } else { serde_json::Value::Null },
        },
        "meta": {
            "current_page": page,
            "from": from,
            "last_page": last_page,
            "links": links,
            "path": format!("{base}{base_path}"),
            "per_page": per_page,
            "to": to,
            "total": total,
        }
    })
}

// ——— Tags / Clients / Projects ———

#[derive(Clone, Debug, Deserialize)]
pub struct TagStoreBody {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ClientStoreBody {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ClientUpdateBody {
    pub name: String,
    pub is_archived: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ClientIndexQuery {
    pub page: Option<i64>,
    pub archived: Option<String>,
}

impl ClientIndexQuery {
    pub fn page(&self) -> i64 {
        self.page.unwrap_or(1).max(1)
    }

    pub fn limit_offset(&self) -> (i64, i64) {
        let limit = PAGINATION_PER_PAGE_DEFAULT;
        (limit, self.page().saturating_sub(1).saturating_mul(limit))
    }

    pub fn get_filter_archived(&self) -> &str {
        match self.archived.as_deref() {
            Some("true") | Some("false") | Some("all") => self.archived.as_deref().unwrap(),
            _ => "false",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ArchivedFilterQuery {
    pub page: Option<i64>,
    pub archived: Option<String>,
}

impl ArchivedFilterQuery {
    pub fn get_filter_archived(&self) -> &str {
        match self.archived.as_deref() {
            Some("true") | Some("false") | Some("all") => self.archived.as_deref().unwrap(),
            _ => "false",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProjectStoreBody {
    pub name: String,
    /// ColorRule: #hex6
    pub color: String,
    pub is_billable: bool,
    pub billable_rate: Option<i32>,
    /// PHP 要求键存在（nullable）——double-option 区分"缺省"与"显式 null"。
    #[serde(default, deserialize_with = "double_option")]
    pub client_id: Option<Option<Uuid>>,
    pub estimated_time: Option<i32>,
    pub is_public: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProjectUpdateBody {
    pub name: String,
    pub color: String,
    pub is_billable: bool,
    pub is_archived: Option<bool>,
    pub is_public: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub client_id: Option<Option<Uuid>>,
    pub billable_rate: Option<i32>,
    pub estimated_time: Option<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProjectIndexQuery {
    pub page: Option<i64>,
    pub archived: Option<String>,
}

impl ProjectIndexQuery {
    pub fn page(&self) -> i64 {
        self.page.unwrap_or(1).max(1)
    }
    pub fn limit_offset(&self) -> (i64, i64) {
        let limit = PAGINATION_PER_PAGE_DEFAULT;
        (limit, self.page().saturating_sub(1).saturating_mul(limit))
    }
    pub fn get_filter_archived(&self) -> &str {
        match self.archived.as_deref() {
            Some("true") | Some("false") | Some("all") => self.archived.as_deref().unwrap(),
            _ => "false",
        }
    }
}

// ——— Tasks ———

#[derive(Clone, Debug, Deserialize)]
pub struct TaskStoreBody {
    pub name: String,
    /// `None` = 收件箱（kejian 扩展：project_id 可空）。
    #[serde(default, deserialize_with = "double_option")]
    pub project_id: Option<Option<Uuid>>,
    pub estimated_time: Option<i32>,
    /// kejian 扩展：状态/估时/优先级/负责人/父任务。
    pub status: Option<String>,
    pub estimate_minutes: Option<i32>,
    pub priority: Option<i32>,
    pub assignee_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub due_at: Option<String>,
    pub recurrence_rule: Option<String>,
    pub difficulty: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TaskUpdateBody {
    pub name: Option<String>,
    pub is_done: Option<bool>,
    pub estimated_time: Option<i32>,
    /// kejian 扩展。
    pub status: Option<String>,
    pub estimate_minutes: Option<i32>,
    pub remaining_minutes: Option<i32>,
    pub priority: Option<i32>,
    pub assignee_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub due_at: Option<String>,
    pub order_key: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub recurrence_rule: Option<Option<String>>,
    pub difficulty: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TaskIndexQuery {
    pub page: Option<i64>,
    /// `None` = 全部；`Some(None)` 不存在（query 无 null）；inbox=true 只看
    /// 收件箱。
    pub project_id: Option<Uuid>,
    pub done: Option<String>,
    /// kejian 扩展：`inbox=true` 只返回 `project_id IS NULL`。
    pub inbox: Option<String>,
    pub status: Option<String>,
}

impl TaskIndexQuery {
    pub fn page(&self) -> i64 {
        self.page.unwrap_or(1).max(1)
    }
    pub fn limit_offset(&self) -> (i64, i64) {
        let limit = PAGINATION_PER_PAGE_DEFAULT;
        (limit, self.page().saturating_sub(1).saturating_mul(limit))
    }
    pub fn get_filter_done(&self) -> &str {
        match self.done.as_deref() {
            Some("true") | Some("false") | Some("all") => self.done.as_deref().unwrap(),
            _ => "false",
        }
    }
    pub fn get_filter_inbox(&self) -> bool {
        self.inbox.as_deref() == Some("true")
    }
}

// ——— Organizations / Members / Invitations ———

#[derive(Clone, Debug, Deserialize)]
pub struct OrganizationUpdateBody {
    pub name: Option<String>,
    pub currency: Option<String>,
    pub billable_rate: Option<i32>,
    pub employees_can_see_billable_rates: Option<bool>,
    pub employees_can_manage_tasks: Option<bool>,
    pub prevent_overlapping_time_entries: Option<bool>,
    pub breaks_enabled: Option<bool>,
    pub number_format: Option<String>,
    pub currency_format: Option<String>,
    pub date_format: Option<String>,
    pub interval_format: Option<String>,
    pub time_format: Option<String>,
    // —— kejian 扩展（D9 策略 + 排班默认）——
    pub allow_overlapping_entries: Option<bool>,
    pub allow_multiple_running_timers: Option<bool>,
    pub default_daily_capacity_minutes: Option<i32>,
    pub workday_start: Option<String>,
    pub workday_end: Option<String>,
    pub workdays_mask: Option<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct MemberUpdateBody {
    pub role: Option<String>,
    pub billable_rate: Option<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct MemberDestroyQuery {
    pub delete_related: Option<String>,
}

impl MemberDestroyQuery {
    pub fn get_delete_related(&self) -> bool {
        self.delete_related.as_deref() == Some("true")
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct InvitationStoreBody {
    pub email: String,
    /// enum Role except owner & placeholder
    pub role: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OrganizationStoreBody {
    pub name: String,
    #[serde(default)]
    pub id: Option<Uuid>,
    #[serde(default)]
    pub currency: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct MemberMergeIntoBody {
    /// 数据转入的目标成员 id。
    pub member_id: Uuid,
}

// ——— TimeEntry 更新（PATCH 语义：缺省 vs null 区分）———

/// Serde helper：区分缺省（None）与 present-null（Some(None)）。
pub fn double_option<'de, T, D>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    // 字段存在（即使 null）→ Some(inner)；`#[serde(default)]` 下缺省保持
    // None（外层）。
    Deserialize::deserialize(de).map(Some)
}

#[derive(Clone, Debug, Deserialize)]
pub struct TimeEntryUpdateBody {
    pub member_id: Option<Uuid>,
    #[serde(default, deserialize_with = "double_option")]
    pub project_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "double_option")]
    pub task_id: Option<Option<Uuid>>,
    pub start: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub end: Option<Option<String>>,
    pub billable: Option<bool>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub tags: Option<Option<Vec<Uuid>>>,
    #[serde(default, deserialize_with = "double_option")]
    pub color: Option<Option<String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TimeEntryChangesBody {
    pub member_id: Option<Uuid>,
    #[serde(default, deserialize_with = "double_option")]
    pub project_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "double_option")]
    pub task_id: Option<Option<Uuid>>,
    pub billable: Option<bool>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub tags: Option<Option<Vec<Uuid>>>,
    #[serde(default, deserialize_with = "double_option")]
    pub color: Option<Option<String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TimeEntryUpdateMultipleBody {
    pub ids: Vec<Uuid>,
    pub changes: TimeEntryChangesBody,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TimeEntryDestroyMultipleBody {
    pub ids: Vec<Uuid>,
}

// ——— 聚合 query（TimeEntryAggregateRequest 子集）———

#[derive(Clone, Debug, Deserialize)]
pub struct TimeEntryAggregateQuery {
    pub group: Option<String>,
    pub sub_group: Option<String>,
    pub member_id: Option<Uuid>,
    pub member_ids: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub active: Option<String>,
    pub billable: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub fill_gaps_in_time_groups: Option<String>,
}

impl TimeEntryAggregateQuery {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(t) = &self.type_
            && t != "work"
            && t != "break"
        {
            return Err("type is invalid".into());
        }
        for (label, v) in [("start", &self.start), ("end", &self.end)] {
            if let Some(v) = v
                && parse_utc_fixed(v).is_none()
            {
                return Err(format!("{label} has invalid format"));
            }
        }
        Ok(())
    }

    /// 与 index query 共享的过滤字段。
    pub fn filter(&self) -> TimeEntryFilter {
        TimeEntryFilter {
            member_id: self.member_id,
            member_ids: self
                .member_ids
                .as_deref()
                .map(|s| {
                    s.split(',')
                        .filter_map(|p| Uuid::parse_str(p.trim()).ok())
                        .collect()
                })
                .unwrap_or_default(),
            start: self.start.as_deref().and_then(parse_utc_fixed),
            end: self.end.as_deref().and_then(parse_utc_fixed),
            active: self.active.as_deref().map(|v| v == "true"),
            billable: self.billable.as_deref().map(|v| v == "true"),
            type_: self.type_.clone(),
        }
    }

    pub fn get_fill_gaps(&self) -> bool {
        self.fill_gaps_in_time_groups.as_deref() == Some("true")
    }
}

// ——— Reports（ReportController）———

/// 请求 properties（嵌套）；必填集与 PHP 校验一致。
#[derive(Clone, Debug, Deserialize)]
pub struct ReportPropertiesBody {
    pub start: String,
    pub end: String,
    pub active: Option<bool>,
    pub member_ids: Option<Vec<String>>,
    pub billable: Option<bool>,
    pub client_ids: Option<Vec<String>>,
    pub project_ids: Option<Vec<String>>,
    pub tag_ids: Option<Vec<String>>,
    pub tag_match_type: Option<String>,
    pub task_ids: Option<Vec<String>>,
    pub group: String,
    pub sub_group: String,
    pub history_group: String,
    pub week_start: Option<String>,
    pub timezone: Option<String>,
    pub rounding_type: Option<String>,
    pub rounding_minutes: Option<i64>,
    pub time_entry_type: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReportStoreBody {
    pub name: String,
    pub description: Option<String>,
    pub is_public: bool,
    /// "Y-m-d\TH:i:s\Z", after:now
    pub public_until: Option<String>,
    pub properties: ReportPropertiesBody,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReportUpdateBody {
    pub name: Option<String>,
    pub description: Option<String>,
    pub is_public: Option<bool>,
    pub public_until: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PublicReportQuery {
    /// share secret 经 X-Api-Key 头（PHP）——也允许 query 参数。
    #[serde(rename = "X-Api-Key")]
    pub share_secret: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_entry_query_filter_parsing() {
        let q = TimeEntryIndexQuery {
            member_id: None,
            member_ids: Some(" 11111111-1111-1111-1111-111111111111 , bogus".into()),
            start: Some("2026-12-01T00:00:00Z".into()),
            end: Some("not-a-date".into()),
            active: Some("true".into()),
            billable: None,
            type_: Some("work".into()),
            limit: Some(50),
            offset: Some(10),
        };
        assert!(q.validate().is_err(), "end 格式非法应报错");
        let ok = TimeEntryIndexQuery {
            end: Some("2026-12-31T00:00:00Z".into()),
            ..q.clone()
        };
        assert!(ok.validate().is_ok());
        let f = ok.filter();
        assert_eq!(f.member_ids.len(), 1);
        assert_eq!(f.active, Some(true));
        assert_eq!(ok.get_limit(), 50);
    }

    #[test]
    fn double_option_distinguishes_absent_and_null() {
        #[derive(Deserialize)]
        struct Probe {
            #[serde(default, deserialize_with = "double_option")]
            a: Option<Option<Uuid>>,
            #[serde(default, deserialize_with = "double_option")]
            b: Option<Option<Uuid>>,
        }
        let p: Probe = serde_json::from_str(r#"{"a": null}"#).unwrap();
        assert_eq!(p.a, Some(None));
        assert_eq!(p.b, None);
    }

    #[test]
    fn archived_filter_defaults_to_false() {
        let q = ArchivedFilterQuery {
            page: None,
            archived: Some("weird".into()),
        };
        assert_eq!(q.get_filter_archived(), "false");
        let q2 = ArchivedFilterQuery {
            page: None,
            archived: Some("all".into()),
        };
        assert_eq!(q2.get_filter_archived(), "all");
    }
}
