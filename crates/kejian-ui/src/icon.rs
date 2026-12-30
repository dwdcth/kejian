//! 刻简 (Kejian) 窗口与托盘图标（方案四：青花素瓷 · 朱砂点睛）。
//!
//! 直接静态嵌入 `assets/appicon-tray-64.png`（64×64 tight cutout 8-bit RGBA，无阴影留白），
//! 零外部路径读取失败风险；托盘输出 36×36（适配 macOS 18pt@2x 与 Linux/Windows 小图标）。

use cpui::Bitmap;

const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/appicon-tray-64.png");

fn decode_icon(target_size: u32) -> Bitmap {
    let img = image::load_from_memory(TRAY_ICON_PNG).expect("valid embedded Kejian icon PNG");
    let resized = if img.width() == target_size && img.height() == target_size {
        img.to_rgba8()
    } else {
        img.resize_exact(
            target_size,
            target_size,
            image::imageops::FilterType::Lanczos3,
        )
        .to_rgba8()
    };
    Bitmap::from_rgba(resized.width(), resized.height(), resized.into_raw())
        .expect("valid RGBA icon bitmap")
}

pub fn window_bitmap(_seed_rgb: u32) -> Bitmap {
    decode_icon(64)
}

pub fn tray_bitmap(_seed_rgb: u32) -> Bitmap {
    decode_icon(36)
}
