//! 纯 Rust 代码语法高亮引擎（基于 `syntect` `default-fancy` + `two-face` `syntect-default-fancy`）。
//!
//! 零 C `onig` 依赖；桌面端直接按 `(byte_start, byte_end, fg)` 矢量绘制，
//! 离线 WebUI 输出语义 `class="hl-*"`（零内联 `style=` 属性，严格 HTML 转义）。

use std::sync::OnceLock;

use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;
use two_face::theme::EmbeddedThemeName;

/// 单次代码高亮允许的最大字节数（超过则降级为纯文本，防止超大文件卡死主线程）。
pub const MAX_HIGHLIGHT_BYTES: usize = 128 * 1024;
const MAX_DETECT_BYTES: usize = 8 * 1024;
const MAX_DETECT_LINES: usize = 120;
const MAX_DETECT_JSON_BYTES: usize = 64 * 1024;

/// 规范化的代码语言下拉选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeLangOption {
    pub token: &'static str,
    pub label: &'static str,
    pub category: &'static str,
    pub aliases: &'static str,
}

/// 代码语言下拉框完整目录（首项自动识别、次项显式纯文本，含常用语言与全部图表/乐谱）。
pub const CODE_LANG_OPTIONS: &[CodeLangOption] = &[
    CodeLangOption { token: "", label: "自动识别", category: "基础", aliases: "auto detect 自动 默认" },
    CodeLangOption { token: "none", label: "纯文本（关闭自动识别）", category: "基础", aliases: "plain text txt raw nohighlight 纯文本 无" },
    CodeLangOption { token: "rust", label: "Rust", category: "编程", aliases: "rs" },
    CodeLangOption { token: "python", label: "Python", category: "编程", aliases: "py python3" },
    CodeLangOption { token: "typescript", label: "TypeScript", category: "编程", aliases: "ts" },
    CodeLangOption { token: "tsx", label: "TSX", category: "编程", aliases: "react ts" },
    CodeLangOption { token: "javascript", label: "JavaScript", category: "编程", aliases: "js mjs cjs node" },
    CodeLangOption { token: "jsx", label: "JSX", category: "编程", aliases: "react js" },
    CodeLangOption { token: "go", label: "Go", category: "编程", aliases: "golang" },
    CodeLangOption { token: "c", label: "C", category: "编程", aliases: "h" },
    CodeLangOption { token: "cpp", label: "C++", category: "编程", aliases: "c++ cc cxx hpp hh" },
    CodeLangOption { token: "csharp", label: "C#", category: "编程", aliases: "c# cs dotnet" },
    CodeLangOption { token: "java", label: "Java", category: "编程", aliases: "jsp" },
    CodeLangOption { token: "kotlin", label: "Kotlin", category: "编程", aliases: "kt" },
    CodeLangOption { token: "swift", label: "Swift", category: "编程", aliases: "ios macos" },
    CodeLangOption { token: "zig", label: "Zig", category: "编程", aliases: "" },
    CodeLangOption { token: "ruby", label: "Ruby", category: "编程", aliases: "rb" },
    CodeLangOption { token: "php", label: "PHP", category: "编程", aliases: "" },
    CodeLangOption { token: "lua", label: "Lua", category: "编程", aliases: "" },
    CodeLangOption { token: "dart", label: "Dart", category: "编程", aliases: "flutter" },
    CodeLangOption { token: "scala", label: "Scala", category: "编程", aliases: "" },
    CodeLangOption { token: "haskell", label: "Haskell", category: "编程", aliases: "hs" },
    CodeLangOption { token: "erlang", label: "Erlang", category: "编程", aliases: "erl" },
    CodeLangOption { token: "r", label: "R", category: "编程", aliases: "" },
    CodeLangOption { token: "objective-c", label: "Objective-C", category: "编程", aliases: "objc oc m" },
    CodeLangOption { token: "glsl", label: "GLSL", category: "编程", aliases: "shader opengl" },
    CodeLangOption { token: "sql", label: "SQL", category: "数据与脚本", aliases: "sqlite postgres postgresql mysql" },
    CodeLangOption { token: "bash", label: "Bash / Shell", category: "数据与脚本", aliases: "sh shell zsh ash" },
    CodeLangOption { token: "powershell", label: "PowerShell", category: "数据与脚本", aliases: "ps ps1 pwsh" },
    CodeLangOption { token: "json", label: "JSON", category: "配置与标记", aliases: "jsonc" },
    CodeLangOption { token: "toml", label: "TOML", category: "配置与标记", aliases: "" },
    CodeLangOption { token: "yaml", label: "YAML", category: "配置与标记", aliases: "yml" },
    CodeLangOption { token: "ini", label: "INI / Config", category: "配置与标记", aliases: "cfg conf properties" },
    CodeLangOption { token: "xml", label: "XML / SVG", category: "配置与标记", aliases: "svg plist" },
    CodeLangOption { token: "html", label: "HTML", category: "配置与标记", aliases: "htm" },
    CodeLangOption { token: "css", label: "CSS", category: "配置与标记", aliases: "" },
    CodeLangOption { token: "scss", label: "SCSS / Sass", category: "配置与标记", aliases: "sass" },
    CodeLangOption { token: "markdown", label: "Markdown", category: "配置与标记", aliases: "md" },
    CodeLangOption { token: "latex", label: "LaTeX", category: "配置与标记", aliases: "tex math" },
    CodeLangOption { token: "dockerfile", label: "Dockerfile", category: "运维与接口", aliases: "docker" },
    CodeLangOption { token: "makefile", label: "Makefile", category: "运维与接口", aliases: "make mk mak" },
    CodeLangOption { token: "cmake", label: "CMake", category: "运维与接口", aliases: "cmakelists" },
    CodeLangOption { token: "nginx", label: "Nginx", category: "运维与接口", aliases: "" },
    CodeLangOption { token: "diff", label: "Diff / Patch", category: "运维与接口", aliases: "patch git" },
    CodeLangOption { token: "graphql", label: "GraphQL", category: "运维与接口", aliases: "gql" },
    CodeLangOption { token: "protobuf", label: "Protobuf", category: "运维与接口", aliases: "proto" },
    CodeLangOption { token: "mermaid", label: "Mermaid 图表", category: "图表与乐谱", aliases: "mmd flowchart sequence gantt 流程图" },
    CodeLangOption { token: "dot", label: "Graphviz (DOT)", category: "图表与乐谱", aliases: "graphviz digraph 关系图" },
    CodeLangOption { token: "plantuml", label: "PlantUML", category: "图表与乐谱", aliases: "puml uml 时序图" },
    CodeLangOption { token: "svgbob", label: "Svgbob (ASCII)", category: "图表与乐谱", aliases: "bob ascii 字符画" },
    CodeLangOption { token: "d2", label: "D2 架构图", category: "图表与乐谱", aliases: "architecture 架构图" },
    CodeLangOption { token: "dbml", label: "DBML 数据模型", category: "图表与乐谱", aliases: "er schema 表结构" },
    CodeLangOption { token: "wavedrom", label: "WaveDrom 波形图", category: "图表与乐谱", aliases: "wave 波形" },
    CodeLangOption { token: "echarts", label: "ECharts 图表", category: "图表与乐谱", aliases: "echart 柱状图 折线图 饼图" },
    CodeLangOption { token: "vega-lite", label: "Vega-Lite 图表", category: "图表与乐谱", aliases: "vegalite vl" },
    CodeLangOption { token: "chart", label: "Charts-rs 配置", category: "图表与乐谱", aliases: "charts charts-rs gauge 仪表盘" },
    CodeLangOption { token: "abc", label: "五线谱 (ABC)", category: "图表与乐谱", aliases: "abcjs music score staff 乐谱" },
];

