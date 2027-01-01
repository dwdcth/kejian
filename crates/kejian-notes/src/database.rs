//! Notion 风格内联多维数据库模块（零 `rusqlite` 依赖）。
//!
//! 复用 `fdl_core::table_model` 与 `fdl_core::table::{calc, csv, formula, ops, query}`，
//! 以 JSON 载荷无损嵌入 Quiet DocxXML 自定义标签 `<kejian-db>...</kejian-db>`，
//! 支持表格/看板双视图、实时公式计算、字段排序、列统计与 Markdown 导出。

use std::collections::HashSet;

pub use fdl_core::table::{csv, field, formula, ops, query};
pub use fdl_core::table_model::{
    Base, Field, FieldId, FieldOpts, FieldType, IdGen, NumberStyle, OptId, RecId, Record,
    SelectOption, SortBy, Stat, Table, TableId, Value, View, ViewId, ViewKind, ViewOpts,
};

/// DocxXML 中内联数据库的标签名。
pub const INLINE_DB_TAG: &str = "kejian-db";

/// DocxXML 中实时文档目录块的标签名。
pub const INLINE_TOC_TAG: &str = "kejian-toc";

/// 判断 DocxXML 自定义标签是否为内联数据库。
#[inline]
pub fn is_inline_db_tag(tag: &str) -> bool {
    tag == INLINE_DB_TAG
}

