use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AbsoluteAxisType, AttributeSet, EventType, InputEvent, Key, RelativeAxisType,
    UinputAbsSetup,
};

use crate::input::MouseButton;
use crate::input::virtual_input::{self, VirtualKeyboard, VirtualPointer};
use crate::types::Rect;

/// Default settle time after `UI_DEV_CREATE` so udev / libinput / compositor register
/// the newly created virtual devices before the first event is emitted.
pub const DEFAULT_DEVICE_SETTLE_MS: u64 = 120;

/// The user's desktop (`/dev/uinput`), or the virtual screen's own devices.
enum PointerDevice {
    Uinput(VirtualDevice),
    Screen(VirtualPointer),
}

impl PointerDevice {
    fn emit(&mut self, events: &[InputEvent]) -> std::io::Result<()> {
        match self {
            Self::Uinput(d) => d.emit(events),
            Self::Screen(d) => d.emit(events),
        }
    }
}

enum KeyboardDevice {
    Uinput(VirtualDevice),
    Screen(VirtualKeyboard),
}

impl KeyboardDevice {
    fn emit(&mut self, events: &[InputEvent]) -> std::io::Result<()> {
        match self {
            Self::Uinput(d) => d.emit(events),
            Self::Screen(d) => d.emit(events),
        }
    }
}

/// Pure-Rust `/dev/uinput` virtual absolute pointer + US keyboard driver.
///
/// Designed to be created once and kept persistent across an entire MCP session so
/// individual clicks, drags, scrolls, and keystrokes execute in sub-millisecond time
/// with zero `udev`/`libinput` re-enumeration overhead.
pub struct UinputDriver {
    pointer: PointerDevice,
    keyboard: KeyboardDevice,
    bounds: Rect,
    /// Precomputed panic-stop file path (`<dir>/STOP`) checked between multi-step inputs.
    stop_file: Option<PathBuf>,
}

/// Short local approach distance (pixels) before landing on a target so toolkits see a real
/// pointer-enter/motion sequence without sweeping across unrelated windows (`follow_mouse`).
const APPROACH_OFFSET_PX: i64 = 12;
const APPROACH_STEP_MS: u64 = 4;
/// Pause after arriving before pressing, so hover state (enter/prelight) is registered.
const HOVER_SETTLE_MS: u64 = 18;
/// Shorter hover settle before scrolling.
const SCROLL_HOVER_SETTLE_MS: u64 = 6;
/// Delay between individual scroll-wheel notches.
const SCROLL_NOTCH_MS: u64 = 6;
/// Upper bound on notches per scroll call (keeps one call from scrolling forever).
const MAX_SCROLL_NOTCHES: i32 = 60;
/// Polling chunk size for panic-stop checks during `long_press`.
const LONG_PRESS_STOP_POLL_MS: u64 = 50;

/// RAII guard that synchronously releases a held pointer button (`value = 0`) if dropped
/// early (e.g. when an async future is cancelled mid-sleep or on error).
struct PointerButtonGuard<'a> {
    pointer: &'a mut PointerDevice,
    key: Key,
    active: bool,
}

impl<'a> PointerButtonGuard<'a> {
    fn press(pointer: &'a mut PointerDevice, key: Key) -> Result<Self> {
        pointer
            .emit(&[InputEvent::new(EventType::KEY, key.code(), 1)])
            .context("Failed to emit pointer button press")?;
        Ok(Self {
            pointer,
            key,
            active: true,
        })
    }

    fn emit(&mut self, events: &[InputEvent]) -> Result<()> {
        self.pointer
            .emit(events)
            .context("Failed to emit pointer events")
    }

    fn release(mut self) -> Result<()> {
        self.active = false;
        self.pointer
            .emit(&[InputEvent::new(EventType::KEY, self.key.code(), 0)])
            .context("Failed to emit pointer button release")
    }
}

impl Drop for PointerButtonGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self
                .pointer
                .emit(&[InputEvent::new(EventType::KEY, self.key.code(), 0)]);
        }
    }
}

/// RAII guard that synchronously releases any pressed keyboard keys/modifiers in reverse
/// order if dropped early (e.g. on async cancellation mid-sleep).
struct KeyboardKeysGuard<'a> {
    keyboard: &'a mut KeyboardDevice,
    pressed: Vec<Key>,
}

impl<'a> KeyboardKeysGuard<'a> {
    fn new(keyboard: &'a mut KeyboardDevice, capacity: usize) -> Self {
        Self {
            keyboard,
            pressed: Vec::with_capacity(capacity),
        }
    }

    fn press(&mut self, key: Key) -> Result<()> {
        self.keyboard
            .emit(&[InputEvent::new(EventType::KEY, key.code(), 1)])
            .context("Failed to emit keyboard key press")?;
        self.pressed.push(key);
        Ok(())
    }

    fn press_shifted(&mut self, key: Key) -> Result<()> {
        self.keyboard
            .emit(&[
                InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 1),
                InputEvent::new(EventType::KEY, key.code(), 1),
            ])
            .context("Failed to emit shifted key press")?;
        self.pressed.push(Key::KEY_LEFTSHIFT);
        self.pressed.push(key);
        Ok(())
    }

    fn release_one(&mut self, key: Key) -> Result<()> {
        let res = self
            .keyboard
            .emit(&[InputEvent::new(EventType::KEY, key.code(), 0)])
            .context("Failed to emit keyboard key release");
        if let Some(pos) = self.pressed.iter().rposition(|&k| k == key) {
            self.pressed.remove(pos);
        }
        res
    }

    fn release_shifted(&mut self, key: Key) -> Result<()> {
        let res = self
            .keyboard
            .emit(&[
                InputEvent::new(EventType::KEY, key.code(), 0),
                InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 0),
            ])
            .context("Failed to emit shifted key release");
        self.pressed.clear();
        res
    }

    fn pressed_rev(&self) -> Vec<Key> {
        self.pressed.iter().rev().copied().collect()
    }
}

