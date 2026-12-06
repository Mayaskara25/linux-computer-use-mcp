use image::{Rgba, RgbaImage};

use crate::a11y::element_map::UiElement;

/// High-contrast color palette cycling across elements so overlapping boxes stay distinguishable.
const PALETTE: [Rgba<u8>; 6] = [
    Rgba([239, 68, 68, 255]),  // red
    Rgba([34, 197, 94, 255]),  // green
    Rgba([59, 130, 246, 255]), // blue
    Rgba([234, 179, 8, 255]),  // amber
    Rgba([168, 85, 247, 255]), // purple
    Rgba([6, 182, 212, 255]),  // cyan
];

const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
const BLACK: Rgba<u8> = Rgba([15, 15, 15, 255]);

/// Draw crisp Set-of-Mark bounding boxes and `e1..eN` badges **in-place** onto `img`.
///
/// Uses an embedded 5x7 bitmap font (zero font-file I/O, zero `ab_glyph` dependency,
/// and zero extra full-frame allocation).
pub fn annotate_in_place(img: &mut RgbaImage, elements: &[UiElement]) {
    annotate_in_place_transformed(img, elements, 0, 0, 1.0, 1.0);
}

/// Draw crisp Set-of-Mark bounding boxes and `e1..eN` badges **in-place** onto `img`,
/// applying a region origin `(offset_x, offset_y)` and `(scale_x, scale_y)` transform
/// without cloning `UiElement`s.
pub fn annotate_in_place_transformed(
    img: &mut RgbaImage,
    elements: &[UiElement],
    offset_x: i32,
    offset_y: i32,
    scale_x: f64,
    scale_y: f64,
) {
    let (img_w, img_h) = img.dimensions();
    if img_w == 0 || img_h == 0 {
        return;
    }

    let max_x = img_w.saturating_sub(1) as i64;
    let max_y = img_h.saturating_sub(1) as i64;

    // Precompute clipped screen bounds with i64 math so pathological AT-SPI2 extents never overflow.
    let mut clipped = Vec::with_capacity(elements.len());
    for (idx, el) in elements.iter().enumerate() {
        let rx = ((el.rect.x as i64 - offset_x as i64) as f64 * scale_x).round() as i64;
        let ry = ((el.rect.y as i64 - offset_y as i64) as f64 * scale_y).round() as i64;
        let rw = ((el.rect.width as f64) * scale_x).round() as i64;
        let rh = ((el.rect.height as f64) * scale_y).round() as i64;

        let x0 = rx.clamp(0, max_x) as u32;
        let y0 = ry.clamp(0, max_y) as u32;
        let x1 = (rx + rw).clamp(0, img_w as i64).saturating_sub(1) as u32;
        let y1 = (ry + rh).clamp(0, img_h as i64).saturating_sub(1) as u32;

        if x1 > x0 && y1 > y0 {
            clipped.push((idx, el.id.as_str(), x0, y0, x1, y1));
        }
    }

    // Pass 1: draw all element bounding-box outlines.
    for &(idx, _, x0, y0, x1, y1) in &clipped {
        let color = PALETTE[idx % PALETTE.len()];
        draw_rect_outline(img, x0, y0, x1, y1, 2, color);
    }

    // Pass 2: draw all `eN` badges on top so later outlines never obscure earlier badges.
    for &(idx, label, x0, y0, _, _) in &clipped {
        let color = PALETTE[idx % PALETTE.len()];
        let scale = 2u32;
        let char_w = 5 * scale;
        let char_h = 7 * scale;
        let gap = scale;
        let pad_x = 3u32;
        let pad_y = 2u32;
        let text_w = (label.len() as u32) * (char_w + gap) - gap.min((label.len() as u32) * gap);
        let badge_w = text_w + pad_x * 2;
        let badge_h = char_h + pad_y * 2;

        let bx0 = x0.min(img_w.saturating_sub(badge_w));
        let by0 = y0
            .saturating_sub(badge_h)
            .min(img_h.saturating_sub(badge_h));
        let bx1 = (bx0 + badge_w).min(img_w);
        let by1 = (by0 + badge_h).min(img_h);

        fill_rect(img, bx0, by0, bx1, by1, BLACK);
        draw_rect_outline(
            img,
            bx0,
            by0,
            bx1.saturating_sub(1),
            by1.saturating_sub(1),
            1,
            color,
        );

        let mut cx = bx0 + pad_x;
        let cy = by0 + pad_y;
        for byte in label.bytes() {
            draw_glyph_5x7(img, cx, cy, scale, byte, WHITE);
            cx += char_w + gap;
        }
    }
}

fn fill_rect(img: &mut RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32, color: Rgba<u8>) {
    for y in y0..y1 {
        for x in x0..x1 {
            img.put_pixel(x, y, color);
        }
    }
}

fn draw_rect_outline(
    img: &mut RgbaImage,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    thickness: u32,
    color: Rgba<u8>,
) {
    let (w, h) = img.dimensions();
    for t in 0..thickness {
        let top = (y0 + t).min(h.saturating_sub(1));
        let bot = y1.saturating_sub(t).min(h.saturating_sub(1));
        for x in x0..=x1.min(w.saturating_sub(1)) {
            img.put_pixel(x, top, color);
            img.put_pixel(x, bot, color);
        }
        let left = (x0 + t).min(w.saturating_sub(1));
        let right = x1.saturating_sub(t).min(w.saturating_sub(1));
        for y in y0..=y1.min(h.saturating_sub(1)) {
            img.put_pixel(left, y, color);
            img.put_pixel(right, y, color);
        }
    }
}

fn draw_glyph_5x7(img: &mut RgbaImage, x0: u32, y0: u32, scale: u32, ch: u8, color: Rgba<u8>) {
    let rows = glyph_5x7(ch);
    let (w, h) = img.dimensions();
    for (row_idx, &bits) in rows.iter().enumerate() {
        for col_idx in 0..5u32 {
            if (bits & (1 << (4 - col_idx))) != 0 {
                let px0 = x0 + col_idx * scale;
                let py0 = y0 + (row_idx as u32) * scale;
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = px0 + dx;
                        let py = py0 + dy;
                        if px < w && py < h {
                            img.put_pixel(px, py, color);
                        }
                    }
                }
            }
        }
    }
}

/// Minimal 5x7 bitmap glyphs for `e`, `E`, and digits `0`-`9` (used in `e1..e999` badges).
fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'e' | b'E' => [
            0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110, 0b00000,
        ],
        b'0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        b'1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        b'2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        b'3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        b'4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        b'5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        b'6' => [
            0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        b'7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        b'8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        b'9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        _ => [
            0b00000, 0b01110, 0b01010, 0b01110, 0b00000, 0b00000, 0b00000,
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Rect;

    #[test]
    fn annotates_image_in_place_without_panicking() {
        let mut img = RgbaImage::new(320, 200);
        let elements = vec![
            UiElement {
                id: "e1".into(),
                role: "push button".into(),
                name: "OK".into(),
                rect: Rect::new(10, 20, 80, 30),
                depth: 1,
                focused: false,
                enabled: true,
                ..Default::default()
            },
            UiElement {
                id: "e12".into(),
                role: "link".into(),
                name: "Edge".into(),
                rect: Rect::new(290, 180, 100, 40), // clips right/bottom edge safely
                depth: 1,
                focused: false,
                enabled: true,
                ..Default::default()
            },
        ];

        annotate_in_place(&mut img, &elements);
        // Border pixel of e1 should be red (PALETTE[0]).
        assert_eq!(img.get_pixel(10, 20), &PALETTE[0]);
    }
}
