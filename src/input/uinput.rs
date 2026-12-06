use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AbsoluteAxisType, AttributeSet, EventType, InputEvent, Key, RelativeAxisType,
    UinputAbsSetup,
};

use crate::input::MouseButton;
use crate::types::Rect;

/// Default settle time after `UI_DEV_CREATE` so udev / libinput / compositor register
/// the newly created virtual devices before the first event is emitted.
pub const DEFAULT_DEVICE_SETTLE_MS: u64 = 120;

/// Pure-Rust `/dev/uinput` virtual absolute pointer + US keyboard driver.
///
/// Designed to be created once and kept persistent across an entire MCP session so
/// individual clicks, drags, scrolls, and keystrokes execute in sub-millisecond time
/// with zero `udev`/`libinput` re-enumeration overhead.
pub struct UinputDriver {
    pointer: VirtualDevice,
    keyboard: VirtualDevice,
    bounds: Rect,
    /// When set, the panic-stop file in this directory aborts long-running input.
    stop_dir: Option<PathBuf>,
    /// Last logical position we moved the pointer to (`None` until the first move).
    last_pos: Option<(i32, i32)>,
}

/// Intermediate motion steps when gliding to a click target, so toolkits see a real
/// pointer-enter/motion sequence instead of a teleport (GTK4 hover-only buttons, Swing).
const GLIDE_STEPS: u32 = 4;
const GLIDE_STEP_MS: u64 = 4;
/// Pause after arriving before pressing, so hover state (enter/prelight) is registered.
const HOVER_SETTLE_MS: u64 = 30;
/// Delay between individual scroll-wheel notches.
const SCROLL_NOTCH_MS: u64 = 6;
/// Upper bound on notches per scroll call (keeps one call from scrolling forever).
const MAX_SCROLL_NOTCHES: i32 = 60;

impl UinputDriver {
    /// Create and register persistent virtual pointer and keyboard devices for `bounds`.
    pub async fn new(bounds: Rect) -> Result<Self> {
        Self::with_settle_ms(bounds, DEFAULT_DEVICE_SETTLE_MS).await
    }

    /// Create virtual devices with an explicit post-registration settle delay.
    pub async fn with_settle_ms(bounds: Rect, settle_ms: u64) -> Result<Self> {
        if !bounds.is_non_empty() {
            bail!("Desktop bounds must have non-zero width and height");
        }

        let max_x = i32::try_from(bounds.width.saturating_sub(1))
            .context("Desktop width exceeds i32::MAX")?;
        let max_y = i32::try_from(bounds.height.saturating_sub(1))
            .context("Desktop height exceeds i32::MAX")?;

        let mut pointer_keys = AttributeSet::<Key>::new();
        pointer_keys.insert(Key::BTN_LEFT);
        pointer_keys.insert(Key::BTN_RIGHT);
        pointer_keys.insert(Key::BTN_MIDDLE);

        let mut rel_axes = AttributeSet::<RelativeAxisType>::new();
        rel_axes.insert(RelativeAxisType::REL_WHEEL);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL);

        let abs_x =
            UinputAbsSetup::new(AbsoluteAxisType::ABS_X, AbsInfo::new(0, 0, max_x, 0, 0, 0));
        let abs_y =
            UinputAbsSetup::new(AbsoluteAxisType::ABS_Y, AbsInfo::new(0, 0, max_y, 0, 0, 0));

        let pointer = VirtualDeviceBuilder::new()
            .context(
                "Failed to open /dev/uinput for virtual pointer (run `linux-desktop-mcp doctor`)",
            )?
            .name("linux-desktop-mcp-pointer")
            .with_keys(&pointer_keys)?
            .with_relative_axes(&rel_axes)?
            .with_absolute_axis(&abs_x)?
            .with_absolute_axis(&abs_y)?
            .build()
            .context("Failed to build virtual pointer device")?;

