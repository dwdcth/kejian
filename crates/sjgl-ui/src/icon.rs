//! 纯内存生成 32×32 RGBA 窗口与托盘图标（零外部 PNG 资产读取失败风险）。

use cpui::Bitmap;

/// 生成指定主题强调色的圆角方徽章时钟图标（tight cutout，无阴影无多余留白）。
pub fn build_app_icon(seed_rgb: u32) -> Bitmap {
    let size: u32 = 32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let ar = ((seed_rgb >> 16) & 0xff) as f32;
    let ag = ((seed_rgb >> 8) & 0xff) as f32;
    let ab = (seed_rgb & 0xff) as f32;

    let half = (size as f32) * 0.5;
    for y in 0..size {
        for x in 0..size {
            let fx = (x as f32 + 0.5 - half) / (half - 1.0);
            let fy = (y as f32 + 0.5 - half) / (half - 1.0);
            // 超椭圆 squircle 边界（|x|^4.2 + |y|^4.2 <= 1）
            let d = fx.abs().powf(4.2) + fy.abs().powf(4.2);
            if d > 1.08 {
                continue;
            }
            let edge_alpha = if d <= 0.92 {
                1.0
            } else {
                (1.08 - d) / 0.16
            };

            // 白色时钟圆环与两根指针 + 右上角同步圆点
            let dist = (fx * fx + fy * fy).sqrt();
            let ring = (dist - 0.52).abs() < 0.095;
            let hour_hand = fx.abs() < 0.075 && (-0.36..=0.05).contains(&fy);
            let min_hand = fy.abs() < 0.075 && (-0.04..=0.34).contains(&fx);
            let dot = ((fx - 0.42).powi(2) + (fy + 0.42).powi(2)).sqrt() < 0.14;
            let fg = if ring || hour_hand || min_hand || dot {
                1.0
            } else {
                0.0
            };

            let r = (ar * (1.0 - fg) + 255.0 * fg).round().clamp(0.0, 255.0) as u8;
            let g = (ag * (1.0 - fg) + 255.0 * fg).round().clamp(0.0, 255.0) as u8;
            let b = (ab * (1.0 - fg) + 255.0 * fg).round().clamp(0.0, 255.0) as u8;
            let a = (edge_alpha * 255.0).round().clamp(0.0, 255.0) as u8;

            let idx = ((y * size + x) * 4) as usize;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = a;
        }
    }

    Bitmap::from_rgba(size, size, rgba).expect("32x32 RGBA bitmap")
}

pub fn window_bitmap(seed_rgb: u32) -> Bitmap {
    build_app_icon(seed_rgb)
}

pub fn tray_bitmap(seed_rgb: u32) -> Bitmap {
    build_app_icon(seed_rgb)
}
