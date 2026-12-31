//! 时间轴自定义配色领域模型、解析规则与 `#标签` 提取工具（桌面端与 WebUI 共用）。
//!
//! 方案 B 混合存储：
//! - 单条工时记录的独立色存储在 `time_entries.color` 列（可空 `#RRGGBB`），行级无冲突同步、
//!   删记录自动带走、REST/HTMX/MCP 原生可见；
//! - 组织级轻量规则（优先级、`#tag` 色表、块类型默认色）存储在 `settings` 表
//!   键 [`TIMELINE_COLOR_PREFS_KEY`]（`scope = "synced"`），并使用基于组织 ID 的确定性
//!   UUIDv5 [`synced_setting_id`]，避免双端离线同建时撞唯一索引。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Id;

/// `settings` 表中组织级时间轴配色规则的键名（`scope = "synced"`）。
pub const TIMELINE_COLOR_PREFS_KEY: &str = "timeline.color_prefs";

/// 时间块类型（与桌面画布 / WebUI 视图共享语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineBlockKind {
    /// 实际工时块（实心）。
    Actual,
    /// 排班计划块（半透明 + 虚线描边感）。
    Planned,
    /// 固定日程/会议块（灰底阻塞槽位）。
    Fixed,
}

/// 时间块颜色解析优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TimelineColorPriority {
    /// 默认（TimeTagger 风格）：单条覆盖 > `#标签`配色 > 项目配色 > 类型默认色。
    #[default]
    TagFirst,
    /// 项目优先：单条覆盖 > 项目配色 > `#标签`配色 > 类型默认色。
    ProjectFirst,
}

/// 解析后的颜色来源（用于编辑器实时回显）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColorSource {
    EntryOverride,
    Tag(String),
    Project,
    DefaultKind,
}

impl ColorSource {
    pub fn label(&self) -> String {
        match self {
            Self::EntryOverride => "独立覆盖".into(),
            Self::Tag(tg) => format!("继承 #{tg}"),
            Self::Project => "继承项目".into(),
            Self::DefaultKind => "默认色".into(),
        }
    }
}

/// 组织级轻量时间块配色规则（随 `settings` 表 `scope = "synced"` 持久化与双向同步）。
///
/// 注意：刻意不加 `#[serde(deny_unknown_fields)]`，确保旧版含 `entry_colors` 的 JSON 仍可无损反序列化。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimelineColorPrefs {
    pub priority: TimelineColorPriority,
    /// `#标签` 配色规则（键为去除 `#` 的小写规范名，值为 24-bit RGB）。
    pub tag_colors: BTreeMap<String, u32>,
    pub unassigned_color: u32,
    pub planned_color: u32,
    pub fixed_color: u32,
}

impl Default for TimelineColorPrefs {
    fn default() -> Self {
        Self {
            priority: TimelineColorPriority::TagFirst,
            tag_colors: BTreeMap::new(),
            unassigned_color: 0x3B63D6,
            planned_color: 0xD97706,
            fixed_color: 0x64748B,
        }
    }
}

impl TimelineColorPrefs {
    pub fn normalize_tag_key(raw: &str) -> String {
        raw.trim()
            .trim_start_matches('#')
            .trim_start_matches('＃')
            .trim()
            .to_lowercase()
    }

    pub fn tag_color(&self, tag: &str) -> Option<u32> {
        let key = Self::normalize_tag_key(tag);
        if key.is_empty() {
            return None;
        }
        self.tag_colors.get(&key).copied().map(|c| c & 0x00FF_FFFF)
    }

    pub fn set_tag_color(&mut self, tag: &str, rgb: u32) {
        let key = Self::normalize_tag_key(tag);
        if !key.is_empty() {
            self.tag_colors.insert(key, rgb & 0x00FF_FFFF);
        }
    }

    pub fn clear_tag_color(&mut self, tag: &str) {
        let key = Self::normalize_tag_key(tag);
        if !key.is_empty() {
            self.tag_colors.remove(&key);
        }
    }