        let keyboard_keys = all_supported_keys();
        let keyboard = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for virtual keyboard")?
            .name("linux-desktop-mcp-keyboard")
            .with_keys(&keyboard_keys)?
            .build()
            .context("Failed to build virtual keyboard device")?;

        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }

        Ok(Self {
            pointer,
            keyboard,
            bounds,
            stop_dir: None,
            last_pos: None,
        })
    }

    /// Check the panic-stop file in `dir` between steps of multi-step input.
    pub fn set_stop_dir(&mut self, dir: PathBuf) {
        self.stop_dir = Some(dir);
    }

    fn check_stop(&self) -> Result<()> {
        match &self.stop_dir {
            Some(dir) => crate::activity::check_stop(dir),
            None => Ok(()),
        }
    }

    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Map logical compositor coordinates `(x, y)` into clamped `[0..width-1, 0..height-1]`
    /// absolute device coordinates, accounting for negative multi-monitor origins.
    pub fn map_coords(&self, x: i32, y: i32) -> (i32, i32) {
        map_logical_to_abs(self.bounds, x, y)
    }

    /// Move the virtual pointer directly to logical screen coordinates `(x, y)`.
    pub fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        let (ax, ay) = self.map_coords(x, y);
        let events = [
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, ax),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, ay),
        ];
        self.pointer
            .emit(&events)
            .context("Failed to emit pointer move events")?;
        self.last_pos = Some((x, y));
        Ok(())
    }

    /// Glide to `(x, y)` like a real mouse and let hover settle:
    /// a few interpolated motion events from the last position (or a 1 px nudge when the
    /// pointer is already there, because the kernel drops unchanged ABS values and the
    /// app would see no motion at all), then a short pause before any button press.
    pub async fn approach(&mut self, x: i32, y: i32) -> Result<()> {
        for (px, py) in glide_path(self.last_pos, (x, y), GLIDE_STEPS) {
            self.move_to(px, py)?;
            tokio::time::sleep(Duration::from_millis(GLIDE_STEP_MS)).await;
        }
        tokio::time::sleep(Duration::from_millis(HOVER_SETTLE_MS)).await;
        Ok(())
    }

    async fn click_here(&mut self, button: MouseButton) -> Result<()> {
        let key = button_to_key(button);
        self.emit_pointer_key(key, 1)?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        self.emit_pointer_key(key, 0)
    }

    /// Glide to `(x, y)` and click the specified mouse button.
    pub async fn press(&mut self, x: i32, y: i32, button: MouseButton) -> Result<()> {
        self.approach(x, y).await?;
        self.click_here(button).await
    }

    /// Glide to `(x, y)` and double-click (no motion between the two clicks).
    pub async fn double_click(&mut self, x: i32, y: i32, button: MouseButton) -> Result<()> {
        self.approach(x, y).await?;
        self.click_here(button).await?;
        tokio::time::sleep(Duration::from_millis(45)).await;
        self.check_stop()?;
        self.click_here(button).await
    }

    /// Move to `(x, y)`, hold the mouse button down for `duration_ms`, and release.
    pub async fn long_press(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        duration_ms: u64,
    ) -> Result<()> {
        self.approach(x, y).await?;
        let key = button_to_key(button);
        self.emit_pointer_key(key, 1)?;
        tokio::time::sleep(Duration::from_millis(duration_ms)).await;
        self.emit_pointer_key(key, 0)
    }

    /// Smoothly drag from `(x1, y1)` to `(x2, y2)` using `steps` interpolated pointer updates.
    /// Releases `BTN_LEFT` even if an intermediate move fails.
    pub async fn drag(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, steps: u32) -> Result<()> {
        let steps = steps.max(1);
        self.approach(x1, y1).await?;
        self.emit_pointer_key(Key::BTN_LEFT, 1)?;
        // Give toolkits (e.g. Swing/Logisim) time to register the press before motion.
        tokio::time::sleep(Duration::from_millis(40)).await;

        let mut step_err = None;
        for i in 1..=steps {
            if let Err(err) = self.check_stop() {
                step_err = Some(err);
                break;
            }
            let t = (i as f64) / (steps as f64);
            let cx = (x1 as f64 + (x2 - x1) as f64 * t).round() as i32;
            let cy = (y1 as f64 + (y2 - y1) as f64 * t).round() as i32;
            if let Err(err) = self.move_to(cx, cy) {
                step_err = Some(err);
                break;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        if step_err.is_none() {
            // Hover over the drop target briefly so it can accept the drop.
            tokio::time::sleep(Duration::from_millis(HOVER_SETTLE_MS)).await;
        }

        let release_res = self.emit_pointer_key(Key::BTN_LEFT, 0);
        if let Some(err) = step_err {
            return Err(err);
        }
        release_res
    }

    /// Optionally glide to `(x, y)`, then emit scroll-wheel notches **one at a time**
    /// (a single event carrying e.g. -40 is clamped or ignored by some toolkits).
    /// Positive `dy` scrolls up; negative `dy` scrolls down.
    /// Positive `dx` scrolls right; negative `dx` scrolls left.
    pub async fn scroll(&mut self, pos: Option<(i32, i32)>, dx: i32, dy: i32) -> Result<()> {
        if let Some((x, y)) = pos {
            self.approach(x, y).await?;
        }
        let dy = dy.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
        let dx = dx.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
        let notches = dy.abs().max(dx.abs());
        for i in 0..notches {
            self.check_stop()?;
            let mut events = Vec::with_capacity(2);
            if i < dy.abs() {
                events.push(InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_WHEEL.0,
                    dy.signum(),
                ));
            }
            if i < dx.abs() {
                events.push(InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_HWHEEL.0,
                    dx.signum(),
                ));
            }
            self.pointer
                .emit(&events)
                .context("Failed to emit scroll wheel events")?;
            tokio::time::sleep(Duration::from_millis(SCROLL_NOTCH_MS)).await;
        }
        Ok(())
    }

    /// Press a chord of keys (e.g. `["ctrl", "shift", "p"]`, `["super", "2"]`) simultaneously
    /// and release in reverse order (releasing any pressed keys even on error).
    pub async fn hotkey(&mut self, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            bail!("hotkey requires at least one key");
        }
        self.check_stop()?;
        let parsed: Vec<Key> = keys
            .iter()
            .map(|k| parse_key_name(k))
            .collect::<Result<Vec<_>>>()?;

        let mut pressed = Vec::with_capacity(parsed.len());
        let mut press_err = None;
        for &key in &parsed {
            if let Err(err) = self.emit_keyboard_key(key, 1) {
                press_err = Some(err);
                break;
            }
            pressed.push(key);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        if press_err.is_none() {
            tokio::time::sleep(Duration::from_millis(12)).await;
        }

        let mut release_err = None;
        for &key in pressed.iter().rev() {
            if let Err(err) = self.emit_keyboard_key(key, 0) {
                release_err.get_or_insert(err);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        if let Some(err) = press_err {
            return Err(err);
        }
        if let Some(err) = release_err {
            return Err(err);
        }
        Ok(())
    }

    /// Type an ASCII string via direct US-QWERTY `/dev/uinput` keycodes, batching
    /// shifted press/release pairs into single `emit()` syscalls.
    pub async fn type_ascii(&mut self, text: &str, key_delay_ms: u64) -> Result<()> {
        for (i, ch) in text.chars().enumerate() {
            if i % 32 == 0 {
                self.check_stop()?;
            }
            let Some((key, shift)) = ascii_to_key(ch) else {
                bail!(
                    "Character `{ch}` (U+{:04X}) is not supported by direct US keycodes; use clipboard paste",
                    ch as u32
                );
            };
            if shift {
                self.keyboard
                    .emit(&[
                        InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 1),
                        InputEvent::new(EventType::KEY, key.code(), 1),
                    ])
                    .context("Failed to emit shifted key press")?;
            } else {
                self.emit_keyboard_key(key, 1)?;
            }

            if key_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(key_delay_ms)).await;
            }

            if shift {
                self.keyboard
                    .emit(&[
                        InputEvent::new(EventType::KEY, key.code(), 0),
                        InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 0),
                    ])
                    .context("Failed to emit shifted key release")?;
            } else {
                self.emit_keyboard_key(key, 0)?;
            }

            if key_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(key_delay_ms)).await;
            }
        }
        Ok(())
    }

    fn emit_pointer_key(&mut self, key: Key, value: i32) -> Result<()> {
        self.pointer
            .emit(&[InputEvent::new(EventType::KEY, key.code(), value)])
            .context("Failed to emit pointer button event")
    }

    fn emit_keyboard_key(&mut self, key: Key, value: i32) -> Result<()> {
        self.keyboard
            .emit(&[InputEvent::new(EventType::KEY, key.code(), value)])
            .context("Failed to emit keyboard key event")
    }
}

