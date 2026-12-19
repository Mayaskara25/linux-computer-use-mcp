use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use image::RgbImage;
use tokio::sync::{Mutex, OnceCell};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::backends::CompositorBackend;
use crate::types::{Rect, WindowInfo};

const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const PORTAL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const MUTTER_TIMEOUT: Duration = Duration::from_secs(2);

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

type MonitorSpec = (String, String, String, String);
type DisplayMode = (
    String,
    i32,
    i32,
    f64,
    f64,
    Vec<f64>,
    HashMap<String, OwnedValue>,
);
type PhysicalMonitor = (MonitorSpec, Vec<DisplayMode>, HashMap<String, OwnedValue>);
type LogicalMonitor = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<MonitorSpec>,
    HashMap<String, OwnedValue>,
);
type MutterDisplayState = (
    u32,
    Vec<PhysicalMonitor>,
    Vec<LogicalMonitor>,
    HashMap<String, OwnedValue>,
);

/// GNOME / KDE Wayland backend using `xdg-desktop-portal` (`org.freedesktop.portal.Screenshot`)
/// over a cached pure-Rust `zbus` session connection (zero `ashpd` bloat).
#[derive(Debug)]
pub struct PortalBackend {
    desktop_name: &'static str,
    session: OnceCell<zbus::Connection>,
    desktop_bounds: Mutex<Option<Rect>>,
}

impl PortalBackend {
    pub fn new(desktop_name: &'static str) -> Self {
        Self {
            desktop_name,
            session: OnceCell::new(),
            desktop_bounds: Mutex::new(None),
        }
    }

    async fn session_conn(&self) -> Result<&zbus::Connection> {
        self.session
            .get_or_try_init(|| async {
                tokio::time::timeout(PORTAL_CALL_TIMEOUT, zbus::Connection::session())
                    .await
                    .context("Timed out connecting to session D-Bus for xdg-desktop-portal")?
                    .context("Failed to connect to session D-Bus for xdg-desktop-portal")
            })
            .await
    }

    async fn query_mutter_bounds(&self) -> Option<Rect> {
        let conn = self.session_conn().await.ok()?;
        let reply = tokio::time::timeout(
            MUTTER_TIMEOUT,
            conn.call_method(
                Some("org.gnome.Mutter.DisplayConfig"),
                "/org/gnome/Mutter/DisplayConfig",
                Some("org.gnome.Mutter.DisplayConfig"),
                "GetCurrentState",
                &(),
            ),
        )
        .await
        .ok()?
        .ok()?;

        let state: MutterDisplayState = reply.body().deserialize().ok()?;
        parse_mutter_display_state(&state)
    }

    async fn screenshot_via_portal(&self) -> Result<RgbImage> {
        let conn = self.session_conn().await?;
        let unique_name = conn
            .unique_name()
            .ok_or_else(|| anyhow!("Session D-Bus connection has no unique name"))?;

        let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let handle_token = format!("ldm_{}_{seq}", std::process::id());
        let expected_path = portal_request_path(unique_name.as_str(), &handle_token);

        // Subscribe to Request::Response BEFORE calling Screenshot to eliminate the signal race.
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.portal.Request")?
            .member("Response")?
            .path(expected_path.as_str())?
            .build();
        let mut stream = zbus::MessageStream::for_match_rule(rule, conn, Some(4)).await?;

        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(handle_token.as_str()));
        options.insert("modal", Value::Bool(false));
        options.insert("interactive", Value::Bool(false));

        let reply = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            conn.call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Screenshot"),
                "Screenshot",
                &("", options),
            ),
        )
        .await
        .context("Timed out calling org.freedesktop.portal.Screenshot.Screenshot")?
        .context("Failed calling org.freedesktop.portal.Screenshot.Screenshot")?;

        let req_path: OwnedObjectPath = reply
            .body()
            .deserialize()
            .context("Invalid portal Request handle path")?;

        // Fallback for legacy portal implementations that ignore `handle_token`.
        if req_path.as_str() != expected_path {
            let fallback_rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface("org.freedesktop.portal.Request")?
                .member("Response")?
                .path(req_path.as_str())?
                .build();
            stream = zbus::MessageStream::for_match_rule(fallback_rule, conn, Some(4)).await?;
        }

        use futures_util_shim::NextMessage;
        let msg = tokio::time::timeout(PORTAL_RESPONSE_TIMEOUT, stream.next_msg())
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
        let path = decode_file_uri(&uri)?;

        // Always unlink the temporary screenshot file, even if image decoding fails.
        tokio::task::spawn_blocking(move || {
            let res = image::open(&path)
                .with_context(|| format!("Failed to open portal screenshot at {}", path.display()))
                .map(|img| img.to_rgb8());
            let _ = std::fs::remove_file(&path);
            res
        })
        .await
        .context("Portal image decode task panicked")?
    }
}

