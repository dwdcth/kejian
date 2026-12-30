//! Port of all 10 solidtime importers plus Solidtime export ZIP (9 entity CSVs +
//! `meta.json`) and detailed time-entries CSV export.
//!
//! Improvements over raw solidtime/rust port:
//! - Strict Zip Slip / symlink / Zip Bomb protection via [`crate::zip_safe`].
//! - Full transactional `dry_run` support (executes against live DB state and rolls back).
//! - Idempotent deduplication (`skipped_existing` increments on repeated imports).
//! - RFC 4180 CSV escaping via `csv::Writer` (fixes upstream triple-quote escape bug).
//! - Preserves tag associations, break entry types, and inbox (`project_id IS NULL`) tasks
//!   across export -> import roundtrips.

use std::collections::HashMap;
use std::io::{Cursor, Write};

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use sea_orm::query::Condition;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, TransactionTrait};
use kejian_core::aggregation::format_interval_hms;
use kejian_core::entities::{clients, projects, tasks, time_entries, users};
use kejian_core::repository::Repositories;
use kejian_core::{Id, KejianError, KejianResult};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::contracts::{ImportKind, ImportOptions, ImportSummary};
use crate::util::{
    self, ImportIdMap, UpsertStatus, import_client, import_project, import_project_member,
    import_tag, import_task, import_time_entry, import_user_member,
};
use crate::zip_safe;

const DEFAULT_COLOR: &str = "#42a5f5";
const MAX_DESCRIPTION_CHARS: usize = 5000;

/// Header-indexed CSV table.
struct CsvTable {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl CsvTable {
    fn parse(csv_text: &str) -> Option<Self> {
        let stripped = csv_text.strip_prefix('\u{feff}').unwrap_or(csv_text);
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(stripped.as_bytes());
        let mut records: Vec<Vec<String>> = Vec::new();
        for record in reader.records() {
            records.push(record.ok()?.iter().map(String::from).collect());
        }
        if records.is_empty() {
            return None;
        }
        Some(Self {
            header: records.remove(0),
            rows: records,
        })
    }

    fn get<'a>(&'a self, row: &'a [String], field: &str) -> Option<&'a str> {
        let idx = self.header.iter().position(|h| h == field)?;
        row.get(idx).map(String::as_str)
    }

    fn require(&self, field: &str) -> KejianResult<()> {
        if self.header.iter().any(|h| h == field) {
            Ok(())
        } else {
            Err(KejianError::BadRequest(format!(
                "Invalid CSV header, missing field: {field}"
            )))
        }
    }
}

fn parse_utf8(bytes: &[u8]) -> KejianResult<String> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| KejianError::BadRequest("Invalid UTF-8 import data".into()))
}

