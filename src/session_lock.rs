//! Lock-screen guard: refuse mutating desktop input while the session is locked.
//!
//! Detection order:
//! 1. `org.freedesktop.login1` on the system bus: resolve the session from `$XDG_SESSION_ID`
//!    (falling back to `GetSessionByPID(own pid)`, then to the user's graphical session: GNOME
//!    and Plasma start apps outside any session), then read `LockedHint`.
//! 2. Known Wayland screen lockers (`hyprlock`, `swaylock`, `gtklock`, `waylock`) running for
//!    the current UID, via a `/proc/<pid>/comm` scan (exact executable name, skipping zombies).
//!    Checked both as a fallback when logind is unavailable and when logind reports `LockedHint =
//!    false` (since lockers started directly without `loginctl lock-session` do not set it).
//! 3. If neither can determine a lock state, treat the session as unlocked and log once.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use async_trait::async_trait;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::activity::{current_uid, pid_alive};

pub const LOCKED_MESSAGE: &str =
    "Input blocked: session is locked (screen locker active). Unlock the screen first.";

/// Maximum age of a cached lock probe result so batches do not hit D-Bus / `/proc` per step.
pub const LOCK_CACHE_TTL: Duration = Duration::from_millis(750);

const LOGIND_TIMEOUT: Duration = Duration::from_millis(500);
/// logind's alias for the caller's session or, without one, the user's graphical session.
const GRAPHICAL_SESSION_PATH: &str = "/org/freedesktop/login1/session/auto";
const KNOWN_LOCKERS: &[&str] = &["hyprlock", "swaylock", "gtklock", "waylock"];

static UNKNOWN_LOGGED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Locked,
    Unlocked,
    Unknown,
}

/// Pure decision function: `Locked` blocks input; `Unlocked` and `Unknown` allow it.
pub fn lock_block_reason(state: LockState) -> Option<&'static str> {
    match state {
        LockState::Locked => Some(LOCKED_MESSAGE),
        LockState::Unlocked | LockState::Unknown => None,
    }
}

/// Combine the logind `LockedHint` result and any running locker process into a [`LockState`].
pub fn resolve_lock_state(logind_locked: Option<bool>, running_locker: Option<&str>) -> LockState {
    if logind_locked == Some(true) || running_locker.is_some() {
        LockState::Locked
    } else if logind_locked == Some(false) {
        LockState::Unlocked
    } else {
        LockState::Unknown
    }
}

/// Match a `/proc/<pid>/comm` value against known screen lockers (exact executable name).
fn match_locker_name(comm: &str) -> Option<&'static str> {
    let trimmed = comm.trim_end_matches(['\n', '\r']);
    KNOWN_LOCKERS.iter().copied().find(|&name| name == trimmed)
}

/// Scan `proc_root` (normally `/proc`) for a live process owned by `uid` whose exact `comm` name
/// matches a known screen locker.
fn find_running_locker_in(
    proc_root: &Path,
    uid: u32,
    is_alive: impl Fn(u32) -> bool,
) -> Option<&'static str> {
    let rd = std::fs::read_dir(proc_root).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() || meta.uid() != uid {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        if let Some(locker) = match_locker_name(&comm)
            && is_alive(pid)
        {
            return Some(locker);
        }
    }
    None
}

/// Scan `/proc` for a live screen locker owned by the current user.
pub fn find_running_locker() -> Option<&'static str> {
    find_running_locker_in(Path::new("/proc"), current_uid(), pid_alive)
}

#[async_trait]
pub trait LockProbe: Send + Sync {
    async fn probe(&self) -> LockState;
}

/// Real probe querying `org.freedesktop.login1` on the system bus with `/proc` locker detection.
#[derive(Default)]
pub struct SystemLockProbe {
    bus: tokio::sync::Mutex<Option<zbus::Connection>>,
}

impl SystemLockProbe {
    async fn system_bus(&self) -> Option<zbus::Connection> {
        let mut guard = self.bus.lock().await;
        if let Some(conn) = guard.as_ref() {
            return Some(conn.clone());
        }
        let conn = tokio::time::timeout(LOGIND_TIMEOUT, zbus::Connection::system())
            .await
            .ok()?
            .ok()?;
        *guard = Some(conn.clone());
        Some(conn)
    }

