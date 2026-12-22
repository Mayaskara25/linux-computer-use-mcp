//! Optional OCR text layer backed by the external `tesseract` CLI (`--psm 11 tsv`).
//!
//! Captures are written to a private `0600` temporary P6 PPM file inside the per-user state
//! directory and unlinked unconditionally via an RAII guard.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use image::RgbImage;

use crate::types::Rect;

pub const DEFAULT_MIN_CONF: f32 = 60.0;
const OCR_TIMEOUT: Duration = Duration::from_secs(15);
const INSTALL_HINT: &str = "Install it with `sudo pacman -S tesseract tesseract-data-eng` (Arch) or `sudo apt install tesseract-ocr tesseract-ocr-eng` (Debian/Ubuntu).";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// A single recognized line of text with its bounding box and mean word confidence.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub rect: Rect,
    pub conf: f32,
}

#[derive(Debug, Clone)]
struct OcrWord {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    conf: f32,
    text: String,
}

/// Parse `tesseract ... tsv` output, dropping words with confidence `< min_conf`, and group
/// surviving words into lines ordered by `(page, block, paragraph, line)` and left-to-right.
pub fn parse_tsv(tsv: &str, min_conf: f32) -> Vec<OcrLine> {
    parse_lines(tsv, min_conf, false)
}

/// Like [`parse_tsv`], but words with a wide gap between them stay apart: `File  Edit  View` in a
/// menu bar is three things to click, not one.
pub fn parse_tsv_columns(tsv: &str, min_conf: f32) -> Vec<OcrLine> {
    parse_lines(tsv, min_conf, true)
}

fn split_columns(words: Vec<OcrWord>) -> Vec<Vec<OcrWord>> {
    let mut out: Vec<Vec<OcrWord>> = Vec::new();
    for w in words {
        match out.last_mut() {
            Some(run)
                if run.last().is_some_and(|p| {
                    let gap = w.left - (p.left + p.width as i32);
                    f64::from(gap) <= 1.2 * f64::from(p.height.max(w.height))
                }) =>
            {
                run.push(w);
            }
            _ => out.push(vec![w]),
        }
    }
    out
}

fn parse_lines(tsv: &str, min_conf: f32, columns: bool) -> Vec<OcrLine> {
    let mut groups: BTreeMap<(u32, u32, u32, u32), Vec<OcrWord>> = BTreeMap::new();

    for raw_line in tsv.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with("level\t") {
            continue;
        }
        let cols: Vec<&str> = line.splitn(12, '\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let Ok(level) = cols[0].parse::<u32>() else {
            continue;
        };
        if level != 5 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let (Ok(page), Ok(block), Ok(par), Ok(line_num)) = (
            cols[1].parse::<u32>(),
            cols[2].parse::<u32>(),
            cols[3].parse::<u32>(),
            cols[4].parse::<u32>(),
        ) else {
            continue;
        };
        let (Ok(left), Ok(top), Ok(width), Ok(height), Ok(conf)) = (
            cols[6].parse::<i32>(),
            cols[7].parse::<i32>(),
            cols[8].parse::<u32>(),
            cols[9].parse::<u32>(),
            cols[10].parse::<f32>(),
        ) else {
            continue;
        };
        if width == 0 || height == 0 || !conf.is_finite() || conf < min_conf {
            continue;
        }
        groups
            .entry((page, block, par, line_num))
            .or_default()
            .push(OcrWord {
                left,
                top,
                width,
                height,
                conf,
                text: text.to_string(),
            });
    }

    let mut out = Vec::with_capacity(groups.len());
    let runs = groups.into_values().flat_map(|mut words| {
        words.sort_by_key(|w| w.left);
        if columns {
            split_columns(words)
        } else {
            vec![words]
        }
    });
    for words in runs.filter(|w| !w.is_empty()) {
        let mut min_x = i64::MAX;
        let mut min_y = i64::MAX;
        let mut max_x = i64::MIN;
        let mut max_y = i64::MIN;
        let mut conf_sum = 0.0f64;
        let mut joined = String::new();

        for (i, w) in words.iter().enumerate() {
            if i > 0 {
                joined.push(' ');
            }
            joined.push_str(&w.text);
            let x0 = i64::from(w.left);
            let y0 = i64::from(w.top);
            let x1 = x0 + i64::from(w.width);
            let y1 = y0 + i64::from(w.height);
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
            conf_sum += f64::from(w.conf);
        }

        let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
            i32::try_from(min_x),
            i32::try_from(min_y),
            u32::try_from((max_x - min_x).max(1)),
            u32::try_from((max_y - min_y).max(1)),
        ) else {
            continue;
        };
        out.push(OcrLine {
            text: joined,
            rect: Rect::new(x, y, w, h),
            conf: (conf_sum / words.len() as f64) as f32,
        });
    }

    out
}

