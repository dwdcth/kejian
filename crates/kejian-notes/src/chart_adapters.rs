//! 纯 Rust 统计图表适配器（基于 `charts-rs 2.9`，零 V8 / 零 JS / 零网络）。
//!
//! 统一提供 3 种 Markdown 围栏 JSON 入口：
//! - `` ```chart ``：原生 `charts-rs` 32 种图表 JSON（附 `"type"` 字段分发）；
//! - `` ```echarts ``：常见声明式 ECharts JSON（柱/条/折线/面积/饼/环/散点/气泡/雷达/漏斗/仪表盘/热力/K 线）；
//! - `` ```vega-lite ``：常见声明式 Vega-Lite JSON（`data.values` + `mark` + `encoding` + 基础聚合与分组）。

use std::collections::BTreeMap;

use charts_rs::{render_chart_from_value_with_limits, RenderLimits};
use serde_json::{json, Map, Value};

use crate::diagram_render::{
    ensure_charts_cjk_font, parse_svg_dimensions, DiagramKind, RenderedDiagramSvg,
};

fn inject_defaults(obj: &mut Map<String, Value>, dark: bool, max_width: f32) {
    let w = max_width.clamp(380.0, 820.0).round() as i64;
    obj.entry("theme".to_string())
        .or_insert_with(|| Value::String(if dark { "dark" } else { "light" }.to_string()));
    obj.entry("background_color".to_string()).or_insert_with(|| {
        Value::String(if dark { "#141923" } else { "#FAFBFD" }.to_string())
    });
    obj.entry("font_family".to_string())
        .or_insert_with(|| Value::String(ensure_charts_cjk_font().to_string()));
    obj.entry("width".to_string()).or_insert_with(|| json!(w));
    obj.entry("height".to_string()).or_insert_with(|| json!(340));
}

fn render_with_charts_rs(
    chart_type: &str,
    mut obj: Map<String, Value>,
    kind: DiagramKind,
    dark: bool,
    max_width: f32,
) -> Result<RenderedDiagramSvg, String> {
    inject_defaults(&mut obj, dark, max_width);
    let val = Value::Object(obj);
    let limits = RenderLimits::default();
    let svg = render_chart_from_value_with_limits(chart_type, &val, &limits)
        .map_err(|e| format!("{} 配置错误（{chart_type}）：{e}", kind_label(kind)))?;
    let (w, h) = parse_svg_dimensions(&svg).unwrap_or((max_width.clamp(380.0, 820.0), 340.0));
    Ok(RenderedDiagramSvg {
        kind,
        svg,
        width_px: w,
        height_px: h,
        prefer_light_paper: false,
    })
}

fn kind_label(kind: DiagramKind) -> &'static str {
    match kind {
        DiagramKind::ECharts => "ECharts 图表",
        DiagramKind::VegaLite => "Vega-Lite 图表",
        _ => "统计图表",
    }
}

fn check_no_js_callback(source: &str) -> Result<(), String> {
    let lower = source.to_ascii_lowercase();
    if lower.contains("function(") || lower.contains("function (") || lower.contains("=>") {
        return Err(
            "离线纯 Rust 渲染不支持 JavaScript 回调函数，请使用纯声明式 JSON 配置。".to_string(),
        );
    }
    Ok(())
}

/// 渲染原生 `charts-rs` JSON 图表（支持全部 32 种图 + `multi_chart`）。
pub fn render_native_chart_json(
    source: &str,
    dark: bool,
    max_width: f32,
) -> Result<RenderedDiagramSvg, String> {
    let val: Value =
        serde_json::from_str(source).map_err(|e| format!("图表 JSON 语法错误：{e}"))?;
    let mut obj = match val {
        Value::Object(m) => m,
        _ => return Err("图表 JSON 根节点必须是对象 {...}".to_string()),
    };
    let chart_type = obj
        .remove("type")
        .and_then(|v| v.as_str().map(str::to_string))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if obj.contains_key("indicators") {
                "radar".to_string()
            } else {
                "bar".to_string()
            }
        });
    render_with_charts_rs(&chart_type, obj, DiagramKind::Chart, dark, max_width)
}