impl Drop for KeyboardKeysGuard<'_> {
    fn drop(&mut self) {
        for &key in self.pressed.iter().rev() {
            let _ = self
                .keyboard
                .emit(&[InputEvent::new(EventType::KEY, key.code(), 0)]);
        }
        self.pressed.clear();
    }
}

fn check_stop_file(stop_file: Option<&Path>) -> Result<()> {
    if stop_file.is_some_and(Path::exists) {
        bail!("{}", crate::activity::STOP_MESSAGE);
    }
    Ok(())
}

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

        // On a virtual screen `/dev/uinput` is never opened: it would move the user's pointer.
        if let Some(env) = crate::screen::active() {
            let (pointer, keyboard) = virtual_input::connect(env, (bounds.width, bounds.height))?;
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
            return Ok(Self {
                pointer: PointerDevice::Screen(pointer),
                keyboard: KeyboardDevice::Screen(keyboard),
                bounds,
                stop_file: None,
            });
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
            pointer: PointerDevice::Uinput(pointer),
            keyboard: KeyboardDevice::Uinput(keyboard),
            bounds,
            stop_file: None,
        })
    }

    /// Check the panic-stop file in `dir` between steps of multi-step input.
    pub fn set_stop_dir(&mut self, dir: PathBuf) {
        self.stop_file = Some(crate::activity::stop_path(&dir));
    }

    fn check_stop(&self) -> Result<()> {
        check_stop_file(self.stop_file.as_deref())
    }

    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Map logical compositor coordinates `(x, y)` into clamped `[0..width-1, 0..height-1]`
    /// absolute device coordinates, accounting for negative multi-monitor origins.
    pub fn map_coords(&self, x: i32, y: i32) -> (i32, i32) {
        map_logical_to_abs(self.bounds, x, y)
    }

    fn emit_abs(&mut self, ax: i32, ay: i32) -> Result<()> {
        let events = [
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, ax),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, ay),
        ];
        self.pointer
            .emit(&events)
            .context("Failed to emit pointer move events")
    }

    /// Move the virtual pointer directly to logical screen coordinates `(x, y)`.
    pub fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        let (ax, ay) = self.map_coords(x, y);
        self.emit_abs(ax, ay)
    }

    async fn approach_with_settle(&mut self, x: i32, y: i32, settle_ms: u64) -> Result<()> {
        self.check_stop()?;
        let points = local_approach_abs(self.bounds, (x, y));
        for (idx, &(ax, ay)) in points.iter().enumerate() {
            self.emit_abs(ax, ay)?;
            if idx + 1 < points.len() {
                tokio::time::sleep(Duration::from_millis(APPROACH_STEP_MS)).await;
            }
        }
        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }
        Ok(())
    }

    /// Short local approach to `(x, y)` (starting 12 px away inside clamped bounds) so
    /// toolkits receive real pointer-enter/motion events without sweeping across unrelated
    /// windows, then pause briefly so hover state settles.
    pub async fn approach(&mut self, x: i32, y: i32) -> Result<()> {
        self.approach_with_settle(x, y, HOVER_SETTLE_MS).await
    }

    async fn click_here(&mut self, button: MouseButton) -> Result<()> {
        let key = button_to_key(button);
        let guard = PointerButtonGuard::press(&mut self.pointer, key)?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        guard.release()
    }

    /// Glide locally to `(x, y)` and click the specified mouse button.
    pub async fn press(&mut self, x: i32, y: i32, button: MouseButton) -> Result<()> {
        self.approach(x, y).await?;
        self.check_stop()?;
        self.click_here(button).await
    }

    /// Glide locally to `(x, y)` and double-click (no motion between the two clicks).
    pub async fn double_click(&mut self, x: i32, y: i32, button: MouseButton) -> Result<()> {
        self.approach(x, y).await?;
        self.check_stop()?;
        self.click_here(button).await?;
        tokio::time::sleep(Duration::from_millis(45)).await;
        self.check_stop()?;
        self.click_here(button).await
    }

    /// Move to `(x, y)`, hold the mouse button down for `duration_ms` (checking panic-stop
    /// every 50 ms), and release immediately on completion, panic-stop, or cancellation.
    pub async fn long_press(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        duration_ms: u64,
    ) -> Result<()> {
        self.approach(x, y).await?;
        self.check_stop()?;
        let key = button_to_key(button);
        let stop_file = self.stop_file.as_deref();
        let guard = PointerButtonGuard::press(&mut self.pointer, key)?;

        let mut remaining = duration_ms;
        while remaining > 0 {
            let chunk = remaining.min(LONG_PRESS_STOP_POLL_MS);
            tokio::time::sleep(Duration::from_millis(chunk)).await;
            remaining -= chunk;
            if let Err(err) = check_stop_file(stop_file) {
                let _ = guard.release();
                return Err(err);
            }
        }
        guard.release()
    }

    /// Smoothly drag from `(x1, y1)` to `(x2, y2)` using `steps` interpolated pointer updates.
    /// Releases `BTN_LEFT` even if an intermediate move fails or the future is dropped.
    pub async fn drag(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, steps: u32) -> Result<()> {
        let steps = steps.max(1);
        self.approach(x1, y1).await?;
        self.check_stop()?;

        let bounds = self.bounds;
        let stop_file = self.stop_file.as_deref();
        let mut guard = PointerButtonGuard::press(&mut self.pointer, Key::BTN_LEFT)?;
        // Give toolkits (e.g. Swing/Logisim) time to register the press before motion.
        tokio::time::sleep(Duration::from_millis(40)).await;

        let mut step_err = None;
        for i in 1..=steps {
            if let Err(err) = check_stop_file(stop_file) {
                step_err = Some(err);
                break;
            }
            let t = f64::from(i) / f64::from(steps);
            let cx = (f64::from(x1) + (f64::from(x2) - f64::from(x1)) * t).round() as i32;
            let cy = (f64::from(y1) + (f64::from(y2) - f64::from(y1)) * t).round() as i32;
            let (ax, ay) = map_logical_to_abs(bounds, cx, cy);
            let events = [
                InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, ax),
                InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, ay),
            ];
            if let Err(err) = guard.emit(&events) {
                step_err = Some(err);
                break;
            }
            if i < steps {
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
        }
        if step_err.is_none() {
            // Hover over the drop target briefly so it can accept the drop.
            tokio::time::sleep(Duration::from_millis(HOVER_SETTLE_MS)).await;
        }

        let release_res = guard.release();
        if let Some(err) = step_err {
            return Err(err);
        }
        release_res
    }

    /// Optionally approach `(x, y)`, then emit scroll-wheel notches **one at a time**
    /// (a single event carrying e.g. -40 is clamped or ignored by some toolkits).
    /// Positive `dy` scrolls up; negative `dy` scrolls down.
    /// Positive `dx` scrolls right; negative `dx` scrolls left.
    pub async fn scroll(&mut self, pos: Option<(i32, i32)>, dx: i32, dy: i32) -> Result<()> {
        if let Some((x, y)) = pos {
            self.approach_with_settle(x, y, SCROLL_HOVER_SETTLE_MS)
                .await?;
        }
        let dy = dy.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
        let dx = dx.clamp(-MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
        let notches = dy.abs().max(dx.abs());
        for i in 0..notches {
            self.check_stop()?;
            let mut events = [InputEvent::new(EventType::SYNCHRONIZATION, 0, 0); 2];
            let mut len = 0usize;
            if i < dy.abs() {
                events[len] = InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_WHEEL.0,
                    dy.signum(),
                );
                len += 1;
            }
            if i < dx.abs() {
                events[len] = InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_HWHEEL.0,
                    dx.signum(),
                );
                len += 1;
            }
            self.pointer
                .emit(&events[..len])
                .context("Failed to emit scroll wheel events")?;
            if i + 1 < notches {
                tokio::time::sleep(Duration::from_millis(SCROLL_NOTCH_MS)).await;
            }
        }
        Ok(())
    }

    /// Press a chord of keys (e.g. `["ctrl", "shift", "p"]`, `["ctrl", "+"]`, `["super", "2"]`)
    /// simultaneously and release in reverse order (releasing any pressed keys even on error
    /// or async cancellation). Shifted symbols like `"+"` or `"?"` automatically press
    /// `KEY_LEFTSHIFT` if no shift key is already in the chord.
    pub async fn hotkey(&mut self, keys: &[String]) -> Result<()> {
        self.check_stop()?;
        let chord = build_hotkey_chord(keys)?;

        let mut guard = KeyboardKeysGuard::new(&mut self.keyboard, chord.len());
        let mut press_err = None;
        for (idx, &key) in chord.iter().enumerate() {
            if let Err(err) = guard.press(key) {
                press_err = Some(err);
                break;
            }
            if idx + 1 < chord.len() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        if press_err.is_none() {
            tokio::time::sleep(Duration::from_millis(12)).await;
        }

        let to_release = guard.pressed_rev();
        let mut release_err = None;
        for (idx, &key) in to_release.iter().enumerate() {
            if let Err(err) = guard.release_one(key) {
                release_err.get_or_insert(err);
            }
            if idx + 1 < to_release.len() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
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
        if !is_direct_typeable(text)
            && let Some(ch) = text.chars().find(|&c| ascii_to_key(c).is_none())
        {
            bail!(
                "Character `{ch}` (U+{:04X}) is not supported by direct US keycodes; use clipboard paste",
                ch as u32
            );
        }

        let stop_file = self.stop_file.as_deref();
        let mut guard = KeyboardKeysGuard::new(&mut self.keyboard, 2);
        let mut chars = text.chars().enumerate().peekable();
        while let Some((i, ch)) = chars.next() {
            if i % 32 == 0 {
                check_stop_file(stop_file)?;
            }
            let Some((key, shift)) = ascii_to_key(ch) else {
                bail!(
                    "Character `{ch}` (U+{:04X}) is not supported by direct US keycodes; use clipboard paste",
                    ch as u32
                );
            };
            if shift {
                guard.press_shifted(key)?;
            } else {
                guard.press(key)?;
            }

            if key_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(key_delay_ms)).await;
            }

            if shift {
                guard.release_shifted(key)?;
            } else {
                guard.release_one(key)?;
            }

            if key_delay_ms > 0 && chars.peek().is_some() {
                tokio::time::sleep(Duration::from_millis(key_delay_ms)).await;
            }
        }
        Ok(())
    }
}

