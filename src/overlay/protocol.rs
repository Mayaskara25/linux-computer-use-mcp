//! Wire protocol and socket security helpers for `$XDG_RUNTIME_DIR/linux-desktop-mcp/overlay.sock`.
//!
//! The single `linux-desktop-mcp overlay` renderer binds `overlay.sock` (`0600` in the private
//! runtime dir) and verifies `SO_PEERCRED` same-UID on every connection. Each `serve` daemon
//! connects over this newline-delimited JSON channel to push companion-canvas items and receive
//! button click events (`choice`, `dismissed`, `stop`).

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::activity;

/// Wire protocol version negotiated via `Hello` / `HelloOk`.
pub const CANVAS_PROTOCOL_VERSION: u32 = 1;

/// Maximum JSON line length on `overlay.sock` (16 MiB).
pub const MAX_CANVAS_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Visual status indicator for `overlay_bubble`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BubbleStatus {
    Thinking,
    Speaking,
    Acting,
    Asking,
}

impl BubbleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thinking => "thinking",
            Self::Speaking => "speaking",
            Self::Acting => "acting",
            Self::Asking => "asking",
        }
    }
}

/// Side of a reference rect for anchored placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnchorSide {
    Above,
    Below,
    Left,
    Right,
}

/// Where a companion-canvas card/bubble is placed on screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CanvasAnchor {
    /// Bottom-right corner of each output (visually separate from WP1's top-right badge/prompt).
    Corner,
    /// Logical desktop coordinates `(x, y)`.
    Point { x: i32, y: i32 },
    /// Placed beside a logical desktop rectangle (e.g. an element's bounds).
    NearRect {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        side: AnchorSide,
    },
}

/// Payload for an `overlay_bubble` companion item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BubbleSpec {
    pub text: String,
    #[serde(default)]
    pub streaming: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<BubbleStatus>,
    pub anchor: CanvasAnchor,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default)]
    pub show_stop: bool,
}

/// Payload for an `overlay_text` floating markdown card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSpec {
    pub text: String,
    pub anchor: CanvasAnchor,
    pub max_width: u32,
    #[serde(default)]
    pub pinned: bool,
}

/// Payload for an `overlay_image` card (validated & downscaled PNG bytes encoded as base64;
/// the overlay renderer never opens arbitrary filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSpec {
    pub png_base64: String,
    pub image_width: u32,
    pub image_height: u32,
    pub x: i32,
    pub y: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default)]
    pub pinned: bool,
}

/// Vector geometry for `overlay_draw`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "snake_case")]
pub enum DrawShape {
    Point {
        x: i32,
        y: i32,
    },
    Box {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    Circle {
        x: i32,
        y: i32,
        radius: u32,
    },
    Arrow {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
    },
}

/// Payload for an `overlay_draw` click-through vector annotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawSpec {
    pub shape: DrawShape,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub rgb: [u8; 3],
}

/// Renderable companion-canvas item variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CanvasItemKind {
    Bubble(BubbleSpec),
    Text(TextSpec),
    Image(ImageSpec),
    Draw(DrawSpec),
}

/// Item upserted by a daemon session onto the companion canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasItemSpec {
    pub session_id: u64,
    pub id: String,
    #[serde(flatten)]
    pub kind: CanvasItemKind,
}

/// Commands sent from a `serve` daemon to the `overlay` renderer over `overlay.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CanvasCommand {
    Hello { pid: u32 },
    Upsert { item: CanvasItemSpec },
    Remove { session_id: u64, id: String },
    ClearSession { session_id: u64 },
    SetLocked { locked: bool },
}

/// Events sent from the `overlay` renderer back to the owning `serve` daemon over `overlay.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CanvasEvent {
    HelloOk {
        version: u32,
    },
    Choice {
        session_id: u64,
        id: String,
        choice: String,
    },
    Dismissed {
        session_id: u64,
        id: String,
    },
    Stop {
        session_id: u64,
        id: String,
    },
}

/// Removes `overlay.sock` on drop (only if the path is still a Unix socket).
pub struct OverlaySocketGuard(PathBuf);

