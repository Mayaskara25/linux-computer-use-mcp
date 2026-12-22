//! Pointer and keyboard of a virtual screen, through the wlroots virtual-input protocols. Takes the
//! same evdev events as `/dev/uinput`, so motion, clicks and typing are shared with the real driver.

use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use evdev::{AbsoluteAxisType, EventType, InputEvent, Key, RelativeAxisType};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::input::uinput::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER};
use crate::screen::ScreenEnv;

/// US layout whatever the user's own layout is: our key codes assume it.
const KEYMAP: &str = "xkb_keymap {
  xkb_keycodes { include \"evdev+aliases(qwerty)\" };
  xkb_types { include \"complete\" };
  xkb_compat { include \"complete\" };
  xkb_symbols { include \"pc+us+inet(evdev)\" };
};
";

/// Distance one wheel notch reports, as libinput does.
const NOTCH: f64 = 15.0;

struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);

/// The connection both devices share.
pub struct Link {
    conn: Connection,
    queue: std::sync::Mutex<EventQueue<State>>,
    start: Instant,
}

impl Link {
    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    /// Send what was queued and notice a compositor that has gone away or refused something.
    fn flush(&self) -> std::io::Result<()> {
        let gone = |e: String| {
            std::io::Error::other(format!("the virtual screen's compositor is gone: {e}"))
        };
        self.conn.flush().map_err(|e| gone(e.to_string()))?;
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(guard) = q.prepare_read() {
            // Never blocks: `WouldBlock` just means there was nothing to read.
            let _ = guard.read();
        }
        q.dispatch_pending(&mut State)
            .map_err(|e| gone(e.to_string()))?;
        Ok(())
    }
}

pub struct VirtualPointer {
    link: Arc<Link>,
    dev: ZwlrVirtualPointerV1,
    extent: (u32, u32),
    pos: (u32, u32),
}

pub struct VirtualKeyboard {
    link: Arc<Link>,
    dev: ZwpVirtualKeyboardV1,
    mods: u32,
}

/// Create both devices on `env`'s compositor; positions are pixels within `extent`.
pub fn connect(env: &ScreenEnv, extent: (u32, u32)) -> Result<(VirtualPointer, VirtualKeyboard)> {
    let path = env.wayland_socket();
    let stream = UnixStream::connect(&path)
        .with_context(|| format!("connecting to the virtual screen at {}", path.display()))?;
    let conn = Connection::from_socket(stream).context("virtual screen connection")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).context("no wl_seat")?;
    let pointers: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .map_err(|e| anyhow!("the compositor has no virtual pointer: {e}"))?;
    let keyboards: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| anyhow!("the compositor has no virtual keyboard: {e}"))?;
    let pointer = pointers.create_virtual_pointer(Some(&seat), &qh, ());
    let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());

    let fd = rustix::fs::memfd_create("ldm-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(KEYMAP.as_bytes())?;
    file.write_all(&[0])?;
    keyboard.keymap(
        wl_keyboard::KeymapFormat::XkbV1.into(),
        file.as_fd(),
        KEYMAP.len() as u32 + 1,
    );
    queue
        .roundtrip(&mut State)
        .context("creating the virtual pointer and keyboard")?;

    let link = Arc::new(Link {
        conn,
        queue: std::sync::Mutex::new(queue),
        start: Instant::now(),
    });
    Ok((
        VirtualPointer {
            link: Arc::clone(&link),
            dev: pointer,
            extent,
            pos: (0, 0),
        },
        VirtualKeyboard {
            link,
            dev: keyboard,
            mods: 0,
        },
    ))
}

/// What a batch of evdev pointer events means in Wayland terms.
#[derive(Debug, PartialEq)]
enum PointerOp {
    Move(u32, u32),
    Button(u32, bool),
    /// Vertical or horizontal wheel notches, positive down / right.
    Wheel {
        vertical: bool,
        notches: i32,
    },
}