/// Returns `true` if every character in `text` can be typed directly via US keycodes.
pub fn is_direct_typeable(text: &str) -> bool {
    text.chars().all(|c| ascii_to_key(c).is_some())
}

/// Short local approach path in clamped absolute device coordinates `[0..width-1, 0..height-1]`:
/// starts up to 12 px away from `target` inside the clamped bounds, takes 2 steps into the
/// target, and deduplicates consecutive identical coordinates.
fn local_approach_abs(bounds: Rect, target: (i32, i32)) -> Vec<(i32, i32)> {
    let max_x = i64::from(bounds.width.saturating_sub(1));
    let max_y = i64::from(bounds.height.saturating_sub(1));
    let (tx, ty) = map_logical_to_abs(bounds, target.0, target.1);

    let sx = if i64::from(tx) >= APPROACH_OFFSET_PX {
        tx - APPROACH_OFFSET_PX as i32
    } else if i64::from(tx) + APPROACH_OFFSET_PX <= max_x {
        tx + APPROACH_OFFSET_PX as i32
    } else if tx > 0 {
        0
    } else {
        max_x as i32
    };

    let sy = if sx == tx {
        if i64::from(ty) >= APPROACH_OFFSET_PX {
            ty - APPROACH_OFFSET_PX as i32
        } else if i64::from(ty) + APPROACH_OFFSET_PX <= max_y {
            ty + APPROACH_OFFSET_PX as i32
        } else if ty > 0 {
            0
        } else {
            max_y as i32
        }
    } else {
        ty
    };

    let mid_x = ((i64::from(sx) + i64::from(tx)) / 2) as i32;
    let mid_y = ((i64::from(sy) + i64::from(ty)) / 2) as i32;

    let mut pts = vec![(sx, sy), (mid_x, mid_y), (tx, ty)];
    pts.dedup();
    pts
}

