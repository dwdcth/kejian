//! 纯 Rust Markdown 图表、统计图与五线谱 SVG 统一渲染引擎（零外部进程、零 WebView、零 JS）。
//!
//! 8 种图表语言与 32 种统计图统一收敛至 **`charts-rs 2.9`**（Apache-2.0，纯 Rust，原生浅/深双主题）：
//! - **Mermaid**（`mermaid` / `mmd`）：21 种图
//! - **Graphviz DOT**（`dot` / `graphviz`）
//! - **PlantUML**（`plantuml` / `puml` / `uml`）：含时序/类/对象/活动/状态/组件/用例/甘特/思维导图/WBS/C4
//! - **Svgbob**（`svgbob` / `bob` / `ascii` / `ascii-art`）
//! - **D2**（`d2`）、**DBML**（`dbml`）、**WaveDrom**（`wavedrom` / `wave`）、**C4**（`c4` / `structurizr`）
//! - **统计图**：`chart`（32 种原生 JSON）、`echarts` / `echart`（声明式兼容）、`vega-lite` / `vl`（声明式兼容）
//! - **五线谱**（`abc` / `abcjs` / `music` / `score` / `staff`）：保留专用 `acorde-io` + `acorde-render-svg`

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use acorde_render_svg::SvgRenderOptions;
use charts_rs::{render_diagram_with_limits, Color as ChartColor, DiagramLanguage, DiagramRenderOptions, RenderLimits};

use crate::chart_adapters::{render_echarts_json, render_native_chart_json, render_vegalite_json};

/// JSON 统计图与 ABC 乐谱源码允许的最大字节数。
pub const MAX_DIAGRAM_BYTES: usize = 128 * 1024;

/// 文本图语言（Mermaid/DOT/PlantUML/Svgbob/D2/DBML/WaveDrom/C4）源码允许的最大字节数，
/// 与 `charts-rs` 默认 `RenderLimits`（64 KiB）严格对齐。
pub const MAX_TEXT_DIAGRAM_BYTES: usize = 64 * 1024;

/// 统一的 CJK 优先无衬线字体回退栈（兼容 macOS / Linux / Windows）。
pub const CJK_SANS_STACK: &str =
    "PingFang SC, Hiragino Sans GB, Noto Sans CJK SC, Source Han Sans SC, Microsoft YaHei, sans-serif";

/// 确保向 `charts-rs` 字体库注册单个系统 CJK 无衬线字体，返回可用于精确查找的单一族名
/// （解决未注册中文时 `charts-rs` 按 Roboto `.notdef` 0.5em 误测导致 Mermaid/Graphviz 节点框过窄）。
pub fn ensure_charts_cjk_font() -> &'static str {
    static REGISTERED_FAMILY: OnceLock<String> = OnceLock::new();
    REGISTERED_FAMILY
        .get_or_init(|| {
            if let Some(path) = find_system_cjk_font_file() {
                if charts_rs::add_font_files([&path]).is_ok()
                    && let Ok(fams) = charts_rs::get_font_families()
                {
                    const PREFS: &[&str] = &[
                        "PingFang SC",
                        "Hiragino Sans GB",
                        "Noto Sans CJK SC",
                        "Source Han Sans SC",
                        "Noto Sans SC",
                        "WenQuanYi Micro Hei",
                        "WenQuanYi Zen Hei",
                        "Microsoft YaHei",
                        "STHeiti",
                        "SimHei",
                    ];
                    if let Some(hit) = PREFS.iter().find(|p| {
                        fams.iter().any(|f| f.eq_ignore_ascii_case(p))
                    }) {
                        return (*hit).to_string();
                    }
                    if let Some(hit) = fams.iter().find(|f| {
                        let l = f.to_ascii_lowercase();
                        l.contains("cjk")
                            || l.contains("han sans")
                            || l.contains("pingfang")
                            || l.contains("yahei")
                            || l.contains("wenquanyi")
                            || l.contains("heiti")
                            || l.contains("noto sans sc")
                    }) {
                        return hit.clone();
                    }
                }
            }
            CJK_SANS_STACK.to_string()
        })
        .as_str()
}