fn pointer_ops(events: &[InputEvent], pos: &mut (u32, u32)) -> Vec<PointerOp> {
    let mut ops = Vec::new();
    let mut moved = false;
    for e in events {
        match e.event_type() {
            EventType::ABSOLUTE => {
                let v = e.value().max(0) as u32;
                if e.code() == AbsoluteAxisType::ABS_X.0 {
                    pos.0 = v;
                    moved = true;
                } else if e.code() == AbsoluteAxisType::ABS_Y.0 {
                    pos.1 = v;
                    moved = true;
                }
            }
            EventType::KEY => ops.push(PointerOp::Button(e.code().into(), e.value() != 0)),
            // evdev counts wheel notches up as positive, Wayland down.
            EventType::RELATIVE if e.code() == RelativeAxisType::REL_WHEEL.0 => {
                ops.push(PointerOp::Wheel {
                    vertical: true,
                    notches: -e.value(),
                });
            }
            EventType::RELATIVE if e.code() == RelativeAxisType::REL_HWHEEL.0 => {
                ops.push(PointerOp::Wheel {
                    vertical: false,
                    notches: e.value(),
                });
            }
            _ => {}
        }
    }
    if moved {
        ops.insert(0, PointerOp::Move(pos.0, pos.1));
    }
    ops
}

impl VirtualPointer {
    pub fn emit(&mut self, events: &[InputEvent]) -> std::io::Result<()> {
        let t = self.link.time();
        for op in pointer_ops(events, &mut self.pos) {
            match op {
                PointerOp::Move(x, y) => {
                    self.dev
                        .motion_absolute(t, x, y, self.extent.0, self.extent.1);
                }
                PointerOp::Button(code, down) => {
                    let state = if down {
                        wl_pointer::ButtonState::Pressed
                    } else {
                        wl_pointer::ButtonState::Released
                    };
                    self.dev.button(t, code, state);
                }
                PointerOp::Wheel { vertical, notches } => {
                    let axis = if vertical {
                        wl_pointer::Axis::VerticalScroll
                    } else {
                        wl_pointer::Axis::HorizontalScroll
                    };
                    self.dev.axis_source(wl_pointer::AxisSource::Wheel);
                    self.dev
                        .axis_discrete(t, axis, f64::from(notches) * NOTCH, notches);
                }
            }
        }
        self.dev.frame();
        self.link.flush()
    }
}

fn modifier_bit(key: Key) -> u32 {
    match key {
        Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT => MOD_SHIFT,
        Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL => MOD_CTRL,
        Key::KEY_LEFTALT | Key::KEY_RIGHTALT => MOD_ALT,
        Key::KEY_LEFTMETA | Key::KEY_RIGHTMETA => MOD_SUPER,
        _ => 0,
    }
}

impl VirtualKeyboard {
    pub fn emit(&mut self, events: &[InputEvent]) -> std::io::Result<()> {
        for e in events.iter().filter(|e| e.event_type() == EventType::KEY) {
            let down = e.value() != 0;
            self.dev
                .key(self.link.time(), e.code().into(), u32::from(down));
            // The protocol leaves modifier state to the client.
            let bit = modifier_bit(Key::new(e.code()));
            if bit != 0 {
                if down {
                    self.mods |= bit;
                } else {
                    self.mods &= !bit;
                }
                self.dev.modifiers(self.mods, 0, 0, 0);
            }
        }
        self.link.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_events_become_wayland_requests() {
        let mut pos = (0, 0);
        let mv = [
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, 30),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, 40),
        ];
        assert_eq!(pointer_ops(&mv, &mut pos), vec![PointerOp::Move(30, 40)]);
        assert_eq!(pos, (30, 40));
        let click = [InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1)];
        assert_eq!(
            pointer_ops(&click, &mut pos),
            vec![PointerOp::Button(0x110, true)]
        );
        // One notch up in evdev is a negative vertical scroll in Wayland.
        let wheel = [
            InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_WHEEL.0, 1),
            InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_HWHEEL.0, 1),
        ];
        assert_eq!(
            pointer_ops(&wheel, &mut pos),
            vec![
                PointerOp::Wheel {
                    vertical: true,
                    notches: -1
                },
                PointerOp::Wheel {
                    vertical: false,
                    notches: 1
                }
            ]
        );
    }

    #[test]
    fn modifiers_use_their_xkb_bits() {
        assert_eq!(modifier_bit(Key::KEY_LEFTSHIFT), 1);
        assert_eq!(modifier_bit(Key::KEY_RIGHTCTRL), 4);
        assert_eq!(modifier_bit(Key::KEY_LEFTALT), 8);
        assert_eq!(modifier_bit(Key::KEY_LEFTMETA), 64);
        assert_eq!(modifier_bit(Key::KEY_A), 0);
    }
}
