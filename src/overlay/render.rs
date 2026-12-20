//! Shared 2D vector and text renderer built on `tiny-skia` + `cosmic-text`.
//!
//! Used by WP1's badges and interactive Allow/Deny screen-request prompt, and structured as
//! the shared rendering engine for WP5's companion canvas (`overlay_*` tools).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, Style, SwashCache,
    Weight,
};
use image::{ImageFormat, ImageReader, Limits};
use std::io::Cursor;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform,
};

use crate::activity::PendingPrompt;
use crate::overlay::protocol::{
    BubbleSpec, BubbleStatus, DrawShape, DrawSpec, ImageSpec, TextSpec,
};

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

/// Interactive buttons on a companion-canvas surface (`overlay_bubble`, dismissable cards).
/// Completely separate from [`PromptButton`] so canvas clicks can never reach `ScreenRequestManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasButton {
    Dismiss,
    Stop,
    Choice(usize),
}

/// Computed logical layout and interactive button regions for a companion-canvas surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasLayout {
    pub width: u32,
    pub height: u32,
    /// Desktop logical origin for geometry-defined annotations (`overlay_draw`); `(0, 0)` for cards.
    pub origin: (i32, i32),
    pub buttons: Vec<(LogicalRect, CanvasButton)>,
    pub agent_tag_rect: LogicalRect,
    pub body_y: i32,
    pub body_max_h: i32,
}

impl CanvasLayout {
    pub fn hit_test(&self, x: f64, y: f64) -> Option<CanvasButton> {
        self.buttons
            .iter()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, btn)| *btn)
    }

    pub fn input_rects(&self) -> impl Iterator<Item = LogicalRect> + '_ {
        self.buttons.iter().map(|(r, _)| *r)
    }
}

/// Companion-canvas cool accent RGB by bubble status. Never amber/orange so canvas items
/// cannot visually imitate a WP1 screen-request prompt.
pub fn bubble_accent_rgb(status: Option<BubbleStatus>) -> [u8; 3] {
    match status {
        None | Some(BubbleStatus::Speaking) => [0x38, 0xBD, 0xF8], // sky
        Some(BubbleStatus::Thinking) => [0x81, 0x8C, 0xF8],        // indigo
        Some(BubbleStatus::Acting) => [0x2D, 0xD4, 0xBF],          // teal
        Some(BubbleStatus::Asking) => [0xA7, 0x8B, 0xFA],          // violet
    }
}

