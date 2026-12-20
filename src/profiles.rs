//! Learned per-app measurement profiles (`~/.local/state/linux-desktop-mcp/profiles.json`).
//!
//! Records only compact numeric/boolean/enum measurements observed during normal operation
//! (never window titles, element text, hostnames, URLs, or history), keyed by normalized window
//! class (plus a salted SHA-256 hash of the domain for browsers, using a per-state-dir random
//! `0600` salt file `profiles.salt`). Entries expire automatically after [`DEFAULT_TTL_SECS`]
//! (28 days). Can be disabled entirely with `--no-profiles` or `LINUX_DESKTOP_MCP_NO_PROFILES=1`.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::activity;

/// Schema version for `profiles.json`.
pub const FORMAT_VERSION: u32 = 1;
/// Entries expire after 4 weeks (28 days).
pub const DEFAULT_TTL_SECS: u64 = 28 * 24 * 3600;
/// Cap total stored profiles so the file stays small.
pub const MAX_PROFILES: usize = 256;
/// Consecutive silent background actions required before treating an app as silent.
pub const SILENT_STREAK_THRESHOLD: u32 = 3;
/// Short event-wait cap (ms) used instead of 1500 ms once an app has been silent for
/// [`SILENT_STREAK_THRESHOLD`] consecutive background actions. Events are still subscribed so
/// any reaction resets the streak.
pub const SHORT_SILENT_SETTLE_MS: u64 = 120;
const SALT_LEN: usize = 32;

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolve the default path for learned app profiles:
/// 1. `$LINUX_DESKTOP_MCP_STATE_DIR/profiles.json` (keeps test runs isolated),
/// 2. `$XDG_STATE_HOME/linux-desktop-mcp/profiles.json`,
/// 3. `$HOME/.local/state/linux-desktop-mcp/profiles.json`,
/// 4. `/tmp/linux-desktop-mcp-<uid>/profiles.json`.
pub fn default_profiles_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("LINUX_DESKTOP_MCP_STATE_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("profiles.json");
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(xdg)
            .join("linux-desktop-mcp")
            .join("profiles.json");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("linux-desktop-mcp")
            .join("profiles.json");
    }
    PathBuf::from(format!(
        "/tmp/linux-desktop-mcp-{}",
        activity::current_uid()
    ))
    .join("profiles.json")
}

/// Salt file paired with `profiles_path` in the same state directory (`0600`).
pub fn salt_path_for(profiles_path: &Path) -> PathBuf {
    profiles_path.with_file_name("profiles.salt")
}

/// Whether `class` is a web browser whose profiles may be scoped by salted domain hash.
pub fn is_browser_class(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    [
        "firefox",
        "librewolf",
        "floorp",
        "waterfox",
        "zen",
        "chromium",
        "chrome",
        "brave",
        "vivaldi",
        "microsoft-edge",
        "msedge",
        "epiphany",
        "falkon",
    ]
    .iter()
    .any(|b| c.contains(b))
}

/// Extract a sanitized lowercase hostname/domain from an explicit `http://` or `https://` URL.
/// Discards credentials, port, path, query, fragment, and rejects anything that does not look
/// like a plain host. The returned domain is only fed into [`salted_domain_tag`] and never stored.
pub fn extract_domain(raw: &str) -> Option<String> {
    let s = raw.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        return None;
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let host = host.trim_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 128
        || !host.contains('.')
        || !host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    Some(host)
}

fn normalize_class(class: &str) -> Option<String> {
    let clean: String = class
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(96)
        .collect();
    (!clean.is_empty() && !is_generic_runtime_class(&clean)).then_some(clean)
}

/// Window classes that name a language runtime or wrapper rather than an app (a PyQt or Tk app
/// reports `python3`, a Swing app `java`): every app on that runtime would share one profile and
/// inherit another app's measurements, so these get no profile.
fn is_generic_runtime_class(clean: &str) -> bool {
    let base = clean.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    matches!(
        base,
        "python"
            | "java"
            | "sun-awt-x11-xframe"
            | "electron"
            | "node"
            | "nodejs"
            | "wine"
            | "wine64"
            | "mono"
            | "perl"
            | "ruby"
            | "gjs"
            | "tclsh"
            | "wish"
    )
}