/// 代码块语言最终解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCodeLang {
    pub lang: String,
    pub auto_detected: bool,
    pub explicit_plain: bool,
}

/// 判断语言标签是否表示「未指定 / 自动识别」。
pub fn is_auto_code_lang(lang: &str) -> bool {
    let raw = lang.trim();
    if raw.is_empty() {
        return true;
    }
    matches!(
        raw.to_ascii_lowercase().as_str(),
        "plain text" | "plaintext" | "plain" | "text" | "txt" | "auto"
    )
}

/// 判断语言标签是否表示「显式纯文本（禁用自动识别）」。
///
/// 注：`fdl_core::lang` 会将 `"text"`/`"plain"` 归一化回 `"Plain Text"`，
/// 而 `"none"` 不在别名表内，可在 DocxXML `<pre lang="none">` 与 Markdown 中无损往返。
pub fn is_explicit_plain_lang(lang: &str) -> bool {
    matches!(
        lang.trim().to_ascii_lowercase().as_str(),
        "none" | "raw" | "nohighlight"
    )
}

/// 规范化语言展示名称。
pub fn code_lang_display_label(lang: &str) -> String {
    let raw = lang.trim();
    if raw.is_empty() || is_explicit_plain_lang(raw) || is_auto_code_lang(raw) {
        return "纯文本".to_string();
    }
    let lowered = raw.to_ascii_lowercase();
    match lowered.as_str() {
        "rs" | "rust" => "Rust".to_string(),
        "py" | "python" | "python3" => "Python".to_string(),
        "js" | "javascript" | "mjs" | "cjs" => "JavaScript".to_string(),
        "jsx" => "JSX".to_string(),
        "ts" | "typescript" => "TypeScript".to_string(),
        "tsx" => "TSX".to_string(),
        "go" | "golang" => "Go".to_string(),
        "c" | "h" => "C".to_string(),
        "c++" | "cpp" | "cc" | "cxx" | "hpp" | "hh" => "C++".to_string(),
        "c#" | "csharp" | "cs" => "C#".to_string(),
        "java" | "jsp" => "Java".to_string(),
        "kt" | "kotlin" => "Kotlin".to_string(),
        "swift" => "Swift".to_string(),
        "zig" => "Zig".to_string(),
        "rb" | "ruby" => "Ruby".to_string(),
        "php" => "PHP".to_string(),
        "lua" => "Lua".to_string(),
        "dart" => "Dart".to_string(),
        "scala" => "Scala".to_string(),
        "hs" | "haskell" => "Haskell".to_string(),
        "erl" | "erlang" => "Erlang".to_string(),
        "r" => "R".to_string(),
        "objective-c" | "objectivec" | "objc" | "oc" => "Objective-C".to_string(),
        "glsl" | "opengl shading language" => "GLSL".to_string(),
        "sql" | "sqlite" | "postgres" | "postgresql" | "mysql" => "SQL".to_string(),
        "sh" | "bash" | "shell" | "zsh" | "ash" | "csh" | "tcsh" => "Bash".to_string(),
        "ps" | "ps1" | "powershell" => "PowerShell".to_string(),
        "json" | "jsonc" => "JSON".to_string(),
        "toml" => "TOML".to_string(),
        "yaml" | "yml" => "YAML".to_string(),
        "ini" | "cfg" | "conf" | "properties" => "INI".to_string(),
        "xml" | "svg" | "plist" => "XML".to_string(),
        "html" | "htm" => "HTML".to_string(),
        "css" => "CSS".to_string(),
        "scss" | "sass" => "SCSS".to_string(),
        "md" | "markdown" => "Markdown".to_string(),
        "tex" | "latex" | "math" => "LaTeX".to_string(),
        "dockerfile" | "docker" => "Dockerfile".to_string(),
        "makefile" | "make" | "mk" | "mak" => "Makefile".to_string(),
        "cmake" => "CMake".to_string(),
        "nginx" => "Nginx".to_string(),
        "diff" | "patch" => "Diff".to_string(),
        "graphql" | "gql" => "GraphQL".to_string(),
        "protobuf" | "proto" => "Protobuf".to_string(),
        "mermaid" | "mmd" => "Mermaid".to_string(),
        "dot" | "graphviz" => "Graphviz".to_string(),
        "plantuml" | "puml" | "uml" => "PlantUML".to_string(),
        "svgbob" | "bob" | "ascii" | "ascii-art" => "Svgbob".to_string(),
        "d2" => "D2".to_string(),
        "dbml" => "DBML".to_string(),
        "wavedrom" | "wave" => "WaveDrom".to_string(),
        "echarts" | "echart" => "ECharts".to_string(),
        "vega-lite" | "vegalite" | "vl" => "Vega-Lite".to_string(),
        "chart" | "charts" | "charts-rs" => "Chart".to_string(),
        "abc" | "abcjs" | "music" | "score" | "staff" => "五线谱 (ABC)".to_string(),
        _ => raw.to_string(),
    }
}

