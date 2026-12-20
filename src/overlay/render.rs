//! Shared 2D vector and text renderer built on `tiny-skia` + `cosmic-text`.
//!
//! Used by WP1's badges and interactive Allow/Deny screen-request prompt, and structured as
//! the shared rendering engine for WP5's companion canvas (`overlay_*` tools).

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
};
use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use crate::activity::PendingPrompt;

/// Logical pixel rectangle on a layer surface (used for Wayland input regions and hit testing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl LogicalRect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= f64::from(self.x)
            && py >= f64::from(self.y)
            && px < f64::from(self.x + self.width)
            && py < f64::from(self.y + self.height)
    }
}

/// Interactive buttons on the screen-request prompt card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptButton {
    Allow,
    Deny,
}

/// Computed logical layout of a screen-request prompt surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptLayout {
    pub width: u32,
    pub height: u32,
    pub allow_rect: LogicalRect,
    pub deny_rect: LogicalRect,
    pub bar_rect: Option<LogicalRect>,
    header_y: i32,
    window_y: i32,
    reason_y: i32,
    steps_y: i32,
    bar_label_y: Option<i32>,
}

impl PromptLayout {
    pub fn hit_test(&self, x: f64, y: f64) -> Option<PromptButton> {
        if self.allow_rect.contains(x, y) {
            Some(PromptButton::Allow)
        } else if self.deny_rect.contains(x, y) {
            Some(PromptButton::Deny)
        } else {
            None
        }
    }
}

/// Reusable `cosmic-text` + `tiny-skia` renderer. Created lazily by the overlay process.
pub struct CanvasRenderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
}

