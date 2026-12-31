//! 纯 Rust SVG 光栅化引擎（仅在 `kejian-notes/raster` 特性开启时编译，供 CPUI 桌面端消费）。
//!
//! 两个针对 CPUI `Frame::pixels_scaled` 的关键保证：
//! 1. `tiny_skia::Pixmap` 为预乘（premultiplied）RGBA，本模块统一调用 `demultiply()`
//!    转为 Straight（非预乘）RGBA，杜绝深/浅背景下的黑晕抗锯齿边缘。
//! 2. 按 `dpr = frame.scale()` 1:1 物理像素光栅化，规避 `rgba_scaled` 最近邻采样造成的细线/文字锯齿。

use std::sync::OnceLock;

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{fontdb::Database, FontdbResolver, Options, Resolvers, Tree};

use crate::math_render::render_latex_svg;

/// 单张光栅化位图允许的最大物理像素边长（防内存爆炸）。
pub const MAX_RASTER_DIM: u32 = 4096;

/// 直传 `cpui::Frame::pixels_scaled` 的非预乘 RGBA 位图。
#[derive(Debug, Clone)]
pub struct RasterizedBitmap {
    pub width: u32,
    pub height: u32,
    pub logical_w: f32,
    pub logical_h: f32,
    /// Straight（非预乘）RGBA8 字节序列，长度恒等于 `width * height * 4`。
    pub rgba: Vec<u8>,
}

/// 数学公式光栅化结果，附带从位图顶部到数学基线的精确逻辑偏移。
#[derive(Debug, Clone)]
pub struct RasterizedMathBitmap {
    pub bitmap: RasterizedBitmap,
    pub baseline_logical_y: f32,
}

static FONT_RESOLVER: OnceLock<FontdbResolver> = OnceLock::new();

fn font_resolver() -> &'static FontdbResolver {
    FONT_RESOLVER.get_or_init(|| {
        FontdbResolver::new(|| {
            let mut db = Database::new();
            db.load_system_fonts();
            const SANS_PREFS: &[&str] = &[
                "PingFang SC",
                "Hiragino Sans GB",
                "Noto Sans CJK SC",
                "Source Han Sans SC",
                "WenQuanYi Micro Hei",
                "Microsoft YaHei",
                "STHeiti",
                "DejaVu Sans",
                "Liberation Sans",
            ];
            if let Some(fam) = SANS_PREFS.iter().find(|name| {
                db.faces().any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)))
            }) {
                db.set_sans_serif_family(*fam);
            }
            const SERIF_PREFS: &[&str] = &[
                "Songti SC",
                "Noto Serif CJK SC",
                "Source Han Serif SC",
                "SimSun",
                "Times New Roman",
                "DejaVu Serif",
            ];
            if let Some(fam) = SERIF_PREFS.iter().find(|name| {
                db.faces().any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)))
            }) {
                db.set_serif_family(*fam);
            }
            const MONO_PREFS: &[&str] = &[
                "SF Mono",
                "JetBrains Mono",
                "Menlo",
                "PingFang SC",
                "Noto Sans Mono CJK SC",
                "Consolas",
                "DejaVu Sans Mono",
            ];
            if let Some(fam) = MONO_PREFS.iter().find(|name| {
                db.faces().any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)))
            }) {
                db.set_monospace_family(*fam);
            }
            db
        })
    })
}

/// 在后台启动线程预热 `usvg` 与 `charts-rs` 系统字体库，消除首帧 UI 线程磁盘扫描卡顿。
pub fn warm_up_fonts() {
    let _ = font_resolver();
    let _ = crate::diagram_render::ensure_charts_cjk_font();
}