/// 纯 Rust 启发式代码语言识别（仅扫前 8 KiB / 120 行；绝不返回图表/乐谱语言）。
pub fn detect_code_lang(code: &str) -> Option<&'static str> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sample_end = if trimmed.len() <= MAX_DETECT_BYTES {
        trimmed.len()
    } else {
        trimmed.floor_char_boundary(MAX_DETECT_BYTES)
    };
    let sample = &trimmed[..sample_end];
    let lines: Vec<&str> = sample.lines().take(MAX_DETECT_LINES).collect();
    let first = lines.first().copied().unwrap_or("").trim();

    // 1. Shebang 强特征
    if let Some(sb) = first.strip_prefix("#!") {
        let sbl = sb.to_ascii_lowercase();
        if sbl.contains("python") {
            return Some("python");
        }
        if sbl.contains("bash") || sbl.contains("/sh") || sbl.contains(" sh") || sbl.contains("zsh") {
            return Some("bash");
        }
        if sbl.contains("node") || sbl.contains("deno") || sbl.contains("bun") {
            return Some("javascript");
        }
        if sbl.contains("ruby") {
            return Some("ruby");
        }
        if sbl.contains("perl") {
            return Some("perl");
        }
        if sbl.contains("php") {
            return Some("php");
        }
    }

    // 2. 强首部/文档特征
    let first_lower = first.to_ascii_lowercase();
    if first_lower.starts_with("<?php") {
        return Some("php");
    }
    if first_lower.starts_with("<!doctype html") || first_lower.starts_with("<html") {
        return Some("html");
    }
    if first_lower.starts_with("<?xml") || first_lower.starts_with("<svg") {
        return Some("xml");
    }
    if lines.iter().any(|l| l.starts_with("diff --git ")) {
        return Some("diff");
    }

    // 3. 严格 JSON 检测
    if trimmed.len() <= MAX_DETECT_JSON_BYTES
        && ((trimmed.starts_with('{') && trimmed.ends_with('}'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && (trimmed.contains(':') || trimmed.contains(',') || trimmed.contains('['))
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
    {
        return Some("json");
    }

    // 4. 多信号加权打分（门槛 >= 4，避免散文/日志误判）
    let mut rust = 0i32;
    let mut python = 0i32;
    let mut ts = 0i32;
    let mut js = 0i32;
    let mut go = 0i32;
    let mut cpp = 0i32;
    let mut c = 0i32;
    let mut java = 0i32;
    let mut kotlin = 0i32;
    let mut csharp = 0i32;
    let mut swift = 0i32;
    let mut sql = 0i32;
    let mut bash = 0i32;
    let mut ps = 0i32;
    let mut toml = 0i32;
    let mut yaml = 0i32;
    let mut html = 0i32;
    let mut css = 0i32;
    let mut dockerfile = 0i32;
    let mut makefile = 0i32;
    let mut ruby = 0i32;
    let mut lua = 0i32;
    let mut zig = 0i32;
    let mut latex = 0i32;

    let mut has_sql_select = false;
    let mut has_sql_from = false;

    for raw_line in &lines {
        let l = raw_line.trim();
        if l.is_empty() {
            continue;
        }
        let ll = l.to_ascii_lowercase();

        // Rust
        if l.starts_with("#[derive(")
            || l.starts_with("#[cfg(")
            || l.starts_with("#[test]")
            || l.starts_with("#[error(")
            || l.starts_with("#[allow(")
            || l.starts_with("#[serde(")
            || l.starts_with("#![")
        {
            rust += 4;
        }
        if l.starts_with("pub fn ")
            || l.starts_with("pub async fn ")
            || l.starts_with("pub struct ")
            || l.starts_with("pub enum ")
            || l.starts_with("pub trait ")
            || l.starts_with("pub mod ")
            || l.starts_with("pub(crate) ")
            || l.starts_with("impl<")
            || l.starts_with("impl ")
            || l.starts_with("fn main(")
            || l.starts_with("use std::")
            || l.starts_with("use crate::")
            || l.starts_with("use super::")
        {
            rust += 4;
        }
        if l.starts_with("use ") && l.contains("::") && l.ends_with(';') {
            rust += 4;
        }
        if l.contains("let mut ")
            || l.contains("println!(")
            || l.contains("eprintln!(")
            || l.contains("format!(")
            || l.contains("vec![")
            || l.contains("-> Result<")
            || l.contains("-> Option<")
            || l.contains("-> Self")
            || l.contains("&mut ")
            || l.contains("&str")
        {
            rust += 2;
        }
        if (l.starts_with("match ") || l.contains(" match ")) && sample.contains("=>") {
            rust += 2;
        }
        if l.contains("Ok(") || l.contains("Err(") || l.contains("Some(") {
            rust += 1;
        }

        // Python
        if l.starts_with("def ") && l.ends_with(':') {
            python += 4;
        }
        if l.starts_with("class ") && l.ends_with(':') {
            python += 3;
        }
        if l.starts_with("from ") && l.contains(" import ") {
            python += 4;
        }
        if l.starts_with("elif ") && l.ends_with(':') {
            python += 3;
        }
        if l.starts_with("if __name__ == ") {
            python += 5;
        }
        if l.starts_with("return ") && !l.ends_with(';') {
            python += 1;
        }
        if l.contains("print(") && !l.ends_with(';') {
            python += 2;
        }

        // TypeScript / JavaScript
        if l.starts_with("interface ") && l.contains('{') {
            ts += 4;
        }
        if l.starts_with("type ") && l.contains('=') && (l.contains('|') || l.contains('{')) {
            ts += 3;
        }
        if l.starts_with("export interface ")
            || l.starts_with("export type ")
            || l.contains(": string")
            || l.contains(": number")
            || l.contains(": boolean")
            || l.contains("): string")
            || l.contains("): number")
            || l.contains("): void")
        {
            ts += 3;
        }
        if l.starts_with("const ") || l.starts_with("let ") || l.starts_with("export function ") || l.starts_with("import ") && l.contains(" from ") {
            js += 2;
            ts += 2;
        }
        if l.starts_with("function ") && l.contains('{') {
            js += 3;
        }
        if l.contains("console.log(") || l.contains("===") || l.contains("document.querySelector") {
            js += 2;
        }
        if l.contains("module.exports") || l.contains("require(") {
            js += 3;
        }

        // Go
        if l.starts_with("package ") && !l.ends_with(';') && l.split_whitespace().count() == 2 {
            go += 4;
        }
        if l.starts_with("func ") && (l.contains('{') || l.contains('(')) {
            go += 4;
        }
        if l.contains(":= ") {
            go += 2;
        }
        if l.contains("fmt.Print") || l.starts_with("defer ") || l.starts_with("go func") {
            go += 3;
        }

        // C++ / C
        if l.starts_with("#include <") || l.starts_with("#include \"") {
            c += 3;
            cpp += 3;
        }
        if l.contains("std::") || l.starts_with("namespace ") || l.starts_with("template<") || l.contains("cout <<") {
            cpp += 4;
        }
        if l.starts_with("int main(") {
            c += 3;
            cpp += 2;
        }
        if l.contains("printf(") || l.contains("malloc(") || l.starts_with("typedef struct") {
            c += 3;
        }

        // Java / Kotlin / C# / Swift
        if l.starts_with("public class ") || l.starts_with("public static void main") || l.contains("System.out.println(") {
            java += 4;
        }
        if l.starts_with("import java.") {
            java += 4;
        }
        if l.starts_with("fun ") && (l.contains('{') || l.contains("->")) {
            kotlin += 3;
        }
        if l.starts_with("data class ") || l.starts_with("val ") && l.contains(':') {
            kotlin += 4;
        }
        if l.starts_with("using System") || l.contains("Console.WriteLine(") || l.starts_with("namespace ") && !l.contains("::") {
            csharp += 4;
        }
        if l.starts_with("guard let ") || l.starts_with("func ") && l.contains("-> ") {
            swift += 4;
        }
        if l.starts_with("import SwiftUI") || l.starts_with("import Foundation") {
            swift += 5;
        }

        // SQL
        if ll.starts_with("select ") {
            has_sql_select = true;
            sql += 2;
        }
        if ll.starts_with("from ") || ll.contains(" from ") {
            has_sql_from = true;
        }
        if ll.starts_with("insert into ")
            || ll.starts_with("update ") && ll.contains(" set ")
            || ll.starts_with("delete from ")
            || ll.starts_with("create table ")
            || ll.starts_with("alter table ")
            || ll.starts_with("where ")
            || ll.starts_with("order by ")
            || ll.starts_with("group by ")
            || ll.contains(" join ")
        {
            sql += 2;
        }

        // Bash / PowerShell
        if l.starts_with("set -euo")
            || l.starts_with("export ") && l.contains('=')
            || l.starts_with("echo ")
            || l == "fi"
            || l == "done"
            || l.starts_with("if [[ ")
        {
            bash += 3;
        }
        if l.contains("Write-Host")
            || l.contains("Get-ChildItem")
            || l.contains("Set-ExecutionPolicy")
            || l.contains("$env:")
            || l.starts_with("param(")
        {
            ps += 4;
        }

        // TOML / YAML
        if l.starts_with('[') && l.ends_with(']') && !l.contains(' ') && !l.contains("derive") && l.len() > 2 {
            toml += 2;
        }
        if let Some((k, v)) = l.split_once(" = ")
            && !k.is_empty()
            && k.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.')
            && (v.starts_with('"') || v.starts_with('[') || v == "true" || v == "false" || v.chars().next().is_some_and(|c| c.is_ascii_digit()))
        {
            toml += 2;
        }
        if !raw_line.contains('=')
            && !l.starts_with('#')
            && !l.starts_with("http")
            && let Some((k, v)) = l.split_once(": ")
            && !k.is_empty()
            && !k.contains(' ')
            && k.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            && !v.is_empty()
        {
            yaml += 2;
        }
        if l == "---" {
            yaml += 1;
        }

        // HTML / CSS
        if ll.contains("<div") || ll.contains("<span") || ll.contains("<script") || ll.contains("</div") || ll.contains("</body") {
            html += 3;
        }
        if l.ends_with('{') && (l.starts_with('.') || l.starts_with('#') || l.starts_with('@')) && !l.starts_with("#[") {
            css += 2;
        }
        if l.ends_with(';') && (ll.starts_with("display:") || ll.starts_with("color:") || ll.starts_with("background:") || ll.starts_with("margin:") || ll.starts_with("padding:")) {
            css += 3;
        }

        // Dockerfile / Makefile
        if l.starts_with("FROM ") || l.starts_with("WORKDIR ") || l.starts_with("ENTRYPOINT ") || l.starts_with("RUN ") {
            dockerfile += 3;
        }
        if l.starts_with(".PHONY:") || l.contains("$(") && l.ends_with(')') {
            makefile += 4;
        }

        // Ruby / Lua / Zig / LaTeX
        if l.starts_with("def ") && !l.ends_with(':') || l.starts_with("attr_accessor ") {
            ruby += 3;
        }
        if l == "end" {
            ruby += 1;
            lua += 1;
        }
        if l.starts_with("local ") && l.contains('=') && !l.ends_with(';') {
            lua += 3;
        }
        if l.starts_with("const ") && l.contains("@import(") || l.starts_with("pub fn ") && l.contains("anyerror") {
            zig += 5;
        }
        if l.starts_with("\\documentclass") || l.starts_with("\\begin{") || l.starts_with("\\usepackage") {
            latex += 4;
        }
    }

    if has_sql_select && has_sql_from {
        sql += 3;
    }

    // 优先顺序解决常见重叠（如 rust > cpp > c、typescript > javascript）
    let candidates = [
        ("rust", rust),
        ("zig", zig),
        ("typescript", ts),
        ("javascript", js),
        ("python", python),
        ("go", go),
        ("cpp", cpp),
        ("c", c),
        ("csharp", csharp),
        ("kotlin", kotlin),
        ("java", java),
        ("swift", swift),
        ("sql", sql),
        ("powershell", ps),
        ("bash", bash),
        ("toml", toml),
        ("yaml", yaml),
        ("html", html),
        ("css", css),
        ("dockerfile", dockerfile),
        ("makefile", makefile),
        ("ruby", ruby),
        ("lua", lua),
        ("latex", latex),
    ];

    candidates
        .into_iter()
        .filter(|(_, score)| *score >= 4)
        .max_by_key(|(_, score)| *score)
        .map(|(lang, _)| lang)
}

/// 综合代码块标注语言与内容自动识别，得到实际高亮语言与角标状态。
pub fn resolve_effective_code_lang(lang: &str, code: &str) -> ResolvedCodeLang {
    if is_explicit_plain_lang(lang) {
        return ResolvedCodeLang {
            lang: String::new(),
            auto_detected: false,
            explicit_plain: true,
        };
    }
    if is_auto_code_lang(lang) {
        if let Some(detected) = detect_code_lang(code) {
            return ResolvedCodeLang {
                lang: detected.to_string(),
                auto_detected: true,
                explicit_plain: false,
            };
        }
        return ResolvedCodeLang {
            lang: String::new(),
            auto_detected: false,
            explicit_plain: false,
        };
    }
    ResolvedCodeLang {
        lang: lang.trim().to_string(),
        auto_detected: false,
        explicit_plain: false,
    }
}

/// 桌面端画布消费的单段高亮信息（字节偏移严格位于原始 `code` 的 UTF-8 边界上）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeHighlightSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub fg: [u8; 4],
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<two_face::theme::EmbeddedLazyThemeSet> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(two_face::syntax::extra_newlines)
}

fn theme(dark: bool) -> &'static Theme {
    let ts = THEME_SET.get_or_init(two_face::theme::extra);
    if dark {
        ts.get(EmbeddedThemeName::OneHalfDark)
    } else {
        ts.get(EmbeddedThemeName::InspiredGithub)
    }
}

