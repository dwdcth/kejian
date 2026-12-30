//! 纯 Rust Unicode LaTeX 数学公式排版器（零外部依赖、零 panic）。
//!
//! 用于 CPUI 原生画布（行内公式胶囊 / 块级公式卡片）与离线文本预览。
//! 所有未识别命令或未闭合花括号均安全保留原文，绝不越界或 panic。

/// 将常见 LaTeX 数学表达式转换为可读的 Unicode 数学符号文本。
pub fn render_latex_unicode(src: &str) -> String {
    let chars: Vec<char> = src.trim().chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let raw = parse_seq(&chars, &mut 0, false);
    collapse_spaces(&raw)
}

fn parse_seq(chars: &[char], i: &mut usize, stop_at_brace: bool) -> String {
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
                out.push_str(&parse_command(chars, i));
            }
            '{' => {
                *i += 1;
                let inner = parse_seq(chars, i, true);
                out.push_str(&inner);
            }
            '}' => {
                *i += 1;
            }
            '^' => {
                *i += 1;
                let arg = parse_script_arg(chars, i);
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
                let arg = parse_script_arg(chars, i);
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

fn parse_group(chars: &[char], i: &mut usize) -> String {
    skip_ws(chars, i);
    if *i >= chars.len() {
        return String::new();
    }
    if chars[*i] == '{' {
        *i += 1;
        return parse_seq(chars, i, true);
    }
    if chars[*i] == '\\' {
        *i += 1;
        return parse_command(chars, i);
    }
    let ch = chars[*i];
    *i += 1;
    ch.to_string()
}

fn parse_script_arg(chars: &[char], i: &mut usize) -> String {
    skip_ws(chars, i);
    if *i >= chars.len() {
        return String::new();
    }
    if chars[*i] == '{' {
        *i += 1;
        return parse_seq(chars, i, true);
    }
    if chars[*i] == '\\' {
        *i += 1;
        return parse_command(chars, i);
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

fn parse_command(chars: &[char], i: &mut usize) -> String {
    if *i >= chars.len() {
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
            let num = parse_group(chars, i);
            let den = parse_group(chars, i);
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
            let inner = parse_group(chars, i);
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
}