fn portal_request_path(unique_name: &str, handle_token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}")
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_bytes(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            if i + 2 >= input.len() {
                bail!("Truncated percent-encoding in URI");
            }
            let hi =
                hex_val(input[i + 1]).ok_or_else(|| anyhow!("Invalid percent-encoding in URI"))?;
            let lo =
                hex_val(input[i + 2]).ok_or_else(|| anyhow!("Invalid percent-encoding in URI"))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn decode_file_uri(uri: &str) -> Result<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| anyhow!("Unsupported portal screenshot URI `{uri}`"))?;
    let encoded_path = if rest.starts_with('/') {
        rest
    } else if rest.len() > 9
        && rest[..9].eq_ignore_ascii_case("localhost")
        && rest.as_bytes()[9] == b'/'
    {
        &rest[9..]
    } else {
        bail!("Unsupported non-local portal screenshot URI `{uri}`");
    };

    let bytes = percent_decode_bytes(encoded_path.as_bytes())?;
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn parse_mutter_display_state(state: &MutterDisplayState) -> Option<Rect> {
    let (_serial, physical_monitors, logical_monitors, props) = state;
    // Mutter layout-mode: 1 = logical (default), 2 = physical.
    let layout_mode = props
        .get("layout-mode")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);

    let mut active_modes: HashMap<&MonitorSpec, (i32, i32)> = HashMap::new();
    for (spec, modes, _mprops) in physical_monitors {
        for (_id, w, h, _refresh, _pref_scale, _scales, mode_props) in modes {
            let is_current = mode_props
                .get("is-current")
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            if is_current && *w > 0 && *h > 0 {
                active_modes.insert(spec, (*w, *h));
                break;
            }
        }
    }

    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut found = false;

    for (x, y, scale, transform, _primary, specs, _lprops) in logical_monitors {
        let Some((raw_w, raw_h)) = specs.iter().find_map(|s| active_modes.get(s).copied()) else {
            continue;
        };
        found = true;
        let (rot_w, rot_h) = if transform % 2 == 1 {
            (raw_h, raw_w)
        } else {
            (raw_w, raw_h)
        };
        let effective_scale = if layout_mode == 2 {
            1.0
        } else if scale.is_finite() && *scale > 0.0 {
            *scale
        } else {
            1.0
        };
        let logical_w = (f64::from(rot_w) / effective_scale).round() as i32;
        let logical_h = (f64::from(rot_h) / effective_scale).round() as i32;

        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(x.saturating_add(logical_w));
        max_y = max_y.max(y.saturating_add(logical_h));
    }

    if !found {
        return None;
    }

    let width = u32::try_from(max_x.checked_sub(min_x)?).ok()?;
    let height = u32::try_from(max_y.checked_sub(min_y)?).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(Rect::new(min_x, min_y, width, height))
}

fn crop_rgb_image(img: RgbImage, region: Rect) -> Result<RgbImage> {
    if !region.is_non_empty() {
        bail!("Capture region must have non-zero width and height");
    }
    let (w, h) = img.dimensions();
    let x0 = i64::from(region.x).max(0);
    let y0 = i64::from(region.y).max(0);
    let x1 = (i64::from(region.x) + i64::from(region.width)).min(i64::from(w));
    let y1 = (i64::from(region.y) + i64::from(region.height)).min(i64::from(h));
    if x1 <= x0 || y1 <= y0 {
        bail!(
            "Capture region ({},{} {}x{}) lies outside screen ({}x{})",
            region.x,
            region.y,
            region.width,
            region.height,
            w,
            h
        );
    }
    let cx = x0 as u32;
    let cy = y0 as u32;
    let cw = (x1 - x0) as u32;
    let ch = (y1 - y0) as u32;
    Ok(image::imageops::crop_imm(&img, cx, cy, cw, ch).to_image())
}