/// 16-hex-char (64-bit) prefix of `SHA-256(salt || 0x00 || domain)`.
pub fn salted_domain_tag(salt: &[u8], domain: &str) -> String {
    let mut input = Vec::with_capacity(salt.len() + 1 + domain.len());
    input.extend_from_slice(salt);
    input.push(0);
    input.extend_from_slice(domain.as_bytes());
    let digest = sha256(&input);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelativeActionHint {
    Child,
    Parent,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Compact per-app measurements only (never titles, text, hostnames, URLs, or history).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppProfile {
    /// Unix epoch seconds when this entry was last updated.
    pub updated_at_s: u64,
    /// App sent no AT-SPI events for [`SILENT_STREAK_THRESHOLD`] consecutive background actions:
    /// still subscribe to events, but use the short cap ([`SHORT_SILENT_SETTLE_MS`]) instead of
    /// 1500 ms so any reaction resets the streak.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_atspi_events: Option<bool>,
    /// Consecutive background actions that emitted no AT-SPI events.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub silent_event_streak: u32,
    /// Learned preference when an element's AT-SPI action lives on a covering child or parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_on_relative: Option<RelativeActionHint>,
    /// Measured page build time (ms) after launch for young browser windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_build_ms: Option<u64>,
    /// App opens popups/dialogs on the wrong workspace during background actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popups_wrong_workspace: Option<bool>,
    /// App has Qt5-style dropdowns whose AT-SPI Selection does not commit without real input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropdown_needs_real_input: Option<bool>,
    /// Measured median logical pixels scrolled per wheel notch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub px_per_scroll_notch: Option<u32>,
}

impl AppProfile {
    pub fn is_expired(&self, now_s: u64, ttl_secs: u64) -> bool {
        now_s.saturating_sub(self.updated_at_s) >= ttl_secs
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProfileFile {
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, AppProfile>,
}

impl Default for ProfileFile {
    fn default() -> Self {
        Self {
            version: FORMAT_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

struct StoreInner {
    enabled: bool,
    path: Option<PathBuf>,
    salt: Option<Vec<u8>>,
    ttl_secs: u64,
    entries: BTreeMap<String, AppProfile>,
}

/// Thread-safe, disk-backed learned app profile store.
pub struct ProfileStore {
    inner: Mutex<StoreInner>,
}

impl ProfileStore {
    /// Disabled store (`--no-profiles`): never reads or writes disk, lookups always return `None`.
    pub fn disabled() -> Self {
        Self {
            inner: Mutex::new(StoreInner {
                enabled: false,
                path: None,
                salt: None,
                ttl_secs: DEFAULT_TTL_SECS,
                entries: BTreeMap::new(),
            }),
        }
    }

    /// Load profiles from `path` (or start empty if missing/corrupt), pruning expired entries.
    pub fn load(path: PathBuf) -> Self {
        Self::load_with_ttl_at(path, DEFAULT_TTL_SECS, now_epoch_secs())
    }

    pub fn load_with_ttl_at(path: PathBuf, ttl_secs: u64, now_s: u64) -> Self {
        let mut entries = read_profile_file(&path).unwrap_or_default();
        entries.retain(|_, p| !p.is_expired(now_s, ttl_secs));
        prune_cap(&mut entries);
        Self {
            inner: Mutex::new(StoreInner {
                enabled: true,
                path: Some(path),
                salt: None,
                ttl_secs,
                entries,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StoreInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_enabled(&self) -> bool {
        self.lock().enabled
    }

    /// Turn learning and lookups on or off (for `--no-profiles`). When turned off, existing
    /// in-memory entries are cleared and disk is never read or written.
    pub fn set_enabled(&self, enabled: bool) {
        let mut st = self.lock();
        if st.enabled == enabled {
            return;
        }
        st.enabled = enabled;
        if !enabled {
            st.entries.clear();
            st.salt = None;
        } else if let Some(path) = st.path.clone() {
            let now_s = now_epoch_secs();
            let ttl = st.ttl_secs;
            let mut entries = read_profile_file(&path).unwrap_or_default();
            entries.retain(|_, p| !p.is_expired(now_s, ttl));
            prune_cap(&mut entries);
            st.entries = entries;
        }
    }

    /// Build the normalized profile key (`<class>`, or `<class>#<salted-domain-hash>` for
    /// browsers). Never returns or persists raw hostnames. Returns `None` if `class` is empty
    /// or profiles are disabled.
    pub fn key_for(&self, class: &str, url: Option<&str>) -> Option<String> {
        let clean_class = normalize_class(class)?;
        let mut st = self.lock();
        if !st.enabled {
            return None;
        }
        if is_browser_class(&clean_class)
            && let Some(domain) = url.and_then(extract_domain)
        {
            if st.salt.is_none()
                && let Some(path) = st.path.as_ref()
                && let Ok(s) = load_or_create_salt(&salt_path_for(path))
            {
                st.salt = Some(s);
            }
            if let Some(salt) = st.salt.as_deref() {
                let tag = salted_domain_tag(salt, &domain);
                return Some(format!("{clean_class}#{tag}"));
            }
        }
        Some(clean_class)
    }

    /// Look up a non-expired profile for `key` (falling back to the bare class before `#` when
    /// a browser domain-hashed key has no entry yet).
    pub fn get(&self, key: &str) -> Option<AppProfile> {
        self.get_at(key, now_epoch_secs())
    }

    pub fn get_at(&self, key: &str, now_s: u64) -> Option<AppProfile> {
        let st = self.lock();
        if !st.enabled {
            return None;
        }
        if let Some(p) = st.entries.get(key)
            && !p.is_expired(now_s, st.ttl_secs)
        {
            return Some(p.clone());
        }
        if let Some((base, _)) = key.split_once('#')
            && let Some(p) = st.entries.get(base)
            && !p.is_expired(now_s, st.ttl_secs)
        {
            return Some(p.clone());
        }
        None
    }

    /// True if `key` has been silent for at least [`SILENT_STREAK_THRESHOLD`] consecutive
    /// background actions (and has not since emitted an event).
    pub fn sends_no_atspi_events(&self, key: &str) -> bool {
        self.get(key).is_some_and(|p| {
            p.no_atspi_events == Some(true) && p.silent_event_streak >= SILENT_STREAK_THRESHOLD
        })
    }

    /// Preferred relative (`child` or `parent`) when an element itself has no AT-SPI action.
    pub fn relative_action_hint(&self, key: &str) -> Option<RelativeActionHint> {
        self.get(key).and_then(|p| p.action_on_relative)
    }

    /// Measured page build time (ms) after launch, if known.
    pub fn page_build_ms(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(|p| p.page_build_ms)
    }

    /// True if this app has opened popups on the wrong workspace during background actions.
    pub fn popups_wrong_workspace(&self, key: &str) -> bool {
        self.get(key)
            .and_then(|p| p.popups_wrong_workspace)
            .unwrap_or(false)
    }

    /// True if this app has Qt5-style dropdowns that require real input to commit.
    pub fn dropdown_needs_real_input(&self, key: &str) -> bool {
        self.get(key)
            .and_then(|p| p.dropdown_needs_real_input)
            .unwrap_or(false)
    }

    fn update_at(&self, key: &str, now_s: u64, f: impl FnOnce(&mut AppProfile)) {
        let snapshot = {
            let mut st = self.lock();
            if !st.enabled || key.is_empty() {
                return;
            }
            let ttl = st.ttl_secs;
            st.entries.retain(|_, p| !p.is_expired(now_s, ttl));
            let entry = st.entries.entry(key.to_string()).or_default();
            entry.updated_at_s = now_s;
            f(entry);
            prune_cap(&mut st.entries);
            st.path.clone().map(|p| (p, st.entries.clone()))
        };
        if let Some((path, entries)) = snapshot {
            let _ = write_profile_file(&path, &entries);
        }
    }

    /// Record whether a background AT-SPI action emitted any AT-SPI events.
    /// Marks the app silent only after [`SILENT_STREAK_THRESHOLD`] (3) consecutive silent actions;
    /// any reaction resets `silent_event_streak` to 0 and clears `no_atspi_events`.
    pub fn record_atspi_event_result(&self, key: &str, saw_events: bool) {
        self.record_atspi_event_result_at(key, saw_events, now_epoch_secs());
    }

    pub fn record_atspi_event_result_at(&self, key: &str, saw_events: bool, now_s: u64) {
        self.update_at(key, now_s, |p| {
            if saw_events {
                p.silent_event_streak = 0;
                p.no_atspi_events = Some(false);
            } else {
                p.silent_event_streak = p.silent_event_streak.saturating_add(1);
                if p.silent_event_streak >= SILENT_STREAK_THRESHOLD {
                    p.no_atspi_events = Some(true);
                }
            }
        });
    }

    /// Record that an AT-SPI press succeeded via a covering child or parent element.
    pub fn record_relative_action(&self, key: &str, hint: RelativeActionHint) {
        self.update_at(key, now_epoch_secs(), |p| {
            p.action_on_relative = Some(hint);
        });
    }

    /// Record measured page build time (ms) after launch (exponential moving average, clamped).
    pub fn record_page_build_ms(&self, key: &str, ms: u64) {
        let clamped = ms.min(3000);
        self.update_at(key, now_epoch_secs(), |p| {
            p.page_build_ms = Some(match p.page_build_ms {
                Some(prev) => (prev * 2 + clamped) / 3,
                None => clamped,
            });
        });
    }

    /// Record whether popups opened on the wrong workspace during a background action.
    pub fn record_popups_wrong_workspace(&self, key: &str, wrong: bool) {
        self.update_at(key, now_epoch_secs(), |p| {
            p.popups_wrong_workspace = Some(wrong);
        });
    }

    /// Record whether dropdown selection required real input (Qt5-style `QComboBox`).
    pub fn record_dropdown_needs_real_input(&self, key: &str, needs_real: bool) {
        self.update_at(key, now_epoch_secs(), |p| {
            p.dropdown_needs_real_input = Some(needs_real);
        });
    }

    /// Record measured logical pixels scrolled per wheel notch (EMA).
    pub fn record_scroll_px_per_notch(&self, key: &str, px: u32) {
        if px == 0 {
            return;
        }
        let clamped = px.min(4000);
        self.update_at(key, now_epoch_secs(), |p| {
            p.px_per_scroll_notch = Some(match p.px_per_scroll_notch {
                Some(prev) => (prev * 2 + clamped) / 3,
                None => clamped,
            });
        });
    }
}

fn load_or_create_salt(path: &Path) -> std::io::Result<Vec<u8>> {
    if let Ok(existing) = std::fs::read(path)
        && existing.len() >= 16
    {
        return Ok(existing);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let strict = parent.to_string_lossy().starts_with("/tmp/");
        let _ = activity::ensure_private_dir(parent, strict);
    }
    let mut salt = [0u8; SALT_LEN];
    if let Ok(mut urandom) = std::fs::File::open("/dev/urandom")
        && urandom.read_exact(&mut salt).is_ok()
    {
        // Cryptographically random salt from kernel CSPRNG.
    } else {
        // Defensive fallback if /dev/urandom is inaccessible in a restricted container.
        let mut seed = Vec::new();
        seed.extend_from_slice(&now_epoch_secs().to_le_bytes());
        seed.extend_from_slice(&std::process::id().to_le_bytes());
        seed.extend_from_slice(&(path.as_os_str().len() as u64).to_le_bytes());
        salt = sha256(&seed);
    }
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut f) => {
            f.write_all(&salt)?;
            f.sync_all()?;
            Ok(salt.to_vec())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read(path)?;
            if existing.len() >= 16 {
                Ok(existing)
            } else {
                Ok(salt.to_vec())
            }
        }
        Err(e) => Err(e),
    }
}

fn prune_cap(entries: &mut BTreeMap<String, AppProfile>) {
    while entries.len() > MAX_PROFILES {
        let oldest_key = entries
            .iter()
            .min_by_key(|(_, p)| p.updated_at_s)
            .map(|(k, _)| k.clone());
        match oldest_key {
            Some(k) => {
                entries.remove(&k);
            }
            None => break,
        }
    }
}

fn read_profile_file(path: &Path) -> Option<BTreeMap<String, AppProfile>> {
    let bytes = std::fs::read(path).ok()?;
    let file: ProfileFile = serde_json::from_slice(&bytes).ok()?;
    if file.version != FORMAT_VERSION {
        return None;
    }
    Some(file.entries)
}

fn write_profile_file(path: &Path, entries: &BTreeMap<String, AppProfile>) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let strict = parent.to_string_lossy().starts_with("/tmp/");
        let _ = activity::ensure_private_dir(parent, strict);
    }
    let payload = ProfileFile {
        version: FORMAT_VERSION,
        entries: entries.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Standard FIPS 180-4 SHA-256 (zero external dependencies) for salted browser domain hashing.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_profile_path(label: &str) -> (PathBuf, PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ldm-profiles-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");
        (dir, path)
    }

    #[test]
    fn generic_runtime_classes_get_no_profile() {
        let store = ProfileStore::disabled();
        store.set_enabled(true);
        for class in [
            "python3",
            "Python3.12",
            "python",
            "java",
            "electron",
            "wine64",
        ] {
            assert_eq!(store.key_for(class, None), None, "{class}");
        }
        assert_eq!(
            store.key_for("gtk3_app.py", None).as_deref(),
            Some("gtk3_app.py")
        );
        assert_eq!(
            store.key_for("org.gnome.Calculator", None).as_deref(),
            Some("org.gnome.calculator")
        );
    }

    #[test]
    fn sha256_matches_nist_test_vector() {
        let digest = sha256(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn browser_keys_use_salted_domain_hash_and_profiles_json_contains_no_domain_text() {
        let (dir1, path1) = temp_profile_path("hash1");
        let (dir2, path2) = temp_profile_path("hash2");
        let store1 = ProfileStore::load(path1.clone());
        let store2 = ProfileStore::load(path2.clone());

        assert_eq!(
            store1.key_for("Qt5_App.py", None).as_deref(),
            Some("qt5_app.py")
        );
        // Non-browser ignores URLs; non-URL titles are never hashed or stored.
        assert_eq!(
            store1
                .key_for("kitty", Some("https://sensitive-bank.example.org/acct"))
                .as_deref(),
            Some("kitty")
        );
        assert_eq!(
            store1
                .key_for("firefox", Some("Inbox (3) - Secret Title"))
                .as_deref(),
            Some("firefox")
        );
        assert_eq!(store1.key_for("   ", None), None);

        let k1 = store1
            .key_for(
                "Firefox",
                Some("https://Sensitive-Bank.Example.ORG:8443/secret/path?token=abc#frag"),
            )
            .unwrap();
        let k1_same = store1
            .key_for("firefox", Some("http://sensitive-bank.example.org/other"))
            .unwrap();
        let k2 = store2
            .key_for("firefox", Some("https://sensitive-bank.example.org/"))
            .unwrap();

        // Same store + same domain -> identical deterministic salted key; different salt -> different tag.
        assert_eq!(k1, k1_same);
        assert_ne!(k1, k2);
        assert!(k1.starts_with("firefox#"));
        assert_eq!(k1.len(), "firefox#".len() + 16);

        // Salt file exists with strict 0600 permissions.
        let salt_path = salt_path_for(&path1);
        let salt_mode = std::fs::metadata(&salt_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(salt_mode, 0o600);

        // Persist measurements under the hashed key and assert zero domain text appears in profiles.json.
        store1.record_page_build_ms(&k1, 800);
        store1.record_relative_action(&k1, RelativeActionHint::Parent);
        let raw = std::fs::read_to_string(&path1).unwrap();
        let lower = raw.to_ascii_lowercase();
        for forbidden in ["sensitive", "bank", "example", "org", "secret", "token"] {
            assert!(
                !lower.contains(forbidden),
                "profiles.json must not contain domain/URL text `{forbidden}`:\n{raw}"
            );
        }

        // Reloading from disk resolves the exact same salted key and measurement.
        let reloaded = ProfileStore::load(path1.clone());
        let k1_reloaded = reloaded
            .key_for("firefox", Some("https://sensitive-bank.example.org/"))
            .unwrap();
        assert_eq!(k1_reloaded, k1);
        assert_eq!(reloaded.page_build_ms(&k1_reloaded), Some(800));

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn silent_streak_requires_three_consecutive_silent_actions_and_resets_on_reaction() {
        let (dir, path) = temp_profile_path("streak");
        let t0 = 1_800_000_000u64;
        let store = ProfileStore::load_with_ttl_at(path.clone(), DEFAULT_TTL_SECS, t0);

        // 1st and 2nd silent actions: NOT treated as silent yet.
        store.record_atspi_event_result_at("quiet_app", false, t0);
        assert!(!store.sends_no_atspi_events("quiet_app"));
        assert_eq!(
            store.get_at("quiet_app", t0).unwrap().silent_event_streak,
            1
        );

        store.record_atspi_event_result_at("quiet_app", false, t0 + 1);
        assert!(!store.sends_no_atspi_events("quiet_app"));
        assert_eq!(
            store
                .get_at("quiet_app", t0 + 1)
                .unwrap()
                .silent_event_streak,
            2
        );

        // A reaction resets the streak before reaching 3.
        store.record_atspi_event_result_at("quiet_app", true, t0 + 2);
        assert!(!store.sends_no_atspi_events("quiet_app"));
        assert_eq!(
            store
                .get_at("quiet_app", t0 + 2)
                .unwrap()
                .silent_event_streak,
            0
        );

        // Now 3 consecutive silent actions mark the app silent.
        for i in 0..3 {
            store.record_atspi_event_result_at("quiet_app", false, t0 + 10 + i);
        }
        assert!(store.sends_no_atspi_events("quiet_app"));
        assert_eq!(
            store
                .get_at("quiet_app", t0 + 12)
                .unwrap()
                .silent_event_streak,
            3
        );

        // A later reaction resets the streak and clears no_atspi_events.
        store.record_atspi_event_result_at("quiet_app", true, t0 + 20);
        assert!(!store.sends_no_atspi_events("quiet_app"));
        assert_eq!(
            store
                .get_at("quiet_app", t0 + 20)
                .unwrap()
                .silent_event_streak,
            0
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_format_round_trip_and_permissions() {
        let (dir, path) = temp_profile_path("roundtrip");
        let t0 = 1_800_000_000u64;
        let store = ProfileStore::load_with_ttl_at(path.clone(), DEFAULT_TTL_SECS, t0);
        let fkey = store
            .key_for("firefox", Some("https://example.com/page"))
            .unwrap();
        for i in 0..SILENT_STREAK_THRESHOLD {
            store.record_atspi_event_result_at(&fkey, false, t0 + u64::from(i));
        }
        store.record_relative_action(&fkey, RelativeActionHint::Parent);
        store.record_page_build_ms(&fkey, 900);
        store.record_popups_wrong_workspace("qt5_app.py", true);
        store.record_dropdown_needs_real_input("qt5_app.py", true);
        store.record_scroll_px_per_notch("qt5_app.py", 64);

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\": 1"));
        assert!(!raw.contains("example.com"));

        let reloaded = ProfileStore::load_with_ttl_at(path.clone(), DEFAULT_TTL_SECS, t0 + 10);
        assert!(reloaded.sends_no_atspi_events(&fkey));
        assert_eq!(
            reloaded.relative_action_hint(&fkey),
            Some(RelativeActionHint::Parent)
        );
        assert_eq!(reloaded.page_build_ms(&fkey), Some(900));
        assert!(reloaded.popups_wrong_workspace("qt5_app.py"));
        assert!(reloaded.dropdown_needs_real_input("qt5_app.py"));
        assert_eq!(
            reloaded
                .get_at("qt5_app.py", t0 + 10)
                .unwrap()
                .px_per_scroll_notch,
            Some(64)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_expire_after_ttl() {
        let (dir, path) = temp_profile_path("expiry");
        let t0 = 1_800_000_000u64;
        let ttl = DEFAULT_TTL_SECS;
        let store = ProfileStore::load_with_ttl_at(path.clone(), ttl, t0);
        for i in 0..SILENT_STREAK_THRESHOLD {
            store.record_atspi_event_result_at("silent_app", false, t0 + u64::from(i));
        }
        let last = t0 + u64::from(SILENT_STREAK_THRESHOLD - 1);
        assert!(store.get_at("silent_app", last + ttl - 1).is_some());
        assert!(store.get_at("silent_app", last + ttl).is_none());

        let reloaded = ProfileStore::load_with_ttl_at(path.clone(), ttl, last + ttl + 5);
        assert!(reloaded.get_at("silent_app", last + ttl + 5).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_store_and_off_switch_never_read_or_write() {
        let (dir, path) = temp_profile_path("disabled");
        let store = ProfileStore::load(path.clone());
        store.set_enabled(false);
        assert!(!store.is_enabled());
        assert_eq!(store.key_for("firefox", Some("https://example.com/")), None);
        for _ in 0..SILENT_STREAK_THRESHOLD {
            store.record_atspi_event_result("silent_app", false);
        }
        store.record_dropdown_needs_real_input("qt5_app.py", true);
        assert!(!store.sends_no_atspi_events("silent_app"));
        assert!(!store.dropdown_needs_real_input("qt5_app.py"));
        assert!(
            !path.exists(),
            "disabled profile store must never create profiles.json"
        );
        assert!(
            !salt_path_for(&path).exists(),
            "disabled profile store must never create profiles.salt"
        );

        // Even if a file already exists, turning off ignores it.
        let writer = ProfileStore::load(path.clone());
        for _ in 0..SILENT_STREAK_THRESHOLD {
            writer.record_atspi_event_result("silent_app", false);
        }
        assert!(path.exists());
        writer.set_enabled(false);
        assert!(!writer.sends_no_atspi_events("silent_app"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