/// 在后台启动线程预热 `two_face` 语法集与主题集，避免首次打开代码块笔记时主线程卡顿。
pub fn warm_up_syntax() {
    let _ = syntax_set();
    let _ = theme(false);
}

/// 将 `fdl_core::lang` 显示名或常见缩写归一化为 `syntect` 可识别的 token。
pub fn resolve_code_lang_token(lang: &str) -> &str {
    let raw = lang.trim();
    if raw.is_empty() {
        return "";
    }
    let lowered = raw.to_ascii_lowercase();
    match lowered.as_str() {
        "plain text" | "plaintext" | "plain" | "text" | "txt" | "none" => "",
        "rs" | "rust" => "rs",
        "py" | "python" | "python3" => "py",
        "js" | "javascript" | "mjs" | "cjs" => "js",
        "jsx" => "jsx",
        "ts" | "typescript" => "ts",
        "tsx" => "tsx",
        "go" | "golang" => "go",
        "c" | "h" => "c",
        "c++" | "cpp" | "cc" | "cxx" | "hpp" | "hh" => "cpp",
        "c#" | "csharp" | "cs" => "cs",
        "java" | "jsp" => "java",
        "kt" | "kotlin" => "kt",
        "swift" => "swift",
        "rb" | "ruby" => "rb",
        "php" => "php",
        "lua" => "lua",
        "zig" => "zig",
        "sql" | "sqlite" | "postgres" | "postgresql" | "mysql" => "sql",
        "sh" | "bash" | "shell" | "zsh" | "ash" | "csh" | "tcsh" => "sh",
        "ps" | "ps1" | "powershell" => "ps1",
        "json" | "jsonc" | "echarts" | "echart" | "vega-lite" | "vegalite" | "vl" | "chart"
        | "charts" | "charts-rs" | "wavedrom" | "wave" => "json",
        "toml" => "toml",
        "ini" | "cfg" | "conf" | "properties" => "ini",
        "yaml" | "yml" => "yaml",
        "xml" | "svg" | "plist" => "xml",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" | "sass" => "scss",
        "md" | "markdown" => "md",
        "tex" | "latex" | "math" => "tex",
        "dockerfile" | "docker" => "Dockerfile",
        "makefile" | "make" | "mk" | "mak" => "Makefile",
        "cmake" => "CMakeLists.txt",
        "diff" | "patch" => "diff",
        "graphql" | "gql" => "graphql",
        "protobuf" | "proto" => "proto",
        "r" => "r",
        "scala" => "scala",
        "haskell" | "hs" => "hs",
        "erlang" | "erl" => "erl",
        "dart" => "dart",
        "objective-c" | "objectivec" | "objc" | "oc" => "m",
        "glsl" | "opengl shading language" => "glsl",
        "nginx" => "nginx",
        "dot" | "graphviz" => "dot",
        "mermaid" | "mmd" => "md",
        "plantuml" | "puml" | "uml" => "txt",
        "svgbob" | "bob" | "ascii" | "ascii-art" => "",
        "abc" | "abcjs" | "music" | "score" | "staff" => "",
        _ => raw,
    }
}

