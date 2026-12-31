//! 纯 Rust LaTeX 数学公式排版器（Unicode 降级 + `latex-rust` STIX Two Math 真 TeX 矢量排版）。
//!
//! 用于 CPUI 原生画布（行内公式基线对齐 / 块级公式自适应卡片）与离线 WebUI（自包含 SVG）。
//! 所有未识别命令或未闭合花括号均安全降级为 Unicode 文本，绝不越界或 panic。

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

use latex_rust::{
    layout, parse, render_svg_with_metrics, Color as MathColor, Dim, MathFont, MathStyle,
    SvgOptions,
};

/// 单条公式源码最大字节数（避免超长病态输入耗尽 CPU/内存）。
pub const MAX_MATH_BYTES: usize = 16 * 1024;

/// CJK 文字回退字体栈（处理 `\text{中文}` 等 STIX 字体不含的字形）。
const MATH_CJK_STACK: &str =
    "PingFang SC, Hiragino Sans GB, Noto Sans CJK SC, Source Han Sans SC, Microsoft YaHei, sans-serif";

static STIX_MATH_FONT: OnceLock<Result<MathFont, String>> = OnceLock::new();

fn stix_font() -> Result<&'static MathFont, String> {
    STIX_MATH_FONT
        .get_or_init(|| {
            MathFont::stix_two_math().map_err(|e| format!("加载 STIX 数学字体失败：{e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 真 TeX 排版的自包含 SVG 与精确逻辑度量（单位：pt）。
#[derive(Debug, Clone)]
pub struct RenderedMathSvg {
    pub svg: String,
    pub width_pt: f32,
    pub height_pt: f32,
    /// 从 SVG 顶部到数学基线的距离（pt），用于行内公式与正文严格基线对齐。
    pub baseline_pt: f32,
}

fn dim_to_f32(d: &Dim) -> f32 {
    let v = f32::from_bits(d.to_ieee32_bits());
    if v.is_finite() { v } else { 0.0 }
}

/// 将 LaTeX 数学源码排版为自包含 SVG（内建 STIX Two Math 矢量轮廓 + 中文 `\text{...}` 兜底）。
pub fn render_latex_svg(
    src: &str,
    display: bool,
    font_size_pt: f32,
    fg_rgb: [u8; 3],
) -> Result<RenderedMathSvg, String> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return Err("公式为空".to_string());
    }
    if trimmed.len() > MAX_MATH_BYTES {
        return Err("公式超过 16 KB 上限".to_string());
    }
    if max_brace_depth(trimmed) > 128 {
        return Err("公式括号嵌套过深，已跳过渲染".to_string());
    }
    let pt = font_size_pt.clamp(8.0, 48.0);
    let color = MathColor::rgb(fg_rgb[0], fg_rgb[1], fg_rgb[2]);

    let res = catch_unwind(AssertUnwindSafe(|| {
        let font = stix_font()?;
        let style = if display {
            MathStyle::Display
        } else {
            MathStyle::Text
        };
        let opts = SvgOptions {
            font_size_pt: Dim::from_ieee32_bits(pt.to_bits()),
            color,
            display,
        };

        if trimmed.is_ascii() {
            return render_core(trimmed, font, style, &opts);
        }

        match render_core(trimmed, font, style, &opts) {
            Ok(ok) => Ok(ok),
            Err(orig_err) => render_with_cjk_fallback(trimmed, font, style, &opts, color, orig_err),
        }
    }));

    match res {
        Ok(r) => r,
        Err(_) => Err("公式排版器发生内部异常，请检查 LaTeX 语法".to_string()),
    }
}

fn render_core(
    latex: &str,
    font: &MathFont,
    style: MathStyle,
    opts: &SvgOptions,
) -> Result<RenderedMathSvg, String> {
    let ast = parse(latex).map_err(|e| format!("LaTeX 语法错误：{e}"))?;
    let boxed = layout(&ast, font, style).map_err(|e| format!("公式布局错误：{e}"))?;
    let img =
        render_svg_with_metrics(&boxed, font, opts).map_err(|e| format!("公式渲染错误：{e}"))?;
    let width_pt = dim_to_f32(&img.width_pt).max(1.0);
    let height_pt = dim_to_f32(&img.height_pt).max(1.0);
    let baseline_pt = dim_to_f32(&img.baseline_pt).clamp(0.0, height_pt);
    Ok(RenderedMathSvg {
        svg: img.svg,
        width_pt,
        height_pt,
        baseline_pt,
    })
}

fn render_with_cjk_fallback(
    src: &str,
    font: &MathFont,
    style: MathStyle,
    opts: &SvgOptions,
    color: MathColor,
    orig_err: String,
) -> Result<RenderedMathSvg, String> {
    let (rewritten, repls) = replace_cjk_text_blocks(src);
    if !repls.is_empty()
        && let Ok(ast) = parse(&rewritten)
        && let Ok(boxed) = layout(&ast, font, style)
        && let Ok(mut img) = render_svg_with_metrics(&boxed, font, opts)
        && inject_cjk_texts_into_svg(&mut img.svg, &repls, dim_to_f32(&opts.font_size_pt), color)
    {
        let width_pt = dim_to_f32(&img.width_pt).max(1.0);
        let height_pt = dim_to_f32(&img.height_pt).max(1.0);
        let baseline_pt = dim_to_f32(&img.baseline_pt).clamp(0.0, height_pt);
        return Ok(RenderedMathSvg {
            svg: img.svg,
            width_pt,
            height_pt,
            baseline_pt,
        });
    }

    // 最终兜底：含非 ASCII 文本导致 STIX 缺字形时，用简洁单行 SVG 呈现 Unicode 排版（保证中文可读）
    let fallback = render_latex_unicode(src);
    if !fallback.is_empty() && !orig_err.contains("语法错误") {
        return Ok(render_unicode_fallback_svg(
            &fallback,
            dim_to_f32(&opts.font_size_pt).max(8.0),
            color,
        ));
    }
    Err(orig_err)
}

fn replace_cjk_text_blocks(src: &str) -> (String, Vec<(String, String)>) {
    let mut out = String::with_capacity(src.len());
    let mut repls = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &src[i..];
        let cmd = ["\\text{", "\\mathrm{", "\\textbf{", "\\textrm{"]
            .into_iter()
            .find(|c| rest.starts_with(c));
        if let Some(prefix) = cmd {
            let content_start = i + prefix.len();
            let mut depth = 1usize;
            let mut j = content_start;
            while j < bytes.len() && depth > 0 {
                match bytes[j] {
                    b'\\' if j + 1 < bytes.len() => j += 2,
                    b'{' => {
                        depth += 1;
                        j += 1;
                    }
                    b'}' => {
                        depth -= 1;
                        if depth > 0 {
                            j += 1;
                        }
                    }
                    _ => j += 1,
                }
            }
            if depth == 0 {
                let inner = &src[content_start..j];
                if !inner.is_ascii() {
                    let idx = repls.len();
                    let approx_cols = inner
                        .chars()
                        .map(|c| if c.is_ascii() { 1usize } else { 2 })
                        .sum::<usize>()
                        .max(2);
                    let marker = format!("Z{idx}Q{}", "M".repeat(approx_cols.saturating_sub(3)));
                    out.push_str("\\text{");
                    out.push_str(&marker);
                    out.push('}');
                    repls.push((marker, inner.to_string()));
                    i = j + 1;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, repls)
}

fn inject_cjk_texts_into_svg(
    svg: &mut String,
    repls: &[(String, String)],
    em_pt: f32,
    color: MathColor,
) -> bool {
    if repls.len() != 1 {
        return false;
    }
    let mut path_spans: Vec<(usize, usize, f32, f32)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = svg[cursor..].find("<path ") {
        let start = cursor + rel;
        let Some(end_rel) = svg[start..].find("/>") else {
            break;
        };
        let end = start + end_rel + 2;
        if let Some((tx, ty)) = parse_translate(&svg[start..end]) {
            path_spans.push((start, end, tx, ty));
        }
        cursor = end;
    }
    if path_spans.len() != repls[0].0.len() {
        return false;
    }
    let (first_s, _, x0, y0) = path_spans[0];
    let (_, last_e, x1, _) = path_spans[path_spans.len() - 1];
    let cx = (x0 + x1) * 0.5 + em_pt * 0.25;
    let text_el = format!(
        "<text x=\"{cx:.2}\" y=\"{y0:.2}\" text-anchor=\"middle\" font-family=\"{MATH_CJK_STACK}\" font-size=\"{:.2}pt\" fill=\"{}\">{}</text>",
        em_pt * 0.92,
        color.css_hex(),
        esc_xml(&repls[0].1)
    );
    svg.replace_range(first_s..last_e, &text_el);
    true
}

fn parse_translate(tag: &str) -> Option<(f32, f32)> {
    let idx = tag.find("translate(")?;
    let rest = &tag[idx + "translate(".len()..];
    let end = rest.find(')')?;
    let mut it = rest[..end].split_whitespace();
    let x = it.next()?.parse::<f32>().ok()?;
    let y = it.next()?.parse::<f32>().ok()?;
    Some((x, y))
}

fn render_unicode_fallback_svg(text: &str, font_size_pt: f32, color: MathColor) -> RenderedMathSvg {
    let est_w: f32 = text
        .chars()
        .map(|c| {
            if c.is_ascii() {
                font_size_pt * 0.60
            } else {
                font_size_pt * 1.05
            }
        })
        .sum::<f32>()
        .max(font_size_pt)
        + 6.0;
    let h = font_size_pt * 1.45;
    let baseline = font_size_pt * 1.08;
    let svg = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{est_w:.2}pt\" height=\"{h:.2}pt\" viewBox=\"0 0 {est_w:.2} {h:.2}\">\n\
         <text x=\"3\" y=\"{baseline:.2}\" font-family=\"{MATH_CJK_STACK}\" font-size=\"{font_size_pt:.2}pt\" fill=\"{}\">{}</text>\n\
         </svg>\n",
        color.css_hex(),
        esc_xml(text),
    );
    RenderedMathSvg {
        svg,
        width_pt: est_w,
        height_pt: h,
        baseline_pt: baseline,
    }
}

fn esc_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn max_brace_depth(s: &str) -> usize {
    let mut cur = 0usize;
    let mut max_d = 0usize;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '{' => {
                cur += 1;
                max_d = max_d.max(cur);
            }
            '}' => cur = cur.saturating_sub(1),
            _ => {}
        }
    }
    max_d
}

const MAX_UNICODE_PARSE_DEPTH: usize = 256;

/// 将常见 LaTeX 数学表达式转换为可读的 Unicode 数学符号文本。
pub fn render_latex_unicode(src: &str) -> String {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() > MAX_MATH_BYTES {
        return trimmed.chars().take(256).collect();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let raw = parse_seq(&chars, &mut 0, false, 0);
    collapse_spaces(&raw)
}

fn parse_seq(chars: &[char], i: &mut usize, stop_at_brace: bool, depth: usize) -> String {
    if depth >= MAX_UNICODE_PARSE_DEPTH {
        *i = chars.len();
        return String::new();
    }
    let mut out = String::new();
    while *i < chars.len() {
        let ch = chars[*i];
        if stop_at_brace && ch == '}' {
            *i += 1;
            break;
        }
        match ch {
            '\\' => {
                *i += 1;
                out.push_str(&parse_command(chars, i, depth + 1));
            }
            '{' => {
                *i += 1;
                let inner = parse_seq(chars, i, true, depth + 1);
                out.push_str(&inner);
            }
            '}' => {
                *i += 1;
            }
            '^' => {
                *i += 1;
                let arg = parse_script_arg(chars, i, depth + 1);
                if let Some(sup) = to_superscript(&arg) {
                    out.push_str(&sup);
                } else {
                    out.push_str("^(");
                    out.push_str(&arg);
                    out.push(')');
                }
            }
            '_' => {
                *i += 1;
                let arg = parse_script_arg(chars, i, depth + 1);
                if let Some(sub) = to_subscript(&arg) {
                    out.push_str(&sub);
                } else {
                    out.push_str("_(");
                    out.push_str(&arg);
                    out.push(')');
                }
            }
            _ => {
                out.push(ch);
                *i += 1;
            }
        }
    }
    out
}

fn skip_ws(chars: &[char], i: &mut usize) {
    while *i < chars.len() && chars[*i].is_whitespace() {
        *i += 1;
    }
}

fn parse_group(chars: &[char], i: &mut usize, depth: usize) -> String {
    if depth >= MAX_UNICODE_PARSE_DEPTH {
        *i = chars.len();
        return String::new();
    }
    skip_ws(chars, i);
    if *i >= chars.len() {
        return String::new();
    }
    if chars[*i] == '{' {
        *i += 1;
        return parse_seq(chars, i, true, depth + 1);
    }
    if chars[*i] == '\\' {
        *i += 1;
        return parse_command(chars, i, depth + 1);
    }
    let ch = chars[*i];
    *i += 1;
    ch.to_string()
}

fn parse_script_arg(chars: &[char], i: &mut usize, depth: usize) -> String {
    if depth >= MAX_UNICODE_PARSE_DEPTH {
        *i = chars.len();
        return String::new();
    }
    skip_ws(chars, i);
    if *i >= chars.len() {
        return String::new();
    }
    if chars[*i] == '{' {
        *i += 1;
        return parse_seq(chars, i, true, depth + 1);
    }
    if chars[*i] == '\\' {
        *i += 1;
        return parse_command(chars, i, depth + 1);
    }
    let ch = chars[*i];
    *i += 1;
    ch.to_string()
}

fn parse_raw_group(chars: &[char], i: &mut usize) -> String {
    skip_ws(chars, i);
    if *i >= chars.len() {
        return String::new();
    }
    if chars[*i] != '{' {
        let ch = chars[*i];
        *i += 1;
        return ch.to_string();
    }
    *i += 1;
    let mut depth = 1usize;
    let mut s = String::new();
    while *i < chars.len() {
        let ch = chars[*i];
        *i += 1;
        match ch {
            '{' => {
                depth += 1;
                s.push(ch);
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                s.push(ch);
            }
            _ => s.push(ch),
        }
    }
    s
}

fn needs_parens(s: &str) -> bool {
    let t = s.trim();
    t.chars().count() > 1 && t.chars().any(|c| "+-*/= ".contains(c))
}

fn format_operand(s: &str) -> String {
    let t = s.trim();
    if needs_parens(t) {
        format!("({t})")
    } else {
        t.to_string()
    }
}

fn parse_command(chars: &[char], i: &mut usize, depth: usize) -> String {
    if depth >= MAX_UNICODE_PARSE_DEPTH || *i >= chars.len() {
        if depth >= MAX_UNICODE_PARSE_DEPTH {
            *i = chars.len();
        }
        return String::new();
    }
    if !chars[*i].is_ascii_alphabetic() {
        let ch = chars[*i];
        *i += 1;
        return match ch {
            ',' | ';' | ':' | ' ' => " ".to_string(),
            '!' => String::new(),
            '{' | '}' | '_' | '^' | '%' | '$' | '#' | '&' => ch.to_string(),
            _ => ch.to_string(),
        };
    }

    let start = *i;
    while *i < chars.len() && chars[*i].is_ascii_alphabetic() {
        *i += 1;
    }
    let cmd: String = chars[start..*i].iter().collect();

    match cmd.as_str() {
        "frac" | "dfrac" | "tfrac" => {
            let num = parse_group(chars, i, depth + 1);
            let den = parse_group(chars, i, depth + 1);
            format!("{}/{}", format_operand(&num), format_operand(&den))
        }
        "sqrt" => {
            skip_ws(chars, i);
            let mut root_deg = None;
            if *i < chars.len() && chars[*i] == '[' {
                *i += 1;
                let mut d = String::new();
                while *i < chars.len() && chars[*i] != ']' {
                    d.push(chars[*i]);
                    *i += 1;
                }
                if *i < chars.len() && chars[*i] == ']' {
                    *i += 1;
                }
                root_deg = Some(d);
            }
            let inner = parse_group(chars, i, depth + 1);
            let prefix = match root_deg.as_deref() {
                Some("3") => "∛".to_string(),
                Some("4") => "∜".to_string(),
                Some(d) => format!("{}√", to_superscript(d).unwrap_or_else(|| format!("{d}"))),
                None => "√".to_string(),
            };
            if inner.trim().chars().count() <= 1 {
                format!("{prefix}{}", inner.trim())
            } else {
                format!("{prefix}({})", inner.trim())
            }
        }
        "text" | "textrm" | "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "textbf"
        | "textit" | "operatorname" => parse_raw_group(chars, i),
        "left" | "right" | "big" | "Big" | "bigg" | "Bigg" => String::new(),
        "quad" | "qquad" => "  ".to_string(),
        // Greek lowercase
        "alpha" => "α".into(),
        "beta" => "β".into(),
        "gamma" => "γ".into(),
        "delta" => "δ".into(),
        "epsilon" | "varepsilon" => "ε".into(),
        "zeta" => "ζ".into(),
        "eta" => "η".into(),
        "theta" | "vartheta" => "θ".into(),
        "iota" => "ι".into(),
        "kappa" => "κ".into(),
        "lambda" => "λ".into(),
        "mu" => "μ".into(),
        "nu" => "ν".into(),
        "xi" => "ξ".into(),
        "pi" | "varpi" => "π".into(),
        "rho" | "varrho" => "ρ".into(),
        "sigma" | "varsigma" => "σ".into(),
        "tau" => "τ".into(),
        "upsilon" => "υ".into(),
        "phi" | "varphi" => "φ".into(),
        "chi" => "χ".into(),
        "psi" => "ψ".into(),
        "omega" => "ω".into(),
        // Greek uppercase
        "Alpha" => "Α".into(),
        "Beta" => "Β".into(),
        "Gamma" => "Γ".into(),
        "Delta" => "Δ".into(),
        "Epsilon" => "Ε".into(),
        "Zeta" => "Ζ".into(),
        "Eta" => "Η".into(),
        "Theta" => "Θ".into(),
        "Iota" => "Ι".into(),
        "Kappa" => "Κ".into(),
        "Lambda" => "Λ".into(),
        "Mu" => "Μ".into(),
        "Nu" => "Ν".into(),
        "Xi" => "Ξ".into(),
        "Pi" => "Π".into(),
        "Rho" => "Ρ".into(),
        "Sigma" => "Σ".into(),
        "Tau" => "Τ".into(),
        "Upsilon" => "Υ".into(),
        "Phi" => "Φ".into(),
        "Chi" => "Χ".into(),
        "Psi" => "Ψ".into(),
        "Omega" => "Ω".into(),
        // Operators & relations
        "sum" => "∑".into(),
        "prod" => "∏".into(),
        "coprod" => "∐".into(),
        "int" => "∫".into(),
        "iint" => "∬".into(),
        "iiint" => "∭".into(),
        "oint" => "∮".into(),
        "partial" => "∂".into(),
        "nabla" => "∇".into(),
        "infty" => "∞".into(),
        "pm" => "±".into(),
        "mp" => "∓".into(),
        "times" => "×".into(),
        "cdot" => "·".into(),
        "div" => "÷".into(),
        "le" | "leq" => "≤".into(),
        "ge" | "geq" => "≥".into(),
        "neq" | "ne" => "≠".into(),
        "approx" => "≈".into(),
        "equiv" => "≡".into(),
        "sim" => "∼".into(),
        "propto" => "∝".into(),
        "to" | "rightarrow" => "→".into(),
        "leftarrow" => "←".into(),
        "leftrightarrow" => "↔".into(),
        "Rightarrow" => "⇒".into(),
        "Leftarrow" => "⇐".into(),
        "Leftrightarrow" | "iff" => "⇔".into(),
        "mapsto" => "↦".into(),
        "in" => "∈".into(),
        "notin" => "∉".into(),
        "ni" => "∋".into(),
        "subset" => "⊂".into(),
        "subseteq" => "⊆".into(),
        "supset" => "⊃".into(),
        "supseteq" => "⊇".into(),
        "cup" => "∪".into(),
        "cap" => "∩".into(),
        "emptyset" | "varnothing" => "∅".into(),
        "forall" => "∀".into(),
        "exists" => "∃".into(),
        "nexists" => "∄".into(),
        "land" | "wedge" => "∧".into(),
        "lor" | "vee" => "∨".into(),
        "neg" | "lnot" => "¬".into(),
        "therefore" => "∴".into(),
        "because" => "∵".into(),
        "degree" => "°".into(),
        "prime" => "′".into(),
        "ldots" | "cdots" | "dots" => "…".into(),
        "vdots" => "⋮".into(),
        "ddots" => "⋱".into(),
        "perp" => "⊥".into(),
        "parallel" => "∥".into(),
        "angle" => "∠".into(),
        "mathbb" => match parse_raw_group(chars, i).as_str() {
            "R" => "ℝ".into(),
            "N" => "ℕ".into(),
            "Z" => "ℤ".into(),
            "Q" => "ℚ".into(),
            "C" => "ℂ".into(),
            other => other.to_string(),
        },
        // Standard functions keep clean text
        "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan"
        | "sinh" | "cosh" | "tanh" | "log" | "ln" | "exp" | "lim" | "max" | "min" | "sup"
        | "inf" | "det" | "mod" | "arg" | "dim" | "ker" => cmd,
        _ => format!("\\{cmd}"),
    }
}

fn to_superscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' => '⁻',
            '=' => '⁼',
            '(' => '⁽',
            ')' => '⁾',
            'n' => 'ⁿ',
            'i' => 'ⁱ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn to_subscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' => '₋',
            '=' => '₌',
            '(' => '₍',
            ')' => '₎',
            'a' => 'ₐ',
            'e' => 'ₑ',
            'h' => 'ₕ',
            'i' => 'ᵢ',
            'j' => 'ⱼ',
            'k' => 'ₖ',
            'l' => 'ₗ',
            'm' => 'ₘ',
            'n' => 'ₙ',
            'o' => 'ₒ',
            'p' => 'ₚ',
            'r' => 'ᵣ',
            's' => 'ₛ',
            't' => 'ₜ',
            'u' => 'ᵤ',
            'v' => 'ᵥ',
            'x' => 'ₓ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::render_latex_unicode;

    #[test]
    fn renders_common_latex_and_handles_bad_input() {
        assert_eq!(render_latex_unicode("E = mc^2"), "E = mc²");
        let r = render_latex_unicode(r"\frac{a+b}{2} + \sqrt{x^2} + \sum_{i=1}^{n} \alpha_i");
        assert!(r.contains("(a+b)/2"), "got {r}");
        assert!(r.contains("√(x²)"), "got {r}");
        assert!(r.contains("∑"), "got {r}");
        assert!(r.contains("α"), "got {r}");
        assert!(!render_latex_unicode(r"\frac{unclosed").is_empty());
        assert_eq!(render_latex_unicode(""), "");
    }

    #[test]
    fn renders_true_tex_svg_for_display_inline_matrix_and_cjk() {
        let disp = super::render_latex_svg(
            r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}",
            true,
            16.0,
            [24, 24, 27],
        )
        .expect("display svg");
        assert!(disp.svg.contains("<svg"));
        assert!(disp.width_pt > 20.0 && disp.height_pt > 12.0);
        assert!(disp.baseline_pt > 0.0 && disp.baseline_pt <= disp.height_pt);

        let inl =
            super::render_latex_svg(r"E = mc^2", false, 12.0, [67, 56, 202]).expect("inline svg");
        assert!(inl.svg.contains("<svg"));
        assert!(inl.baseline_pt > 0.0);

        let mat = super::render_latex_svg(
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            true,
            16.0,
            [0, 0, 0],
        )
        .expect("matrix svg");
        assert!(mat.svg.contains("<svg"));

        let cjk = super::render_latex_svg(
            r"\text{速度} = \frac{\text{路程}}{\text{时间}}",
            true,
            16.0,
            [0, 0, 0],
        )
        .expect("cjk fallback svg");
        assert!(cjk.svg.contains("<svg"));
    }

    #[test]
    fn deeply_nested_braces_do_not_overflow_stack() {
        let deep = "{".repeat(16_000) + "x" + &"}".repeat(16_000);
        let _ = render_latex_unicode(&deep);
        assert!(super::render_latex_svg(&deep, true, 16.0, [0, 0, 0]).is_err());
        let nested_in_limit = "{".repeat(200) + "x" + &"}".repeat(200);
        assert!(super::render_latex_svg(&nested_in_limit, true, 16.0, [0, 0, 0]).is_err());
    }
}