pub fn map_logical_to_abs(bounds: Rect, x: i32, y: i32) -> (i32, i32) {
    let max_x = i64::from(bounds.width.saturating_sub(1));
    let max_y = i64::from(bounds.height.saturating_sub(1));
    let ax = (i64::from(x) - i64::from(bounds.x)).clamp(0, max_x) as i32;
    let ay = (i64::from(y) - i64::from(bounds.y)).clamp(0, max_y) as i32;
    (ax, ay)
}

fn button_to_key(button: MouseButton) -> Key {
    match button {
        MouseButton::Left => Key::BTN_LEFT,
        MouseButton::Right => Key::BTN_RIGHT,
        MouseButton::Middle => Key::BTN_MIDDLE,
    }
}

fn build_hotkey_chord(keys: &[String]) -> Result<Vec<Key>> {
    if keys.is_empty() {
        bail!("hotkey requires at least one key");
    }
    let parsed: Vec<(Key, bool)> = keys
        .iter()
        .map(|k| parse_key_with_shift(k))
        .collect::<Result<Vec<_>>>()?;

    let has_shift = parsed
        .iter()
        .any(|&(k, _)| matches!(k, Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT));
    let needs_shift = parsed.iter().any(|&(_, shift)| shift);

    let mut chord = Vec::with_capacity(parsed.len() + usize::from(needs_shift && !has_shift));
    if needs_shift && !has_shift {
        chord.push(Key::KEY_LEFTSHIFT);
    }
    for (k, _) in parsed {
        chord.push(k);
    }
    Ok(chord)
}

/// Map a human-readable key name (e.g. `"ctrl"`, `"super"`, `"plus"`, `"?"`, `" "`)
/// to `(evdev::Key, needs_shift)`.
pub fn parse_key_with_shift(name: &str) -> Result<(Key, bool)> {
    if name == " " {
        return Ok((Key::KEY_SPACE, false));
    }
    let lower = name.trim().to_ascii_lowercase();
    let pair = match lower.as_str() {
        "ctrl" | "control" | "lctrl" | "leftctrl" => (Key::KEY_LEFTCTRL, false),
        "rctrl" | "rightctrl" => (Key::KEY_RIGHTCTRL, false),
        "shift" | "lshift" | "leftshift" => (Key::KEY_LEFTSHIFT, false),
        "rshift" | "rightshift" => (Key::KEY_RIGHTSHIFT, false),
        "alt" | "lalt" | "leftalt" => (Key::KEY_LEFTALT, false),
        "ralt" | "rightalt" | "altgr" => (Key::KEY_RIGHTALT, false),
        "super" | "meta" | "win" | "cmd" | "lsuper" | "leftmeta" => (Key::KEY_LEFTMETA, false),
        "rsuper" | "rmeta" | "rightmeta" => (Key::KEY_RIGHTMETA, false),
        "enter" | "return" => (Key::KEY_ENTER, false),
        "esc" | "escape" => (Key::KEY_ESC, false),
        "tab" => (Key::KEY_TAB, false),
        "space" => (Key::KEY_SPACE, false),
        "backspace" | "bs" => (Key::KEY_BACKSPACE, false),
        "delete" | "del" => (Key::KEY_DELETE, false),
        "insert" | "ins" => (Key::KEY_INSERT, false),
        "home" => (Key::KEY_HOME, false),
        "end" => (Key::KEY_END, false),
        "pageup" | "pgup" => (Key::KEY_PAGEUP, false),
        "pagedown" | "pgdn" => (Key::KEY_PAGEDOWN, false),
        "up" => (Key::KEY_UP, false),
        "down" => (Key::KEY_DOWN, false),
        "left" => (Key::KEY_LEFT, false),
        "right" => (Key::KEY_RIGHT, false),
        "capslock" => (Key::KEY_CAPSLOCK, false),
        "print" | "printscreen" => (Key::KEY_SYSRQ, false),
        "menu" => (Key::KEY_COMPOSE, false),
        "pause" => (Key::KEY_PAUSE, false),
        "plus" => (Key::KEY_EQUAL, true),
        "minus" => (Key::KEY_MINUS, false),
        "equal" => (Key::KEY_EQUAL, false),
        "comma" => (Key::KEY_COMMA, false),
        "period" | "dot" => (Key::KEY_DOT, false),
        "slash" => (Key::KEY_SLASH, false),
        "backslash" => (Key::KEY_BACKSLASH, false),
        "semicolon" => (Key::KEY_SEMICOLON, false),
        "grave" => (Key::KEY_GRAVE, false),
        "f1" => (Key::KEY_F1, false),
        "f2" => (Key::KEY_F2, false),
        "f3" => (Key::KEY_F3, false),
        "f4" => (Key::KEY_F4, false),
        "f5" => (Key::KEY_F5, false),
        "f6" => (Key::KEY_F6, false),
        "f7" => (Key::KEY_F7, false),
        "f8" => (Key::KEY_F8, false),
        "f9" => (Key::KEY_F9, false),
        "f10" => (Key::KEY_F10, false),
        "f11" => (Key::KEY_F11, false),
        "f12" => (Key::KEY_F12, false),
        s if s.chars().count() == 1 => {
            let ch = s.chars().next().unwrap();
            match ascii_to_key(ch) {
                Some(p) => p,
                None => bail!("Unsupported key name `{name}`"),
            }
        }
        _ => bail!("Unsupported key name `{name}`"),
    };
    Ok(pair)
}