/// 将常见声明式 ECharts JSON 转为 `charts-rs` 配置并渲染为 SVG。
pub fn render_echarts_json(
    source: &str,
    dark: bool,
    max_width: f32,
) -> Result<RenderedDiagramSvg, String> {
    check_no_js_callback(source)?;
    let val: Value =
        serde_json::from_str(source).map_err(|e| format!("ECharts JSON 语法错误：{e}"))?;
    let obj = match val {
        Value::Object(m) => m,
        _ => return Err("ECharts 配置根节点必须是 JSON 对象 {...}".to_string()),
    };

    // 若用户直接写入 charts-rs 原生格式（含 series_list），直接兼容渲染
    if obj.contains_key("series_list") {
        return render_native_chart_json(source, dark, max_width);
    }

    let mut out = Map::new();
    apply_echarts_common(&obj, &mut out);

    let series_arr = as_slice(obj.get("series"));
    if series_arr.is_empty() {
        return Err("ECharts 配置缺少 series 数组".to_string());
    }
    let first_type = series_arr[0]
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("bar")
        .to_ascii_lowercase();

    let x_axis = first_obj(obj.get("xAxis"));
    let y_axis = first_obj(obj.get("yAxis"));

    let chart_type = match first_type.as_str() {
        "bar" => {
            let is_horizontal = y_axis
                .and_then(|y| y.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("category"))
                && y_axis.and_then(|y| y.get("data")).is_some();
            let cats = if is_horizontal {
                extract_categories(y_axis)
            } else {
                extract_categories(x_axis)
            };
            if !cats.is_empty() {
                out.insert("x_axis_data".to_string(), json!(cats));
            }
            out.insert(
                "series_list".to_string(),
                Value::Array(build_echarts_xy_series(series_arr)),
            );
            if is_horizontal {
                "horizontal_bar"
            } else {
                "bar"
            }
        }
        "line" => {
            let cats = extract_categories(x_axis);
            if !cats.is_empty() {
                out.insert("x_axis_data".to_string(), json!(cats));
            }
            let smooth = series_arr
                .iter()
                .any(|s| s.get("smooth").and_then(Value::as_bool).unwrap_or(false));
            if smooth {
                out.insert("series_smooth".to_string(), Value::Bool(true));
            }
            let fill = series_arr.iter().any(|s| {
                s.get("areaStyle")
                    .is_some_and(|a| !a.is_null() && a.as_bool() != Some(false))
            });
            if fill {
                out.insert("series_fill".to_string(), Value::Bool(true));
            }
            out.insert(
                "series_list".to_string(),
                Value::Array(build_echarts_xy_series(series_arr)),
            );
            "line"
        }
        "pie" => {
            out.insert("rose_type".to_string(), Value::Bool(false));
            if let Some(rt) = series_arr[0].get("roseType")
                && (rt.as_bool() == Some(true)
                    || rt
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && s != "false"))
            {
                out.insert("rose_type".to_string(), Value::Bool(true));
            }
            let (inner_r, outer_r) = parse_echarts_pie_radii(series_arr[0].get("radius"));
            out.insert("inner_radius".to_string(), json!(inner_r));
            if let Some(outer) = outer_r {
                out.insert("radius".to_string(), json!(outer));
            }
            let items = build_echarts_named_series(series_arr[0].get("data"));
            out.insert("series_list".to_string(), Value::Array(items));
            "pie"
        }
        "scatter" => {
            let mut is_bubble = false;
            let mut list = Vec::new();
            for s in series_arr {
                let name = s
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("数据")
                    .to_string();
                let mut flat = Vec::new();
                if let Some(data) = s.get("data").and_then(Value::as_array) {
                    for pt in data {
                        if let Some(pair) = pt.as_array() {
                            if pair.len() >= 3 {
                                is_bubble = true;
                            }
                            for num in pair.iter().take(if is_bubble { 3 } else { 2 }) {
                                if let Some(v) = num.as_f64() {
                                    flat.push(json!(v));
                                }
                            }
                        }
                    }
                }
                list.push(json!({ "name": name, "data": flat }));
            }
            if is_bubble {
                out.insert("bubble".to_string(), Value::Bool(true));
            }
            out.insert("series_list".to_string(), Value::Array(list));
            "scatter"
        }
        "radar" => {
            if let Some(radar_obj) = first_obj(obj.get("radar"))
                && let Some(inds) = radar_obj.get("indicator").and_then(Value::as_array)
            {
                let mut mapped = Vec::new();
                for ind in inds {
                    let mut m = Map::new();
                    if let Some(n) = ind.get("name").and_then(Value::as_str) {
                        m.insert("name".to_string(), Value::String(n.to_string()));
                    }
                    if let Some(mx) = ind.get("max").and_then(Value::as_f64) {
                        m.insert("max".to_string(), json!(mx));
                    }
                    if let Some(mn) = ind.get("min").and_then(Value::as_f64) {
                        m.insert("min".to_string(), json!(mn));
                    }
                    mapped.push(Value::Object(m));
                }
                out.insert("indicators".to_string(), Value::Array(mapped));
            }
            let list = build_echarts_radar_series(series_arr);
            out.insert("series_list".to_string(), Value::Array(list));
            "radar"
        }
        "funnel" => {
            let items = build_echarts_named_series(series_arr[0].get("data"));
            out.insert("series_list".to_string(), Value::Array(items));
            "funnel"
        }
        "gauge" => {
            if let Some(mn) = series_arr[0].get("min").and_then(Value::as_f64) {
                out.insert("min".to_string(), json!(mn));
            }
            if let Some(mx) = series_arr[0].get("max").and_then(Value::as_f64) {
                out.insert("max".to_string(), json!(mx));
            }
            let items = build_echarts_named_series(series_arr[0].get("data"));
            out.insert("series_list".to_string(), Value::Array(items));
            "gauge"
        }
        "heatmap" => {
            let x_cats = extract_categories(x_axis);
            let y_cats = extract_categories(y_axis);
            let x_len = x_cats.len();
            if !x_cats.is_empty() {
                out.insert("x_axis_data".to_string(), json!(x_cats));
            }
            if !y_cats.is_empty() {
                out.insert("y_axis_data".to_string(), json!(y_cats));
            }
            let mut cells = Vec::new();
            if let Some(data) = series_arr[0].get("data").and_then(Value::as_array) {
                for row in data {
                    if let Some(arr) = row.as_array()
                        && arr.len() >= 3
                        && let (Some(xi), Some(yi), Some(v)) =
                            (arr[0].as_u64(), arr[1].as_u64(), arr[2].as_f64())
                    {
                        let idx = yi as usize * x_len.max(1) + xi as usize;
                        cells.push(json!([idx, v]));
                    }
                }
            }
            out.insert("series".to_string(), json!({ "data": cells }));
            "heatmap"
        }
        "candlestick" => {
            let cats = extract_categories(x_axis);
            if !cats.is_empty() {
                out.insert("x_axis_data".to_string(), json!(cats));
            }
            let mut list = Vec::new();
            for s in series_arr {
                let name = s
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("K线")
                    .to_string();
                let mut flat = Vec::new();
                if let Some(data) = s.get("data").and_then(Value::as_array) {
                    for pt in data {
                        if let Some(arr) = pt.as_array() {
                            for v in arr.iter().take(4) {
                                if let Some(n) = v.as_f64() {
                                    flat.push(json!(n));
                                }
                            }
                        }
                    }
                }
                list.push(json!({ "name": name, "data": flat }));
            }
            out.insert("series_list".to_string(), Value::Array(list));
            "candlestick"
        }
        other => {
            return Err(format!(
                "暂未兼容 ECharts series.type = \"{other}\"（支持 bar/line/pie/scatter/radar/funnel/gauge/heatmap/candlestick；也可改用 ```chart 直接使用 charts-rs 全部 32 种图）"
            ));
        }
    };

    render_with_charts_rs(chart_type, out, DiagramKind::ECharts, dark, max_width)
}

