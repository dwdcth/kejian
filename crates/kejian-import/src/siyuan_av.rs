//! 思源笔记数据库（Attribute View / `storage/av/<id>.json`）→ 刻简内联多维数据库（`fdl_core::table_model::Base`）。
//!
//! - 完全确定性 ID 生成（`IdGen::seeded(1)`）与确定性时间戳，确保相同输入多次导入
//!   生成的 `<kejian-db>...</kejian-db>` JSON 逐字节一致（幂等重导）。
//! - 复用 `fdl_core::table::{field, ops, order}`，零新增依赖、零 `rusqlite` 依赖。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use chrono::NaiveDateTime;
use kejian_notes::fdl_core::table::{
    self, field, ops, Attachment, Base, Cond, DateFmt, DateRef, Field, FieldId, FieldOpts,
    FieldType, FilterOp, IdGen, NumberStyle, RecId, Record, Rollup, RowHeight, SelectOption,
    SortBy, Stat, Table, View, ViewKind, ViewOpts,
};
use serde_json::Value as Json;

/// 判断 JSON 对象是否为思源数据库（Attribute View）文件。
pub fn is_av_json(val: &Json) -> bool {
    val.is_object() && val.get("keyValues").is_some_and(Json::is_array)
}

/// 解析 14 位思源时间戳前缀（`YYYYMMDDHHMMSS`）为本地墙钟毫秒；非思源 ID 返回 `None`。
pub fn parse_siyuan_time_ms(id: &str) -> Option<i64> {
    if id.len() < 14 || !id.as_bytes()[..14].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let dt = NaiveDateTime::parse_from_str(&id[..14], "%Y%m%d%H%M%S").ok()?;
    Some(dt.and_utc().timestamp_millis())
}

fn wall_ms(unix_ms: i64) -> i64 {
    chrono::DateTime::from_timestamp_millis(unix_ms)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .naive_local()
                .and_utc()
                .timestamp_millis()
        })
        .unwrap_or(unix_ms)
}

fn keys(json: &Json) -> &[Json] {
    json["keyValues"].as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn s<'v>(v: &'v Json, k: &str) -> &'v str {
    v[k].as_str().unwrap_or_default()
}

fn color_slot(color: &str) -> u8 {
    color
        .parse::<u8>()
        .ok()
        .filter(|c| *c > 0)
        .map_or(0, |c| (c - 1) % 10)
}

fn number_format(f: &str) -> (NumberStyle, Option<&'static str>) {
    let cur = match f {
        "USD" | "usDollar" => "$",
        "CNY" | "yuan" => "¥",
        "EUR" | "euro" => "€",
        "GBP" | "pound" => "£",
        "JPY" | "yen" => "¥",
        "RUB" | "ruble" => "₽",
        "INR" | "rupee" => "₹",
        "KRW" | "won" => "₩",
        "TRY" | "turkishLira" => "₺",
        "CAD" | "canadianDollar" => "C$",
        "CHF" | "franc" => "CHF",
        "THB" => "฿",
        "AUD" => "A$",
        "HKD" => "HK$",
        "TWD" => "NT$",
        "MOP" => "MOP$",
        "SGD" => "S$",
        "NZD" => "NZ$",
        "ILS" => "₪",
        "SKK" => "Sk",
        "commas" => return (NumberStyle::Thousands, None),
        "percent" => return (NumberStyle::Percent, None),
        _ => return (NumberStyle::Plain, None),
    };
    (NumberStyle::Thousands, Some(cur))
}

fn map_field_type(key: &Json) -> FieldType {
    match s(key, "type") {
        "block" | "text" | "template" | "location" => FieldType::Text,
        "number" => {
            if number_format(s(key, "numberFormat")).1.is_some() {
                FieldType::Currency
            } else {
                FieldType::Number
            }
        }
        "date" => FieldType::Date,
        "select" => FieldType::SingleSelect,
        "mSelect" => FieldType::MultiSelect,
        "url" => FieldType::Url,
        "email" => FieldType::Email,
        "phone" => FieldType::Phone,
        "mAsset" => FieldType::Attachment,
        "created" => FieldType::CreatedTime,
        "updated" => FieldType::ModifiedTime,
        "checkbox" => FieldType::Checkbox,
        "relation" => FieldType::Link,
        "rollup" => FieldType::Lookup,
        "lineNumber" => FieldType::AutoNumber,
        _ => FieldType::Text,
    }
}

fn fresh_id(base: &mut Base, t: &Table) -> u64 {
    loop {
        let id = base.new_id();
        if !t.all_ids().any(|x| x == id) {
            return id;
        }
    }
}