fn is_valid_color(color: &str) -> bool {
    let bytes = color.as_bytes();
    bytes.len() == 7
        && bytes[0] == b'#'
        && bytes[1..]
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn slugify(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

fn local_to_utc(tz: Tz, n: NaiveDateTime) -> Option<NaiveDateTime> {
    tz.from_local_datetime(&n)
        .earliest()
        .or_else(|| tz.from_local_datetime(&n).latest())
        .map(|dt| dt.naive_utc())
}

/// 区域敏感的 CSV 小数解析：支持千分位（`1,250`、`1,234.56`、欧式 `1.234,56`）与逗号小数（`0,50`、`1,5`）。
pub fn parse_csv_decimal(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (sign, digits) = if let Some(rest) = s.strip_prefix('-') {
        ("-", rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        ("", rest)
    } else {
        ("", s)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() || b == b',' || b == b'.') {
        return None;
    }
    let has_comma = digits.contains(',');
    let has_dot = digits.contains('.');
    let normalized = match (has_comma, has_dot) {
        (true, true) => {
            let last_comma = digits.rfind(',').unwrap_or(0);
            let last_dot = digits.rfind('.').unwrap_or(0);
            if last_comma > last_dot {
                // 欧式："1.234,56" -> "1234.56"
                digits.replace('.', "").replace(',', ".")
            } else {
                // 美式："1,234.56" -> "1234.56"
                digits.replace(',', "")
            }
        }
        (true, false) => {
            let parts: Vec<&str> = digits.split(',').collect();
            if parts.len() > 2 {
                // 多个逗号："1,234,567" -> "1234567"
                parts.concat()
            } else {
                let (int_part, frac_part) = (parts[0], parts[1]);
                let looks_like_thousands = frac_part.len() == 3
                    && (1..=3).contains(&int_part.len())
                    && !int_part.starts_with('0');
                if looks_like_thousands {
                    format!("{int_part}{frac_part}")
                } else {
                    format!("{int_part}.{frac_part}")
                }
            }
        }
        (false, true) => {
            if digits.matches('.').count() > 1 {
                digits.replace('.', "")
            } else {
                digits.to_string()
            }
        }
        (false, false) => digits.to_string(),
    };
    let val = format!("{sign}{normalized}").parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

fn parse_rate_cents(raw: &str) -> Option<i32> {
    let start = raw.find(|c: char| c.is_ascii_digit())?;
    let tail = &raw[start..];
    let token: String = tail
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .collect();
    let val = parse_csv_decimal(&token)?;
    if val < 0.0 {
        return None;
    }
    Some((val * 100.0).round() as i32)
}

fn parse_csv_dt(date: &str, time: Option<&str>, timezone: &str) -> Option<NaiveDateTime> {
    if let Some(time) = time {
        let dt = format!("{date} {time}");
        if let Ok(n) = NaiveDateTime::parse_from_str(&dt, "%Y-%m-%d %H:%M:%S") {
            let tz: Tz = timezone.parse().ok()?;
            return local_to_utc(tz, n);
        }
        // Clockify AM/PM: m/d/Y h:i[:s] A
        let parts: Vec<&str> = dt.split_whitespace().collect();
        if parts.len() == 3 {
            let d: Vec<&str> = parts[0].split('/').collect();
            let t: Vec<&str> = parts[1].split(':').collect();
            let ampm = parts[2].to_ascii_uppercase();
            if d.len() == 3 && (t.len() == 2 || t.len() == 3) {
                let month: u32 = d[0].parse().ok()?;
                let day: u32 = d[1].parse().ok()?;
                let year: i32 = d[2].parse().ok()?;
                if month == 0 || month > 12 {
                    return None;
                }
                let hour12: u32 = t[0].parse().ok()?;
                let minute: u32 = t[1].parse().ok()?;
                let second: u32 = if t.len() == 3 { t[2].parse().ok()? } else { 0 };
                let hour24 = match ampm.as_str() {
                    "AM" if hour12 == 12 => 0,
                    "AM" if (1..=11).contains(&hour12) => hour12,
                    "PM" if hour12 == 12 => 12,
                    "PM" if (1..=11).contains(&hour12) => hour12 + 12,
                    _ => return None,
                };
                let date = NaiveDate::from_ymd_opt(year, month, day)?;
                let time = NaiveTime::from_hms_opt(hour24, minute, second)?;
                let naive = date.and_time(time);
                let tz: Tz = timezone.parse().ok()?;
                return local_to_utc(tz, naive);
            }
        }
        return None;
    }
    NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M:%SZ").ok()
}

fn json_id_guard(id: &serde_json::Value) -> KejianResult<String> {
    let s = match id {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => {
            return Err(KejianError::BadRequest(
                "Invalid identifier in import data".into(),
            ));
        }
    };
    if s.is_empty()
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(KejianError::BadRequest(
            "Invalid identifier in import data".into(),
        ));
    }
    Ok(s)
}

fn json_id_opt(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn bump(counter: &mut i64, skipped: &mut i64, status: UpsertStatus) {
    match status {
        UpsertStatus::Created => *counter += 1,
        UpsertStatus::Existing => *skipped += 1,
        UpsertStatus::Cached => {}
    }
}

fn iso(dt: Option<NaiveDateTime>) -> String {
    dt.map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn csv_write_row(writer: &mut csv::Writer<Vec<u8>>, fields: &[&str]) -> KejianResult<()> {
    writer
        .write_record(fields)
        .map_err(|e| KejianError::Internal(format!("CSV encode error: {e}")))
}

fn csv_finish(writer: csv::Writer<Vec<u8>>) -> KejianResult<String> {
    let bytes = writer
        .into_inner()
        .map_err(|e| KejianError::Internal(format!("CSV flush error: {e}")))?;
    String::from_utf8(bytes).map_err(|e| KejianError::Internal(format!("CSV UTF-8 error: {e}")))
}

fn read_zip_csv(map: &HashMap<String, Vec<u8>>, name: &str) -> KejianResult<CsvTable> {
    let bytes = map
        .get(name)
        .ok_or_else(|| KejianError::BadRequest(format!("File \"{name}\" missing in ZIP")))?;
    let text = String::from_utf8(bytes.clone())
        .map_err(|_| KejianError::BadRequest(format!("File \"{name}\" is not valid UTF-8")))?;
    CsvTable::parse(&text)
        .ok_or_else(|| KejianError::BadRequest(format!("File \"{name}\" is empty")))
}

fn read_zip_json(map: &HashMap<String, Vec<u8>>, name: &str) -> KejianResult<serde_json::Value> {
    let bytes = map
        .get(name)
        .ok_or_else(|| KejianError::BadRequest(format!("File \"{name}\" missing in ZIP")))?;
    let text = String::from_utf8(bytes.clone())
        .map_err(|_| KejianError::BadRequest(format!("File \"{name}\" is not valid UTF-8")))?;
    serde_json::from_str(&text)
        .map_err(|_| KejianError::BadRequest(format!("File \"{name}\" is invalid JSON")))
}

/// Dispatch any of the 10 solidtime importers inside a transaction (rollback when `dry_run`).
pub async fn import_bytes(
    db: &sea_orm::DatabaseConnection,
    kind: ImportKind,
    bytes: &[u8],
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    let tx = db.begin().await?;
    let org = opts.organization_id;
    let timezone = util::user_timezone(&tx, opts.actor_user_id).await?;
    let mut ids = ImportIdMap::default();
    let mut summary = ImportSummary::new(kind, opts.dry_run);

    let result = match kind {
        ImportKind::GenericTimeEntries => {
            import_generic_time_entries(&tx, org, &timezone, bytes, &mut ids, &mut summary).await
        }
        ImportKind::Solidtime => {
            import_solidtime_zip(&tx, org, bytes, &mut ids, &mut summary).await
        }
        ImportKind::GenericProjects => {
            import_generic_projects(&tx, org, bytes, &mut ids, &mut summary).await
        }
        ImportKind::TogglTimeEntries => {
            import_toggl_time_entries(&tx, org, &timezone, bytes, &mut ids, &mut summary).await
        }
        ImportKind::TogglDataImporter => {
            import_toggl_data_zip(&tx, org, bytes, &mut ids, &mut summary).await
        }
        ImportKind::ClockifyProjects => {
            import_clockify_projects(&tx, org, bytes, &mut ids, &mut summary).await
        }
        ImportKind::ClockifyTimeEntries => {
            import_clockify_time_entries(&tx, org, &timezone, bytes, &mut ids, &mut summary).await
        }
        ImportKind::HarvestClients => {
            import_harvest_clients(&tx, org, bytes, &mut ids, &mut summary).await
        }
        ImportKind::HarvestProjects => {
            import_harvest_projects(&tx, org, bytes, &mut ids, &mut summary).await
        }
        ImportKind::HarvestTimeEntries => {
            import_harvest_time_entries(&tx, org, &timezone, bytes, &mut ids, &mut summary).await
        }
        other => Err(KejianError::BadRequest(format!(
            "Unsupported solidtime importer: {}",
            other.key()
        ))),
    };

    match result {
        Ok(()) => {
            if opts.dry_run {
                tx.rollback().await?;
            } else {
                tx.commit().await?;
            }
            Ok(summary)
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

async fn import_generic_time_entries<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    timezone: &str,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    for field in [
        "description",
        "billable",
        "client",
        "project",
        "tags",
        "start",
        "end",
        "task",
        "user_name",
        "user_email",
    ] {
        table.require(field)?;
    }

    for row in &table.rows {
        let ((user_id, member_id), status) = import_user_member(
            db,
            ids,
            org,
            table.get(row, "user_email").unwrap_or(""),
            table.get(row, "user_name").unwrap_or(""),
            None,
            None,
        )
        .await?;
        bump(&mut summary.users_created, &mut summary.skipped_existing, status);

        let mut client_id = None;
        if let Some(name) = table.get(row, "client").filter(|c| !c.is_empty()) {
            let (id, status) = import_client(db, ids, org, name, None, false).await?;
            bump(
                &mut summary.clients_created,
                &mut summary.skipped_existing,
                status,
            );
            client_id = Some(id);
        }

        let mut project_id = None;
        if let Some(name) = table.get(row, "project").filter(|p| !p.is_empty()) {
            let (id, status) = import_project(
                db,
                ids,
                org,
                name,
                client_id,
                None,
                DEFAULT_COLOR,
                false,
                None,
                false,
                false,
                None,
                None,
            )
            .await?;
            bump(
                &mut summary.projects_created,
                &mut summary.skipped_existing,
                status,
            );
            project_id = Some(id);
        }

        let mut task_id = None;
        if let Some(name) = table.get(row, "task").filter(|t| !t.is_empty()) {
            let (id, status) =
                import_task(db, ids, org, project_id, name, None, None, None, None, None, 0, None)
                    .await?;
            bump(&mut summary.tasks_created, &mut summary.skipped_existing, status);
            task_id = Some(id);
        }

        let billable = matches!(
            table.get(row, "billable").unwrap_or("false"),
            "true" | "Yes"
        );
        let mut tag_ids = Vec::new();
        if let Some(tags_str) = table.get(row, "tags").filter(|t| !t.trim().is_empty()) {
            for tag in tags_str.split(',') {
                let tag = tag.trim();
                if tag.is_empty() {
                    continue;
                }
                let (id, status) = import_tag(db, ids, org, tag, None).await?;
                bump(&mut summary.tags_created, &mut summary.skipped_existing, status);
                tag_ids.push(id);
            }
        }

        let start = parse_csv_dt(table.get(row, "start").unwrap_or(""), None, timezone)
            .ok_or_else(|| KejianError::BadRequest("start has invalid format".into()))?;
        let end = table
            .get(row, "end")
            .filter(|e| !e.is_empty())
            .and_then(|e| parse_csv_dt(e, None, timezone));
        let description = table.get(row, "description").unwrap_or("");
        if description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(KejianError::BadRequest(
                "Time entry description is too long".into(),
            ));
        }

        let (_, status) = import_time_entry(
            db,
            org,
            user_id,
            member_id,
            project_id,
            client_id,
            task_id,
            description,
            billable,
            None,
            tag_ids,
            start,
            end,
            "work",
            None,
        )
        .await?;
        bump(
            &mut summary.time_entries_created,
            &mut summary.skipped_existing,
            status,
        );
    }
    Ok(())
}

async fn import_solidtime_zip<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let entries = zip_safe::read_zip_map(bytes)?;

    // clients -> tags -> members -> projects -> project_members (optional) -> tasks -> time_entries
    let clients_csv = read_zip_csv(&entries, "clients.csv")?;
    for row in &clients_csv.rows {
        let archived = clients_csv
            .get(row, "archived_at")
            .is_some_and(|a| !a.is_empty());
        let (_, status) = import_client(
            db,
            ids,
            org,
            clients_csv.get(row, "name").unwrap_or(""),
            clients_csv.get(row, "id"),
            archived,
        )
        .await?;
        bump(
            &mut summary.clients_created,
            &mut summary.skipped_existing,
            status,
        );
    }

    let tags_csv = read_zip_csv(&entries, "tags.csv")?;
    for row in &tags_csv.rows {
        let (_, status) = import_tag(
            db,
            ids,
            org,
            tags_csv.get(row, "name").unwrap_or(""),
            tags_csv.get(row, "id"),
        )
        .await?;
        bump(&mut summary.tags_created, &mut summary.skipped_existing, status);
    }

    let members_csv = read_zip_csv(&entries, "members.csv")?;
    for row in &members_csv.rows {
        let (_, status) = import_user_member(
            db,
            ids,
            org,
            members_csv.get(row, "email").unwrap_or(""),
            members_csv.get(row, "name").unwrap_or(""),
            members_csv.get(row, "user_id"),
            members_csv.get(row, "id"),
        )
        .await?;
        bump(&mut summary.users_created, &mut summary.skipped_existing, status);
    }

    let projects_csv = read_zip_csv(&entries, "projects.csv")?;
    for row in &projects_csv.rows {
        let client_id = projects_csv
            .get(row, "client_id")
            .filter(|c| !c.is_empty())
            .and_then(|c| ids.client.get(c).copied());
        let color = projects_csv
            .get(row, "color")
            .filter(|c| !c.is_empty())
            .unwrap_or(DEFAULT_COLOR);
        let rate = projects_csv
            .get(row, "billable_rate")
            .and_then(|v| v.parse().ok());
        let archived = projects_csv
            .get(row, "archived_at")
            .is_some_and(|a| !a.is_empty());
        let (_, status) = import_project(
            db,
            ids,
            org,
            projects_csv.get(row, "name").unwrap_or(""),
            client_id,
            projects_csv.get(row, "id"),
            color,
            projects_csv.get(row, "is_billable") == Some("true"),
            rate,
            projects_csv.get(row, "is_public") == Some("true"),
            archived,
            None,
            None,
        )
        .await?;
        bump(
            &mut summary.projects_created,
            &mut summary.skipped_existing,
            status,
        );
    }

    // Optional project_members.csv (present in solidtime exports).
    if entries.contains_key("project_members.csv")
        && let Ok(pm_csv) = read_zip_csv(&entries, "project_members.csv")
    {
        for row in &pm_csv.rows {
            let Some(project_id) = pm_csv
                .get(row, "project_id")
                .and_then(|p| ids.project.get(p).copied())
            else {
                continue;
            };
            let Some((user_id, member_id)) = pm_csv
                .get(row, "member_id")
                .and_then(|m| ids.member.get(m).copied())
            else {
                continue;
            };
            let pm_rate = pm_csv.get(row, "billable_rate").and_then(|v| v.parse().ok());
            let _ = import_project_member(db, project_id, user_id, member_id, pm_rate).await?;
        }
    }

    let tasks_csv = read_zip_csv(&entries, "tasks.csv")?;
    for row in &tasks_csv.rows {
        let project_id = match tasks_csv.get(row, "project_id").filter(|p| !p.is_empty()) {
            Some(ext) => Some(
                ids.project
                    .get(ext)
                    .copied()
                    .ok_or_else(|| KejianError::BadRequest("Project does not exist".into()))?,
            ),
            None => None,
        };
        let done_at = tasks_csv
            .get(row, "done_at")
            .filter(|d| !d.is_empty())
            .and_then(|d| NaiveDateTime::parse_from_str(d, "%Y-%m-%dT%H:%M:%SZ").ok());
        let (_, status) = import_task(
            db,
            ids,
            org,
            project_id,
            tasks_csv.get(row, "name").unwrap_or(""),
            tasks_csv.get(row, "id"),
            done_at,
            None,
            None,
            None,
            0,
            None,
        )
        .await?;
        bump(&mut summary.tasks_created, &mut summary.skipped_existing, status);
    }

    let entries_csv = read_zip_csv(&entries, "time_entries.csv")?;
    for row in &entries_csv.rows {
        let (user_id, member_id) = entries_csv
            .get(row, "member_id")
            .and_then(|m| ids.member.get(m).copied())
            .ok_or_else(|| KejianError::BadRequest("member not found".into()))?;
        let project_id = entries_csv
            .get(row, "project_id")
            .filter(|p| !p.is_empty())
            .and_then(|p| ids.project.get(p).copied());
        let client_id = entries_csv
            .get(row, "client_id")
            .filter(|c| !c.is_empty())
            .and_then(|c| ids.client.get(c).copied());
        let task_id = entries_csv
            .get(row, "task_id")
            .filter(|t| !t.is_empty())
            .and_then(|t| ids.task.get(t).copied());

        let mut tag_ids = Vec::new();
        if let Some(tags_raw) = entries_csv.get(row, "tags").filter(|t| !t.trim().is_empty())
            && let Ok(list) = serde_json::from_str::<Vec<String>>(tags_raw)
        {
            for tag in list {
                if let Some(id) = ids.tag_by_id.get(&tag).or_else(|| ids.tag.get(&tag)) {
                    tag_ids.push(*id);
                }
            }
        }

        let start = parse_csv_dt(entries_csv.get(row, "start").unwrap_or(""), None, "UTC")
            .ok_or_else(|| KejianError::BadRequest("start has invalid format".into()))?;
        let end = entries_csv
            .get(row, "end")
            .filter(|e| !e.is_empty())
            .and_then(|e| parse_csv_dt(e, None, "UTC"));
        let description = entries_csv.get(row, "description").unwrap_or("");
        if description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(KejianError::BadRequest(
                "Time entry description is too long".into(),
            ));
        }
        let billable = entries_csv.get(row, "billable") == Some("true");
        let billable_rate = entries_csv
            .get(row, "billable_rate")
            .and_then(|v| v.parse().ok());
        let entry_type = match entries_csv.get(row, "type") {
            Some("break") => "break",
            _ => "work",
        };
        let (_, status) = import_time_entry(
            db,
            org,
            user_id,
            member_id,
            project_id,
            client_id,
            task_id,
            description,
            billable,
            billable_rate,
            tag_ids,
            start,
            end,
            entry_type,
            None,
        )
        .await?;
        bump(
            &mut summary.time_entries_created,
            &mut summary.skipped_existing,
            status,
        );
    }

    Ok(())
}

async fn import_generic_projects<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    table.require("name")?;

    for row in &table.rows {
        let mut client_id = None;
        if let Some(name) = table.get(row, "client").filter(|c| !c.is_empty()) {
            let (id, status) = import_client(db, ids, org, name, None, false).await?;
            bump(
                &mut summary.clients_created,
                &mut summary.skipped_existing,
                status,
            );
            client_id = Some(id);
        }
        if let Some(name) = table.get(row, "name").filter(|n| !n.is_empty()) {
            let (_, status) = import_project(
                db,
                ids,
                org,
                name,
                client_id,
                None,
                DEFAULT_COLOR,
                false,
                None,
                false,
                false,
                None,
                None,
            )
            .await?;
            bump(
                &mut summary.projects_created,
                &mut summary.skipped_existing,
                status,
            );
        }
    }
    Ok(())
}

async fn import_toggl_time_entries<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    timezone: &str,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    for field in [
        "User",
        "Email",
        "Client",
        "Project",
        "Task",
        "Description",
        "Billable",
        "Start date",
        "Start time",
        "End date",
        "End time",
        "Tags",
    ] {
        table.require(field)?;
    }

    for row in &table.rows {
        let ((user_id, member_id), status) = import_user_member(
            db,
            ids,
            org,
            table.get(row, "Email").unwrap_or(""),
            table.get(row, "User").unwrap_or(""),
            None,
            None,
        )
        .await?;
        bump(&mut summary.users_created, &mut summary.skipped_existing, status);

        let mut client_id = None;
        if let Some(name) = table.get(row, "Client").filter(|c| !c.is_empty()) {
            let (id, status) = import_client(db, ids, org, name, None, false).await?;
            bump(
                &mut summary.clients_created,
                &mut summary.skipped_existing,
                status,
            );
            client_id = Some(id);
        }

        let mut project_id = None;
        if let Some(name) = table.get(row, "Project").filter(|p| !p.is_empty()) {
            let (id, status) = import_project(
                db,
                ids,
                org,
                name,
                client_id,
                None,
                DEFAULT_COLOR,
                false,
                None,
                false,
                false,
                None,
                None,
            )
            .await?;
            bump(
                &mut summary.projects_created,
                &mut summary.skipped_existing,
                status,
            );
            project_id = Some(id);
        }

        let mut task_id = None;
        if let Some(name) = table.get(row, "Task").filter(|t| !t.is_empty()) {
            let (id, status) =
                import_task(db, ids, org, project_id, name, None, None, None, None, None, 0, None)
                    .await?;
            bump(&mut summary.tasks_created, &mut summary.skipped_existing, status);
            task_id = Some(id);
        }

        let billable = table.get(row, "Billable") == Some("Yes");
        let mut tag_ids = Vec::new();
        if let Some(tags_str) = table.get(row, "Tags").filter(|t| !t.trim().is_empty()) {
            for tag in tags_str.split(", ") {
                let tag = tag.trim();
                if tag.is_empty() {
                    continue;
                }
                let (id, status) = import_tag(db, ids, org, tag, None).await?;
                bump(&mut summary.tags_created, &mut summary.skipped_existing, status);
                tag_ids.push(id);
            }
        }

        let start = parse_csv_dt(
            table.get(row, "Start date").unwrap_or(""),
            Some(table.get(row, "Start time").unwrap_or("")),
            timezone,
        )
        .ok_or_else(|| KejianError::BadRequest("Start date or time are invalid".into()))?;
        let end = parse_csv_dt(
            table.get(row, "End date").unwrap_or(""),
            Some(table.get(row, "End time").unwrap_or("")),
            timezone,
        )
        .ok_or_else(|| KejianError::BadRequest("End date or time are invalid".into()))?;
        let description = table.get(row, "Description").unwrap_or("");
        if description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(KejianError::BadRequest(
                "Time entry description is too long".into(),
            ));
        }

        let (_, status) = import_time_entry(
            db,
            org,
            user_id,
            member_id,
            project_id,
            client_id,
            task_id,
            description,
            billable,
            None,
            tag_ids,
            start,
            Some(end),
            "work",
            None,
        )
        .await?;
        bump(
            &mut summary.time_entries_created,
            &mut summary.skipped_existing,
            status,
        );
    }
    Ok(())
}

async fn import_clockify_projects<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    for field in ["Project", "Status", "Visibility", "Billability"] {
        table.require(field)?;
    }
    let tasks_key = ["Tasks", "Task", "Activities"]
        .into_iter()
        .find(|f| table.header.iter().any(|h| h == f))
        .ok_or_else(|| KejianError::BadRequest("Invalid CSV header, missing field: Tasks".into()))?;
    let rate_key = table
        .header
        .iter()
        .find(|h| h.starts_with("Billable Rate ("))
        .cloned();

    for row in &table.rows {
        let mut client_id = None;
        if let Some(name) = table.get(row, "Client").filter(|c| !c.is_empty()) {
            let (id, status) = import_client(db, ids, org, name, None, false).await?;
            bump(
                &mut summary.clients_created,
                &mut summary.skipped_existing,
                status,
            );
            client_id = Some(id);
        }

        if let Some(name) = table.get(row, "Project").filter(|p| !p.is_empty()) {
            let rate = rate_key
                .as_deref()
                .and_then(|k| table.get(row, k))
                .filter(|v| !v.is_empty())
                .and_then(parse_rate_cents);
            let estimated = table
                .get(row, "Estimated (h)")
                .and_then(parse_csv_decimal)
                .map(|v| (v * 3600.0).round() as i64);
            let (project_id, status) = import_project(
                db,
                ids,
                org,
                name,
                client_id,
                None,
                DEFAULT_COLOR,
                table.get(row, "Billability") == Some("Yes"),
                rate,
                false,
                table.get(row, "Status") == Some("Archived"),
                estimated,
                None,
            )
            .await?;
            bump(
                &mut summary.projects_created,
                &mut summary.skipped_existing,
                status,
            );

            if let Some(tasks_str) = table.get(row, tasks_key).filter(|t| !t.is_empty()) {
                for task_name in tasks_str.split(", ") {
                    let task_name = task_name.trim();
                    if task_name.is_empty() {
                        continue;
                    }
                    let (_, status) = import_task(
                        db,
                        ids,
                        org,
                        Some(project_id),
                        task_name,
                        None,
                        None,
                        None,
                        None,
                        None,
                        0,
                        None,
                    )
                    .await?;
                    bump(&mut summary.tasks_created, &mut summary.skipped_existing, status);
                }
            }
        }
    }
    Ok(())
}