/// 将任意自包含 SVG 光栅化为 Straight RGBA8 位图。
///
/// - 保持宽高比缩放到不超过 `(max_logical_w, max_logical_h)`，默认不无谓放大。
/// - `dpr` 被钳制在 `1.0..=3.0`，按物理像素 1:1 光栅化。
pub fn rasterize_svg_to_rgba(
    svg: &str,
    max_logical_w: f32,
    max_logical_h: f32,
    dpr: f32,
) -> Result<RasterizedBitmap, String> {
    let opt = Options {
        dpi: 96.0,
        font_family: "sans-serif".to_string(),
        ..Options::default()
    };
    let resolvers = Resolvers {
        font: font_resolver(),
        ..Resolvers::default()
    };
    let tree = Tree::from_str(svg, &opt, &resolvers)
        .map_err(|e| format!("SVG 解析失败：{e}"))?;

    let sz = tree.size();
    let src_w = sz.width().max(1.0);
    let src_h = sz.height().max(1.0);
    let max_w = max_logical_w.max(16.0);
    let max_h = max_logical_h.max(16.0);

    let fit = (max_w / src_w).min(max_h / src_h).min(1.0);
    let logical_w = (src_w * fit).max(1.0);
    let logical_h = (src_h * fit).max(1.0);

    let safe_dpr = if dpr.is_finite() { dpr.clamp(1.0, 3.0) } else { 1.0 };
    let mut phys_w = (logical_w * safe_dpr).round().max(1.0) as u32;
    let mut phys_h = (logical_h * safe_dpr).round().max(1.0) as u32;
    if phys_w > MAX_RASTER_DIM || phys_h > MAX_RASTER_DIM {
        let clamp_scale = (MAX_RASTER_DIM as f32 / phys_w as f32)
            .min(MAX_RASTER_DIM as f32 / phys_h as f32);
        phys_w = ((phys_w as f32 * clamp_scale).floor() as u32).max(1);
        phys_h = ((phys_h as f32 * clamp_scale).floor() as u32).max(1);
    }

    let mut pixmap = Pixmap::new(phys_w, phys_h)
        .ok_or_else(|| format!("无法分配位图缓冲区 {phys_w}×{phys_h}"))?;
    let sx = phys_w as f32 / src_w;
    let sy = phys_h as f32 / src_h;
    resvg::render(&tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());

    // 关键：tiny_skia 输出预乘 RGBA，必须 demultiply() 转为 Straight RGBA 喂给 CPUI
    let mut rgba = Vec::with_capacity(pixmap.pixels().len() * 4);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.push(c.red());
        rgba.push(c.green());
        rgba.push(c.blue());
        rgba.push(c.alpha());
    }

    Ok(RasterizedBitmap {
        width: phys_w,
        height: phys_h,
        logical_w,
        logical_h,
        rgba,
    })
}

/// 将 LaTeX 数学公式排版并光栅化为带精确基线偏移的非预乘 RGBA 位图。
pub fn rasterize_math_to_rgba(
    src: &str,
    display: bool,
    font_size_px: f32,
    fg_rgb: [u8; 3],
    max_logical_w: f32,
    dpr: f32,
) -> Result<RasterizedMathBitmap, String> {
    // 1 CSS px = 0.75 pt (96 DPI)
    let pt = (font_size_px * 0.75).clamp(8.0, 48.0);
    let rendered = render_latex_svg(src, display, pt, fg_rgb)?;
    let max_h = if display { 420.0 } else { 180.0 };
    let bitmap = rasterize_svg_to_rgba(&rendered.svg, max_logical_w, max_h, dpr)?;
    let baseline_ratio = (rendered.baseline_pt / rendered.height_pt.max(0.01)).clamp(0.0, 1.0);
    let baseline_logical_y = baseline_ratio * bitmap.logical_h;
    Ok(RasterizedMathBitmap {
        bitmap,
        baseline_logical_y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagram_render::{render_diagram_svg, DiagramKind};

    #[test]
    fn rasterizes_math_and_diagrams_to_straight_rgba() {
        let math = rasterize_math_to_rgba(r"\frac{a+b}{2}", false, 15.0, [24, 24, 27], 360.0, 2.0)
            .expect("math raster");
        assert!(math.bitmap.width > 0 && math.bitmap.height > 0);
        assert_eq!(
            math.bitmap.rgba.len(),
            (math.bitmap.width * math.bitmap.height * 4) as usize
        );
        assert!(math.baseline_logical_y > 0.0 && math.baseline_logical_y <= math.bitmap.logical_h);

        let mm = render_diagram_svg(
            DiagramKind::Mermaid,
            "flowchart LR\n  A[中文开始] --> B[结束]",
            false,
            640.0,
        )
        .expect("mermaid");
        let bmp = rasterize_svg_to_rgba(&mm.svg, 640.0, 480.0, 2.0).expect("mermaid raster");
        assert!(bmp.width > 100 && bmp.height > 40);
        assert_eq!(bmp.rgba.len(), (bmp.width * bmp.height * 4) as usize);

        let abc = render_diagram_svg(
            DiagramKind::AbcStaff,
            "X:1\nT:Test\nM:4/4\nL:1/4\nK:C\nC D E F | G A B c |",
            false,
            640.0,
        )
        .expect("abc");
        let abmp = rasterize_svg_to_rgba(&abc.svg, 640.0, 480.0, 2.0).expect("abc raster");
        assert!(abmp.width > 100 && abmp.height > 40);
    }
}