fn find_system_cjk_font_file() -> Option<PathBuf> {
    let fixed_candidates: &[&str] = &[
        // macOS
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
        // Linux
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJKsc-Regular.otf",
        "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
        "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/wenquanyi/wqy-zenhei/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        // Windows
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhl.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
    ];
    for p in fixed_candidates {
        let path = Path::new(p);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    // 兜底轻扫 /usr/share/fonts 两层目录
    fn scan_dir(dir: &Path, depth: u8) -> Option<PathBuf> {
        let rd = std::fs::read_dir(dir).ok()?;
        let mut subdirs = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if (name.ends_with(".ttf") || name.ends_with(".otf") || name.ends_with(".ttc"))
                    && (name.contains("notosanscjk")
                        || name.contains("sourcehansans")
                        || name.contains("wqy-microhei")
                        || name.contains("wqy-zenhei")
                        || name.contains("notosanssc"))
                    && !name.contains("bold")
                    && !name.contains("black")
                    && !name.contains("thin")
                {
                    return Some(p);
                }
            } else if depth > 0 && p.is_dir() {
                subdirs.push(p);
            }
        }
        for sd in subdirs {
            if let Some(hit) = scan_dir(&sd, depth - 1) {
                return Some(hit);
            }
        }
        None
    }
    scan_dir(Path::new("/usr/share/fonts"), 3)
}

/// 受支持的围栏扩展图表/统计图/乐谱类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagramKind {
    Mermaid,
    Graphviz,
    PlantUml,
    Svgbob,
    D2,
    Dbml,
    WaveDrom,
    C4,
    Chart,
    ECharts,
    VegaLite,
    AbcStaff,
}

/// 渲染后的自包含 SVG 结果与尺寸提示。
#[derive(Debug, Clone)]
pub struct RenderedDiagramSvg {
    pub kind: DiagramKind,
    pub svg: String,
    pub width_px: f32,
    pub height_px: f32,
    /// `true` 表示图元本身面向浅色纸面（如五线谱），深色主题下建议衬柔和浅纸底。
    pub prefer_light_paper: bool,
}

/// 根据围栏代码块语言标识识别图表/统计图/乐谱类型。
pub fn detect_diagram_kind(lang: &str) -> Option<DiagramKind> {
    match lang.trim().to_ascii_lowercase().as_str() {
        "mermaid" | "mmd" => Some(DiagramKind::Mermaid),
        "dot" | "graphviz" => Some(DiagramKind::Graphviz),
        "plantuml" | "puml" | "uml" => Some(DiagramKind::PlantUml),
        "svgbob" | "bob" | "ascii" | "ascii-art" => Some(DiagramKind::Svgbob),
        "d2" => Some(DiagramKind::D2),
        "dbml" => Some(DiagramKind::Dbml),
        "wavedrom" | "wave" => Some(DiagramKind::WaveDrom),
        "c4" | "structurizr" => Some(DiagramKind::C4),
        "chart" | "charts" | "charts-rs" => Some(DiagramKind::Chart),
        "echarts" | "echart" => Some(DiagramKind::ECharts),
        "vega-lite" | "vegalite" | "vl" => Some(DiagramKind::VegaLite),
        "abc" | "abcjs" | "music" | "score" | "staff" => Some(DiagramKind::AbcStaff),
        _ => None,
    }
}

/// 返回用于 UI 徽章与无障碍 `alt` 的中文类型名。
pub fn diagram_kind_label(kind: DiagramKind) -> &'static str {
    match kind {
        DiagramKind::Mermaid => "Mermaid 图表",
        DiagramKind::Graphviz => "Graphviz 关系图",
        DiagramKind::PlantUml => "PlantUML 图表",
        DiagramKind::Svgbob => "ASCII 矢量图",
        DiagramKind::D2 => "D2 架构图",
        DiagramKind::Dbml => "DBML 数据模型",
        DiagramKind::WaveDrom => "WaveDrom 时序波形",
        DiagramKind::C4 => "C4 架构图",
        DiagramKind::Chart => "统计图表",
        DiagramKind::ECharts => "ECharts 图表",
        DiagramKind::VegaLite => "Vega-Lite 图表",
        DiagramKind::AbcStaff => "五线谱 (ABC)",
    }
}