    async fn query_logind_locked(&self) -> Option<bool> {
        let conn = self.system_bus().await?;
        let session_path = self.resolve_session_path(&conn).await?;
        let reply = tokio::time::timeout(
            LOGIND_TIMEOUT,
            conn.call_method(
                Some("org.freedesktop.login1"),
                session_path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.login1.Session", "LockedHint"),
            ),
        )
        .await
        .ok()?
        .ok()?;
        let val: OwnedValue = reply.body().deserialize().ok()?;
        bool::try_from(val).ok()
    }

    async fn resolve_session_path(&self, conn: &zbus::Connection) -> Option<OwnedObjectPath> {
        if let Ok(session_id) = std::env::var("XDG_SESSION_ID") {
            let trimmed = session_id.trim();
            if !trimmed.is_empty()
                && let Ok(Ok(reply)) = tokio::time::timeout(
                    LOGIND_TIMEOUT,
                    conn.call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "GetSession",
                        &(trimmed,),
                    ),
                )
                .await
                && let Ok(path) = reply.body().deserialize::<OwnedObjectPath>()
            {
                return Some(path);
            }
        }

        let reply = tokio::time::timeout(
            LOGIND_TIMEOUT,
            conn.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "GetSessionByPID",
                &(std::process::id(),),
            ),
        )
        .await
        .ok()?;
        match reply {
            Ok(reply) => reply.body().deserialize::<OwnedObjectPath>().ok(),
            Err(_) => OwnedObjectPath::try_from(GRAPHICAL_SESSION_PATH).ok(),
        }
    }

    /// Probe the current session lock state along with a human-readable detail string (for `doctor`).
    pub async fn probe_with_detail(&self) -> (LockState, String) {
        let logind = self.query_logind_locked().await;
        if logind == Some(true) {
            return (LockState::Locked, "logind LockedHint=true".to_string());
        }
        let locker = find_running_locker();
        let state = resolve_lock_state(logind, locker);
        let detail = match (logind, locker) {
            (_, Some(name)) => format!("screen locker `{name}` is running"),
            (Some(false), None) => "unlocked (logind LockedHint=false)".to_string(),
            (None, None) => {
                "unknown (logind unavailable, no known screen locker running; treated as unlocked)"
                    .to_string()
            }
            (Some(true), _) => unreachable!(),
        };
        (state, detail)
    }
}

#[async_trait]
impl LockProbe for SystemLockProbe {
    async fn probe(&self) -> LockState {
        let logind = self.query_logind_locked().await;
        if logind == Some(true) {
            return LockState::Locked;
        }
        let locker = find_running_locker();
        let state = resolve_lock_state(logind, locker);
        if state == LockState::Unknown && !UNKNOWN_LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "linux-desktop-mcp: debug: session lock state unavailable (logind unreachable and no known screen locker running); treating as unlocked"
            );
        }
        state
    }
}

/// Cached lock-screen guard owned by `McpServer`.
pub struct SessionLockGuard {
    probe: Arc<dyn LockProbe>,
    ttl: Duration,
    cache: Mutex<Option<(Instant, LockState)>>,
}

impl SessionLockGuard {
    pub fn system() -> Self {
        Self::with_probe(Arc::new(SystemLockProbe::default()), LOCK_CACHE_TTL)
    }

    pub fn with_probe(probe: Arc<dyn LockProbe>, ttl: Duration) -> Self {
        Self {
            probe,
            ttl,
            cache: Mutex::new(None),
        }
    }

    pub async fn state(&self) -> LockState {
        if !self.ttl.is_zero() {
            let cached = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, state)) = *cached
                && at.elapsed() < self.ttl
            {
                return state;
            }
        }
        let state = self.probe.probe().await;
        if !self.ttl.is_zero() {
            let mut cached = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            *cached = Some((Instant::now(), state));
        }
        state
    }

    pub async fn check_unlocked(&self) -> Result<()> {
        if let Some(msg) = lock_block_reason(self.state().await) {
            bail!("{msg}");
        }
        Ok(())
    }
}

/// One-shot system lock check for standalone CLI subcommands (`focus`, `test-*`).
pub async fn check_system_unlocked() -> Result<()> {
    let probe = SystemLockProbe::default();
    if let Some(msg) = lock_block_reason(probe.probe().await) {
        bail!("{msg}");
    }
    Ok(())
}

