//! Event-driven settle for background (`pointer:false`) input.
//!
//! Apps apply AT-SPI actions asynchronously and silently drop ones that arrive while they are still
//! busy, while `DoAction` itself always reports success. Instead of sleeping a fixed time, the
//! daemon listens to the target app's AT-SPI events from just before the action and returns once
//! the app has reacted and then been quiet for [`QUIET`], or after [`MAX_WAIT`] without any
//! reaction (reported to the caller, so a dropped action is no longer silent).

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::backends::portal::futures_util_shim::NextMessage;

/// Quiet period after the app's last event that counts as "done reacting" (`pointer:false`).
pub const QUIET: Duration = Duration::from_millis(80);
/// Upper bound on the wait, with or without events (`pointer:false`).
pub const MAX_WAIT: Duration = Duration::from_millis(1500);
/// Quiet period for `settle: "auto"` observation settling (`docs/PROTOCOL.md` §4.2).
pub const AUTO_QUIET: Duration = Duration::from_millis(50);
/// Minimum wait before observing when zero events have arrived yet in `settle: "auto"` (matches
/// the fixed default `150 ms`, capped by `settle_ms`), so `auto` never observes earlier than
/// `fixed` would when nothing has happened yet.
pub const AUTO_INITIAL_WAIT: Duration = Duration::from_millis(150);
/// Default upper bound (`settle_ms`) in `settle: "auto"` mode.
pub const AUTO_DEFAULT_MAX_WAIT: Duration = Duration::from_millis(1000);

/// Result of [`settle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleOutcome {
    /// Events seen from the app after the action.
    pub events: usize,
    /// Time waited.
    pub waited: Duration,
}

impl SettleOutcome {
    pub fn reacted(&self) -> bool {
        self.events > 0
    }
}

/// Wait on `rx` (one message per app event) until `quiet` has passed since the last event, or
/// `max` since the start. Events already queued count (the watch starts before the action).
pub async fn settle(rx: &mut mpsc::Receiver<()>, quiet: Duration, max: Duration) -> SettleOutcome {
    let start = Instant::now();
    let deadline = start + max;
    let mut events = 0usize;
    loop {
        let until = if events == 0 {
            deadline
        } else {
            (Instant::now() + quiet).min(deadline)
        };
        match tokio::time::timeout_at(until, rx.recv()).await {
            Ok(Some(())) => events += 1,
            // Quiet period elapsed, deadline reached, or the watch ended.
            Ok(None) | Err(_) => break,
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    SettleOutcome {
        events,
        waited: start.elapsed(),
    }
}

/// Wait on `rx` (AT-SPI change events + compositor window events) for `settle: "auto"`.
///
/// If no event has arrived yet (including events emitted while the action was running), waits
/// until either the first event arrives or `initial_wait` (`150 ms`, capped by `max`) elapses, so
/// `auto` never observes earlier than `fixed` would when nothing has happened. Once at least one
/// event has arrived, returns as soon as no further event arrives for `quiet` (`50 ms`), capped
/// at `max` (`settle_ms`, default `1000 ms`).
pub async fn settle_quiet(
    rx: &mut mpsc::Receiver<()>,
    quiet: Duration,
    initial_wait: Duration,
    max: Duration,
) -> SettleOutcome {
    if max.is_zero() {
        return SettleOutcome {
            events: 0,
            waited: Duration::ZERO,
        };
    }
    let start = Instant::now();
    let deadline = start + max;
    let no_event_deadline = (start + initial_wait).min(deadline);
    let mut events = 0usize;
    // Drain any events already emitted while the action was running before starting the quiet
    // countdown.
    while rx.try_recv().is_ok() {
        events += 1;
    }
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let until = if events == 0 {
            no_event_deadline
        } else {
            (now + quiet).min(deadline)
        };
        if now >= until {
            break;
        }
        match tokio::time::timeout_at(until, rx.recv()).await {
            Ok(Some(())) => {
                events += 1;
                while rx.try_recv().is_ok() {
                    events += 1;
                }
            }
            Ok(None) => {
                // Event sources ended early: finish the remaining wait rather than returning at 0 ms.
                tokio::time::sleep_until(until).await;
                break;
            }
            Err(_) => break,
        }
    }
    SettleOutcome {
        events,
        waited: start.elapsed(),
    }
}

/// Whether an AT-SPI D-Bus signal is a UI change event relevant to `settle: "auto"`
/// (`children-changed`, `state-changed`, `text-changed`, `bounds-changed`, `property-change`,
/// or `window:*`).
pub fn is_settle_change_event(interface: &str, member: &str) -> bool {
    match interface {
        "org.a11y.atspi.Event.Object" => matches!(
            member,
            "ChildrenChanged" | "StateChanged" | "TextChanged" | "BoundsChanged" | "PropertyChange"
        ),
        "org.a11y.atspi.Event.Window" => true,
        _ => false,
    }
}

/// Spawn a task forwarding AT-SPI change events (scoped to `bus` if given) into `tx`.
pub async fn spawn_atspi_change_watcher(
    conn: &zbus::Connection,
    bus: Option<&str>,
    tx: mpsc::Sender<()>,
) -> Option<tokio::task::JoinHandle<()>> {
    let mut builder = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal);
    if let Some(b) = bus {
        builder = builder.sender(b.to_string()).ok()?;
    }
    let rule = builder.build();
    let mut stream = zbus::MessageStream::for_match_rule(rule, conn, Some(256))
        .await
        .ok()?;
    Some(tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next_msg().await {
            let hdr = msg.header();
            let relevant = match (hdr.interface(), hdr.member()) {
                (Some(iface), Some(member)) => {
                    is_settle_change_event(iface.as_str(), member.as_str())
                }
                _ => false,
            };
            if relevant && matches!(tx.try_send(()), Err(mpsc::error::TrySendError::Closed(()))) {
                break;
            }
        }
    }))
}

