//! The Oxterm icon, drawn in code: a prompt chevron and cursor, `❯_`, in an
//! oxide-orange rounded square.
//!
//! No image file is kept anywhere. The GUI rasterises the icon for its window
//! at start-up, and the build script turns it into a Windows `.ico` that is
//! embedded in the executables (and from there used by the installer).
//!
//! The build script includes this file directly (`#[path]`), so it must not
//! depend on anything outside the standard library.

/// The accent colour, `#ff8a4c`.
pub const ACCENT: [u8; 3] = [0xff, 0x8a, 0x4c];
/// The glyph colour, the interface's darkest shade, `#0a0c0f`.
pub const INK: [u8; 3] = [0x0a, 0x0c, 0x0f];

/// The glyph's strokes, as line segments in a unit square.
const STROKES: [((f32, f32), (f32, f32)); 3] = [
    ((0.26, 0.30), (0.46, 0.50)),
    ((0.46, 0.50), (0.26, 0.70)),
    ((0.54, 0.70), (0.76, 0.70)),
];

/// The icon as `size`×`size` RGBA pixels (straight alpha), anti-aliased.
pub fn rgba(size: usize) -> Vec<u8> {
    let s = size as f32;
    let mut out = vec![0u8; size * size * 4];
    // Signed distance to the rounded square, negative inside.
    let square = |x: f32, y: f32| {
        let (half, r) = (s / 2.0 - s / 64.0, s * 0.24);
        let qx = (x - s / 2.0).abs() - (half - r);
        let qy = (y - s / 2.0).abs() - (half - r);
        let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        outside + qx.max(qy).min(0.0) - r
    };
    let segment = |(px, py): (f32, f32), (a, b): ((f32, f32), (f32, f32))| {
        let (ax, ay, bx, by) = (a.0 * s, a.1 * s, b.0 * s, b.1 * s);
        let (dx, dy) = (bx - ax, by - ay);
        let t = (((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        ((px - ax - t * dx).powi(2) + (py - ay - t * dy).powi(2)).sqrt()
    };
    // Keep strokes at least about a pixel and a half wide in tiny sizes.
    let half_width = (s * 0.055).max(0.75);
    for y in 0..size {
        for x in 0..size {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let coverage = (0.5 - square(p.0, p.1)).clamp(0.0, 1.0);
            let glyph = STROKES
                .iter()
                .map(|&stroke| segment(p, stroke))
                .fold(f32::MAX, f32::min);
            let ink = (half_width + 0.5 - glyph).clamp(0.0, 1.0);
            let i = (y * size + x) * 4;
            for c in 0..3 {
                out[i + c] = (ACCENT[c] as f32 * (1.0 - ink) + INK[c] as f32 * ink).round() as u8;
            }
            out[i + 3] = (coverage * 255.0).round() as u8;
        }
    }
    out
}

/// A Windows `.ico` file holding the icon in each of `sizes` (at most 255
/// pixels each), as 32-bit bitmaps with alpha.
pub fn ico(sizes: &[usize]) -> Vec<u8> {
    let mut images = Vec::new();
    for &size in sizes {
        assert!((1..=255).contains(&size), "icon sizes must be 1-255");
        let pixels = rgba(size);
        let mut image = Vec::new();
        // BITMAPINFOHEADER; the height counts the colour and mask halves.
        for v in [40u32, size as u32, 2 * size as u32] {
            image.extend(v.to_le_bytes());
        }
        image.extend(1u16.to_le_bytes()); // planes
        image.extend(32u16.to_le_bytes()); // bits per pixel
        image.extend([0u8; 24]); // no compression; sizes and palette unused
        // Pixels as BGRA, bottom row first.
        for y in (0..size).rev() {
            for x in 0..size {
                let i = (y * size + x) * 4;
                image.extend([pixels[i + 2], pixels[i + 1], pixels[i], pixels[i + 3]]);
            }
        }
        // The 1-bit transparency mask, unused with alpha but required; each
        // row is padded to 4 bytes.
        let mask_row = size.div_ceil(32) * 4;
        image.extend(std::iter::repeat_n(0u8, mask_row * size));
        images.push((size, image));
    }

    let mut out = Vec::new();
    out.extend(0u16.to_le_bytes()); // reserved
    out.extend(1u16.to_le_bytes()); // type: icon
    out.extend((images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (size, image) in &images {
        out.extend([*size as u8, *size as u8, 0, 0]); // width, height, colours, reserved
        out.extend(1u16.to_le_bytes()); // planes
        out.extend(32u16.to_le_bytes()); // bits per pixel
        out.extend((image.len() as u32).to_le_bytes());
        out.extend((offset as u32).to_le_bytes());
        offset += image.len();
    }
    for (_, image) in images {
        out.extend(image);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_glyph_on_accent_and_clear_corners() {
        let size = 64;
        let px = rgba(size);
        let at = |x: usize, y: usize| &px[(y * size + x) * 4..][..4];
        assert_eq!(at(0, 0)[3], 0, "corners are transparent");
        assert_eq!(at(60, 32), [ACCENT[0], ACCENT[1], ACCENT[2], 255]);
        // On the cursor stroke, bottom right.
        assert_eq!(&at(41, 44)[..3], &INK);
    }

    #[test]
    fn ico_directory_points_at_each_image() {
        let file = ico(&[16, 32]);
        assert_eq!(&file[..6], &[0, 0, 1, 0, 2, 0]);
        let entry = |n: usize| &file[6 + 16 * n..][..16];
        let field = |e: &[u8], at: usize| u32::from_le_bytes(e[at..at + 4].try_into().unwrap());
        // 16x16: 40-byte header + 1024 bytes of pixels + 64 bytes of mask.
        assert_eq!(entry(0)[0], 16);
        assert_eq!(field(entry(0), 8), 40 + 16 * 16 * 4 + 16 * 4);
        assert_eq!(field(entry(0), 12), 6 + 32);
        assert_eq!(field(entry(1), 12), 6 + 32 + field(entry(0), 8));
        assert_eq!(file.len() as u32, field(entry(1), 12) + field(entry(1), 8));
    }
}
