//! Labels for windows without a usable accessibility tree: text lines from tesseract plus
//! icon-sized shapes found in the pixels, turned into ordinary elements an agent can name or click.

use std::collections::HashMap;

use image::RgbImage;

use crate::a11y::element_map::{UiElement, VISUAL_ICON, VISUAL_TEXT, role_abbrev};
use crate::types::Rect;
use crate::vision::ocr;

/// Icons marked at most (the largest number that stays readable on the picture).
const MAX_ICONS: usize = 40;
/// Icon sizes, in logical pixels.
const ICON_MIN: f64 = 9.0;
const ICON_MAX: f64 = 72.0;
/// Brightness step that counts as an edge.
const EDGE: i32 = 22;

/// Labels of one captured picture, in screen coordinates.
#[derive(Debug, Clone, Default)]
pub struct Labels {
    pub elements: Vec<UiElement>,
    /// Why text could not be read (tesseract missing, ...).
    pub no_text: Option<String>,
}

/// Read `img`, a capture of the screen area `area`.
pub async fn label(img: &RgbImage, area: Rect) -> Labels {
    let px = f64::from(img.width()) / f64::from(area.width.max(1));
    // Interface text is small for tesseract: enlarge ordinary-density captures.
    let big = (px < 1.5 && u64::from(img.width()) * u64::from(img.height()) <= 2_500_000)
        .then(|| crate::mcp::resize_rgb_bilinear(img, img.width() * 2, img.height() * 2));
    let read = big.as_ref().unwrap_or(img);
    let clean = flatten(img, px);
    let clean = match &big {
        Some(b) => crate::mcp::resize_rgb_bilinear(&clean, b.width(), b.height()),
        None => clean,
    };
    // The flattened picture shows text on buttons and in boxes; the plain one keeps faint and
    // coloured text. What only one of them has is still text.
    let (from_clean, from_plain) =
        tokio::join!(ocr::run_tesseract_tsv(&clean), ocr::run_tesseract_tsv(read));
    let mut lines: Vec<ocr::OcrLine> = Vec::new();
    let mut no_text = None;
    for tsv in [from_clean, from_plain] {
        match tsv {
            Ok(tsv) => {
                let more = ocr::parse_tsv_columns(&tsv, ocr::DEFAULT_MIN_CONF);
                let new: Vec<_> = more
                    .into_iter()
                    .filter(|l| is_text(&l.text, l.conf) && !lines.iter().any(|k| overlap(k, l)))
                    .collect();
                lines.extend(new);
            }
            Err(e) => no_text = Some(format!("{e:#}")),
        }
    }
    let lines = ocr::map_lines_to_screen(&lines, area, read.width(), read.height());
    let texts: Vec<(String, Rect)> = lines.into_iter().map(|l| (l.text, l.rect)).collect();
    let in_image: Vec<Rect> = texts
        .iter()
        .map(|(_, r)| {
            Rect::new(
                (f64::from(r.x - area.x) * px) as i32,
                (f64::from(r.y - area.y) * px) as i32,
                (f64::from(r.width) * px) as u32,
                (f64::from(r.height) * px) as u32,
            )
        })
        .collect();
    let icons = find_icons(img, &in_image, px)
        .into_iter()
        .map(|r| {
            Rect::new(
                area.x + (f64::from(r.x) / px).round() as i32,
                area.y + (f64::from(r.y) / px).round() as i32,
                (f64::from(r.width) / px).round() as u32,
                (f64::from(r.height) / px).round() as u32,
            )
        })
        .collect();
    Labels {
        elements: to_elements(texts, icons, area),
        no_text,
    }
}

fn overlap(a: &ocr::OcrLine, b: &ocr::OcrLine) -> bool {
    a.rect.intersect(b.rect).is_some_and(|i| i.is_non_empty())
}