/// 判断 DocxXML 自定义标签是否为实时文档目录。
#[inline]
pub fn is_inline_toc_tag(tag: &str) -> bool {
    tag == INLINE_TOC_TAG
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(semi) = after.find(';') {
            let ent = &after[..semi];
            let repl = match ent {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                _ => None,
            };
            if let Some(c) = repl {
                out.push(c);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn rehydrate_ids(base: &mut Base) {
    let seed = uuid::Uuid::new_v4().as_u128() as u64;
    let mut id_gen = IdGen::seeded(seed.max(1));
    let taken: Vec<u64> = base.all_ids().collect();
    id_gen.take(taken);
    base.ids = id_gen;
}

fn canonicalize_json(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(String, serde_json::Value)> =
                std::mem::take(map).into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (k, mut v) in entries {
                canonicalize_json(&mut v);
                if k == "hidden"
                    && let serde_json::Value::Array(arr) = &mut v
                {
                    arr.sort_by_key(|x| x.as_u64().unwrap_or(u64::MAX));
                }
                map.insert(k, v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                canonicalize_json(v);
            }
        }
        _ => {}
    }
}

/// 将 `Base` 序列化为可无损写入 DocxXML 的 `<kejian-db>...</kejian-db>` 元素（键序确定性，保障幂等比较与同步 diff 稳定）。
/// 序列化失败时显式返回错误，禁止回退 `{}` 导致整表丢失。
pub fn serialize_inline_db(base: &Base) -> kejian_core::KejianResult<String> {
    let mut val = serde_json::to_value(base).map_err(|e| {
        kejian_core::KejianError::Internal(format!("serialize inline db failed: {e}"))
    })?;
    canonicalize_json(&mut val);
    let json = serde_json::to_string(&val).map_err(|e| {
        kejian_core::KejianError::Internal(format!("serialize inline db failed: {e}"))
    })?;
    Ok(format!(
        "<{INLINE_DB_TAG}>{}</{INLINE_DB_TAG}>",
        xml_escape(&json)
    ))
}

/// 从 `<kejian-db>...</kejian-db>` XML 片段解析并重算所有计算列。
pub fn parse_inline_db(xml: &str) -> Option<Base> {
    let start_tag = format!("<{INLINE_DB_TAG}");
    let open = xml.find(&start_tag)?;
    let start_len = INLINE_DB_TAG.len() + 1;
    let after_name = &xml[open + start_len..];
    let gt = after_name.find('>')?;
    if gt > 0 && after_name.as_bytes()[gt - 1] == b'/' {
        return None;
    }
    let body_start = &after_name[gt + 1..];
    let close_tag = format!("</{INLINE_DB_TAG}>");
    let end = body_start.rfind(&close_tag)?;
    let raw_inner = body_start[..end].trim();
    let json_str = if let Some(c) = raw_inner
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        c.to_string()
    } else {
        xml_unescape(raw_inner)
    };
    let mut base: Base = serde_json::from_str(&json_str).ok()?;
    rehydrate_ids(&mut base);
    let recalced = ops::Doc::new(base).base;
    Some(recalced)
}

/// 构造开箱即用的 Notion 风格项目内联数据库（含公式列与表格/看板双视图）。
pub fn default_notion_db(title: &str, start_kanban: bool) -> Base {
    let clean_title = if title.trim().is_empty() {
        "项目数据库"
    } else {
        title.trim()
    };
    let now = fdl_core::table_model::field::now();
    let seed = uuid::Uuid::new_v4().as_u128() as u64;
    let mut base = Base {
        ids: IdGen::seeded(seed.max(1)),
        ..Default::default()
    };

    let t_id = base.new_id();
    let f_name = Field {
        id: base.new_id(),
        name: "名称".into(),
        ty: FieldType::Text,
        opts: field::default_opts(FieldType::Text),
        desc: String::new(),
    };
    let opt_todo = SelectOption {
        id: base.new_id(),
        name: "待办".into(),
        color: 9,
    };
    let opt_doing = SelectOption {
        id: base.new_id(),
        name: "进行中".into(),
        color: 4,
    };
    let opt_done = SelectOption {
        id: base.new_id(),
        name: "已完成".into(),
        color: 2,
    };
    let mut status_opts = field::default_opts(FieldType::SingleSelect);
    status_opts.options = vec![opt_todo.clone(), opt_doing.clone(), opt_done.clone()];
    let f_status = Field {
        id: base.new_id(),
        name: "状态".into(),
        ty: FieldType::SingleSelect,
        opts: status_opts,
        desc: String::new(),
    };

    let tag_core = SelectOption {
        id: base.new_id(),
        name: "核心".into(),
        color: 1,
    };
    let tag_design = SelectOption {
        id: base.new_id(),
        name: "设计".into(),
        color: 3,
    };
    let tag_doc = SelectOption {
        id: base.new_id(),
        name: "文档".into(),
        color: 7,
    };
    let tag_urgent = SelectOption {
        id: base.new_id(),
        name: "紧急".into(),
        color: 0,
    };
    let mut tag_opts = field::default_opts(FieldType::MultiSelect);
    tag_opts.options = vec![
        tag_core.clone(),
        tag_design.clone(),
        tag_doc.clone(),
        tag_urgent,
    ];
    let f_tags = Field {
        id: base.new_id(),
        name: "标签".into(),
        ty: FieldType::MultiSelect,
        opts: tag_opts,
        desc: String::new(),
    };

    let mut hours_opts = field::default_opts(FieldType::Number);
    hours_opts.precision = Some(1);
    let f_hours = Field {
        id: base.new_id(),
        name: "工时".into(),
        ty: FieldType::Number,
        opts: hours_opts,
        desc: String::new(),
    };

    let f_progress = Field {
        id: base.new_id(),
        name: "进度".into(),
        ty: FieldType::Progress,
        opts: field::default_opts(FieldType::Progress),
        desc: String::new(),
    };

    let f_done = Field {
        id: base.new_id(),
        name: "完成".into(),
        ty: FieldType::Checkbox,
        opts: field::default_opts(FieldType::Checkbox),
        desc: String::new(),
    };

    let mut cost_opts = field::default_opts(FieldType::Formula);
    cost_opts.formula = "{工时} * 200".into();
    cost_opts.precision = Some(0);
    let f_cost = Field {
        id: base.new_id(),
        name: "预估成本".into(),
        ty: FieldType::Formula,
        opts: cost_opts,
        desc: String::new(),
    };

    let ords = fdl_core::table_model::order::keys_between(None, None, 3);
    let starters: [(&str, OptId, Vec<OptId>, f64, f64, bool); 3] = [
        ("架构方案评审", opt_done.id, vec![tag_core.id, tag_doc.id], 2.0, 1.0, true),
        ("编辑器核心开发", opt_doing.id, vec![tag_core.id], 6.0, 0.65, false),
        ("发布验收与打包", opt_todo.id, vec![tag_design.id], 3.0, 0.1, false),
    ];
    let mut records = Vec::with_capacity(starters.len());
    for (idx, (name, st_opt, tg_opts, hrs, prog, done)) in starters.into_iter().enumerate() {
        let mut r = Record {
            id: base.ids.fresh(),
            created: now,
            modified: now,
            created_by: Some("user".into()),
            updated_by: Some("user".into()),
            auto: (idx + 1) as u64,
            ord: ords[idx].clone(),
            ..Default::default()
        };
        r.set(f_name.id, Value::Text(name.into()));
        r.set(f_status.id, Value::Select(vec![st_opt]));
        r.set(f_tags.id, Value::Select(tg_opts));
        r.set(f_hours.id, Value::Number(hrs));
        r.set(f_progress.id, Value::Number(prog));
        r.set(f_done.id, Value::Bool(done));
        records.push(r);
    }

    let mut grid_opts = ViewOpts::default();
    grid_opts.stats.insert(f_hours.id, Stat::Sum);
    grid_opts.stats.insert(f_cost.id, Stat::Sum);
    grid_opts.stats.insert(f_done.id, Stat::Checked);
    let grid_view = View {
        id: base.new_id(),
        name: "表格视图".into(),
        kind: ViewKind::Grid,
        opts: grid_opts,
    };

    let mut kanban_opts = ViewOpts::default();
    kanban_opts.stack = Some(f_status.id);
    let kanban_view = View {
        id: base.new_id(),
        name: "看板视图".into(),
        kind: ViewKind::Kanban,
        opts: kanban_opts,
    };

    let views = if start_kanban {
        vec![kanban_view, grid_view]
    } else {
        vec![grid_view, kanban_view]
    };

    base.tables.push(Table {
        id: t_id,
        name: clean_title.into(),
        fields: vec![f_name, f_status, f_tags, f_hours, f_progress, f_done, f_cost],
        records,
        views,
        next_auto: 4,
    });

    ops::Doc::new(base).base
}

fn recalc_base(base: &mut Base) {
    let owned = std::mem::take(base);
    *base = ops::Doc::new(owned).base;
    rehydrate_ids(base);
}

/// 向第一张表末尾新增一行记录并重算计算列。
pub fn db_add_row(base: &mut Base, title: &str) -> Option<RecId> {
    let t_id = base.tables.first()?.id;
    let first_field = base.tables.first()?.fields.first()?.id;
    let status_default = base
        .tables
        .first()?
        .fields
        .iter()
        .find(|f| f.ty == FieldType::SingleSelect)
        .and_then(|f| f.opts.options.first().map(|o| (f.id, o.id)));
    let hours_field = base
        .tables
        .first()?
        .fields
        .iter()
        .find(|f| f.ty == FieldType::Number)
        .map(|f| f.id);
    let mut initial = vec![(first_field, Value::Text(title.to_string()))];
    if let Some((sf, oid)) = status_default {
        initial.push((sf, Value::Select(vec![oid])));
    }
    if let Some(hf) = hours_field {
        initial.push((hf, Value::Number(1.0)));
    }
    let mut doc = ops::Doc::new(std::mem::take(base));
    let ids = doc.add_records(t_id, None, 1, &initial);
    *base = doc.base;
    rehydrate_ids(base);
    ids.first().copied()
}

/// 删除指定记录并重算。
pub fn db_delete_row(base: &mut Base, rec_id: RecId) -> bool {
    let Some(t_id) = base.tables.first().map(|t| t.id) else {
        return false;
    };
    let mut doc = ops::Doc::new(std::mem::take(base));
    let ok = doc.remove_records(t_id, &[rec_id]);
    *base = doc.base;
    rehydrate_ids(base);
    ok
}

/// 切换复选框单元格布尔值并重算。
pub fn db_toggle_checkbox(base: &mut Base, rec_id: RecId, field_id: FieldId) -> bool {
    let Some(t) = base.tables.first() else {
        return false;
    };
    let Some(f) = t.field(field_id) else {
        return false;
    };
    if f.ty != FieldType::Checkbox {
        return false;
    }
    let t_id = t.id;
    let cur = matches!(t.record(rec_id).map(|r| r.get(field_id)), Some(Value::Bool(true)));
    let mut doc = ops::Doc::new(std::mem::take(base));
    let ok = doc.set_cells(t_id, vec![(rec_id, field_id, Value::Bool(!cur))]);
    *base = doc.base;
    rehydrate_ids(base);
    ok
}

/// 轮换单选/多选字段的选项值（用于表格单击快速切换状态或标签）。
pub fn db_cycle_select(base: &mut Base, rec_id: RecId, field_id: FieldId) -> bool {
    let Some(t) = base.tables.first() else {
        return false;
    };
    let Some(f) = t.field(field_id) else {
        return false;
    };
    if f.opts.options.is_empty() {
        return false;
    }
    let t_id = t.id;
    let cur_ids: Vec<OptId> = match t.record(rec_id).map(|r| r.get(field_id)) {
        Some(Value::Select(v)) => v.clone(),
        _ => Vec::new(),
    };
    let next_val = match f.ty {
        FieldType::SingleSelect | FieldType::Person => {
            let next_idx = cur_ids
                .first()
                .and_then(|cid| f.opts.options.iter().position(|o| o.id == *cid))
                .map_or(0, |i| (i + 1) % f.opts.options.len());
            Value::Select(vec![f.opts.options[next_idx].id])
        }
        FieldType::MultiSelect => {
            let next_id = cur_ids
                .last()
                .and_then(|cid| f.opts.options.iter().position(|o| o.id == *cid))
                .map_or(Some(f.opts.options[0].id), |i| {
                    f.opts.options.get(i + 1).map(|o| o.id)
                });
            match next_id {
                Some(id) => {
                    let mut set: HashSet<OptId> = cur_ids.iter().copied().collect();
                    let mut out = cur_ids;
                    if set.insert(id) {
                        out.push(id);
                    }
                    Value::Select(out)
                }
                None => Value::Select(vec![f.opts.options[0].id]),
            }
        }
        _ => return false,
    };
    let mut doc = ops::Doc::new(std::mem::take(base));
    let ok = doc.set_cells(t_id, vec![(rec_id, field_id, next_val)]);
    *base = doc.base;
    rehydrate_ids(base);
    ok
}

/// 按字段类型解析输入文本并写入单元格（自动跳过计算列并重算公式）。
pub fn db_set_cell_text(
    base: &mut Base,
    rec_id: RecId,
    field_id: FieldId,
    raw: &str,
) -> bool {
    let Some(t) = base.tables.first() else {
        return false;
    };
    let Some(f) = t.field(field_id) else {
        return false;
    };
    if f.ty.computed() {
        return false;
    }
    let t_id = t.id;
    let trimmed = raw.trim();
    let val = match f.ty {
        FieldType::Number | FieldType::Currency => {
            if trimmed.is_empty() {
                Value::Empty
            } else {
                let Some(n) = field::parse_number(trimmed) else {
                    return false;
                };
                Value::Number(n)
            }
        }
        FieldType::Progress => {
            if trimmed.is_empty() {
                Value::Empty
            } else {
                let Some(mut n) = field::parse_number(trimmed) else {
                    return false;
                };
                if !trimmed.ends_with('%') && n > 1.0 && n <= 100.0 {
                    n /= 100.0;
                }
                Value::Number(n.clamp(0.0, 1.0))
            }
        }
        FieldType::Rating => {
            let Some(n) = field::parse_number(trimmed) else {
                return false;
            };
            Value::Number(n.clamp(0.0, f.stars() as f64).round())
        }
        FieldType::Checkbox => Value::Bool(matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "y" | "✓" | "x" | "是"
        )),
        FieldType::Date => {
            if trimmed.is_empty() {
                Value::Empty
            } else {
                let Some(ms) = field::parse_date(trimmed) else {
                    return false;
                };
                Value::Date(ms)
            }
        }
        FieldType::SingleSelect | FieldType::Person => {
            if trimmed.is_empty() {
                Value::Empty
            } else if let Some(o) = f.option_named(trimmed) {
                Value::Select(vec![o.id])
            } else {
                return false;
            }
        }
        FieldType::MultiSelect => {
            let ids: Vec<OptId> = trimmed
                .split([',', '，', ';', '；'])
                .filter_map(|p| f.option_named(p.trim()).map(|o| o.id))
                .collect();
            Value::Select(ids)
        }
        _ => Value::Text(trimmed.to_string()),
    };
    let mut doc = ops::Doc::new(std::mem::take(base));
    let ok = doc.set_cells(t_id, vec![(rec_id, field_id, val)]);
    *base = doc.base;
    rehydrate_ids(base);
    ok
}