fn apply_echarts_common(obj: &Map<String, Value>, out: &mut Map<String, Value>) {
    if let Some(title) = obj.get("title") {
        if let Some(s) = title.as_str() {
            out.insert("title_text".to_string(), Value::String(s.to_string()));
        } else if let Some(tm) = title.as_object() {
            if let Some(t) = tm.get("text").and_then(Value::as_str) {
                out.insert("title_text".to_string(), Value::String(t.to_string()));
            }
            if let Some(st) = tm.get("subtext").and_then(Value::as_str) {
                out.insert("sub_title_text".to_string(), Value::String(st.to_string()));
            }
        }
    }
    if let Some(legend) = first_obj(obj.get("legend"))
        && let Some(show) = legend.get("show").and_then(Value::as_bool)
    {
        out.insert("legend_show".to_string(), Value::Bool(show));
    }
    if let Some(colors) = obj.get("color").and_then(Value::as_array) {
        let cols: Vec<Value> = colors
            .iter()
            .filter_map(|c| c.as_str().map(|s| Value::String(s.to_string())))
            .collect();
        if !cols.is_empty() {
            out.insert("series_colors".to_string(), Value::Array(cols));
        }
    }
}

fn first_obj(val: Option<&Value>) -> Option<&Map<String, Value>> {
    match val? {
        Value::Object(m) => Some(m),
        Value::Array(arr) => arr.first().and_then(Value::as_object),
        _ => None,
    }
}