/// Dark text on plain white, whatever the theme: every pixel's difference from the tone around it,
/// without the long straight lines of borders (they keep tesseract from reading what they frame).
fn flatten(img: &RgbImage, px: f64) -> RgbImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let gray = luma(img);
    // The surrounding tone is a median, taken at half size: text covers less than half of it.
    let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
    let half: Vec<u8> = (0..hw * hh)
        .map(|i| gray[(i / hw) * 2 * w + (i % hw) * 2] as u8)
        .collect();
    let around = median(&half, hw, hh, (6.0 * px).round().max(1.0) as usize);
    let mut diff: Vec<u8> = (0..w * h)
        .map(|i| {
            let bg = i32::from(around[(i / w / 2) * hw + (i % w) / 2]);
            ((gray[i] - bg).abs() * 8 / 5).min(255) as u8
        })
        .collect();
    let on: Vec<bool> = diff.iter().map(|&d| d > 30).collect();
    let mut erase = |start: usize, step: usize, len: usize, across: usize, limit: usize| {
        for k in 0..len {
            let i = start + k * step;
            diff[i] = 0;
            if i >= across {
                diff[i - across] = 0;
            }
            if i + across < limit {
                diff[i + across] = 0;
            }
        }
    };
    let mut runs = |start: usize, step: usize, n: usize, min: usize, across: usize| {
        let mut from = None;
        for k in 0..=n {
            let set = k < n && on[start + k * step];
            match (set, from) {
                (true, None) => from = Some(k),
                (false, Some(f)) => {
                    if k - f >= min {
                        erase(start + f * step, step, k - f, across, w * h);
                    }
                    from = None;
                }
                _ => {}
            }
        }
    };
    for y in 0..h {
        runs(y * w, 1, w, (30.0 * px) as usize, w);
    }
    for x in 0..w {
        runs(x, w, h, (26.0 * px) as usize, 1);
    }
    let mut out = RgbImage::new(img.width(), img.height());
    for (p, d) in out.pixels_mut().zip(&diff) {
        p.0 = [255 - d; 3];
    }
    out
}

/// Median of the `(2r+1)`-square around every value, with a histogram that slides along the row.
fn median(src: &[u8], w: usize, h: usize, r: usize) -> Vec<u8> {
    let mut out = vec![0; src.len()];
    for y in 0..h {
        let rows = y.saturating_sub(r)..(y + r + 1).min(h);
        let mut hist = [0u32; 256];
        let mut total = 0u32;
        for x in 0..r.min(w) {
            for yy in rows.clone() {
                hist[usize::from(src[yy * w + x])] += 1;
                total += 1;
            }
        }
        // `mid` is the median so far and `below` how many values are smaller.
        let (mut mid, mut below) = (0usize, 0u32);
        for x in 0..w {
            let mut change = |col: usize, add: bool| {
                for yy in rows.clone() {
                    let v = usize::from(src[yy * w + col]);
                    if add {
                        hist[v] += 1;
                        total += 1;
                        below += u32::from(v < mid);
                    } else {
                        hist[v] -= 1;
                        total -= 1;
                        below -= u32::from(v < mid);
                    }
                }
            };
            if x + r < w {
                change(x + r, true);
            }
            if x > r {
                change(x - r - 1, false);
            }
            while below > total / 2 {
                mid -= 1;
                below -= hist[mid];
            }
            while below + hist[mid] <= total / 2 && mid < 255 {
                below += hist[mid];
                mid += 1;
            }
            out[y * w + x] = mid as u8;
        }
    }
    out
}

fn luma(img: &RgbImage) -> Vec<i32> {
    img.as_raw()
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| (i32::from(p[0]) * 3 + i32::from(p[1]) * 6 + i32::from(p[2])) / 10)
        .collect()
}

/// Icons are often misread as a stray symbol or letter.
fn is_text(text: &str, conf: f32) -> bool {
    let n = text.chars().filter(|c| c.is_alphanumeric()).count();
    n >= 2 || (n == 1 && conf >= 85.0 && text.chars().count() == 1)
}

fn to_elements(texts: Vec<(String, Rect)>, icons: Vec<Rect>, area: Rect) -> Vec<UiElement> {
    // The identity decides which ID a label keeps between snapshots: a text its words, an icon
    // its place in the window.
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut all: Vec<UiElement> = texts
        .into_iter()
        .map(|(text, rect)| {
            let n = seen.entry(text.clone()).or_default();
            *n += 1;
            element(VISUAL_TEXT, format!("visual:text:{n}:{text}"), text, rect)
        })
        .collect();
    all.extend(icons.into_iter().map(|r| {
        let (cx, cy) = r.center();
        let path = format!("visual:icon:{},{}", (cx - area.x) / 6, (cy - area.y) / 6);
        element(VISUAL_ICON, path, String::new(), r)
    }));
    // Reading order: rows of about a text line's height, then left to right.
    all.sort_by_key(|e| (e.rect.center().1 / 14, e.rect.x));
    all
}

fn element(role: &str, path: String, name: String, rect: Rect) -> UiElement {
    UiElement {
        id: String::new(),
        bus: String::new(),
        path,
        role: role.to_string(),
        name,
        rect,
        depth: 0,
        focused: false,
        enabled: true,
        checked: false,
        expanded: None,
        value: None,
        parent: None,
        modal: None,
        offscreen: false,
        full_name: None,
        full_value: None,
    }
}