impl Default for CanvasRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasRenderer {
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
        }
    }

    /// Build a rounded-rectangle vector path.
    pub fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
        let k = r * 0.552_284_8;
        let mut pb = PathBuilder::new();
        pb.move_to(x + r, y);
        pb.line_to(x + w - r, y);
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
        pb.line_to(x + w, y + h - r);
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
        pb.line_to(x + r, y + h);
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
        pb.line_to(x, y + r);
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
        pb.close();
        pb.finish()
    }

    /// Fill an anti-aliased rounded rectangle on `pixmap`.
    pub fn fill_rounded_rect(
        pixmap: &mut Pixmap,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        color: Color,
    ) {
        let Some(path) = Self::rounded_rect_path(x, y, w, h, radius) else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    /// Stroke an anti-aliased rounded rectangle on `pixmap`.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rounded_rect(
        pixmap: &mut Pixmap,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        stroke_width: f32,
        color: Color,
    ) {
        let Some(path) = Self::rounded_rect_path(x, y, w, h, radius) else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width: stroke_width,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    /// Fill an anti-aliased circle on `pixmap`.
    pub fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color) {
        let Some(path) = PathBuilder::from_circle(cx, cy, r) else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    fn build_buffer(
        &mut self,
        text: &str,
        max_w: Option<f32>,
        font_size: f32,
        line_height: f32,
        bold: bool,
    ) -> Buffer {
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, line_height));
        buffer.set_size(&mut self.font_system, max_w, None);
        let weight = if bold { Weight::BOLD } else { Weight::NORMAL };
        let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
        buffer.set_text(&mut self.font_system, text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
    }

    /// Measure `(width, height)` in logical pixels for wrapped text.
    pub fn measure_text(
        &mut self,
        text: &str,
        max_w: Option<f32>,
        font_size: f32,
        line_height: f32,
        bold: bool,
    ) -> (f32, f32) {
        let buffer = self.build_buffer(text, max_w, font_size, line_height, bold);
        let mut w: f32 = 0.0;
        let mut lines: usize = 0;
        for run in buffer.layout_runs() {
            w = w.max(run.line_w);
            lines += 1;
        }
        let h = (lines.max(1) as f32) * line_height;
        // Fallback minimum width if the host has no system fonts installed (e.g. minimal CI).
        let fallback_w = if w <= 0.5 && !text.is_empty() {
            (text.chars().count() as f32 * font_size * 0.55).min(max_w.unwrap_or(f32::MAX))
        } else {
            w
        };
        (fallback_w, h)
    }

    /// Render wrapped text onto `pixmap` at device pixel origin `(x, y)` using `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        max_w: Option<f32>,
        font_size: f32,
        line_height: f32,
        bold: bool,
        rgba: [u8; 4],
        scale: f32,
    ) {
        let s = scale.max(1.0);
        let buffer = self.build_buffer(
            text,
            max_w.map(|w| w * s),
            font_size * s,
            line_height * s,
            bold,
        );
        let ox = (x * s).round() as i32;
        let oy = (y * s).round() as i32;
        let tc = TextColor::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
        buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            tc,
            |gx, gy, gw, gh, c| {
                let a = c.a();
                if a == 0 {
                    return;
                }
                for dy in 0..gh as i32 {
                    for dx in 0..gw as i32 {
                        blend_pixel(pixmap, ox + gx + dx, oy + gy + dy, c.r(), c.g(), c.b(), a);
                    }
                }
            },
        );
    }

    /// Copy a `tiny_skia::Pixmap` (premultiplied RGBA) into a Wayland `wl_shm::Format::Argb8888`
    /// buffer (little-endian premultiplied BGRA).
    pub fn copy_pixmap_to_argb8888(pixmap: &Pixmap, dst: &mut [u8]) {
        let src = pixmap.data();
        let len = src.len().min(dst.len());
        for (s, d) in src[..len]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst[..len].as_chunks_mut::<4>().0.iter_mut())
        {
            d[0] = s[2]; // B
            d[1] = s[1]; // G
            d[2] = s[0]; // R
            d[3] = s[3]; // A
        }
    }

    /// Measure a status badge pill for `text` in logical pixels.
    pub fn measure_badge(&mut self, text: &str) -> (u32, u32) {
        let (tw, _) = self.measure_text(text, None, 13.0, 18.0, true);
        let pad_x = 14.0;
        let dot = 8.0;
        let gap = 8.0;
        let w = (pad_x * 2.0 + dot + gap + tw).ceil() as u32;
        let h = 30;
        (w.max(80), h)
    }

    /// Render a status badge pill (teal/amber/orange rounded pill, white dot, crisp text)
    /// into a Wayland ARGB8888 buffer of `width x height` device pixels at `scale`.
    pub fn render_badge(
        &mut self,
        dst: &mut [u8],
        width: u32,
        height: u32,
        scale: u32,
        rgb: [u8; 3],
        text: &str,
    ) {
        let Some(mut pixmap) = Pixmap::new(width, height) else {
            return;
        };
        let s = scale.max(1) as f32;
        let (wf, hf) = (width as f32, height as f32);
        Self::fill_rounded_rect(
            &mut pixmap,
            0.0,
            0.0,
            wf,
            hf,
            hf * 0.5,
            Color::from_rgba8(rgb[0], rgb[1], rgb[2], 245),
        );
        // Subtle light rim for visibility against both light and dark wallpapers.
        Self::stroke_rounded_rect(
            &mut pixmap,
            0.5 * s,
            0.5 * s,
            wf - s,
            hf - s,
            (hf - s) * 0.5,
            1.0 * s,
            Color::from_rgba8(255, 255, 255, 45),
        );
        // White indicator dot.
        Self::fill_circle(
            &mut pixmap,
            (14.0 + 4.0) * s,
            hf * 0.5,
            4.0 * s,
            Color::from_rgba8(255, 255, 255, 255),
        );
        // Label text.
        self.draw_text(
            &mut pixmap,
            text,
            14.0 + 8.0 + 8.0,
            6.0,
            None,
            13.0,
            18.0,
            true,
            [255, 255, 255, 255],
            s,
        );
        Self::copy_pixmap_to_argb8888(&pixmap, dst);
    }

    /// Compute logical layout and button hitboxes for the interactive Allow/Deny prompt card.
    pub fn layout_prompt(&mut self, prompt: &PendingPrompt) -> PromptLayout {
        const CARD_W: u32 = 420;
        const PAD: i32 = 16;
        const CONTENT_W: f32 = (CARD_W as i32 - PAD * 2) as f32;

        let mut y = PAD;
        let header_y = y;
        y += 22;

        let window_y = y;
        let (_, win_h) =
            self.measure_text(&prompt.window_label, Some(CONTENT_W), 12.0, 16.0, false);
        y += (win_h.ceil() as i32).min(32) + 8;

        let reason_y = y;
        let (_, reason_h) = self.measure_text(&prompt.reason, Some(CONTENT_W), 14.0, 19.0, false);
        y += (reason_h.ceil() as i32).min(96) + 10;

        let steps_y = y;
        let shown_steps = prompt.steps.len().min(6);
        let step_lines = shown_steps + usize::from(prompt.steps.len() > shown_steps);
        let steps_h = (step_lines.max(1) as i32) * 18 + 12;
        y += steps_h + 10;

        let (bar_label_y, bar_rect) = if prompt.deadline_ms.is_some() {
            let label_y = y;
            y += 18;
            let bar = LogicalRect::new(PAD, y, CARD_W as i32 - PAD * 2, 8);
            y += 8 + 12;
            (Some(label_y), Some(bar))
        } else {
            (None, None)
        };

        let btn_h = 34;
        let btn_gap = 10;
        let btn_w = (CARD_W as i32 - PAD * 2 - btn_gap) / 2;
        let allow_rect = LogicalRect::new(PAD, y, btn_w, btn_h);
        let deny_rect = LogicalRect::new(PAD + btn_w + btn_gap, y, btn_w, btn_h);
        y += btn_h + PAD;

        PromptLayout {
            width: CARD_W,
            height: y.max(140) as u32,
            allow_rect,
            deny_rect,
            bar_rect,
            header_y,
            window_y,
            reason_y,
            steps_y,
            bar_label_y,
        }
    }

    /// Render the Allow/Deny prompt card into a Wayland ARGB8888 buffer of
    /// `(layout.width * scale) x (layout.height * scale)` device pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn render_prompt(
        &mut self,
        dst: &mut [u8],
        layout: &PromptLayout,
        scale: u32,
        prompt: &PendingPrompt,
        remaining: Option<(f32, u64)>,
        hovered: Option<PromptButton>,
        border_rgb: [u8; 3],
    ) {
        let s_u = scale.max(1);
        let s = s_u as f32;
        let (bw, bh) = (layout.width * s_u, layout.height * s_u);
        let Some(mut pixmap) = Pixmap::new(bw, bh) else {
            return;
        };
        let (wf, hf) = (bw as f32, bh as f32);
        let pad = 16.0;
        let content_w = layout.width as f32 - pad * 2.0;

        // Card background + pulsing amber border.
        Self::fill_rounded_rect(
            &mut pixmap,
            1.0 * s,
            1.0 * s,
            wf - 2.0 * s,
            hf - 2.0 * s,
            12.0 * s,
            Color::from_rgba8(0x18, 0x18, 0x1B, 242),
        );
        Self::stroke_rounded_rect(
            &mut pixmap,
            1.5 * s,
            1.5 * s,
            wf - 3.0 * s,
            hf - 3.0 * s,
            11.5 * s,
            2.0 * s,
            Color::from_rgba8(border_rgb[0], border_rgb[1], border_rgb[2], 255),
        );

        // Header dot + title.
        Self::fill_circle(
            &mut pixmap,
            (pad + 5.0) * s,
            (layout.header_y as f32 + 9.0) * s,
            5.0 * s,
            Color::from_rgba8(border_rgb[0], border_rgb[1], border_rgb[2], 255),
        );
        self.draw_text(
            &mut pixmap,
            "Screen access requested",
            pad + 16.0,
            layout.header_y as f32,
            Some(content_w - 16.0),
            14.0,
            19.0,
            true,
            [0xFE, 0xF3, 0xC7, 255],
            s,
        );

        // Window label.
        self.draw_text(
            &mut pixmap,
            &prompt.window_label,
            pad,
            layout.window_y as f32,
            Some(content_w),
            12.0,
            16.0,
            false,
            [0xA1, 0xA1, 0xAA, 255],
            s,
        );

        // Reason text.
        self.draw_text(
            &mut pixmap,
            &prompt.reason,
            pad,
            layout.reason_y as f32,
            Some(content_w),
            14.0,
            19.0,
            false,
            [0xFA, 0xFA, 0xFA, 255],
            s,
        );

        // Steps box.
        let shown_steps = prompt.steps.len().min(6);
        let step_lines = shown_steps + usize::from(prompt.steps.len() > shown_steps);
        let box_h = (step_lines.max(1) as f32) * 18.0 + 12.0;
        Self::fill_rounded_rect(
            &mut pixmap,
            pad * s,
            layout.steps_y as f32 * s,
            content_w * s,
            box_h * s,
            6.0 * s,
            Color::from_rgba8(0x27, 0x27, 0x2A, 230),
        );
        let mut sy = layout.steps_y as f32 + 6.0;
        for (i, step) in prompt.steps.iter().take(shown_steps).enumerate() {
            let line = format!("{}. {step}", i + 1);
            self.draw_text(
                &mut pixmap,
                &line,
                pad + 8.0,
                sy,
                Some(content_w - 16.0),
                12.0,
                18.0,
                false,
                [0xE4, 0xE4, 0xE7, 255],
                s,
            );
            sy += 18.0;
        }
        if prompt.steps.len() > shown_steps {
            let more = format!("+{} more step(s)", prompt.steps.len() - shown_steps);
            self.draw_text(
                &mut pixmap,
                &more,
                pad + 8.0,
                sy,
                Some(content_w - 16.0),
                12.0,
                18.0,
                false,
                [0xA1, 0xA1, 0xAA, 255],
                s,
            );
        }

        // Optional draining deadline bar.
        if let (Some(label_y), Some(bar)) = (layout.bar_label_y, layout.bar_rect) {
            let (frac, secs_left) = remaining.unwrap_or((0.0, 0));
            let label = format!("Time-bound request: auto-deny in {secs_left} s");
            self.draw_text(
                &mut pixmap,
                &label,
                pad,
                label_y as f32,
                Some(content_w),
                11.5,
                16.0,
                false,
                [0xFB, 0xBF, 0x24, 255],
                s,
            );
            Self::fill_rounded_rect(
                &mut pixmap,
                bar.x as f32 * s,
                bar.y as f32 * s,
                bar.width as f32 * s,
                bar.height as f32 * s,
                4.0 * s,
                Color::from_rgba8(0x3F, 0x3F, 0x46, 255),
            );
            let fill_w = (bar.width as f32 * frac.clamp(0.0, 1.0)).max(0.0);
            if fill_w > 0.5 {
                Self::fill_rounded_rect(
                    &mut pixmap,
                    bar.x as f32 * s,
                    bar.y as f32 * s,
                    fill_w * s,
                    bar.height as f32 * s,
                    4.0 * s,
                    Color::from_rgba8(0xF5, 0x9E, 0x0B, 255),
                );
            }
        }

        // Allow & Deny buttons.
        self.draw_button(
            &mut pixmap,
            layout.allow_rect,
            "Allow",
            if hovered == Some(PromptButton::Allow) {
                [0x22, 0xC5, 0x5E, 255]
            } else {
                [0x16, 0xA3, 0x4A, 255]
            },
            s,
        );
        self.draw_button(
            &mut pixmap,
            layout.deny_rect,
            "Deny",
            if hovered == Some(PromptButton::Deny) {
                [0xDC, 0x26, 0x26, 255]
            } else {
                [0x3F, 0x3F, 0x46, 255]
            },
            s,
        );

        Self::copy_pixmap_to_argb8888(&pixmap, dst);
    }

    fn draw_button(
        &mut self,
        pixmap: &mut Pixmap,
        rect: LogicalRect,
        label: &str,
        rgba: [u8; 4],
        scale: f32,
    ) {
        Self::fill_rounded_rect(
            pixmap,
            rect.x as f32 * scale,
            rect.y as f32 * scale,
            rect.width as f32 * scale,
            rect.height as f32 * scale,
            7.0 * scale,
            Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]),
        );
        let (tw, _) = self.measure_text(label, None, 13.5, 18.0, true);
        let tx = rect.x as f32 + ((rect.width as f32 - tw) * 0.5).max(8.0);
        let ty = rect.y as f32 + (rect.height as f32 - 18.0) * 0.5;
        self.draw_text(
            pixmap,
            label,
            tx,
            ty,
            None,
            13.5,
            18.0,
            true,
            [255, 255, 255, 255],
            scale,
        );
    }
}