/// 新增一列字段（`Formula` 类型自动校验并立即全表重算）。
pub fn db_add_column(
    base: &mut Base,
    name: &str,
    ty: FieldType,
    formula_src: Option<&str>,
) -> Option<FieldId> {
    let clean = name.trim();
    if clean.is_empty() {
        return None;
    }
    let t_id = base.tables.first()?.id;
    let mut opts = field::default_opts(ty);
    match ty {
        FieldType::SingleSelect | FieldType::MultiSelect => {
            opts.options = vec![
                SelectOption {
                    id: base.new_id(),
                    name: "选项 A".into(),
                    color: 4,
                },
                SelectOption {
                    id: base.new_id(),
                    name: "选项 B".into(),
                    color: 2,
                },
            ];
        }
        FieldType::Formula => {
            let src = formula_src.unwrap_or("0").trim();
            if let Some(t) = base.tables.first()
                && formula::compile(src, t).is_err()
            {
                return None;
            }
            opts.formula = src.to_string();
            opts.precision = Some(1);
        }
        FieldType::Number => {
            opts.precision = Some(1);
        }
        _ => {}
    }
    let mut doc = ops::Doc::new(std::mem::take(base));
    let fid = doc.add_field(t_id, None, clean, ty, opts);
    *base = doc.base;
    rehydrate_ids(base);
    fid
}