/// 返回稳定小写 slug，用于 WebUI `data-diagram` 属性。
pub fn diagram_kind_slug(kind: DiagramKind) -> &'static str {
    match kind {
        DiagramKind::Mermaid => "mermaid",
        DiagramKind::Graphviz => "dot",
        DiagramKind::PlantUml => "plantuml",
        DiagramKind::Svgbob => "svgbob",
        DiagramKind::D2 => "d2",
        DiagramKind::Dbml => "dbml",
        DiagramKind::WaveDrom => "wavedrom",
        DiagramKind::C4 => "c4",
        DiagramKind::Chart => "chart",
        DiagramKind::ECharts => "echarts",
        DiagramKind::VegaLite => "vega-lite",
        DiagramKind::AbcStaff => "abc",
    }
}

/// 将图表/统计图/五线谱源码渲染为自包含 SVG 字符串。
pub fn render_diagram_svg(
    kind: DiagramKind,
    source: &str,
    dark: bool,
    max_width: f32,
) -> Result<RenderedDiagramSvg, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("内容为空，请输入图表或乐谱源码".to_string());
    }
    let is_text_diagram = matches!(
        kind,
        DiagramKind::Mermaid
            | DiagramKind::Graphviz
            | DiagramKind::PlantUml
            | DiagramKind::Svgbob
            | DiagramKind::D2
            | DiagramKind::Dbml
            | DiagramKind::WaveDrom
            | DiagramKind::C4
    );
    if is_text_diagram && trimmed.len() > MAX_TEXT_DIAGRAM_BYTES {
        return Err("图表源码超过 64 KB 上限，已跳过自动渲染".to_string());
    }
    if trimmed.len() > MAX_DIAGRAM_BYTES {
        return Err("源码超过 128 KB 上限，已跳过自动渲染".to_string());
    }
    let width_hint = max_width.clamp(320.0, 960.0);

    let result = catch_unwind(AssertUnwindSafe(|| match kind {
        DiagramKind::Mermaid => render_charts_diagram(kind, DiagramLanguage::Mermaid, trimmed, dark),
        DiagramKind::Graphviz => render_charts_diagram(kind, DiagramLanguage::Dot, trimmed, dark),
        DiagramKind::PlantUml => {
            let wrapped = if trimmed.starts_with("@start") {
                trimmed.to_string()
            } else {
                format!("@startuml\n{trimmed}\n@enduml")
            };
            render_charts_diagram(kind, DiagramLanguage::PlantUml, &wrapped, dark)
        }
        DiagramKind::Svgbob => render_charts_diagram(kind, DiagramLanguage::Svgbob, trimmed, dark),
        DiagramKind::D2 => render_charts_diagram(kind, DiagramLanguage::D2, trimmed, dark),
        DiagramKind::Dbml => render_charts_diagram(kind, DiagramLanguage::Dbml, trimmed, dark),
        DiagramKind::WaveDrom => {
            render_charts_diagram(kind, DiagramLanguage::WaveDrom, trimmed, dark)
        }
        DiagramKind::C4 => render_charts_diagram(kind, DiagramLanguage::C4, trimmed, dark),
        DiagramKind::Chart => render_native_chart_json(trimmed, dark, width_hint),
        DiagramKind::ECharts => render_echarts_json(trimmed, dark, width_hint),
        DiagramKind::VegaLite => render_vegalite_json(trimmed, dark, width_hint),
        DiagramKind::AbcStaff => render_abc_staff(trimmed, width_hint),
    }));

    match result {
        Ok(res) => res,
        Err(_) => Err(format!(
            "{} 渲染时发生异常，请检查源码语法",
            diagram_kind_label(kind)
        )),
    }
}

fn render_charts_diagram(
    kind: DiagramKind,
    lang: DiagramLanguage,
    source: &str,
    dark: bool,
) -> Result<RenderedDiagramSvg, String> {
    let mut opts = DiagramRenderOptions::default();
    opts.theme = Some(if dark { "dark" } else { "light" }.to_string());
    opts.background_color = Some(if dark {
        ChartColor::from((20u8, 25u8, 35u8, 255u8))
    } else {
        ChartColor::from((250u8, 251u8, 253u8, 255u8))
    });
    opts.font_family = Some(ensure_charts_cjk_font().to_string());
    opts.allow_links = false;
    let limits = RenderLimits::default();
    let svg = render_diagram_with_limits(lang, source, &opts, &limits)
        .map_err(|e| format!("{} 语法或布局错误：{e}", diagram_kind_label(kind)))?;
    let (w, h) = parse_svg_dimensions(&svg).unwrap_or((600.0, 260.0));
    Ok(RenderedDiagramSvg {
        kind,
        svg,
        width_px: w,
        height_px: h,
        prefer_light_paper: false,
    })
}