fn blend_pixel(pixmap: &mut Pixmap, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 || x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u32, y as u32);
    if ux >= pixmap.width() || uy >= pixmap.height() {
        return;
    }
    let idx = ((uy * pixmap.width() + ux) * 4) as usize;
    let data = pixmap.data_mut();
    if a == 255 {
        data[idx] = r;
        data[idx + 1] = g;
        data[idx + 2] = b;
        data[idx + 3] = 255;
        return;
    }
    let sa = u32::from(a);
    let inv = 255 - sa;
    let sr = (u32::from(r) * sa + 127) / 255;
    let sg = (u32::from(g) * sa + 127) / 255;
    let sb = (u32::from(b) * sa + 127) / 255;
    let dr = u32::from(data[idx]);
    let dg = u32::from(data[idx + 1]);
    let db = u32::from(data[idx + 2]);
    let da = u32::from(data[idx + 3]);
    data[idx] = (sr + (dr * inv + 127) / 255).min(255) as u8;
    data[idx + 1] = (sg + (dg * inv + 127) / 255).min(255) as u8;
    data[idx + 2] = (sb + (db * inv + 127) / 255).min(255) as u8;
    data[idx + 3] = (sa + (da * inv + 127) / 255).min(255) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_prompt(deadline_ms: Option<u64>) -> PendingPrompt {
        PendingPrompt {
            request_id: "r1".into(),
            reason: "tick 'I agree to the terms' (GTK4 has no background route)".into(),
            window_label: "gtk4_app — Account signup".into(),
            steps: vec![
                "click chk \"I agree\"".into(),
                "click btn \"Create account\"".into(),
            ],
            created_ms: 1000,
            deadline_ms,
            daemon_pid: 42,
        }
    }

    #[test]
    fn prompt_layout_places_non_overlapping_buttons_and_hit_tests() {
        let mut r = CanvasRenderer::new();
        let layout = r.layout_prompt(&sample_prompt(Some(6000)));
        assert_eq!(layout.width, 420);
        assert!(layout.height >= 180);
        assert!(layout.bar_rect.is_some());
        // Buttons do not overlap and stay inside the surface bounds.
        assert!(layout.allow_rect.x + layout.allow_rect.width < layout.deny_rect.x);
        assert!(layout.deny_rect.x + layout.deny_rect.width <= layout.width as i32);
        assert!(layout.allow_rect.y + layout.allow_rect.height <= layout.height as i32);

        let ax = f64::from(layout.allow_rect.x + layout.allow_rect.width / 2);
        let ay = f64::from(layout.allow_rect.y + layout.allow_rect.height / 2);
        let dx = f64::from(layout.deny_rect.x + layout.deny_rect.width / 2);
        let dy = f64::from(layout.deny_rect.y + layout.deny_rect.height / 2);
        assert_eq!(layout.hit_test(ax, ay), Some(PromptButton::Allow));
        assert_eq!(layout.hit_test(dx, dy), Some(PromptButton::Deny));
        assert_eq!(layout.hit_test(10.0, 10.0), None);
    }

    #[test]
    fn prompt_and_badge_render_non_empty_argb8888_pixels() {
        let mut r = CanvasRenderer::new();
        let prompt = sample_prompt(Some(6000));
        let layout = r.layout_prompt(&prompt);
        let mut buf = vec![0u8; (layout.width * layout.height * 4) as usize];
        r.render_prompt(
            &mut buf,
            &layout,
            1,
            &prompt,
            Some((0.6, 3)),
            Some(PromptButton::Allow),
            [0xF5, 0x9E, 0x0B],
        );
        // Corners outside rounded rect are transparent; interior is opaque.
        assert_eq!(buf[3], 0);
        let center_idx = (((layout.height / 2) * layout.width + (layout.width / 2)) * 4) as usize;
        assert!(buf[center_idx + 3] > 200);

        let (bw, bh) = r.measure_badge("Agent using your screen: 3 s");
        let mut bbuf = vec![0u8; (bw * bh * 4) as usize];
        r.render_badge(
            &mut bbuf,
            bw,
            bh,
            1,
            [0xEA, 0x58, 0x0C],
            "Agent using your screen: 3 s",
        );
        assert_eq!(bbuf[3], 0);
        let mid = (((bh / 2) * bw + (bw / 2)) * 4) as usize;
        assert!(bbuf[mid + 3] > 200);
    }
}