/// Returns `true` if every character in `text` can be typed directly via US keycodes.
pub fn is_direct_typeable(text: &str) -> bool {
    text.chars().all(|c| ascii_to_key(c).is_some())
}

/// Points to visit when gliding from `from` to `to`: `steps` evenly spaced points ending
/// exactly at `to`. With no known start, or when already at `to`, nudge 1 px first so the
/// kernel emits a real motion event.
fn glide_path(from: Option<(i32, i32)>, to: (i32, i32), steps: u32) -> Vec<(i32, i32)> {
    let nudge = (to.0 + if to.0 > 0 { -1 } else { 1 }, to.1);
    match from {
        Some(f) if f != to => (1..=steps.max(1))
            .map(|i| {
                let t = f64::from(i) / f64::from(steps.max(1));
                (
                    (f64::from(f.0) + f64::from(to.0 - f.0) * t).round() as i32,
                    (f64::from(f.1) + f64::from(to.1 - f.1) * t).round() as i32,
                )
            })
            .collect(),
        _ => vec![nudge, to],
    }
}

pub fn map_logical_to_abs(bounds: Rect, x: i32, y: i32) -> (i32, i32) {
    let max_x = bounds.width.saturating_sub(1) as i32;
    let max_y = bounds.height.saturating_sub(1) as i32;
    let ax = (x - bounds.x).clamp(0, max_x);
    let ay = (y - bounds.y).clamp(0, max_y);
    (ax, ay)
}