    pub fn normalized(mut self) -> Self {
        self.tag_colors = self
            .tag_colors
            .into_iter()
            .filter_map(|(k, v)| {
                let nk = Self::normalize_tag_key(&k);
                (!nk.is_empty()).then_some((nk, v & 0x00FF_FFFF))
            })
            .collect();
        self.unassigned_color &= 0x00FF_FFFF;
        self.planned_color &= 0x00FF_FFFF;
        self.fixed_color &= 0x00FF_FFFF;
        self
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// 基于组织 ID 与键名生成确定性 UUIDv5，使双端离线新建同一条组织级 `synced` 设置时
/// 命中相同的 `entity_id`，避免触碰 `(key, scope, organization_id)` 唯一索引冲突。
pub fn synced_setting_id(org_id: Id, key: &str) -> Id {
    let name = format!("kejian:setting:synced:{key}");
    Uuid::new_v5(&org_id, name.as_bytes())
}

/// 解析 `#RRGGBB` / `RRGGBB` / `#RGB` / `RGB`（兼容全角 `＃`）为 24-bit RGB。
pub fn parse_hex_rgb(input: &str) -> Option<u32> {
    let s = input.trim().trim_start_matches(['#', '＃']);
    match s.len() {
        6 if s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            u32::from_str_radix(s, 16).ok().map(|v| v & 0x00FF_FFFF)
        }
        3 if s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let mut buf = [0u8; 6];
            let bytes = s.as_bytes();
            buf[0] = bytes[0];
            buf[1] = bytes[0];
            buf[2] = bytes[1];
            buf[3] = bytes[1];
            buf[4] = bytes[2];
            buf[5] = bytes[2];
            let expanded = std::str::from_utf8(&buf).ok()?;
            u32::from_str_radix(expanded, 16).ok().map(|v| v & 0x00FF_FFFF)
        }
        _ => None,
    }
}

/// 格式化 24-bit RGB 为 `#RRGGBB`（大写）。
pub fn format_hex_rgb(rgb: u32) -> String {
    format!("#{:06X}", rgb & 0x00FF_FFFF)
}

/// 规范化 Hex 色值字符串为 `#RRGGBB`（大写）。
pub fn normalize_hex_color(input: &str) -> Option<String> {
    parse_hex_rgb(input).map(format_hex_rgb)
}