/// Label rendered in the mandatory agent-content pill on every companion canvas surface.
pub const CANVAS_AGENT_TAG: &str = "agent";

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

    /// Compute logical layout and clickable button rects for an `overlay_bubble` surface.
    pub fn layout_bubble(&mut self, spec: &BubbleSpec) -> CanvasLayout {
        const CARD_W: u32 = 360;
        const PAD: i32 = 14;
        const HEADER_H: i32 = 22;
        const MAX_BODY_H: i32 = 340;
        const CONTENT_W: f32 = (CARD_W as i32 - PAD * 2) as f32;

        let mut buttons = Vec::new();
        let agent_tag_rect = LogicalRect::new(PAD, PAD, 46, 18);
        let dismiss_rect = LogicalRect::new(CARD_W as i32 - PAD - 22, PAD - 2, 22, 22);
        buttons.push((dismiss_rect, CanvasButton::Dismiss));

        let mut y = PAD + HEADER_H + 8;
        let body_y = y;
        let (_, raw_body_h) = self.measure_text(&spec.text, Some(CONTENT_W), 13.5, 19.0, false);
        let body_h = (raw_body_h.ceil() as i32).clamp(19, MAX_BODY_H);
        y += body_h + 10;

        if !spec.choices.is_empty() || spec.show_stop {
            let btn_h = 30;
            let gap = 8;
            let max_x = CARD_W as i32 - PAD;
            let mut cx = PAD;
            for (idx, label) in spec.choices.iter().enumerate() {
                let (tw, _) = self.measure_text(label, None, 12.5, 16.0, true);
                let bw = (tw.ceil() as i32 + 24).clamp(64, max_x - PAD);
                if cx > PAD && cx + bw > max_x {
                    cx = PAD;
                    y += btn_h + gap;
                }
                buttons.push((
                    LogicalRect::new(cx, y, bw, btn_h),
                    CanvasButton::Choice(idx),
                ));
                cx += bw + gap;
            }
            if spec.show_stop {
                let stop_w = 68;
                if cx > PAD && cx + stop_w > max_x {
                    cx = PAD;
                    y += btn_h + gap;
                }
                let sx = if cx == PAD {
                    max_x - stop_w
                } else {
                    cx.max(max_x - stop_w)
                };
                buttons.push((LogicalRect::new(sx, y, stop_w, btn_h), CanvasButton::Stop));
            }
            y += btn_h + PAD;
        } else {
            y += PAD - 6;
        }

        CanvasLayout {
            width: CARD_W,
            height: y.max(76) as u32,
            origin: (0, 0),
            buttons,
            agent_tag_rect,
            body_y,
            body_max_h: body_h,
        }
    }

    /// Parse lightweight markdown spans (`**bold**`, `*italic*`, `` `code` ``, `# heading`,
    /// `- bullet`) into owned `(text, bold, italic, mono)` segments for `cosmic-text` rich layout.
    pub fn parse_markdown_spans(input: &str) -> Vec<(String, bool, bool, bool)> {
        let mut out = Vec::new();
        for (line_idx, raw_line) in input.lines().enumerate() {
            if line_idx > 0 {
                out.push(("\n".to_string(), false, false, false));
            }
            let trimmed = raw_line.trim_start();
            if let Some(h) = trimmed
                .strip_prefix("### ")
                .or_else(|| trimmed.strip_prefix("## "))
                .or_else(|| trimmed.strip_prefix("# "))
            {
                out.push((h.to_string(), true, false, false));
                continue;
            }
            let line = if let Some(item) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
            {
                out.push(("• ".to_string(), true, false, false));
                item
            } else {
                raw_line
            };

            let chars: Vec<char> = line.chars().collect();
            let mut i = 0;
            let mut plain = String::new();
            let flush = |plain: &mut String, out: &mut Vec<(String, bool, bool, bool)>| {
                if !plain.is_empty() {
                    out.push((std::mem::take(plain), false, false, false));
                }
            };
            while i < chars.len() {
                // Inline code: `...`
                if chars[i] == '`'
                    && let Some(end) = chars[i + 1..].iter().position(|&c| c == '`')
                    && end > 0
                {
                    flush(&mut plain, &mut out);
                    let s: String = chars[i + 1..i + 1 + end].iter().collect();
                    out.push((s, false, false, true));
                    i += end + 2;
                    continue;
                }
                // Bold: **...**
                if i + 1 < chars.len()
                    && chars[i] == '*'
                    && chars[i + 1] == '*'
                    && let Some(end) = chars[i + 2..].windows(2).position(|w| w == ['*', '*'])
                    && end > 0
                {
                    flush(&mut plain, &mut out);
                    let s: String = chars[i + 2..i + 2 + end].iter().collect();
                    out.push((s, true, false, false));
                    i += end + 4;
                    continue;
                }
                // Italic: *...*
                if chars[i] == '*'
                    && let Some(end) = chars[i + 1..].iter().position(|&c| c == '*')
                    && end > 0
                {
                    flush(&mut plain, &mut out);
                    let s: String = chars[i + 1..i + 1 + end].iter().collect();
                    out.push((s, false, true, false));
                    i += end + 2;
                    continue;
                }
                plain.push(chars[i]);
                i += 1;
            }
            flush(&mut plain, &mut out);
        }
        if out.is_empty() {
            out.push((" ".to_string(), false, false, false));
        }
        out
    }

    fn build_markdown_buffer(
        &mut self,
        text: &str,
        max_w: f32,
        font_size: f32,
        line_height: f32,
    ) -> Buffer {
        let parsed = Self::parse_markdown_spans(text);
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, line_height));
        buffer.set_size(&mut self.font_system, Some(max_w), None);
        let default_attrs = Attrs::new()
            .family(Family::SansSerif)
            .color(TextColor::rgba(0xF1, 0xF5, 0xF9, 255));
        let spans: Vec<(&str, Attrs<'_>)> = parsed
            .iter()
            .map(|(s, bold, italic, mono)| {
                let mut a = default_attrs.clone();
                if *bold {
                    a = a
                        .weight(Weight::BOLD)
                        .color(TextColor::rgba(0xFF, 0xFF, 0xFF, 255));
                }
                if *italic {
                    a = a.style(Style::Italic);
                }
                if *mono {
                    a = a
                        .family(Family::Monospace)
                        .color(TextColor::rgba(0x7D, 0xD3, 0xFC, 255));
                }
                (s.as_str(), a)
            })
            .collect();
        buffer.set_rich_text(
            &mut self.font_system,
            spans,
            &default_attrs,
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
    }

    /// Compute logical layout for an `overlay_text` markdown card.
    pub fn layout_text_card(&mut self, spec: &TextSpec) -> CanvasLayout {
        const PAD: i32 = 14;
        const HEADER_H: i32 = 22;
        const MAX_BODY_H: i32 = 420;
        let card_w = spec.max_width.clamp(160, 800);
        let content_w = (card_w as i32 - PAD * 2).max(80) as f32;

        let agent_tag_rect = LogicalRect::new(PAD, PAD, 46, 18);
        let dismiss_rect = LogicalRect::new(card_w as i32 - PAD - 22, PAD - 2, 22, 22);
        let body_y = PAD + HEADER_H + 8;

        let buf = self.build_markdown_buffer(&spec.text, content_w, 13.5, 19.5);
        let lines = buf.layout_runs().count().max(1);
        let body_h = ((lines as f32 * 19.5).ceil() as i32).clamp(20, MAX_BODY_H);
        let total_h = (body_y + body_h + PAD).max(76) as u32;

        CanvasLayout {
            width: card_w,
            height: total_h,
            origin: (0, 0),
            buttons: vec![(dismiss_rect, CanvasButton::Dismiss)],
            agent_tag_rect,
            body_y,
            body_max_h: body_h,
        }
    }

    /// Render an `overlay_text` floating markdown card into a Wayland ARGB8888 buffer.
    pub fn render_text_card(
        &mut self,
        dst: &mut [u8],
        layout: &CanvasLayout,
        scale: u32,
        spec: &TextSpec,
        hovered: Option<CanvasButton>,
    ) {
        let s_u = scale.max(1);
        let s = s_u as f32;
        let (bw, bh) = (layout.width * s_u, layout.height * s_u);
        let Some(mut pixmap) = Pixmap::new(bw, bh) else {
            return;
        };
        let (wf, hf) = (bw as f32, bh as f32);
        let pad = 14.0;
        let content_w = (layout.width as f32 - pad * 2.0).max(80.0);
        let accent = [0x38, 0xBD, 0xF8];

        Self::fill_rounded_rect(
            &mut pixmap,
            1.0 * s,
            1.0 * s,
            wf - 2.0 * s,
            hf - 2.0 * s,
            12.0 * s,
            Color::from_rgba8(0x1B, 0x23, 0x32, 242),
        );
        Self::stroke_rounded_rect(
            &mut pixmap,
            1.5 * s,
            1.5 * s,
            wf - 3.0 * s,
            hf - 3.0 * s,
            11.5 * s,
            1.5 * s,
            Color::from_rgba8(accent[0], accent[1], accent[2], 200),
        );

        self.draw_agent_tag(&mut pixmap, layout.agent_tag_rect, s);
        if spec.pinned {
            self.draw_text(
                &mut pixmap,
                "pinned",
                (layout.agent_tag_rect.x + layout.agent_tag_rect.width + 8) as f32,
                layout.agent_tag_rect.y as f32 + 2.0,
                None,
                10.5,
                14.0,
                false,
                [0x94, 0xA3, 0xB8, 255],
                s,
            );
        }

        // Rich markdown body.
        let buffer = self.build_markdown_buffer(&spec.text, content_w * s, 13.5 * s, 19.5 * s);
        let ox = (pad * s).round() as i32;
        let oy = (layout.body_y as f32 * s).round() as i32;
        let y_limit = ((layout.body_y + layout.body_max_h) as f32 * s).ceil() as i32;
        let fallback_color = TextColor::rgba(0xF1, 0xF5, 0xF9, 255);
        buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            fallback_color,
            |gx, gy, gw, gh, c| {
                let a = c.a();
                if a == 0 {
                    return;
                }
                for dy in 0..gh as i32 {
                    let py = oy + gy + dy;
                    if py >= y_limit {
                        continue;
                    }
                    for dx in 0..gw as i32 {
                        blend_pixel(&mut pixmap, ox + gx + dx, py, c.r(), c.g(), c.b(), a);
                    }
                }
            },
        );

        // Dismiss [×] button.
        if let Some(&(rect, _)) = layout
            .buttons
            .iter()
            .find(|(_, b)| *b == CanvasButton::Dismiss)
        {
            self.draw_dismiss_button(&mut pixmap, rect, hovered == Some(CanvasButton::Dismiss), s);
        }

        Self::copy_pixmap_to_argb8888(&pixmap, dst);
    }

    /// Compute logical layout for an `overlay_image` card.
    pub fn layout_image_card(&mut self, spec: &ImageSpec) -> CanvasLayout {
        const PAD: i32 = 12;
        const HEADER_H: i32 = 22;
        let img_w = spec.image_width.clamp(32, 1280);
        let img_h = spec.image_height.clamp(32, 1024);
        let card_w = (img_w + (PAD * 2) as u32).max(160);
        let agent_tag_rect = LogicalRect::new(PAD, PAD, 46, 18);
        let dismiss_rect = LogicalRect::new(card_w as i32 - PAD - 22, PAD - 2, 22, 22);
        let body_y = PAD + HEADER_H + 8;

        let caption_h = if let Some(cap) = &spec.caption {
            let content_w = (card_w as i32 - PAD * 2) as f32;
            let (_, ch) = self.measure_text(cap, Some(content_w), 12.0, 16.5, false);
            (ch.ceil() as i32).min(68) + 8
        } else {
            0
        };
        let total_h = body_y as u32 + img_h + caption_h as u32 + PAD as u32;

        CanvasLayout {
            width: card_w,
            height: total_h,
            origin: (0, 0),
            buttons: vec![(dismiss_rect, CanvasButton::Dismiss)],
            agent_tag_rect,
            body_y,
            body_max_h: img_h as i32,
        }
    }

    /// Render an `overlay_image` card (decoded from validated base64 PNG) into ARGB8888.
    pub fn render_image_card(
        &mut self,
        dst: &mut [u8],
        layout: &CanvasLayout,
        scale: u32,
        spec: &ImageSpec,
        hovered: Option<CanvasButton>,
    ) {
        let s_u = scale.max(1);
        let s = s_u as f32;
        let (bw, bh) = (layout.width * s_u, layout.height * s_u);
        let Some(mut pixmap) = Pixmap::new(bw, bh) else {
            return;
        };
        let (wf, hf) = (bw as f32, bh as f32);
        let pad = 12.0;

        Self::fill_rounded_rect(
            &mut pixmap,
            1.0 * s,
            1.0 * s,
            wf - 2.0 * s,
            hf - 2.0 * s,
            12.0 * s,
            Color::from_rgba8(0x1B, 0x23, 0x32, 242),
        );
        Self::stroke_rounded_rect(
            &mut pixmap,
            1.5 * s,
            1.5 * s,
            wf - 3.0 * s,
            hf - 3.0 * s,
            11.5 * s,
            1.5 * s,
            Color::from_rgba8(0x38, 0xBD, 0xF8, 200),
        );
        self.draw_agent_tag(&mut pixmap, layout.agent_tag_rect, s);
        if spec.pinned {
            self.draw_text(
                &mut pixmap,
                "pinned",
                (layout.agent_tag_rect.x + layout.agent_tag_rect.width + 8) as f32,
                layout.agent_tag_rect.y as f32 + 2.0,
                None,
                10.5,
                14.0,
                false,
                [0x94, 0xA3, 0xB8, 255],
                s,
            );
        }

        // Decode PNG bytes with strict limits and blit onto pixmap at `(pad, body_y)`.
        if let Ok(raw) = BASE64.decode(&spec.png_base64) {
            let mut reader = ImageReader::with_format(Cursor::new(raw), ImageFormat::Png);
            let mut lim = Limits::default();
            lim.max_image_width = Some(2048);
            lim.max_image_height = Some(2048);
            lim.max_alloc = Some(32 * 1024 * 1024);
            reader.limits(lim);
            if let Ok(decoded) = reader.decode() {
                let rgba = decoded.to_rgba8();
                let (iw, ih) = rgba.dimensions();
                let dst_w = spec.image_width * s_u;
                let dst_h = spec.image_height * s_u;
                let ox = (pad * s).round() as i32;
                let oy = (layout.body_y as f32 * s).round() as i32;
                for py in 0..dst_h {
                    let sy = ((py as u64 * u64::from(ih)) / u64::from(dst_h.max(1)))
                        .min(u64::from(ih.saturating_sub(1))) as u32;
                    for px in 0..dst_w {
                        let sx = ((px as u64 * u64::from(iw)) / u64::from(dst_w.max(1)))
                            .min(u64::from(iw.saturating_sub(1)))
                            as u32;
                        let p = rgba.get_pixel(sx, sy).0;
                        blend_pixel(
                            &mut pixmap,
                            ox + px as i32,
                            oy + py as i32,
                            p[0],
                            p[1],
                            p[2],
                            p[3],
                        );
                    }
                }
            }
        }

        if let Some(cap) = &spec.caption {
            let cap_y = layout.body_y as f32 + spec.image_height as f32 + 8.0;
            self.draw_text_clipped(
                &mut pixmap,
                cap,
                pad,
                cap_y,
                Some(layout.width as f32 - pad * 2.0),
                68.0,
                12.0,
                16.5,
                false,
                [0xCB, 0xD5, 0xE1, 255],
                s,
            );
        }

        if let Some(&(rect, _)) = layout
            .buttons
            .iter()
            .find(|(_, b)| *b == CanvasButton::Dismiss)
        {
            self.draw_dismiss_button(&mut pixmap, rect, hovered == Some(CanvasButton::Dismiss), s);
        }

        Self::copy_pixmap_to_argb8888(&pixmap, dst);
    }

    /// Compute tight bounding box and click-through layout for an `overlay_draw` annotation.
    pub fn layout_draw(&mut self, spec: &DrawSpec) -> CanvasLayout {
        const PAD: i32 = 16;
        const TAG_H: i32 = 20;
        const TAG_GAP: i32 = 6;
        let label_text = match &spec.label {
            Some(l) if !l.is_empty() => format!("{CANVAS_AGENT_TAG} · {l}"),
            _ => CANVAS_AGENT_TAG.to_string(),
        };
        let (lw, _) = self.measure_text(&label_text, None, 11.0, 15.0, true);
        let tag_w = (lw.ceil() as i32 + 16).clamp(52, 320);

        let (min_x, min_y, max_x, max_y) = match spec.shape {
            DrawShape::Point { x, y } => (x - 16, y - 16, x + 16, y + 16),
            DrawShape::Box {
                x,
                y,
                width,
                height,
            } => (x, y, x + width as i32, y + height as i32),
            DrawShape::Circle { x, y, radius } => {
                let r = radius as i32;
                (x - r, y - r, x + r, y + r)
            }
            DrawShape::Arrow { x1, y1, x2, y2 } => (
                x1.min(x2) - 12,
                y1.min(y2) - 12,
                x1.max(x2) + 12,
                y1.max(y2) + 12,
            ),
        };

        let origin_x = (min_x - PAD).max(0);
        let origin_y = (min_y - PAD - TAG_H - TAG_GAP).max(0);
        let raw_w = (max_x + PAD - origin_x).max(tag_w + PAD * 2);
        let raw_h = (max_y + PAD - origin_y).max(TAG_H + PAD * 2 + 16);
        let width = raw_w.clamp(64, 1280) as u32;
        let height = raw_h.clamp(48, 960) as u32;

        let tag_x = (min_x - origin_x).clamp(4, (width as i32 - tag_w - 4).max(4));
        let tag_y =
            (min_y - origin_y - TAG_H - TAG_GAP).clamp(4, (height as i32 - TAG_H - 4).max(4));

        CanvasLayout {
            width,
            height,
            origin: (origin_x, origin_y),
            // Click-through: zero interactive buttons.
            buttons: Vec::new(),
            agent_tag_rect: LogicalRect::new(tag_x, tag_y, tag_w, TAG_H),
            body_y: 0,
            body_max_h: height as i32,
        }
    }

    /// Render a click-through `overlay_draw` annotation (point / box / circle / arrow +
    /// mandatory `"agent"` pill tag and optional label) into ARGB8888.
    pub fn render_draw(
        &mut self,
        dst: &mut [u8],
        layout: &CanvasLayout,
        scale: u32,
        spec: &DrawSpec,
    ) {
        let s_u = scale.max(1);
        let s = s_u as f32;
        let (bw, bh) = (layout.width * s_u, layout.height * s_u);
        let Some(mut pixmap) = Pixmap::new(bw, bh) else {
            return;
        };
        let (ox, oy) = layout.origin;
        let [r, g, b] = spec.rgb;
        let stroke_color = Color::from_rgba8(r, g, b, 240);
        let fill_color = Color::from_rgba8(r, g, b, 34);

        let mut stroke_paint = Paint::default();
        stroke_paint.set_color(stroke_color);
        stroke_paint.anti_alias = true;
        let stroke = Stroke {
            width: 3.0 * s,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };

        match spec.shape {
            DrawShape::Point { x, y } => {
                let cx = (x - ox) as f32 * s;
                let cy = (y - oy) as f32 * s;
                Self::fill_circle(
                    &mut pixmap,
                    cx,
                    cy,
                    14.0 * s,
                    Color::from_rgba8(r, g, b, 55),
                );
                if let Some(ring) = PathBuilder::from_circle(cx, cy, 10.0 * s) {
                    pixmap.stroke_path(&ring, &stroke_paint, &stroke, Transform::identity(), None);
                }
                Self::fill_circle(
                    &mut pixmap,
                    cx,
                    cy,
                    4.5 * s,
                    Color::from_rgba8(255, 255, 255, 255),
                );
            }
            DrawShape::Box {
                x,
                y,
                width,
                height,
            } => {
                let lx = (x - ox) as f32 * s;
                let ly = (y - oy) as f32 * s;
                let lw = width as f32 * s;
                let lh = height as f32 * s;
                Self::fill_rounded_rect(&mut pixmap, lx, ly, lw, lh, 6.0 * s, fill_color);
                Self::stroke_rounded_rect(
                    &mut pixmap,
                    lx,
                    ly,
                    lw,
                    lh,
                    6.0 * s,
                    3.0 * s,
                    stroke_color,
                );
            }
            DrawShape::Circle { x, y, radius } => {
                let cx = (x - ox) as f32 * s;
                let cy = (y - oy) as f32 * s;
                let rad = radius as f32 * s;
                Self::fill_circle(&mut pixmap, cx, cy, rad, fill_color);
                if let Some(circle) = PathBuilder::from_circle(cx, cy, rad) {
                    pixmap.stroke_path(
                        &circle,
                        &stroke_paint,
                        &stroke,
                        Transform::identity(),
                        None,
                    );
                }
            }
            DrawShape::Arrow { x1, y1, x2, y2 } => {
                let sx1 = (x1 - ox) as f32 * s;
                let sy1 = (y1 - oy) as f32 * s;
                let sx2 = (x2 - ox) as f32 * s;
                let sy2 = (y2 - oy) as f32 * s;
                let dx = sx2 - sx1;
                let dy = sy2 - sy1;
                let len = (dx * dx + dy * dy).sqrt().max(1.0);
                let ux = dx / len;
                let uy = dy / len;
                let head_len = (12.0 * s).min(len * 0.45);
                let head_w = 7.0 * s;
                let bx = sx2 - ux * head_len;
                let by = sy2 - uy * head_len;

                let mut pb = PathBuilder::new();
                pb.move_to(sx1, sy1);
                pb.line_to(bx, by);
                if let Some(shaft) = pb.finish() {
                    pixmap.stroke_path(&shaft, &stroke_paint, &stroke, Transform::identity(), None);
                }
                let mut hb = PathBuilder::new();
                hb.move_to(sx2, sy2);
                hb.line_to(bx - uy * head_w, by + ux * head_w);
                hb.line_to(bx + uy * head_w, by - ux * head_w);
                hb.close();
                if let Some(head) = hb.finish() {
                    pixmap.fill_path(
                        &head,
                        &stroke_paint,
                        FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
            }
        }

        // Mandatory "agent" tag pill (with optional label right beside it).
        let tag = layout.agent_tag_rect;
        Self::fill_rounded_rect(
            &mut pixmap,
            tag.x as f32 * s,
            tag.y as f32 * s,
            tag.width as f32 * s,
            tag.height as f32 * s,
            9.0 * s,
            Color::from_rgba8(0x0F, 0x17, 0x2A, 232),
        );
        Self::stroke_rounded_rect(
            &mut pixmap,
            tag.x as f32 * s,
            tag.y as f32 * s,
            tag.width as f32 * s,
            tag.height as f32 * s,
            9.0 * s,
            1.2 * s,
            Color::from_rgba8(r, g, b, 210),
        );
        let pill_text = match &spec.label {
            Some(l) if !l.is_empty() => format!("{CANVAS_AGENT_TAG} · {l}"),
            _ => CANVAS_AGENT_TAG.to_string(),
        };
        self.draw_text(
            &mut pixmap,
            &pill_text,
            tag.x as f32 + 8.0,
            tag.y as f32 + 2.5,
            Some((tag.width - 14) as f32),
            11.0,
            15.0,
            true,
            [0xE2, 0xE8, 0xF0, 255],
            s,
        );

        Self::copy_pixmap_to_argb8888(&pixmap, dst);
    }

    fn draw_dismiss_button(
        &mut self,
        pixmap: &mut Pixmap,
        rect: LogicalRect,
        is_hover: bool,
        scale: f32,
    ) {
        let bg = if is_hover {
            [0x47, 0x55, 0x69, 255]
        } else {
            [0x2B, 0x36, 0x4B, 220]
        };
        Self::fill_rounded_rect(
            pixmap,
            rect.x as f32 * scale,
            rect.y as f32 * scale,
            rect.width as f32 * scale,
            rect.height as f32 * scale,
            6.0 * scale,
            Color::from_rgba8(bg[0], bg[1], bg[2], bg[3]),
        );
        self.draw_text(
            pixmap,
            "×",
            rect.x as f32 + 6.0,
            rect.y as f32 + 1.0,
            None,
            14.0,
            18.0,
            true,
            [0xCB, 0xD5, 0xE1, 255],
            scale,
        );
    }

    /// Render the mandatory small `"agent"` pill tag onto `pixmap` at logical `rect`.
    pub fn draw_agent_tag(&mut self, pixmap: &mut Pixmap, rect: LogicalRect, scale: f32) {
        Self::fill_rounded_rect(
            pixmap,
            rect.x as f32 * scale,
            rect.y as f32 * scale,
            rect.width as f32 * scale,
            rect.height as f32 * scale,
            9.0 * scale,
            Color::from_rgba8(0x0C, 0x4A, 0x6E, 235),
        );
        Self::stroke_rounded_rect(
            pixmap,
            rect.x as f32 * scale,
            rect.y as f32 * scale,
            rect.width as f32 * scale,
            rect.height as f32 * scale,
            9.0 * scale,
            1.0 * scale,
            Color::from_rgba8(0x38, 0xBD, 0xF8, 160),
        );
        self.draw_text(
            pixmap,
            CANVAS_AGENT_TAG,
            rect.x as f32 + 7.0,
            rect.y as f32 + 2.0,
            None,
            10.5,
            14.0,
            true,
            [0xBA, 0xE6, 0xFD, 255],
            scale,
        );
    }

    /// Render an `overlay_bubble` surface into a Wayland ARGB8888 buffer.
    /// Styled in cool slate/sky-indigo tones with a mandatory `"agent"` pill tag so it is
    /// visually distinct from WP1's pulsing amber screen-request prompt.
    pub fn render_bubble(
        &mut self,
        dst: &mut [u8],
        layout: &CanvasLayout,
        scale: u32,
        spec: &BubbleSpec,
        hovered: Option<CanvasButton>,
    ) {
        let s_u = scale.max(1);
        let s = s_u as f32;
        let (bw, bh) = (layout.width * s_u, layout.height * s_u);
        let Some(mut pixmap) = Pixmap::new(bw, bh) else {
            return;
        };
        let (wf, hf) = (bw as f32, bh as f32);
        let pad = 14.0;
        let content_w = layout.width as f32 - pad * 2.0;
        let accent = bubble_accent_rgb(spec.status);

        // Cool slate-navy card fill + subtle non-amber accent border.
        Self::fill_rounded_rect(
            &mut pixmap,
            1.0 * s,
            1.0 * s,
            wf - 2.0 * s,
            hf - 2.0 * s,
            14.0 * s,
            Color::from_rgba8(0x1B, 0x23, 0x32, 242),
        );
        Self::stroke_rounded_rect(
            &mut pixmap,
            1.5 * s,
            1.5 * s,
            wf - 3.0 * s,
            hf - 3.0 * s,
            13.5 * s,
            1.5 * s,
            Color::from_rgba8(accent[0], accent[1], accent[2], 210),
        );

        // Mandatory "agent" tag pill.
        self.draw_agent_tag(&mut pixmap, layout.agent_tag_rect, s);

        // Optional status dot + label beside the "agent" tag.
        if let Some(status) = spec.status {
            let sx = (layout.agent_tag_rect.x + layout.agent_tag_rect.width + 10) as f32;
            let sy = layout.agent_tag_rect.y as f32 + 9.0;
            Self::fill_circle(
                &mut pixmap,
                sx * s,
                sy * s,
                4.0 * s,
                Color::from_rgba8(accent[0], accent[1], accent[2], 255),
            );
            self.draw_text(
                &mut pixmap,
                status.as_str(),
                sx + 8.0,
                layout.agent_tag_rect.y as f32 + 1.0,
                Some(content_w - 96.0),
                11.5,
                16.0,
                false,
                [0x94, 0xA3, 0xB8, 255],
                s,
            );
        }

        // Body text (clipped vertically to body_max_h so long text never overflows buttons).
        self.draw_text_clipped(
            &mut pixmap,
            &spec.text,
            pad,
            layout.body_y as f32,
            Some(content_w),
            layout.body_max_h as f32,
            13.5,
            19.0,
            false,
            [0xF1, 0xF5, 0xF9, 255],
            s,
        );

        // Interactive buttons: [×] dismiss, choice pills, and optional [Stop].
        for &(rect, btn) in &layout.buttons {
            let is_hover = hovered == Some(btn);
            match btn {
                CanvasButton::Dismiss => {
                    self.draw_dismiss_button(&mut pixmap, rect, is_hover, s);
                }
                CanvasButton::Stop => {
                    let bg = if is_hover {
                        [0xE1, 0x1D, 0x48, 255]
                    } else {
                        [0xBE, 0x12, 0x3C, 255]
                    };
                    self.draw_button(&mut pixmap, rect, "Stop", bg, s);
                }
                CanvasButton::Choice(idx) => {
                    if let Some(label) = spec.choices.get(idx) {
                        let bg = if is_hover {
                            [0x3B, 0x4D, 0x6B, 255]
                        } else {
                            [0x2E, 0x3B, 0x52, 255]
                        };
                        self.draw_button(&mut pixmap, rect, label, bg, s);
                        Self::stroke_rounded_rect(
                            &mut pixmap,
                            rect.x as f32 * s,
                            rect.y as f32 * s,
                            rect.width as f32 * s,
                            rect.height as f32 * s,
                            7.0 * s,
                            1.0 * s,
                            Color::from_rgba8(accent[0], accent[1], accent[2], 110),
                        );
                    }
                }
            }
        }

        Self::copy_pixmap_to_argb8888(&pixmap, dst);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_clipped(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        max_w: Option<f32>,
        max_h: f32,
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
        let y_limit = ((y + max_h) * s).ceil() as i32;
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
                    let py = oy + gy + dy;
                    if py >= y_limit {
                        continue;
                    }
                    for dx in 0..gw as i32 {
                        blend_pixel(pixmap, ox + gx + dx, py, c.r(), c.g(), c.b(), a);
                    }
                }
            },
        );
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

    #[test]
    fn bubble_layout_and_style_distinct_from_screen_prompt() {
        let mut r = CanvasRenderer::new();
        // Verify no bubble status produces WP1's amber/orange border colours.
        for status in [
            None,
            Some(BubbleStatus::Thinking),
            Some(BubbleStatus::Speaking),
            Some(BubbleStatus::Acting),
            Some(BubbleStatus::Asking),
        ] {
            let rgb = bubble_accent_rgb(status);
            // WP1 amber is high-R, mid-G, low-B (#F59E0B / #D97706); companion canvas uses cool hues (high B).
            assert!(
                rgb[2] > rgb[0],
                "bubble accent for {status:?} must be cool-toned, not amber: {rgb:?}"
            );
        }

        let spec = BubbleSpec {
            text: "Hello from the companion canvas".into(),
            streaming: false,
            status: Some(BubbleStatus::Asking),
            anchor: crate::overlay::protocol::CanvasAnchor::Corner,
            choices: vec!["Continue".into(), "Skip".into()],
            show_stop: true,
        };
        let layout = r.layout_bubble(&spec);
        assert_eq!(layout.width, 360);
        assert!(layout.agent_tag_rect.width > 0 && layout.agent_tag_rect.height > 0);
        // Must have Dismiss + 2 choices + Stop = 4 clickable regions.
        assert_eq!(layout.buttons.len(), 4);
        for (rect, expected) in &layout.buttons {
            let cx = f64::from(rect.x + rect.width / 2);
            let cy = f64::from(rect.y + rect.height / 2);
            assert_eq!(layout.hit_test(cx, cy), Some(*expected));
        }
        // Body area is click-through (not in input_rects).
        assert_eq!(layout.hit_test(40.0, f64::from(layout.body_y + 4)), None);

        let mut buf = vec![0u8; (layout.width * layout.height * 4) as usize];
        r.render_bubble(&mut buf, &layout, 1, &spec, Some(CanvasButton::Choice(0)));
        assert_eq!(buf[3], 0);
        let center = (((layout.height / 2) * layout.width + (layout.width / 2)) * 4) as usize;
        assert!(buf[center + 3] > 200);
    }

    #[test]
    fn text_image_and_draw_render_with_agent_tags_and_expected_hitboxes() {
        let mut r = CanvasRenderer::new();

        // Markdown parsing covers bold, italic, code, heading, bullet.
        let spans = CanvasRenderer::parse_markdown_spans("# Title\n- **Bold** *em* `code`");
        assert!(spans.iter().any(|(s, b, _, _)| s == "Title" && *b));
        assert!(spans.iter().any(|(s, b, _, _)| s == "Bold" && *b));
        assert!(spans.iter().any(|(s, _, it, _)| s == "em" && *it));
        assert!(spans.iter().any(|(s, _, _, m)| s == "code" && *m));

        // Text card has [×] dismiss hitbox and renders opaque interior.
        let text_spec = TextSpec {
            text: "# Notes\n- **Check** `config.toml`".into(),
            anchor: crate::overlay::protocol::CanvasAnchor::Point { x: 80, y: 80 },
            max_width: 320,
            pinned: true,
        };
        let tl = r.layout_text_card(&text_spec);
        assert_eq!(tl.buttons.len(), 1);
        assert_eq!(tl.buttons[0].1, CanvasButton::Dismiss);
        let mut tbuf = vec![0u8; (tl.width * tl.height * 4) as usize];
        r.render_text_card(&mut tbuf, &tl, 1, &text_spec, None);
        assert_eq!(tbuf[3], 0);
        let mid = (((tl.height / 2) * tl.width + (tl.width / 2)) * 4) as usize;
        assert!(tbuf[mid + 3] > 200);

        // Draw annotation is 100% click-through (0 buttons) and renders non-empty pixels.
        for shape in [
            DrawShape::Point { x: 200, y: 200 },
            DrawShape::Box {
                x: 100,
                y: 120,
                width: 160,
                height: 80,
            },
            DrawShape::Circle {
                x: 300,
                y: 300,
                radius: 40,
            },
            DrawShape::Arrow {
                x1: 100,
                y1: 100,
                x2: 220,
                y2: 180,
            },
        ] {
            let ds = DrawSpec {
                shape,
                label: Some("Look here".into()),
                rgb: [0x38, 0xBD, 0xF8],
            };
            let dl = r.layout_draw(&ds);
            assert!(dl.buttons.is_empty(), "overlay_draw must be click-through");
            assert!(dl.agent_tag_rect.width > 0);
            let mut dbuf = vec![0u8; (dl.width * dl.height * 4) as usize];
            r.render_draw(&mut dbuf, &dl, 1, &ds);
            assert!(dbuf.chunks(4).any(|px| px[3] > 200));
        }

        // Image card renders decoded PNG pixels + caption + [×] dismiss.
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(32, 24, image::Rgba([0x22, 0x99, 0xEE, 0xFF]));
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();
        let img_spec = ImageSpec {
            png_base64: BASE64.encode(&png_bytes),
            image_width: 32,
            image_height: 24,
            x: 50,
            y: 50,
            caption: Some("Diagram".into()),
            pinned: false,
        };
        let il = r.layout_image_card(&img_spec);
        assert_eq!(il.buttons.len(), 1);
        let mut ibuf = vec![0u8; (il.width * il.height * 4) as usize];
        r.render_image_card(&mut ibuf, &il, 1, &img_spec, None);
        // Sample inside the blitted image area.
        let ix = 16u32;
        let iy = il.body_y as u32 + 10;
        let p = ((iy * il.width + ix) * 4) as usize;
        assert_eq!(ibuf[p + 3], 255);
        assert_eq!(ibuf[p + 2], 0x22); // R in BGRA
    }
}