fn button_to_key(button: MouseButton) -> Key {
    match button {
        MouseButton::Left => Key::BTN_LEFT,
        MouseButton::Right => Key::BTN_RIGHT,
        MouseButton::Middle => Key::BTN_MIDDLE,
    }
}

/// Map a human-readable key name (e.g. `"ctrl"`, `"super"`, `"enter"`, `"a"`, `"f5"`)
/// to an `evdev::Key`.
pub fn parse_key_name(name: &str) -> Result<Key> {
    let lower = name.trim().to_ascii_lowercase();
    let key = match lower.as_str() {
        "ctrl" | "control" | "lctrl" | "leftctrl" => Key::KEY_LEFTCTRL,
        "rctrl" | "rightctrl" => Key::KEY_RIGHTCTRL,
        "shift" | "lshift" | "leftshift" => Key::KEY_LEFTSHIFT,
        "rshift" | "rightshift" => Key::KEY_RIGHTSHIFT,
        "alt" | "lalt" | "leftalt" => Key::KEY_LEFTALT,
        "ralt" | "rightalt" | "altgr" => Key::KEY_RIGHTALT,
        "super" | "meta" | "win" | "cmd" | "lsuper" | "leftmeta" => Key::KEY_LEFTMETA,
        "rsuper" | "rmeta" | "rightmeta" => Key::KEY_RIGHTMETA,
        "enter" | "return" => Key::KEY_ENTER,
        "esc" | "escape" => Key::KEY_ESC,
        "tab" => Key::KEY_TAB,
        "space" | " " => Key::KEY_SPACE,
        "backspace" | "bs" => Key::KEY_BACKSPACE,
        "delete" | "del" => Key::KEY_DELETE,
        "insert" | "ins" => Key::KEY_INSERT,
        "home" => Key::KEY_HOME,
        "end" => Key::KEY_END,
        "pageup" | "pgup" => Key::KEY_PAGEUP,
        "pagedown" | "pgdn" => Key::KEY_PAGEDOWN,
        "up" => Key::KEY_UP,
        "down" => Key::KEY_DOWN,
        "left" => Key::KEY_LEFT,
        "right" => Key::KEY_RIGHT,
        "capslock" => Key::KEY_CAPSLOCK,
        "print" | "printscreen" => Key::KEY_SYSRQ,
        "f1" => Key::KEY_F1,
        "f2" => Key::KEY_F2,
        "f3" => Key::KEY_F3,
        "f4" => Key::KEY_F4,
        "f5" => Key::KEY_F5,
        "f6" => Key::KEY_F6,
        "f7" => Key::KEY_F7,
        "f8" => Key::KEY_F8,
        "f9" => Key::KEY_F9,
        "f10" => Key::KEY_F10,
        "f11" => Key::KEY_F11,
        "f12" => Key::KEY_F12,
        s if s.chars().count() == 1 => {
            let ch = s.chars().next().unwrap();
            match ascii_to_key(ch) {
                Some((k, _)) => k,
                None => bail!("Unsupported key name `{name}`"),
            }
        }
        _ => bail!("Unsupported key name `{name}`"),
    };
    Ok(key)
}