fn render_abc_staff(source: &str, max_width: f32) -> Result<RenderedDiagramSvg, String> {
    let has_key = source.lines().any(|l| l.trim_start().starts_with("K:"));
    let normalized = if has_key {
        source.to_string()
    } else {
        format!("X:1\nM:4/4\nL:1/8\nK:C\n{source}")
    };
    let score = acorde_io::abc::parse_abc(&normalized)
        .map_err(|e| format!("五线谱 ABC 语法错误：{e}"))?;
    let opts = SvgRenderOptions {
        width: max_width.clamp(360.0, 920.0),
        staff_size: 10.0,
        measures_per_system: 4,
        interactive: false,
    };
    let svg = acorde_render_svg::render_svg(&score, &opts)
        .map_err(|e| format!("五线谱排版失败：{e}"))?;
    let (w, h) = parse_svg_dimensions(&svg).unwrap_or((max_width.clamp(360.0, 920.0), 160.0));
    Ok(RenderedDiagramSvg {
        kind: DiagramKind::AbcStaff,
        svg,
        width_px: w,
        height_px: h,
        prefer_light_paper: true,
    })
}

/// 从 SVG 根元素解析 `width` / `height` 或 `viewBox`（单位换算为 CSS px，96 DPI）。
pub(crate) fn parse_svg_dimensions(svg: &str) -> Option<(f32, f32)> {
    let start = svg.find("<svg")?;
    let tag_end = svg[start..].find('>')? + start;
    let tag = &svg[start..=tag_end];

    let w_attr = extract_xml_attr(tag, "width").and_then(parse_svg_len_px);
    let h_attr = extract_xml_attr(tag, "height").and_then(parse_svg_len_px);
    if let (Some(w), Some(h)) = (w_attr, h_attr)
        && w > 1.0
        && h > 1.0
    {
        return Some((w, h));
    }

    if let Some(vb) = extract_xml_attr(tag, "viewBox") {
        let nums: Vec<f32> = vb
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f32>().ok())
            .collect();
        if nums.len() == 4 && nums[2] > 1.0 && nums[3] > 1.0 {
            return Some((nums[2], nums[3]));
        }
    }
    None
}

