use image::{Rgb, RgbImage};

use crate::a11y::element_map::UiElement;
use crate::types::Rect;

/// High-contrast color palette cycling across elements so overlapping boxes stay distinguishable.
const PALETTE: [Rgb<u8>; 6] = [
    Rgb([239, 68, 68]),  // red
    Rgb([34, 197, 94]),  // green
    Rgb([59, 130, 246]), // blue
    Rgb([234, 179, 8]),  // amber
    Rgb([168, 85, 247]), // purple
    Rgb([6, 182, 212]),  // cyan
];

const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
const BLACK: Rgb<u8> = Rgb([15, 15, 15]);

/// Draw crisp Set-of-Mark bounding boxes and `e1..eN` badges **in-place** onto `img`.
///
/// Uses an embedded 5x7 bitmap font (zero font-file I/O, zero `ab_glyph` dependency,
/// and zero extra full-frame allocation).
pub fn annotate_in_place(img: &mut RgbImage, elements: &[UiElement]) {
    annotate_in_place_transformed(img, elements, 0, 0, 1.0, 1.0);
}

/// Draw crisp Set-of-Mark bounding boxes and `e1..eN` badges **in-place** onto `img`,
/// applying a region origin `(offset_x, offset_y)` and `(scale_x, scale_y)` transform
/// without cloning `UiElement`s.
pub fn annotate_in_place_transformed(
    img: &mut RgbImage,
    elements: &[UiElement],
    offset_x: i32,
    offset_y: i32,
    scale_x: f64,
    scale_y: f64,
) {
    let boxes: Vec<(&str, Rect)> = elements
        .iter()
        .map(|el| (el.id.as_str(), el.rect))
        .collect();
    annotate_boxes_transformed(img, &boxes, offset_x, offset_y, scale_x, scale_y);
}