/// Map a printable US-QWERTY ASCII character (plus `\n` and `\t`) to `(Key, needs_shift)`.
pub fn ascii_to_key(ch: char) -> Option<(Key, bool)> {
    let pair = match ch {
        'a' => (Key::KEY_A, false),
        'b' => (Key::KEY_B, false),
        'c' => (Key::KEY_C, false),
        'd' => (Key::KEY_D, false),
        'e' => (Key::KEY_E, false),
        'f' => (Key::KEY_F, false),
        'g' => (Key::KEY_G, false),
        'h' => (Key::KEY_H, false),
        'i' => (Key::KEY_I, false),
        'j' => (Key::KEY_J, false),
        'k' => (Key::KEY_K, false),
        'l' => (Key::KEY_L, false),
        'm' => (Key::KEY_M, false),
        'n' => (Key::KEY_N, false),
        'o' => (Key::KEY_O, false),
        'p' => (Key::KEY_P, false),
        'q' => (Key::KEY_Q, false),
        'r' => (Key::KEY_R, false),
        's' => (Key::KEY_S, false),
        't' => (Key::KEY_T, false),
        'u' => (Key::KEY_U, false),
        'v' => (Key::KEY_V, false),
        'w' => (Key::KEY_W, false),
        'x' => (Key::KEY_X, false),
        'y' => (Key::KEY_Y, false),
        'z' => (Key::KEY_Z, false),
        'A' => (Key::KEY_A, true),
        'B' => (Key::KEY_B, true),
        'C' => (Key::KEY_C, true),
        'D' => (Key::KEY_D, true),
        'E' => (Key::KEY_E, true),
        'F' => (Key::KEY_F, true),
        'G' => (Key::KEY_G, true),
        'H' => (Key::KEY_H, true),
        'I' => (Key::KEY_I, true),
        'J' => (Key::KEY_J, true),
        'K' => (Key::KEY_K, true),
        'L' => (Key::KEY_L, true),
        'M' => (Key::KEY_M, true),
        'N' => (Key::KEY_N, true),
        'O' => (Key::KEY_O, true),
        'P' => (Key::KEY_P, true),
        'Q' => (Key::KEY_Q, true),
        'R' => (Key::KEY_R, true),
        'S' => (Key::KEY_S, true),
        'T' => (Key::KEY_T, true),
        'U' => (Key::KEY_U, true),
        'V' => (Key::KEY_V, true),
        'W' => (Key::KEY_W, true),
        'X' => (Key::KEY_X, true),
        'Y' => (Key::KEY_Y, true),
        'Z' => (Key::KEY_Z, true),
        '0' => (Key::KEY_0, false),
        '1' => (Key::KEY_1, false),
        '2' => (Key::KEY_2, false),
        '3' => (Key::KEY_3, false),
        '4' => (Key::KEY_4, false),
        '5' => (Key::KEY_5, false),
        '6' => (Key::KEY_6, false),
        '7' => (Key::KEY_7, false),
        '8' => (Key::KEY_8, false),
        '9' => (Key::KEY_9, false),
        '!' => (Key::KEY_1, true),
        '@' => (Key::KEY_2, true),
        '#' => (Key::KEY_3, true),
        '$' => (Key::KEY_4, true),
        '%' => (Key::KEY_5, true),
        '^' => (Key::KEY_6, true),
        '&' => (Key::KEY_7, true),
        '*' => (Key::KEY_8, true),
        '(' => (Key::KEY_9, true),
        ')' => (Key::KEY_0, true),
        '-' => (Key::KEY_MINUS, false),
        '_' => (Key::KEY_MINUS, true),
        '=' => (Key::KEY_EQUAL, false),
        '+' => (Key::KEY_EQUAL, true),
        '[' => (Key::KEY_LEFTBRACE, false),
        '{' => (Key::KEY_LEFTBRACE, true),
        ']' => (Key::KEY_RIGHTBRACE, false),
        '}' => (Key::KEY_RIGHTBRACE, true),
        '\\' => (Key::KEY_BACKSLASH, false),
        '|' => (Key::KEY_BACKSLASH, true),
        ';' => (Key::KEY_SEMICOLON, false),
        ':' => (Key::KEY_SEMICOLON, true),
        '\'' => (Key::KEY_APOSTROPHE, false),
        '"' => (Key::KEY_APOSTROPHE, true),
        '`' => (Key::KEY_GRAVE, false),
        '~' => (Key::KEY_GRAVE, true),
        ',' => (Key::KEY_COMMA, false),
        '<' => (Key::KEY_COMMA, true),
        '.' => (Key::KEY_DOT, false),
        '>' => (Key::KEY_DOT, true),
        '/' => (Key::KEY_SLASH, false),
        '?' => (Key::KEY_SLASH, true),
        ' ' => (Key::KEY_SPACE, false),
        '\n' => (Key::KEY_ENTER, false),
        '\t' => (Key::KEY_TAB, false),
        _ => return None,
    };
    Some(pair)
}