async fn import_clockify_time_entries<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    timezone: &str,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    for field in [
        "Project",
        "Description",
        "User",
        "Group",
        "Email",
        "Tags",
        "Start Date",
        "Start Time",
        "End Date",
        "End Time",
    ] {
        table.require(field)?;
    }
    let task_key = ["Task", "Activity"]
        .into_iter()
        .find(|f| table.header.iter().any(|h| h == f))
        .ok_or_else(|| KejianError::BadRequest("Invalid CSV header, missing field: Task".into()))?;

    for row in &table.rows {
        let ((user_id, member_id), status) = import_user_member(
            db,
            ids,
            org,
            table.get(row, "Email").unwrap_or(""),
            table.get(row, "User").unwrap_or(""),
            None,
            None,
        )
        .await?;
        bump(&mut summary.users_created, &mut summary.skipped_existing, status);

        let is_break = table
            .get(row, "Type")
            .is_some_and(|t| t.eq_ignore_ascii_case("break"));
        let (client_id, project_id, task_id, tag_ids) = if is_break {
            (None, None, None, Vec::new())
        } else {
            let mut client_id = None;
            if let Some(name) = table.get(row, "Client").filter(|c| !c.is_empty()) {
                let (id, status) = import_client(db, ids, org, name, None, false).await?;
                bump(
                    &mut summary.clients_created,
                    &mut summary.skipped_existing,
                    status,
                );
                client_id = Some(id);
            }
            let mut project_id = None;
            if let Some(name) = table.get(row, "Project").filter(|p| !p.is_empty()) {
                let (id, status) = import_project(
                    db,
                    ids,
                    org,
                    name,
                    client_id,
                    None,
                    DEFAULT_COLOR,
                    false,
                    None,
                    false,
                    false,
                    None,
                    None,
                )
                .await?;
                bump(
                    &mut summary.projects_created,
                    &mut summary.skipped_existing,
                    status,
                );
                project_id = Some(id);
            }
            let mut task_id = None;
            if let Some(name) = table.get(row, task_key).filter(|t| !t.is_empty()) {
                let (id, status) = import_task(
                    db, ids, org, project_id, name, None, None, None, None, None, 0, None,
                )
                .await?;
                bump(&mut summary.tasks_created, &mut summary.skipped_existing, status);
                task_id = Some(id);
            }
            let mut tag_ids = Vec::new();
            if let Some(tags_str) = table.get(row, "Tags").filter(|t| !t.trim().is_empty()) {
                for tag in tags_str.split(", ") {
                    let tag = tag.trim();
                    if tag.is_empty() {
                        continue;
                    }
                    let (id, status) = import_tag(db, ids, org, tag, None).await?;
                    bump(&mut summary.tags_created, &mut summary.skipped_existing, status);
                    tag_ids.push(id);
                }
            }
            (client_id, project_id, task_id, tag_ids)
        };

        let description = table.get(row, "Description").unwrap_or("");
        if description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(KejianError::BadRequest(
                "Time entry description is too long".into(),
            ));
        }
        let billable = table.get(row, "Billable") == Some("Yes");
        let start = parse_csv_dt(
            table.get(row, "Start Date").unwrap_or(""),
            Some(table.get(row, "Start Time").unwrap_or("")),
            timezone,
        )
        .ok_or_else(|| KejianError::BadRequest("Start date or time are invalid".into()))?;
        let end = parse_csv_dt(
            table.get(row, "End Date").unwrap_or(""),
            Some(table.get(row, "End Time").unwrap_or("")),
            timezone,
        )
        .ok_or_else(|| KejianError::BadRequest("End date or time are invalid".into()))?;
        let entry_type = if is_break { "break" } else { "work" };

        let (_, status) = import_time_entry(
            db,
            org,
            user_id,
            member_id,
            project_id,
            client_id,
            task_id,
            description,
            billable,
            None,
            tag_ids,
            start,
            Some(end),
            entry_type,
            None,
        )
        .await?;
        bump(
            &mut summary.time_entries_created,
            &mut summary.skipped_existing,
            status,
        );
    }
    Ok(())
}