/// Draw crisp Set-of-Mark bounding boxes and `e1..eN` badges **in-place** onto `img` for an
/// arbitrary slice of `(id, rect)` pairs, applying `(offset_x, offset_y)` and `(scale_x, scale_y)`
/// without cloning `UiElement`s.
pub fn annotate_boxes_transformed(
    img: &mut RgbImage,
    boxes: &[(&str, Rect)],
    offset_x: i32,
    offset_y: i32,
    scale_x: f64,
    scale_y: f64,
) {
    let (img_w, img_h) = img.dimensions();
    if img_w == 0
        || img_h == 0
        || !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x <= 0.0
        || scale_y <= 0.0
    {
        return;
    }

    let max_x = img_w.saturating_sub(1) as i64;
    let max_y = img_h.saturating_sub(1) as i64;

    // Precompute clipped screen bounds with i64 math and exact end-edge rounding so fractional
    // scales do not drift and pathological AT-SPI2 extents never overflow.
    let mut clipped = Vec::with_capacity(boxes.len());
    for (idx, &(id, rect)) in boxes.iter().enumerate() {
        let rx0 = rect.x as i64 - offset_x as i64;
        let ry0 = rect.y as i64 - offset_y as i64;
        let rx1 = rx0 + rect.width as i64;
        let ry1 = ry0 + rect.height as i64;

        let x_start = (rx0 as f64 * scale_x).round() as i64;
        let y_start = (ry0 as f64 * scale_y).round() as i64;
        let x_end = (rx1 as f64 * scale_x).round() as i64;
        let y_end = (ry1 as f64 * scale_y).round() as i64;

        if x_end <= 0 || y_end <= 0 || x_start >= img_w as i64 || y_start >= img_h as i64 {
            continue;
        }

        let x0 = x_start.clamp(0, max_x) as u32;
        let y0 = y_start.clamp(0, max_y) as u32;
        let x1 = x_end.clamp(0, img_w as i64).saturating_sub(1) as u32;
        let y1 = y_end.clamp(0, img_h as i64).saturating_sub(1) as u32;

        if x1 > x0 && y1 > y0 {
            let color_idx = palette_index(id, idx);
            clipped.push((color_idx, id, x0, y0, x1, y1));
        }
    }

    // Pass 1: draw all element bounding-box outlines.
    for &(color_idx, _, x0, y0, x1, y1) in &clipped {
        let color = PALETTE[color_idx];
        draw_rect_outline(img, x0, y0, x1, y1, 2, color);
    }

    // Pass 2: draw all `eN` badges on top with adaptive sizing and greedy collision avoidance.
    let scale = badge_glyph_scale(img_w);
    let char_w = 5 * scale;
    let char_h = 7 * scale;
    let gap = scale;
    let pad_x = scale + 1;
    let pad_y = scale;
    let mut placed: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(clipped.len());

    for &(color_idx, label, x0, y0, x1, y1) in &clipped {
        if label.is_empty() {
            continue;
        }
        let color = PALETTE[color_idx];
        let len = label.len() as u32;
        let text_w = len * (char_w + gap) - gap;
        let badge_w = text_w + pad_x * 2;
        let badge_h = char_h + pad_y * 2;

        let (bx0, by0, bx1, by1) = place_badge(
            (x0, y0, x1, y1),
            (badge_w, badge_h),
            (img_w, img_h),
            &placed,
        );
        placed.push((bx0, by0, bx1, by1));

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

/// Adaptive 5x7 glyph scale based on image width: 1 for <= 960px, 2 for 961..=2200px, 3 for > 2200px.
fn badge_glyph_scale(img_w: u32) -> u32 {
    if img_w <= 960 {
        1
    } else if img_w <= 2200 {
        2
    } else {
        3
    }
}

/// Stable palette index keyed on the numeric portion of `eN` (e.g. `e12` -> `12 % PALETTE.len()`).
fn palette_index(label: &str, fallback: usize) -> usize {
    let parsed = label
        .strip_prefix('e')
        .or_else(|| label.strip_prefix('E'))
        .and_then(|digits| digits.parse::<usize>().ok());
    parsed.unwrap_or(fallback) % PALETTE.len()
}

fn rects_overlap(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 < b.2 && a.2 > b.0 && a.1 < b.3 && a.3 > b.1
}

/// Choose a badge rectangle trying top-left outside -> top-left inside -> top-right inside ->
/// bottom-left inside -> bottom-right inside against already-`placed` badge rects.
fn place_badge(
    box_rect: (u32, u32, u32, u32),
    badge_size: (u32, u32),
    img_size: (u32, u32),
    placed: &[(u32, u32, u32, u32)],
) -> (u32, u32, u32, u32) {
    let (x0, y0, x1, y1) = box_rect;
    let (badge_w, badge_h) = badge_size;
    let (img_w, img_h) = img_size;
    let max_bx = img_w.saturating_sub(badge_w);
    let max_by = img_h.saturating_sub(badge_h);

    let right_x = x1.saturating_add(1).saturating_sub(badge_w).min(max_bx);
    let bottom_y = y1.saturating_add(1).saturating_sub(badge_h).min(max_by);
    let left_x = x0.min(max_bx);
    let top_in_y = y0.min(max_by);
    let top_out_y = y0.saturating_sub(badge_h).min(max_by);

    let candidates = [
        (left_x, top_out_y), // top-left outside
        (left_x, top_in_y),  // top-left inside
        (right_x, top_in_y), // top-right inside
        (left_x, bottom_y),  // bottom-left inside
        (right_x, bottom_y), // bottom-right inside
    ];

    for (cx0, cy0) in candidates {
        let cand = (
            cx0,
            cy0,
            (cx0 + badge_w).min(img_w),
            (cy0 + badge_h).min(img_h),
        );
        if !placed.iter().any(|&p| rects_overlap(cand, p)) {
            return cand;
        }
    }

    let (cx0, cy0) = candidates[0];
    (
        cx0,
        cy0,
        (cx0 + badge_w).min(img_w),
        (cy0 + badge_h).min(img_h),
    )
}

fn fill_rect(img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, color: Rgb<u8>) {
    for y in y0..y1 {
        for x in x0..x1 {
            img.put_pixel(x, y, color);
        }
    }
}

fn draw_rect_outline(
    img: &mut RgbImage,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    thickness: u32,
    color: Rgb<u8>,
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

fn draw_glyph_5x7(img: &mut RgbImage, x0: u32, y0: u32, scale: u32, ch: u8, color: Rgb<u8>) {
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

    #[test]
    fn annotates_image_in_place_without_panicking() {
        let mut img = RgbImage::new(320, 200);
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
        // Border pixel of e1 should use stable palette color for ID 1 (PALETTE[1]).
        assert_eq!(img.get_pixel(10, 20), &PALETTE[1 % PALETTE.len()]);
        // Border pixel of e12 should use stable palette color for ID 12 (PALETTE[0]).
        assert_eq!(img.get_pixel(290, 180), &PALETTE[12 % PALETTE.len()]);
    }

    #[test]
    fn annotate_boxes_transformed_guards_scales_and_rounds_end_edge() {
        let mut img = RgbImage::new(200, 100);
        let boxes = [("e5", Rect::new(10, 20, 30, 20))];
        // Invalid scales must be safe no-ops.
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            annotate_boxes_transformed(&mut img, &boxes, 0, 0, bad, 1.0);
            annotate_boxes_transformed(&mut img, &boxes, 0, 0, 1.0, bad);
        }
        assert!(img.pixels().all(|&p| p == Rgb([0, 0, 0])));

        // Fractional transform: x=10..40 shifted by offset 5 -> 5..35, * 1.5 -> 8..53 (x0=8, x1=52).
        annotate_boxes_transformed(&mut img, &boxes, 5, 10, 1.5, 1.5);
        let expected = PALETTE[5 % PALETTE.len()];
        assert_eq!(img.get_pixel(8, 15), &expected);
        assert_eq!(img.get_pixel(52, 44), &expected);
    }

    #[test]
    fn adaptive_glyph_scale_and_stable_palette_color() {
        assert_eq!(badge_glyph_scale(640), 1);
        assert_eq!(badge_glyph_scale(960), 1);
        assert_eq!(badge_glyph_scale(961), 2);
        assert_eq!(badge_glyph_scale(1920), 2);
        assert_eq!(badge_glyph_scale(2200), 2);
        assert_eq!(badge_glyph_scale(2560), 3);

        // Numeric ID drives palette index regardless of slice position.
        assert_eq!(palette_index("e12", 0), 12 % PALETTE.len());
        assert_eq!(palette_index("e12", 5), 12 % PALETTE.len());
        assert_eq!(palette_index("E7", 0), 7 % PALETTE.len());
        assert_eq!(palette_index("custom", 3), 3 % PALETTE.len());
    }

    #[test]
    fn badge_collision_avoidance_tries_alternate_corners() {
        let box_rect = (40, 40, 160, 100);
        let badge = (20, 12);
        let img = (300, 200);
        let mut placed = Vec::new();

        // 1st: top-left outside -> (40, 28, 60, 40)
        let r1 = place_badge(box_rect, badge, img, &placed);
        assert_eq!(r1, (40, 28, 60, 40));
        placed.push(r1);

        // 2nd: top-left outside occupied -> top-left inside (40, 40, 60, 52)
        let r2 = place_badge(box_rect, badge, img, &placed);
        assert_eq!(r2, (40, 40, 60, 52));
        assert!(!rects_overlap(r1, r2));
        placed.push(r2);

        // 3rd: top-right inside -> (141, 40, 161, 52)
        let r3 = place_badge(box_rect, badge, img, &placed);
        assert_eq!(r3, (141, 40, 161, 52));
        assert!(placed.iter().all(|&p| !rects_overlap(p, r3)));
        placed.push(r3);

        // 4th: bottom-left inside -> (40, 89, 60, 101)
        let r4 = place_badge(box_rect, badge, img, &placed);
        assert_eq!(r4, (40, 89, 60, 101));
        assert!(placed.iter().all(|&p| !rects_overlap(p, r4)));
        placed.push(r4);

        // 5th: bottom-right inside -> (141, 89, 161, 101)
        let r5 = place_badge(box_rect, badge, img, &placed);
        assert_eq!(r5, (141, 89, 161, 101));
        assert!(placed.iter().all(|&p| !rects_overlap(p, r5)));
    }
}