/// Modifier bitmask matching Hyprland / XKB modifier bits (`shift=1`, `ctrl=4`, `alt=8`, `super=64`).
pub const MOD_SHIFT: u32 = 1;
pub const MOD_CTRL: u32 = 4;
pub const MOD_ALT: u32 = 8;
pub const MOD_SUPER: u32 = 64;
/// Normalized mask of the modifiers `/dev/uinput` key chords can produce.
pub const MOD_MASK: u32 = MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_SUPER;

/// A compositor-level keyboard shortcut binding that would act outside the handover window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositorBinding {
    /// Normalized modifier bits (`MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_SUPER`).
    pub modmask: u32,
    /// Trigger key (`None` for a catch-all binding or modifier-only binding).
    pub key: Option<Key>,
    /// True when the compositor marks this binding as catching every key in the active submap.
    pub catch_all: bool,
    /// Human-readable label (binding description or dispatcher name) for refusal messages.
    pub description: String,
}

/// Compositor key-binding state snapshotted when a handover starts.
#[derive(Debug, Clone, Default)]
pub enum HandoverBindings {
    /// Backend does not expose live bindings; enforce the static safety denylist only.
    #[default]
    StaticOnly,
    /// Live compositor bindings loaded at handover start (enforced on top of the static denylist).
    Live(std::sync::Arc<Vec<CompositorBinding>>),
    /// Backend supports live bindings, but reading them failed — fail closed on all uinput keys.
    LoadFailed(String),
}

/// Map a Hyprland / XKB keysym name (as emitted by `hyprctl binds -j`, e.g. `"T"`, `"RETURN"`,
/// `"SPACE"`, `"Tab"`, `"ISO_Left_Tab"`, `"Page_Up"`, `"left"`, `"PRINT"`) to
/// `(evdev::Key, implied_modmask)`.
///
/// Returns `None` for keys our uinput key parser cannot emit (e.g. `XF86Audio*`, `XF86Mon*`,
/// mouse pseudo-keys). Case-insensitive for letters WITHOUT adding `MOD_SHIFT` (Hyprland
/// serializes `"T"` in uppercase even when Shift is not in `modmask`).
pub fn parse_hyprland_key_name(name: &str) -> Option<(Key, u32)> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mouse") || lower.starts_with("xf86") {
        return None;
    }
    let pair = match lower.as_str() {
        "return" | "enter" | "kp_enter" => (Key::KEY_ENTER, 0),
        "escape" | "esc" => (Key::KEY_ESC, 0),
        "tab" => (Key::KEY_TAB, 0),
        "iso_left_tab" => (Key::KEY_TAB, MOD_SHIFT),
        "space" => (Key::KEY_SPACE, 0),
        "backspace" | "bs" => (Key::KEY_BACKSPACE, 0),
        "delete" | "del" => (Key::KEY_DELETE, 0),
        "insert" | "ins" => (Key::KEY_INSERT, 0),
        "home" => (Key::KEY_HOME, 0),
        "end" => (Key::KEY_END, 0),
        "page_up" | "pageup" | "prior" | "pgup" => (Key::KEY_PAGEUP, 0),
        "page_down" | "pagedown" | "next" | "pgdn" => (Key::KEY_PAGEDOWN, 0),
        "up" => (Key::KEY_UP, 0),
        "down" => (Key::KEY_DOWN, 0),
        "left" => (Key::KEY_LEFT, 0),
        "right" => (Key::KEY_RIGHT, 0),
        "caps_lock" | "capslock" => (Key::KEY_CAPSLOCK, 0),
        "print" | "printscreen" | "sys_req" | "sysrq" => (Key::KEY_SYSRQ, 0),
        "menu" => (Key::KEY_COMPOSE, 0),
        "pause" => (Key::KEY_PAUSE, 0),
        "minus" => (Key::KEY_MINUS, 0),
        "equal" => (Key::KEY_EQUAL, 0),
        "plus" => (Key::KEY_EQUAL, MOD_SHIFT),
        "underscore" => (Key::KEY_MINUS, MOD_SHIFT),
        "comma" => (Key::KEY_COMMA, 0),
        "period" | "dot" => (Key::KEY_DOT, 0),
        "less" => (Key::KEY_COMMA, MOD_SHIFT),
        "greater" => (Key::KEY_DOT, MOD_SHIFT),
        "slash" => (Key::KEY_SLASH, 0),
        "question" => (Key::KEY_SLASH, MOD_SHIFT),
        "backslash" => (Key::KEY_BACKSLASH, 0),
        "bar" => (Key::KEY_BACKSLASH, MOD_SHIFT),
        "semicolon" => (Key::KEY_SEMICOLON, 0),
        "colon" => (Key::KEY_SEMICOLON, MOD_SHIFT),
        "apostrophe" => (Key::KEY_APOSTROPHE, 0),
        "quotedbl" => (Key::KEY_APOSTROPHE, MOD_SHIFT),
        "grave" => (Key::KEY_GRAVE, 0),
        "asciitilde" => (Key::KEY_GRAVE, MOD_SHIFT),
        "bracketleft" => (Key::KEY_LEFTBRACE, 0),
        "braceleft" => (Key::KEY_LEFTBRACE, MOD_SHIFT),
        "bracketright" => (Key::KEY_RIGHTBRACE, 0),
        "braceright" => (Key::KEY_RIGHTBRACE, MOD_SHIFT),
        "exclam" => (Key::KEY_1, MOD_SHIFT),
        "at" => (Key::KEY_2, MOD_SHIFT),
        "numbersign" => (Key::KEY_3, MOD_SHIFT),
        "dollar" => (Key::KEY_4, MOD_SHIFT),
        "percent" => (Key::KEY_5, MOD_SHIFT),
        "asciicircum" => (Key::KEY_6, MOD_SHIFT),
        "ampersand" => (Key::KEY_7, MOD_SHIFT),
        "asterisk" => (Key::KEY_8, MOD_SHIFT),
        "parenleft" => (Key::KEY_9, MOD_SHIFT),
        "parenright" => (Key::KEY_0, MOD_SHIFT),
        "super_l" | "meta_l" | "lsuper" => (Key::KEY_LEFTMETA, 0),
        "super_r" | "meta_r" | "rsuper" => (Key::KEY_RIGHTMETA, 0),
        "alt_l" => (Key::KEY_LEFTALT, 0),
        "alt_r" | "iso_level3_shift" => (Key::KEY_RIGHTALT, 0),
        "control_l" => (Key::KEY_LEFTCTRL, 0),
        "control_r" => (Key::KEY_RIGHTCTRL, 0),
        "shift_l" => (Key::KEY_LEFTSHIFT, 0),
        "shift_r" => (Key::KEY_RIGHTSHIFT, 0),
        "f1" => (Key::KEY_F1, 0),
        "f2" => (Key::KEY_F2, 0),
        "f3" => (Key::KEY_F3, 0),
        "f4" => (Key::KEY_F4, 0),
        "f5" => (Key::KEY_F5, 0),
        "f6" => (Key::KEY_F6, 0),
        "f7" => (Key::KEY_F7, 0),
        "f8" => (Key::KEY_F8, 0),
        "f9" => (Key::KEY_F9, 0),
        "f10" => (Key::KEY_F10, 0),
        "f11" => (Key::KEY_F11, 0),
        "f12" => (Key::KEY_F12, 0),
        s if s.chars().count() == 1 => {
            let ch = s.chars().next()?;
            let (k, shifted) = ascii_to_key(ch)?;
            let extra = if shifted && !ch.is_ascii_alphabetic() {
                MOD_SHIFT
            } else {
                0
            };
            (k, extra)
        }
        _ => return None,
    };
    Some(pair)
}

