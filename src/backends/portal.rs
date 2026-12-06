use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use image::RgbaImage;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::backends::CompositorBackend;
use crate::types::{Rect, WindowInfo};

/// GNOME / KDE Wayland backend using `xdg-desktop-portal` (`org.freedesktop.portal.Screenshot`)
/// over the existing pure-Rust `zbus` connection (zero `ashpd` bloat).
#[derive(Debug, Clone)]
pub struct PortalBackend {
    desktop_name: &'static str,
}

impl PortalBackend {
    pub fn new(desktop_name: &'static str) -> Self {
        Self { desktop_name }
    }

    async fn screenshot_via_portal(&self) -> Result<RgbaImage> {
        let conn = zbus::Connection::session()
            .await
            .context("Failed to connect to session D-Bus for xdg-desktop-portal")?;

        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("modal", Value::Bool(false));
        options.insert("interactive", Value::Bool(false));

        let reply = conn
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Screenshot"),
                "Screenshot",
                &("", options),
            )
            .await
            .context("Failed calling org.freedesktop.portal.Screenshot.Screenshot")?;

        let req_path: OwnedObjectPath = reply
            .body()
            .deserialize()
            .context("Invalid portal Request handle path")?;

        // Subscribe to the portal Request::Response signal on `req_path`.
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.portal.Request")?
            .member("Response")?
            .path(req_path.as_str())?
            .build();

        let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, Some(4)).await?;
        use futures_util_shim::NextMessage;
        let msg = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next_msg())
            .await
            .context("Timed out waiting for xdg-desktop-portal Screenshot response")?
            .ok_or_else(|| anyhow!("Portal signal stream ended before Response"))??;

        let (response_code, results): (u32, HashMap<String, OwnedValue>) = msg
            .body()
            .deserialize()
            .context("Failed to parse portal Response body")?;
        if response_code != 0 {
            bail!("xdg-desktop-portal Screenshot cancelled or denied (code {response_code})");
        }

        let uri_val = results
            .get("uri")
            .ok_or_else(|| anyhow!("Portal Screenshot response missing `uri`"))?;
        let uri = String::try_from(uri_val.try_clone()?)
            .context("Portal Screenshot `uri` is not a string")?;
        let path_str = uri
            .strip_prefix("file://")
            .ok_or_else(|| anyhow!("Unsupported portal screenshot URI `{uri}`"))?;
        let path = PathBuf::from(path_str);
        let img = image::open(&path)
            .with_context(|| format!("Failed to open portal screenshot at {}", path.display()))?
            .to_rgba8();
        let _ = std::fs::remove_file(&path);
        Ok(img)
    }
}

/// Minimal `Future` adapter to poll `zbus::MessageStream` without pulling in `futures-util`.
mod futures_util_shim {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    pub trait NextMessage {
        fn next_msg(&mut self) -> NextMsgFuture<'_, Self>
        where
            Self: Unpin;
    }

    pub struct NextMsgFuture<'a, S: ?Sized>(&'a mut S);

    impl NextMessage for zbus::MessageStream {
        fn next_msg(&mut self) -> NextMsgFuture<'_, Self> {
            NextMsgFuture(self)
        }
    }

    impl Future for NextMsgFuture<'_, zbus::MessageStream> {
        type Output = Option<zbus::Result<zbus::Message>>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            use zbus::export::ordered_stream::OrderedStream;
            match Pin::new(&mut *self.0).poll_next_before(cx, None) {
                Poll::Ready(zbus::export::ordered_stream::PollResult::Item { data, .. }) => {
                    Poll::Ready(Some(data))
                }
                Poll::Ready(zbus::export::ordered_stream::PollResult::Terminated) => {
                    Poll::Ready(None)
                }
                Poll::Ready(zbus::export::ordered_stream::PollResult::NoneBefore)
                | Poll::Pending => Poll::Pending,
            }
        }
    }
}

#[async_trait]
impl CompositorBackend for PortalBackend {
    fn name(&self) -> &'static str {
        self.desktop_name
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        // GNOME Mutter & KDE KWin restrict global window enumeration over Wayland;
        // AT-SPI2 (`desktop_snapshot(window_id="all")`) still inspects all accessible apps.
        Ok(Vec::new())
    }

    async fn focus_window(&self, _window_id: &str) -> Result<()> {
        bail!(
            "Programmatic window focus on {} requires a compositor extension (e.g. `kdotool` on KDE or Window Calls on GNOME); see CONTRIBUTING.md.",
            self.desktop_name
        )
    }

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbaImage> {
        let img = self.screenshot_via_portal().await?;
        if let Some(r) = region {
            let (w, h) = img.dimensions();
            let x = r.x.clamp(0, w.saturating_sub(1) as i32) as u32;
            let y = r.y.clamp(0, h.saturating_sub(1) as i32) as u32;
            let cw = r.width.min(w.saturating_sub(x));
            let ch = r.height.min(h.saturating_sub(y));
            if cw > 0 && ch > 0 {
                return Ok(image::imageops::crop_imm(&img, x, y, cw, ch).to_image());
            }
        }
        Ok(img)
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        // Fallback: derive logical desktop size from a portal capture.
        let img = self.screenshot_via_portal().await?;
        let (w, h) = img.dimensions();
        Ok(Rect::new(0, 0, w, h))
    }
}