/// One-shot diagnostic probe for `linux-desktop-mcp doctor`.
pub async fn probe_system_detail() -> (LockState, String) {
    SystemLockProbe::default().probe_with_detail().await
}

#[cfg(test)]
pub(crate) struct StaticLockProbe(pub LockState);

#[cfg(test)]
#[async_trait]
impl LockProbe for StaticLockProbe {
    async fn probe(&self) -> LockState {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, AtomicUsize};

    struct CountingProbe {
        state: AtomicU8,
        calls: AtomicUsize,
    }

    impl CountingProbe {
        fn new(state: LockState) -> Self {
            Self {
                state: AtomicU8::new(Self::encode(state)),
                calls: AtomicUsize::new(0),
            }
        }

        fn encode(s: LockState) -> u8 {
            match s {
                LockState::Unlocked => 0,
                LockState::Locked => 1,
                LockState::Unknown => 2,
            }
        }

        fn set(&self, state: LockState) {
            self.state.store(Self::encode(state), Ordering::SeqCst);
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LockProbe for CountingProbe {
        async fn probe(&self) -> LockState {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.state.load(Ordering::SeqCst) {
                1 => LockState::Locked,
                2 => LockState::Unknown,
                _ => LockState::Unlocked,
            }
        }
    }

    #[test]
    fn decision_logic_blocks_only_locked() {
        assert_eq!(lock_block_reason(LockState::Locked), Some(LOCKED_MESSAGE));
        assert_eq!(lock_block_reason(LockState::Unlocked), None);
        assert_eq!(lock_block_reason(LockState::Unknown), None);

        assert_eq!(resolve_lock_state(Some(true), None), LockState::Locked);
        assert_eq!(
            resolve_lock_state(Some(false), Some("hyprlock")),
            LockState::Locked
        );
        assert_eq!(
            resolve_lock_state(None, Some("swaylock")),
            LockState::Locked
        );
        assert_eq!(resolve_lock_state(Some(false), None), LockState::Unlocked);
        assert_eq!(resolve_lock_state(None, None), LockState::Unknown);
    }

    #[test]
    fn matches_exact_known_locker_names_only() {
        for name in ["hyprlock", "hyprlock\n", "swaylock", "gtklock", "waylock"] {
            assert!(match_locker_name(name).is_some(), "{name}");
        }
        for name in [
            "hyprlock-wrapper",
            "my-swaylock",
            "bash",
            "hypridle",
            "pgrep",
            "",
        ] {
            assert!(match_locker_name(name).is_none(), "{name}");
        }
    }

    #[test]
    fn proc_scan_finds_live_locker_and_ignores_zombies_and_non_lockers() {
        let base = std::env::temp_dir().join(format!("ldm-lock-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("100")).unwrap();
        std::fs::write(base.join("100/comm"), "bash\n").unwrap();
        std::fs::create_dir_all(base.join("200")).unwrap();
        std::fs::write(base.join("200/comm"), "hyprlock\n").unwrap();
        std::fs::create_dir_all(base.join("nonnumeric")).unwrap();

        let uid = current_uid();
        // Zombie (is_alive=false) is ignored.
        assert_eq!(find_running_locker_in(&base, uid, |_| false), None);
        // Live locker owned by current_uid is detected.
        assert_eq!(
            find_running_locker_in(&base, uid, |pid| pid == 200),
            Some("hyprlock")
        );
        // Different UID is ignored.
        assert_eq!(
            find_running_locker_in(&base, uid.wrapping_add(1), |_| true),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn guard_caches_within_ttl_and_refreshes_when_zero() {
        let probe = Arc::new(CountingProbe::new(LockState::Unlocked));
        let guard = SessionLockGuard::with_probe(probe.clone(), Duration::from_secs(1));

        assert!(guard.check_unlocked().await.is_ok());
        assert_eq!(probe.calls(), 1);

        // Flip probe to Locked; cached result stays valid within TTL.
        probe.set(LockState::Locked);
        assert!(guard.check_unlocked().await.is_ok());
        assert_eq!(probe.calls(), 1);

        // With TTL=0, every check hits the probe.
        let uncached = SessionLockGuard::with_probe(probe.clone(), Duration::ZERO);
        let err = uncached.check_unlocked().await.unwrap_err();
        assert_eq!(err.to_string(), LOCKED_MESSAGE);
        probe.set(LockState::Unknown);
        assert!(uncached.check_unlocked().await.is_ok());
    }
}