/// Combined event watch (AT-SPI change events + shared compositor window-event stream) for
/// `settle: "auto"`. Dropping it aborts its AT-SPI task and releases any attached guards.
pub struct SettleWatch {
    rx: mpsc::Receiver<()>,
    _keep_alive: Option<mpsc::Sender<()>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _guards: Vec<Box<dyn std::any::Any + Send>>,
}

impl Drop for SettleWatch {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl SettleWatch {
    pub fn from_parts(
        rx: mpsc::Receiver<()>,
        keep_alive: Option<mpsc::Sender<()>>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
        guards: Vec<Box<dyn std::any::Any + Send>>,
    ) -> Self {
        Self {
            rx,
            _keep_alive: keep_alive,
            tasks,
            _guards: guards,
        }
    }

    pub async fn settle_quiet(
        &mut self,
        quiet: Duration,
        initial_wait: Duration,
        max: Duration,
    ) -> SettleOutcome {
        settle_quiet(&mut self.rx, quiet, initial_wait, max).await
    }
}

/// A live subscription to one app's AT-SPI events; dropping it stops the forwarding task.
pub struct EventWatch {
    rx: mpsc::Receiver<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for EventWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl EventWatch {
    /// Subscribe to signals from `bus` (the app's unique name) on `conn` (the AT-SPI bus).
    /// Call it before the action so no reaction is missed.
    pub async fn start(conn: &zbus::Connection, bus: &str) -> Option<Self> {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(bus.to_string())
            .ok()?
            .build();
        let mut stream = zbus::MessageStream::for_match_rule(rule, conn, Some(256))
            .await
            .ok()?;
        let (tx, rx) = mpsc::channel(512);
        let task = tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next_msg().await {
                let is_event = msg
                    .header()
                    .interface()
                    .is_some_and(|i| i.as_str().starts_with("org.a11y.atspi.Event."));
                if is_event && tx.send(()).await.is_err() {
                    break;
                }
            }
        });
        Some(Self { rx, task })
    }

    pub async fn settle(&mut self, quiet: Duration, max: Duration) -> SettleOutcome {
        settle(&mut self.rx, quiet, max).await
    }
}

/// Ask the AT-SPI registry to have `bus` emit object/window events (apps only emit events that
/// some listener registered for). Tries the at-spi2-core >= 2.5x per-app signature, then the old one.
pub async fn register_app_events(conn: &zbus::Connection, bus: &str) -> bool {
    const T: Duration = Duration::from_secs(2);
    let mut ok = true;
    for event in ["object:", "window:"] {
        let new_body = (event, Vec::<&str>::new(), bus);
        let new = conn.call_method(
            Some("org.a11y.atspi.Registry"),
            "/org/a11y/atspi/registry",
            Some("org.a11y.atspi.Registry"),
            "RegisterEvent",
            &new_body,
        );
        if matches!(tokio::time::timeout(T, new).await, Ok(Ok(_))) {
            continue;
        }
        let old_body = (event,);
        let old = conn.call_method(
            Some("org.a11y.atspi.Registry"),
            "/org/a11y/atspi/registry",
            Some("org.a11y.atspi.Registry"),
            "RegisterEvent",
            &old_body,
        );
        ok &= matches!(tokio::time::timeout(T, old).await, Ok(Ok(_)));
    }
    ok
}