/// 校验并更新公式列的表达式，随后立即重算全部记录。
pub fn db_update_formula(
    base: &mut Base,
    field_id: FieldId,
    formula_src: &str,
) -> Result<(), String> {
    let t = base.tables.first().ok_or_else(|| "数据表不存在".to_string())?;
    formula::compile(formula_src, t)?;
    let t_mut = base.tables.first_mut().ok_or_else(|| "数据表不存在".to_string())?;
    let f = t_mut
        .field_mut(field_id)
        .ok_or_else(|| "公式列不存在".to_string())?;
    if f.ty != FieldType::Formula {
        return Err("目标字段不是公式列".into());
    }
    f.opts.formula = formula_src.trim().to_string();
    recalc_base(base);
    Ok(())
}

/// 切换某视图中指定字段的排序状态（无 → 升序 → 降序 → 无）。
pub fn db_toggle_sort(base: &mut Base, view_idx: usize, field_id: FieldId) -> bool {
    let Some(t) = base.tables.first_mut() else {
        return false;
    };
    let idx = if view_idx < t.views.len() { view_idx } else { 0 };
    let Some(v) = t.views.get_mut(idx) else {
        return false;
    };
    match v.opts.sorts.iter().position(|s| s.field == field_id) {
        None => v.opts.sorts = vec![SortBy { field: field_id, desc: false }],
        Some(i) if !v.opts.sorts[i].desc => v.opts.sorts[i].desc = true,
        Some(_) => v.opts.sorts.clear(),
    }
    true
}

