//! Notification-area icons, drawn at runtime at the exact pixel size the shell wants.
//!
//! A rounded tile with a transfer curve on it: blue with a bowed gamma curve while SDR is being
//! corrected, gold with a straight line while a native HDR app passes through untouched, grey when
//! paused or idle. A red badge flags a problem (no service, or a settings file that does not load).
//! Supersampled, so it stays crisp at any DPI.

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};
use windows::core::Owned;

use crate::win::size_u32;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Glyph {
    /// At least one display is being corrected.
    Correcting,
    /// Every managed display shows native HDR: correction off.
    Passthrough,
    /// Corrections suspended by the user.
    Paused,
    /// Nothing to manage yet (no HDR display, or waiting for the service).
    Idle,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct IconSpec {
    pub(super) glyph: Glyph,
    pub(super) alert: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Rgba {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

impl Rgba {
    #[allow(clippy::cast_precision_loss)] // 8-bit channels are exact in f32
    const fn hex(rgb: u32, a: f32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
            g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
            b: (rgb & 0xFF) as f32 / 255.0,
            a,
        }
    }

    /// `self` composited over `below` (straight alpha).
    fn over(self, below: Self) -> Self {
        let a = self.a + below.a * (1.0 - self.a);
        if a <= 0.0 {
            return Self { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
        }
        let mix = |top: f32, bottom: f32| (top * self.a + bottom * below.a * (1.0 - self.a)) / a;
        Self { r: mix(self.r, below.r), g: mix(self.g, below.g), b: mix(self.b, below.b), a }
    }

    fn with_alpha(self, coverage: f32) -> Self {
        Self { a: self.a * coverage, ..self }
    }
}

const WHITE: Rgba = Rgba::hex(0xFF_FFFF, 1.0);
const ALERT: Rgba = Rgba::hex(0xE5_3935, 1.0);

/// Subsamples per axis.
const SS: u32 = 4;

/// Renders `spec` at `size`×`size` as top-down rows of straight-alpha BGRA pixels.
#[must_use]
#[allow(clippy::many_single_char_names, clippy::similar_names, clippy::cast_precision_loss)] // geometry
pub(super) fn render(spec: IconSpec, size: u32) -> Vec<u32> {
    let size_f = size as f32;
    let (tile, stroke_alpha, exponent) = match spec.glyph {
        Glyph::Correcting => (Rgba::hex(0x2F_80ED, 1.0), 1.0, 2.2),
        Glyph::Passthrough => (Rgba::hex(0xF2_A900, 1.0), 1.0, 1.0),
        Glyph::Paused => (Rgba::hex(0x80_8080, 1.0), 0.55, 2.2),
        Glyph::Idle => (Rgba::hex(0x80_8080, 1.0), 1.0, 1.0),
    };
    // The curve from black (bottom left) to white (top right), in unit coordinates with y down.
    let curve: Vec<(f32, f32)> = (0..=24)
        .map(|i| {
            let t = i as f32 / 24.0;
            (0.24 + 0.52 * t, 0.76 - 0.52 * t.powf(exponent))
        })
        .collect();
    let stroke_half = 0.055_f32.max(0.75 / size_f);
    let (badge_center, badge_radius, badge_gap) = ((0.79, 0.21), 0.19, 0.07);

    let mut pixels = Vec::with_capacity((size * size) as usize);
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / size_f;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / size_f;
                    let mut c = Rgba { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
                    if in_rounded_square(x, y, 0.03, 0.22) {
                        c = tile;
                    }
                    if polyline_distance(&curve, x, y) <= stroke_half {
                        c = WHITE.with_alpha(stroke_alpha).over(c);
                    }
                    if spec.alert {
                        let d = ((x - badge_center.0).powi(2) + (y - badge_center.1).powi(2)).sqrt();
                        if d <= badge_radius {
                            c = ALERT;
                        } else if d <= badge_radius + badge_gap {
                            c = Rgba { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }; // cut-out ring
                        }
                    }
                    // Accumulate premultiplied so averaging subsamples is correct.
                    acc[0] += c.r * c.a;
                    acc[1] += c.g * c.a;
                    acc[2] += c.b * c.a;
                    acc[3] += c.a;
                }
            }
            let n = (SS * SS) as f32;
            let a = acc[3] / n;
            let unpremultiply = |v: f32| if a > 0.0 { v / n / a } else { 0.0 };
            pixels.push(pack(unpremultiply(acc[0]), unpremultiply(acc[1]), unpremultiply(acc[2]), a));
        }
    }
    pixels
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn pack(r: f32, g: f32, b: f32, a: f32) -> u32 {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (byte(a) << 24) | (byte(r) << 16) | (byte(g) << 8) | byte(b)
}

/// Whether `(x, y)` lies in the square inset by `margin` with corner radius `radius` (unit coordinates).
fn in_rounded_square(x: f32, y: f32, margin: f32, radius: f32) -> bool {
    let half = 0.5 - margin;
    let qx = (x - 0.5).abs() - (half - radius);
    let qy = (y - 0.5).abs() - (half - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside <= radius
}

fn polyline_distance(points: &[(f32, f32)], x: f32, y: f32) -> f32 {
    points.windows(2).map(|seg| segment_distance(seg[0], seg[1], x, y)).fold(f32::INFINITY, f32::min)
}

#[allow(clippy::many_single_char_names)] // geometry
fn segment_distance(a: (f32, f32), b: (f32, f32), x: f32, y: f32) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 { (((x - a.0) * dx + (y - a.1) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
    (x - (a.0 + t * dx)).hypot(y - (a.1 + t * dy))
}

/// Builds an `HICON` from [`render`]. The caller owns it.
pub(super) fn create(spec: IconSpec, size: u32) -> windows::core::Result<Owned<HICON>> {
    let pixels = render(spec, size);
    let edge = i32::try_from(size).unwrap_or(32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_u32::<BITMAPINFOHEADER>(),
            biWidth: edge,
            biHeight: -edge, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `info` describes a 32-bpp top-down DIB; `bits` receives its pixel buffer.
    let color = unsafe { CreateDIBSection(None, &raw const info, DIB_RGB_COLORS, &raw mut bits, None, 0) }?;
    let color = GdiBitmap(color);
    // SAFETY: the DIB section holds exactly size*size u32 pixels at `bits`, which we fill completely.
    unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u32>(), pixels.len()) };
    // An all-zero 1-bpp mask (rows padded to 16 bits): transparency comes from the alpha channel.
    let mask_bits = vec![0u8; size.div_ceil(16) as usize * 2 * size as usize];
    // SAFETY: `mask_bits` holds a full monochrome bitmap of this size; CreateBitmap copies it.
    let mask = GdiBitmap(unsafe { CreateBitmap(edge, edge, 1, 1, Some(mask_bits.as_ptr().cast())) });
    let icon_info =
        ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask.0, hbmColor: color.0 };
    // SAFETY: both bitmaps are valid; CreateIconIndirect copies them.
    let icon = unsafe { CreateIconIndirect(&raw const icon_info) }?;
    // SAFETY: a fresh icon we own.
    Ok(unsafe { Owned::new(icon) })
}

/// A GDI bitmap deleted on drop.
struct GdiBitmap(HBITMAP);

impl Drop for GdiBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: a bitmap we created and no longer use.
            unsafe {
                let _ = DeleteObject(self.0.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(p: u32) -> u32 {
        p >> 24
    }

    #[test]
    fn corners_are_transparent_and_the_tile_is_opaque() {
        for size in [16, 20, 24, 32, 48] {
            let px = render(IconSpec { glyph: Glyph::Correcting, alert: false }, size);
            assert_eq!(px.len(), (size * size) as usize);
            assert_eq!(alpha(px[0]), 0, "top-left corner at {size}");
            let mid_left = px[(size / 2 * size + size / 8) as usize];
            assert_eq!(alpha(mid_left), 255, "tile edge at {size}");
        }
    }

    #[test]
    fn glyphs_differ_and_alert_adds_a_red_badge() {
        let size = 32;
        let gamma = render(IconSpec { glyph: Glyph::Correcting, alert: false }, size);
        let straight = render(IconSpec { glyph: Glyph::Passthrough, alert: false }, size);
        assert_ne!(gamma, straight);
        let alert = render(IconSpec { glyph: Glyph::Correcting, alert: true }, size);
        let badge = alert[(size * 7 + 25) as usize]; // inside the badge, top right
        let (r, g) = ((badge >> 16) & 0xFF, (badge >> 8) & 0xFF);
        assert!(r > 200 && g < 100, "badge pixel {badge:#010x}");
    }

    #[test]
    fn creates_a_real_icon() {
        let icon = create(IconSpec { glyph: Glyph::Idle, alert: true }, 32).unwrap();
        assert!(!icon.is_invalid());
    }
}
