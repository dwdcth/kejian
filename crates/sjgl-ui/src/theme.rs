//! Design System：三层表面对比度（浅/深双主题）、5 套精选强调色预设、
//! 通用复合组件（`card_style`、`stat_card`、`empty_state`、`brand_logo`）与格式化工具。

use cpui::{Align, Color, IconName, Rect, Sizing, Style, Theme, Tone, Ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccentPreset {
    pub name: &'static str,
    pub seed: u32,
}

/// 5 套精选强调色种子（SPEC / 设计规范）。
pub const ACCENT_PRESETS: &[AccentPreset] = &[
    AccentPreset {
        name: "经典蓝",
        seed: 0x3B63D6,
    },
    AccentPreset {
        name: "翡翠绿",
        seed: 0x0D9488,
    },
    AccentPreset {
        name: "星云紫",
        seed: 0x7C3AED,
    },
    AccentPreset {
        name: "珊瑚红",
        seed: 0xE11D48,
    },
    AccentPreset {
        name: "琥珀橙",
        seed: 0xD97706,
    },
];

/// 构建三层表面对比度的明/暗主题（可选紧凑密度）。
pub fn build_theme(dark: bool, seed_rgb: u32, compact: bool) -> Theme {
    let accent = Color::hex(seed_rgb);
    let mut base = if dark {
        Theme {
            background: Color::hex(0x0E1117),
            surface: Color::hex(0x161B24),
            muted: Color::hex(0x1E2532),
            border: Color::hex(0x283142),
            border_strong: Color::hex(0x3B475E),
            foreground: Color::hex(0xE8ECF4),
            muted_foreground: Color::hex(0x94A3B8),
            success: Color::hex(0x22C55E),
            warning: Color::hex(0xF59E0B),
            danger: Color::hex(0xEF4444),
            radius_sm: 6.0,
            radius: 9.0,
            radius_lg: 13.0,
            control_height_sm: 28.0,
            control_height: 34.0,
            control_height_lg: 40.0,
            row_height: 36.0,
            ..Theme::dark().with_accent(accent)
        }
    } else {
        Theme {
            background: Color::hex(0xF4F6FB),
            surface: Color::hex(0xFFFFFF),
            muted: Color::hex(0xECEFF6),
            border: Color::hex(0xDCE1EC),
            border_strong: Color::hex(0xC2CBDC),
            foreground: Color::hex(0x141A26),
            muted_foreground: Color::hex(0x5B667A),
            success: Color::hex(0x16A34A),
            warning: Color::hex(0xD97706),
            danger: Color::hex(0xDC2626),
            radius_sm: 6.0,
            radius: 9.0,
            radius_lg: 13.0,
            control_height_sm: 28.0,
            control_height: 34.0,
            control_height_lg: 40.0,
            row_height: 36.0,
            ..Theme::light().with_accent(accent)
        }
    };
    if compact {
        base = base.compact();
    }
    base
}

/// 标准卡片容器样式（统一圆角与 1px 描边）。
pub fn card_style(t: &Theme) -> Style {
    Style::column()
        .w_fill()
        .p(16)
        .gap(10)
        .bg(t.surface)
        .border(1, t.border)
        .rounded(t.radius_lg)
}

/// 紧凑次级卡片样式（右栏/内嵌区块）。
pub fn inner_card_style(t: &Theme) -> Style {
    Style::column()
        .w_fill()
        .p(12)
        .gap(8)
        .bg(t.muted)
        .border(1, t.border)
        .rounded(t.radius)
}

/// 1px 水平分割线。
pub fn divider_h(ui: &mut Ui<'_>, border: Color) {
    ui.container(Style::row().w_fill().h(1).bg(border))
        .children(|_| {});
}

/// 1px 垂直分割线。
pub fn divider_v(ui: &mut Ui<'_>, border: Color) {
    ui.container(Style::column().w(1).h_fill().bg(border))
        .children(|_| {});
}

/// KPI 指标卡（右上方淡色底图标 + 等宽大数值 + 截断副文本）。
pub fn stat_card(ui: &mut Ui<'_>, icon: IconName, label: &str, value: &str, sub: &str, tone: Tone) {
    let t = ui.theme();
    let icon_color = match tone {
        Tone::Accent => t.accent,
        Tone::Success => t.success,
        Tone::Warning => t.warning,
        Tone::Danger => t.danger,
        Tone::Neutral => t.muted_foreground,
    };
    ui.container(
        Style::column()
            .w_fill()
            .p(13)
            .gap(5)
            .bg(t.surface)
            .border(1, t.border)
            .rounded(t.radius_lg),
    )
    .children(|ui| {
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.text(label).text_sm().muted().truncate();
                ui.container(
                    Style::row()
                        .w(26)
                        .h(26)
                        .items_center()
                        .justify_center()
                        .bg(icon_color.alpha(0.12))
                        .rounded(7),
                )
                .children(|ui| {
                    ui.icon(icon).size(14).text_color(icon_color);
                });
            });
        ui.text(value).text_size(19).font_bold().mono();
        if !sub.is_empty() {
            ui.text(sub).text_sm().muted().truncate();
        }
    });
}