async fn import_harvest_clients<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    table.require("Client Name")?;

    for row in &table.rows {
        let (_, status) = import_client(
            db,
            ids,
            org,
            table.get(row, "Client Name").unwrap_or(""),
            None,
            false,
        )
        .await?;
        bump(
            &mut summary.clients_created,
            &mut summary.skipped_existing,
            status,
        );
    }
    Ok(())
}

async fn import_harvest_projects<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    for field in ["Client", "Project", "Budget", "Billable Hours"] {
        table.require(field)?;
    }

    for row in &table.rows {
        let mut client_id = None;
        if let Some(name) = table.get(row, "Client").filter(|c| !c.is_empty()) {
            let (id, status) = import_client(db, ids, org, name, None, false).await?;
            bump(
                &mut summary.clients_created,
                &mut summary.skipped_existing,
                status,
            );
            client_id = Some(id);
        }
        if let Some(name) = table.get(row, "Project").filter(|p| !p.is_empty()) {
            let estimated = table
                .get(row, "Budget")
                .and_then(parse_csv_decimal)
                .map(|v| (v * 3600.0).round() as i64)
                .filter(|&v| v != 0);
            let is_billable = table
                .get(row, "Billable Hours")
                .and_then(parse_csv_decimal)
                .is_some_and(|v| v >= 1.0);
            let (_, status) = import_project(
                db,
                ids,
                org,
                name,
                client_id,
                None,
                DEFAULT_COLOR,
                is_billable,
                None,
                false,
                false,
                estimated,
                None,
            )
            .await?;
            bump(
                &mut summary.projects_created,
                &mut summary.skipped_existing,
                status,
            );
        }
    }
    Ok(())
}

