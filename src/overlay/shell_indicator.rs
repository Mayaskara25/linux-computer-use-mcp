//! Border, status, Stop button and Allow/Deny card on GNOME, which has no layer-shell: our Shell extension draws
//! them (`SetIndicator` in `extension/gnome/extension.js`), this decides what and handles the
//! clicks.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;

use super::render::{prompt_estimate, prompt_title};
use super::{badge_spec_for, color_for, prompt_to_show};
use crate::activity::{self, Aggregate, PendingPrompt, PromptKind, State};
use crate::backends::gnome::{EXT_IFACE, EXT_PATH, SHELL_BUS};
use crate::backends::portal::futures_util_shim::NextMessage;

/// Sent again this often, so the indicator comes back after a screen lock or a Shell restart.
const RESEND: Duration = Duration::from_secs(3);
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// First extension API that shows `Indicator::card`. An older one ignores it without an error.
const CARD_API: u32 = 3;
const MAX_CARD_STEPS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Badge {
    text: String,
    color: String,
}

/// A screen request waiting for the user's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Card {
    id: String,
    title: &'static str,
    window: String,
    reason: String,
    steps: Vec<String>,
    estimate: Option<String>,
    created_ms: u64,
    deadline_ms: Option<u64>,
    /// Action and label.
    buttons: Vec<(&'static str, &'static str)>,
    /// Daemon that gets the answer.
    #[serde(skip)]
    daemon_pid: u32,
}

impl Card {
    fn new(p: &PendingPrompt) -> Self {
        let mut steps: Vec<String> = p
            .steps
            .iter()
            .take(MAX_CARD_STEPS)
            .enumerate()
            .map(|(i, s)| format!("{}. {s}", i + 1))
            .collect();
        if p.steps.len() > MAX_CARD_STEPS {
            steps.push(format!("+{} more step(s)", p.steps.len() - MAX_CARD_STEPS));
        }
        let buttons = match (p.kind, p.offer_handover) {
            (PromptKind::Handover, _) => vec![("handover", "Hand over"), ("deny", "Deny")],
            (PromptKind::Steps, true) => vec![
                ("allow", "Allow"),
                ("handover", "Let it finish"),
                ("deny", "Deny"),
            ],
            (PromptKind::Steps, false) => vec![("allow", "Allow"), ("deny", "Deny")],
        };
        Self {
            id: p.request_id.clone(),
            title: prompt_title(p),
            window: p.window_label.clone(),
            reason: p.reason.clone(),
            steps,
            estimate: prompt_estimate(p),
            created_ms: p.created_ms,
            deadline_ms: p.deadline_ms,
            buttons,
            daemon_pid: p.daemon_pid,
        }
    }

    /// The answer in a click on this card. `None` if the click was for another request, e.g. one
    /// replaced at that moment.
    fn answer<'a>(&self, action: &'a str) -> Option<&'a str> {
        let (decision, id) = action.split_once(' ')?;
        (id == self.id && self.buttons.iter().any(|(b, _)| *b == decision)).then_some(decision)
    }
}

/// What the extension shows (its `SetIndicator` argument).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct Indicator {
    border: Option<String>,
    pulse: bool,
    badge: Option<Badge>,
    buttons: Vec<&'static str>,
    card: Option<Card>,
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
                card: None,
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
            card: prompt_to_show(agg).map(Card::new),
        }
    }
}

/// Connection to the extension, served by a thread of its own.
pub(super) struct ShellIndicator {
    tx: watch::Sender<Indicator>,
    active: Arc<AtomicBool>,
    cards: Arc<AtomicBool>,
}