fn all_supported_keys() -> AttributeSet<Key> {
    let mut keys = AttributeSet::<Key>::new();
    let list = [
        Key::KEY_ESC,
        Key::KEY_1,
        Key::KEY_2,
        Key::KEY_3,
        Key::KEY_4,
        Key::KEY_5,
        Key::KEY_6,
        Key::KEY_7,
        Key::KEY_8,
        Key::KEY_9,
        Key::KEY_0,
        Key::KEY_MINUS,
        Key::KEY_EQUAL,
        Key::KEY_BACKSPACE,
        Key::KEY_TAB,
        Key::KEY_Q,
        Key::KEY_W,
        Key::KEY_E,
        Key::KEY_R,
        Key::KEY_T,
        Key::KEY_Y,
        Key::KEY_U,
        Key::KEY_I,
        Key::KEY_O,
        Key::KEY_P,
        Key::KEY_LEFTBRACE,
        Key::KEY_RIGHTBRACE,
        Key::KEY_ENTER,
        Key::KEY_LEFTCTRL,
        Key::KEY_A,
        Key::KEY_S,
        Key::KEY_D,
        Key::KEY_F,
        Key::KEY_G,
        Key::KEY_H,
        Key::KEY_J,
        Key::KEY_K,
        Key::KEY_L,
        Key::KEY_SEMICOLON,
        Key::KEY_APOSTROPHE,
        Key::KEY_GRAVE,
        Key::KEY_LEFTSHIFT,
        Key::KEY_BACKSLASH,
        Key::KEY_Z,
        Key::KEY_X,
        Key::KEY_C,
        Key::KEY_V,
        Key::KEY_B,
        Key::KEY_N,
        Key::KEY_M,
        Key::KEY_COMMA,
        Key::KEY_DOT,
        Key::KEY_SLASH,
        Key::KEY_RIGHTSHIFT,
        Key::KEY_LEFTALT,
        Key::KEY_SPACE,
        Key::KEY_CAPSLOCK,
        Key::KEY_F1,
        Key::KEY_F2,
        Key::KEY_F3,
        Key::KEY_F4,
        Key::KEY_F5,
        Key::KEY_F6,
        Key::KEY_F7,
        Key::KEY_F8,
        Key::KEY_F9,
        Key::KEY_F10,
        Key::KEY_F11,
        Key::KEY_F12,
        Key::KEY_RIGHTCTRL,
        Key::KEY_SYSRQ,
        Key::KEY_RIGHTALT,
        Key::KEY_HOME,
        Key::KEY_UP,
        Key::KEY_PAGEUP,
        Key::KEY_LEFT,
        Key::KEY_RIGHT,
        Key::KEY_END,
        Key::KEY_DOWN,
        Key::KEY_PAGEDOWN,
        Key::KEY_INSERT,
        Key::KEY_DELETE,
        Key::KEY_LEFTMETA,
        Key::KEY_RIGHTMETA,
    ];
    for k in list {
        keys.insert(k);
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glide_path_ends_on_target_and_nudges_when_stationary() {
        let p = glide_path(Some((0, 0)), (100, 40), 4);
        assert_eq!(p.len(), 4);
        assert_eq!(*p.last().unwrap(), (100, 40));
        assert_eq!(p[1], (50, 20));
        // Already at the target, or unknown start: nudge 1 px then land on target.
        assert_eq!(
            glide_path(Some((10, 10)), (10, 10), 4),
            vec![(9, 10), (10, 10)]
        );
        assert_eq!(glide_path(None, (0, 5), 4), vec![(1, 5), (0, 5)]);
    }

    #[test]
    fn maps_negative_origin_multi_monitor_coords() {
        let bounds = Rect::new(-1920, 0, 3200, 1080);
        assert_eq!(map_logical_to_abs(bounds, -1920, 0), (0, 0));
        assert_eq!(map_logical_to_abs(bounds, 0, 540), (1920, 540));
        assert_eq!(map_logical_to_abs(bounds, 9999, 9999), (3199, 1079));
    }

    #[test]
    fn maps_ascii_and_detects_unicode() {
        assert_eq!(ascii_to_key('a'), Some((Key::KEY_A, false)));
        assert_eq!(ascii_to_key('A'), Some((Key::KEY_A, true)));
        assert_eq!(ascii_to_key('@'), Some((Key::KEY_2, true)));
        assert_eq!(ascii_to_key('é'), None);
        assert!(is_direct_typeable("Hello, World! 123\n"));
        assert!(!is_direct_typeable("Hello 🚀"));
    }

    #[test]
    fn parses_key_names() {
        assert_eq!(parse_key_name("ctrl").unwrap(), Key::KEY_LEFTCTRL);
        assert_eq!(parse_key_name("Super").unwrap(), Key::KEY_LEFTMETA);
        assert_eq!(parse_key_name("F12").unwrap(), Key::KEY_F12);
        assert_eq!(parse_key_name("p").unwrap(), Key::KEY_P);
        assert!(parse_key_name("nonexistent_key").is_err());
    }
}