async fn import_harvest_time_entries<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    timezone: &str,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let text = parse_utf8(bytes)?;
    let table =
        CsvTable::parse(&text).ok_or_else(|| KejianError::BadRequest("Invalid CSV data".into()))?;
    for field in [
        "Date",
        "Hours",
        "Client",
        "Project",
        "Task",
        "Billable?",
        "First Name",
        "Last Name",
        "Notes",
    ] {
        table.require(field)?;
    }

    let tz: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
    for row in &table.rows {
        let first = table.get(row, "First Name").unwrap_or("");
        let last = table.get(row, "Last Name").unwrap_or("");
        let full_name = format!("{first} {last}").trim().to_string();
        let name_hash = &crate::util::deterministic_id(org, "harvest:user", &full_name)
            .simple()
            .to_string()[..8];
        let email = format!(
            "{}.{}-{name_hash}@solidtime-import.test",
            slugify(first),
            slugify(last),
        );
        let ((user_id, member_id), status) =
            import_user_member(db, ids, org, &email, &full_name, None, None).await?;
        bump(&mut summary.users_created, &mut summary.skipped_existing, status);

        let mut client_id = None;
        if let Some(name) = table.get(row, "Client").filter(|c| !c.is_empty()) {
            let (id, status) = import_client(db, ids, org, name, None, false).await?;
            bump(
                &mut summary.clients_created,
                &mut summary.skipped_existing,
                status,
            );
            client_id = Some(id);
        }

        let mut project_id = None;
        if let Some(name) = table.get(row, "Project").filter(|p| !p.is_empty()) {
            let (id, status) = import_project(
                db,
                ids,
                org,
                name,
                client_id,
                None,
                DEFAULT_COLOR,
                true,
                None,
                false,
                false,
                None,
                None,
            )
            .await?;
            bump(
                &mut summary.projects_created,
                &mut summary.skipped_existing,
                status,
            );
            project_id = Some(id);
        }

        let mut task_id = None;
        if let Some(name) = table.get(row, "Task").filter(|t| !t.is_empty()) {
            let (id, status) =
                import_task(db, ids, org, project_id, name, None, None, None, None, None, 0, None)
                    .await?;
            bump(&mut summary.tasks_created, &mut summary.skipped_existing, status);
            task_id = Some(id);
        }

        let notes = table.get(row, "Notes").unwrap_or("");
        if notes.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(KejianError::BadRequest(
                "Time entry note is too long".into(),
            ));
        }
        let billable = table.get(row, "Billable?") == Some("Yes");
        let date_str = table.get(row, "Date").unwrap_or("");
        let date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
            .map_err(|_| KejianError::BadRequest(format!("Date (\"{date_str}\") is invalid")))?;
        let hours_field = table.get(row, "Hours").unwrap_or("");
        let hours: f64 = parse_csv_decimal(hours_field)
            .ok_or_else(|| KejianError::BadRequest(format!("Hours (\"{hours_field}\") is invalid")))?;
        if !hours.is_finite() || hours < 0.0 || hours > 24.0 * 366.0 {
            return Err(KejianError::BadRequest(format!(
                "Hours (\"{hours_field}\") is out of range"
            )));
        }
        let midnight = date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| KejianError::BadRequest("invalid local time".into()))?;
        let start = local_to_utc(tz, midnight)
            .ok_or_else(|| KejianError::BadRequest("invalid local time".into()))?;
        let end = start
            + Duration::hours(hours.floor() as i64)
            + Duration::minutes((hours.fract() * 60.0).round() as i64);

        let (_, status) = import_time_entry(
            db,
            org,
            user_id,
            member_id,
            project_id,
            client_id,
            task_id,
            notes,
            billable,
            None,
            Vec::new(),
            start,
            Some(end),
            "work",
            None,
        )
        .await?;
        bump(
            &mut summary.time_entries_created,
            &mut summary.skipped_existing,
            status,
        );
    }
    Ok(())
}

