//! The icons, drawn in code: a shipping box (a job in a container).

use std::{fs::File, io::BufWriter, path::Path};

/// An RGBA picture; shapes take coordinates as fractions of its side.
struct Canvas {
    size: u32,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(size: u32) -> Self {
        Canvas {
            size,
            rgba: vec![0; (size * size * 4) as usize],
        }
    }

    /// Paints every pixel whose center the closure accepts (x, y in 0..1).
    fn paint(&mut self, color: [u8; 4], inside: impl Fn(f32, f32) -> bool) {
        let n = self.size as f32;
        for y in 0..self.size {
            for x in 0..self.size {
                if inside((x as f32 + 0.5) / n, (y as f32 + 0.5) / n) {
                    let i = ((y * self.size + x) * 4) as usize;
                    self.rgba[i..i + 4].copy_from_slice(&color);
                }
            }
        }
    }

    fn rect(&mut self, color: [u8; 4], x0: f32, y0: f32, x1: f32, y1: f32) {
        self.paint(color, |x, y| x >= x0 && x < x1 && y >= y0 && y < y1);
    }

    /// The box: an outline, the lid line, and the tape down the middle of the lid.
    fn shipping_box(&mut self, color: [u8; 4], x0: f32, y0: f32, side: f32, line: f32) {
        let (x1, y1) = (x0 + side, y0 + side * 0.86);
        let lid = y0 + side * 0.3;
        self.rect(color, x0, y0, x1, y0 + line);
        self.rect(color, x0, y1 - line, x1, y1);
        self.rect(color, x0, y0, x0 + line, y1);
        self.rect(color, x1 - line, y0, x1, y1);
        self.rect(color, x0, lid, x1, lid + line);
        let mid = x0 + side / 2.0;
        self.rect(color, mid - line / 2.0, y0, mid + line / 2.0, lid);
    }
}

/// The menu bar icon: black on transparent, shown as a template image.
pub fn tray() -> tray_icon::Icon {
    let mut c = Canvas::new(36);
    c.shipping_box([0, 0, 0, 255], 0.14, 0.2, 0.72, 0.09);
    tray_icon::Icon::from_rgba(c.rgba, c.size, c.size).expect("tray icon")
}

/// The app icon at `size`: a white box on a blue rounded square.
fn app(size: u32) -> Canvas {
    let mut c = Canvas::new(size);
    let (top, bottom) = ([0x3b, 0x82, 0xf6], [0x1e, 0x3a, 0x8a]);
    let (m, r) = (0.1, 0.18); // margin and corner radius
    let n = size as f32;
    for y in 0..size {
        let t = y as f32 / n;
        let mix = |i: usize| (top[i] as f32 + (bottom[i] as f32 - top[i] as f32) * t) as u8;
        let color = [mix(0), mix(1), mix(2), 255];
        for x in 0..size {
            let (px, py) = ((x as f32 + 0.5) / n, (y as f32 + 0.5) / n);
            let dx = (m + r - px).max(px - (1.0 - m - r)).max(0.0);
            let dy = (m + r - py).max(py - (1.0 - m - r)).max(0.0);
            let inside =
                px >= m && px <= 1.0 - m && py >= m && py <= 1.0 - m && dx * dx + dy * dy <= r * r;
            if inside {
                let i = ((y * size + x) * 4) as usize;
                c.rgba[i..i + 4].copy_from_slice(&color);
            }
        }
    }
    c.shipping_box([255, 255, 255, 255], 0.27, 0.3, 0.46, 0.045);
    c
}

/// Writes the PNGs of a macOS iconset (`iconutil -c icns` makes the .icns).
pub fn write_app_icons(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for base in [16, 32, 128, 256, 512] {
        for (scale, suffix) in [(1, ""), (2, "@2x")] {
            let c = app(base * scale);
            let file = File::create(dir.join(format!("icon_{base}x{base}{suffix}.png")))?;
            let mut enc = png::Encoder::new(BufWriter::new(file), c.size, c.size);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()?.write_image_data(&c.rgba)?;
        }
    }
    Ok(())
}
