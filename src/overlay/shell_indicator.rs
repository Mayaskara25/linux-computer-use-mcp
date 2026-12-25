//! Border, status and Stop button on GNOME, which has no layer-shell: our Shell extension draws
//! them (`SetIndicator` in `extension/gnome/extension.js`), this decides what and handles the
//! clicks.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;

use super::{badge_spec_for, color_for};
use crate::activity::{self, Aggregate, State};
use crate::backends::gnome::{EXT_IFACE, EXT_PATH, SHELL_BUS};
use crate::backends::portal::futures_util_shim::NextMessage;

/// Sent again this often, so the indicator comes back after a screen lock or a Shell restart.
const RESEND: Duration = Duration::from_secs(3);
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Badge {
    text: String,
    color: String,
}

/// What the extension shows (its `SetIndicator` argument).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct Indicator {
    border: Option<String>,
    pulse: bool,
    badge: Option<Badge>,
    buttons: Vec<&'static str>,
}

fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

impl Indicator {
    pub(super) fn is_visible(&self) -> bool {
        self.border.is_some() || self.badge.is_some()
    }

    /// Same border colours and texts as the layer-shell overlay.
    pub(super) fn for_aggregate(agg: &Aggregate, now_ms: u64) -> Self {
        let border = color_for(agg, now_ms);
        if agg.stopped {
            return Self {
                border: border.map(hex),
                pulse: false,
                badge: Some(Badge {
                    text: "Agents stopped".to_string(),
                    color: "#B91C1C".to_string(),
                }),
                buttons: vec!["resume"],
            };
        }
        let spec = badge_spec_for(agg, now_ms);
        let handover = spec
            .as_ref()
            .is_some_and(|s| s.handover_daemon_pid.is_some());
        let badge = match spec {
            Some(s) => Some(Badge {
                color: hex(s.rgb),
                text: s.text,
            }),
            // The border alone has no room for a Stop button.
            None => border.map(|rgb| Badge {
                text: "Agent working".to_string(),
                color: hex(rgb),
            }),
        };
        let finished =
            agg.state == State::Idle && agg.status.as_ref().is_some_and(|s| s.status.done);
        let buttons = match (&badge, handover, finished) {
            (None, ..) | (_, _, true) => vec![],
            (_, true, _) => vec!["takeback", "stop"],
            _ => vec!["stop"],
        };
        Self {
            border: border.map(hex),
            pulse: agg.state == State::Asking,
            badge,
            buttons,
        }
    }
}

/// Connection to the extension, served by a thread of its own.
pub(super) struct ShellIndicator {
    tx: watch::Sender<Indicator>,
    active: Arc<AtomicBool>,
}

impl ShellIndicator {
    pub(super) fn start(dir: PathBuf) -> Option<Self> {
        let (tx, rx) = watch::channel(Indicator::default());
        let active = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&active);
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("shell-indicator".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                if let Err(err) = rt.block_on(serve(&dir, rx, &flag, &first_tx)) {
                    eprintln!("linux-desktop-mcp overlay: GNOME indicator: {err:#}");
                }
                flag.store(false, Ordering::Relaxed);
            })
            .ok()?;
        // Know whether the extension is there before falling back to a notification.
        let _ = first_rx.recv_timeout(CALL_TIMEOUT);
        Some(Self { tx, active })
    }

    /// Whether the extension took the last update.
    pub(super) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub(super) fn show(&self, indicator: Indicator) {
        self.tx.send_if_modified(|cur| {
            let changed = *cur != indicator;
            *cur = indicator;
            changed
        });
    }
}

async fn serve(
    dir: &std::path::Path,
    mut rx: watch::Receiver<Indicator>,
    active: &AtomicBool,
    first: &std::sync::mpsc::Sender<()>,
) -> anyhow::Result<()> {
    let conn = zbus::Connection::session().await?;
    // The bus daemon checks the sender: only the Shell can press these buttons.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(SHELL_BUS)?
        .path(EXT_PATH)?
        .interface(EXT_IFACE)?
        .member("IndicatorAction")?
        .build();
    let mut clicks = zbus::MessageStream::for_match_rule(rule, &conn, Some(16)).await?;
    loop {
        let json = serde_json::to_string(&*rx.borrow_and_update())?;
        let sent = tokio::time::timeout(
            CALL_TIMEOUT,
            conn.call_method(
                Some(SHELL_BUS),
                EXT_PATH,
                Some(EXT_IFACE),
                "SetIndicator",
                &(json,),
            ),
        )
        .await;
        active.store(matches!(sent, Ok(Ok(_))), Ordering::Relaxed);
        let _ = first.send(());
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
            }
            msg = clicks.next_msg() => match msg {
                Some(Ok(msg)) => {
                    if let Ok(action) = msg.body().deserialize::<String>() {
                        run_action(dir, &action);
                    }
                }
                Some(Err(_)) => {}
                None => anyhow::bail!("lost the session bus"),
            },
            _ = tokio::time::sleep(RESEND) => {}
        }
    }
}

fn run_action(dir: &std::path::Path, action: &str) {
    let result = match action {
        "stop" => activity::engage_stop(dir).map(drop),
        "resume" => activity::release_stop(dir).map(drop),
        "takeback" => {
            crate::mcp::screen_request::send_takeback_all(dir);
            Ok(())
        }
        _ => Ok(()),
    };
    if let Err(err) = result {
        eprintln!("linux-desktop-mcp overlay: {action} failed: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agg(state: State) -> Aggregate {
        Aggregate {
            state,
            live: 1,
            ..Aggregate::idle()
        }
    }

    #[test]
    fn every_working_state_has_a_stop_button() {
        for state in [
            State::Background,
            State::Observing,
            State::Controlling,
            State::Asking,
            State::Lease,
        ] {
            let i = Indicator::for_aggregate(&agg(state), 0);
            assert!(i.is_visible() && i.buttons.contains(&"stop"), "{state:?}");
            assert_eq!(i.border.is_none(), state == State::Background, "{state:?}");
            assert_eq!(i.pulse, state == State::Asking, "{state:?}");
        }
        let idle = Indicator::for_aggregate(&agg(State::Idle), 0);
        assert_eq!(idle, Indicator::default());
        assert!(!idle.is_visible());
    }

    #[test]
    fn a_stop_shows_until_resumed() {
        let mut a = agg(State::Controlling);
        a.stopped = true;
        let i = Indicator::for_aggregate(&a, 0);
        assert_eq!(i.border.as_deref(), Some("#EF4444"));
        assert_eq!(i.buttons, ["resume"]);
    }

    #[test]
    fn json_matches_what_the_extension_reads() {
        let i = Indicator::for_aggregate(&agg(State::Controlling), 0);
        assert_eq!(
            serde_json::to_value(&i).unwrap(),
            serde_json::json!({
                "border": "#F97316", "pulse": false,
                "badge": {"text": "Agent working", "color": "#F97316"},
                "buttons": ["stop"],
            })
        );
    }

    #[test]
    fn button_actions_engage_and_release_the_stop() {
        let dir = std::env::temp_dir().join(format!("ldm-indicator-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        run_action(&dir, "stop");
        assert!(activity::stop_active(&dir));
        run_action(&dir, "unknown");
        assert!(activity::stop_active(&dir));
        run_action(&dir, "resume");
        assert!(!activity::stop_active(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