async fn import_toggl_data_zip<C: sea_orm::ConnectionTrait>(
    db: &C,
    org: Id,
    bytes: &[u8],
    ids: &mut ImportIdMap,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let entries = zip_safe::read_zip_map(bytes)?;

    let clients_json = read_zip_json(&entries, "clients.json")?;
    for client in clients_json.as_array().into_iter().flatten() {
        let ext = json_id_guard(&client["id"])?;
        let (_, status) = import_client(
            db,
            ids,
            org,
            client["name"].as_str().unwrap_or(""),
            Some(&ext),
            client["archived"] == serde_json::json!(true),
        )
        .await?;
        bump(
            &mut summary.clients_created,
            &mut summary.skipped_existing,
            status,
        );
    }

    let tags_json = read_zip_json(&entries, "tags.json")?;
    for tag in tags_json.as_array().into_iter().flatten() {
        let (_, status) = import_tag(db, ids, org, tag["name"].as_str().unwrap_or(""), None).await?;
        bump(&mut summary.tags_created, &mut summary.skipped_existing, status);
    }

    let users_json = read_zip_json(&entries, "workspace_users.json")?;
    for user in users_json.as_array().into_iter().flatten() {
        let uid = json_id_guard(&user["uid"])?;
        let (_, status) = import_user_member(
            db,
            ids,
            org,
            user["email"].as_str().unwrap_or(""),
            user["name"].as_str().unwrap_or(""),
            Some(&uid),
            None,
        )
        .await?;
        bump(&mut summary.users_created, &mut summary.skipped_existing, status);
    }

    let projects_json = read_zip_json(&entries, "projects.json")?;
    for project in projects_json.as_array().into_iter().flatten() {
        let external = json_id_guard(&project["id"])?;
        let client_id = json_id_opt(&project["client_id"]).and_then(|cid| ids.client.get(&cid).copied());
        let color = project["color"].as_str().unwrap_or(DEFAULT_COLOR);
        if !is_valid_color(color) {
            return Err(KejianError::BadRequest("Invalid color".into()));
        }
        let rate = project["rate"].as_f64().map(|r| (r * 100.0).round() as i32);
        let (project_id, status) = import_project(
            db,
            ids,
            org,
            project["name"].as_str().unwrap_or(""),
            client_id,
            Some(&external),
            color,
            project["billable"] == serde_json::json!(true),
            rate,
            project["is_private"] != serde_json::json!(true),
            false,
            None,
            None,
        )
        .await?;
        bump(
            &mut summary.projects_created,
            &mut summary.skipped_existing,
            status,
        );

        let pm_path = format!("projects_users/{external}.json");
        if entries.contains_key(&pm_path) {
            let pm_file = read_zip_json(&entries, &pm_path)?;
            for pm in pm_file.as_array().into_iter().flatten() {
                let Some(uid_key) = json_id_opt(&pm["user_id"]) else {
                    continue;
                };
                let Some((user_id, member_id)) = ids.user.get(&uid_key).copied() else {
                    continue;
                };
                let pm_rate = pm["rate"].as_f64().map(|r| (r * 100.0).round() as i32);
                let _ = import_project_member(db, project_id, user_id, member_id, pm_rate).await?;
            }
        } else {
            summary
                .warnings
                .push(format!("Toggl ZIP 缺少可选文件 {pm_path}，已跳过项目成员映射"));
        }
    }

    let project_externals: Vec<String> = ids.project.keys().cloned().collect();
    for external in project_externals {
        let task_path = format!("tasks/{external}.json");
        let Ok(tasks_json) = read_zip_json(&entries, &task_path) else {
            continue;
        };
        let Some(project_id) = ids.project.get(&external).copied() else {
            continue;
        };
        for task in tasks_json.as_array().into_iter().flatten() {
            let task_ext = json_id_guard(&task["id"])?;
            let done_at = (task["active"] == serde_json::json!(false)).then(|| Utc::now().naive_utc());
            let (_, status) = import_task(
                db,
                ids,
                org,
                Some(project_id),
                task["name"].as_str().unwrap_or(""),
                Some(&task_ext),
                done_at,
                None,
                None,
                None,
                0,
                None,
            )
            .await?;
            bump(&mut summary.tasks_created, &mut summary.skipped_existing, status);
        }
    }
    Ok(())
}