/// Popup menus each app is showing, by app bus name -> object paths.
pub type PopupMap = std::sync::Arc<std::sync::Mutex<HashMap<String, BTreeSet<String>>>>;

/// Roles of popups that toolkits (Qt) create as children of the application without listing
/// them in its children, so a tree walk can't reach them.
fn is_popup_role(role: &str) -> bool {
    matches!(role, "popup menu" | "menu")
}

/// Apply one `StateChanged` event to `popups` (`showing` 1 adds a popup-role object, `showing` 0
/// or `defunct` 1 removes it). `role` is only consulted for additions.
pub(crate) fn apply_popup_event(
    set: &mut BTreeSet<String>,
    path: &str,
    kind: &str,
    detail1: i32,
    role: Option<&str>,
) {
    match (kind, detail1) {
        ("showing", 1) if role.is_some_and(is_popup_role) => {
            set.insert(path.to_string());
        }
        ("showing", 0) | ("defunct", 1) => {
            set.remove(path);
        }
        _ => {}
    }
}

/// Follow `bus`'s `StateChanged` events and keep `popups[bus]` current. Runs until the
/// connection closes; the app's events must already be registered.
pub fn spawn_popup_tracker(conn: zbus::Connection, bus: String, popups: PopupMap) {
    tokio::spawn(async move {
        let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(bus.clone())
            .and_then(|b| b.interface("org.a11y.atspi.Event.Object"))
            .and_then(|b| b.member("StateChanged"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(mut stream) = zbus::MessageStream::for_match_rule(rule, &conn, Some(64)).await
        else {
            return;
        };
        while let Some(Ok(msg)) = stream.next_msg().await {
            let header = msg.header();
            let Some(path) = header.path().map(|p| p.to_string()) else {
                continue;
            };
            let Ok((kind, detail1)) = msg
                .body()
                .deserialize::<(
                    String,
                    i32,
                    i32,
                    zbus::zvariant::OwnedValue,
                    HashMap<String, zbus::zvariant::OwnedValue>,
                )>()
                .map(|(k, d1, ..)| (k, d1))
                // Older at-spi signature (Qt): `siiv(so)`, the last field naming the application.
                .or_else(|_| {
                    msg.body()
                        .deserialize::<(
                            String,
                            i32,
                            i32,
                            zbus::zvariant::OwnedValue,
                            (String, zbus::zvariant::OwnedObjectPath),
                        )>()
                        .map(|(k, d1, ..)| (k, d1))
                })
                .or_else(|_| {
                    msg.body()
                        .deserialize::<(String, i32, i32, zbus::zvariant::OwnedValue)>()
                        .map(|(k, d1, ..)| (k, d1))
                })
            else {
                continue;
            };
            let role = if kind == "showing" && detail1 == 1 {
                super::get_role_name(&conn, &bus, &path).await
            } else {
                None
            };
            let mut map = popups.lock().unwrap_or_else(|e| e.into_inner());
            let set = map.entry(bus.clone()).or_default();
            apply_popup_event(set, &path, &kind, detail1, role.as_deref());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn settle_waits_for_quiet_after_events_and_caps_without_them() {
        let q = Duration::from_millis(80);
        let max = Duration::from_millis(1500);

        // No reaction: waits the full max and reports no events.
        let (_tx, mut rx) = mpsc::channel(8);
        let out = settle(&mut rx, q, max).await;
        assert_eq!(out.events, 0);
        assert!(!out.reacted());
        assert_eq!(out.waited, max);

        // Events at 300 ms and 350 ms: done 80 ms after the last one.
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.send(()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            tx.send(()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(tx);
        });
        let out = settle(&mut rx, q, max).await;
        assert_eq!(out.events, 2);
        assert_eq!(out.waited, Duration::from_millis(430));

        // A chatty app never goes quiet: capped at max.
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if tx.send(()).await.is_err() {
                    break;
                }
            }
        });
        let out = settle(&mut rx, q, max).await;
        assert!(out.reacted());
        assert_eq!(out.waited, max);
    }

    #[tokio::test(start_paused = true)]
    async fn settle_quiet_returns_after_quiet_on_silent_fast_slow_and_chatty_streams() {
        let q = AUTO_QUIET; // 50 ms
        let init = AUTO_INITIAL_WAIT; // 150 ms
        let max = AUTO_DEFAULT_MAX_WAIT; // 1000 ms

        // 1. Silent action (0 events): never observes earlier than fixed default (150 ms).
        let (_tx, mut rx) = mpsc::channel(16);
        let out = settle_quiet(&mut rx, q, init, max).await;
        assert_eq!(out.events, 0);
        assert_eq!(out.waited, Duration::from_millis(150));

        // 2. First event arriving late at 120 ms (< 150 ms initial wait): switches to 50 ms quiet
        //    and returns at 120 + 50 = 170 ms.
        let (tx, mut rx) = mpsc::channel(16);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = tx.send(()).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let out = settle_quiet(&mut rx, q, init, max).await;
        assert_eq!(out.events, 1);
        assert_eq!(out.waited, Duration::from_millis(170));

        // 3. Pre-buffered events emitted during the action, then quiet: returns at 50 ms.
        let (tx, mut rx) = mpsc::channel(16);
        tx.send(()).await.unwrap();
        tx.send(()).await.unwrap();
        let out = settle_quiet(&mut rx, q, init, max).await;
        assert_eq!(out.events, 2);
        assert_eq!(out.waited, Duration::from_millis(50));

        // 4. Fast staggered burst (10 ms, 30 ms): returns at 30 + 50 = 80 ms (< 150 ms fixed).
        let (tx, mut rx) = mpsc::channel(16);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx.send(()).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = tx.send(()).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let out = settle_quiet(&mut rx, q, init, max).await;
        assert_eq!(out.events, 2);
        assert_eq!(out.waited, Duration::from_millis(80));

        // 5. Slow burst spanning past 150 ms (30, 70, 110, 145 ms): waits until 145 + 50 = 195 ms.
        let (tx, mut rx) = mpsc::channel(16);
        tokio::spawn(async move {
            for gap in [30u64, 40, 40, 35] {
                tokio::time::sleep(Duration::from_millis(gap)).await;
                let _ = tx.send(()).await;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let out = settle_quiet(&mut rx, q, init, max).await;
        assert_eq!(out.events, 4);
        assert_eq!(out.waited, Duration::from_millis(195));

        // 6. Continuously chatty app (event every 20 ms): capped at max.
        let (tx, mut rx) = mpsc::channel(16);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if tx.send(()).await.is_err() {
                    break;
                }
            }
        });
        let out = settle_quiet(&mut rx, q, init, Duration::from_millis(300)).await;
        assert!(out.events >= 10);
        assert_eq!(out.waited, Duration::from_millis(300));

        // 7. Cap smaller than initial_wait (80 ms < 150 ms, 20 ms < 50 ms) and zero cap.
        let (_tx, mut rx) = mpsc::channel(16);
        let out = settle_quiet(&mut rx, q, init, Duration::from_millis(80)).await;
        assert_eq!(out.waited, Duration::from_millis(80));

        let (_tx, mut rx) = mpsc::channel(16);
        let out = settle_quiet(&mut rx, q, init, Duration::from_millis(20)).await;
        assert_eq!(out.waited, Duration::from_millis(20));

        let (_tx, mut rx) = mpsc::channel(16);
        let out = settle_quiet(&mut rx, q, init, Duration::ZERO).await;
        assert_eq!(out.waited, Duration::ZERO);

        // 8. Closed channel still respects the initial wait instead of returning at 0 ms.
        let (tx, mut rx) = mpsc::channel(16);
        drop(tx);
        let out = settle_quiet(&mut rx, q, init, max).await;
        assert_eq!(out.waited, Duration::from_millis(150));
    }

    #[test]
    fn filters_atspi_settle_change_events() {
        for member in [
            "ChildrenChanged",
            "StateChanged",
            "TextChanged",
            "BoundsChanged",
            "PropertyChange",
        ] {
            assert!(is_settle_change_event(
                "org.a11y.atspi.Event.Object",
                member
            ));
        }
        assert!(is_settle_change_event(
            "org.a11y.atspi.Event.Window",
            "Activate"
        ));
        assert!(!is_settle_change_event("org.a11y.atspi.Event.Mouse", "Abs"));
        assert!(!is_settle_change_event(
            "org.a11y.atspi.Event.Object",
            "TextCaretMoved"
        ));
    }

    #[test]
    fn popup_set_follows_showing_and_defunct() {
        let mut set = BTreeSet::new();
        apply_popup_event(&mut set, "/m", "showing", 1, Some("popup menu"));
        apply_popup_event(&mut set, "/b", "showing", 1, Some("push button"));
        assert_eq!(set.iter().collect::<Vec<_>>(), vec!["/m"]);
        apply_popup_event(&mut set, "/m", "showing", 0, None);
        assert!(set.is_empty());
        apply_popup_event(&mut set, "/m2", "showing", 1, Some("menu"));
        apply_popup_event(&mut set, "/m2", "defunct", 1, None);
        assert!(set.is_empty());
    }
}