fn find_syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let token = resolve_code_lang_token(lang);
    if token.is_empty() {
        return None;
    }
    let ss = syntax_set();
    ss.find_syntax_by_token(token)
        .or_else(|| ss.find_syntax_by_extension(token))
        .or_else(|| ss.find_syntax_by_name(lang.trim()))
        .or_else(|| {
            let trimmed = lang.trim();
            ss.syntaxes()
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(trimmed))
        })
        .filter(|s| s.name != "Plain Text")
}

/// 生成桌面画布使用的语法高亮字节片段列表。
///
/// 未知语言、纯文本或超过 [`MAX_HIGHLIGHT_BYTES`] 时返回空 `Vec`。
pub fn highlight_code_spans(code: &str, lang: &str, dark: bool) -> Vec<CodeHighlightSpan> {
    if code.is_empty() || code.len() > MAX_HIGHLIGHT_BYTES {
        return Vec::new();
    }
    let Some(syntax) = find_syntax(lang) else {
        return Vec::new();
    };
    let ss = syntax_set();
    let th = theme(dark);
    let mut h = HighlightLines::new(syntax, th);
    let mut out: Vec<CodeHighlightSpan> = Vec::new();
    let mut offset = 0usize;

    for line in LinesWithEndings::from(code) {
        let Ok(ranges) = h.highlight_line(line, ss) else {
            offset += line.len();
            continue;
        };
        for (style, text) in ranges {
            let len = text.len();
            if len == 0 {
                continue;
            }
            let start = offset;
            let end = offset + len;
            offset = end;
            if !code.is_char_boundary(start) || !code.is_char_boundary(end) {
                continue;
            }
            let fg = [
                style.foreground.r,
                style.foreground.g,
                style.foreground.b,
                style.foreground.a,
            ];
            let bold = style.font_style.contains(FontStyle::BOLD);
            let italic = style.font_style.contains(FontStyle::ITALIC);
            let underline = style.font_style.contains(FontStyle::UNDERLINE);

            // 合并相邻同样式片段，降低画布折行与绘制开销
            if let Some(last) = out.last_mut()
                && last.byte_end == start
                && last.fg == fg
                && last.bold == bold
                && last.italic == italic
                && last.underline == underline
            {
                last.byte_end = end;
            } else {
                out.push(CodeHighlightSpan {
                    byte_start: start,
                    byte_end: end,
                    fg,
                    bold,
                    italic,
                    underline,
                });
            }
        }
    }
    out
}