fn extract_xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let nbytes = name.as_bytes();
    let mut i = 0;
    while i + nbytes.len() + 2 < bytes.len() {
        if i > 0 && bytes[i - 1].is_ascii_whitespace() && &bytes[i..i + nbytes.len()] == nbytes {
            let mut j = i + nbytes.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let quote = bytes[j];
                    let val_start = j + 1;
                    if let Some(rel_end) = tag[val_start..].find(quote as char) {
                        return Some(&tag[val_start..val_start + rel_end]);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_svg_len_px(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() || s.ends_with('%') {
        return None;
    }
    let (num_str, scale) = if let Some(v) = s.strip_suffix("px") {
        (v, 1.0)
    } else if let Some(v) = s.strip_suffix("pt") {
        (v, 96.0 / 72.0)
    } else if let Some(v) = s.strip_suffix("pc") {
        (v, 16.0)
    } else if let Some(v) = s.strip_suffix("mm") {
        (v, 96.0 / 25.4)
    } else if let Some(v) = s.strip_suffix("cm") {
        (v, 96.0 / 2.54)
    } else if let Some(v) = s.strip_suffix("in") {
        (v, 96.0)
    } else {
        (s, 1.0)
    };
    let v = num_str.trim().parse::<f32>().ok()?;
    (v.is_finite() && v > 0.0).then_some(v * scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_charts_rs_diagram_languages_cleanly() {
        let cases = [
            (
                DiagramKind::Mermaid,
                "flowchart LR\n  A[需求梳理] --> B{评审通过?}\n  B -->|是| C[开发上线]\n  B -->|否| D[继续调整]",
            ),
            (
                DiagramKind::Graphviz,
                "digraph G { rankdir=LR; A [label=\"输入\"]; B [label=\"输出\"]; A -> B; }",
            ),
            (
                DiagramKind::PlantUml,
                "@startuml\nAlice -> Bob: 发起请求\nBob --> Alice: 返回结果\n@enduml",
            ),
            (
                DiagramKind::PlantUml,
                "@startuml\nclass Note {\n  +title: String\n}\nclass Task\nNote --> Task\n@enduml",
            ),
            (
                DiagramKind::Svgbob,
                "+--------+     +--------+\n| Client | --> | Server |\n+--------+     +--------+",
            ),
            (
                DiagramKind::D2,
                "方向: { shape: rectangle }\n前端 -> 后端: API\n后端 -> 数据库: SQL",
            ),
            (
                DiagramKind::Dbml,
                "Table notes {\n  id uuid [pk]\n  title varchar\n}\nTable tasks {\n  id uuid [pk]\n  note_id uuid [ref: > notes.id]\n}",
            ),
            (
                DiagramKind::WaveDrom,
                r#"{ "signal": [{ "name": "clk", "wave": "p......" }, { "name": "data", "wave": "x.34.5x", "data": ["A", "B", "C"] }] }"#,
            ),
            (
                DiagramKind::C4,
                "workspace {\n  model {\n    user = person \"用户\"\n    app = softwareSystem \"刻简\"\n    user -> app \"记录时间与笔记\"\n  }\n}",
            ),
        ];
        for (kind, src) in cases {
            let light = render_diagram_svg(kind, src, false, 640.0)
                .unwrap_or_else(|e| panic!("{kind:?} light failed: {e}"));
            let dark = render_diagram_svg(kind, src, true, 640.0)
                .unwrap_or_else(|e| panic!("{kind:?} dark failed: {e}"));
            assert!(light.svg.contains("<svg"), "{kind:?} missing <svg");
            assert!(dark.svg.contains("<svg"), "{kind:?} dark missing <svg");
            assert!(!light.svg.contains("<foreignObject"), "{kind:?} has foreignObject");
            assert!(!light.prefer_light_paper);
            assert!(
                crate::sanitize::svg_to_safe_data_uri(&light.svg).is_some(),
                "{kind:?} failed sanitize SVG check"
            );
        }
    }

    #[test]
    fn renders_abc_staff_sheet_music() {
        let src = "X:1\nT:小星星\nM:4/4\nL:1/4\nK:C\nC C G G | A A G2 | F F E E | D D C2 |";
        let out = render_diagram_svg(DiagramKind::AbcStaff, src, false, 640.0).expect("abc");
        assert!(out.svg.contains("<svg"));
        assert!(out.prefer_light_paper);
        assert!(out.width_px > 100.0 && out.height_px > 40.0);
    }

    #[test]
    fn detects_all_fence_aliases() {
        assert_eq!(detect_diagram_kind("mermaid"), Some(DiagramKind::Mermaid));
        assert_eq!(detect_diagram_kind("dot"), Some(DiagramKind::Graphviz));
        assert_eq!(detect_diagram_kind("puml"), Some(DiagramKind::PlantUml));
        assert_eq!(detect_diagram_kind("svgbob"), Some(DiagramKind::Svgbob));
        assert_eq!(detect_diagram_kind("d2"), Some(DiagramKind::D2));
        assert_eq!(detect_diagram_kind("dbml"), Some(DiagramKind::Dbml));
        assert_eq!(detect_diagram_kind("wavedrom"), Some(DiagramKind::WaveDrom));
        assert_eq!(detect_diagram_kind("c4"), Some(DiagramKind::C4));
        assert_eq!(detect_diagram_kind("chart"), Some(DiagramKind::Chart));
        assert_eq!(detect_diagram_kind("echarts"), Some(DiagramKind::ECharts));
        assert_eq!(detect_diagram_kind("vega-lite"), Some(DiagramKind::VegaLite));
        assert_eq!(detect_diagram_kind("abc"), Some(DiagramKind::AbcStaff));
        assert_eq!(detect_diagram_kind("rust"), None);
    }
}