fn as_slice(val: Option<&Value>) -> Vec<&Value> {
    match val {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(v @ Value::Object(_)) => vec![v],
        _ => Vec::new(),
    }
}

fn extract_categories(axis: Option<&Map<String, Value>>) -> Vec<String> {
    let Some(data) = axis.and_then(|a| a.get("data")).and_then(Value::as_array) else {
        return Vec::new();
    };
    data.iter()
        .map(|item| match item {
            Value::String(s) => s.clone(),
            Value::Object(m) => m
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            other => other.to_string(),
        })
        .collect()
}

fn extract_num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Object(m) => m.get("value").and_then(Value::as_f64),
        _ => None,
    }
}

fn build_echarts_xy_series(series_arr: Vec<&Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for (idx, s) in series_arr.into_iter().enumerate() {
        let mut m = Map::new();
        let name = s
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("系列 {}", idx + 1));
        m.insert("name".to_string(), Value::String(name));
        let data: Vec<Value> = s
            .get("data")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|p| match extract_num(p) {
                        Some(n) => json!(n),
                        None => Value::Null,
                    })
                    .collect()
            })
            .unwrap_or_default();
        m.insert("data".to_string(), Value::Array(data));
        if let Some(show) = s
            .get("label")
            .and_then(Value::as_object)
            .and_then(|l| l.get("show"))
            .and_then(Value::as_bool)
        {
            m.insert("label_show".to_string(), Value::Bool(show));
        }
        if let Some(st) = s.get("stack").and_then(Value::as_str)
            && !st.is_empty()
        {
            m.insert("stack".to_string(), Value::String(st.to_string()));
        }
        out.push(Value::Object(m));
    }
    out
}

fn build_echarts_named_series(data: Option<&Value>) -> Vec<Value> {
    let Some(arr) = data.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let m = item.as_object()?;
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("项 {}", i + 1));
            let val = m.get("value").and_then(Value::as_f64)?;
            Some(json!({ "name": name, "data": [val] }))
        })
        .collect()
}

fn build_echarts_radar_series(series_arr: Vec<&Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for s in series_arr {
        if let Some(data) = s.get("data").and_then(Value::as_array) {
            for (i, item) in data.iter().enumerate() {
                if let Some(m) = item.as_object() {
                    let name = m
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("系列 {}", i + 1));
                    let vals: Vec<Value> = m
                        .get("value")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_f64)
                                .map(|n| json!(n))
                                .collect()
                        })
                        .unwrap_or_default();
                    out.push(json!({ "name": name, "data": vals }));
                }
            }
        }
    }
    out
}

fn parse_pie_radius_val(v: &Value) -> Option<f32> {
    const PIE_BASE_RADIUS: f32 = 150.0;
    match v {
        Value::Number(n) => n.as_f64().map(|x| x as f32).filter(|x| x.is_finite() && *x >= 0.0),
        Value::String(s) => {
            if let Some(pct) = s.trim().strip_suffix('%') {
                pct.trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|p| p.is_finite() && *p >= 0.0)
                    .map(|p| (p / 100.0) * PIE_BASE_RADIUS)
            } else {
                s.trim().parse::<f32>().ok().filter(|x| x.is_finite() && *x >= 0.0)
            }
        }
        _ => None,
    }
}

fn parse_echarts_pie_radii(radius: Option<&Value>) -> (f32, Option<f32>) {
    match radius {
        Some(Value::Array(arr)) => {
            let inner = arr.first().and_then(parse_pie_radius_val).unwrap_or(0.0);
            let outer = arr.get(1).and_then(parse_pie_radius_val);
            (inner, outer)
        }
        Some(single) => {
            // 单值 radius（如 "70%"）表示实心饼图外径，inner_radius 设为 0.0 避免 charts-rs 默认 40 空心环
            let outer = parse_pie_radius_val(single);
            (0.0, outer)
        }
        None => (0.0, None),
    }
}