/// Whether an agent can work with this tree: at least three things to act on or read, besides the
/// title bar's own buttons.
pub fn tree_is_usable(elements: &[UiElement]) -> bool {
    elements.iter().filter(|e| is_useful(e)).count() > 2
}

fn is_useful(e: &UiElement) -> bool {
    let window_button = matches!(role_abbrev(&e.role), "btn" | "tgl")
        && matches!(
            e.name.to_ascii_lowercase().as_str(),
            "close" | "minimize" | "minimise" | "maximize" | "maximise" | "restore"
        );
    !window_button && e.rect.width > 1 && e.rect.height > 1
}

/// The labels that say something the tree's own elements don't already cover.
pub fn without_covered(labels: Vec<UiElement>, tree: &[UiElement]) -> Vec<UiElement> {
    labels
        .into_iter()
        .filter(|l| {
            let (x, y) = l.rect.center();
            !tree.iter().any(|e| {
                // A page- or canvas-sized element doesn't say what is inside it.
                e.rect.height <= 80 && e.rect.width <= 900 && e.rect.contains(x, y)
            })
        })
        .collect()
}

/// Boxes of icon-sized shapes outside `text`, all in pixels; `px` is pixels per logical pixel.
fn find_icons(img: &RgbImage, text: &[Rect], px: f64) -> Vec<Rect> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w < 8 || h < 8 {
        return Vec::new();
    }
    let gray = luma(img);
    // Edges, thickened so the strokes of one icon join up but neighbouring icons don't.
    let reach = (1.5 * px).round().max(1.0) as usize;
    let mut on = vec![false; w * h];
    for y in 0..h - 1 {
        for x in 0..w - 1 {
            let g = gray[y * w + x];
            if (g - gray[y * w + x + 1]).abs() > EDGE || (g - gray[(y + 1) * w + x]).abs() > EDGE {
                for yy in y.saturating_sub(reach)..=(y + reach).min(h - 1) {
                    let row = yy * w;
                    on[row + x.saturating_sub(reach)..=row + (x + reach).min(w - 1)].fill(true);
                }
            }
        }
    }
    let pad = (2.0 * px) as i32;
    for r in text {
        let x0 = (r.x - pad).clamp(0, w as i32) as usize;
        let x1 = (r.x + r.width as i32 + pad).clamp(0, w as i32) as usize;
        for y in (r.y - pad).max(0)..(r.y + r.height as i32 + pad).min(h as i32) {
            on[y as usize * w + x0..y as usize * w + x1].fill(false);
        }
    }
    let (min, max) = (ICON_MIN * px, ICON_MAX * px);
    let mut found: Vec<Rect> = Vec::new();
    let mut stack = Vec::new();
    for start in 0..w * h {
        if !on[start] {
            continue;
        }
        on[start] = false;
        stack.push(start);
        let (mut x0, mut x1, mut y0, mut y1) = (w, 0, h, 0);
        let mut count = 0usize;
        while let Some(i) = stack.pop() {
            let (x, y) = (i % w, i / w);
            (x0, x1) = (x0.min(x), x1.max(x));
            (y0, y1) = (y0.min(y), y1.max(y));
            count += 1;
            let mut visit = |j: usize| {
                if on[j] {
                    on[j] = false;
                    stack.push(j);
                }
            };
            if x > 0 {
                visit(i - 1);
            }
            if x + 1 < w {
                visit(i + 1);
            }
            if y > 0 {
                visit(i - w);
            }
            if y + 1 < h {
                visit(i + w);
            }
        }
        // Undo the thickening.
        let bw = (x1 - x0 + 1).saturating_sub(2 * reach);
        let bh = (y1 - y0 + 1).saturating_sub(2 * reach);
        let (fw, fh) = (bw as f64, bh as f64);
        let filled = count as f64 / ((x1 - x0 + 1) * (y1 - y0 + 1)) as f64;
        if fw >= min
            && fh >= min
            && fw <= max
            && fh <= max
            && fw / fh <= 3.0
            && fh / fw <= 3.0
            && filled >= 0.25
        {
            found.push(Rect::new(
                (x0 + reach) as i32,
                (y0 + reach) as i32,
                bw as u32,
                bh as u32,
            ));
        }
    }
    // A shape inside another one belongs to it.
    let whole = found.clone();
    found.retain(|r| {
        let (cx, cy) = r.center();
        !whole
            .iter()
            .any(|o| o != r && o.contains(cx, cy) && o.width * o.height > r.width * r.height)
    });
    // Too many shapes means a photo or a chart, not controls: keep the most icon-like sizes.
    let ideal = 24.0 * px;
    found.sort_by_key(|r| (f64::from(r.width.max(r.height)) - ideal).abs() as i64);
    found.truncate(MAX_ICONS);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn boxed(img: &mut RgbImage, r: Rect) {
        for y in r.y..r.y + r.height as i32 {
            for x in r.x..r.x + r.width as i32 {
                img.put_pixel(x as u32, y as u32, Rgb([20, 20, 20]));
            }
        }
    }

    #[test]
    fn finds_icon_sized_shapes_outside_text() {
        let mut img = RgbImage::from_pixel(400, 200, Rgb([240, 240, 240]));
        let icons = [Rect::new(20, 20, 24, 24), Rect::new(60, 20, 24, 24)];
        for r in icons {
            boxed(&mut img, r);
        }
        boxed(&mut img, Rect::new(20, 80, 4, 4)); // a speck
        boxed(&mut img, Rect::new(150, 60, 200, 100)); // a panel
        let text = Rect::new(20, 120, 40, 12);
        boxed(&mut img, text);
        let found = find_icons(&img, &[text], 1.0);
        assert_eq!(found.len(), 2, "{found:?}");
        for want in icons {
            let (cx, cy) = want.center();
            assert!(
                found
                    .iter()
                    .any(|f| (f.center().0 - cx).abs() <= 2 && (f.center().1 - cy).abs() <= 2),
                "{want:?} in {found:?}"
            );
        }
    }

    #[test]
    fn labels_keep_their_identity_and_reading_order() {
        let area = Rect::new(100, 50, 400, 300);
        let els = to_elements(
            vec![
                ("Save".into(), Rect::new(300, 60, 40, 12)),
                ("File".into(), Rect::new(110, 60, 30, 12)),
                ("Save".into(), Rect::new(110, 200, 40, 12)),
            ],
            vec![Rect::new(200, 54, 24, 24)],
            area,
        );
        let names: Vec<&str> = els.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["File", "", "Save", "Save"]);
        let paths: std::collections::HashSet<&str> = els.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths.len(), 4);
    }

    #[test]
    fn title_bar_buttons_do_not_make_a_tree_usable() {
        let b = |name: &str| {
            element(
                "push button",
                name.into(),
                name.into(),
                Rect::new(0, 0, 20, 20),
            )
        };
        let bar = [b("Minimize"), b("Maximize"), b("Close"), b("Menu")];
        assert!(!tree_is_usable(&bar));
        assert!(tree_is_usable(&[b("Open"), b("Save"), b("Quit")]));
    }

    #[test]
    fn median_matches_the_definition() {
        let (w, h, r) = (17usize, 11usize, 3usize);
        let src: Vec<u8> = (0..w * h).map(|i| (i * 97 % 251) as u8).collect();
        let got = median(&src, w, h, r);
        for y in 0..h {
            for x in 0..w {
                let mut v: Vec<u8> = (y.saturating_sub(r)..(y + r + 1).min(h))
                    .flat_map(|yy| {
                        (x.saturating_sub(r)..(x + r + 1).min(w)).map(move |xx| (yy, xx))
                    })
                    .map(|(yy, xx)| src[yy * w + xx])
                    .collect();
                v.sort_unstable();
                assert_eq!(got[y * w + x], v[v.len() / 2], "{x},{y}");
            }
        }
    }

    #[test]
    fn flattening_removes_button_fill_and_border_but_keeps_the_text() {
        // A light "letter" on a dark button with a border, on a white page.
        let mut img = RgbImage::from_pixel(200, 100, Rgb([250, 250, 250]));
        for y in 20..60 {
            for x in 20..140 {
                let edge = y == 20 || y == 59 || x == 20 || x == 139;
                let c = if edge { 0 } else { 60 };
                img.put_pixel(x, y, Rgb([c, c, c]));
            }
        }
        for y in 34..46 {
            for x in 80..83 {
                img.put_pixel(x, y, Rgb([255, 255, 255]));
            }
        }
        let flat = flatten(&img, 1.0);
        assert!(flat.get_pixel(81, 40).0[0] < 60, "the letter is dark");
        assert!(flat.get_pixel(50, 40).0[0] > 240, "the fill is white");
        assert!(flat.get_pixel(80, 20).0[0] > 240, "the border is gone");
    }

    #[test]
    fn stray_symbols_are_not_text() {
        assert!(is_text("OK", 60.0));
        assert!(is_text("7", 95.0));
        assert!(!is_text("©", 99.0));
        assert!(!is_text("e", 70.0));
        assert!(!is_text("= -", 90.0));
    }
}
