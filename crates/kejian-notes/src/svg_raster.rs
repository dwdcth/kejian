//! 纯 Rust SVG 光栅化引擎（仅在 `kejian-notes/raster` 特性开启时编译，供 CPUI 桌面端消费）。
//!
//! 两个针对 CPUI `Frame::pixels_scaled` 的关键保证：
//! 1. `tiny_skia::Pixmap` 为预乘（premultiplied）RGBA，本模块统一调用 `demultiply()`
//!    转为 Straight（非预乘）RGBA，杜绝深/浅背景下的黑晕抗锯齿边缘。
//! 2. 按 `dpr = frame.scale()` 1:1 物理像素光栅化，规避 `rgba_scaled` 最近邻采样造成的细线/文字锯齿。

use std::sync::OnceLock;

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{
    fontdb::Database, FontdbResolver, ImageHrefResolver, Options, Resolvers, Tree,
};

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

/// 将任意自包含 SVG 或 SVGZ（gzip 压缩）字节安全光栅化为 Straight RGBA8 PNG 字节。
///
/// 显式禁用外部文件与网络图片引用解析（仅允许内联 `data:` URI），零 JS 执行。
/// 兼容 HTML5 剪藏中省略 `xmlns` 的 `<svg ...>` 片段。
pub fn rasterize_svg_bytes_to_png(
    data: &[u8],
    max_logical_w: f32,
    max_logical_h: f32,
    dpr: f32,
) -> Result<Vec<u8>, String> {
    let opt = Options {
        dpi: 96.0,
        font_family: "sans-serif".to_string(),
        ..Options::default()
    };
    let resolvers = Resolvers {
        font: font_resolver(),
        image_href: ImageHrefResolver {
            resolve_data: ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _, _| None),
        },
        ..Resolvers::default()
    };
    let tree = if data.starts_with(&[0x1f, 0x8b]) {
        Tree::from_data(data, &opt, &resolvers).map_err(|e| format!("SVGZ 解析失败：{e}"))?
    } else {
        let text = std::str::from_utf8(data).map_err(|e| format!("SVG 非 UTF-8：{e}"))?;
        let patched = ensure_svg_xmlns(text);
        Tree::from_str(&patched, &opt, &resolvers).map_err(|e| format!("SVG 解析失败：{e}"))?
    };

    render_tree_to_png(&tree, max_logical_w, max_logical_h, dpr)
}

fn ensure_svg_xmlns(svg: &str) -> std::borrow::Cow<'_, str> {
    let lower = svg.to_ascii_lowercase();
    let Some(start) = lower.find("<svg") else {
        return std::borrow::Cow::Borrowed(svg);
    };
    let after = start + 4;
    if after >= svg.len() {
        return std::borrow::Cow::Borrowed(svg);
    }
    let next_ch = svg[after..].chars().next();
    if !matches!(next_ch, Some(' ' | '\t' | '\n' | '\r' | '>' | '/')) {
        return std::borrow::Cow::Borrowed(svg);
    }
    let Some(rel_end) = svg[start..].find('>') else {
        return std::borrow::Cow::Borrowed(svg);
    };
    let open_tag = &lower[start..start + rel_end];
    if open_tag.contains("xmlns=") || open_tag.contains("xmlns ") {
        return std::borrow::Cow::Borrowed(svg);
    }
    let mut out = String::with_capacity(svg.len() + 36);
    out.push_str(&svg[..after]);
    out.push_str(r#" xmlns="http://www.w3.org/2000/svg""#);
    out.push_str(&svg[after..]);
    std::borrow::Cow::Owned(out)
}

fn render_tree_to_png(
    tree: &Tree,
    max_logical_w: f32,
    max_logical_h: f32,
    dpr: f32,
) -> Result<Vec<u8>, String> {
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
    resvg::render(tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());
    pixmap
        .encode_png()
        .map_err(|e| format!("PNG 编码失败：{e}"))
}

/// 将任意自包含 SVG 安全光栅化为 Straight RGBA8 PNG 字节。
///
/// 显式禁用外部文件与网络图片引用解析（仅允许内联 `data:` URI），零 JS 执行。
pub fn rasterize_svg_to_png(
    svg: &str,
    max_logical_w: f32,
    max_logical_h: f32,
    dpr: f32,
) -> Result<Vec<u8>, String> {
    rasterize_svg_bytes_to_png(svg.as_bytes(), max_logical_w, max_logical_h, dpr)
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

    #[test]
    fn rasterizes_plain_and_external_ref_svg_to_png_safely() {
        let plain = r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#2563eb"/></svg>"##;
        let png = rasterize_svg_to_png(plain, 256.0, 256.0, 1.0).expect("plain svg png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let ext = r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><image href="file:///etc/passwd" width="32" height="32"/><rect width="8" height="8" fill="#000"/></svg>"##;
        let ext_png = rasterize_svg_to_png(ext, 256.0, 256.0, 1.0).expect("ext ref svg png");
        assert!(ext_png.starts_with(b"\x89PNG\r\n\x1a\n"));

        // 无 xmlns 的 HTML5 内联 SVG
        let no_xmlns = r##"<svg width="24" height="24"><rect width="24" height="24" fill="#10b981"/></svg>"##;
        let no_xmlns_png =
            rasterize_svg_bytes_to_png(no_xmlns.as_bytes(), 256.0, 256.0, 1.0)
                .expect("xmlns-less svg png");
        assert!(no_xmlns_png.starts_with(b"\x89PNG\r\n\x1a\n"));

        // 合法 gzip 压缩的 SVGZ（\x1f\x8b）
        const GZIP_SVG: &[u8] = &[
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0x75, 0x8c,
            0x49, 0x0e, 0x80, 0x20, 0x10, 0xc0, 0xbe, 0x42, 0xc6, 0xbb, 0x43, 0x70,
            0x39, 0x18, 0xe0, 0x31, 0x2a, 0x02, 0x09, 0x2e, 0x81, 0x89, 0xe3, 0xf3,
            0x5d, 0xee, 0xde, 0x9a, 0xb4, 0xa9, 0x2e, 0xa7, 0x17, 0xd7, 0x9a, 0xb6,
            0x62, 0x20, 0x10, 0x1d, 0x03, 0x22, 0x33, 0xd7, 0xdc, 0xd4, 0x7b, 0xf6,
            0xa8, 0xa4, 0x94, 0xf8, 0x14, 0x20, 0x38, 0xce, 0x14, 0x0c, 0xa8, 0x16,
            0x44, 0x70, 0xd1, 0x07, 0xfa, 0xd8, 0xea, 0xec, 0x26, 0xfa, 0x91, 0x62,
            0x89, 0x29, 0x19, 0xa8, 0x54, 0xd7, 0x37, 0x6e, 0x04, 0xb4, 0xfa, 0x5d,
            0xd9, 0x1b, 0x81, 0x84, 0xc8, 0xe2, 0x72, 0x00, 0x00, 0x00,
        ];
        let svgz_png =
            rasterize_svg_bytes_to_png(GZIP_SVG, 256.0, 256.0, 1.0).expect("svgz png");
        assert!(svgz_png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
