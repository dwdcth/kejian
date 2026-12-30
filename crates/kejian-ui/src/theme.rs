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

/// 纯 CPU Canvas 矢量品牌图标（方案四：青花素瓷 · 钴蓝双环日晷竹简 + 朱砂点睛）。
pub fn brand_logo(ui: &mut Ui<'_>, size: f32) {
    ui.canvas(Sizing::Fixed(size), Sizing::Fixed(size))
        .paint(|p| {
            let (w, h) = p.size();
            let porcelain = Color::hex(0xF8FAFD);
            let rim = Color::hex(0xB8C9E8);
            let cobalt = Color::hex(0x2449B8);
            let cobalt_soft = Color::hex(0x2449B8).alpha(0.38);
            let cinnabar = Color::hex(0xD63B2C);

            // 甜白素瓷圆角方底 + 浅青花描边
            p.rounded(Rect::new(0.0, 0.0, w, h), w * 0.25, rim);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(1.0), (h - 2.0).max(1.0)),
                w * 0.22,
                porcelain,
            );

            let cx = w * 0.5;
            let cy = h * 0.5;
            let r_out = w * 0.30;
            let r_in = w * 0.23;
            p.circle((cx, cy), r_out, (w * 0.068).max(1.4), cobalt);
            p.circle((cx, cy), r_in, (w * 0.022).max(0.8), cobalt_soft);

            // 四正一刻短刻线
            let tick_w = (w * 0.038).max(1.0);
            p.line((cx, cy - r_out), (cx, cy - r_out + w * 0.08), tick_w, cobalt);
            p.line((cx, cy + r_out), (cx, cy + r_out - w * 0.08), tick_w, cobalt);
            p.line((cx - r_out, cy), (cx - r_out + w * 0.08, cy), tick_w, cobalt);
            p.line((cx + r_out, cy), (cx + r_out - w * 0.08, cy), tick_w, cobalt);

            // 中央三枚竖向竹简
            let bw = (w * 0.068).max(1.6);
            p.rounded(Rect::new(cx - w * 0.135, cy - h * 0.10, bw, h * 0.21), bw * 0.4, cobalt);
            p.rounded(Rect::new(cx - bw * 0.5, cy - h * 0.13, bw, h * 0.26), bw * 0.4, cobalt);
            p.rounded(Rect::new(cx + w * 0.135 - bw, cy - h * 0.10, bw, h * 0.21), bw * 0.4, cobalt);

            // 右上角朱砂点睛圆点（带素瓷留白环）
            let dx = cx + r_out * 0.72;
            let dy = cy - r_out * 0.72;
            let halo = w * 0.115;
            let dot = w * 0.078;
            p.rounded(Rect::new(dx - halo, dy - halo, halo * 2.0, halo * 2.0), halo, porcelain);
            p.rounded(Rect::new(dx - dot, dy - dot, dot * 2.0, dot * 2.0), dot, cinnabar);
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
pub fn risk_tone(risk: kejian_core::RiskLevel) -> (Tone, &'static str) {
    match risk {
        kejian_core::RiskLevel::Read => (Tone::Success, "只读"),
        kejian_core::RiskLevel::WriteLow => (Tone::Warning, "低风险写入"),
        kejian_core::RiskLevel::WriteHigh => (Tone::Danger, "高风险写入"),
    }
}

/// 时间块精选色板单项（浅/深双主题均衡可读）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorSwatch {
    pub name: &'static str,
    pub rgb: u32,
}

/// 12 色精选时间块调色板。
pub const TIMELINE_COLOR_PALETTE: &[ColorSwatch] = &[
    ColorSwatch { name: "经典蓝", rgb: 0x3B63D6 },
    ColorSwatch { name: "天空蓝", rgb: 0x0284C7 },
    ColorSwatch { name: "翡翠青", rgb: 0x0D9488 },
    ColorSwatch { name: "森林绿", rgb: 0x16A34A },
    ColorSwatch { name: "青柠绿", rgb: 0x65A30D },
    ColorSwatch { name: "琥珀黄", rgb: 0xD97706 },
    ColorSwatch { name: "活力橙", rgb: 0xEA580C },
    ColorSwatch { name: "珊瑚红", rgb: 0xE11D48 },
    ColorSwatch { name: "玫瑰粉", rgb: 0xDB2777 },
    ColorSwatch { name: "星云紫", rgb: 0x7C3AED },
    ColorSwatch { name: "靛蓝紫", rgb: 0x4F46E5 },
    ColorSwatch { name: "石板灰", rgb: 0x64748B },
];

pub use kejian_core::timeline_colors::{format_hex_rgb, parse_hex_rgb};

fn rgb_luma(rgb: u32) -> f32 {
    let r = ((rgb >> 16) & 0xFF) as f32;
    let g = ((rgb >> 8) & 0xFF) as f32;
    let b = (rgb & 0xFF) as f32;
    0.299 * r + 0.587 * g + 0.114 * b
}

fn blend_rgb(a: u32, b: u32, t: f32) -> u32 {
    let k = t.clamp(0.0, 1.0);
    let mix = |ca: u32, cb: u32| -> u32 {
        (ca as f32 * (1.0 - k) + cb as f32 * k).round().clamp(0.0, 255.0) as u32
    };
    let r = mix((a >> 16) & 0xFF, (b >> 16) & 0xFF);
    let g = mix((a >> 8) & 0xFF, (b >> 8) & 0xFF);
    let bl = mix(a & 0xFF, b & 0xFF);
    (r << 16) | (g << 8) | bl
}

/// 基于 BT.601 亮度自动选择前景对比色（浅底深字，深底白字）。
pub fn contrast_text_on(rgb: u32) -> Color {
    if rgb_luma(rgb) > 175.0 {
        Color::hex(0x141A26)
    } else {
        Color::hex(0xFFFFFF)
    }
}

/// 调整标签色在深/浅底卡片上的文字可读性。
pub fn legible_tag_color(rgb: u32, dark: bool) -> Color {
    let luma = rgb_luma(rgb);
    let adj = if dark && luma < 110.0 {
        blend_rgb(rgb, 0xFFFFFF, 0.42)
    } else if !dark && luma > 170.0 {
        blend_rgb(rgb, 0x141A26, 0.35)
    } else {
        rgb & 0x00FF_FFFF
    };
    Color::hex(adj)
}