/// Export organization data as a Solidtime-compatible ZIP (9 entity CSVs + `meta.json`).
pub async fn export_solidtime_zip(
    db: &sea_orm::DatabaseConnection,
    organization_id: Id,
) -> KejianResult<Vec<u8>> {
    let data = Repositories { db }.export_rows(organization_id).await?;

    let mut org_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut org_w,
        &[
            "id",
            "name",
            "billable_rate",
            "currency",
            "created_at",
            "updated_at",
        ],
    )?;
    csv_write_row(
        &mut org_w,
        &[
            &data.organizations.id.to_string(),
            &data.organizations.name,
            &data
                .organizations
                .billable_rate
                .map(|v| v.to_string())
                .unwrap_or_default(),
            &data.organizations.currency,
            &iso(data.organizations.created_at),
            &iso(data.organizations.updated_at),
        ],
    )?;
    let organizations_csv = csv_finish(org_w)?;

    let mut inv_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut inv_w,
        &[
            "id",
            "email",
            "organization_id",
            "role",
            "created_at",
            "updated_at",
        ],
    )?;
    for i in &data.invitations {
        csv_write_row(
            &mut inv_w,
            &[
                &i.id.to_string(),
                &i.email,
                &i.organization_id.to_string(),
                i.role.as_deref().unwrap_or(""),
                &iso(i.created_at),
                &iso(i.updated_at),
            ],
        )?;
    }
    let invitations_csv = csv_finish(inv_w)?;

    let mut te_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut te_w,
        &[
            "id",
            "description",
            "start",
            "end",
            "billable_rate",
            "billable",
            "type",
            "member_id",
            "user_id",
            "organization_id",
            "client_id",
            "project_id",
            "task_id",
            "tags",
            "is_imported",
            "still_active_email_sent_at",
            "created_at",
            "updated_at",
        ],
    )?;
    for e in &data.time_entries {
        let tags_json = serde_json::to_string(&e.tags_uuids()).unwrap_or_else(|_| "[]".into());
        csv_write_row(
            &mut te_w,
            &[
                &e.id.to_string(),
                &e.description,
                &e.start.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                &e.end_
                    .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
                    .unwrap_or_default(),
                &e.billable_rate.map(|v| v.to_string()).unwrap_or_default(),
                if e.billable { "true" } else { "false" },
                &e.type_,
                &e.member_id.to_string(),
                &e.user_id.to_string(),
                &e.organization_id.to_string(),
                &e.client_id.map(|v| v.to_string()).unwrap_or_default(),
                &e.project_id.map(|v| v.to_string()).unwrap_or_default(),
                &e.task_id.map(|v| v.to_string()).unwrap_or_default(),
                &tags_json,
                if e.is_imported { "true" } else { "false" },
                &iso(e.still_active_email_sent_at),
                &iso(e.created_at),
                &iso(e.updated_at),
            ],
        )?;
    }
    let time_entries_csv = csv_finish(te_w)?;

    let mut clients_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut clients_w,
        &[
            "id",
            "name",
            "organization_id",
            "archived_at",
            "created_at",
            "updated_at",
        ],
    )?;
    for c in &data.clients {
        csv_write_row(
            &mut clients_w,
            &[
                &c.id.to_string(),
                &c.name,
                &c.organization_id.to_string(),
                &iso(c.archived_at),
                &iso(c.created_at),
                &iso(c.updated_at),
            ],
        )?;
    }
    let clients_csv = csv_finish(clients_w)?;

    let mut projects_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut projects_w,
        &[
            "id",
            "name",
            "color",
            "billable_rate",
            "is_public",
            "client_id",
            "organization_id",
            "is_billable",
            "archived_at",
            "created_at",
            "updated_at",
        ],
    )?;
    for p in &data.projects {
        csv_write_row(
            &mut projects_w,
            &[
                &p.id.to_string(),
                &p.name,
                &p.color,
                &p.billable_rate.map(|v| v.to_string()).unwrap_or_default(),
                if p.is_public { "true" } else { "false" },
                &p.client_id.map(|v| v.to_string()).unwrap_or_default(),
                &p.organization_id.to_string(),
                if p.is_billable { "true" } else { "false" },
                &iso(p.archived_at),
                &iso(p.created_at),
                &iso(p.updated_at),
            ],
        )?;
    }
    let projects_csv = csv_finish(projects_w)?;

    let mut pm_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut pm_w,
        &[
            "id",
            "billable_rate",
            "project_id",
            "user_id",
            "member_id",
            "created_at",
            "updated_at",
        ],
    )?;
    for pm in &data.project_members {
        csv_write_row(
            &mut pm_w,
            &[
                &pm.id.to_string(),
                &pm.billable_rate.map(|v| v.to_string()).unwrap_or_default(),
                &pm.project_id.to_string(),
                &pm.user_id.to_string(),
                &pm.member_id.to_string(),
                &iso(pm.created_at),
                &iso(pm.updated_at),
            ],
        )?;
    }
    let project_members_csv = csv_finish(pm_w)?;

    let user_ids: Vec<Uuid> = data.members.iter().map(|m| m.user_id).collect();
    let user_map: HashMap<Uuid, (String, String)> = if user_ids.is_empty() {
        HashMap::new()
    } else {
        users::Entity::find()
            .filter(users::Column::Id.is_in(user_ids))
            .all(db)
            .await?
            .into_iter()
            .map(|u| (u.id, (u.name, u.email)))
            .collect()
    };

    let mut members_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut members_w,
        &[
            "id",
            "user_id",
            "name",
            "email",
            "organization_id",
            "billable_rate",
            "role",
            "created_at",
            "updated_at",
        ],
    )?;
    for m in &data.members {
        let (name, email) = user_map
            .get(&m.user_id)
            .map(|(n, e)| (n.as_str(), e.as_str()))
            .unwrap_or(("", ""));
        csv_write_row(
            &mut members_w,
            &[
                &m.id.to_string(),
                &m.user_id.to_string(),
                name,
                email,
                &m.organization_id.to_string(),
                &m.billable_rate.map(|v| v.to_string()).unwrap_or_default(),
                m.role.as_deref().unwrap_or(""),
                &iso(m.created_at),
                &iso(m.updated_at),
            ],
        )?;
    }
    let members_csv = csv_finish(members_w)?;

    let mut tasks_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut tasks_w,
        &[
            "id",
            "name",
            "project_id",
            "organization_id",
            "done_at",
            "created_at",
            "updated_at",
        ],
    )?;
    for t in &data.tasks {
        csv_write_row(
            &mut tasks_w,
            &[
                &t.id.to_string(),
                &t.name,
                &t.project_id.map(|v| v.to_string()).unwrap_or_default(),
                &t.organization_id.to_string(),
                &iso(t.done_at),
                &iso(t.created_at),
                &iso(t.updated_at),
            ],
        )?;
    }
    let tasks_csv = csv_finish(tasks_w)?;

    let mut tags_w = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut tags_w,
        &["id", "name", "organization_id", "created_at", "updated_at"],
    )?;
    for t in &data.tags {
        csv_write_row(
            &mut tags_w,
            &[
                &t.id.to_string(),
                &t.name,
                &t.organization_id.to_string(),
                &iso(t.created_at),
                &iso(t.updated_at),
            ],
        )?;
    }
    let tags_csv = csv_finish(tags_w)?;

    let meta = serde_json::json!({
        "id": Uuid::new_v4(),
        "version": "1.0",
        "organizations": [organization_id.to_string()],
        "exported_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    });
    let meta_json = serde_json::to_string_pretty(&meta)?;

    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let files: [(&str, &str); 10] = [
        ("organizations.csv", &organizations_csv),
        ("organization_invitations.csv", &invitations_csv),
        ("time_entries.csv", &time_entries_csv),
        ("clients.csv", &clients_csv),
        ("projects.csv", &projects_csv),
        ("project_members.csv", &project_members_csv),
        ("members.csv", &members_csv),
        ("tasks.csv", &tasks_csv),
        ("tags.csv", &tags_csv),
        ("meta.json", &meta_json),
    ];
    for (name, contents) in files {
        writer
            .start_file(name, options)
            .map_err(|e| KejianError::Internal(format!("zip error: {e}")))?;
        writer
            .write_all(contents.as_bytes())
            .map_err(|e| KejianError::Internal(format!("zip error: {e}")))?;
    }
    let cursor = writer
        .finish()
        .map_err(|e| KejianError::Internal(format!("zip error: {e}")))?;
    Ok(cursor.into_inner())
}

/// Export detailed time entries CSV (`TimeEntriesDetailedCsvExport` header).
pub async fn export_detailed_csv(
    db: &sea_orm::DatabaseConnection,
    organization_id: Id,
) -> KejianResult<String> {
    let entries = time_entries::Entity::find()
        .filter(
            Condition::all()
                .add(time_entries::Column::OrganizationId.eq(organization_id))
                .add(time_entries::Column::DeletedAt.is_null()),
        )
        .order_by_asc(time_entries::Column::Start)
        .all(db)
        .await?;

    let task_names: HashMap<Uuid, String> = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(organization_id))
        .all(db)
        .await?
        .into_iter()
        .map(|t| (t.id, t.name))
        .collect();
    let project_names: HashMap<Uuid, String> = projects::Entity::find()
        .filter(projects::Column::OrganizationId.eq(organization_id))
        .all(db)
        .await?
        .into_iter()
        .map(|p| (p.id, p.name))
        .collect();
    let client_names: HashMap<Uuid, String> = clients::Entity::find()
        .filter(clients::Column::OrganizationId.eq(organization_id))
        .all(db)
        .await?
        .into_iter()
        .map(|c| (c.id, c.name))
        .collect();
    let user_ids: Vec<Uuid> = entries.iter().map(|e| e.user_id).collect();
    let user_names: HashMap<Uuid, String> = if user_ids.is_empty() {
        HashMap::new()
    } else {
        users::Entity::find()
            .filter(users::Column::Id.is_in(user_ids))
            .all(db)
            .await?
            .into_iter()
            .map(|u| (u.id, u.name))
            .collect()
    };

    let mut writer = csv::Writer::from_writer(Vec::new());
    csv_write_row(
        &mut writer,
        &[
            "Description",
            "Task",
            "Project",
            "Client",
            "User",
            "Start",
            "End",
            "Duration",
            "Duration (decimal)",
            "Billable",
            "Break",
            "Tags",
        ],
    )?;

    for e in &entries {
        let task_name = e
            .task_id
            .and_then(|id| task_names.get(&id).map(String::as_str))
            .unwrap_or("");
        let project_name = e
            .project_id
            .and_then(|id| project_names.get(&id).map(String::as_str))
            .unwrap_or("");
        let client_name = e
            .client_id
            .and_then(|id| client_names.get(&id).map(String::as_str))
            .unwrap_or("");
        let user_name = user_names.get(&e.user_id).map(String::as_str).unwrap_or("");
        let duration = e.get_duration_seconds();
        let start_s = e.start.format("%Y-%m-%d %H:%M:%S").to_string();
        let end_s = e
            .end_
            .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();
        let dur_hms = duration
            .map(|s| format_interval_hms(Some(s)))
            .unwrap_or_default();
        let dur_dec = duration
            .map(|s| format!("{:.2}", s as f64 / 3600.0))
            .unwrap_or_default();
        let tags_joined = e
            .tags_uuids()
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>()
            .join(", ");

        csv_write_row(
            &mut writer,
            &[
                &e.description,
                task_name,
                project_name,
                client_name,
                user_name,
                &start_s,
                &end_s,
                &dur_hms,
                &dur_dec,
                if e.billable { "Yes" } else { "No" },
                if e.type_ == "break" { "Yes" } else { "No" },
                &tags_joined,
            ],
        )?;
    }

    csv_finish(writer)
}