impl OverlaySocketGuard {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OverlaySocketGuard {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Bind `<dir>/overlay.sock` (`0600` inside private `0700` dir) in non-blocking mode.
/// Refuses non-sockets and refuses to overwrite a live listening socket.
pub fn bind_overlay_listener(dir: &Path) -> Result<(StdUnixListener, OverlaySocketGuard)> {
    activity::ensure_dir(dir)?;
    let path = activity::overlay_socket_path(dir);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket() {
            bail!(
                "{} exists and is not a socket; refusing to remove it",
                path.display()
            );
        }
        if StdUnixStream::connect(&path).is_ok() {
            bail!(
                "Another overlay renderer is already listening on {}",
                path.display()
            );
        }
        let _ = std::fs::remove_file(&path);
    }
    let listener = StdUnixListener::bind(&path)
        .with_context(|| format!("Failed to bind overlay socket {}", path.display()))?;
    let guard = OverlaySocketGuard::new(path.clone());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Failed to chmod 0600 {}", path.display()))?;
    listener
        .set_nonblocking(true)
        .context("Failed to set overlay listener non-blocking")?;
    Ok((listener, guard))
}

/// Check a peer UID against `expected_uid`.
pub fn check_peer_uid_value(peer_uid: u32, expected_uid: u32) -> Result<()> {
    if peer_uid != expected_uid {
        bail!("Rejected overlay.sock connection from uid {peer_uid} (expected {expected_uid})");
    }
    Ok(())
}

/// Verify that `stream`'s peer has UID `expected_uid` via `SO_PEERCRED`.
pub fn verify_peer_uid(stream: &StdUnixStream, expected_uid: u32) -> Result<()> {
    let cred = rustix::net::sockopt::socket_peercred(stream)
        .context("Failed reading SO_PEERCRED on overlay.sock")?;
    check_peer_uid_value(cred.uid.as_raw(), expected_uid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ldm-overlay-proto-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn overlay_socket_binds_0600_and_checks_peercred() {
        let dir = tmp_dir("sock-perms");
        let (listener, guard) = bind_overlay_listener(&dir).unwrap();
        let sock = guard.path().to_path_buf();

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let sock_mode = std::fs::symlink_metadata(&sock)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600);

        // Same-UID connection passes SO_PEERCRED.
        let client = StdUnixStream::connect(&sock).unwrap();
        let (server_stream, _) = listener.accept().unwrap();
        let uid = activity::current_uid();
        assert!(verify_peer_uid(&server_stream, uid).is_ok());
        assert!(verify_peer_uid(&client, uid).is_ok());

        // Mismatched UID is rejected.
        assert!(verify_peer_uid(&server_stream, uid.wrapping_add(1)).is_err());
        assert!(check_peer_uid_value(uid.wrapping_add(1), uid).is_err());

        // Second bind while live is refused.
        assert!(bind_overlay_listener(&dir).is_err());

        drop(listener);
        drop(guard);
        assert!(!sock.exists());

        // Non-socket file at overlay.sock is refused.
        std::fs::write(&sock, b"not a socket").unwrap();
        assert!(bind_overlay_listener(&dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wire_commands_and_events_round_trip() {
        let cmd = CanvasCommand::Upsert {
            item: CanvasItemSpec {
                session_id: 7,
                id: "b1".into(),
                kind: CanvasItemKind::Bubble(BubbleSpec {
                    text: "Working on it".into(),
                    streaming: true,
                    status: Some(BubbleStatus::Thinking),
                    anchor: CanvasAnchor::Corner,
                    choices: vec!["Continue".into(), "Cancel".into()],
                    show_stop: true,
                }),
            },
        };
        let s = serde_json::to_string(&cmd).unwrap();
        let parsed: CanvasCommand = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, cmd);

        let ev = CanvasEvent::Choice {
            session_id: 7,
            id: "b1".into(),
            choice: "Continue".into(),
        };
        let s2 = serde_json::to_string(&ev).unwrap();
        let parsed2: CanvasEvent = serde_json::from_str(&s2).unwrap();
        assert_eq!(parsed2, ev);
    }
}