/// 将代码渲染为安全的语义 `class="hl-*"` HTML 片段（零 `style=` 属性，强制 HTML 转义）。
pub fn highlight_code_to_safe_html(code: &str, lang: &str) -> String {
    if code.is_empty() {
        return String::new();
    }
    if code.len() > MAX_HIGHLIGHT_BYTES {
        return esc_html(code);
    }
    let Some(syntax) = find_syntax(lang) else {
        return esc_html(code);
    };
    let ss = syntax_set();
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut out = String::with_capacity(code.len().saturating_mul(2));

    for line in LinesWithEndings::from(code) {
        let Ok(ops) = state.parse_line(line, ss) else {
            out.push_str(&esc_html(line));
            continue;
        };
        let mut cursor = 0usize;
        for (pos, op) in ops {
            let pos = pos.min(line.len());
            if pos > cursor && line.is_char_boundary(cursor) && line.is_char_boundary(pos) {
                emit_hl_span(&mut out, &stack, &line[cursor..pos]);
                cursor = pos;
            }
            let _ = stack.apply(&op);
        }
        if cursor < line.len() && line.is_char_boundary(cursor) {
            emit_hl_span(&mut out, &stack, &line[cursor..]);
        }
    }
    out
}

fn emit_hl_span(out: &mut String, stack: &ScopeStack, text: &str) {
    if text.is_empty() {
        return;
    }
    let cls = classify_scope(stack);
    if let Some(c) = cls {
        out.push_str("<span class=\"");
        out.push_str(c);
        out.push_str("\">");
        push_esc_html(out, text);
        out.push_str("</span>");
    } else {
        push_esc_html(out, text);
    }
}

