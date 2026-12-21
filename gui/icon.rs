//! The application icon, drawn in code so no image file or image-decoding crate is needed:
//! a white arrow dropping into a tray, on a rounded square that fades from teal to indigo.
//!
//! Every shape is a signed distance function; the distance to the edge becomes the pixel's
//! coverage, which gives smooth (anti-aliased) edges at any size.

/// Distance to a box with rounded corners (negative inside).
fn rounded_box(px: f32, py: f32, cx: f32, cy: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = (px - cx).abs() - (half_w - radius);
    let qy = (py - cy).abs() - (half_h - radius);
    let outside = (qx.max(0.0)).hypot(qy.max(0.0));
    outside + qx.max(qy).min(0.0) - radius
}

/// Distance to a triangle (negative inside).
fn triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    // distance to a segment
    fn segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
        let (pax, pay) = (p.0 - a.0, p.1 - a.1);
        let (bax, bay) = (b.0 - a.0, b.1 - a.1);
        let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
        (pax - bax * h).hypot(pay - bay * h)
    }
    // sign: inside when the point is on the same side of all three edges
    fn side(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
        (p.0 - b.0) * (a.1 - b.1) - (a.0 - b.0) * (p.1 - b.1)
    }
    let (d1, d2, d3) = (side(p, a, b), side(p, b, c), side(p, c, a));
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    let inside = !(has_neg && has_pos);
    let d = segment(p, a, b).min(segment(p, b, c)).min(segment(p, c, a));
    if inside {
        -d
    } else {
        d
    }
}

/// How much of a pixel (of width `pixel`) lies inside a shape, from its signed distance.
fn coverage(distance: f32, pixel: f32) -> f32 {
    (0.5 - distance / pixel).clamp(0.0, 1.0)
}

/// The icon as `size` x `size` RGBA bytes (not premultiplied).
pub fn rgba(size: u32) -> Vec<u8> {
    let pixel = 1.0 / size as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = ((x as f32 + 0.5) * pixel, (y as f32 + 0.5) * pixel);

            // background: rounded square, teal at the top, indigo at the bottom
            let plate = coverage(rounded_box(p.0, p.1, 0.5, 0.5, 0.47, 0.47, 0.22), pixel);
            let t = p.1;
            let top = (0.10_f32, 0.62_f32, 0.58_f32);
            let bottom = (0.20_f32, 0.24_f32, 0.62_f32);
            let mix = |a: f32, b: f32| a + (b - a) * t;
            let (mut r, mut g, mut b) = (
                mix(top.0, bottom.0),
                mix(top.1, bottom.1),
                mix(top.2, bottom.2),
            );

            // arrow: shaft and head
            let shaft = rounded_box(p.0, p.1, 0.5, 0.35, 0.065, 0.17, 0.02);
            let head = triangle(p, (0.27, 0.46), (0.73, 0.46), (0.5, 0.67));
            // tray: a flat bottom with two short walls
            let floor = rounded_box(p.0, p.1, 0.5, 0.785, 0.25, 0.025, 0.024);
            let left = rounded_box(p.0, p.1, 0.265, 0.715, 0.035, 0.095, 0.03);
            let right = rounded_box(p.0, p.1, 0.735, 0.715, 0.035, 0.095, 0.03);
            let glyph = shaft.min(head).min(floor).min(left).min(right);
            let white = coverage(glyph, pixel);

            r += (1.0 - r) * white;
            g += (1.0 - g) * white;
            b += (1.0 - b) * white;
            out.extend_from_slice(&[
                (r * 255.0).round() as u8,
                (g * 255.0).round() as u8,
                (b * 255.0).round() as u8,
                (plate * 255.0).round() as u8,
            ]);
        }
    }
    out
}

/// The icon in the form the window system wants.
pub fn icon_data() -> eframe::egui::IconData {
    const SIZE: u32 = 256;
    eframe::egui::IconData {
        rgba: rgba(SIZE),
        width: SIZE,
        height: SIZE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(data: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [data[i], data[i + 1], data[i + 2], data[i + 3]]
    }

    #[test]
    fn has_the_right_size() {
        assert_eq!(rgba(64).len(), 64 * 64 * 4);
    }

    #[test]
    fn corners_are_transparent_and_the_plate_is_opaque() {
        let n = 128;
        let data = rgba(n);
        assert_eq!(pixel(&data, n, 0, 0)[3], 0);
        assert_eq!(pixel(&data, n, n - 1, n - 1)[3], 0);
        assert_eq!(pixel(&data, n, 14, n / 2)[3], 255);
    }

    #[test]
    fn the_arrow_is_white_and_the_plate_around_it_is_not() {
        let n = 128;
        let data = rgba(n);
        // middle of the arrow shaft
        let shaft = pixel(&data, n, n / 2, (0.30 * n as f32) as u32);
        assert!(
            shaft[0] > 240 && shaft[1] > 240 && shaft[2] > 240,
            "{shaft:?}"
        );
        // plate next to the shaft
        let plate = pixel(&data, n, (0.30 * n as f32) as u32, (0.30 * n as f32) as u32);
        assert!(plate[0] < 120, "{plate:?}");
        // the tray floor
        let floor = pixel(&data, n, n / 2, (0.785 * n as f32) as u32);
        assert!(floor[0] > 240, "{floor:?}");
    }

    /// `ICON_DUMP=/tmp/icon.rgba cargo test --features gui --bin mydownloader-gui dump`
    /// writes the raw pixels (512x512, or `ICON_SIZE`) so the icon can be looked at or
    /// exported (`packaging/make_icons.py` turns a 1024x1024 dump into the PNG, ICO and ICNS files).
    #[test]
    fn dump() {
        if let Ok(path) = std::env::var("ICON_DUMP") {
            let size = std::env::var("ICON_SIZE")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(512);
            std::fs::write(path, rgba(size)).unwrap();
        }
    }
}