/// Map image-pixel bounding boxes from `parse_tsv` into absolute logical screen coordinates.
pub fn map_lines_to_screen(
    lines: &[OcrLine],
    capture_logical: Rect,
    img_w: u32,
    img_h: u32,
) -> Vec<OcrLine> {
    let sx = capture_logical.width.max(1) as f64 / img_w.max(1) as f64;
    let sy = capture_logical.height.max(1) as f64 / img_h.max(1) as f64;
    lines
        .iter()
        .map(|l| {
            let x = capture_logical
                .x
                .saturating_add((l.rect.x as f64 * sx).round() as i32);
            let y = capture_logical
                .y
                .saturating_add((l.rect.y as f64 * sy).round() as i32);
            let w = (l.rect.width as f64 * sx).round().max(1.0) as u32;
            let h = (l.rect.height as f64 * sy).round().max(1.0) as u32;
            OcrLine {
                text: l.text.clone(),
                rect: Rect::new(x, y, w, h),
                conf: l.conf,
            }
        })
        .collect()
}

/// Format OCR lines as `o1 "File" @120,40 38x16` within an optional token budget (`max_tokens * 4`
/// UTF-8 bytes; `0` = unlimited). Returns `(formatted_text, omitted_count)`.
pub fn format_ocr_lines(lines: &[OcrLine], max_tokens: usize) -> (String, usize) {
    if lines.is_empty() {
        return (String::new(), 0);
    }
    let budget = if max_tokens > 0 {
        max_tokens.saturating_mul(4)
    } else {
        usize::MAX
    };
    let mut out = String::new();
    let mut kept = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let entry = format!(
            "o{} {:?} @{},{} {}x{}\n",
            idx + 1,
            line.text,
            line.rect.x,
            line.rect.y,
            line.rect.width,
            line.rect.height
        );
        if out.len() + entry.len() > budget && kept > 0 {
            break;
        }
        out.push_str(&entry);
        kept += 1;
    }
    (out, lines.len() - kept)
}

/// RAII guard that unconditionally removes a temporary image file on drop.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Write `img` as a binary P6 PPM to a newly created `0600` file inside `dir`.
fn write_private_ppm(dir: &Path, img: &RgbImage) -> Result<TempFileGuard> {
    crate::activity::ensure_dir(dir)?;
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".ocr-{pid}-{seq}.ppm"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut f) => {
                let guard = TempFileGuard(path);
                let mut header = String::new();
                let _ = writeln!(header, "P6\n{} {}\n255", img.width(), img.height());
                f.write_all(header.as_bytes())
                    .context("Failed writing OCR temp PPM header")?;
                f.write_all(img.as_raw())
                    .context("Failed writing OCR temp PPM pixels")?;
                f.flush().context("Failed flushing OCR temp PPM")?;
                return Ok(guard);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed creating OCR temp file {}", path.display()));
            }
        }
    }
    bail!("Failed to allocate unique temporary file for OCR")
}

fn tesseract_binary() -> &'static str {
    if Path::new("/usr/bin/tesseract").is_file() {
        "/usr/bin/tesseract"
    } else {
        "tesseract"
    }
}

/// Run `tesseract <img> - -l eng --psm 11 tsv` on `img` and return its raw TSV stdout.
pub async fn run_tesseract_tsv(img: &RgbImage) -> Result<String> {
    run_tesseract(img, &["--psm", "11", "tsv"]).await
}

/// Run `tesseract <img> - -l eng --psm 13` (one raw line) and return its plain text: reads a
/// short label in a tight crop, such as a pill button's, that page-layout modes miss.
pub async fn run_tesseract_line(img: &RgbImage) -> Result<String> {
    Ok(run_tesseract(img, &["--psm", "13"])
        .await?
        .trim()
        .to_string())
}