fn classify_scope(stack: &ScopeStack) -> Option<&'static str> {
    // 从最内层 scope 向外层匹配，保证属性/字符串/注释优先级正确
    for scope in stack.as_slice().iter().rev() {
        let s = scope.build_string();
        if s.starts_with("comment") {
            return Some("hl-cmt");
        }
        if s.starts_with("string") || s.starts_with("markup.raw") {
            return Some("hl-str");
        }
        if s.starts_with("constant.numeric")
            || s.starts_with("constant.language")
            || s.starts_with("constant.character")
        {
            return Some("hl-num");
        }
        if s.starts_with("meta.annotation")
            || s.starts_with("meta.attribute")
            || s.starts_with("entity.other.attribute-name")
            || s.starts_with("entity.name.tag")
            || s.starts_with("variable.annotation")
        {
            return Some("hl-attr");
        }
        if s.starts_with("entity.name.function")
            || s.starts_with("support.function")
            || s.starts_with("meta.function-call")
        {
            return Some("hl-fn");
        }
        if s.starts_with("keyword.operator") {
            return Some("hl-op");
        }
        if s.starts_with("storage.type.function")
            || s.starts_with("storage.type.struct")
            || s.starts_with("storage.type.enum")
            || s.starts_with("storage.type.trait")
            || s.starts_with("storage.type.class")
            || s.starts_with("storage.type.impl")
            || s.starts_with("storage.type.interface")
            || s.starts_with("storage.type.type")
            || s.starts_with("storage.type.const")
            || s.starts_with("storage.type.module")
        {
            return Some("hl-kw");
        }
        if s.starts_with("entity.name.type")
            || s.starts_with("entity.name.class")
            || s.starts_with("entity.name.struct")
            || s.starts_with("entity.name.enum")
            || s.starts_with("entity.name.trait")
            || s.starts_with("support.type")
            || s.starts_with("support.class")
            || s.starts_with("storage.type")
        {
            return Some("hl-ty");
        }
        if s.starts_with("keyword") || s.starts_with("storage") {
            return Some("hl-kw");
        }
        if s.starts_with("punctuation.separator") || s.starts_with("punctuation.terminator") {
            return Some("hl-op");
        }
    }
    None
}