/// 将常见声明式 Vega-Lite JSON（内联 `data.values`）转为 `charts-rs` 配置并渲染为 SVG。
pub fn render_vegalite_json(
    source: &str,
    dark: bool,
    max_width: f32,
) -> Result<RenderedDiagramSvg, String> {
    let val: Value =
        serde_json::from_str(source).map_err(|e| format!("Vega-Lite JSON 语法错误：{e}"))?;
    let obj = match val {
        Value::Object(m) => m,
        _ => return Err("Vega-Lite 配置根节点必须是 JSON 对象 {...}".to_string()),
    };

    if obj
        .get("data")
        .and_then(Value::as_object)
        .is_some_and(|d| d.contains_key("url"))
    {
        return Err("离线模式不支持远程 data.url，请使用内联 data.values 数组。".to_string());
    }

    let values = obj
        .get("data")
        .and_then(Value::as_object)
        .and_then(|d| d.get("values"))
        .and_then(Value::as_array)
        .ok_or_else(|| "Vega-Lite 配置缺少 data.values 数据数组".to_string())?;
    if values.is_empty() {
        return Err("Vega-Lite data.values 为空".to_string());
    }

    let mut out = Map::new();
    if let Some(title) = obj.get("title") {
        if let Some(s) = title.as_str() {
            out.insert("title_text".to_string(), Value::String(s.to_string()));
        } else if let Some(tm) = title.as_object() {
            if let Some(t) = tm.get("text").and_then(Value::as_str) {
                out.insert("title_text".to_string(), Value::String(t.to_string()));
            }
            if let Some(st) = tm.get("subtitle").and_then(Value::as_str) {
                out.insert("sub_title_text".to_string(), Value::String(st.to_string()));
            }
        }
    }

    let mark_type = match obj.get("mark") {
        Some(Value::String(s)) => s.to_ascii_lowercase(),
        Some(Value::Object(m)) => m
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("bar")
            .to_ascii_lowercase(),
        _ => "bar".to_string(),
    };
    let enc = obj
        .get("encoding")
        .and_then(Value::as_object)
        .ok_or_else(|| "Vega-Lite 配置缺少 encoding 对象".to_string())?;

    let enc_x = enc.get("x").and_then(Value::as_object);
    let enc_y = enc.get("y").and_then(Value::as_object);
    let enc_theta = enc.get("theta").and_then(Value::as_object);
    let enc_color = enc.get("color").and_then(Value::as_object);
    let enc_size = enc.get("size").and_then(Value::as_object);

    let chart_type = match mark_type.as_str() {
        "arc" => {
            let cat_field = enc_color
                .and_then(|c| c.get("field"))
                .and_then(Value::as_str)
                .or_else(|| enc_x.and_then(|x| x.get("field")).and_then(Value::as_str));
            let val_field = enc_theta
                .and_then(|t| t.get("field"))
                .and_then(Value::as_str)
                .or_else(|| enc_y.and_then(|y| y.get("field")).and_then(Value::as_str));
            let agg = enc_theta
                .or(enc_y)
                .and_then(|e| e.get("aggregate"))
                .and_then(Value::as_str);
            let mut groups: BTreeMap<String, Vec<f64>> = BTreeMap::new();
            for row in values {
                let Some(rm) = row.as_object() else { continue };
                let k = cat_field
                    .and_then(|f| rm.get(f))
                    .map(value_to_label)
                    .unwrap_or_else(|| "未命名".to_string());
                if let Some(v) = val_field
                    .and_then(|f| rm.get(f))
                    .and_then(Value::as_f64)
                {
                    groups.entry(k).or_default().push(v);
                } else if agg == Some("count") {
                    groups.entry(k).or_default().push(1.0);
                }
            }
            let list: Vec<Value> = groups
                .into_iter()
                .map(|(k, vs)| json!({ "name": k, "data": [aggregate(&vs, agg.unwrap_or("sum"))] }))
                .collect();
            out.insert("rose_type".to_string(), Value::Bool(false));
            out.insert("series_list".to_string(), Value::Array(list));
            "pie"
        }
        "point" | "circle" | "square" => {
            let xf = enc_x
                .and_then(|e| e.get("field"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Vega-Lite 散点图缺少 encoding.x.field".to_string())?;
            let yf = enc_y
                .and_then(|e| e.get("field"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Vega-Lite 散点图缺少 encoding.y.field".to_string())?;
            let sf = enc_size.and_then(|e| e.get("field")).and_then(Value::as_str);
            let cf = enc_color.and_then(|e| e.get("field")).and_then(Value::as_str);
            let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for row in values {
                let Some(rm) = row.as_object() else { continue };
                let (Some(xv), Some(yv)) = (
                    rm.get(xf).and_then(Value::as_f64),
                    rm.get(yf).and_then(Value::as_f64),
                ) else {
                    continue;
                };
                let g = cf
                    .and_then(|f| rm.get(f))
                    .map(value_to_label)
                    .unwrap_or_else(|| "数据".to_string());
                let entry = groups.entry(g).or_default();
                entry.push(json!(xv));
                entry.push(json!(yv));
                if let Some(size_f) = sf {
                    entry.push(json!(rm.get(size_f).and_then(Value::as_f64).unwrap_or(10.0)));
                }
            }
            if sf.is_some() {
                out.insert("bubble".to_string(), Value::Bool(true));
            }
            let list: Vec<Value> = groups
                .into_iter()
                .map(|(name, data)| json!({ "name": name, "data": data }))
                .collect();
            out.insert("series_list".to_string(), Value::Array(list));
            "scatter"
        }
        "rect" => {
            let xf = enc_x
                .and_then(|e| e.get("field"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Vega-Lite 热力图缺少 encoding.x.field".to_string())?;
            let yf = enc_y
                .and_then(|e| e.get("field"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Vega-Lite 热力图缺少 encoding.y.field".to_string())?;
            let vf = enc_color
                .and_then(|e| e.get("field"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Vega-Lite 热力图缺少 encoding.color.field".to_string())?;
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for row in values {
                let Some(rm) = row.as_object() else { continue };
                if let Some(v) = rm.get(xf) {
                    let s = value_to_label(v);
                    if !xs.contains(&s) {
                        xs.push(s);
                    }
                }
                if let Some(v) = rm.get(yf) {
                    let s = value_to_label(v);
                    if !ys.contains(&s) {
                        ys.push(s);
                    }
                }
            }
            let mut cells = Vec::new();
            for row in values {
                let Some(rm) = row.as_object() else { continue };
                let (Some(xv), Some(yv), Some(val)) =
                    (rm.get(xf), rm.get(yf), rm.get(vf).and_then(Value::as_f64))
                else {
                    continue;
                };
                if let (Some(xi), Some(yi)) = (
                    xs.iter().position(|s| s == &value_to_label(xv)),
                    ys.iter().position(|s| s == &value_to_label(yv)),
                ) {
                    cells.push(json!([yi * xs.len().max(1) + xi, val]));
                }
            }
            out.insert("x_axis_data".to_string(), json!(xs));
            out.insert("y_axis_data".to_string(), json!(ys));
            out.insert("series".to_string(), json!({ "data": cells }));
            "heatmap"
        }
        "bar" | "line" | "area" => {
            let x_is_quant = enc_x
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("quantitative"));
            let y_is_cat = enc_y
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| matches!(t.to_ascii_lowercase().as_str(), "nominal" | "ordinal"));
            let horizontal = mark_type == "bar" && x_is_quant && y_is_cat;

            let (cat_enc, val_enc) = if horizontal {
                (enc_y, enc_x)
            } else {
                (enc_x, enc_y)
            };
            let cat_field = cat_enc
                .and_then(|e| e.get("field"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Vega-Lite 缺少分类字段 encoding.x/y.field".to_string())?;
            let val_field = val_enc.and_then(|e| e.get("field")).and_then(Value::as_str);
            let agg = val_enc
                .and_then(|e| e.get("aggregate"))
                .and_then(Value::as_str)
                .unwrap_or("sum");
            let color_field = enc_color.and_then(|e| e.get("field")).and_then(Value::as_str);

            let mut cats = Vec::new();
            let mut series_buckets: BTreeMap<String, BTreeMap<String, Vec<f64>>> = BTreeMap::new();
            for row in values {
                let Some(rm) = row.as_object() else { continue };
                let Some(cv) = rm.get(cat_field) else { continue };
                let cat = value_to_label(cv);
                if !cats.contains(&cat) {
                    cats.push(cat.clone());
                }
                let s_name = color_field
                    .and_then(|f| rm.get(f))
                    .map(value_to_label)
                    .unwrap_or_else(|| {
                        val_enc
                            .and_then(|e| e.get("title"))
                            .and_then(Value::as_str)
                            .or(val_field)
                            .unwrap_or("数值")
                            .to_string()
                    });
                let num = if agg == "count" {
                    Some(1.0)
                } else {
                    val_field.and_then(|f| rm.get(f)).and_then(Value::as_f64)
                };
                if let Some(n) = num {
                    series_buckets
                        .entry(s_name)
                        .or_default()
                        .entry(cat)
                        .or_default()
                        .push(n);
                }
            }
            let list: Vec<Value> = series_buckets
                .into_iter()
                .map(|(name, map)| {
                    let data: Vec<Value> = cats
                        .iter()
                        .map(|c| match map.get(c) {
                            Some(vs) if !vs.is_empty() => json!(aggregate(vs, agg)),
                            _ => Value::Null,
                        })
                        .collect();
                    json!({ "name": name, "data": data })
                })
                .collect();
            out.insert("x_axis_data".to_string(), json!(cats));
            out.insert("series_list".to_string(), Value::Array(list));
            if mark_type == "area" {
                out.insert("series_fill".to_string(), Value::Bool(true));
            }
            if horizontal {
                "horizontal_bar"
            } else if mark_type == "bar" {
                "bar"
            } else {
                "line"
            }
        }
        other => {
            return Err(format!(
                "暂未兼容 Vega-Lite mark = \"{other}\"（支持 bar/line/area/point/circle/square/arc/rect）"
            ));
        }
    };

    render_with_charts_rs(chart_type, out, DiagramKind::VegaLite, dark, max_width)
}

fn value_to_label(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

fn aggregate(vals: &[f64], op: &str) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    match op.to_ascii_lowercase().as_str() {
        "count" => vals.len() as f64,
        "mean" | "average" => vals.iter().sum::<f64>() / vals.len() as f64,
        "min" => vals.iter().copied().fold(f64::INFINITY, f64::min),
        "max" => vals.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        _ => vals.iter().sum::<f64>(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_native_charts_rs_json() {
        let src = r#"{
            "type": "bar",
            "title_text": "季度营收",
            "x_axis_data": ["Q1", "Q2", "Q3", "Q4"],
            "series_list": [{ "name": "收入", "data": [120, 180, 150, 240] }]
        }"#;
        let out = render_native_chart_json(src, false, 640.0).expect("native bar");
        assert!(out.svg.contains("<svg"));
        assert!(!out.prefer_light_paper);
    }

    #[test]
    fn renders_echarts_common_types() {
        let bar = r#"{
            "title": { "text": "周工时统计" },
            "xAxis": { "type": "category", "data": ["周一", "周二", "周三"] },
            "yAxis": { "type": "value" },
            "series": [{ "name": "小时", "type": "bar", "data": [6.5, 8, 7.2] }]
        }"#;
        assert!(render_echarts_json(bar, false, 640.0).unwrap().svg.contains("<svg"));

        let hbar = r#"{
            "xAxis": { "type": "value" },
            "yAxis": { "type": "category", "data": ["前端", "后端", "Rust"] },
            "series": [{ "name": "占比", "type": "bar", "data": [30, 45, 25] }]
        }"#;
        assert!(render_echarts_json(hbar, true, 640.0).unwrap().svg.contains("<svg"));

        let pie = r#"{
            "title": { "text": "时间分布" },
            "series": [{ "type": "pie", "radius": ["40%", "70%"], "data": [
                { "name": "开发", "value": 60 },
                { "name": "评审", "value": 25 },
                { "name": "文档", "value": 15 }
            ]}]
        }"#;
        assert!(render_echarts_json(pie, false, 640.0).unwrap().svg.contains("<svg"));

        let line = r#"{
            "xAxis": { "data": ["1月", "2月", "3月"] },
            "series": [{ "name": "趋势", "type": "line", "smooth": true, "areaStyle": {}, "data": [10, 22, 18] }]
        }"#;
        assert!(render_echarts_json(line, true, 640.0).unwrap().svg.contains("<svg"));

        let radar = r#"{
            "radar": { "indicator": [{"name": "速度", "max": 100}, {"name": "稳定", "max": 100}, {"name": "体积", "max": 100}] },
            "series": [{ "type": "radar", "data": [{ "name": "刻简", "value": [95, 92, 88] }] }]
        }"#;
        assert!(render_echarts_json(radar, false, 640.0).unwrap().svg.contains("<svg"));

        let scatter = r#"{
            "series": [{ "name": "分布", "type": "scatter", "data": [[10, 20], [15, 35], [22, 18]] }]
        }"#;
        assert!(render_echarts_json(scatter, false, 640.0).unwrap().svg.contains("<svg"));

        let funnel = r#"{
            "series": [{ "type": "funnel", "data": [{"name": "访问", "value": 100}, {"name": "试用", "value": 60}, {"name": "留存", "value": 30}] }]
        }"#;
        assert!(render_echarts_json(funnel, false, 640.0).unwrap().svg.contains("<svg"));

        let gauge = r#"{
            "series": [{ "type": "gauge", "min": 0, "max": 100, "data": [{"name": "SLA", "value": 96}] }]
        }"#;
        assert!(render_echarts_json(gauge, false, 640.0).unwrap().svg.contains("<svg"));

        // 拒绝 JS 回调函数
        let js = r#"{ "series": [{ "type": "bar", "data": [1], "label": { "formatter": "function(p){return p}" } }] }"#;
        assert!(render_echarts_json(js, false, 640.0).is_err());
    }

    #[test]
    fn renders_vegalite_common_types_and_rejects_url() {
        let bar = r#"{
            "title": "模块耗时对比",
            "data": { "values": [
                {"模块": "笔记", "组": "本周", "耗时": 4.2},
                {"模块": "排班", "组": "本周", "耗时": 3.1},
                {"模块": "笔记", "组": "上周", "耗时": 3.5},
                {"模块": "排班", "组": "上周", "耗时": 2.4}
            ]},
            "mark": "bar",
            "encoding": {
                "x": {"field": "模块", "type": "nominal"},
                "y": {"field": "耗时", "type": "quantitative"},
                "color": {"field": "组", "type": "nominal"}
            }
        }"#;
        assert!(render_vegalite_json(bar, false, 640.0).unwrap().svg.contains("<svg"));

        let hbar = r#"{
            "data": {"values": [{"k": "A", "v": 10}, {"k": "B", "v": 20}]},
            "mark": "bar",
            "encoding": {
                "x": {"field": "v", "type": "quantitative"},
                "y": {"field": "k", "type": "nominal"}
            }
        }"#;
        assert!(render_vegalite_json(hbar, true, 640.0).unwrap().svg.contains("<svg"));

        let arc = r#"{
            "data": {"values": [{"k": "A", "v": 30}, {"k": "B", "v": 70}]},
            "mark": "arc",
            "encoding": {
                "theta": {"field": "v", "type": "quantitative"},
                "color": {"field": "k", "type": "nominal"}
            }
        }"#;
        assert!(render_vegalite_json(arc, false, 640.0).unwrap().svg.contains("<svg"));

        let area = r#"{
            "data": {"values": [{"d": "1月", "v": 5}, {"d": "2月", "v": 9}]},
            "mark": "area",
            "encoding": {
                "x": {"field": "d", "type": "ordinal"},
                "y": {"field": "v", "type": "quantitative"}
            }
        }"#;
        assert!(render_vegalite_json(area, false, 640.0).unwrap().svg.contains("<svg"));

        let pt = r#"{
            "data": {"values": [{"x": 1, "y": 2}, {"x": 3, "y": 4}]},
            "mark": "point",
            "encoding": {
                "x": {"field": "x", "type": "quantitative"},
                "y": {"field": "y", "type": "quantitative"}
            }
        }"#;
        assert!(render_vegalite_json(pt, false, 640.0).unwrap().svg.contains("<svg"));

        let remote = r#"{ "data": {"url": "https://example.com/a.json"}, "mark": "bar", "encoding": {} }"#;
        assert!(render_vegalite_json(remote, false, 640.0).is_err());
    }
}