fn is_modifier_key(k: Key) -> bool {
    matches!(
        k,
        Key::KEY_LEFTCTRL
            | Key::KEY_RIGHTCTRL
            | Key::KEY_LEFTSHIFT
            | Key::KEY_RIGHTSHIFT
            | Key::KEY_LEFTALT
            | Key::KEY_RIGHTALT
            | Key::KEY_LEFTMETA
            | Key::KEY_RIGHTMETA
    )
}

fn chord_modmask(chord: &[Key]) -> u32 {
    let mut m = 0u32;
    for &k in chord {
        match k {
            Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT => m |= MOD_SHIFT,
            Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL => m |= MOD_CTRL,
            Key::KEY_LEFTALT | Key::KEY_RIGHTALT => m |= MOD_ALT,
            Key::KEY_LEFTMETA | Key::KEY_RIGHTMETA => m |= MOD_SUPER,
            _ => {}
        }
    }
    m
}

fn binding_matches_chord(b: &CompositorBinding, chord_mods: u32, chord: &[Key]) -> bool {
    let b_mods = b.modmask & MOD_MASK;
    if b.catch_all {
        return b_mods == 0 || b_mods == chord_mods;
    }
    match b.key {
        Some(bk) => {
            if is_modifier_key(bk) {
                // Modifier-key binding (e.g. `Super_L` with modmask 0): matches if the key is in
                // the chord and any additional modifiers match.
                let bk_mod = chord_modmask(&[bk]);
                let rest_mods = chord_mods & !bk_mod;
                chord.contains(&bk) && (b_mods == chord_mods || b_mods == rest_mods)
            } else {
                b_mods == chord_mods && chord.contains(&bk)
            }
        }
        None => {
            // Modifier-only binding (no trigger key, non-catch-all): matches when the chord only
            // contains those modifiers.
            b_mods != 0 && b_mods == chord_mods && chord.iter().all(|&k| is_modifier_key(k))
        }
    }
}

/// Map a human-readable key name (e.g. `"ctrl"`, `"super"`, `"enter"`, `"a"`, `"f5"`)
/// to an `evdev::Key`.
pub fn parse_key_name(name: &str) -> Result<Key> {
    parse_key_with_shift(name).map(|(k, _)| k)
}

/// Refuse key chords that act on the compositor or desktop session rather than the focused window
/// during an interactive handover (where there is no per-step approval card).
///
/// Always checks the resolved `evdev::Key` values (so aliases like `super`, `meta`, `win`, `cmd`,
/// `rsuper`, `rightmeta` are all caught identically).
pub fn check_handover_keys(keys: &[String]) -> Result<()> {
    check_handover_keys_with_bindings(keys, &HandoverBindings::StaticOnly)
}