fn esc_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_esc_html(&mut out, s);
    out
}

fn push_esc_html(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_rust_enum_with_attribute_and_chinese_comment() {
        let code = "// 错误定义\n#[derive(Debug, Error)]\npub enum AiError {\n    #[error(\"missing: {0}\")]\n    Missing(String),\n}\n";
        let light = highlight_code_spans(code, "rust", false);
        let dark = highlight_code_spans(code, "Rust", true);
        assert!(light.len() >= 6, "expected multiple highlight spans in light mode");
        assert!(dark.len() >= 6, "expected multiple highlight spans in dark mode");
        // 确保所有字节边界合法且完全覆盖
        for sp in &light {
            assert!(sp.byte_start < sp.byte_end);
            assert!(code.is_char_boundary(sp.byte_start));
            assert!(code.is_char_boundary(sp.byte_end));
        }
        let html = highlight_code_to_safe_html(code, "rust");
        assert!(html.contains("class=\"hl-kw\""), "html={html}");
        assert!(html.contains("class=\"hl-cmt\""), "html={html}");
        assert!(html.contains("class=\"hl-str\""), "html={html}");
        assert!(!html.contains("style="), "must not emit inline style");
    }

    #[test]
    fn unknown_lang_and_xss_payload_are_safe() {
        let xss = "<script>alert(1)</script>";
        assert!(highlight_code_spans(xss, "plaintext", false).is_empty());
        let html = highlight_code_to_safe_html(xss, "html");
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;"));
        assert!(html.contains("script"));
    }

    #[test]
    fn detects_user_rust_error_enum_and_respects_explicit_none() {
        let code = r#"use thiserror::Error;

#[derive(Debug, Error)]
pub enum AiError {
    #[error("unknown AI strategy: {0}")]
    UnknownStrategy(String),
    #[error("analysis not available for node")]
    AnalysisMissing,
}"#;
        assert_eq!(detect_code_lang(code), Some("rust"));
        let resolved = resolve_effective_code_lang("Plain Text", code);
        assert!(resolved.auto_detected);
        assert!(!resolved.explicit_plain);
        assert_eq!(resolved.lang, "rust");
        assert!(
            highlight_code_spans(code, &resolved.lang, false).len() >= 6,
            "auto-detected rust should produce syntax highlight spans"
        );

        let none_res = resolve_effective_code_lang("none", code);
        assert!(!none_res.auto_detected);
        assert!(none_res.explicit_plain);
        assert!(none_res.lang.is_empty());
        assert_eq!(code_lang_display_label("none"), "纯文本");
        assert_eq!(code_lang_display_label("rust"), "Rust");
        assert_eq!(code_lang_display_label("abc"), "五线谱 (ABC)");
    }

    #[test]
    fn detects_common_languages_and_skips_plain_prose() {
        assert_eq!(
            detect_code_lang("def fib(n):\n    if n <= 1:\n        return n\n    return fib(n-1) + fib(n-2)"),
            Some("python")
        );
        assert_eq!(
            detect_code_lang("interface User {\n  id: string;\n  name: string;\n}\nexport function greet(u: User): string { return u.name; }"),
            Some("typescript")
        );
        assert_eq!(
            detect_code_lang("package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hi\")\n}"),
            Some("go")
        );
        assert_eq!(
            detect_code_lang("SELECT u.id, u.name\nFROM users u\nWHERE u.active = 1\nORDER BY u.id DESC;"),
            Some("sql")
        );
        assert_eq!(
            detect_code_lang("{\"name\": \"kejian\", \"version\": 1, \"tags\": [\"rust\"]}"),
            Some("json")
        );
        assert_eq!(
            detect_code_lang("[package]\nname = \"kejian\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\""),
            Some("toml")
        );
        assert_eq!(
            detect_code_lang("#!/usr/bin/env bash\nset -euo pipefail\necho \"hello\""),
            Some("bash")
        );
        assert_eq!(
            detect_code_lang("这是一段普通中文笔记，记录今天的安排和待办事项。"),
            None
        );
        assert_eq!(
            detect_code_lang("Just a plain log line: server started ok"),
            None
        );
        assert_eq!(
            detect_code_lang("flowchart LR\n  A[开始] --> B[结束]"),
            None,
            "must never auto-hijack plain blocks into diagram languages"
        );
    }
}
