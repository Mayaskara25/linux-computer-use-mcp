//! Event-driven settle for background (`pointer:false`) input.
//!
//! Apps apply AT-SPI actions asynchronously and silently drop ones that arrive while they are still
//! busy, while `DoAction` itself always reports success. Instead of sleeping a fixed time, the
//! daemon listens to the target app's AT-SPI events from just before the action and returns once
//! the app has reacted and then been quiet for [`QUIET`], or after [`MAX_WAIT`] without any
//! reaction (reported to the caller, so a dropped action is no longer silent).

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::backends::portal::futures_util_shim::NextMessage;

/// Quiet period after the app's last event that counts as "done reacting".
pub const QUIET: Duration = Duration::from_millis(80);
/// Upper bound on the wait, with or without events.
pub const MAX_WAIT: Duration = Duration::from_millis(1500);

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
}