async fn run_tesseract(img: &RgbImage, mode: &[&str]) -> Result<String> {
    let dir = crate::activity::state_dir();
    let img_clone = img.clone();
    let tmp = tokio::task::spawn_blocking(move || write_private_ppm(&dir, &img_clone))
        .await
        .context("OCR temp file task panicked")??;

    let mut cmd = tokio::process::Command::new(tesseract_binary());
    cmd.arg(&tmp.0)
        .arg("-")
        .args(["-l", "eng"])
        .args(mode)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            anyhow!("`tesseract` was not found. {INSTALL_HINT}")
        } else {
            anyhow!("Failed to start `tesseract`: {err}")
        }
    })?;

    let output = tokio::time::timeout(OCR_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("`tesseract` timed out after {}s", OCR_TIMEOUT.as_secs()))?
        .context("Failed waiting for `tesseract`")?;

    drop(tmp);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        if msg.contains("Failed loading language") || msg.contains("tessdata") {
            bail!("`tesseract` failed (missing `eng` language data): {msg}. {INSTALL_HINT}");
        }
        bail!(
            "`tesseract` exited with {}: {}",
            output.status,
            if msg.is_empty() { "(no stderr)" } else { msg }
        );
    }

    String::from_utf8(output.stdout).context("Invalid UTF-8 in `tesseract` TSV output")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const SAMPLE_TSV: &str = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