/// 将内联数据库导出为干净的 Markdown 表格（供 `.md` 导出与源码预览）。
pub fn db_to_markdown(base: &Base) -> String {
    let Some(t) = base.tables.first() else {
        return String::new();
    };
    let Some(v) = t
        .views
        .iter()
        .find(|v| v.kind == ViewKind::Grid)
        .or_else(|| t.views.first())
    else {
        return String::new();
    };
    let res = query::run(base, t, v);
    let md = csv::to_markdown(base, t, v, &res.records);
    if md.trim().is_empty() {
        String::new()
    } else {
        format!("**{}**\n\n{md}", t.name)
    }
}

/// 提取内联数据库全部单元格纯文本（供关键词/拼音搜索索引）。
pub fn db_plain_text(base: &Base) -> String {
    base.tables
        .iter()
        .map(|t| csv::plain_text(base, t))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_inline_db_returns_ok_and_roundtrips() {
        let base = default_notion_db("测试库", false);
        let xml = serialize_inline_db(&base).expect("serialize inline db should return Ok");
        assert!(xml.starts_with(&format!("<{INLINE_DB_TAG}>")));
        let parsed = parse_inline_db(&xml).expect("parse inline db roundtrip");
        assert_eq!(parsed.tables.len(), base.tables.len());
        assert_eq!(parsed.tables[0].name, "测试库");
    }
}