/// Like [`check_handover_keys`], additionally enforcing live compositor key bindings (e.g. from
/// `hyprctl binds -j`) and failing closed when reading live bindings failed.
pub fn check_handover_keys_with_bindings(
    keys: &[String],
    bindings: &HandoverBindings,
) -> Result<()> {
    let chord = build_hotkey_chord(keys)?;
    let has_meta = chord
        .iter()
        .any(|&k| matches!(k, Key::KEY_LEFTMETA | Key::KEY_RIGHTMETA));
    let has_alt = chord
        .iter()
        .any(|&k| matches!(k, Key::KEY_LEFTALT | Key::KEY_RIGHTALT));
    let has_ctrl = chord
        .iter()
        .any(|&k| matches!(k, Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL));
    let has_sysrq = chord.contains(&Key::KEY_SYSRQ);

    let reason: Option<&'static str> = if has_meta {
        Some("Super/Meta keys are compositor shortcuts")
    } else if has_sysrq {
        Some("PrintScreen/SysRq is a global desktop shortcut")
    } else if has_ctrl && has_alt {
        if chord.iter().any(|&k| {
            matches!(
                k,
                Key::KEY_F1
                    | Key::KEY_F2
                    | Key::KEY_F3
                    | Key::KEY_F4
                    | Key::KEY_F5
                    | Key::KEY_F6
                    | Key::KEY_F7
                    | Key::KEY_F8
                    | Key::KEY_F9
                    | Key::KEY_F10
                    | Key::KEY_F11
                    | Key::KEY_F12
            )
        }) {
            Some("Ctrl+Alt+F1..F12 switches virtual terminals")
        } else if chord.contains(&Key::KEY_DELETE) {
            Some("Ctrl+Alt+Delete is a system shortcut")
        } else if chord.contains(&Key::KEY_BACKSPACE) {
            Some("Ctrl+Alt+Backspace is a compositor/session shortcut")
        } else if chord.iter().any(|&k| {
            matches!(
                k,
                Key::KEY_LEFT | Key::KEY_RIGHT | Key::KEY_UP | Key::KEY_DOWN
            )
        }) {
            Some("Ctrl+Alt+Arrow switches workspaces")
        } else {
            None
        }
    } else if has_alt {
        if chord.contains(&Key::KEY_TAB) {
            Some("Alt+Tab switches windows")
        } else if chord.contains(&Key::KEY_ESC) {
            Some("Alt+Escape switches windows")
        } else if chord.contains(&Key::KEY_F1) {
            Some("Alt+F1 opens the desktop overview/launcher")
        } else if chord.contains(&Key::KEY_F2) {
            Some("Alt+F2 opens the application launcher")
        } else if chord.contains(&Key::KEY_F4) {
            Some("Alt+F4 closes windows at the compositor level")
        } else if chord.contains(&Key::KEY_SPACE) {
            Some("Alt+Space opens the compositor window menu")
        } else {
            None
        }
    } else {
        None
    };

    if let Some(why) = reason {
        bail!(
            "Input blocked: hotkey `{}` is not allowed during a handover ({why}). Request a step lease via `desktop_request_screen` if the user should explicitly approve this shortcut.",
            keys.join("+")
        );
    }

    match bindings {
        HandoverBindings::StaticOnly => Ok(()),
        HandoverBindings::LoadFailed(err) => bail!(
            "Input blocked: hotkey `{}` refused during handover because live compositor key bindings could not be loaded ({err}). Request a step lease via `desktop_request_screen` instead.",
            keys.join("+")
        ),
        HandoverBindings::Live(list) => {
            let mods = chord_modmask(&chord);
            if let Some(hit) = list.iter().find(|b| binding_matches_chord(b, mods, &chord)) {
                let desc = if hit.description.is_empty() {
                    "configured compositor shortcut"
                } else {
                    hit.description.as_str()
                };
                bail!(
                    "Input blocked: hotkey `{}` is not allowed during a handover (matches live compositor binding: {desc}). Request a step lease via `desktop_request_screen` if the user should explicitly approve this shortcut.",
                    keys.join("+")
                );
            }
            Ok(())
        }
    }
}

