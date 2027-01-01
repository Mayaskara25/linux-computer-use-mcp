//! Which input may run at the same time.
//!
//! Background (AT-SPI) actions share [`SharedDaemon::input_lock`] and take turns per app; real
//! input, focus changes and leases hold it alone. The lock is fair: once real input waits, no new
//! background action starts, so neither side starves.
//!
//! Lock order: an app's turn first, then `input_lock`. A task that holds `input_lock` waits for
//! neither, and switching to exclusive access lets go of the shared access before waiting, so two
//! calls can never wait for each other.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use tokio::sync::{OwnedMutexGuard, RwLockReadGuard, RwLockWriteGuard};

use super::{InputState, SharedDaemon};
use crate::types::WindowInfo;

/// What counts as one app: its process, or the window when the process is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum AppKey {
    Pid(i32),
    Window(String),
}

impl AppKey {
    pub(super) fn of(w: &WindowInfo) -> Self {
        match w.pid {
            Some(p) if p > 0 => Self::Pid(p),
            _ => Self::Window(w.id.clone()),
        }
    }
}

/// One lock per app with a running or waiting background action.
#[derive(Default)]
pub(super) struct AppTurns(std::sync::Mutex<HashMap<AppKey, Arc<tokio::sync::Mutex<()>>>>);

impl AppTurns {
    async fn take(&self, key: &AppKey) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().unwrap_or_else(|e| e.into_inner());
            turns.retain(|_, t| Arc::strong_count(t) > 1);
            Arc::clone(turns.entry(key.clone()).or_default())
        };
        turn.lock_owned().await
    }
}

enum Hold<'a> {
    /// A read-only call.
    None,
    Shared {
        _lock: RwLockReadGuard<'a, InputState>,
    },
    Exclusive(RwLockWriteGuard<'a, InputState>),
    /// Exclusive access held by the caller (an approved lease).
    Lent(&'a mut InputState),
}

/// What a running call may do. [`InputState`], and so every real input, can only be reached with
/// exclusive access.
pub(super) struct InputAccess<'a> {
    daemon: &'a SharedDaemon,
    hold: Hold<'a>,
    /// The app whose turn this call has, and the window it was found by.
    app: Option<(AppKey, String, OwnedMutexGuard<()>)>,
    switched: bool,
    /// The windows once a switch to exclusive access was through: what changed while waiting for
    /// it was not this call's doing.
    pub(super) windows_at_switch: Option<Vec<WindowInfo>>,
}

impl<'a> InputAccess<'a> {
    fn new(daemon: &'a SharedDaemon, hold: Hold<'a>) -> Self {
        Self {
            daemon,
            hold,
            app: None,
            switched: false,
            windows_at_switch: None,
        }
    }

    pub(super) fn none(daemon: &'a SharedDaemon) -> Self {
        Self::new(daemon, Hold::None)
    }

    pub(super) fn lent(daemon: &'a SharedDaemon, input: &'a mut InputState) -> Self {
        Self::new(daemon, Hold::Lent(input))
    }

    pub(super) async fn exclusive(daemon: &'a SharedDaemon) -> Self {
        Self::new(daemon, Hold::Exclusive(daemon.input_lock.write().await))
    }

    /// Shared access for a background action on `window`, once it is its app's turn.
    pub(super) async fn background(daemon: &'a SharedDaemon, window: &WindowInfo) -> Self {
        let key = AppKey::of(window);
        let turn = daemon.app_turns.take(&key).await;
        let lock = daemon.input_lock.read().await;
        let mut access = Self::new(daemon, Hold::Shared { _lock: lock });
        access.app = Some((key, window.id.clone(), turn));
        access
    }

    pub(super) fn is_none(&self) -> bool {
        matches!(self.hold, Hold::None)
    }

    pub(super) fn is_shared(&self) -> bool {
        matches!(self.hold, Hold::Shared { .. })
    }

    /// Whether this call waited for exclusive access after it had started in the background:
    /// window lists from before that are stale.
    pub(super) fn switched(&self) -> bool {
        self.switched
    }

    pub(super) fn has_turn_of_window(&self, id: &str) -> bool {
        self.app.as_ref().is_some_and(|(_, w, _)| w == id)
    }

    pub(super) fn has_turn_of_app(&self, key: &AppKey) -> bool {
        self.app.as_ref().is_some_and(|(k, _, _)| k == key)
    }

    /// Swap shared for exclusive access. Others may run in between, so the caller must check every
    /// guard again: use `ClientSession::switch_to_exclusive`.
    pub(super) async fn make_exclusive(&mut self) {
        if self.is_shared() {
            self.hold = Hold::None;
            self.hold = Hold::Exclusive(self.daemon.input_lock.write().await);
            self.switched = true;
        }
    }

    pub(super) fn state_opt(&mut self) -> Option<&mut InputState> {
        match &mut self.hold {
            Hold::Exclusive(guard) => Some(guard),
            Hold::Lent(input) => Some(input),
            Hold::None | Hold::Shared { .. } => None,
        }
    }

    /// The virtual input device state, for real input.
    pub(super) fn state(&mut self) -> Result<&mut InputState> {
        self.state_opt().ok_or_else(|| {
            anyhow!("Internal error: real input without exclusive access. No input was sent")
        })
    }
}

/// A background action that is running now.
struct Running {
    id: u64,
    window: String,
    pid: Option<i32>,
    /// The window the user was in when it started.
    user: Option<WindowInfo>,
}

impl Running {
    fn owns(&self, w: &WindowInfo) -> bool {
        w.id == self.window || (self.pid.is_some() && w.pid == self.pid)
    }
}

/// The background actions running now, so that one does not take a focus change another one's app
/// made for the user's or for its own.
#[derive(Default)]
pub(super) struct BackgroundActions {
    running: std::sync::Mutex<Vec<Running>>,
    next_id: std::sync::atomic::AtomicU64,
}

/// Removes its action from [`BackgroundActions`] when dropped.
pub(super) struct BackgroundAction<'a> {
    all: &'a BackgroundActions,
    id: u64,
}

impl BackgroundActions {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Running>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register an action on `target`. When the focused window in `before` is one that another
    /// running action's app took focus with, `before` is corrected to the window the user was in.
    pub(super) fn begin(&self, target: &str, before: &mut [WindowInfo]) -> BackgroundAction<'_> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut running = self.lock();
        if let Some(f) = before.iter().find(|w| w.focused)
            && let Some(user) = running
                .iter()
                .filter(|r| r.owns(f))
                .find_map(|r| r.user.as_ref().filter(|u| !r.owns(u)))
                .map(|u| u.id.clone())
            && before.iter().any(|w| w.id == user)
        {
            for w in before.iter_mut() {
                w.focused = w.id == user;
            }
        }
        running.push(Running {
            id,
            window: target.to_string(),
            pid: before
                .iter()
                .find(|w| w.id == target)
                .and_then(|w| w.pid)
                .filter(|p| *p > 0),
            user: before.iter().find(|w| w.focused).cloned(),
        });
        BackgroundAction { all: self, id }
    }
}

impl BackgroundAction<'_> {
    /// Whether `focused` belongs to the app of another running action, which gives the focus back
    /// itself.
    pub(super) fn is_anothers(&self, focused: &WindowInfo) -> bool {
        let running = self.all.lock();
        let mine = running.iter().any(|r| r.id == self.id && r.owns(focused));
        !mine && running.iter().any(|r| r.id != self.id && r.owns(focused))
    }
}

impl Drop for BackgroundAction<'_> {
    fn drop(&mut self) {
        self.all.lock().retain(|r| r.id != self.id);
    }
}