impl ShellIndicator {
    pub(super) fn start(dir: PathBuf) -> Option<Self> {
        let (tx, rx) = watch::channel(Indicator::default());
        let active = Arc::new(AtomicBool::new(false));
        let cards = Arc::new(AtomicBool::new(false));
        let flags = (Arc::clone(&active), Arc::clone(&cards));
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
                if let Err(err) = rt.block_on(serve(&dir, rx, &flags.0, &flags.1, &first_tx)) {
                    eprintln!("linux-desktop-mcp overlay: GNOME indicator: {err:#}");
                }
                flags.0.store(false, Ordering::Relaxed);
                flags.1.store(false, Ordering::Relaxed);
            })
            .ok()?;
        // Know whether the extension is there before falling back to a notification.
        let _ = first_rx.recv_timeout(CALL_TIMEOUT);
        Some(Self { tx, active, cards })
    }

    /// Whether the extension took the last update.
    pub(super) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Whether it also shows the Allow/Deny card. After an update the old extension runs until the
    /// next login.
    pub(super) fn shows_cards(&self) -> bool {
        self.cards.load(Ordering::Relaxed)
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
    cards: &AtomicBool,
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
        let shown = matches!(sent, Ok(Ok(_)));
        active.store(shown, Ordering::Relaxed);
        if !shown {
            cards.store(false, Ordering::Relaxed);
        } else if !cards.load(Ordering::Relaxed) {
            cards.store(api_version(&conn).await >= CARD_API, Ordering::Relaxed);
        }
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
                        let card = rx.borrow().card.clone();
                        run_action(dir, &action, card.as_ref());
                    }
                }
                Some(Err(_)) => {}
                None => anyhow::bail!("lost the session bus"),
            },
            _ = tokio::time::sleep(RESEND) => {}
        }
    }
}

async fn api_version(conn: &zbus::Connection) -> u32 {
    let call = conn.call_method(
        Some(SHELL_BUS),
        EXT_PATH,
        Some(EXT_IFACE),
        "GetVersion",
        &(),
    );
    match tokio::time::timeout(CALL_TIMEOUT, call).await {
        Ok(Ok(reply)) => reply.body().deserialize().unwrap_or(0),
        _ => 0,
    }
}

fn run_action(dir: &std::path::Path, action: &str, card: Option<&Card>) {
    if let Some((card, decision)) = card.and_then(|c| Some((c, c.answer(action)?))) {
        if let Err(err) =
            crate::mcp::screen_request::send_prompt_action(dir, card.daemon_pid, &card.id, decision)
        {
            eprintln!("linux-desktop-mcp overlay: failed sending screen approval: {err:#}");
        }
        return;
    }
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
                "card": null,
            })
        );
    }

    fn prompt(kind: PromptKind, offer_handover: bool) -> PendingPrompt {
        PendingPrompt {
            request_id: "r7".into(),
            reason: "Fill in the form".into(),
            window_label: "firefox: Sign up".into(),
            steps: (1..=8).map(|i| format!("click {i}")).collect(),
            created_ms: 1000,
            deadline_ms: Some(31_000),
            daemon_pid: 42,
            kind,
            estimate_s: None,
            offer_handover,
        }
    }

    #[test]
    fn card_shows_the_request_until_a_stop() {
        let mut a = agg(State::Asking);
        a.pending_prompt = Some(prompt(PromptKind::Steps, false));
        let i = Indicator::for_aggregate(&a, 2000);
        let card = serde_json::to_value(&i).unwrap()["card"].clone();
        assert_eq!(card["id"], "r7");
        assert_eq!(card["title"], "Screen access requested");
        assert_eq!(card["steps"].as_array().unwrap().len(), MAX_CARD_STEPS + 1);
        assert_eq!(card["steps"][6], "+2 more step(s)");
        assert_eq!(card["deadline_ms"], 31_000);
        assert_eq!(
            card["buttons"],
            serde_json::json!([["allow", "Allow"], ["deny", "Deny"]])
        );
        assert!(card.get("daemon_pid").is_none());
        a.stopped = true;
        assert!(Indicator::for_aggregate(&a, 2000).card.is_none());
    }

    #[test]
    fn a_click_answers_only_the_card_it_was_made_on() {
        let card = Card::new(&prompt(PromptKind::Steps, false));
        assert_eq!(card.answer("allow r7"), Some("allow"));
        assert_eq!(card.answer("deny r7"), Some("deny"));
        for other in ["allow r8", "allow", "handover r7", "stop"] {
            assert_eq!(card.answer(other), None, "{other}");
        }
        let card = Card::new(&prompt(PromptKind::Steps, true));
        assert_eq!(card.answer("handover r7"), Some("handover"));
        let card = Card::new(&prompt(PromptKind::Handover, false));
        assert_eq!(card.answer("handover r7"), Some("handover"));
        assert_eq!(card.answer("allow r7"), None);
    }

    #[test]
    fn button_actions_engage_and_release_the_stop() {
        let dir = std::env::temp_dir().join(format!("ldm-indicator-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        run_action(&dir, "stop", None);
        assert!(activity::stop_active(&dir));
        run_action(&dir, "unknown", None);
        assert!(activity::stop_active(&dir));
        run_action(&dir, "resume", None);
        assert!(!activity::stop_active(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