fn layout(v: &Json) -> Option<&Json> {
    let ty = s(v, "type");
    let named = if ty.is_empty() || ty == "map" {
        "table"
    } else {
        ty
    };
    v.get(named).filter(|l| l.is_object()).or_else(|| {
        v.as_object()?
            .values()
            .find(|x| x.get("columns").or(x.get("fields")).is_some())
    })
}

fn active_view_json<'a>(json: &'a Json, preferred_view_id: Option<&str>) -> Option<&'a Json> {
    let views = json["views"].as_array()?;
    let pick = |id: &str| {
        if id.is_empty() {
            None
        } else {
            views.iter().find(|v| s(v, "id") == id)
        }
    };
    preferred_view_id
        .and_then(pick)
        .or_else(|| pick(s(json, "viewID")))
        .or_else(|| views.first())
}

fn item_ids(v: &Json) -> Vec<String> {
    let lay = layout(v);
    v["itemIds"]
        .as_array()
        .or_else(|| lay.and_then(|l| l["rowIds"].as_array()))
        .or_else(|| lay.and_then(|l| l["cardIds"].as_array()))
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn map_rollup(op: &str) -> (Rollup, bool) {
    match op {
        "" => (Rollup::Values, true),
        "Unique values" => (Rollup::Unique, true),
        "Count all" => (Rollup::CountAll, true),
        "Count values" | "Count not empty" => (Rollup::Count, true),
        "Sum" => (Rollup::Sum, true),
        "Average" => (Rollup::Average, true),
        "Min" | "Earliest" => (Rollup::Min, op == "Min"),
        "Max" | "Latest" => (Rollup::Max, op == "Max"),
        _ => (Rollup::Values, false),
    }
}

fn map_stat(op: &str) -> Option<Stat> {
    Some(match op {
        "Count all" => Stat::Count,
        "Count values" | "Count not empty" => Stat::Filled,
        "Count empty" => Stat::Empty,
        "Count unique values" => Stat::Unique,
        "Percent not empty" => Stat::PercentFilled,
        "Percent empty" => Stat::PercentEmpty,
        "Sum" => Stat::Sum,
        "Average" => Stat::Average,
        "Min" => Stat::Min,
        "Max" => Stat::Max,
        "Earliest" => Stat::Earliest,
        "Latest" => Stat::Latest,
        "Checked" => Stat::Checked,
        "Unchecked" => Stat::Unchecked,
        _ => return None,
    })
}

fn push_warning(warnings: &mut Vec<String>, msg: String) {
    if !warnings.iter().any(|w| w == &msg) {
        warnings.push(msg);
    }
}

struct Draft {
    av_id: String,
    table_idx: usize,
    fields: HashMap<String, FieldId>,
    ends: HashMap<String, FieldId>,
    links: HashMap<String, FieldId>,
    rows: HashMap<String, RecId>,
}

/// 将指定思源数据库（及其同库关联到的其他数据库）无损转换为 `Base`，主表恒位于 `tables[0]`。
pub fn convert_av_to_base(
    av_id: &str,
    view_id: Option<&str>,
    av_map: &BTreeMap<String, Json>,
    id_titles: &HashMap<String, String>,
    warnings: &mut Vec<String>,
    used_av_ids: Option<&mut HashSet<String>>,
) -> Option<Base> {
    if !av_map.contains_key(av_id) {
        return None;
    }

    // BFS 收集同组关联数据库，主表 av_id 恒排首位
    let mut group_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    queue.push_back(av_id.to_string());
    while let Some(cur) = queue.pop_front() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        let Some(json) = av_map.get(&cur) else {
            continue;
        };
        for k in keys(json) {
            let rel = s(&k["key"]["relation"], "avID");
            if !rel.is_empty() && av_map.contains_key(rel) && !seen.contains(rel) {
                queue.push_back(rel.to_string());
            }
        }
        group_ids.push(cur);
    }
    if group_ids.is_empty() {
        return None;
    }
    if let Some(used) = used_av_ids {
        for gid in &group_ids {
            used.insert(gid.clone());
            if let Some(canon) = av_map
                .get(gid)
                .and_then(|v| v["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                used.insert(canon.to_string());
            }
        }
    }

    let mut base = Base {
        ids: IdGen::seeded(1),
        ..Default::default()
    };
    let mut drafts: Vec<Draft> = Vec::with_capacity(group_ids.len());

    // Pass 1：构建所有表的字段结构与空记录
    for gid in &group_ids {
        let json = &av_map[gid];
        let raw_name = s(json, "name").trim();
        let name = if raw_name.is_empty() {
            "思源数据库"
        } else {
            raw_name
        };
        let tname = base.free_table_name(name, None);
        let mut t = Table {
            id: base.new_id(),
            name: tname.clone(),
            next_auto: 1,
            ..Default::default()
        };
        let mut d = Draft {
            av_id: gid.clone(),
            table_idx: base.tables.len(),
            fields: HashMap::new(),
            ends: HashMap::new(),
            links: HashMap::new(),
            rows: HashMap::new(),
        };

        let mut ks: Vec<&Json> = keys(json).iter().collect();
        let order: Vec<&str> = json["keyIDs"]
            .as_array()
            .map(|a| a.iter().filter_map(Json::as_str).collect())
            .unwrap_or_default();
        if !order.is_empty() {
            ks.sort_by_key(|k| {
                (
                    s(&k["key"], "type") != "block",
                    order
                        .iter()
                        .position(|o| *o == s(&k["key"], "id"))
                        .unwrap_or(usize::MAX),
                )
            });
        } else {
            ks.sort_by_key(|k| s(&k["key"], "type") != "block");
        }

        for k in &ks {
            let key = &k["key"];
            let raw_ty = s(key, "type");
            let ty = map_field_type(key);
            let mut opts = field::default_opts(ty);
            let (style, cur) = number_format(s(key, "numberFormat"));
            if matches!(ty, FieldType::Number | FieldType::Currency) {
                opts.style = style;
                if let Some(c) = cur {
                    opts.currency = c.into();
                    opts.style = NumberStyle::Plain;
                }
            }
            if ty.select() {
                for o in key["options"].as_array().into_iter().flatten() {
                    let oname = s(o, "name");
                    if !oname.is_empty()
                        && !opts.options.iter().any(|x: &SelectOption| x.name == oname)
                    {
                        opts.options.push(SelectOption {
                            id: fresh_id(&mut base, &t),
                            name: oname.into(),
                            color: color_slot(s(o, "color")),
                        });
                    }
                }
            }
            if ty == FieldType::Date || ty.is_date() {
                opts.date = DateFmt::Dash;
                let vals = k["values"].as_array().into_iter().flatten();
                opts.time = match raw_ty {
                    "created" => key["created"]["includeTime"].as_bool().unwrap_or(true),
                    "updated" => key["updated"]["includeTime"].as_bool().unwrap_or(true),
                    _ => vals.clone().any(|v| {
                        v["date"]["isNotEmpty"].as_bool() != Some(false)
                            && v["date"]["isNotTime"].as_bool() == Some(false)
                    }),
                };
            }
            match raw_ty {
                "template" => push_warning(
                    warnings,
                    format!("思源数据库「{tname}」中的模板列已转为文本并保留原模板定义"),
                ),
                "location" => push_warning(
                    warnings,
                    format!("思源数据库「{tname}」中的位置列已转为文本地址"),
                ),
                ""
                | "block"
                | "text"
                | "number"
                | "date"
                | "select"
                | "mSelect"
                | "url"
                | "email"
                | "phone"
                | "mAsset"
                | "created"
                | "updated"
                | "checkbox"
                | "relation"
                | "rollup"
                | "lineNumber" => {}
                other => push_warning(
                    warnings,
                    format!("思源数据库「{tname}」包含暂不支持的列类型「{other}」，值已置空"),
                ),
            }
            let raw_fname = s(key, "name").trim();
            let fname = t.free_field_name(
                if raw_fname.is_empty() {
                    "字段"
                } else {
                    raw_fname
                },
                None,
            );
            let desc = if raw_ty == "template" {
                s(key, "template").to_string()
            } else {
                s(key, "desc").to_string()
            };
            let f = Field {
                id: fresh_id(&mut base, &t),
                name: fname.clone(),
                ty,
                opts,
                desc,
            };
            d.fields.insert(s(key, "id").to_string(), f.id);
            t.fields.push(f);

            if raw_ty == "date"
                && k["values"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| v["date"]["hasEndDate"].as_bool() == Some(true))
            {
                let mut eo = field::default_opts(FieldType::Date);
                eo.date = DateFmt::Dash;
                eo.time = t.fields.last().is_some_and(|lf| lf.opts.time);
                let ef = Field {
                    id: fresh_id(&mut base, &t),
                    name: t.free_field_name(&format!("{fname}（结束）"), None),
                    ty: FieldType::Date,
                    opts: eo,
                    desc: String::new(),
                };
                d.ends.insert(s(key, "id").to_string(), ef.id);
                t.fields.push(ef);
                push_warning(
                    warnings,
                    format!("思源数据库「{tname}」的日期区间列「{fname}」已拆分为起止两列"),
                );
            }

            if raw_ty == "mAsset"
                && k["values"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|v| v["mAsset"].as_array().into_iter().flatten())
                    .any(|a| s(a, "content").contains("://"))
            {
                let lf = Field {
                    id: fresh_id(&mut base, &t),
                    name: t.free_field_name(&format!("{fname}（链接）"), None),
                    ty: FieldType::Text,
                    opts: FieldOpts::default(),
                    desc: String::new(),
                };
                d.links.insert(s(key, "id").to_string(), lf.id);
                t.fields.push(lf);
                push_warning(
                    warnings,
                    format!("思源数据库「{tname}」的附件外链已保留至「{fname}（链接）」列"),
                );
            }
        }

        let primary = ks.first().filter(|k| s(&k["key"], "type") == "block");
        let preferred_v = if gid == av_id { view_id } else { None };
        let mut rows: Vec<String> = Vec::new();
        if let Some(av_view) = active_view_json(json, preferred_v) {
            for rid in item_ids(av_view) {
                if !rows.contains(&rid) {
                    rows.push(rid);
                }
            }
        }
        for v in primary
            .and_then(|k| k["values"].as_array())
            .into_iter()
            .flatten()
        {
            let bid = s(v, "blockID");
            if !bid.is_empty() && !rows.iter().any(|r| r == bid) {
                rows.push(bid.to_string());
            }
        }
        if primary.is_none() {
            for k in &ks {
                for v in k["values"].as_array().into_iter().flatten() {
                    let bid = s(v, "blockID");
                    if !bid.is_empty() && !rows.iter().any(|r| r == bid) {
                        rows.push(bid.to_string());
                    }
                }
            }
        }

        let mut ids = base.take_ids();
        for (row, ord) in rows
            .iter()
            .zip(table::order::keys_between(None, None, rows.len()))
        {
            let made = parse_siyuan_time_ms(row).unwrap_or(0);
            let r = Record {
                id: ids.fresh(),
                created: made,
                modified: made,
                auto: t.next_auto,
                ord,
                ..Default::default()
            };
            t.next_auto += 1;
            d.rows.insert(row.clone(), r.id);
            t.records.push(r);
        }
        base.ids = ids;
        base.tables.push(t);
        drafts.push(d);
    }

    // Pass 2：回填关联/汇总定义、单元格值与视图
    let by_av: HashMap<&str, usize> = drafts
        .iter()
        .enumerate()
        .map(|(idx, d)| (d.av_id.as_str(), idx))
        .collect();

    for n in 0..drafts.len() {
        let json = &av_map[&drafts[n].av_id];
        let tname = base.tables[drafts[n].table_idx].name.clone();

        for k in keys(json) {
            let key = &k["key"];
            let Some(&fid) = drafts[n].fields.get(s(key, "id")) else {
                continue;
            };
            match s(key, "type") {
                "relation" => {
                    let target_av = s(&key["relation"], "avID");
                    let to = by_av.get(target_av).copied();
                    let back = to.and_then(|m| {
                        key["relation"]["isTwoWay"]
                            .as_bool()
                            .filter(|b| *b)
                            .and_then(|_| {
                                drafts[m]
                                    .fields
                                    .get(s(&key["relation"], "backKeyID"))
                                    .copied()
                            })
                    });
                    let tid = to.map(|m| base.tables[drafts[m].table_idx].id);
                    let f = base.tables[drafts[n].table_idx]
                        .field_mut(fid)
                        .expect("field created in pass 1");
                    match tid {
                        Some(tid) => {
                            f.opts.link_table = Some(tid);
                            f.opts.back = back;
                        }
                        None => {
                            f.ty = FieldType::Text;
                            f.opts = FieldOpts::default();
                            push_warning(
                                warnings,
                                format!(
                                    "思源数据库「{tname}」的关联列「{}」目标库缺失（{target_av}），已降级为文本",
                                    f.name
                                ),
                            );
                        }
                    }
                }
                "rollup" => {
                    let r = &key["rollup"];
                    let rel_key_id = s(r, "relationKeyID");
                    let via = drafts[n].fields.get(rel_key_id).copied();
                    let other = keys(json)
                        .iter()
                        .find(|x| s(&x["key"], "id") == rel_key_id)
                        .and_then(|x| by_av.get(s(&x["key"]["relation"], "avID")).copied());
                    let target = other
                        .and_then(|m| drafts[m].fields.get(s(r, "keyID")).copied());
                    let calc_op = s(&r["calc"], "operator");
                    let (fold, exact) = map_rollup(calc_op);
                    if !exact {
                        push_warning(
                            warnings,
                            format!("思源数据库「{tname}」暂不支持汇总函数「{calc_op}」，已近似映射"),
                        );
                    }
                    let f = base.tables[drafts[n].table_idx]
                        .field_mut(fid)
                        .expect("field created in pass 1");
                    match (via, target) {
                        (Some(via), Some(target)) => {
                            f.opts.via = Some(via);
                            f.opts.target = Some(target);
                            f.opts.rollup = fold;
                        }
                        _ => {
                            f.ty = FieldType::Text;
                            f.opts = FieldOpts::default();
                            push_warning(
                                warnings,
                                format!(
                                    "思源数据库「{tname}」的汇总列「{}」关联目标缺失，已降级为文本",
                                    f.name
                                ),
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        let d = &drafts[n];
        let mut ids = base.take_ids();
        for k in keys(json) {
            let key = &k["key"];
            let ty = s(key, "type");
            let Some(&fid) = d.fields.get(s(key, "id")) else {
                continue;
            };
            for v in k["values"].as_array().into_iter().flatten() {
                let Some(&rid) = d.rows.get(s(v, "blockID")) else {
                    continue;
                };
                let link_rows: Vec<RecId> = if ty == "relation" {
                    let target_av = s(&key["relation"], "avID");
                    by_av
                        .get(target_av)
                        .map(|&m| {
                            v["relation"]["blockIDs"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Json::as_str)
                                .filter_map(|b| drafts[m].rows.get(b).copied())
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };

                let t = &mut base.tables[d.table_idx];
                let mut extra: Vec<(FieldId, table::Value)> = Vec::new();
                let mut stamp: Option<(bool, i64)> = None;
                let value = match ty {
                    "block" => {
                        let b = &v["block"];
                        let detached = v["isDetached"].as_bool() == Some(true);
                        let bid = s(b, "id");
                        if let Some(c) = b["created"].as_i64().filter(|c| *c > 0) {
                            stamp = Some((true, wall_ms(c)));
                        }
                        let text = Some(s(b, "content").trim().to_string())
                            .filter(|c| !c.is_empty())
                            .or_else(|| {
                                (!detached && !bid.is_empty())
                                    .then(|| id_titles.get(bid).cloned())
                                    .flatten()
                            })
                            .unwrap_or_default();
                        table::Value::Text(text)
                    }
                    "text" | "url" | "email" | "phone" | "template" => {
                        table::Value::Text(s(&v[ty], "content").to_string())
                    }
                    "location" => table::Value::Text(
                        v["location"]["address"]
                            .as_str()
                            .or_else(|| v["location"]["content"].as_str())
                            .unwrap_or_default()
                            .to_string(),
                    ),
                    "number" => {
                        if v["number"]["isNotEmpty"].as_bool() == Some(false) {
                            table::Value::Empty
                        } else {
                            v["number"]["content"]
                                .as_f64()
                                .map_or(table::Value::Empty, table::Value::Number)
                        }
                    }
                    "date" => {
                        let o = &v["date"];
                        if let (Some(&end_fid), true, Some(ms)) = (
                            d.ends.get(s(key, "id")),
                            o["hasEndDate"].as_bool() == Some(true)
                                && o["isNotEmpty2"].as_bool() != Some(false),
                            o["content2"].as_i64(),
                        ) {
                            extra.push((end_fid, table::Value::Date(wall_ms(ms))));
                        }
                        if o["isNotEmpty"].as_bool() == Some(false) {
                            table::Value::Empty
                        } else {
                            o["content"]
                                .as_i64()
                                .map_or(table::Value::Empty, |ms| table::Value::Date(wall_ms(ms)))
                        }
                    }
                    "created" | "updated" => {
                        let ms = v[ty]["content"]
                            .as_i64()
                            .filter(|m| *m > 0)
                            .or_else(|| {
                                v[if ty == "created" {
                                    "createdAt"
                                } else {
                                    "updatedAt"
                                }]
                                .as_i64()
                                .filter(|m| *m > 0)
                            });
                        if let Some(ms) = ms {
                            stamp = Some((ty == "created", wall_ms(ms)));
                        }
                        table::Value::Empty
                    }
                    "select" | "mSelect" => {
                        let f = t.field_mut(fid).expect("field created in pass 1");
                        let mut picked = Vec::new();
                        for o in v["mSelect"]
                            .as_array()
                            .or_else(|| v["select"].as_array())
                            .into_iter()
                            .flatten()
                        {
                            let name = s(o, "content").trim();
                            if name.is_empty() {
                                continue;
                            }
                            let id = match f.option_named(name) {
                                Some(existing) => existing.id,
                                None => {
                                    let id = ids.fresh();
                                    f.opts.options.push(SelectOption {
                                        id,
                                        name: name.into(),
                                        color: color_slot(s(o, "color")),
                                    });
                                    id
                                }
                            };
                            if !picked.contains(&id) {
                                picked.push(id);
                            }
                        }
                        if f.ty == FieldType::SingleSelect {
                            picked.truncate(1);
                        }
                        table::Value::Select(picked)
                    }
                    "checkbox" => {
                        table::Value::Bool(v["checkbox"]["checked"].as_bool() == Some(true))
                    }
                    "mAsset" => {
                        let mut files = Vec::new();
                        let mut web = Vec::new();
                        for a in v["mAsset"].as_array().into_iter().flatten() {
                            let c = s(a, "content");
                            if c.is_empty() {
                                continue;
                            }
                            if c.contains("://") {
                                web.push(c.to_string());
                                continue;
                            }
                            let name = Some(s(a, "name").trim())
                                .filter(|x| !x.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| {
                                    c.rsplit('/').next().unwrap_or(c).to_string()
                                });
                            files.push(Attachment {
                                path: c.to_string(),
                                name,
                            });
                        }
                        if let Some(&lf) = d.links.get(s(key, "id"))
                            && !web.is_empty()
                        {
                            extra.push((lf, table::Value::Text(web.join("\n"))));
                        }
                        table::Value::Files(files)
                    }
                    "relation" => {
                        if t.field(fid).is_some_and(|f| f.ty == FieldType::Link) {
                            table::Value::Links(link_rows)
                        } else {
                            let txt = v["relation"]["contents"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|c| s(&c["block"], "content").to_string())
                                .filter(|c| !c.is_empty())
                                .collect::<Vec<_>>()
                                .join(", ");
                            table::Value::Text(txt)
                        }
                    }
                    _ => table::Value::Empty,
                };
                let r = t.record_mut(rid).expect("record created in pass 1");
                if let Some(ms) = v["updatedAt"].as_i64().filter(|m| *m > 0) {
                    r.modified = r.modified.max(wall_ms(ms));
                }
                r.set(fid, value);
                for (ef, ev) in extra {
                    r.set(ef, ev);
                }
                match stamp {
                    Some((true, ms)) => r.created = ms,
                    Some((false, ms)) => r.modified = ms,
                    None => {}
                }
            }
        }
        base.ids = ids;

        let t = &mut base.tables[d.table_idx];
        for r in &mut t.records {
            if r.modified < r.created {
                r.modified = r.created;
            }
        }

        let preferred_v = if drafts[n].av_id == av_id {
            view_id
        } else {
            None
        };
        let target_v_id = preferred_v
            .filter(|id| !id.is_empty())
            .or_else(|| {
                let id = s(json, "viewID");
                (!id.is_empty()).then_some(id)
            });

        let view_list = json["views"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let mut active_pos: Option<usize> = None;
        for sv in view_list {
            let mut v = build_view(&base, &drafts[n], sv, warnings);
            v.name = base.tables[drafts[n].table_idx].free_view_name(&v.name);
            v.id = base.new_id();
            if target_v_id.is_some_and(|tid| tid == s(sv, "id")) {
                active_pos = Some(base.tables[drafts[n].table_idx].views.len());
            }
            base.tables[drafts[n].table_idx].views.push(v);
        }
        if let Some(pos) = active_pos
            && pos > 0
        {
            let v = base.tables[drafts[n].table_idx].views.remove(pos);
            base.tables[drafts[n].table_idx].views.insert(0, v);
        }
        if base.tables[drafts[n].table_idx].views.is_empty() {
            let id = base.new_id();
            base.tables[drafts[n].table_idx].views.push(View {
                id,
                name: "表格视图".into(),
                kind: ViewKind::Grid,
                opts: ViewOpts::default(),
            });
        }
    }

    // 重算全部计算列 / 查找引用列
    Some(ops::Doc::new(base).base)
}

fn build_view(base: &Base, d: &Draft, sv: &Json, warnings: &mut Vec<String>) -> View {
    let t = &base.tables[d.table_idx];
    let lay = layout(sv);
    let ty = s(sv, "type");
    let mut opts = ViewOpts::default();
    let mut kind = match ty {
        "kanban" => ViewKind::Kanban,
        "calendar" => ViewKind::Calendar,
        _ => ViewKind::Grid,
    };
    if matches!(ty, "gallery" | "list") {
        opts.row_height = if ty == "gallery" {
            RowHeight::Tall
        } else {
            RowHeight::Short
        };
        push_warning(
            warnings,
            format!("思源数据库视图「{}」({ty}) 已近似映射为表格视图", s(sv, "name")),
        );
    }

    let cols = lay
        .and_then(|l| l["columns"].as_array().or_else(|| l["fields"].as_array()))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut pinned = 0usize;
    for (i, c) in cols.iter().enumerate() {
        let Some(&fid) = d.fields.get(s(c, "id")) else {
            continue;
        };
        opts.order.push(fid);
        for extra in [d.ends.get(s(c, "id")), d.links.get(s(c, "id"))]
            .into_iter()
            .flatten()
        {
            opts.order.push(*extra);
        }
        if c["hidden"].as_bool() == Some(true) {
            opts.hidden.insert(fid);
        }
        if let Some(w) = s(c, "width")
            .trim_end_matches("px")
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|w| *w > 0.0)
        {
            opts.widths.insert(fid, w.max(table::MIN_WIDTH));
        }
        if c["pin"].as_bool() == Some(true) && pinned == i {
            pinned += 1;
        }
        let op = s(&c["calc"], "operator");
        if !op.is_empty() {
            match map_stat(op) {
                Some(st) => {
                    opts.stats.insert(fid, st);
                }
                None => push_warning(warnings, format!("暂不支持思源列统计「{op}」")),
            }
        }
    }
    opts.frozen = pinned;

    let filters = if sv["filters"].is_null() {
        lay.map_or(&Json::Null, |l| &l["filters"])
    } else {
        &sv["filters"]
    };
    let (all, leaves) = flatten_filters(filters, warnings);
    opts.filter.all = all;
    for f in leaves {
        let Some(&fid) = d.fields.get(s(f, "column")) else {
            continue;
        };
        let Some(field) = t.field(fid) else {
            continue;
        };
        match build_cond(field, f) {
            Ok(cs) => opts.filter.conds.extend(cs),
            Err(CondSkip::UnsupportedRelativeDate) => {
                push_warning(warnings, "暂不支持思源相对日期筛选组合".into());
            }
            Err(CondSkip::UnsupportedOp) => {
                let op = s(f, "operator");
                if !op.is_empty() {
                    push_warning(warnings, format!("暂不支持思源筛选操作符「{op}」"));
                }
            }
            Err(CondSkip::Empty) => {}
        }
    }

    let sorts = if sv["sorts"].is_null() {
        lay.map_or(&Json::Null, |l| &l["sorts"])
    } else {
        &sv["sorts"]
    };
    for so in sorts.as_array().into_iter().flatten() {
        if let Some(&fid) = d.fields.get(s(so, "column")) {
            opts.sorts.push(SortBy {
                field: fid,
                desc: s(so, "order") == "DESC",
            });
        }
    }

    let g = &sv["group"];
    if let Some(&fid) = d.fields.get(s(g, "field")) {
        if g["method"].as_u64().unwrap_or(0) != 0 {
            push_warning(warnings, "思源分组细粒度规则已简化为按原值分组".into());
        }
        let is_single = t
            .field(fid)
            .is_some_and(|x| x.ty == FieldType::SingleSelect);
        if kind == ViewKind::Kanban && is_single {
            opts.stack = Some(fid);
        } else {
            opts.groups.push(SortBy {
                field: fid,
                desc: g["order"].as_u64() == Some(1),
            });
        }
    }

    if kind == ViewKind::Kanban && opts.stack.is_none() {
        match t.fields.iter().find(|f| f.ty == FieldType::SingleSelect) {
            Some(f) if opts.groups.is_empty() => opts.stack = Some(f.id),
            _ => {
                kind = ViewKind::Grid;
                push_warning(warnings, "看板视图缺少单选列，已降级为表格视图".into());
            }
        }
    }
    if kind == ViewKind::Calendar {
        opts.date = t
            .fields
            .iter()
            .find(|f| f.ty == FieldType::Date)
            .map(|f| f.id);
        opts.end = opts.date.and_then(|start| {
            d.ends
                .iter()
                .find(|(k, _)| d.fields.get(*k) == Some(&start))
                .map(|(_, e)| *e)
        });
        if opts.date.is_none() {
            kind = ViewKind::Grid;
            push_warning(warnings, "日历视图缺少日期列，已降级为表格视图".into());
        }
    }

    if !sv["conditionalColors"]
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        push_warning(warnings, "思源条件着色规则暂未导入".into());
    }

    let name = Some(s(sv, "name").trim())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| kind.label().into());
    View {
        id: 0,
        name,
        kind,
        opts,
    }
}

fn flatten_filters<'j>(f: &'j Json, warnings: &mut Vec<String>) -> (bool, Vec<&'j Json>) {
    match f {
        Json::Array(list) => (true, list.iter().collect()),
        Json::Object(_) if f["filters"].is_array() => {
            let all = s(f, "combination") != "or";
            let mut out = Vec::new();
            fn walk<'j>(
                f: &'j Json,
                all: bool,
                out: &mut Vec<&'j Json>,
                warnings: &mut Vec<String>,
            ) {
                for x in f["filters"].as_array().into_iter().flatten() {
                    if x["filters"].is_array() {
                        if (s(x, "combination") != "or") == all
                            || x["filters"].as_array().is_some_and(|a| a.len() <= 1)
                        {
                            walk(x, all, out, warnings);
                        } else {
                            push_warning(
                                warnings,
                                "思源嵌套异逻辑筛选组已跳过".into(),
                            );
                        }
                    } else {
                        out.push(x);
                    }
                }
            }
            walk(f, all, &mut out, warnings);
            (all, out)
        }
        Json::Object(_) if !s(f, "column").is_empty() => (true, vec![f]),
        _ => (true, Vec::new()),
    }
}

enum CondSkip {
    Empty,
    UnsupportedRelativeDate,
    UnsupportedOp,
}

fn build_cond(field: &Field, f: &Json) -> Result<Vec<Cond>, CondSkip> {
    let op = s(f, "operator");
    let v = &f["value"];
    let is_date = field.ty.is_date();
    let mk = |op: FilterOp, value: String| Cond {
        field: field.id,
        op,
        value,
        date: DateRef::Exact,
    };
    let text = |v: &Json, second: bool| -> String {
        match s(v, "type") {
            "number" => v["number"]["content"]
                .as_f64()
                .map(field::plain_number)
                .unwrap_or_default(),
            "date" | "created" | "updated" => {
                let o = &v[s(v, "type")];
                o[if second { "content2" } else { "content" }]
                    .as_i64()
                    .map(|ms| field::iso(wall_ms(ms), false))
                    .unwrap_or_default()
            }
            "select" | "mSelect" => v["mSelect"]
                .as_array()
                .or_else(|| v["select"].as_array())
                .into_iter()
                .flatten()
                .map(|o| s(o, "content").to_string())
                .collect::<Vec<_>>()
                .join(","),
            "checkbox" => (v["checkbox"]["checked"].as_bool() == Some(true)).to_string(),
            "block" => s(&v["block"], "content").to_string(),
            t if !t.is_empty() => v[t]["content"].as_str().map(str::to_string).unwrap_or_default(),
            _ => String::new(),
        }
    };
    let relative = |r: &Json| -> Option<DateRef> {
        if r.is_null() {
            return None;
        }
        let (count, unit, dir) = (
            r["count"].as_i64().unwrap_or(1),
            r["unit"].as_i64().unwrap_or(0),
            r["direction"].as_i64().unwrap_or(0),
        );
        Some(match (unit, dir, count) {
            (0, 0, _) => DateRef::Today,
            (0, 1, 1) => DateRef::Tomorrow,
            (0, -1, 1) => DateRef::Yesterday,
            (1, 0, _) => DateRef::ThisWeek,
            (1, -1, 1) => DateRef::LastWeek,
            (1, 1, 1) => DateRef::NextWeek,
            (2, 0, _) => DateRef::ThisMonth,
            (2, -1, 1) => DateRef::LastMonth,
            (2, 1, 1) => DateRef::NextMonth,
            (0, -1, 7) => DateRef::Past7,
            (0, 1, 7) => DateRef::Next7,
            (0, -1, 30) => DateRef::Past30,
            (0, 1, 30) => DateRef::Next30,
            _ => return None,
        })
    };
    let with_date = |mut c: Cond| -> Result<Cond, CondSkip> {
        if is_date && !f["relativeDate"].is_null() {
            let Some(d) = relative(&f["relativeDate"]) else {
                return Err(CondSkip::UnsupportedRelativeDate);
            };
            c.date = d;
            c.value.clear();
        }
        Ok(c)
    };
    let one = |op: FilterOp| -> Result<Vec<Cond>, CondSkip> {
        with_date(mk(op, text(v, false))).map(|c| vec![c])
    };
    match op {
        "=" if field.ty == FieldType::Checkbox => Ok(vec![mk(FilterOp::Is, text(v, false))]),
        "Is true" => Ok(vec![mk(FilterOp::Is, "true".into())]),
        "Is false" => Ok(vec![mk(FilterOp::Is, "false".into())]),
        "=" | "Contains any item" => one(FilterOp::Is),
        "!=" | "Does not contain any item" => one(FilterOp::IsNot),
        ">" => one(if is_date {
            FilterOp::After
        } else {
            FilterOp::Gt
        }),
        "<" => one(if is_date {
            FilterOp::Before
        } else {
            FilterOp::Lt
        }),
        ">=" if !is_date => one(FilterOp::Ge),
        "<=" if !is_date => one(FilterOp::Le),
        "Contains" => one(FilterOp::Contains),
        "Does not contains" => one(FilterOp::NotContains),
        "Is empty" => Ok(vec![mk(FilterOp::Empty, String::new())]),
        "Is not empty" => Ok(vec![mk(FilterOp::NotEmpty, String::new())]),
        "Is between" if !is_date && field.ty.numeric() => Ok(vec![
            mk(FilterOp::Ge, text(v, false)),
            mk(FilterOp::Le, text(&f["value2"], false)),
        ]),
        _ => Err(CondSkip::UnsupportedOp),
    }
    .and_then(|cs| {
        let kept: Vec<_> = cs
            .into_iter()
            .filter(|c| !c.op.needs_value() || !c.value.is_empty() || c.date != DateRef::Exact)
            .collect();
        if kept.is_empty() {
            Err(CondSkip::Empty)
        } else {
            Ok(kept)
        }
    })
}