/// Check printable ASCII typing (`desktop_type` direct uinput path) against live compositor
/// bindings during a handover (fails closed on [`HandoverBindings::LoadFailed`], and refuses
/// characters that match an active bare/Shift compositor binding or catch-all submap).
pub fn check_handover_ascii_with_bindings(text: &str, bindings: &HandoverBindings) -> Result<()> {
    match bindings {
        HandoverBindings::StaticOnly => Ok(()),
        HandoverBindings::LoadFailed(err) => bail!(
            "Input blocked: typing via /dev/uinput refused during handover because live compositor key bindings could not be loaded ({err})."
        ),
        HandoverBindings::Live(list) => {
            if list.is_empty() {
                return Ok(());
            }
            for ch in text.chars() {
                let Some((key, shifted)) = ascii_to_key(ch) else {
                    continue;
                };
                let (mods, chord): (u32, &[Key]) = if shifted {
                    (MOD_SHIFT, &[Key::KEY_LEFTSHIFT, key])
                } else {
                    (0, &[key])
                };
                if let Some(hit) = list.iter().find(|b| binding_matches_chord(b, mods, chord)) {
                    let desc = if hit.description.is_empty() {
                        "configured compositor shortcut"
                    } else {
                        hit.description.as_str()
                    };
                    bail!(
                        "Input blocked: character `{ch}` is not allowed during a handover (matches live compositor binding: {desc})."
                    );
                }
            }
            Ok(())
        }
    }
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
        Key::KEY_PAUSE,
        Key::KEY_LEFTMETA,
        Key::KEY_RIGHTMETA,
        Key::KEY_COMPOSE,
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
    fn local_approach_stays_near_target_and_handles_negative_origin_edges() {
        let bounds = Rect::new(0, 0, 1920, 1080);
        // Interior target approaches from 12 px left in 2 steps (3 deduplicated points).
        assert_eq!(
            local_approach_abs(bounds, (100, 40)),
            vec![(88, 40), (94, 40), (100, 40)]
        );
        // Left edge approaches from 12 px right.
        assert_eq!(
            local_approach_abs(bounds, (0, 5)),
            vec![(12, 5), (6, 5), (0, 5)]
        );
        // Negative-origin monitor right edge (logical x = -1 maps to abs x = 1919):
        // must nudge inward inside clamped device coordinates, never clamping onto target!
        let neg_bounds = Rect::new(-1920, 0, 1920, 1080);
        assert_eq!(
            local_approach_abs(neg_bounds, (-1, 500)),
            vec![(1907, 500), (1913, 500), (1919, 500)]
        );
        // 1x1 display deduplicates cleanly to single point.
        assert_eq!(
            local_approach_abs(Rect::new(0, 0, 1, 1), (0, 0)),
            vec![(0, 0)]
        );
    }

    #[test]
    fn maps_negative_origin_multi_monitor_coords_without_overflow() {
        let bounds = Rect::new(-1920, 0, 3200, 1080);
        assert_eq!(map_logical_to_abs(bounds, -1920, 0), (0, 0));
        assert_eq!(map_logical_to_abs(bounds, 0, 540), (1920, 540));
        assert_eq!(map_logical_to_abs(bounds, 9999, 9999), (3199, 1079));
        // Extreme i32 values must not overflow.
        assert_eq!(map_logical_to_abs(bounds, i32::MIN, i32::MAX), (0, 1079));
        assert_eq!(map_logical_to_abs(bounds, i32::MAX, i32::MIN), (3199, 0));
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
    fn parses_key_names_aliases_space_and_shift_chords() {
        assert_eq!(parse_key_name("ctrl").unwrap(), Key::KEY_LEFTCTRL);
        assert_eq!(parse_key_name("Super").unwrap(), Key::KEY_LEFTMETA);
        assert_eq!(parse_key_name("F12").unwrap(), Key::KEY_F12);
        assert_eq!(parse_key_name("p").unwrap(), Key::KEY_P);
        assert_eq!(parse_key_name(" ").unwrap(), Key::KEY_SPACE);
        assert_eq!(parse_key_name("menu").unwrap(), Key::KEY_COMPOSE);
        assert_eq!(parse_key_name("pause").unwrap(), Key::KEY_PAUSE);
        assert_eq!(parse_key_name("dot").unwrap(), Key::KEY_DOT);
        assert_eq!(parse_key_name("period").unwrap(), Key::KEY_DOT);
        assert_eq!(parse_key_name("minus").unwrap(), Key::KEY_MINUS);
        assert_eq!(parse_key_name("equal").unwrap(), Key::KEY_EQUAL);
        assert_eq!(parse_key_name("comma").unwrap(), Key::KEY_COMMA);
        assert_eq!(parse_key_name("slash").unwrap(), Key::KEY_SLASH);
        assert_eq!(parse_key_name("backslash").unwrap(), Key::KEY_BACKSLASH);
        assert_eq!(parse_key_name("semicolon").unwrap(), Key::KEY_SEMICOLON);
        assert_eq!(parse_key_name("grave").unwrap(), Key::KEY_GRAVE);
        assert!(parse_key_name("nonexistent_key").is_err());

        // Shifted symbols auto-inject KEY_LEFTSHIFT in chords unless already held.
        assert_eq!(parse_key_with_shift("+").unwrap(), (Key::KEY_EQUAL, true));
        assert_eq!(
            parse_key_with_shift("plus").unwrap(),
            (Key::KEY_EQUAL, true)
        );
        assert_eq!(parse_key_with_shift("?").unwrap(), (Key::KEY_SLASH, true));

        let chord = build_hotkey_chord(&["ctrl".into(), "+".into()]).unwrap();
        assert_eq!(
            chord,
            vec![Key::KEY_LEFTSHIFT, Key::KEY_LEFTCTRL, Key::KEY_EQUAL]
        );
        let chord_q = build_hotkey_chord(&["?".into()]).unwrap();
        assert_eq!(chord_q, vec![Key::KEY_LEFTSHIFT, Key::KEY_SLASH]);
        // Don't duplicate shift when already specified.
        let chord_explicit =
            build_hotkey_chord(&["ctrl".into(), "shift".into(), "+".into()]).unwrap();
        assert_eq!(
            chord_explicit,
            vec![Key::KEY_LEFTCTRL, Key::KEY_LEFTSHIFT, Key::KEY_EQUAL]
        );
        assert!(build_hotkey_chord(&[]).is_err());
    }

    #[test]
    fn check_handover_keys_blocks_compositor_shortcuts_and_allows_app_keys() {
        let to_vec = |ks: &[&str]| -> Vec<String> { ks.iter().map(|s| (*s).to_string()).collect() };

        for blocked in [
            &["super"][..],
            &["super", "1"][..],
            &["Meta", "Return"][..],
            &["win", "shift", "e"][..],
            &["cmd", "q"][..],
            &["rsuper"][..],
            &["rightmeta", "d"][..],
            &["alt", "tab"][..],
            &["alt", "shift", "tab"][..],
            &["alt", "escape"][..],
            &["alt", "f1"][..],
            &["alt", "f2"][..],
            &["alt", "f4"][..],
            &["alt", "space"][..],
            &["ctrl", "alt", "f2"][..],
            &["ctrl", "alt", "delete"][..],
            &["ctrl", "alt", "backspace"][..],
            &["ctrl", "alt", "right"][..],
            &["printscreen"][..],
            &["print"][..],
        ] {
            let err = check_handover_keys(&to_vec(blocked)).expect_err(&format!(
                "expected {blocked:?} to be refused during handover"
            ));
            assert!(
                err.to_string().contains("not allowed during a handover"),
                "{blocked:?}: {err}"
            );
        }

        for allowed in [
            &["ctrl", "c"][..],
            &["ctrl", "shift", "v"][..],
            &["ctrl", "l"][..],
            &["alt", "left"][..],
            &["alt", "right"][..],
            &["Return"][..],
            &["Escape"][..],
            &["Tab"][..],
            &["f5"][..],
            &["a"][..],
        ] {
            check_handover_keys(&to_vec(allowed))
                .unwrap_or_else(|e| panic!("expected {allowed:?} to be allowed: {e:#}"));
        }
    }
}