1\t1\t0\t0\t0\t0\t0\t0\t800\t600\t-1\t
2\t1\t1\t0\t0\t0\t20\t10\t120\t16\t-1\t
4\t1\t1\t1\t1\t0\t20\t10\t120\t16\t-1\t
5\t1\t1\t1\t1\t1\t20\t10\t38\t16\t94.5\tFile
5\t1\t1\t1\t1\t2\t68\t10\t30\t16\t88.0\tEdit
5\t1\t1\t1\t1\t3\t104\t10\t20\t16\t35.2\tnoise
5\t1\t2\t1\t1\t1\t50\t80\t42\t18\t91.0\tSave
5\t1\t2\t1\t1\t2\t98\t82\t22\t16\t72.0\tAs
5\t1\t3\t1\t1\t1\t10\t200\t15\t12\t59.9\tDropMe
5\t1\t4\t1\t1\t1\t10\t220\t25\t14\t60.0\tKeepMe
";

    #[test]
    fn parses_tsv_groups_lines_and_filters_confidence() {
        let lines = parse_tsv(SAMPLE_TSV, DEFAULT_MIN_CONF);
        assert_eq!(lines.len(), 3);

        // Line 1: "File" + "Edit", "noise" (conf 35.2) dropped.
        assert_eq!(lines[0].text, "File Edit");
        assert_eq!(lines[0].rect, Rect::new(20, 10, 78, 16));
        assert!((lines[0].conf - 91.25).abs() < 0.01);

        // Line 2: "Save" + "As", union rect spans y=80..98 (height 18), x=50..120 (width 70).
        assert_eq!(lines[1].text, "Save As");
        assert_eq!(lines[1].rect, Rect::new(50, 80, 70, 18));

        // Line 3: boundary check: 59.9 dropped, 60.0 kept.
        assert_eq!(lines[2].text, "KeepMe");
        assert_eq!(lines[2].rect, Rect::new(10, 220, 25, 14));
    }

    #[test]
    fn menu_bar_words_stay_apart_but_phrases_stay_together() {
        let texts: Vec<String> = parse_tsv_columns(SAMPLE_TSV, DEFAULT_MIN_CONF)
            .into_iter()
            .map(|l| l.text)
            .collect();
        // 10 px between 16 px high words is a space; "File Edit Search" below has wide gaps.
        assert_eq!(texts, ["File Edit", "Save As", "KeepMe"]);
        let menu = "\
5\t1\t1\t1\t1\t1\t10\t10\t24\t12\t95\tFile
5\t1\t1\t1\t1\t2\t50\t10\t24\t12\t95\tEdit
5\t1\t1\t1\t1\t3\t90\t10\t40\t12\t95\tSearch";
        assert_eq!(parse_tsv_columns(menu, DEFAULT_MIN_CONF).len(), 3);
        assert_eq!(parse_tsv(menu, DEFAULT_MIN_CONF).len(), 1);
    }

    #[test]
    fn maps_image_boxes_to_screen_coords_for_1x_and_hidpi() {
        let lines = parse_tsv(SAMPLE_TSV, DEFAULT_MIN_CONF);

        // 1x: window at (100, 30) size 800x600 captured at 800x600.
        let screen_1x = map_lines_to_screen(&lines, Rect::new(100, 30, 800, 600), 800, 600);
        assert_eq!(screen_1x[0].rect, Rect::new(120, 40, 78, 16));
        assert_eq!(screen_1x[1].rect, Rect::new(150, 110, 70, 18));

        // 2x HiDPI: window at (100, 30) size 800x600 captured at 1600x1200.
        let screen_2x = map_lines_to_screen(&lines, Rect::new(100, 30, 800, 600), 1600, 1200);
        assert_eq!(screen_2x[0].rect, Rect::new(110, 35, 39, 8));
        assert_eq!(screen_2x[1].rect, Rect::new(125, 70, 35, 9));
    }

    #[test]
    fn formats_compact_lines_and_respects_max_tokens() {
        let lines = parse_tsv(SAMPLE_TSV, DEFAULT_MIN_CONF);
        let mapped = map_lines_to_screen(&lines, Rect::new(100, 30, 800, 600), 800, 600);

        let (full, omitted) = format_ocr_lines(&mapped, 1500);
        assert_eq!(omitted, 0);
        assert_eq!(
            full,
            "o1 \"File Edit\" @120,40 78x16\no2 \"Save As\" @150,110 70x18\no3 \"KeepMe\" @110,250 25x14\n"
        );

        // Tight budget keeps at least the first line and reports omitted count.
        let (tight, omitted) = format_ocr_lines(&mapped, 10);
        assert_eq!(omitted, 2);
        assert_eq!(tight, "o1 \"File Edit\" @120,40 78x16\n");
    }

    #[test]
    fn temp_ppm_file_is_mode_0600_and_cleaned_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("ldm-ocr-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let img = RgbImage::new(4, 3);
        let path = {
            let guard = write_private_ppm(&dir, &img).unwrap();
            let mode = std::fs::metadata(&guard.0).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            guard.0.clone()
        };
        assert!(!path.exists(), "temp file must be deleted on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Render bold uppercase glyphs into an RGB image (white background, black text) and run the
    /// real `tesseract` binary to verify end-to-end OCR recognition and bounding-box accuracy.
    #[tokio::test]
    #[ignore = "requires installed tesseract + eng tessdata"]
    async fn live_tesseract_reads_rendered_text() {
        fn glyph(c: char) -> [u8; 7] {
            match c {
                'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
                'I' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x1F],
                'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
                'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
                'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
                'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
                _ => [0; 7],
            }
        }
        let mut img = RgbImage::from_pixel(500, 140, image::Rgb([255, 255, 255]));
        let scale = 6u32;
        let mut cursor_x = 40u32;
        for ch in "FILE THE".chars() {
            if ch == ' ' {
                cursor_x += 4 * scale;
                continue;
            }
            let rows = glyph(ch);
            for (ry, &bits) in rows.iter().enumerate() {
                for rx in 0..5u32 {
                    if (bits >> (4 - rx)) & 1 != 0 {
                        for dy in 0..scale {
                            for dx in 0..scale {
                                img.put_pixel(
                                    cursor_x + rx * scale + dx,
                                    45 + (ry as u32) * scale + dy,
                                    image::Rgb([0, 0, 0]),
                                );
                            }
                        }
                    }
                }
            }
            cursor_x += 7 * scale;
        }
        let tsv = run_tesseract_tsv(&img).await.unwrap();
        let lines = parse_tsv(&tsv, 50.0);
        let all_text: String = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_uppercase();
        assert!(
            all_text.contains("FILE") && all_text.contains("THE"),
            "expected FILE and THE in OCR output, got: {all_text:?} (lines={lines:?})"
        );
        assert!(lines[0].rect.x >= 35 && lines[0].rect.x <= 45);
        assert!(lines[0].rect.y >= 40 && lines[0].rect.y <= 50);
    }
}