/// 将描述文本切分为普通文本与 `#标签` 片段供日视图卡片内联高亮绘制与标签提取。
pub fn split_text_and_tags(text: &str) -> Vec<(&str, bool)> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let (byte_idx, ch) = chars[i];
        if ch == '#' || ch == '＃' {
            let prev_ok = i == 0
                || matches!(
                    chars[i - 1].1,
                    ' ' | '\t'
                        | '\n'
                        | '\r'
                        | '('
                        | '['
                        | '{'
                        | '（'
                        | '【'
                        | '，'
                        | ','
                        | '、'
                        | '·'
                        | ';'
                        | '；'
                );
            if prev_ok && i + 1 < chars.len() {
                let first = chars[i + 1].1;
                if first.is_alphabetic() || first == '_' {
                    if byte_idx > seg_start {
                        out.push((&text[seg_start..byte_idx], false));
                    }
                    let mut j = i + 2;
                    while j < chars.len() {
                        let c = chars[j].1;
                        if c.is_alphanumeric() || matches!(c, '_' | '-' | '/') {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    let end = if j < chars.len() {
                        chars[j].0
                    } else {
                        text.len()
                    };
                    out.push((&text[byte_idx..end], true));
                    seg_start = end;
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
    if seg_start < text.len() {
        out.push((&text[seg_start..], false));
    }
    out
}

/// 从描述文本解析内联 `#标签`（忽略 `#42` 等纯数字引用，支持中英文、下划线、连字符与斜杠）。
pub fn extract_inline_tags(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen_lower = HashSet::new();
    for (seg, is_tag) in split_text_and_tags(text) {
        if !is_tag {
            continue;
        }
        let body = seg.trim_start_matches('#').trim_start_matches('＃');
        let lower = body.to_lowercase();
        if !body.is_empty() && seen_lower.insert(lower) {
            out.push(body.to_string());
        }
    }
    out
}

/// 纯函数：按三层规则解析时间块主色及其来源。
pub fn resolve_block_color_source(
    prefs: &TimelineColorPrefs,
    entry_color_override: Option<u32>,
    kind: TimelineBlockKind,
    tags: &[String],
    project_color: Option<u32>,
) -> (u32, ColorSource) {
    if let Some(c) = entry_color_override {
        return (c & 0x00FF_FFFF, ColorSource::EntryOverride);
    }
    let tag_hit = tags
        .iter()
        .find_map(|tg| prefs.tag_color(tg).map(|c| (tg.clone(), c)));
    let fallback = match kind {
        TimelineBlockKind::Actual => prefs.unassigned_color & 0x00FF_FFFF,
        TimelineBlockKind::Planned => prefs.planned_color & 0x00FF_FFFF,
        TimelineBlockKind::Fixed => prefs.fixed_color & 0x00FF_FFFF,
    };
    match kind {
        TimelineBlockKind::Fixed => {
            if let Some((tg, c)) = tag_hit {
                (c, ColorSource::Tag(tg))
            } else {
                (fallback, ColorSource::DefaultKind)
            }
        }
        TimelineBlockKind::Actual | TimelineBlockKind::Planned => match prefs.priority {
            TimelineColorPriority::TagFirst => {
                if let Some((tg, c)) = tag_hit {
                    (c, ColorSource::Tag(tg))
                } else if let Some(pc) = project_color {
                    (pc & 0x00FF_FFFF, ColorSource::Project)
                } else {
                    (fallback, ColorSource::DefaultKind)
                }
            }
            TimelineColorPriority::ProjectFirst => {
                if let Some(pc) = project_color {
                    (pc & 0x00FF_FFFF, ColorSource::Project)
                } else if let Some((tg, c)) = tag_hit {
                    (c, ColorSource::Tag(tg))
                } else {
                    (fallback, ColorSource::DefaultKind)
                }
            }
        },
    }
}

/// 纯函数：返回时间块最终主色（RGB）。
pub fn resolve_block_color(
    prefs: &TimelineColorPrefs,
    entry_color_override: Option<u32>,
    kind: TimelineBlockKind,
    tags: &[String],
    project_color: Option<u32>,
) -> u32 {
    resolve_block_color_source(prefs, entry_color_override, kind, tags, project_color).0
}

/// 纯函数：为日视图竖直轨道/卡片左条生成多标签叠色条纹（最多 3 色）。
pub fn resolve_block_stripes(
    prefs: &TimelineColorPrefs,
    entry_color_override: Option<u32>,
    kind: TimelineBlockKind,
    tags: &[String],
    primary_color: u32,
) -> Vec<u32> {
    if kind == TimelineBlockKind::Actual
        && entry_color_override.is_none()
        && prefs.priority == TimelineColorPriority::TagFirst
    {
        let mut stripes = Vec::new();
        for tg in tags {
            if let Some(c) = prefs.tag_color(tg)
                && !stripes.contains(&c)
            {
                stripes.push(c);
                if stripes.len() >= 3 {
                    break;
                }
            }
        }
        if stripes.len() >= 2 {
            return stripes;
        }
    }
    vec![primary_color & 0x00FF_FFFF]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_tags_uuidv5_and_legacy_json_compat() {
        assert_eq!(parse_hex_rgb("#3b63d6"), Some(0x3B63D6));
        assert_eq!(parse_hex_rgb("f0a"), Some(0xFF00AA));
        assert_eq!(normalize_hex_color("0d9488"), Some("#0D9488".into()));
        assert_eq!(parse_hex_rgb("#12345"), None);
        assert_eq!(parse_hex_rgb("nope"), None);
        assert_eq!(format_hex_rgb(0xFF_0D9488), "#0D9488");

        assert_eq!(
            extract_inline_tags("修复 PR #42 同步 bug #开发 #client1 #开发 ＃文档"),
            vec!["开发", "client1", "文档"]
        );

        let org = Uuid::from_u128(0x1001);
        let id1 = synced_setting_id(org, TIMELINE_COLOR_PREFS_KEY);
        let id2 = synced_setting_id(org, TIMELINE_COLOR_PREFS_KEY);
        let id3 = synced_setting_id(Uuid::from_u128(0x1002), TIMELINE_COLOR_PREFS_KEY);
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);

        let legacy_json = serde_json::json!({
            "priority": "ProjectFirst",
            "tag_colors": { "开发": 0x7C3AED },
            "entry_colors": { "00000000-0000-0000-0000-000000000001": 0xE11D48 },
            "unassigned_color": 0x0284C7
        });
        let parsed: TimelineColorPrefs = serde_json::from_value(legacy_json).expect("legacy json");
        assert_eq!(parsed.priority, TimelineColorPriority::ProjectFirst);
        assert_eq!(parsed.tag_color("开发"), Some(0x7C3AED));
        assert_eq!(parsed.unassigned_color, 0x0284C7);
        assert_eq!(parsed.fixed_color, 0x64748B);
    }

    #[test]
    fn resolve_priority_override_and_stripes() {
        let mut prefs = TimelineColorPrefs::default();
        prefs.set_tag_color(" #评审 ", 0x7C3AED);
        prefs.set_tag_color("同步", 0x0D9488);
        prefs.unassigned_color = 0x0284C7;
        prefs.planned_color = 0xEA580C;
        prefs.fixed_color = 0x4F46E5;
        let tags = vec!["评审".into(), "同步".into()];

        let (c1, s1) = resolve_block_color_source(
            &prefs,
            None,
            TimelineBlockKind::Actual,
            &tags,
            Some(0xE11D48),
        );
        assert_eq!((c1, s1), (0x7C3AED, ColorSource::Tag("评审".into())));
        assert_eq!(
            resolve_block_stripes(&prefs, None, TimelineBlockKind::Actual, &tags, c1),
            vec![0x7C3AED, 0x0D9488]
        );

        prefs.priority = TimelineColorPriority::ProjectFirst;
        let (c2, s2) = resolve_block_color_source(
            &prefs,
            None,
            TimelineBlockKind::Actual,
            &tags,
            Some(0xE11D48),
        );
        assert_eq!((c2, s2), (0xE11D48, ColorSource::Project));
        assert_eq!(
            resolve_block_stripes(&prefs, None, TimelineBlockKind::Actual, &tags, c2),
            vec![0xE11D48]
        );

        prefs.priority = TimelineColorPriority::TagFirst;
        let (c3, s3) = resolve_block_color_source(
            &prefs,
            Some(0x16A34A),
            TimelineBlockKind::Actual,
            &tags,
            Some(0xE11D48),
        );
        assert_eq!((c3, s3), (0x16A34A, ColorSource::EntryOverride));
        assert_eq!(
            resolve_block_stripes(&prefs, Some(0x16A34A), TimelineBlockKind::Actual, &tags, c3),
            vec![0x16A34A]
        );

        assert_eq!(
            resolve_block_color(&prefs, None, TimelineBlockKind::Actual, &[], None),
            0x0284C7
        );
        assert_eq!(
            resolve_block_color(&prefs, None, TimelineBlockKind::Planned, &[], None),
            0xEA580C
        );
        assert_eq!(
            resolve_block_color(&prefs, None, TimelineBlockKind::Fixed, &[], None),
            0x4F46E5
        );
    }

    #[test]
    fn fullwidth_hash_hex_is_accepted() {
        assert_eq!(parse_hex_rgb("＃FF0000"), Some(0xFF0000));
        assert_eq!(parse_hex_rgb("＃0f8"), Some(0x00FF88));
        assert_eq!(normalize_hex_color(" ＃ab12cd "), Some("#AB12CD".into()));
    }
}