/// Minimal `Future` adapter to poll `zbus::MessageStream` without pulling in `futures-util`.
pub(crate) mod futures_util_shim {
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

    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
        let img = self.screenshot_via_portal().await?;
        match region {
            Some(r) => crop_rgb_image(img, r),
            None => Ok(img),
        }
    }

    async fn desktop_bounds(&self) -> Result<Rect> {
        if let Some(cached) = *self.desktop_bounds.lock().await {
            return Ok(cached);
        }

        let bounds = if let Some(mutter_bounds) = self.query_mutter_bounds().await {
            mutter_bounds
        } else {
            // Fallback (e.g. KDE): derive desktop size from a single portal capture and cache it.
            let img = self.screenshot_via_portal().await?;
            let (w, h) = img.dimensions();
            Rect::new(0, 0, w, h)
        };

        *self.desktop_bounds.lock().await = Some(bounds);
        Ok(bounds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_portal_request_path_from_unique_name() {
        assert_eq!(
            portal_request_path(":1.42", "ldm_100_1"),
            "/org/freedesktop/portal/desktop/request/1_42/ldm_100_1"
        );
    }

    #[test]
    fn decodes_percent_encoded_and_localhost_file_uris() {
        assert_eq!(
            decode_file_uri("file:///tmp/my%20shot%20%C3%A9.png").unwrap(),
            PathBuf::from("/tmp/my shot é.png")
        );
        assert_eq!(
            decode_file_uri("file://localhost/tmp/a%20b.png").unwrap(),
            PathBuf::from("/tmp/a b.png")
        );
        assert!(decode_file_uri("http://example.com/a.png").is_err());
        assert!(decode_file_uri("file://remotehost/tmp/a.png").is_err());
        assert!(decode_file_uri("file:///tmp/bad%2").is_err());
    }

    #[test]
    fn clips_negative_origin_crops_accurately() {
        let img = RgbImage::from_fn(100, 80, |x, y| image::Rgb([x as u8, y as u8, 0]));
        // Negative origin overlapping [0..30, 0..20)
        let cropped = crop_rgb_image(img.clone(), Rect::new(-10, -5, 40, 25)).unwrap();
        assert_eq!(cropped.dimensions(), (30, 20));
        assert_eq!(cropped.get_pixel(0, 0).0, [0, 0, 0]);
        assert_eq!(cropped.get_pixel(29, 19).0, [29, 19, 0]);

        // Completely outside screen
        assert!(crop_rgb_image(img.clone(), Rect::new(-50, 0, 20, 20)).is_err());
        assert!(crop_rgb_image(img, Rect::new(100, 0, 20, 20)).is_err());
    }

    #[test]
    fn parses_mutter_display_state_with_scaling_and_rotation() {
        let spec_a = ("DP-1".into(), "Vendor".into(), "ProdA".into(), "001".into());
        let spec_b = (
            "HDMI-1".into(),
            "Vendor".into(),
            "ProdB".into(),
            "002".into(),
        );
        let mut current_props = HashMap::new();
        current_props.insert("is-current".to_string(), OwnedValue::from(true));

        let physical = vec![
            (
                spec_a.clone(),
                vec![(
                    "2560x1440@60".into(),
                    2560,
                    1440,
                    60.0,
                    2.0,
                    vec![1.0, 2.0],
                    current_props.clone(),
                )],
                HashMap::new(),
            ),
            (
                spec_b.clone(),
                vec![(
                    "1920x1080@60".into(),
                    1920,
                    1080,
                    60.0,
                    1.0,
                    vec![1.0],
                    current_props,
                )],
                HashMap::new(),
            ),
        ];

        // Monitor A: 2560x1440 @ scale 2.0 => 1280x720 at (0, 0)
        // Monitor B: 1920x1080 rotated 90° => 1080x1920 at (-1080, 0)
        let logical = vec![
            (0, 0, 2.0, 0, true, vec![spec_a], HashMap::new()),
            (-1080, 0, 1.0, 1, false, vec![spec_b], HashMap::new()),
        ];

        let state: MutterDisplayState = (1, physical, logical, HashMap::new());
        assert_eq!(
            parse_mutter_display_state(&state),
            Some(Rect::new(-1080, 0, 2360, 1920))
        );
    }
}