/// 统一空状态占位。
pub fn empty_state(ui: &mut Ui<'_>, icon: IconName, title: &str, desc: &str) {
    let t = ui.theme();
    let accent = t.accent;
    ui.container(
        Style::column()
            .w_fill()
            .py(34)
            .px(18)
            .gap(8)
            .items_center()
            .justify_center(),
    )
    .children(|ui| {
        ui.container(
            Style::row()
                .w(48)
                .h(48)
                .items_center()
                .justify_center()
                .bg(accent.alpha(0.10))
                .rounded(999),
        )
        .children(|ui| {
            ui.icon(icon).size(22).text_color(accent);
        });
        ui.text(title).text_size(14).font_semibold();
        ui.text(desc).text_sm().muted().text_align(Align::Center);
    });
}

/// 纯 CPU Canvas 矢量品牌图标（融合时间指针与节点连线，零外部 SVG 依赖）。
pub fn brand_logo(ui: &mut Ui<'_>, size: f32) {
    ui.canvas(Sizing::Fixed(size), Sizing::Fixed(size))
        .paint(|p| {
            let (w, h) = p.size();
            let accent = p.theme().accent;
            let fg = p.theme().accent_foreground;
            p.rounded(Rect::new(0.0, 0.0, w, h), w * 0.27, accent);
            let cx = w * 0.5;
            let cy = h * 0.5;
            let r = w * 0.29;
            p.circle((cx, cy), r, (w * 0.075).max(1.5), fg);
            p.line(
                (cx, cy),
                (cx, cy - r * 0.62),
                (w * 0.08).max(1.6),
                fg,
            );
            p.line(
                (cx, cy),
                (cx + r * 0.54, cy + r * 0.22),
                (w * 0.08).max(1.6),
                fg,
            );
            p.rounded(
                Rect::new(cx + r * 0.62, cy - r * 0.92, w * 0.16, h * 0.16),
                w * 0.08,
                fg,
            );
        });
}

/// 分钟数格式化为 `Xh Ym`。
pub fn fmt_minutes(mins: i32) -> String {
    let m = mins.max(0);
    let h = m / 60;
    let rem = m % 60;
    match (h, rem) {
        (0, r) => format!("{r}m"),
        (h, 0) => format!("{h}h"),
        (h, r) => format!("{h}h {r:02}m"),
    }
}

/// 秒数格式化为 `HH:MM:SS`。
pub fn fmt_hms(secs: i64) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let rem = s % 60;
    format!("{h:02}:{m:02}:{rem:02}")
}

/// 秒数格式化为报表紧凑时长（`X.XXh`）。
pub fn fmt_hours_decimal(secs: i64) -> String {
    format!("{:.2}h", secs.max(0) as f64 / 3600.0)
}

/// 金额（分）格式化。
pub fn fmt_cents(cents: i64, currency: &str) -> String {
    let sym = match currency {
        "CNY" => "¥",
        "EUR" => "€",
        "GBP" => "£",
        _ => "$",
    };
    format!("{sym}{:.2}", cents as f64 / 100.0)
}

/// 工具风险等级徽章色调。
pub fn risk_tone(risk: sjgl_core::RiskLevel) -> (Tone, &'static str) {
    match risk {
        sjgl_core::RiskLevel::Read => (Tone::Success, "只读"),
        sjgl_core::RiskLevel::WriteLow => (Tone::Warning, "低风险写入"),
        sjgl_core::RiskLevel::WriteHigh => (Tone::Danger, "高风险写入"),
    }
}
