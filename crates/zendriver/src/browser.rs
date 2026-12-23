//! Browser lifecycle: executable discovery, subprocess spawn, WS attach,
//! graceful teardown.
//!
//! Entry point is [`Browser::builder`] — start there for any zendriver
//! workflow. The launched [`Browser`] owns the Chrome subprocess and the
//! transport actor; dropping it terminates Chrome. Spawn additional pages
//! via [`Browser::new_tab`] and reach the initial page via
//! [`Browser::main_tab`].
//!
//! ```no_run
//! # async fn ex() -> zendriver::Result<()> {
//! let browser = zendriver::Browser::builder()
//!     .headless(true)
//!     .launch().await?;
//! let tab = browser.main_tab();
//! tab.goto("https://example.com").await?;
//! browser.close().await?;
//! # Ok(()) }
//! ```

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tracing::{debug, info, warn};
#[cfg(feature = "geo")]
use zendriver_stealth::Fingerprint;
use zendriver_stealth::{
    GpuBackend, InputProfile, Persona, Seed, StealthObserver, StealthProfile, Strategy, Surface,
};
use zendriver_transport::{
    CallError, Connection, ObserverError, PausedSession, SessionHandle, TargetObserver,
    TransportError,
};

use crate::error::{BrowserError, ZendriverError};
use crate::input::InputController;
use crate::tab::Tab;

/// Which Chromium-family browser channel to discover at launch.
///
/// Passed via [`BrowserBuilder::channel`]; consumed by
/// [`find_chrome_executable_for_channel`] to pick the per-OS candidate path
/// table. [`BrowserBuilder::executable`] still overrides channel discovery
/// entirely.
///
/// # Examples
///
/// ```no_run
/// use zendriver::Channel;
/// let builder = zendriver::Browser::builder().channel(Channel::Brave);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Channel {
    /// Google Chrome (stable). Same discovery as [`Channel::Auto`] minus the
    /// Chromium fallbacks.
    Chrome,
    /// Open-source Chromium build.
    Chromium,
    /// Brave Browser.
    Brave,
    /// Microsoft Edge.
    Edge,
    /// First Chromium-family browser found — the historical default (Chrome,
    /// then Chromium). Use a specific channel to force Brave / Edge.
    #[default]
    Auto,
}

/// Look for a Chromium-family binary on PATH and in conventional locations.
///
/// Returns the first path that exists, scanning the [`Channel::Auto`]
/// candidate table (Chrome, then Chromium). For a specific browser channel
/// (Brave / Edge / …) use [`find_chrome_executable_for_channel`].
///
/// # Errors
///
/// Returns [`BrowserError::ExecutableNotFound`] with the full list of
/// searched paths when no installation is found.
///
/// # Examples
///
/// ```no_run
/// match zendriver::browser::find_chrome_executable() {
///     Ok(p) => println!("found chrome at {}", p.display()),
///     Err(e) => eprintln!("no chrome installed: {e}"),
/// }
/// ```
pub fn find_chrome_executable() -> Result<PathBuf, BrowserError> {
    find_chrome_executable_for_channel(Channel::Auto)
}

/// Look for the binary of a specific [`Channel`] on PATH and in conventional
/// per-OS install locations.
///
/// Returns the first candidate that exists. [`Channel::Auto`] reproduces the
/// historical first-found behavior (Chrome, then Chromium).
///
/// # Errors
///
/// Returns [`BrowserError::ExecutableNotFound`] with the searched candidate
/// list when none of the channel's paths exist.
pub fn find_chrome_executable_for_channel(channel: Channel) -> Result<PathBuf, BrowserError> {
    let candidates = candidate_paths_for_channel(channel);
    for c in &candidates {
        if c.exists() {
            return Ok(c.clone());
        }
    }
    Err(BrowserError::ExecutableNotFound {
        searched: candidates,
    })
}

/// Build the ordered candidate-path list for `channel`.
///
/// PATH lookups come first (so a PATH-resolved binary wins over a fixed
/// install dir), followed by the per-OS conventional install locations for
/// the requested channel. Factored out (and `pub(crate)`) so unit tests can
/// assert the table without requiring the browser installed.
///
/// On Windows the machine-wide `Program Files` locations are listed ahead of
/// the per-user `%LOCALAPPDATA%` ones: callers take the first candidate that
/// *exists*, so a machine with a system-wide install resolves exactly as it
/// always has, and the per-user path is reached only where discovery would
/// otherwise have found nothing.
pub(crate) fn candidate_paths_for_channel(channel: Channel) -> Vec<PathBuf> {
    let mut v = Vec::new();

    // PATH lookups — names vary by channel.
    let path_names: &[&str] = match channel {
        Channel::Chrome => &["google-chrome", "google-chrome-stable", "chrome"],
        Channel::Chromium => &["chromium", "chromium-browser"],
        Channel::Brave => &["brave-browser", "brave"],
        Channel::Edge => &["microsoft-edge", "microsoft-edge-stable"],
        Channel::Auto => &[
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "chrome",
        ],
    };
    for name in path_names {
        if let Some(p) = which_on_path(name) {
            v.push(p);
        }
    }

    // Platform-specific known locations, per channel.
    #[cfg(target_os = "macos")]
    {
        let chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let chromium = "/Applications/Chromium.app/Contents/MacOS/Chromium";
        let brave = "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser";
        let edge = "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge";
        match channel {
            Channel::Chrome => v.push(PathBuf::from(chrome)),
            Channel::Chromium => v.push(PathBuf::from(chromium)),
            Channel::Brave => v.push(PathBuf::from(brave)),
            Channel::Edge => v.push(PathBuf::from(edge)),
            Channel::Auto => {
                v.push(PathBuf::from(chrome));
                v.push(PathBuf::from(chromium));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        match channel {
            Channel::Chrome => {
                v.push(PathBuf::from("/usr/bin/google-chrome"));
                v.push(PathBuf::from("/usr/bin/google-chrome-stable"));
            }
            Channel::Chromium => {
                v.push(PathBuf::from("/usr/bin/chromium"));
                v.push(PathBuf::from("/usr/bin/chromium-browser"));
                v.push(PathBuf::from("/snap/bin/chromium"));
            }
            Channel::Brave => {
                v.push(PathBuf::from("/usr/bin/brave-browser"));
                v.push(PathBuf::from("/usr/bin/brave"));
                v.push(PathBuf::from("/opt/brave.com/brave/brave-browser"));
            }
            Channel::Edge => {
                v.push(PathBuf::from("/usr/bin/microsoft-edge"));
                v.push(PathBuf::from("/usr/bin/microsoft-edge-stable"));
                v.push(PathBuf::from("/opt/microsoft/msedge/microsoft-edge"));
            }
            Channel::Auto => {
                v.push(PathBuf::from("/usr/bin/google-chrome"));
                v.push(PathBuf::from("/usr/bin/chromium"));
                v.push(PathBuf::from("/usr/bin/chromium-browser"));
                v.push(PathBuf::from("/snap/bin/chromium"));
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let chrome = [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ];
        let brave = [
            r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
            r"C:\Program Files (x86)\BraveSoftware\Brave-Browser\Application\brave.exe",
        ];
        let edge = [
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        ];

        // Per-user installs live under `%LOCALAPPDATA%` — where Chrome's
        // installer puts it whenever it runs without admin rights, which is the
        // common outcome on a locked-down or personal desktop. Only the two
        // `Program Files` (machine-wide) locations were ever checked, so on such
        // a machine discovery found nothing and `launch()` failed unless the
        // caller happened to set an explicit `chrome_path` / `CHROME_BIN`.
        //
        // `None` when the variable is unset (a service account, a stripped
        // environment), in which case the table is simply what it was before.
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        match channel {
            Channel::Chrome | Channel::Chromium | Channel::Auto => {
                for p in chrome {
                    v.push(PathBuf::from(p));
                }
                if let Some(local) = &local_app_data {
                    v.push(local.join(r"Google\Chrome\Application\chrome.exe"));
                }
            }
            Channel::Brave => {
                for p in brave {
                    v.push(PathBuf::from(p));
                }
                if let Some(local) = &local_app_data {
                    v.push(local.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
                }
            }
            Channel::Edge => {
                for p in edge {
                    v.push(PathBuf::from(p));
                }
                if let Some(local) = &local_app_data {
                    v.push(local.join(r"Microsoft\Edge\Application\msedge.exe"));
                }
            }
        }
    }

    v
}

fn which_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let full = dir.join(name);
        if full.is_file() {
            return Some(full);
        }
        #[cfg(target_os = "windows")]
        {
            let with_exe = dir.join(format!("{name}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

/// Extract the `host:port` authority from a `ws://HOST:PORT/...` (or `wss://`)
/// DevTools endpoint URL.
///
/// Returns `None` for inputs that don't carry a recognizable
/// `scheme://authority` shape. Used to compose [`Tab::inspector_url`] from the
/// endpoint the browser connected to.
pub(crate) fn debug_host_port_from_ws(ws_url: &str) -> Option<String> {
    // Strip the scheme, then take everything up to the first `/` (the path).
    let after_scheme = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))?;
    let authority = after_scheme
        .split('/')
        .next()
        .unwrap_or(after_scheme)
        .trim();
    if authority.is_empty() {
        None
    } else {
        Some(authority.to_string())
    }
}

/// Parse a `DevTools listening on ws://...` line from Chrome's stderr.
pub(crate) fn parse_devtools_line(line: &str) -> Option<String> {
    // Format: `DevTools listening on ws://127.0.0.1:NNNN/devtools/browser/UUID`
    let needle = "DevTools listening on ";
    let idx = line.find(needle)?;
    let rest = &line[idx + needle.len()..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let url = rest[..end].trim();
    if url.starts_with("ws://") || url.starts_with("wss://") {
        Some(url.to_string())
    } else {
        None
    }
}

/// Chrome's own record of the debug port it bound, written into the
/// `user_data_dir`. A second, independent source for the WS endpoint.
const DEVTOOLS_ACTIVE_PORT_FILE: &str = "DevToolsActivePort";

/// How often [`poll_devtools_active_port`] re-reads the file while waiting for
/// Chrome to create it.
const DEVTOOLS_PORT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Parse Chrome's `DevToolsActivePort` file into a `ws://` endpoint.
///
/// The file is two lines: the port Chrome actually bound (which is the only way
/// to learn it when launched with `--remote-debugging-port=0`), then the
/// browser target's path (`/devtools/browser/<uuid>`).
///
/// Both lines are required. The file is polled while Chrome may still be
/// creating it, so a partial read must yield `None` and let the caller keep
/// waiting rather than resolve an endpoint that will not dial.
pub(crate) fn parse_devtools_active_port(contents: &str) -> Option<String> {
    let mut lines = contents.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    // Guard a torn read: the path line must at least look like a path.
    if !path.starts_with('/') {
        return None;
    }
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

/// Wait for Chrome to write `<user_data_dir>/DevToolsActivePort`, then return
/// the `ws://` endpoint it describes.
///
/// Never returns until the file exists and parses — callers bound it with a
/// timeout (and race it against the stderr read).
pub(crate) async fn poll_devtools_active_port(user_data_dir: &Path) -> String {
    let path = user_data_dir.join(DEVTOOLS_ACTIVE_PORT_FILE);
    loop {
        if let Ok(contents) = tokio::fs::read_to_string(&path).await
            && let Some(url) = parse_devtools_active_port(&contents)
        {
            return url;
        }
        tokio::time::sleep(DEVTOOLS_PORT_POLL_INTERVAL).await;
    }
}

/// Which timeout error a failed launch should report, given the GPU backend.
///
/// A `Native` launch on a host whose GPU process cannot start is by far the
/// most likely cause of an endpoint timeout, so it gets its own variant.
fn launch_timeout_error(backend: GpuBackend) -> BrowserError {
    match backend {
        GpuBackend::Native => BrowserError::GpuBackendUnavailable,
        GpuBackend::Disabled | GpuBackend::SwiftShader => BrowserError::WsTimeout,
    }
}

/// What Chrome's `gpu.featureStatus.webgl` says about the WebGL pipeline it
/// actually initialized. See [`classify_webgl_feature_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebglAcceleration {
    /// Hardware-accelerated — what [`GpuBackend::Native`] promises.
    Hardware,
    /// Software-rasterized, blocklisted, or off. Either serves SwiftShader's
    /// values under a "native" label or yields no WebGL context at all.
    NotHardware,
    /// A status string this table does not know. Deliberately *not* a failure
    /// — see [`native_webgl_is_hardware_accelerated`].
    Unrecognized,
}

/// Classify one `gpu.featureStatus.webgl` string from `SystemInfo.getInfo`.
///
/// Chrome assembles these strings in `content/browser/gpu/gpu_internals_ui.cc`
/// from a `disabled`/`unavailable`/`enabled` stem plus suffixes. Measured
/// directly on Chrome 150.0.7871.186 (darwin, Apple M4 Pro) — one launch per
/// backend, `SystemInfo.getInfo` on the browser connection:
///
/// | launch | `featureStatus.webgl` | `featureStatus.gpu_compositing` |
/// |---|---|---|
/// | [`GpuBackend::Native`] (ANGLE Metal) | `enabled` | `enabled` |
/// | [`GpuBackend::SwiftShader`] | `enabled_readback` | `disabled_software` |
/// | [`GpuBackend::Disabled`] | `disabled_off` | `disabled_software` |
///
/// `enabled_readback` is Chrome saying "WebGL runs, but its output reaches the
/// screen through a software readback" — the measured signature of the
/// SwiftShader rasterizer. It is deliberately classified as
/// [`NotHardware`](WebglAcceleration::NotHardware): a `Native` launch that
/// quietly landed on software is precisely the outcome this check exists to
/// reject. The trade-off is that a host with a real GPU but GPU *compositing*
/// switched off would also be rejected; that configuration is rare, and
/// erring toward rejection keeps `Native` from ever serving software values.
fn classify_webgl_feature_status(status: &str) -> WebglAcceleration {
    match status {
        // `_on` means the feature is on; `_force` means a blocklist entry was
        // overridden (`--ignore-gpu-blocklist`). Both still render on the GPU.
        "enabled" | "enabled_on" | "enabled_force" | "enabled_force_on" => {
            WebglAcceleration::Hardware
        }
        "enabled_readback"
        | "software"
        | "software_only"
        | "disabled_software"
        | "disabled_off"
        | "disabled_off_ok"
        | "unavailable_software"
        | "unavailable_off"
        | "unavailable_off_ok" => WebglAcceleration::NotHardware,
        _ => WebglAcceleration::Unrecognized,
    }
}

/// Ask a freshly-launched Chrome whether it really got hardware WebGL.
///
/// `SystemInfo.getInfo` is a **browser-level** CDP domain, so this needs no
/// page and no navigation — one round-trip on the connection the handshake
/// just established.
///
/// Returns `false` **only** when Chrome positively reports a non-hardware
/// WebGL pipeline. Every other outcome — the call erroring, the domain being
/// unavailable, the key missing, a status string this build does not
/// recognize — warns and returns `true`.
///
/// **That leniency is deliberate; do not "tighten" it.** A missing or
/// unanswered diagnostic domain is not evidence of a missing GPU, and refusing
/// to launch over an unavailable introspection API would be a worse failure
/// than the one this check exists to prevent.
async fn native_webgl_is_hardware_accelerated(conn: &Connection) -> bool {
    let info = match conn.call_raw("SystemInfo.getInfo", json!({}), None).await {
        Ok(info) => info,
        Err(e) => {
            warn!(
                error = %e,
                "SystemInfo.getInfo failed; cannot verify GpuBackend::Native got a GPU, proceeding",
            );
            return true;
        }
    };

    let Some(status) = info
        .pointer("/gpu/featureStatus/webgl")
        .and_then(serde_json::Value::as_str)
    else {
        let feature_status = info.pointer("/gpu/featureStatus");
        warn!(
            ?feature_status,
            "SystemInfo.getInfo reported no gpu.featureStatus.webgl; \
             cannot verify GpuBackend::Native got a GPU, proceeding",
        );
        return true;
    };

    match classify_webgl_feature_status(status) {
        WebglAcceleration::Hardware => true,
        WebglAcceleration::NotHardware => false,
        WebglAcceleration::Unrecognized => {
            warn!(
                status,
                "unrecognized chrome WebGL feature status; \
                 cannot verify GpuBackend::Native got a GPU, proceeding",
            );
            true
        }
    }
}

/// Merge the stealth profile's `extra_flags` onto `base_flags` (the output of
/// [`BrowserBuilder::build_flags`]).
///
/// Only the ANGLE flags can arrive from both paths (`build_flags` emits them
/// for the stealth-`None` / non-Spoofed case via `effective_gpu_backend`, and
/// the profile emits them too when it carries a backend), so those are the
/// only flags deduped here. Everything else `extra_flags` contributes is
/// appended as-is — even if it happens to already be present in
/// `base_flags` — so the merged argv is unchanged from before this feature
/// for every backend that emits no ANGLE flags (in particular the default
/// `GpuBackend::Disabled` path, which must reproduce today's behavior
/// byte-for-byte, duplicate flags included).
pub(crate) fn merge_launch_flags(
    mut base_flags: Vec<String>,
    extra_flags: Vec<String>,
    gpu_backend: GpuBackend,
) -> Vec<String> {
    let angle = gpu_backend.angle_flags();
    for f in extra_flags {
        if angle.contains(&f) && base_flags.contains(&f) {
            continue;
        }
        base_flags.push(f);
    }
    base_flags
}

/// Whether `timezone` has the form of a tz database name of a region and a
/// place (`America/Los_Angeles`, `Etc/GMT+5`), or is `UTC`: the timezones
/// that mean the same to Chrome as its `TZ` environment variable and as the
/// `timezoneId` of `Emulation.setTimezoneOverride`.
///
/// `TZ` reads other strings differently: libc opens one that starts with `/`
/// (or `:/`) as a file, in every Chrome process; a POSIX offset such as
/// `GMT+5:30`, which the override takes as UTC+5:30, means UTC-5:30; and an
/// empty string means UTC, where an empty override means "no override".
fn is_tz_database_name(timezone: &str) -> bool {
    let name_bytes = |part: &str| {
        let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+');
        !part.is_empty() && part.bytes().all(ok)
    };
    timezone == "UTC" || (timezone.contains('/') && timezone.split('/').all(name_bytes))
}

/// The name and value of `flag` if it is a switch, parsed as Chrome parses a
/// POSIX command line: the name follows `--` or `-` and ends at the first
/// `=`, and a switch without `=` has the empty value.
fn parse_switch(flag: &str) -> Option<(&str, &str)> {
    let switch = flag.strip_prefix("--").or_else(|| flag.strip_prefix('-'))?;
    Some(switch.split_once('=').unwrap_or((switch, "")))
}

/// The value of `flag` if it is a `blink-settings` switch (see
/// [`parse_switch`]).
fn blink_settings_value(flag: &str) -> Option<&str> {
    match parse_switch(flag) {
        Some(("blink-settings", value)) => Some(value),
        _ => None,
    }
}

/// Give Chrome the Blink settings `ours` (`name=value` items) on top of the
/// caller's `--blink-settings`, if any, in the argv `flags`.
///
/// Chrome reads only the last `--blink-settings` switch, so a separate
/// switch for `ours` would either be dropped or drop the caller's. So `ours`
/// go in front of the value of the caller's last switch, replacing it; Blink
/// applies the settings in order, so where both name a setting, the caller's
/// value still wins. Without such a switch, `ours` go in a new switch, before
/// any `--`, after which Chrome reads no switches. Empty `ours` leave `flags`
/// unchanged.
pub(crate) fn add_blink_settings(mut flags: Vec<String>, ours: &[&str]) -> Vec<String> {
    if ours.is_empty() {
        return flags;
    }
    let switches_end = flags.iter().position(|f| f == "--").unwrap_or(flags.len());
    let mut last = None;
    for (i, flag) in flags[..switches_end].iter().enumerate() {
        if let Some(theirs) = blink_settings_value(flag) {
            last = Some((i, theirs.to_string()));
        }
    }
    let ours = ours.join(",");
    match last {
        Some((i, theirs)) if theirs.is_empty() => flags[i] = format!("--blink-settings={ours}"),
        Some((i, theirs)) => flags[i] = format!("--blink-settings={ours},{theirs}"),
        None => flags.insert(switches_end, format!("--blink-settings={ours}")),
    }
    flags
}

/// The switches that turn Chrome's base features on and off: the value of
/// each is a comma-separated list of features.
const FEATURE_SWITCHES: [&str; 2] = ["disable-features", "enable-features"];

/// Give Chrome the union of every occurrence of each of [`FEATURE_SWITCHES`]
/// in the argv `flags`.
///
/// Chrome reads only the last occurrence of such a switch (seen with Chrome
/// 157). So of the `--disable-features` of [`BrowserBuilder::build_flags`],
/// of the stealth profile and of the caller, only one would take effect.
/// (Chrome itself takes the union of every `--disable-blink-features` and
/// `--enable-blink-features`, so those need no merging.)
///
/// Returns `flags` with each such switch that occurs more than once (before
/// any `--`, after which Chrome reads no switches) merged into its first
/// occurrence: the features of every occurrence, in the order first seen,
/// each once. A switch that occurs once is left as it is.
pub(crate) fn merge_feature_switches(mut flags: Vec<String>) -> Vec<String> {
    let mut switches_end = flags.iter().position(|f| f == "--").unwrap_or(flags.len());
    for switch in FEATURE_SWITCHES {
        let mut occurrences = Vec::new();
        let mut features: Vec<String> = Vec::new();
        for (i, flag) in flags[..switches_end].iter().enumerate() {
            let Some((name, value)) = parse_switch(flag) else {
                continue;
            };
            if name != switch {
                continue;
            }
            occurrences.push(i);
            for feature in value.split(',') {
                if !feature.is_empty() && !features.iter().any(|seen| seen == feature) {
                    features.push(feature.to_string());
                }
            }
        }
        if occurrences.len() < 2 {
            continue;
        }
        flags[occurrences[0]] = format!("--{switch}={}", features.join(","));
        for &i in occurrences[1..].iter().rev() {
            flags.remove(i);
        }
        switches_end -= occurrences.len() - 1;
    }
    flags
}

/// Load (or first-time generate + persist) the fingerprint [`Seed`] bound to a
/// `user_data_dir`.
///
/// Stored as a single base-10 `u64` in `<dir>/.zd_persona_seed`. On reuse the
/// file is read and parsed; on first use a fresh [`Seed::random`] is
/// generated and persisted **atomically** (written to a uniquely-named temp
/// file in `dir`, `sync_all`'d, then linked into place only if `.zd_persona_seed`
/// does not already exist), giving a stable per-profile fingerprint across
/// runs. A reader therefore never observes a partially-written file: it is
/// either fully absent or fully valid.
///
/// # Concurrent first use
///
/// If two callers race to create the seed for the same `user_data_dir`
/// (e.g. two processes launching against a shared, freshly-provisioned
/// profile dir at once), the loser's atomic persist fails with
/// `AlreadyExists` — it re-reads the winner's now-authoritative file instead
/// of falling back to its own freshly generated seed. Both callers converge
/// on the SAME identity; neither silently mints its own.
///
/// # Errors
///
/// A `.zd_persona_seed` file that exists but fails to parse as a base-10
/// `u64` (corrupt, truncated, hand-edited to garbage) is a **hard error**
/// ([`ZendriverError::PersonaSeed`]) rather than a silent fresh-identity
/// rotation: for a credentialed persistent profile, the fingerprint quietly
/// changing out from under the caller is a worse failure mode than refusing
/// to launch. Any other filesystem failure (unwritable dir, disk full, …)
/// surfaces as [`ZendriverError::Io`].
fn persisted_seed(dir: &Path) -> Result<Seed, ZendriverError> {
    let path = dir.join(".zd_persona_seed");
    match std::fs::read_to_string(&path) {
        Ok(contents) => parse_seed_contents(&contents, &path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)?;
            write_seed_atomic(dir, &path)
        }
        Err(e) => Err(e.into()),
    }
}

/// Parse a `.zd_persona_seed` file's contents (a base-10 `u64`, optionally
/// with surrounding whitespace) into a [`Seed`]. Any other content is a
/// malformed seed — see [`persisted_seed`].
fn parse_seed_contents(contents: &str, path: &Path) -> Result<Seed, ZendriverError> {
    contents
        .trim()
        .parse::<u64>()
        .map(Seed::from_u64)
        .map_err(|_| ZendriverError::PersonaSeed {
            path: path.to_path_buf(),
            reason: format!("expected a base-10 u64, found {contents:?}"),
        })
}

/// Generate a fresh random [`Seed`] and persist it to `path` atomically —
/// the first-use half of [`persisted_seed`].
///
/// Writes the seed to a uniquely-named [`tempfile::NamedTempFile`] inside
/// `dir` (so the eventual persist is same-filesystem, hence atomic),
/// `sync_all`'s it to disk, then [`NamedTempFile::persist_noclobber`] moves
/// it to `path` only if nothing is there yet, followed by a best-effort
/// `fsync` of `dir` itself so the new directory entry survives an unclean
/// crash. If `path` was created by a concurrent racer in the meantime,
/// `persist_noclobber` fails with `AlreadyExists` and this re-reads `path` —
/// which by construction already holds the racer's fully-written seed —
/// instead of persisting the redundant one just generated.
fn write_seed_atomic(dir: &Path, path: &Path) -> Result<Seed, ZendriverError> {
    use std::io::Write as _;

    let seed = Seed::random();
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(seed.value().to_string().as_bytes())?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(path) {
        Ok(_file) => {
            // POSIX doesn't guarantee the rename `persist_noclobber` just
            // performed is durable until the *directory entry* itself is
            // fsynced, not just the file's contents (already `sync_all`'d
            // above) — so fsync `dir` too. Best-effort: if the directory
            // can't be opened or synced, ignore it. The seed's contents are
            // already durable; a missing directory entry after an unclean
            // crash just means `persisted_seed` regenerates a fresh seed on
            // next launch, which is a harmless (if mildly wasteful) outcome,
            // not data loss.
            if let Ok(dir_file) = std::fs::File::open(dir) {
                let _ = dir_file.sync_all();
            }
            Ok(seed)
        }
        Err(persist_err) if persist_err.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let contents = std::fs::read_to_string(path)?;
            parse_seed_contents(&contents, path)
        }
        Err(persist_err) => Err(persist_err.error.into()),
    }
}

/// Fluent builder for a [`Browser`] launch.
///
/// Start with [`Browser::builder`] (seeded with [`zendriver_stealth::StealthProfile::native`]),
/// chain configuration calls, terminate with [`BrowserBuilder::launch`].
///
/// # Examples
///
/// ```no_run
/// # async fn ex() -> zendriver::Result<()> {
/// let browser = zendriver::Browser::builder()
///     .headless(true)
///     .arg("--lang=en-US")
///     .launch().await?;
/// # browser.close().await?;
/// # Ok(()) }
/// ```
#[derive(Default, Clone)]
pub struct BrowserBuilder {
    pub(crate) headless: Option<bool>,
    pub(crate) gpu_backend: Option<GpuBackend>,
    pub(crate) executable: Option<PathBuf>,
    pub(crate) user_data_dir: Option<PathBuf>,
    pub(crate) downloads_dir: Option<PathBuf>,
    /// `--lang=<v>` UI locale override. See [`BrowserBuilder::lang`].
    pub(crate) lang: Option<String>,
    /// Static `--user-agent=<v>` launch override. See
    /// [`BrowserBuilder::user_agent`].
    pub(crate) user_agent: Option<String>,
    /// Sandbox toggle. `None`/`Some(true)` = sandbox on (no flag);
    /// `Some(false)` = emit `--no-sandbox`. See [`BrowserBuilder::sandbox`].
    pub(crate) sandbox: Option<bool>,
    /// Which browser [`Channel`] to discover when no explicit `executable` is
    /// set. Defaults to [`Channel::Auto`].
    pub(crate) channel: Channel,
    /// Unpacked-extension directory (or `.crx`) paths to side-load. See
    /// [`BrowserBuilder::add_extension`]. `.crx` entries are unzipped to a
    /// tempdir at launch; directory entries pass through unchanged.
    pub(crate) extensions: Vec<PathBuf>,
    /// Expert-mode toggle. When `true`, `build_flags` emits
    /// `--disable-web-security` + `--disable-site-isolation-trials`. See
    /// [`BrowserBuilder::expert`].
    pub(crate) expert: bool,
    /// When `true`, a [`ShadowRootObserver`] is added to the observer chain so
    /// every new target gets an `Element.prototype.attachShadow` override that
    /// forces `{mode: "open"}`. See
    /// [`BrowserBuilder::force_open_shadow_roots`]. **Detectable.**
    pub(crate) force_open_shadow_roots: bool,
    /// When `true`, `launch` runs an improved copy of Chrome. See
    /// [`BrowserBuilder::improve_chrome_binary`].
    pub(crate) improve_chrome_binary: bool,
    pub(crate) extra_args: Vec<String>,
    /// Changes to the environment that the Chrome process inherits, applied
    /// in call order: `(name, Some(value))` sets a variable, and
    /// `(name, None)` removes it. See [`BrowserBuilder::env`] and
    /// [`BrowserBuilder::env_remove`].
    pub(crate) env: Vec<(OsString, Option<OsString>)>,
    pub(crate) stealth: Option<StealthProfile>,
    /// Explicit input-timing profile, decoupled from [`Self::stealth`]. `None`
    /// (the default) falls back to the timing implied by [`Self::stealth`]
    /// ([`InputProfile::spoofed`] under `StealthProfile::spoofed`,
    /// [`InputProfile::native`] under `::native`/`::off`). See
    /// [`BrowserBuilder::input_profile`] and
    /// [`BrowserBuilder::resolved_input_profile`].
    pub(crate) input_profile: Option<InputProfile>,
    /// Base fingerprint [`Persona`] driving the spoofed-mode surface patches.
    /// `None` → [`Persona::default`], which pins nothing, is used. See
    /// [`BrowserBuilder::persona`] and [`BrowserBuilder::resolved_persona`].
    pub(crate) persona: Option<Persona>,
    /// Optional overlay merged on top of the base persona (field-wise, `Some`
    /// wins). See [`BrowserBuilder::persona_overlay`].
    pub(crate) persona_overlay: Option<Persona>,
    /// Per-surface render-strategy overrides, applied last over the resolved
    /// persona. See [`BrowserBuilder::surface`].
    pub(crate) surface_overrides: Vec<(Surface, Strategy)>,
    pub(crate) extra_observers: Vec<Arc<dyn TargetObserver>>,
    /// Chrome profile preferences (dotted key + JSON value), merged into the
    /// profile's `Default/Preferences` at launch. User entries override the
    /// default suppression set. See [`BrowserBuilder::preference`].
    pub(crate) preferences: Vec<(String, serde_json::Value)>,
    /// The URL of the last [`BrowserBuilder::proxy`] call, split into a
    /// userinfo-stripped server and optional credentials, or (when it didn't
    /// parse) why, with its userinfo redacted. A parsed proxy is emitted as
    /// `--proxy-server=` at launch and mirrored by `geo_auto`'s probe; a
    /// reason fails `launch` and `connect` (see [`Self::check_proxy`]).
    pub(crate) proxy: Option<Result<crate::proxy::ParsedProxy, String>>,
    /// Optional `(username, password)` to answer the proxy's auth
    /// challenges with (never a site's).
    /// Only honored when the `interception` feature is enabled; when present,
    /// the interception of every tab in the default context answers
    /// `Fetch.authRequired` with them. See cdpdriver/zendriver#208.
    #[cfg(feature = "interception")]
    pub(crate) proxy_auth: Option<(String, String)>,
    /// Custom or auto-derived exit-IP -> country resolver. Set via
    /// [`BrowserBuilder::geo_auto`] (wraps [`crate::IpApiResolver`], mirroring
    /// `self.proxy` including its credentials) or [`BrowserBuilder::geo_resolver`]
    /// (bring your own). Probed at most once, asynchronously, by
    /// `apply_geo_overlay` in `launch()` / `connect()`, which gives the
    /// result only to the parts that nothing else sets.
    #[cfg(feature = "geo")]
    pub(crate) geo_resolver: Option<Arc<dyn zendriver_stealth::geo::GeoResolver>>,
    /// Enable the bundled curated tracker/fingerprinter blocklist.
    #[cfg(feature = "tracker-blocking")]
    pub(crate) block_trackers: bool,
    /// Extra hostnames to block (inline), accumulated across calls.
    #[cfg(feature = "tracker-blocking")]
    pub(crate) tracker_blocklist_domains: Vec<String>,
    /// Local files (newline host lists) to block, accumulated across calls.
    #[cfg(feature = "tracker-blocking")]
    pub(crate) tracker_blocklist_files: Vec<std::path::PathBuf>,
    /// Remote URLs (newline host lists, fetched+cached at launch).
    #[cfg(feature = "tracker-blocking")]
    pub(crate) tracker_blocklist_urls: Vec<String>,
}

// Hand-rolled `Debug` because `Vec<Arc<dyn TargetObserver>>` doesn't derive
// (trait objects are intentionally not `Debug`-bounded). Renders the observers
// field as `<N observers>` so the rest of the builder stays inspectable.
impl std::fmt::Debug for BrowserBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("BrowserBuilder");
        s.field("headless", &self.headless)
            .field("gpu_backend", &self.gpu_backend)
            .field("executable", &self.executable)
            .field("user_data_dir", &self.user_data_dir)
            .field("downloads_dir", &self.downloads_dir)
            .field("lang", &self.lang)
            .field("user_agent", &self.user_agent)
            .field("sandbox", &self.sandbox)
            .field("channel", &self.channel)
            .field("extensions", &self.extensions)
            .field("expert", &self.expert)
            .field("force_open_shadow_roots", &self.force_open_shadow_roots)
            .field("improve_chrome_binary", &self.improve_chrome_binary)
            .field("extra_args", &self.extra_args)
            .field(
                "env",
                &self
                    .env
                    .iter()
                    .map(|(key, value)| match value {
                        Some(_) => format!("{}=<redacted>", key.to_string_lossy()),
                        None => format!("{} (removed)", key.to_string_lossy()),
                    })
                    .collect::<Vec<_>>(),
            )
            .field("stealth", &self.stealth)
            .field("input_profile", &self.input_profile)
            .field("persona", &self.persona)
            .field("persona_overlay", &self.persona_overlay)
            .field("surface_overrides", &self.surface_overrides)
            .field(
                "extra_observers",
                &format_args!("<{} observers>", self.extra_observers.len()),
            )
            .field("preferences", &self.preferences)
            .field(
                "proxy",
                &self.proxy.as_ref().map(|p| match p {
                    Ok(p) => format!(
                        "ParsedProxy {{ server: {:?}, credentials: {} }}",
                        p.server,
                        if p.credentials.is_some() {
                            "Some(<redacted>)"
                        } else {
                            "None"
                        }
                    ),
                    Err(reason) => format!("Invalid({reason:?})"),
                }),
            );
        #[cfg(feature = "interception")]
        s.field(
            "proxy_auth",
            &self
                .proxy_auth
                .as_ref()
                .map(|(u, _)| format!("Some({u:?}, <redacted>)"))
                .unwrap_or_else(|| "None".into()),
        );
        #[cfg(feature = "geo")]
        s.field(
            "geo_resolver",
            &if self.geo_resolver.is_some() {
                "Some(<dyn GeoResolver>)"
            } else {
                "None"
            },
        );
        #[cfg(feature = "tracker-blocking")]
        s.field("block_trackers", &self.block_trackers)
            .field("tracker_blocklist_domains", &self.tracker_blocklist_domains)
            .field("tracker_blocklist_files", &self.tracker_blocklist_files)
            .field("tracker_blocklist_urls", &self.tracker_blocklist_urls);
        s.finish()
    }
}

impl BrowserBuilder {
    /// Builder seeded with the default [`StealthProfile::native`] profile.
    ///
    /// Pass `.stealth(StealthProfile::off())` to opt out, or
    /// `.stealth(StealthProfile::spoofed())` to also present another device's
    /// values in the page (see [`StealthProfile::spoofed`] for its cost).
    /// Equivalent to [`Browser::builder`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::BrowserBuilder::new();
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self {
            stealth: Some(StealthProfile::native()),
            ..Self::default()
        }
    }

    /// Toggle headless mode (default: `true`).
    ///
    /// When `on`, Chrome runs with `--headless=new`, and with `--disable-gpu`
    /// unless the GPU backend is [`GpuBackend::Native`]. On Linux, where
    /// headless Chrome has no input devices and its pages would see no
    /// pointer, Chrome also gets the Blink settings of a mouse (see
    /// [`StealthProfile::pointer_blink_settings`]), with the `native` or
    /// `spoofed` stealth profile (`native` is the default). With either of
    /// them, Chrome also gets a screen (`--screen-info`), and windows that
    /// fill its work area (see [`StealthProfile::native`]).
    /// Pass `false` to launch a visible window (useful for local debugging).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder().headless(false);
    /// ```
    #[must_use]
    pub fn headless(mut self, on: bool) -> Self {
        self.headless = Some(on);
        self
    }

    /// Select the GPU backend Chrome renders WebGL / WebGPU with
    /// (default: [`GpuBackend::Disabled`], today's behavior).
    ///
    /// [`GpuBackend::Native`] drops `--disable-gpu` **and** names the
    /// platform's ANGLE backend together — doing only the former hangs
    /// headless Chrome. When a stealth profile also carries a backend, the
    /// value set here wins; if this builder never calls `.gpu_backend`, a
    /// backend set via
    /// [`StealthProfile::gpu_backend`](zendriver_stealth::StealthProfile::gpu_backend)
    /// on the attached profile is honoured instead.
    ///
    /// A [`GpuBackend::Native`] launch is verified before it returns: Chrome
    /// is asked what GPU pipeline it initialized, and a host without
    /// hardware-accelerated WebGL fails with
    /// [`BrowserError::GpuBackendUnavailable`] instead of yielding a browser
    /// whose `canvas.getContext('webgl')` returns `null`. See
    /// [`GpuBackend::Native`] for the measurement behind that check.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use zendriver::GpuBackend;
    /// let builder = zendriver::Browser::builder().gpu_backend(GpuBackend::Native);
    /// ```
    #[must_use]
    pub fn gpu_backend(mut self, backend: GpuBackend) -> Self {
        self.gpu_backend = Some(backend);
        self
    }

    /// Backend in force for this launch: the builder's own value when set,
    /// otherwise whatever the attached stealth profile carries.
    ///
    /// `--disable-gpu` suppression and ANGLE-backend emission must both read
    /// this, never `self.gpu_backend` directly — a backend set only on the
    /// profile would otherwise produce `--disable-gpu` alongside an explicit
    /// backend, which is the combination that hangs headless Chrome.
    pub(crate) fn effective_gpu_backend(&self) -> GpuBackend {
        self.gpu_backend
            .or_else(|| {
                self.stealth
                    .as_ref()
                    .map(StealthProfile::selected_gpu_backend)
            })
            .unwrap_or_default()
    }

    /// Override the Chrome executable path.
    ///
    /// When unset, [`find_chrome_executable`] discovers one at launch time.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder()
    ///     .executable("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
    /// ```
    #[must_use]
    pub fn executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    /// Launch an improved copy of Chrome instead of Chrome itself (default:
    /// `false`): a copy whose executable zendriver patched, to fix what no
    /// flag or DevTools command can.
    ///
    /// The one improvement so far: in a headless launch, Chrome's own user
    /// agent says `Chrome/`, not `HeadlessChrome/`. zendriver's user-agent
    /// override reaches pages, their iframes and their dedicated workers;
    /// but shared and service workers read Chrome's own user agent, in
    /// `navigator.userAgent` and in the `User-Agent` header of their
    /// requests. (Chrome's `--user-agent` switch would also replace it, but
    /// leaves those workers without the high-entropy client hints:
    /// `getHighEntropyValues()` then reports no `architecture`,
    /// `fullVersionList`, and so on.)
    ///
    /// The copy is made at the first launch of each Chrome build, in
    /// `$XDG_CACHE_HOME/zendriver/improved-chrome` (else
    /// `~/.cache/zendriver/improved-chrome`), and reused after; making it
    /// deletes the copy of an older build at the same path. It mirrors
    /// Chrome's installation: the executable is copied (as a reflink where
    /// the filesystem has them, such as btrfs and XFS, which takes no
    /// space), a wrapper script that launching Chrome runs first (Chrome's
    /// own `google-chrome`, and NixOS's wrapper of it) is copied to run the
    /// copy, and every other file is a symlink to the original.
    ///
    /// Only Linux's x86-64 Chrome can be improved so far.
    ///
    /// [`launch`](Self::launch) returns
    /// [`BrowserError::ImproveChromeBinary`] when zendriver can't improve
    /// the Chrome to launch, e.g. on macOS or Windows, or when it doesn't
    /// find the place of a patch in a Chrome build exactly once.
    /// [`connect`](Self::connect) starts no Chrome, so it ignores this.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder().improve_chrome_binary(true);
    /// ```
    #[must_use]
    pub fn improve_chrome_binary(mut self, on: bool) -> Self {
        self.improve_chrome_binary = on;
        self
    }

    /// Override the `--user-data-dir` for the launched Chrome instance.
    ///
    /// When unset, a fresh tempdir is created and cleaned up on
    /// [`Browser::close`] / drop.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder()
    ///     .user_data_dir("/tmp/zendriver-profile");
    /// ```
    #[must_use]
    pub fn user_data_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.user_data_dir = Some(path.into());
        self
    }

    /// Answer the proxy's auth challenges with `(username, password)`.
    ///
    /// Each tab in the default browser context — the main tab before
    /// `launch()` (or `connect()`) returns, and each later tab before its
    /// page runs — sends `Fetch.enable { handleAuthRequests: true }`, and
    /// answers a proxy's `Fetch.authRequired` with `Fetch.continueWithAuth`
    /// carrying these credentials, once for each combination of request,
    /// proxy and auth scheme (if the proxy rejects them within a minute,
    /// the request fails). A site's own challenge (HTTP 401) never gets
    /// them. Combine with `.arg("--proxy-server=...")` to drive Chrome
    /// through an authenticated upstream proxy without the extension-based
    /// workarounds the upstream Python project requires.
    ///
    /// Scope: every tab in the default context, including those opened
    /// later via [`Browser::new_tab`] or by the page. A tab in an isolated
    /// [`BrowserContext`](crate::BrowserContext) gets that context's own
    /// credentials ([`crate::BrowserContextBuilder::proxy_auth`]) instead, if
    /// it has any.
    ///
    /// See cdpdriver/zendriver#208.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder()
    ///     .arg("--proxy-server=http://my-proxy.example:3128")
    ///     .proxy_auth("user", "pass")
    ///     .launch().await?;
    /// # browser.close().await?;
    /// # Ok(()) }
    /// ```
    #[cfg(feature = "interception")]
    #[must_use]
    pub fn proxy_auth(mut self, user: impl Into<String>, pass: impl Into<String>) -> Self {
        self.proxy_auth = Some((user.into(), pass.into()));
        self
    }

    /// Route the browser through `proxy` (`scheme://[user:pass@]host:port`).
    /// Emits `--proxy-server=<scheme://host:port>` (Chrome ignores userinfo
    /// there) and, with the `interception` feature, auto-wires the URL's
    /// credentials as [`proxy_auth`](Self::proxy_auth) unless that was set
    /// otherwise. The structured form lets `geo_auto()` probe the exit IP
    /// through the same proxy.
    ///
    /// [`connect`](Self::connect) starts no Chrome, so there the proxy routes
    /// nothing: only its credentials apply.
    ///
    /// A later `proxy` call replaces the URL, and the credentials that the
    /// earlier URL wired in.
    ///
    /// # Errors
    /// None here, so that the builder stays chainable. But when the URL
    /// doesn't parse, [`launch`](Self::launch) and [`connect`](Self::connect)
    /// fail with [`ZendriverError::Navigation`], before they start or touch a
    /// browser, rather than run without the proxy.
    #[must_use]
    pub fn proxy(mut self, proxy: impl Into<String>) -> Self {
        let raw = proxy.into();
        match crate::proxy::split_proxy_url(&raw) {
            Ok(parsed) => {
                // Auto-wiring `proxy_auth` from the URL's userinfo only makes
                // sense when that field exists at all, which requires the
                // `interception` feature (it drives the `Fetch.authRequired`
                // auto-reply actor at launch). Credentials that an earlier
                // URL wired in belong to that proxy, so they're replaced (or
                // dropped, when this URL carries none); `proxy_auth`'s own
                // stay, unless they equal the earlier URL's.
                #[cfg(feature = "interception")]
                {
                    let wired_earlier = self
                        .proxy
                        .as_ref()
                        .and_then(|p| p.as_ref().ok())
                        .and_then(|p| p.credentials.clone());
                    if self.proxy_auth.is_none() || self.proxy_auth == wired_earlier {
                        self.proxy_auth = parsed.credentials.clone();
                    }
                }
                self.proxy = Some(Ok(parsed));
            }
            Err(reason) => self.proxy = Some(Err(reason)),
        }
        self
    }

    /// Fail when the URL of the last [`Self::proxy`] call didn't parse, so
    /// that a launched browser doesn't run without the proxy that the caller
    /// asked for.
    ///
    /// # Errors
    /// [`ZendriverError::Navigation`] with why the URL didn't parse (which
    /// doesn't quote the URL).
    fn check_proxy(&self) -> Result<(), ZendriverError> {
        if let Some(Err(reason)) = &self.proxy {
            return Err(ZendriverError::Navigation(reason.clone()));
        }
        Ok(())
    }

    /// Enable the bundled curated tracker/fingerprinter blocklist for this
    /// browser. Blocks third-party passive fingerprinters and cross-site
    /// trackers (host-only, suffix-on-dot) by failing their requests with
    /// `net::ERR_BLOCKED_BY_CLIENT` — the same error a real adblocker raises.
    ///
    /// Opt-in (off by default — least-opinionated). Combine with
    /// [`tracker_blocklist_add`](Self::tracker_blocklist_add) /
    /// [`tracker_blocklist_file`](Self::tracker_blocklist_file) /
    /// [`tracker_blocklist_url`](Self::tracker_blocklist_url) for custom hosts.
    #[cfg(feature = "tracker-blocking")]
    #[must_use]
    pub fn block_trackers(mut self, enable: bool) -> Self {
        self.block_trackers = enable;
        self
    }

    /// Add inline hostnames to the tracker blocklist. Supplying any custom
    /// source implicitly enables blocking (you do not also need
    /// [`block_trackers(true)`](Self::block_trackers) unless you also want the
    /// bundled list). Repeatable.
    #[cfg(feature = "tracker-blocking")]
    #[must_use]
    pub fn tracker_blocklist_add(mut self, domains: impl IntoIterator<Item = String>) -> Self {
        self.tracker_blocklist_domains.extend(domains);
        self
    }

    /// Add a local file (newline-delimited host list; `#` comments and
    /// hosts-file `0.0.0.0 host` lines tolerated) to the tracker blocklist.
    /// Implicitly enables blocking. Read at launch. Repeatable.
    #[cfg(feature = "tracker-blocking")]
    #[must_use]
    pub fn tracker_blocklist_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.tracker_blocklist_files.push(path.into());
        self
    }

    /// Add a remote URL (newline-delimited host list) to the tracker
    /// blocklist. Fetched once at launch and cached on disk
    /// (download-on-first-use). Implicitly enables blocking. Repeatable.
    ///
    /// Use this to point at an external list (uBlock, Peter Lowe's, …) under
    /// your own acceptance of that list's license — the bundle ships only our
    /// own clean list.
    ///
    /// The fetch is bounded and the bounds are not configurable: 5s to
    /// connect, 20s for the whole request, and 32 MiB of body. A source that
    /// exceeds any of them fails [`Self::launch`] rather than stalling or
    /// buffering it — so if the mirror you want is slow or enormous, seed the
    /// cache yourself or use [`Self::tracker_blocklist_file`] instead.
    ///
    /// The body is decoded as UTF-8 **lossily**: a byte sequence that is not
    /// valid UTF-8 becomes `U+FFFD` rather than failing the launch. The three
    /// bounds above are about resources this process must spend, and each of
    /// them is a real reason to give up; a stray encoding byte is not. Host
    /// lines are ASCII, so in practice the bad bytes sit in a comment or
    /// licence header — a latin-1 `©`, a Windows-1252 apostrophe — that the
    /// parser discards either way. Failing instead would cost more than it
    /// buys, because this download happens inside [`Self::launch`] and nothing
    /// is cached when it fails: every later launch would re-fetch and fail
    /// identically, over a file the user does not control and whose offending
    /// bytes never reach the matcher. If you need the bytes to be exactly what
    /// the mirror served, fetch the list yourself and pass it via
    /// [`Self::tracker_blocklist_file`].
    #[cfg(feature = "tracker-blocking")]
    #[must_use]
    pub fn tracker_blocklist_url(mut self, url: impl Into<String>) -> Self {
        self.tracker_blocklist_urls.push(url.into());
        self
    }

    /// Direct file downloads to `path` instead of the OS default Downloads
    /// folder.
    ///
    /// When set, `launch` sends `Browser.setDownloadBehavior {behavior:"allow",
    /// downloadPath}` for Chrome's default browser context after Chrome is
    /// ready, so every tab in that context — including new tabs opened later
    /// — saves files into `path`, under their suggested names. Chrome keeps
    /// the setting per browser context, so the tabs of a
    /// [`crate::BrowserContext`] don't use it (see
    /// [`Tab::set_download_path`]). The directory is **not** created for you;
    /// ensure it exists before launching.
    ///
    /// See <https://github.com/cdpdriver/zendriver/issues/88>.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder()
    ///     .downloads_dir("/tmp/zendriver-downloads")
    ///     .launch().await?;
    /// # browser.close().await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn downloads_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.downloads_dir = Some(path.into());
        self
    }

    /// Set Chrome's UI locale via `--lang=<v>` (e.g. `"en-US"`, `"de-DE"`).
    ///
    /// Influences the browser-chrome language and the default
    /// `Accept-Language` header, which only workers send under a stealth
    /// profile other than `off`: pages get the stealth language list
    /// (`en-US,en` unless a persona or the profile configures one). For
    /// full stealth-coherent locale spoofing, prefer configuring it through
    /// the [`StealthProfile`] or a persona instead.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder().lang("en-US");
    /// ```
    #[must_use]
    pub fn lang(mut self, lang: impl Into<String>) -> Self {
        self.lang = Some(lang.into());
        self
    }

    /// Set a static `--user-agent=<v>` for the launched Chrome process.
    ///
    /// This is the **launch-time** User-Agent override. Two other UA paths
    /// exist and are usually a better fit:
    /// - [`Tab::set_user_agent`] — a runtime per-tab override (also sets
    ///   `Accept-Language` + UA-CH client hints) applied after launch.
    /// - the stealth-profile UA — a fingerprint-coherent UA (with matching
    ///   UA-CH metadata) set via the [`StealthProfile`]; preferred when
    ///   stealth is on, since a bare `--user-agent` flag leaves the
    ///   JS-visible UA-CH hints inconsistent with the header.
    ///
    /// Use this flag only when you need the UA fixed at process start for
    /// every tab and don't need UA-CH coherence.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder()
    ///     .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36");
    /// ```
    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = Some(ua.into());
        self
    }

    /// Toggle Chrome's setuid/namespace sandbox (default: **on**).
    ///
    /// Passing `false` appends `--no-sandbox`. Leaving it unset (or `true`)
    /// keeps the sandbox enabled and emits no flag.
    ///
    /// Independent of the CI auto-disable: when the `CI` env var is set,
    /// `launch` still auto-adds `--no-sandbox` + `--disable-dev-shm-usage`
    /// (the GitHub-Actions / Docker containers run as root, where the
    /// user-namespace sandbox refuses to start). Calling `sandbox(false)`
    /// just opts in explicitly outside CI.
    ///
    /// Disabling the sandbox weakens Chrome's process isolation — only do so
    /// in trusted, throwaway environments (containers, ephemeral VMs).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder().sandbox(false);
    /// ```
    #[must_use]
    pub fn sandbox(mut self, on: bool) -> Self {
        self.sandbox = Some(on);
        self
    }

    /// Pick which browser [`Channel`] to discover at launch (default:
    /// [`Channel::Auto`]).
    ///
    /// Selects the per-OS candidate-path table used to locate the browser
    /// binary — e.g. [`Channel::Brave`] / [`Channel::Edge`] resolve their
    /// real install locations. [`BrowserBuilder::executable`] still overrides
    /// channel discovery entirely; when an explicit executable is set the
    /// channel is ignored.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use zendriver::Channel;
    /// let builder = zendriver::Browser::builder().channel(Channel::Brave);
    /// ```
    #[must_use]
    pub fn channel(mut self, channel: Channel) -> Self {
        self.channel = channel;
        self
    }

    /// Side-load a single unpacked extension directory (or a `.crx` file).
    ///
    /// Extensions accumulate; call this once per extension or use
    /// [`BrowserBuilder::extensions`] for a batch. At launch the resolved
    /// directories are passed via `--load-extension=<dir1,dir2,…>`, paired with
    /// `--disable-extensions-except=<dir1,dir2,…>` and
    /// `--enable-unsafe-extension-debugging`. zendriver also forces the
    /// `DisableLoadExtensionCommandLineSwitch` feature off regardless of the
    /// active [`StealthProfile`] — Chrome 136+ otherwise ignores
    /// `--load-extension` entirely (see the type-level note on this builder).
    ///
    /// A `.crx` path is unzipped into a temporary directory that lives for the
    /// [`Browser`]'s lifetime; directory paths are used as-is. Mixing the two
    /// is fine.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder()
    ///     .add_extension("/path/to/unpacked-ext")
    ///     .add_extension("/path/to/packed.crx");
    /// ```
    #[must_use]
    pub fn add_extension(mut self, path: impl Into<PathBuf>) -> Self {
        self.extensions.push(path.into());
        self
    }

    /// Side-load several extensions at once.
    ///
    /// Equivalent to calling [`BrowserBuilder::add_extension`] for each entry;
    /// see it for the flag set and `.crx` handling.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use std::path::PathBuf;
    /// let builder = zendriver::Browser::builder().extensions([
    ///     PathBuf::from("/ext/one"),
    ///     PathBuf::from("/ext/two"),
    /// ]);
    /// ```
    #[must_use]
    pub fn extensions(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.extensions.extend(paths);
        self
    }

    /// Relax Chrome's web-security + site-isolation guards (default: **off**).
    ///
    /// When `on`, `build_flags` appends `--disable-web-security` (drops the
    /// same-origin policy for cross-origin `fetch` / DOM access) and
    /// `--disable-site-isolation-trials` (so cross-origin frames stay
    /// in-process and are reachable from the parent). Mirrors nodriver's
    /// `start(expert=True)` / zendriver-py's expert launch.
    ///
    /// This is **flags only** — it does not touch the JS environment. For the
    /// closed-shadow-root walk that nodriver's expert mode also enables, opt in
    /// separately via [`BrowserBuilder::force_open_shadow_roots`].
    ///
    /// Disabling web security weakens the browser's origin isolation; use only
    /// in trusted, throwaway automation contexts.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder().expert(true);
    /// ```
    #[must_use]
    pub fn expert(mut self, on: bool) -> Self {
        self.expert = on;
        self
    }

    /// Force every `Element.prototype.attachShadow` call to open mode so closed
    /// shadow roots become walkable (default: **off**).
    ///
    /// When `on`, a small built-in [`TargetObserver`] injects a
    /// `Page.addScriptToEvaluateOnNewDocument` patch into every new target that
    /// rewrites the `attachShadow` init dict to `{ mode: "open" }` (other init
    /// keys are preserved). The patched element's `shadowRoot` is then
    /// reachable from automation even when the page requested a closed root.
    /// This runs independently of the [`StealthProfile`] — it works with
    /// stealth off and does **not** become part of the spoofed fingerprint
    /// bundle.
    ///
    /// # Detectability
    ///
    /// **This patch is detectable.** A page can notice that `attachShadow`
    /// always yields an open root (e.g. by calling it with `{ mode: "closed" }`
    /// and observing a non-null `.shadowRoot`), so anti-bot scripts can use it
    /// as a signal. Enable it only when you genuinely need to traverse closed
    /// shadow roots (some challenge widgets), and prefer leaving it off for
    /// stealth-sensitive workloads.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder().force_open_shadow_roots(true);
    /// ```
    #[must_use]
    pub fn force_open_shadow_roots(mut self, on: bool) -> Self {
        self.force_open_shadow_roots = on;
        self
    }

    /// Append a single command-line flag to the Chrome launch argv.
    ///
    /// Flags accumulate; later calls do NOT replace earlier ones.
    ///
    /// For a headless launch on Linux, zendriver also gives Chrome Blink
    /// settings (see [`headless`](Self::headless)). Chrome reads only the last of several
    /// `--blink-settings` switches, so zendriver puts its settings in front
    /// of the settings of the last one that you pass (here, or with a stealth
    /// profile's `arg`, whose flags come after these). Where that switch and
    /// zendriver name the same setting, your value wins.
    ///
    /// Chrome also reads only the last of several `--disable-features`
    /// switches, and only the last of several `--enable-features`. zendriver
    /// passes a `--disable-features` of its own, and so does each stealth
    /// profile but `off`. So the launch merges every `--disable-features`
    /// into one switch, and every `--enable-features` into another: the
    /// features that you list are added to the others. (You can't take one
    /// of the others off the list this way.)
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder()
    ///     .arg("--proxy-server=http://localhost:8080")
    ///     .arg("--lang=en-US");
    /// ```
    #[must_use]
    pub fn arg(mut self, flag: impl Into<String>) -> Self {
        self.extra_args.push(flag.into());
        self
    }

    /// Append multiple command-line flags to the Chrome launch argv.
    ///
    /// Equivalent to calling [`BrowserBuilder::arg`] for each entry.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder().args([
    ///     "--lang=en-US".to_string(),
    ///     "--window-size=1280,800".to_string(),
    /// ]);
    /// ```
    #[must_use]
    pub fn args(mut self, flags: impl IntoIterator<Item = String>) -> Self {
        self.extra_args.extend(flags);
        self
    }

    /// Set the environment variable `key` to `value` for the Chrome process
    /// that [`BrowserBuilder::launch`] starts, and so for its child
    /// processes.
    ///
    /// Chrome still inherits the rest of this process's environment, and
    /// this process's own environment is not changed. If several calls of
    /// this and [`BrowserBuilder::env_remove`] name the same `key`, the last
    /// call wins. [`BrowserBuilder::connect`] ignores this, because it
    /// starts no process. The `chrome --version` that the stealth profile
    /// may run first (to learn Chrome's version) gets these variables too.
    ///
    /// On Unix, [`BrowserBuilder::launch`] sets one variable of its own:
    /// `TZ`, to the timezone that stealth presents (a persona's `timezone`,
    /// including one from `geo_auto` / `geo_locale`, else the stealth
    /// profile's, e.g. from [`StealthProfile::timezone`]). It does so when
    /// there is such a timezone, the stealth profile isn't `off`, and the
    /// timezone is a tz database name such as `America/Los_Angeles`, or
    /// `UTC`. Every Chrome process then starts in that timezone, so a target
    /// keeps it even where the `Emulation.setTimezoneOverride` of stealth
    /// doesn't reach, or stops applying (Chrome drops it from all of a
    /// site's iframes in a tab when the session of the first of them ends).
    /// A call of this or of [`BrowserBuilder::env_remove`] that names `TZ`
    /// wins over that. Windows' Chrome doesn't read `TZ`, so there the
    /// override is all there is.
    ///
    /// Use it for what Chrome (or the loader that starts it) takes only from
    /// its environment, such as the Wayland compositor's socket
    /// (`WAYLAND_DISPLAY`) or the directories of shared libraries
    /// (`LD_LIBRARY_PATH`).
    ///
    /// # Panics
    ///
    /// If `key` is empty or contains `=` or NUL, or if `value` contains NUL:
    /// the cases in which [`std::env::set_var`] panics.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// // Headed Chrome on the Wayland compositor that listens on this socket.
    /// let builder = zendriver::Browser::builder()
    ///     .headless(false)
    ///     .arg("--ozone-platform=wayland")
    ///     .env("WAYLAND_DISPLAY", "/tmp/my-sway/wayland-1");
    /// ```
    #[must_use]
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        let key = key.as_ref();
        let value = value.as_ref();
        Self::assert_env_name("env", key);
        // Unlike the name, the value may be a secret, so it isn't shown.
        assert!(
            !value.as_encoded_bytes().contains(&0),
            "BrowserBuilder::env: the value of {key:?} contains NUL"
        );
        self.env.push((key.to_owned(), Some(value.to_owned())));
        self
    }

    /// Keep the environment variable `key` out of the environment of the
    /// Chrome process that [`BrowserBuilder::launch`] starts (and so out of
    /// its child processes' environments), even if this process has `key`.
    ///
    /// This process's own environment is not changed. This call undoes an
    /// earlier [`BrowserBuilder::env`] of the same `key`, and a later
    /// [`BrowserBuilder::env`] of the same `key` undoes this call. Like
    /// [`BrowserBuilder::env`], it applies to the stealth profile's
    /// `chrome --version` too, and [`BrowserBuilder::connect`] ignores it.
    ///
    /// Use it to keep an inherited variable away from Chrome, such as a
    /// secret, `LD_PRELOAD`, or a `WAYLAND_SOCKET` (which libwayland uses
    /// instead of `WAYLAND_DISPLAY`).
    ///
    /// # Panics
    ///
    /// If `key` is empty or contains `=` or NUL.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder()
    ///     .env("WAYLAND_DISPLAY", "/tmp/my-sway/wayland-1")
    ///     .env_remove("WAYLAND_SOCKET");
    /// ```
    #[must_use]
    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        let key = key.as_ref();
        Self::assert_env_name("env_remove", key);
        self.env.push((key.to_owned(), None));
        self
    }

    /// Panic unless `key` can be the name of an environment variable: it
    /// must be non-empty and contain neither `=` nor NUL. `method` is the
    /// name of the calling method, for the message.
    fn assert_env_name(method: &str, key: &OsStr) {
        let bytes = key.as_encoded_bytes();
        assert!(
            !bytes.is_empty() && !bytes.contains(&b'=') && !bytes.contains(&0),
            "BrowserBuilder::{method}: the name of an environment variable must be \
             non-empty and contain neither '=' nor NUL, but got {key:?}"
        );
    }

    /// Set a Chrome profile preference, e.g.
    /// `.preference("profile.password_manager_enabled", serde_json::json!(false))`.
    ///
    /// Merged into `<user_data_dir>/Default/Preferences` at launch (dotted keys
    /// expand to nested objects). User preferences override the default
    /// popup-suppression set. For a *user-supplied* `user_data_dir`, ONLY your
    /// explicit preferences are written (the defaults are not, to avoid mutating
    /// a real profile); for a port-created temp profile, defaults + yours are
    /// written.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder()
    ///     .preference("profile.password_manager_enabled", serde_json::json!(false))
    ///     .launch()
    ///     .await?;
    /// # let _ = browser;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn preference(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.preferences.push((key.into(), value));
        self
    }

    /// Override the default [`StealthProfile::native`] profile.
    ///
    /// Pass [`StealthProfile::off`](zendriver_stealth::StealthProfile::off) to
    /// disable stealth entirely or
    /// [`StealthProfile::spoofed`](zendriver_stealth::StealthProfile::spoofed)
    /// to also present another device's values in the page, at the cost its
    /// docs describe.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use zendriver::stealth::StealthProfile;
    /// let builder = zendriver::Browser::builder().stealth(StealthProfile::spoofed());
    /// ```
    #[must_use]
    pub fn stealth(mut self, profile: StealthProfile) -> Self {
        self.stealth = Some(profile);
        self
    }

    /// Explicitly select the [`InputProfile`] used for synthesized
    /// keyboard/mouse timing, **independent** of [`BrowserBuilder::stealth`].
    ///
    /// Opt-in only — the default (no call) still follows the active stealth
    /// selection, exactly as before this method existed (see
    /// [`BrowserBuilder::resolved_input_profile`] for the precise mapping).
    /// Pass [`InputProfile::coherent`] for human-paced typing and jittery
    /// mouse motion pinned independently of the stealth setting — e.g. to
    /// keep humanized timing while stealth is off, or to force deterministic
    /// zero-delay timing while stealth is on.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use zendriver::stealth::InputProfile;
    /// let builder = zendriver::Browser::builder().input_profile(InputProfile::coherent());
    /// ```
    #[must_use]
    pub fn input_profile(mut self, profile: InputProfile) -> Self {
        self.input_profile = Some(profile);
        self
    }

    /// Set the base fingerprint [`Persona`]: it drives the spoofed-mode
    /// surface patches (canvas/WebGL/WebGPU/audio/fonts/clientRects/hardware),
    /// the spoofed-mode CPU count and memory size, and the OS the page claims
    /// under `spoofed` (see the persona's `platform`); and, for every stealth
    /// profile except `off`, the emulation overrides — `timezone`, `locale` /
    /// `languages` and `geolocation` — and the screen (see
    /// [`StealthProfile::screen`]). Each value that it sets wins over the
    /// stealth profile's pin of it.
    ///
    /// When unset, [`Persona::default`], which pins nothing, is used, so the
    /// stealth profile's pins and the host's own values apply. Combine with
    /// [`BrowserBuilder::persona_overlay`] for field-wise tweaks and
    /// [`BrowserBuilder::surface`] for per-surface render-strategy overrides;
    /// [`BrowserBuilder::resolved_persona`] returns the effective result.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use zendriver::Persona;
    /// let builder = zendriver::Browser::builder()
    ///     .persona(Persona::builder().device_memory_gb(16).build());
    /// ```
    #[must_use]
    pub fn persona(mut self, persona: Persona) -> Self {
        self.persona = Some(persona);
        self
    }

    /// Overlay a partial [`Persona`] on top of the base persona. Every `Some`
    /// field in the overlay wins; `None` inherits from the base.
    ///
    /// Handy for layering a small JSON tweak (e.g. just a timezone) over a
    /// default or a pool-sampled base persona.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let builder = zendriver::Browser::builder()
    ///     .persona_overlay(r#"{"timezone":"UTC"}"#.parse().unwrap());
    /// ```
    #[must_use]
    pub fn persona_overlay(mut self, overlay: Persona) -> Self {
        self.persona_overlay = Some(overlay);
        self
    }

    /// Set a coherent `locale` + `languages` derived from a country code
    /// (ISO 3166-1 alpha-2, e.g. `"US"`, `"de"`). Layered as a persona overlay,
    /// so it composes with `.persona(..)` and is overridden by an explicit
    /// `.persona_overlay(..)` locale. An invalid/unknown country is ignored
    /// (logged) — never locks a value.
    #[cfg(feature = "geo")]
    #[must_use]
    pub fn geo_locale(mut self, country: impl TryInto<zendriver_stealth::geo::Country>) -> Self {
        match country.try_into() {
            Ok(c) => {
                let derived = zendriver_stealth::geo::persona(c);
                self.persona_overlay = Some(match self.persona_overlay.take() {
                    // `Persona::overlay(self, over)` — `over`'s `Some` fields
                    // win. `existing` must be the ARG so its explicit fields
                    // (e.g. a pinned `.timezone`) survive; `derived` only
                    // fills gaps `existing` left `None` (locale/languages/
                    // timezone the caller didn't pin).
                    Some(existing) => derived.overlay(existing),
                    None => derived,
                });
            }
            Err(_) => tracing::warn!("geo_locale: invalid country code; ignoring"),
        }
        self
    }

    /// Auto-derive locale/languages/timezone from the exit IP via a proxied
    /// probe to `ip-api.com`. Opt-in; [`launch`](Self::launch) and
    /// [`connect`](Self::connect) make at most ONE outbound request, and only
    /// when this is set. They make none when an earlier `launch` or `connect`
    /// with `geo_auto()` in this process, with the same proxy and proxy
    /// credentials (or with no proxy), succeeded in its probe less than a
    /// minute ago or is still probing; they then use that probe's result,
    /// which can be a failure if the probe was still running. See
    /// [`crate::IpApiResolver::cache_ttl`] to change that minute.
    ///
    /// The result has two parts, each filled only if nothing else sets it:
    ///
    /// - the language (`locale` + `languages`), unless a `locale` or a
    ///   non-empty `languages` list is set;
    /// - the `timezone`, unless a `timezone` is set.
    ///
    /// "Set" means by `persona`, `persona_overlay`, `geo_locale`, or a pin
    /// of the [`StealthProfile`]. So a persona with only a `locale` keeps
    /// that locale and gets the exit IP's timezone, and a persona with only
    /// a `timezone` keeps that timezone and gets the exit IP's language.
    /// When both parts are set, no request is made.
    ///
    /// Mirrors the proxy set via [`Self::proxy`], including its credentials
    /// — the probe authenticates the same way the browser itself will.
    /// Unlike `geo_locale` (which only has a country to go on), the resolved
    /// timezone is the EXACT IANA zone ip-api reports for the exit IP, not
    /// the country-representative zone — multi-timezone countries (US, RU,
    /// CA, AU, BR, ...) get the visitor's real local zone.
    #[cfg(feature = "geo")]
    #[must_use]
    pub fn geo_auto(mut self) -> Self {
        let parsed = self.proxy.as_ref().and_then(|p| p.as_ref().ok());
        let server = parsed.map(|p| p.server.clone());
        let auth = parsed.and_then(|p| p.credentials.clone());
        self.geo_resolver = Some(Arc::new(
            crate::IpApiResolver::new().with_proxy(server, auth),
        ));
        self
    }

    /// Supply a custom [`zendriver_stealth::geo::GeoResolver`] (your own
    /// service / offline DB) in place of the bundled `ip-api.com` probe. Its
    /// result fills the same parts as [`Self::geo_auto`]'s, under the same
    /// conditions.
    #[cfg(feature = "geo")]
    #[must_use]
    pub fn geo_resolver(
        mut self,
        resolver: impl zendriver_stealth::geo::GeoResolver + 'static,
    ) -> Self {
        self.geo_resolver = Some(Arc::new(resolver));
        self
    }

    /// Probe the geo resolver (if one is set) and put its result into
    /// `persona_overlay`, for the parts that nothing sets yet. The parts are
    /// the language (`locale` + `languages`) and the `timezone`; what can
    /// set one is the persona (`persona` with `persona_overlay` over it) and
    /// `fingerprint`, the stealth profile's, which carries the profile's
    /// pins. When both parts are set, the resolver isn't probed. For the
    /// timezone, the resolver's exact zone (e.g. `IpApiResolver` parsing
    /// ip-api's `timezone` field) is preferred to the country's
    /// representative zone.
    #[cfg(feature = "geo")]
    async fn apply_geo_overlay(&mut self, fingerprint: &Fingerprint) {
        let Some(resolver) = self.geo_resolver.clone() else {
            return;
        };
        let mut persona = self.persona.clone().unwrap_or_default();
        if let Some(overlay) = &self.persona_overlay {
            persona = persona.overlay(overlay.clone());
        }
        // An empty `languages` list counts as unset (see `Persona::languages`).
        let lists = [&persona.languages, &fingerprint.languages];
        let language_set = persona.locale.is_some()
            || fingerprint.locale.is_some()
            || lists
                .iter()
                .any(|list| list.as_ref().is_some_and(|l| !l.is_empty()));
        let timezone_set = persona.timezone.is_some() || fingerprint.timezone.is_some();
        if language_set && timezone_set {
            return;
        }
        // A failed probe is NOT "no geo data": the launch goes on with
        // Chrome's own language or timezone (whichever the probe was to
        // fill) behind whatever exit IP the proxy actually has, which is
        // exactly the incoherence `geo_auto` exists to prevent. This
        // records the consequence, since nothing downstream can. The
        // *reason* is earlier in the log only when the resolver is the
        // bundled [`crate::geo_resolver::IpApiResolver`], which logs every
        // failure of its probes, once per probe even when several launches
        // share the probe; a resolver supplied through
        // [`Self::geo_resolver`] need not log anything.
        //
        // Prefixed on the function, not on `geo_auto`: this runs for any
        // installed resolver, and naming a builder method the caller never
        // called is how a log line sends someone the wrong way at 2am.
        let Some(geo) = resolver.resolve().await else {
            tracing::warn!(
                "geo overlay: resolver returned no geo; the language and the timezone that \
                 nothing else sets stay Chrome's own, which may not match the exit IP"
            );
            return;
        };
        let derived = zendriver_stealth::geo::persona(geo.country);
        let overlay = self.persona_overlay.get_or_insert_with(Persona::default);
        if !language_set {
            overlay.locale = derived.locale;
            overlay.languages = derived.languages;
        }
        if !timezone_set {
            overlay.timezone = geo.timezone.or(derived.timezone);
        }
    }

    /// Override a single fingerprint [`Surface`]'s render [`Strategy`].
    ///
    /// Applied last, on top of the resolved persona + overlay. Repeatable —
    /// each call layers another surface override.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use zendriver::{Strategy, Surface};
    /// let builder = zendriver::Browser::builder()
    ///     .surface(Surface::Audio, Strategy::Native);
    /// ```
    #[must_use]
    pub fn surface(mut self, surface: Surface, strategy: Strategy) -> Self {
        self.surface_overrides.push((surface, strategy));
        self
    }

    /// Compute the effective [`Persona`] this builder will hand to the stealth
    /// observer.
    ///
    /// Resolution order: base persona ([`Persona::default`] when unset) →
    /// [`persona_overlay`](BrowserBuilder::persona_overlay) (field-wise merge) →
    /// each [`surface`](BrowserBuilder::surface) override → a seed persisted
    /// alongside [`user_data_dir`](BrowserBuilder::user_data_dir) when the
    /// resolved persona has no explicit seed.
    ///
    /// Callable before launch — it does not require a live browser.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::PersonaSeed`] when a `user_data_dir`-persisted
    /// seed file (`.zd_persona_seed`) exists but is corrupt/truncated (fails
    /// to parse as a base-10 `u64`) — a hard error rather than silently
    /// minting a fresh identity for what may be a credentialed profile.
    /// Returns [`ZendriverError::Io`] on other filesystem failures while
    /// reading or atomically persisting a fresh seed.
    pub fn resolved_persona(&self) -> Result<Persona, ZendriverError> {
        // Did the caller pin a seed explicitly (via `.persona` or
        // `.persona_overlay`)? An explicit seed must win over the
        // `user_data_dir`-persisted one below.
        let explicit_seed = self
            .persona
            .as_ref()
            .and_then(|p| p.seed)
            .or_else(|| self.persona_overlay.as_ref().and_then(|p| p.seed));

        let mut persona = self.persona.clone().unwrap_or_default();
        if let Some(overlay) = &self.persona_overlay {
            persona = persona.overlay(overlay.clone());
        }
        for (surface, strategy) in &self.surface_overrides {
            persona.apply_surface_override(*surface, *strategy);
        }

        // Seed persistence: when the caller did not pin a seed but a
        // `user_data_dir` is set, the seed is read from (or written to) a file
        // inside that dir so the same profile yields a stable fingerprint
        // across runs. Without a `user_data_dir`, the seed stays unset, and
        // the stealth bootstrap draws a random one (fresh identity per
        // launch).
        if explicit_seed.is_none()
            && let Some(dir) = &self.user_data_dir
        {
            persona.seed = Some(persisted_seed(dir)?);
        }

        Ok(persona)
    }

    /// Resolve the effective [`InputProfile`] this builder will use for
    /// synthesized keyboard/mouse timing on every tab.
    ///
    /// An explicit [`BrowserBuilder::input_profile`] always wins. When unset,
    /// this falls back to the timing implied by [`BrowserBuilder::stealth`]
    /// — exactly the mapping [`StealthProfile::input_profile`] has always
    /// produced ([`InputProfile::spoofed`] under `StealthProfile::spoofed`,
    /// [`InputProfile::native`] under `::native`/`::off`), so a
    /// stealth-spoofed browser stays humanized by default and a bare
    /// `Browser::builder()` (stealth `native` by default) stays
    /// zero-overhead. `.input_profile(..)` only matters when you want to
    /// *decouple* timing from the stealth selection — e.g. humanized input
    /// with stealth off, or deterministic zero-delay input with stealth on.
    ///
    /// [`StealthProfile::input_profile`]: zendriver_stealth::StealthProfile::input_profile
    ///
    /// Callable before launch — it does not require a live browser.
    #[must_use]
    pub fn resolved_input_profile(&self) -> InputProfile {
        self.input_profile.clone().unwrap_or_else(|| {
            self.stealth
                .as_ref()
                .map_or_else(InputProfile::native, StealthProfile::input_profile)
        })
    }

    /// Register an additional [`TargetObserver`].
    ///
    /// Observers fire on each new attached target of type `page` or
    /// `iframe` (`session.target_info.kind`), and are told of its end. An
    /// `iframe` target is an out-of-process iframe: one that Chrome runs in
    /// another renderer process than its page's, as it does a cross-site
    /// iframe. What an observer sets up on the page's session (an override,
    /// a script for new documents) mostly doesn't apply there, so set it up
    /// on the iframe's own session too. An observer never sees a worker or
    /// worklet target. The stealth observer (if any) is added before user
    /// observers; user observers run in the order they were registered.
    /// The internal tab-registrar observer
    /// always runs last, after every observer registered here — a ready
    /// barrier that keeps a `Tab` from being handed back until every
    /// observer above it (including this one) has finished running. That
    /// holds for the main tab too (and, on `connect`, for the tabs already
    /// open): `launch` and `connect` return only once the observer chain has
    /// run on it.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use zendriver_transport::TargetObserver;
    /// # fn ex(my_obs: Arc<dyn TargetObserver>) {
    /// let builder = zendriver::Browser::builder().observer(my_obs);
    /// # }
    /// ```
    #[must_use]
    pub fn observer(mut self, obs: Arc<dyn TargetObserver>) -> Self {
        self.extra_observers.push(obs);
        self
    }

    /// Compute the builder's own part of the argv that `launch` passes to
    /// Chrome; [`launch_flags`](Self::launch_flags) completes it. Exposed to
    /// tests + snapshots.
    pub(crate) fn build_flags(&self, user_data_dir: &Path) -> Vec<String> {
        let mut v = Vec::with_capacity(10 + self.extra_args.len());
        v.push("--remote-debugging-port=0".to_string());
        v.push(format!("--user-data-dir={}", user_data_dir.display()));
        v.push("--no-first-run".to_string());
        v.push("--no-default-browser-check".to_string());
        // Suppress the Chrome "Save password?" / autofill bubbles + onboarding
        // popups that otherwise hijack focus inside automated runs.
        // See cdpdriver/zendriver#13.
        v.push("--password-store=basic".to_string());
        v.push("--disable-save-password-bubble".to_string());
        // The base set of disabled features. `--load-extension` needs
        // `DisableLoadExtensionCommandLineSwitch` off (Chrome 136+ ignores
        // the switch otherwise); the stealth profiles also turn that off,
        // but a launch without one must too. `launch_flags` merges this
        // switch with the profile's and the caller's.
        let mut disabled = vec!["PasswordManagerOnboarding", "AutofillServerCommunication"];
        if !self.extensions.is_empty() {
            disabled.push("DisableLoadExtensionCommandLineSwitch");
        }
        v.push(format!("--disable-features={}", disabled.join(",")));
        let gpu_backend = self.effective_gpu_backend();
        if self.headless.unwrap_or(true) {
            v.push("--headless=new".to_string());
            // `--disable-gpu` and an explicit ANGLE backend are mutually
            // exclusive: keeping the flag suppresses the GPU that
            // `GpuBackend::Native` exists to select.
            if gpu_backend.allows_disable_gpu() {
                v.push("--disable-gpu".to_string());
            }
        }
        // ANGLE backend selection is independent of headless — a headful
        // launch honours it too. Emitted here rather than only in the stealth
        // flags so it applies under `StealthProfile::off()` as well.
        v.extend(gpu_backend.angle_flags());
        // Expert mode: relax web-security + site isolation. Emitted only when
        // `expert(true)` so the default flag set / snapshots are unchanged.
        if self.expert {
            v.push("--disable-web-security".to_string());
            v.push("--disable-site-isolation-trials".to_string());
        }
        // Extension side-loading flags. `self.extensions` holds already-resolved
        // directories at this point (`launch` unzips any `.crx` into tempdirs
        // and rewrites the list before calling `build_flags`). Skipped entirely
        // when no extensions are configured so the default argv is untouched.
        if !self.extensions.is_empty() {
            let joined = self
                .extensions
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(",");
            v.push(format!("--load-extension={joined}"));
            v.push(format!("--disable-extensions-except={joined}"));
            v.push("--enable-unsafe-extension-debugging".to_string());
        }
        // C4 dedicated flags. Emitted only when explicitly configured so the
        // default-builder flag set (and its snapshots) is unchanged. Placed
        // before user `extra_args` so caller-supplied flags still come last.
        if let Some(lang) = self.lang.as_ref() {
            v.push(format!("--lang={lang}"));
        }
        if let Some(ua) = self.user_agent.as_ref() {
            v.push(format!("--user-agent={ua}"));
        }
        // Sandbox off → --no-sandbox. Default (None / Some(true)) emits
        // nothing; the CI auto-disable is handled separately in `launch`.
        // NOTE: root-uid (euid 0) auto-disable is intentionally NOT done here
        // — that needs a `geteuid` syscall (no std API) and we decline to add
        // a `rustix` / `unsafe libc` dependency for it. Callers running as
        // root should opt in explicitly with `.sandbox(false)`.
        if self.sandbox == Some(false) {
            v.push("--no-sandbox".to_string());
        }
        // Structured browser-wide proxy set via `BrowserBuilder::proxy`.
        // Emits the userinfo-stripped `--proxy-server=` flag unless the
        // caller already supplied their own via `.arg`/`.args` — an explicit
        // flag wins over the structured form.
        if let Some(Ok(parsed)) = self.proxy.as_ref() {
            let explicit = self
                .extra_args
                .iter()
                .any(|a| a.starts_with("--proxy-server="));
            if !explicit {
                v.push(format!("--proxy-server={}", parsed.server));
            }
        }
        v.extend(self.extra_args.iter().cloned());
        // Start the initial tab on `about:blank` instead of Chrome's default
        // New Tab Page. The NTP (`chrome://new-tab-page`) issues its own
        // network requests — realbox icons plus, on a fresh user-data-dir,
        // external Google fetches (logo/doodle, OneGoogle, suggest, background
        // collections). Those land on the *main tab's* CDP session, so they
        // pollute the in-flight set that [`Tab::wait_for_idle`] watches; on a
        // network-restricted host (e.g. CI with no outbound egress) they never
        // complete, and the first `wait_for_idle` after launch hangs until its
        // timeout. A blank start page issues zero requests, so idle detection
        // sees only the caller's own navigation traffic. Every mainstream
        // driver (Puppeteer, Playwright, nodriver) starts on `about:blank` for
        // the same reason.
        //
        // Emitted as the final positional argument (a bare URL, not a flag),
        // and skipped when the caller already supplied their own positional
        // start URL via `.arg`/`.args` — an explicit start page still wins.
        if !self.extra_args.iter().any(|a| !a.starts_with('-')) {
            v.push("about:blank".to_string());
        }
        v
    }

    /// The changes that `launch` makes to the environment that the Chrome
    /// process inherits, in the order to apply them: `(name, Some(value))`
    /// sets a variable, and `(name, None)` removes it.
    ///
    /// On Unix, the first is `TZ` = `timezone` (the timezone that stealth
    /// presents, if any), so that every Chrome process starts in it; but
    /// only for a timezone that [`is_tz_database_name`], since `TZ` means
    /// other things for other strings. The caller's changes
    /// ([`env`](Self::env) and [`env_remove`](Self::env_remove)) follow, so
    /// one that names `TZ` wins. Windows' Chrome doesn't read `TZ`.
    fn chrome_env(&self, timezone: Option<&str>) -> Vec<(OsString, Option<OsString>)> {
        let mut env = Vec::new();
        if cfg!(unix)
            && let Some(timezone) = timezone
            && is_tz_database_name(timezone)
        {
            env.push(("TZ".into(), Some(timezone.into())));
        }
        env.extend(self.env.iter().cloned());
        env
    }

    /// The switches that `observer` asks for in a headless launch (none in a
    /// headed launch), minus each switch that the caller also passes, with
    /// [`arg`](Self::arg) or in `profile_flags` (the stealth profile's own
    /// flags), so that the caller's value wins. A caller's `--screen-info`
    /// drops all of them, since they describe zendriver's screen.
    ///
    /// # Errors
    /// Returns the error of [`StealthObserver::headless_flags`] for a
    /// configured screen that Chrome can't take, unless the caller passes
    /// `--screen-info`.
    fn headless_stealth_flags(
        &self,
        observer: &StealthObserver,
        profile_flags: &[String],
    ) -> Result<Vec<String>, ZendriverError> {
        if !self.headless.unwrap_or(true) {
            return Ok(Vec::new());
        }
        let callers: Vec<&str> = self
            .extra_args
            .iter()
            .chain(profile_flags)
            .filter_map(|flag| parse_switch(flag))
            .map(|(name, _)| name)
            .collect();
        // Our window size fits our screen, so it goes with it; and a screen
        // that won't be used mustn't fail the launch.
        if callers.contains(&"screen-info") {
            return Ok(Vec::new());
        }
        let mut ours = observer.headless_flags()?;
        ours.retain(|flag| parse_switch(flag).is_none_or(|(name, _)| !callers.contains(&name)));
        Ok(ours)
    }

    /// The `--accept-lang` switch that `observer` asks for (see
    /// [`StealthObserver::accept_language_flag`]), unless the caller passes
    /// that switch too, with [`arg`](Self::arg) or in `profile_flags` (the
    /// stealth profile's own flags), so that the caller's value wins.
    fn stealth_language_flag(
        &self,
        observer: &StealthObserver,
        profile_flags: &[String],
    ) -> Option<String> {
        let mut callers = self.extra_args.iter().chain(profile_flags);
        if callers.any(|flag| matches!(parse_switch(flag), Some(("accept-lang", _)))) {
            return None;
        }
        observer.accept_language_flag()
    }

    /// The argv that `launch` passes to Chrome (before its CI-only
    /// additions): [`build_flags`](Self::build_flags), then `profile_flags`
    /// (the stealth profile's own flags plus, for a headless launch, its
    /// screen switches; empty without a profile), then the
    /// Blink settings of a mouse for a headless launch on Linux. Last, every
    /// `--disable-features` among those is merged into one switch, and every
    /// `--enable-features` into another (see [`merge_feature_switches`]).
    ///
    /// Headless Chrome on Linux has no input devices, so its pages would see
    /// no pointer. Elsewhere, and in a headed launch, Chrome gives pages a
    /// pointer of its own: on macOS always a mouse, otherwise the host's
    /// real devices.
    pub(crate) fn launch_flags(
        &self,
        user_data_dir: &Path,
        profile_flags: Vec<String>,
    ) -> Vec<String> {
        let flags = merge_launch_flags(
            self.build_flags(user_data_dir),
            profile_flags,
            self.effective_gpu_backend(),
        );
        let mut pointer: &[&str] = &[];
        if self.headless.unwrap_or(true)
            && cfg!(target_os = "linux")
            && let Some(profile) = &self.stealth
        {
            pointer = profile.pointer_blink_settings();
        }
        merge_feature_switches(add_blink_settings(flags, pointer))
    }

    /// Build the combined [`HostMatcher`] from all configured sources, or
    /// `None` if nothing was requested. Called once at launch.
    #[cfg(feature = "tracker-blocking")]
    async fn build_tracker_matcher(
        &self,
    ) -> Result<Option<std::sync::Arc<crate::HostMatcher>>, ZendriverError> {
        let mut domains: Vec<String> = Vec::new();
        if self.block_trackers {
            domains.extend(crate::tracker::bundled_hosts());
        }
        domains.extend(self.tracker_blocklist_domains.iter().cloned());
        for path in &self.tracker_blocklist_files {
            let text = std::fs::read_to_string(path)?; // -> ZendriverError::Io
            domains.extend(crate::tracker::parse_blocklist(&text));
        }
        for url in &self.tracker_blocklist_urls {
            let hosts = crate::tracker::load_or_download_blocklist(url).await?; // -> Io
            domains.extend(hosts);
        }
        if domains.is_empty() {
            return Ok(None);
        }
        Ok(Some(std::sync::Arc::new(crate::HostMatcher::new(domains))))
    }
}

/// A running Chrome instance under zendriver control.
///
/// `Browser` is `Clone` (cheap — wraps an `Arc`) and `Send + Sync`, so the
/// same handle can be passed across `tokio::spawn` boundaries. Dropping
/// the last clone shuts down the transport and terminates Chrome via
/// `kill_on_drop` (for a graceful SIGTERM-then-SIGKILL teardown call
/// [`Browser::close`] explicitly).
///
/// Build one via [`Browser::builder`].
#[derive(Clone, Debug)]
pub struct Browser {
    pub(crate) inner: Arc<BrowserInner>,
}

#[derive(Debug)]
pub(crate) struct BrowserInner {
    pub(crate) conn: Connection,
    /// The id of the page target that [`Self::main_tab`] drives.
    pub(crate) main_target_id: String,
    /// The tab of the page that Chrome had open when zendriver connected (on
    /// `launch`, the page that Chrome opens itself). Set by
    /// [`finish_connect`], once the [`TabRegistrar`] has set up the tab,
    /// before any [`Browser`] holds this `BrowserInner`.
    pub(crate) main_tab: OnceLock<Tab>,
    /// How long a new page target's tab may take to be set up: see
    /// [`tab_setup_budget`].
    pub(crate) tab_setup_budget: Duration,
    /// CDP `browserContextId` of the default `BrowserContext`, as
    /// `find_default_context_id` finds it at connect. Chrome names the
    /// default context too, but Chrome before ~153 rejects that id in
    /// `browserContextId`, so a tab in this context records none ([`Tab`]'s
    /// cookie jar then names no context).
    pub(crate) default_context_id: Option<String>,
    /// The download behavior zendriver set on each browser context. Every
    /// `Browser.setDownloadBehavior` goes through it.
    pub(crate) download_behaviors: crate::download_behavior::DownloadBehaviors,
    /// The downloads that [`Tab::expect_download`] follows, and where they
    /// go.
    #[cfg(feature = "expect")]
    pub(crate) downloads: crate::expect::download::Downloads,
    pub(crate) child: tokio::sync::Mutex<Option<Child>>,
    /// Windows job object confining Chrome's whole process tree; a zero-sized
    /// no-op elsewhere. Killing the tracked `child` alone is not enough on
    /// Windows — nothing reaps its renderer/GPU/utility/crashpad children — so
    /// `close()` closes this job and `Drop` closes it implicitly. See
    /// [`ProcessJob`].
    ///
    /// Read only from `close()`'s `cfg(not(unix))` branch, so on Unix it is
    /// genuinely never read — it still drops with the struct, which is the only
    /// thing that matters there. The allow is scoped to `unix` rather than
    /// blanket so that a Windows build still reports it if it ever goes unused.
    #[cfg_attr(unix, allow(dead_code))]
    pub(crate) job: ProcessJob,
    pub(crate) _user_data: Option<TempDir>,
    /// Tempdirs holding `.crx` extensions unzipped at launch. Held here so the
    /// extracted unpacked directories outlive the Chrome process that was
    /// pointed at them via `--load-extension`; dropped with the [`Browser`].
    /// Empty when no `.crx` extensions were configured.
    pub(crate) _extension_dirs: Vec<TempDir>,
    /// Whether this handle owns the underlying Chrome process. `true` for a
    /// browser produced by [`BrowserBuilder::launch`] (we spawned Chrome, so
    /// `close()` / `Drop` terminate it); `false` for one produced by
    /// [`BrowserBuilder::connect`] (we attached to an already-running debug
    /// session and must leave the process alone — `close()` only shuts down
    /// the transport, and no `Child` is held so `kill_on_drop` never fires).
    pub(crate) owns_process: bool,
    /// Browser-wide tab registry keyed by `sessionId`. Populated by the
    /// [`TabRegistrar`] observer on `Target.attachedToTarget` (the main tab
    /// included); pruned on `Target.detachedFromTarget`. Used by `Browser::new_tab` to discover
    /// the [`Tab`] handle for a freshly-created page target and by
    /// `Browser::tabs` / `Browser::tab_count` for snapshot reads.
    pub(crate) tabs: tokio::sync::RwLock<HashMap<String, Tab>>,
    /// `host:port` of the remote-debugging endpoint Chrome was launched with,
    /// parsed from the `DevTools listening on ws://HOST:PORT/...` stderr line
    /// at launch. `None` for test-constructed browsers that never launched a
    /// real Chrome. Consumed by [`Tab::inspector_url`] (reached via the Tab's
    /// `Weak<BrowserInner>`) to compose the DevTools front-end URL.
    pub(crate) debug_host_port: Option<String>,
    /// Full `ws://HOST:PORT/devtools/browser/<id>` endpoint Chrome was
    /// launched with (or attached to). This browser-level endpoint survives as
    /// long as the Chrome process lives — even across a dropped socket — so
    /// [`Browser::reconnect`] re-dials it to re-establish the transport.
    /// `None` for test-constructed browsers that never dialed a real Chrome
    /// (reconnect is then unavailable and returns an error).
    pub(crate) ws_url: Option<String>,
    /// Fires every time the [`TabRegistrar`] observer mutates [`Self::tabs`]
    /// (insert on attach, remove on detach). [`Browser::new_tab_at`] waits
    /// on this in lieu of the previous 50ms polling loop — it arms the
    /// notification before reading the map so a fire that lands between
    /// the read and the wait is still delivered.
    pub(crate) tabs_changed: tokio::sync::Notify,
    /// Per-`browserContextId` proxy credentials, registered by
    /// [`crate::BrowserContextBuilder::build`] and read by the `TabRegistrar`
    /// to give the proxy credentials to each tab opened in that context.
    /// Removed on `BrowserContext` drop.
    #[cfg(feature = "interception")]
    pub(crate) context_proxy_auth:
        tokio::sync::Mutex<HashMap<String, crate::proxy::ProxyCredentials>>,
    /// [`BrowserBuilder::proxy_auth`]'s credentials, for the proxy of every
    /// tab in the default context. Applied by
    /// [`BrowserInner::start_browser_intercept`].
    #[cfg(feature = "interception")]
    pub(crate) proxy_auth: Option<crate::proxy::ProxyCredentials>,
    /// Combined tracker/fingerprinter [`HostMatcher`] (bundled + custom),
    /// built once at launch. `None` when blocking is not configured. Applied
    /// to every page tab by [`BrowserInner::start_browser_intercept`].
    #[cfg(feature = "tracker-blocking")]
    pub(crate) tracker_matcher: Option<std::sync::Arc<crate::HostMatcher>>,
}

/// The label of the tracker-blocking entry a tab starts with.
#[cfg(feature = "tracker-blocking")]
pub(crate) const TRACKER_LABEL: &str = "browser.trackers";

#[cfg(feature = "interception")]
impl BrowserInner {
    /// Apply the browser's own options to `tab`'s interception: the proxy
    /// credentials of `tab`'s browser context (an isolated context's own,
    /// from [`crate::BrowserContextBuilder::proxy_auth`], else
    /// [`BrowserBuilder::proxy_auth`]'s), and tracker blocking, as the
    /// entry `browser.trackers` at the front of the list. Returns once
    /// Chrome has applied them. Does nothing when neither applies.
    ///
    /// # Errors
    ///
    /// The first refusal of the two (each is tried whatever the other
    /// did).
    pub(crate) async fn start_browser_intercept(&self, tab: &Tab) -> Result<(), ZendriverError> {
        let mut credentials = self.proxy_auth.clone();
        if let Some(context) = tab.inner.browser_context_id.as_deref() {
            credentials = self.context_proxy_auth.lock().await.get(context).cloned();
        }
        // The two are independent: one that fails doesn't keep the other
        // off.
        let mut result = Ok(());
        if let Some(crate::proxy::ProxyCredentials { user, password }) = credentials {
            let auth = zendriver_interception::ProxyAuth {
                user,
                password,
                pause: zendriver_interception::AuthPause::EveryRequest,
            };
            result = tab.interceptor().set_proxy_auth(Some(auth)).await;
        }
        #[cfg(feature = "tracker-blocking")]
        if let Some(matcher) = self.tracker_matcher.clone() {
            use zendriver_interception::{AbortReason, Action, Match, Position, Rule};
            let block = Action::Block(AbortReason::BlockedByClient);
            let trackers = Rule::new(Match::hosts(matcher), block)?.label(TRACKER_LABEL);
            match tab
                .interceptor()
                .insert(vec![trackers], Position::First)
                .await
            {
                Ok(handle) => {
                    debug_assert!(tab.inner.browser_intercept.get().is_none());
                    let _ = tab.inner.browser_intercept.set(handle);
                }
                Err(e) => result = result.and(Err(e)),
            }
        }
        Ok(result?)
    }
}

/// The methods of the browser session's events that
/// [`BrowserInner::wait_for_tab`] reads.
const TAB_SETUP_EVENTS: &[&str] = &["Target.attachedToTarget", "Target.detachedFromTarget"];

impl BrowserInner {
    /// A subscription to the browser session's [`TAB_SETUP_EVENTS`] that
    /// arrive after this call, for [`Self::wait_for_tab`].
    fn tab_setup_events(&self) -> zendriver_transport::SessionEvents {
        SessionHandle::new_root(self.conn.clone()).events(TAB_SETUP_EVENTS)
    }

    /// Wait for the [`TabRegistrar`] to register the tab of the page target
    /// `target_id`, which it does once the observer chain on the session
    /// that auto-attach opens on the target has run.
    ///
    /// `events` is a subscription made by [`Self::tab_setup_events`] before
    /// Chrome could attach the target, so that it gets that attach, and the
    /// detach of that session, if any (unless the subscription overflows,
    /// or a reconnect ends it, before then).
    ///
    /// Returns the tab. Returns [`ZendriverError::TabSetup`] at once if
    /// Chrome detaches that session first, or once
    /// [`Self::tab_setup_budget`] has elapsed; [`ZendriverError::Disconnected`]
    /// if the connection drops; and [`ZendriverError::Transport`] if it is
    /// shut down. After an overflow of the subscription, or a reconnect, a
    /// detach can be told from the detach of a session that an observer
    /// opened only if the session was known before: an unknown one fails
    /// the wait only at the deadline.
    pub(crate) async fn wait_for_tab(
        &self,
        events: &mut zendriver_transport::SessionEvents,
        target_id: &str,
    ) -> Result<Tab, ZendriverError> {
        use futures::StreamExt;
        use zendriver_transport::{SessionEnd, TransportError};

        let deadline = tokio::time::Instant::now() + self.tab_setup_budget;
        // The first session attached to the target is auto-attach's; an
        // observer may open, and close, others of its own. After a gap in
        // the events, the first one seen may be such another one, so
        // nothing is learned from them any more.
        let mut session_id = None;
        let mut learning = true;
        loop {
            // Enabled before the read, so that an insert between the read
            // and the wait still wakes the wait.
            let inserted = self.tabs_changed.notified();
            tokio::pin!(inserted);
            inserted.as_mut().enable();
            let tab = self
                .tabs
                .read()
                .await
                .values()
                .find(|t| t.target_id() == target_id)
                .cloned();
            if let Some(tab) = tab {
                return Ok(tab);
            }

            tokio::select! {
                () = inserted => {}
                event = events.next() => match event {
                    Some(Ok(event)) => {
                        let params = &event.params;
                        if event.method == "Target.attachedToTarget"
                            && learning
                            && session_id.is_none()
                            && params["targetInfo"]["targetId"] == target_id
                        {
                            session_id = params["sessionId"].as_str().map(str::to_string);
                        } else if event.method == "Target.detachedFromTarget"
                            && session_id.is_some()
                            && params["sessionId"].as_str() == session_id.as_deref()
                        {
                            return Err(ZendriverError::TabSetup {
                                target_id: target_id.to_string(),
                                reason: "Chrome detached the target's session before its tab \
                                         was set up: the target closed, or an observer failed \
                                         on it, and so the transport detached it (and logged \
                                         which observer)"
                                    .to_string(),
                            });
                        }
                    }
                    Some(Err(SessionEnd::Disconnected)) => {
                        return Err(ZendriverError::Disconnected);
                    }
                    // Events may have been missed (an attach or a detach;
                    // the deadline catches a detach missed): read the later
                    // ones, without learning a session from them.
                    Some(Err(SessionEnd::Overflowed)) => {
                        learning = false;
                        *events = self.tab_setup_events();
                    }
                    // The known session, if any, doesn't exist on the new
                    // socket.
                    Some(Err(SessionEnd::Reconnected)) => {
                        learning = false;
                        session_id = None;
                        *events = self.tab_setup_events();
                    }
                    Some(Err(SessionEnd::Shutdown)) | None => {
                        return Err(TransportError::Shutdown.into());
                    }
                    Some(Err(SessionEnd::Detached)) => {
                        unreachable!("the browser session doesn't detach")
                    }
                },
                () = tokio::time::sleep_until(deadline) => {
                    return Err(ZendriverError::TabSetup {
                        target_id: target_id.to_string(),
                        reason: format!(
                            "the setup did not end within its budget of {:?}",
                            self.tab_setup_budget,
                        ),
                    });
                }
            }
        }
    }

    /// Send `Target.createTarget` for `url`, plus the other parameters in
    /// `params` (an object), at browser scope and return the [`Tab`] that the
    /// tab registrar registers for the new target, with its next
    /// [`Tab::wait_for_load`] armed for the navigation to `url` (unless `url`
    /// is `about:blank`).
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Navigation`] if the response lacks
    /// `targetId`, and the errors of [`Self::wait_for_tab`]; after a
    /// [`ZendriverError::TabSetup`], the new target is closed.
    pub(crate) async fn create_tab(
        &self,
        url: String,
        mut params: serde_json::Value,
    ) -> Result<Tab, ZendriverError> {
        // Chrome opens an empty URL as about:blank, and ignores its case.
        let navigates = !url.is_empty() && !url.eq_ignore_ascii_case("about:blank");
        params["url"] = serde_json::Value::String(url);
        let mut events = self.tab_setup_events();
        let res = self
            .conn
            .call_raw("Target.createTarget", params, None)
            .await?;
        let target_id = res
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ZendriverError::Navigation("Target.createTarget returned no targetId".into())
            })?
            .to_string();

        let tab = match self.wait_for_tab(&mut events, &target_id).await {
            Ok(tab) => tab,
            Err(e @ ZendriverError::TabSetup { .. }) => {
                // The page may well be running (the transport releases a
                // target it detaches), but no `Tab` tracks it, and nothing
                // would close it: close it here. Best-effort, as the error
                // to return is the setup's.
                let close = json!({ "targetId": target_id });
                if let Err(error) = self.conn.call_raw("Target.closeTarget", close, None).await {
                    debug!(target_id, %error, "could not close a target whose tab wasn't set up");
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if navigates {
            tab.arm_initial_navigation().await;
        }
        Ok(tab)
    }

    /// Wraps `Target.disposeBrowserContext`, the CDP command that destroys
    /// an incognito-style [browser context][1] previously created via
    /// `Target.createBrowserContext`. Sent at browser scope (no
    /// `sessionId`).
    ///
    /// Used by [`crate::BrowserContext`]'s `Drop` impl to free its backing
    /// context when the handle goes out of scope.
    ///
    /// [1]: https://chromedevtools.github.io/devtools-protocol/tot/Target/#method-disposeBrowserContext
    pub(crate) async fn dispose_browser_context(&self, id: &str) -> Result<(), ZendriverError> {
        self.conn
            .call_raw(
                "Target.disposeBrowserContext",
                json!({ "browserContextId": id }),
                None,
            )
            .await?;
        Ok(())
    }

    /// Send `Target.createBrowserContext` with an optional (verbatim)
    /// `proxyServer` + `proxyBypassList` and return the new
    /// `browserContextId`. Callers that need userinfo stripping do it before
    /// calling; this method sends whatever `proxy_server` it is given.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Navigation`] if the response lacks
    /// `browserContextId`; bubbles transport errors from `call_raw`.
    pub(crate) async fn create_browser_context_raw(
        &self,
        proxy_server: Option<&str>,
        bypass: Option<&str>,
    ) -> Result<String, ZendriverError> {
        let mut params = serde_json::Map::new();
        if let Some(p) = proxy_server {
            params.insert(
                "proxyServer".into(),
                serde_json::Value::String(p.to_string()),
            );
        }
        if let Some(b) = bypass {
            params.insert(
                "proxyBypassList".into(),
                serde_json::Value::String(b.to_string()),
            );
        }
        let res = self
            .conn
            .call_raw(
                "Target.createBrowserContext",
                serde_json::Value::Object(params),
                None,
            )
            .await?;
        res.get("browserContextId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                ZendriverError::Navigation(
                    "Target.createBrowserContext returned no browserContextId".into(),
                )
            })
    }
}

/// Test-only helper that wraps [`test_only_inner_from_conn`] in a real
/// [`Browser`] handle. Used by inline unit tests that need to exercise
/// `Browser`-level methods (e.g. `create_browser_context_with`) without
/// launching Chrome.
#[cfg(test)]
pub(crate) fn test_only_browser_from_conn(conn: Connection) -> Browser {
    Browser {
        inner: test_only_inner_from_conn(conn),
    }
}

/// Test-only helper that constructs a minimal [`BrowserInner`] backed by a
/// caller-supplied [`Connection`] (typically the consumer side of a
/// [`zendriver_transport::testing::MockConnection`] pair). Mirrors the
/// shape `launch` produces post-step-12: a main tab keyed under `"S1"` /
/// target id `"T1"` in the registry.
///
/// Used by inline unit tests that need to exercise [`BrowserInner`]
/// methods without launching Chrome. Subsequent tasks in this series
/// (per-context proxy support) reuse the same helper.
#[cfg(test)]
pub(crate) fn test_only_inner_from_conn(conn: Connection) -> Arc<BrowserInner> {
    test_only_inner_with(conn, |_| {})
}

/// [`test_only_inner_from_conn`], with its fields then changed by
/// `customize` (for example, a DevTools `host:port` for per-tab dials).
#[cfg(test)]
pub(crate) fn test_only_inner_with(
    conn: Connection,
    customize: impl FnOnce(&mut BrowserInner),
) -> Arc<BrowserInner> {
    Arc::new_cyclic(|weak: &std::sync::Weak<BrowserInner>| {
        let main_session = SessionHandle::new(conn.clone(), "S1");
        let main_tab = Tab::new_for_test_in(main_session, weak.clone(), "T1", None);
        let mut map = HashMap::new();
        map.insert("S1".to_string(), main_tab.clone());
        let mut inner = BrowserInner {
            conn,
            main_target_id: "T1".to_string(),
            main_tab: OnceLock::from(main_tab),
            tab_setup_budget: Duration::from_secs(5),
            default_context_id: None,
            download_behaviors: Default::default(),
            #[cfg(feature = "expect")]
            downloads: Default::default(),
            child: tokio::sync::Mutex::new(None),
            job: ProcessJob::none(),
            _user_data: None,
            _extension_dirs: Vec::new(),
            owns_process: false,
            tabs: tokio::sync::RwLock::new(map),
            debug_host_port: None,
            ws_url: None,
            tabs_changed: tokio::sync::Notify::new(),
            #[cfg(feature = "interception")]
            context_proxy_auth: tokio::sync::Mutex::new(HashMap::new()),
            #[cfg(feature = "tracker-blocking")]
            tracker_matcher: None,
            #[cfg(feature = "interception")]
            proxy_auth: None,
        };
        customize(&mut inner);
        inner
    })
}

/// Build the [`SessionHandle`] a [`Tab`] will drive.
///
/// When the browser's DevTools `host:port` is known (any real launch), dial a
/// dedicated per-target WebSocket (`/devtools/page/<targetId>`) and return a
/// [root](SessionHandle::new_root) session on it, so each tab's traffic rides
/// its own socket + reader task instead of the single flattened browser socket
/// shared by every tab. This matches the one-connection-per-tab model of the
/// upstream Python zendriver / nodriver. Falls back to the flat `session` for
/// test-constructed browsers (no `host:port`) or if the dial fails. Stealth is
/// unaffected: it is installed by the observer chain on the flat attach session
/// before the debugger resumes, and its overrides carry over to the target.
async fn per_tab_session(
    debug_host_port: Option<&str>,
    browser_ws_url: Option<&str>,
    flat: SessionHandle,
    target_id: &str,
) -> SessionHandle {
    let Some(host_port) = debug_host_port else {
        return flat;
    };
    let scheme = if browser_ws_url.is_some_and(|u| u.starts_with("wss://")) {
        "wss"
    } else {
        "ws"
    };
    let ws_url = format!("{scheme}://{host_port}/devtools/page/{target_id}");
    // Must stay under the 5s observer timeout, or a stalled dial detaches the target.
    const DIAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
    match tokio::time::timeout(DIAL_BUDGET, zendriver_transport::connect(&ws_url)).await {
        Ok(Ok(conn)) => SessionHandle::new_root(conn),
        Ok(Err(err)) => {
            warn!(%err, target_id, "per-tab socket dial failed; using the shared session");
            flat
        }
        Err(_) => {
            warn!(
                target_id,
                budget = ?DIAL_BUDGET,
                "per-tab socket dial timed out; using the shared session"
            );
            flat
        }
    }
}

/// Params for the browser-scoped `Target.setAutoAttach`. Shared by the launch
/// handshake and the reconnect re-arm so the two can't drift apart.
///
/// The `filter` restricts auto-attach to `page` and `iframe` targets and
/// excludes everything else — crucially `service_worker` and
/// `shared_worker`. Attaching a debugger session to a service worker keeps
/// Chrome from terminating it when idle ("keep-alive while inspected"): under a
/// long-lived browser context the workers then accumulate without bound, one
/// renderer process each. The [`TabRegistrar`] only ever handles `page`/`iframe`
/// (its `_ => {}` arm ignores workers), so excluding them loses no functionality
/// and lets Chrome reclaim idle service workers on its own.
///
/// `TargetFilter` is evaluated in order, first match wins: `page` and `iframe`
/// are attached, everything else falls through to the catch-all `exclude`.
///
/// Chrome reports only top-level targets here: the out-of-process iframes,
/// dedicated workers and worklets of a page attach through the page's own
/// session (see [`ChildTargetAutoAttach`]).
fn auto_attach_params() -> serde_json::Value {
    json!({
        "autoAttach": true,
        "waitForDebuggerOnStart": true,
        "flatten": true,
        "filter": [
            { "type": "page" },
            { "type": "iframe" },
            { "exclude": true },
        ],
    })
}

/// Whether `url` is a page of Chrome's (`chrome://newtab/`, `devtools://…`,
/// …) or of an extension (`chrome-extension://…`), which the
/// [`TabRegistrar`] doesn't set up as a tab, unless it's the main tab's.
fn is_chrome_page(url: &str) -> bool {
    url.starts_with("chrome://")
        || url.starts_with("devtools://")
        || url.starts_with("chrome-extension://")
        || url.starts_with("chrome-untrusted://")
}

/// [`TargetObserver`] that maintains [`BrowserInner::tabs`] in step with
/// CDP target lifecycle events.
///
/// On `Target.attachedToTarget` with `target_info.kind == "page"`, it builds
/// a fresh [`Tab`] for the new session (with its own [`InputController`]
/// seeded from the cached [`zendriver_stealth::InputProfile`]) and inserts
/// it into the registry. On `Target.detachedFromTarget`, the matching entry
/// is removed.
///
/// The observer holds a [`Weak`] reference to [`BrowserInner`] so the
/// observer chain does not extend the browser's lifetime — if the browser is
/// dropped before a target event arrives, the upgrade fails silently and
/// the event is ignored. The weak ref is wired in via [`OnceLock::set`]
/// by [`finish_connect`], before it lets Chrome attach any target.
///
/// Registered LAST in the observer chain — after [`StealthObserver`], every
/// user-supplied [`BrowserBuilder::observer`], and the opt-in
/// force-open-shadow-roots observer — so it acts as a **ready barrier**: a
/// `Tab` is inserted into [`BrowserInner::tabs`] (and therefore becomes
/// visible to [`Browser::tabs`] / is handed back from
/// [`Browser::new_tab`]) only after every other observer has finished
/// running against that target. Callers never see a page before its
/// stealth/user/shadow-root setup has applied — the transport actor runs
/// observers serially in registration order, so by the time this observer
/// runs, the rest of the chain has already completed.
///
/// This barrier only holds when every earlier observer actually reaches
/// completion. An earlier observer's `Err`/panic/`Required`-policy timeout
/// detaches the target (`Target.detachFromTarget`) and stops the chain —
/// this observer correctly never runs, and there is no live target to leak.
/// But an earlier observer with [`zendriver_transport::ObserverFailurePolicy::BestEffort`]
/// that *times out* does **not** stop the chain: the transport actor skips
/// only that one observer and continues on to the rest, including this
/// registrar — see `handle_target_attached` in `zendriver_transport::actor`.
/// So "skip the registrar" happens only on detach, never on a bare
/// `BestEffort` timeout.
pub(crate) struct TabRegistrar {
    browser: OnceLock<Weak<BrowserInner>>,
    input_profile: zendriver_stealth::InputProfile,
}

impl TabRegistrar {
    fn new(input_profile: zendriver_stealth::InputProfile) -> Self {
        Self {
            browser: OnceLock::new(),
            input_profile,
        }
    }

    /// Wire the weak [`BrowserInner`] ref. Called once, by
    /// [`finish_connect`]; subsequent calls are silently ignored.
    fn set_browser(&self, browser: Weak<BrowserInner>) {
        let _ = self.browser.set(browser);
    }
}

#[async_trait::async_trait]
impl TargetObserver for TabRegistrar {
    fn name(&self) -> &'static str {
        "tab-registrar"
    }

    async fn on_target_attached(&self, session: PausedSession<'_>) -> Result<(), ObserverError> {
        let Some(weak) = self.browser.get() else {
            // `finish_connect` wires the registrar before it turns on
            // auto-attach, so no target should be attached before that.
            warn!(
                target_id = %session.target_info.target_id,
                url = %session.target_info.url,
                "tab-registrar: target attached before the browser was built; not registered"
            );
            return Ok(());
        };
        let Some(browser) = weak.upgrade() else {
            // Browser dropped between event arrival and observer body —
            // nothing to register against.
            return Ok(());
        };

        match session.target_info.kind.as_str() {
            "iframe" => {
                // Out-of-process iframe: register a Frame under the parent
                // tab's frames map. The OOPIF carries a distinct child
                // session; the helper resolves the parent tab by walking
                // the tabs registry for a matching frame_id (preferring
                // `opener_frame_id` when present, falling back to
                // `target_id`).
                let new_session = session.session_handle();
                crate::frame::oopif::register_oopif_frame(
                    &browser,
                    session.target_info,
                    new_session,
                )
                .await;
                Ok(())
            }
            "page" => {
                // Skip Chrome-internal pages (chrome://newtab/ that Chrome
                // auto-opens when the last user tab closes, devtools://, etc).
                // These aren't pages the caller drove zendriver to create and
                // would inflate `tab_count` / `tabs()` with unwanted entries.
                //
                // Skipping the *registry* is right; skipping it **silently**
                // was not. A chrome-scheme page Chrome opened on its own is a
                // real window: it is invisible to `Browser::tabs()`, so no
                // caller can close it, and `close()` only kills the tracked
                // PID — on Windows that leaves it orphaned on screen. This is
                // one of the two live candidates for the double-window
                // symptom, so make it observable rather than inferring it from
                // a screenshot.
                //
                // The main target is never skipped: on `connect`, the user's
                // first tab may well be a `chrome://newtab/`.
                let url = &session.target_info.url;
                if is_chrome_page(url) && session.target_info.target_id != browser.main_target_id {
                    warn!(
                        url = %url,
                        target_id = %session.target_info.target_id,
                        "a page of Chrome's or of an extension is not tracked as a tab \
                         (if a stray window is visible, this may be it)",
                    );
                    return Ok(());
                }

                // A target that already has a tab keeps it, should Chrome
                // attach it again under another sessionId: a second `Tab`
                // would be a second owner of the target's `Fetch`, trackers
                // and socket. Only the registry's key moves to the new
                // sessionId.
                {
                    let target_id = &session.target_info.target_id;
                    let mut tabs = browser.tabs.write().await;
                    let old_key = tabs
                        .iter()
                        .find(|(_, t)| t.target_id() == target_id)
                        .map(|(key, _)| key.clone());
                    if let Some(old_key) = old_key {
                        if let Some(tab) = tabs.remove(&old_key) {
                            tabs.insert(session.session_id.to_string(), tab);
                        }
                        return Ok(());
                    }
                }

                let new_session = session.session_handle();
                let input = InputController::new(self.input_profile.clone());
                let weak_inner = Arc::downgrade(&browser);
                // Give this tab its own CDP socket for its traffic (falls back to
                // the flat attach session — see `per_tab_session`). Stealth
                // stays on the flat session.
                let tab_session = per_tab_session(
                    browser.debug_host_port.as_deref(),
                    browser.ws_url.as_deref(),
                    new_session,
                    &session.target_info.target_id,
                )
                .await;
                let tab = Tab::new(
                    tab_session,
                    weak_inner,
                    input,
                    session.target_info.target_id.clone(),
                    session
                        .target_info
                        .browser_context_id
                        .clone()
                        .filter(|id| browser.default_context_id.as_ref() != Some(id)),
                );
                // Network on, acknowledged (within a budget), before the tab
                // is registered — and so before `new_tab` returns it: see
                // `Tab::enable_network`. A target that is gone already (a
                // popup that closed itself, say) is nothing to register, and
                // nothing to detach.
                match tab.enable_network().await {
                    Ok(()) => {}
                    Err(CallError::Transport(TransportError::SessionDetached)) => {
                        debug!(
                            target_id = %session.target_info.target_id,
                            "target gone before its Network.enable was answered; not registered"
                        );
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                }

                // Before the target runs (the observer chain resumes it
                // after this), so the page's first request is intercepted.
                // Bounded, like the dial above, to stay well under the
                // observer timeout, whose expiry detaches the target.
                #[cfg(feature = "interception")]
                {
                    const INTERCEPT_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
                    let started = tokio::time::timeout(
                        INTERCEPT_BUDGET,
                        browser.start_browser_intercept(&tab),
                    )
                    .await;
                    let error = match started {
                        Ok(Ok(())) => None,
                        Ok(Err(e)) => Some(e.to_string()),
                        Err(_) => Some(format!("no reply within {INTERCEPT_BUDGET:?}")),
                    };
                    if let Some(error) = error {
                        warn!(
                            %error,
                            target_id = %session.target_info.target_id,
                            "could not start the tab's tracker blocking / proxy credentials"
                        );
                    }
                }

                // Dedupe by `target_id` once more: another attach of the same
                // target may have registered a tab while this one was being
                // built.
                let target_id_str = session.target_info.target_id.clone();
                let mut tabs = browser.tabs.write().await;
                tabs.retain(|_, t| t.target_id() != target_id_str);
                tabs.insert(session.session_id.to_string(), tab);
                drop(tabs);
                // Wake any `new_tab_at` callers waiting on this insert.
                browser.tabs_changed.notify_waiters();

                Ok(())
            }
            _ => {
                // Workers / service workers / etc — out of scope for the
                // current registrar; ignored silently. Future P4 tasks
                // may add explicit handling.
                Ok(())
            }
        }
    }

    async fn on_target_detached(&self, session_id: &str) {
        let Some(weak) = self.browser.get() else {
            return;
        };
        let Some(browser) = weak.upgrade() else {
            return;
        };
        // Tab path first — if the detached session backs a Tab, remove it.
        // If it was an OOPIF (no matching tab), fall through to the OOPIF
        // sweep which walks each tab's frames map.
        let removed_tab = browser.tabs.write().await.remove(session_id).is_some();
        if removed_tab {
            // Mirror the insert-side notify so any future watchers (e.g.
            // a `wait_for_tab_count` helper) can listen on the same channel.
            browser.tabs_changed.notify_waiters();
        } else {
            let _ = crate::frame::oopif::deregister_oopif_frame(&browser, session_id).await;
        }
    }
}

/// [`TargetObserver`] that makes Chrome attach the out-of-process iframes,
/// the dedicated workers and the worklets of every page, and of every
/// out-of-process iframe. Chrome pauses each new one like a new page, so
/// that the observer chain runs on it before its first script does.
///
/// The browser-scoped auto-attach (see [`auto_attach_params`]) attaches
/// top-level targets only. Chrome reports an out-of-process iframe to the
/// session of its parent frame's target, and only once that session turns on
/// auto-attach, which this observer does while the target is paused. Without
/// it, no `iframe` target is ever attached, so no observer reaches one: a
/// cross-site iframe runs without the stealth setup (in a headless launch, it
/// reads `HeadlessChrome` in `navigator.userAgent`), and without what a
/// caller's observers set up.
///
/// The filter has `worker` (dedicated workers) and `worklet` only because
/// Chrome pauses a target's new dedicated workers and worklets once the
/// target's session auto-attaches with `waitForDebuggerOnStart`, whether or
/// not the filter attaches them (seen with Chrome 157). One that the filter
/// excluded would never start: a page's `audioWorklet.addModule()` would
/// never settle. So they attach and run the chain too (less the caller's
/// observers, see [`PagesAndIframesOnly`]), at the end of which the transport
/// releases them. They end with their page, unlike the service workers that
/// [`auto_attach_params`] keeps unattached; and Chrome pauses no service
/// worker or shared worker that this filter excludes.
///
/// Runs first in the chain (see [`assemble_observer_chain`]). An error fails
/// the target's setup, as any observer's does: a page mustn't run while its
/// iframes can't get theirs.
pub(crate) struct ChildTargetAutoAttach;

#[async_trait::async_trait]
impl TargetObserver for ChildTargetAutoAttach {
    fn name(&self) -> &'static str {
        "child-auto-attach"
    }

    async fn on_target_attached(&self, session: PausedSession<'_>) -> Result<(), ObserverError> {
        if !matches!(session.target_info.kind.as_str(), "page" | "iframe") {
            return Ok(());
        }
        let params = json!({
            "autoAttach": true,
            "waitForDebuggerOnStart": true,
            "flatten": true,
            "filter": [
                { "type": "iframe" },
                { "type": "worker" },
                { "type": "worklet" },
                { "exclude": true },
            ],
        });
        session.call("Target.setAutoAttach", params).await?;
        Ok(())
    }
}

/// A caller's observer, kept from the dedicated workers and worklets that
/// [`ChildTargetAutoAttach`] makes Chrome attach: [`BrowserBuilder::observer`]
/// promises `page` and `iframe` targets only. An observer that relies on that
/// may send every target a command that a worker refuses (any of the `Page`
/// domain), and its error would fail the worker's setup, so that the worker
/// never starts.
struct PagesAndIframesOnly {
    observer: Arc<dyn TargetObserver>,
    /// The ids of the attached sessions that `observer` was told of, so that
    /// it is told of the end of those only.
    told: std::sync::Mutex<HashSet<String>>,
}

#[async_trait::async_trait]
impl TargetObserver for PagesAndIframesOnly {
    fn name(&self) -> &'static str {
        self.observer.name()
    }

    fn failure_policy(&self) -> zendriver_transport::ObserverFailurePolicy {
        self.observer.failure_policy()
    }

    async fn on_target_attached(&self, session: PausedSession<'_>) -> Result<(), ObserverError> {
        if !matches!(session.target_info.kind.as_str(), "page" | "iframe") {
            return Ok(());
        }
        self.told
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session.session_id.to_owned());
        self.observer.on_target_attached(session).await
    }

    async fn on_target_detached(&self, session_id: &str) {
        let told = self
            .told
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        if told {
            self.observer.on_target_detached(session_id).await;
        }
    }
}

/// Assemble the canonical observer chain: [`ChildTargetAutoAttach`], then an
/// optional stealth observer, then every user-supplied observer
/// (registration order preserved, each as [`PagesAndIframesOnly`]), then the
/// opt-in force-open-shadow-roots observer, then [`TabRegistrar`] LAST.
///
/// Registering the registrar last makes it a **ready barrier**. Observers
/// run serially in registration order (the transport actor awaits each
/// `on_target_attached` before starting the next), so no `Tab` is inserted
/// into the registry — and therefore no caller can observe it via
/// [`Browser::tabs`] or get it back from [`Browser::new_tab`] — until every
/// observer ahead of the registrar in the returned `Vec` has finished
/// running against that target.
///
/// The barrier is preserved by how the transport actor treats observer
/// failure: an `Err`, a panic, or a `Required`-policy timeout from any
/// observer ahead of the registrar detaches the target and stops the chain
/// outright, so the registrar correctly never runs (there's no live target
/// left to register). A [`zendriver_transport::ObserverFailurePolicy::BestEffort`]
/// observer that *times out*, however, does not stop the chain — the actor
/// skips only that observer and continues on to the rest, registrar
/// included. So the registrar is skipped exactly when the target is
/// detached, never merely because an earlier best-effort observer was slow.
///
/// Shared by [`BrowserBuilder::launch`] and [`BrowserBuilder::connect`] so
/// both paths order the chain identically. Factored out as a small, pure,
/// synchronous function specifically so the ordering itself is
/// unit-testable without spawning or attaching to a real browser — see
/// `observer_chain_ends_with_tab_registrar` in this module's tests.
fn assemble_observer_chain(
    stealth_obs: Option<Arc<dyn TargetObserver>>,
    extra_observers: &[Arc<dyn TargetObserver>],
    force_open_shadow_roots: bool,
    registrar: Arc<TabRegistrar>,
) -> Vec<Arc<dyn TargetObserver>> {
    let mut obs_vec =
        Vec::with_capacity(usize::from(stealth_obs.is_some()) + extra_observers.len() + 3);
    obs_vec.push(Arc::new(ChildTargetAutoAttach) as Arc<dyn TargetObserver>);
    obs_vec.extend(stealth_obs);
    for observer in extra_observers {
        obs_vec.push(Arc::new(PagesAndIframesOnly {
            observer: Arc::clone(observer),
            told: std::sync::Mutex::new(HashSet::new()),
        }));
    }
    if force_open_shadow_roots {
        obs_vec.push(Arc::new(crate::expert::ShadowRootObserver) as Arc<dyn TargetObserver>);
    }
    obs_vec.push(registrar as Arc<dyn TargetObserver>);
    obs_vec
}

const WS_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long [`Browser::close`] waits for Chrome to answer the CDP
/// `Browser.close` quit before giving up and falling back to the signal path.
///
/// Deliberately short: this is a local-socket round-trip to a browser that is
/// about to exit, and a wedged renderer — the exact case the signal fallback
/// exists for — must not stall teardown for long. `SHUTDOWN_GRACE` still
/// governs how long Chrome then gets to actually exit.
const BROWSER_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// Hard upper bound on the **entire** [`Browser::close`] teardown of an owned
/// Chrome — the CDP quit, acquiring the child lock, the grace waits, and the
/// final reap, combined.
///
/// The per-phase timeouts ([`BROWSER_CLOSE_TIMEOUT`], [`SHUTDOWN_GRACE`]) shape
/// the happy path; this deadline is the backstop that guarantees `close()`
/// returns even when a phase that is otherwise unbounded — acquiring the child
/// lock, or reaping a process wedged in uninterruptible sleep that never
/// exits — would block forever. Sized comfortably above the sum of the
/// intended per-phase waits, so it only bites on a genuine wedge, never on a
/// close that is merely slow but still making progress.
const BROWSER_CLOSE_DEADLINE: Duration = Duration::from_secs(15);

/// What the `Browser.close` round-trip actually established about the quit.
///
/// Drives two decisions in [`Browser::close_owning`]: whether Chrome has earned
/// the [`SHUTDOWN_GRACE`] to exit on its own before signals, and what to say if
/// it does not. Both used to hang off one `acked: bool` that recorded *every*
/// [`zendriver_transport::CallError::Transport`] as an acknowledgement — which
/// silently folded "the frame never reached the socket" in with "Chrome took
/// the quit and dropped the socket", and then reported the pair as a fact
/// Chrome had told us.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum QuitOutcome {
    /// Chrome answered the command. The only outcome that is a real ack.
    Accepted,
    /// The transport died on this call, so we will never learn whether Chrome
    /// saw the quit. Chrome commonly drops the socket on quit instead of
    /// replying, so the quit most likely landed — but a write that failed
    /// before the frame left this process reports identically
    /// ([`zendriver_transport::TransportError::Disconnected`] covers both), so
    /// this earns the grace without ever claiming an acknowledgement.
    TransportDied,
    /// No reply to this call can ever arrive: Chrome refused it, it went
    /// unanswered within the budget, or the transport was already shut down
    /// when we called.
    ///
    /// Deliberately says nothing about whether the frame reached Chrome,
    /// because the transport cannot tell us.
    /// [`zendriver_transport::TransportError::Shutdown`] covers both an
    /// enqueue that failed outright *and* an already-written command drained
    /// by a cancelled actor, and the two are indistinguishable here. Skipping
    /// the grace is a pragmatic call — with no reply coming, waiting can only
    /// expire — not a claim that nothing was sent.
    Unanswerable,
}

impl QuitOutcome {
    /// Whether Chrome has earned the [`SHUTDOWN_GRACE`] to exit on its own
    /// before the signal path takes over.
    ///
    /// True where a reply is still possible, or where the transport died on a
    /// call it had already accepted. False for [`Self::Unanswerable`]: no
    /// reply can reach us, so the grace could only ever expire.
    fn may_be_in_flight(self) -> bool {
        matches!(self, Self::Accepted | Self::TransportDied)
    }
}

/// How long [`resolve_ws_from_http`] waits for the `/json/version` round-trip.
const JSON_VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Budget for everything *after* Chrome advertises its WS endpoint, except
/// the main tab's setup, whose budget `launch` adds: the WebSocket dial plus
/// the initial `Target.getTargets` / `Target.setAutoAttach` round-trips.
///
/// Before this existed, every step past the `WS_ENDPOINT_TIMEOUT`-guarded
/// stderr read was unbounded, so a Chrome whose CDP responder was slow or
/// wedged hung `launch()` **forever** — no error, no retry. Bounding it turns
/// that invisible hang into a retryable [`BrowserError::HandshakeTimeout`].
///
/// **PROVISIONAL.** 30s is a deliberately generous placeholder chosen to sit
/// well clear of a warm handshake (single-digit milliseconds against a local
/// socket) while still bounding the pathological case. It is **not** yet
/// calibrated against a real measurement: the motivating failure is a Windows
/// *cold* start (first launch of an OS session, before GPU/DXGI/DWM bring-up
/// and any Defender first-run scan of `chrome.exe` are paid), which cannot be
/// measured from the macOS/Linux dev boxes this was written on. Re-tune once a
/// cold Windows 11 launch has been timed; prefer raising it over lowering it,
/// since a false timeout costs a whole retried launch while a slow success
/// costs only latency.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// [`CREATE_NEW_PROCESS_GROUP`][1] — spawn Chrome as the root of its own
/// process group so a console `Ctrl+C` is not delivered to it.
///
/// Without this, `Ctrl+C` in a terminal running a zendriver program goes to
/// every process in the console's group, Chrome included: Chrome starts tearing
/// itself down at the same moment our own handler starts an orchestrated
/// shutdown, and the two race. With it, the `Ctrl+C` reaches only our process
/// and Chrome goes down the one way we control — CDP quit, then the job object.
///
/// Declared locally rather than pulled from a `windows`-crate dependency: it is
/// a single stable ABI constant, and the alternative is a heavyweight dep for
/// one `u32`. `std` ORs its own required `CREATE_UNICODE_ENVIRONMENT` into
/// whatever is passed here, so this does not clobber it.
///
/// [1]: https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// A Windows [job object][1] holding the launched Chrome **and every process it
/// spawns**, so the whole tree can be terminated as one unit.
///
/// # Why this exists
///
/// Windows has no parent→child reaping. `close()` tracks exactly one `Child` —
/// the `chrome.exe` that `Command::spawn` returned — but Chrome's renderer, GPU,
/// utility and crashpad-handler processes are spawned *by that chrome.exe*, and
/// `TerminateProcess` against the parent does nothing to them. They survive as
/// orphans that no code path in this crate can ever reach. Unix is spared only
/// because SIGTERM triggers Chrome's own handler, which cascades the shutdown
/// itself.
///
/// A job object is the OS-level fix: processes assigned to a job are joined by
/// every process *they* subsequently spawn, and
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates all of them the moment the
/// last handle to the job closes. That "last handle closes" wording is doing
/// more work than it looks: it holds even when *this* process dies abruptly —
/// a panic, a `SIGKILL`, an end-task from Task Manager — because Windows closes
/// our handles as part of tearing us down. The Chrome tree cannot outlive its
/// owner even when the owner never gets to run cleanup code. That self-healing
/// property is most of the value here, so [`kill_tree`](Self::kill_tree) is an
/// optimization for the orderly path rather than the mechanism itself.
///
/// # Non-Windows
///
/// A zero-sized no-op. Kept as a real (non-`cfg`-gated) field on
/// [`BrowserInner`] rather than a `#[cfg(windows)]` one so that the struct has
/// the same shape on every platform: the ~10 construction sites, the tests
/// among them, then compile identically everywhere, and a macOS `cargo check`
/// still type-checks the plumbing. Only the internals are conditional.
///
/// [1]: https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects
pub(crate) struct ProcessJob {
    /// `Some` only for a Windows `launch()` whose assignment succeeded.
    /// `Mutex` because the kill happens through `&self` (via `Arc<BrowserInner>`)
    /// and has to *take* the job to drop it; `std::sync` because the only
    /// operation is a non-blocking `take()`, never held across an `.await`.
    #[cfg(windows)]
    job: std::sync::Mutex<Option<win32job::Job>>,
}

impl ProcessJob {
    /// A handle that confines nothing: `connect()` (we do not own the process),
    /// every non-Windows platform, and the fallback when confinement fails.
    pub(crate) fn none() -> Self {
        Self {
            #[cfg(windows)]
            job: std::sync::Mutex::new(None),
        }
    }

    /// Confine `child` — and everything it goes on to spawn — to a fresh job
    /// object that kills the lot when its last handle closes.
    ///
    /// **Never fails.** Assignment is legitimately refused in environments we do
    /// not control (an outer job that forbids nesting, some sandboxes and CI
    /// containers), and a browser that cannot be confined is still a perfectly
    /// usable browser. Any error is logged and degrades to [`Self::none`],
    /// which leaves `close()` on exactly the single-PID kill it performed
    /// before this existed — the pre-existing behavior, not a new failure mode.
    /// It must never panic and must never fail `launch()`.
    #[cfg(windows)]
    pub(crate) fn confine(child: &Child) -> Self {
        // `raw_handle` is `None` only once the child has been reaped, which
        // cannot have happened yet — but a launch is not worth panicking over.
        let Some(handle) = child.raw_handle() else {
            warn!(
                "chrome exited before it could be confined to a job object; \
                 falling back to single-process termination"
            );
            return Self::none();
        };

        match Self::try_confine(handle) {
            Ok(job) => {
                debug!("confined chrome to a job object; its process tree will die with it");
                Self {
                    job: std::sync::Mutex::new(Some(job)),
                }
            }
            Err(e) => {
                warn!(
                    error = %e,
                    "could not confine chrome to a job object; falling back to \
                     single-process termination — chrome's renderer/GPU/utility \
                     processes may outlive close()"
                );
                Self::none()
            }
        }
    }

    /// The fallible half of [`Self::confine`], split out so every failure path
    /// funnels through one `warn!` instead of being handled three times.
    ///
    /// Note the ordering: the limit is set *at creation*, before any process is
    /// assigned. Assigning first and setting the limit second would leave a
    /// window in which the job holds Chrome but would not kill it.
    #[cfg(windows)]
    fn try_confine(
        handle: std::os::windows::io::RawHandle,
    ) -> Result<win32job::Job, win32job::JobError> {
        let mut info = win32job::ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        let job = win32job::Job::create_with_limit_info(&info)?;
        // `assign_process` takes the raw `HANDLE` as an `isize`. A pointer →
        // integer cast is safe; no `unsafe` block is needed anywhere here,
        // which is the whole reason `win32job` is preferred over raw FFI in a
        // crate that denies `unsafe_code`.
        job.assign_process(handle as isize)?;
        Ok(job)
    }

    /// No-op stand-in on platforms without job objects, where Chrome's own
    /// SIGTERM handler already cascades the shutdown.
    #[cfg(not(windows))]
    pub(crate) fn confine(_child: &Child) -> Self {
        Self::none()
    }

    /// Terminate every process still in the job, immediately.
    ///
    /// Returns `true` if a job was actually closed, so the caller can tell
    /// "the tree is being killed" from "there is no job; fall back to the
    /// single-PID kill".
    ///
    /// Dropping the job *is* the kill: closing the last handle to a
    /// `KILL_ON_JOB_CLOSE` job is what terminates its members, and there is no
    /// separate "terminate" call to make. Idempotent — a second call finds the
    /// slot empty and reports `false`.
    #[cfg(windows)]
    pub(crate) fn kill_tree(&self) -> bool {
        let taken = self
            .job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();

        match taken {
            Some(job) => {
                // Explicit, because this drop is load-bearing rather than
                // incidental: it is the syscall that kills the tree.
                drop(job);
                true
            }
            None => false,
        }
    }

    /// No-op stand-in; there is never a job to close off Windows.
    ///
    /// Called only from `close()`'s `cfg(not(unix))` branch, so a Unix build
    /// never reaches it. Scoped to `unix` rather than a blanket allow so the
    /// Windows build — where this is load-bearing — still reports it if the
    /// call site is ever lost.
    #[cfg(not(windows))]
    #[cfg_attr(unix, allow(dead_code))]
    pub(crate) fn kill_tree(&self) -> bool {
        false
    }
}

impl std::fmt::Debug for ProcessJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(windows)]
        let held = self
            .job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        #[cfg(not(windows))]
        let held = false;

        f.debug_struct("ProcessJob").field("held", &held).finish()
    }
}

/// The freshly-spawned Chrome process, shared between [`guard_handshake`] and
/// [`finish_connect`].
///
/// Shared rather than moved because ownership has to survive a *dropped*
/// future: [`finish_connect`] installs the child on [`BrowserInner`] only after
/// its CDP round-trips succeed, so when the handshake budget expires mid-flight
/// the guard must still be able to reach the child and kill it. A plain
/// `Option<Child>` moved into the handshake future would vanish with it,
/// leaving the orphan `chrome.exe` this type exists to prevent.
///
/// `std::sync::Mutex` (not tokio's) is deliberate: the only operation is a
/// non-blocking `take()`, never held across an `.await`.
pub(crate) type ChildSlot = Arc<std::sync::Mutex<Option<Child>>>;

/// Run the post-endpoint handshake under `budget`, guaranteeing that a launch
/// which times out leaves no orphan Chrome behind.
///
/// `handshake` is the WS dial + [`finish_connect`] sequence. On expiry the
/// future is dropped (cancelling the in-flight CDP call) and any child still
/// parked in `child_slot` is killed **and reaped** before returning, so the
/// process is gone by the time the caller sees the error rather than whenever
/// tokio's orphan queue next runs.
///
/// The `kill_on_drop(true)` set at spawn stays as a backstop for the narrow
/// window after [`finish_connect`] has moved the child onto `BrowserInner` (the
/// `Arc<BrowserInner>` then drops with the future, and
/// [`Drop for BrowserInner`] relies on `kill_on_drop`). The explicit kill here
/// covers the whole span before that — which is where every CDP round-trip,
/// and therefore every realistic stall, actually lives.
///
/// # Errors
///
/// Returns [`BrowserError::HandshakeTimeout`] when `budget` expires; otherwise
/// passes the handshake's own result through untouched.
pub(crate) async fn guard_handshake<F>(
    budget: Duration,
    child_slot: &ChildSlot,
    handshake: F,
) -> Result<Arc<BrowserInner>, ZendriverError>
where
    F: std::future::Future<Output = Result<Arc<BrowserInner>, ZendriverError>>,
{
    match timeout(budget, handshake).await {
        Ok(res) => res,
        Err(_elapsed) => {
            let orphan = child_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(mut child) = orphan {
                warn!(
                    budget = ?budget,
                    "chrome CDP handshake exceeded its budget; killing the spawned child",
                );
                // `kill()` is start_kill + wait, so the process is reaped
                // before we return — no zombie, no orphan.
                let _ = child.kill().await;
            }
            Err(BrowserError::HandshakeTimeout.into())
        }
    }
}

/// Inputs to [`finish_connect`] — the post-connect handshake shared by
/// [`BrowserBuilder::launch`] (spawn) and [`BrowserBuilder::connect`]
/// (attach). Bundled into a struct to keep the function signature readable
/// (clippy `too_many_arguments`) and to make the spawn-vs-attach differences
/// explicit at the call site.
pub(crate) struct FinishConnect {
    /// The freshly-established transport (already wired with the observer
    /// chain via `connect_with_observers`).
    pub(crate) conn: Connection,
    /// The tab registrar from the observer chain; [`finish_connect`] wires
    /// its weak `BrowserInner` ref.
    pub(crate) registrar: Arc<TabRegistrar>,
    /// How long a new page target's tab may take to be set up: see
    /// [`tab_setup_budget`].
    pub(crate) tab_setup_budget: Duration,
    /// The spawned Chrome process — occupied for `launch`, empty for `connect`
    /// (which attaches to a process it does not own). Taken out of the slot and
    /// installed on [`BrowserInner`] once the handshake succeeds; see
    /// [`ChildSlot`] for why this is shared rather than moved.
    pub(crate) child: ChildSlot,
    /// Windows job object confining the spawned Chrome's whole process tree.
    /// Real only for a Windows `launch()`; [`ProcessJob::none`] for `connect`
    /// (not our process to kill) and on every other platform.
    ///
    /// Owned by this struct — and therefore by the handshake future — until
    /// [`finish_connect`] installs it on [`BrowserInner`], and then by that.
    /// That is deliberate: if the handshake fails or its budget expires,
    /// dropping the future (and so the `BrowserInner`) drops the job, which
    /// kills the entire tree rather than leaking the helpers of a Chrome that
    /// never finished starting.
    pub(crate) job: ProcessJob,
    /// Owned `user_data_dir` tempdir — `Some` only when `launch` allocated one.
    pub(crate) owned_tmp: Option<TempDir>,
    /// Tempdirs for any `.crx` extensions `launch` unzipped. Empty for
    /// `connect` (no process launched) and when no `.crx` was configured.
    pub(crate) extension_dirs: Vec<TempDir>,
    /// `host:port` of the debug endpoint, for [`Tab::inspector_url`].
    pub(crate) debug_host_port: Option<String>,
    /// Full `ws://…/devtools/browser/<id>` endpoint, retained on
    /// [`BrowserInner`] so [`Browser::reconnect`] can re-dial it.
    pub(crate) ws_url: Option<String>,
    /// Whether the resulting handle owns (and must terminate) the process.
    pub(crate) owns_process: bool,
    /// Combined tracker matcher built by `launch` (`None` for `connect` and
    /// when blocking is unconfigured). Stored on `BrowserInner` and installed
    /// on every tab.
    #[cfg(feature = "tracker-blocking")]
    pub(crate) tracker_matcher: Option<std::sync::Arc<crate::HostMatcher>>,
    /// [`BrowserBuilder::proxy_auth`]'s credentials. Stored on
    /// `BrowserInner` and given to every tab in the default context.
    #[cfg(feature = "interception")]
    pub(crate) proxy_auth: Option<crate::proxy::ProxyCredentials>,
}

/// How long [`poll_initial_targets`] waits for Chrome to create its first page target.
///
/// Sized from measurement, not taste: the worst observed banner-to-target gap was ~70 ms on a
/// slow Windows host. Five seconds is ~70x that, which costs nothing on a healthy launch (the
/// first poll returns immediately) and only matters on one that would otherwise have failed.
const INITIAL_TARGET_TIMEOUT: Duration = Duration::from_secs(5);

/// Poll interval while waiting for the first page target. Short enough that a fast browser is
/// delayed by at most one tick, long enough not to spin on the CDP connection.
const INITIAL_TARGET_POLL: Duration = Duration::from_millis(10);

/// `Target.getTargets`, retried until it reports at least one page target or the deadline
/// expires. Other targets don't end the wait: an extension's service worker, for one, can be
/// listed before the first page.
///
/// Returns the last response either way, so the caller's own "no initial page target found"
/// error still fires for a browser that genuinely never creates one — the timeout changes when
/// we give up, not what we conclude.
async fn poll_initial_targets(
    conn: &zendriver_transport::Connection,
) -> Result<serde_json::Value, ZendriverError> {
    let deadline = tokio::time::Instant::now() + INITIAL_TARGET_TIMEOUT;
    let mut last = conn.call_raw("Target.getTargets", json!({}), None).await?;
    loop {
        let has_page = last["targetInfos"]
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t["type"] == "page"));
        if has_page || tokio::time::Instant::now() >= deadline {
            if !has_page {
                warn!(
                    waited = ?INITIAL_TARGET_TIMEOUT,
                    "chrome reported no page target before the deadline; the browser is up but \
                     never created one",
                );
            }
            return Ok(last);
        }
        tokio::time::sleep(INITIAL_TARGET_POLL).await;
        last = conn.call_raw("Target.getTargets", json!({}), None).await?;
    }
}

/// The id of Chrome's default `BrowserContext`, or `None` if no page shows
/// it.
///
/// Chrome 145 and later return it from `Target.getBrowserContexts`. Older
/// Chrome lists there only the contexts that DevTools created, so the
/// default one is the context of the first page in `targets` (the
/// `targetInfos` of `Target.getTargets`) that isn't in that list. If the
/// call fails, it's guessed to be the first page's context.
async fn find_default_context_id(
    conn: &zendriver_transport::Connection,
    targets: &[serde_json::Value],
) -> Option<String> {
    let contexts = conn
        .call_raw("Target.getBrowserContexts", json!({}), None)
        .await;
    if let Err(e) = &contexts {
        warn!(
            error = %e,
            "Target.getBrowserContexts failed; taking the first page's context as the default"
        );
    }
    let contexts = contexts.unwrap_or_default();
    if let Some(id) = contexts["defaultBrowserContextId"].as_str() {
        return Some(id.to_string());
    }
    let created = contexts["browserContextIds"].as_array();
    let created = |id: &str| created.is_some_and(|ids| ids.iter().any(|c| c == id));
    targets
        .iter()
        .filter(|t| t["type"] == "page")
        .filter_map(|t| t["browserContextId"].as_str())
        .find(|id| !created(id))
        .map(str::to_string)
}

/// How long a new page target's tab may take to be set up, when the
/// observer chain on it has `observers` observers, the [`TabRegistrar`]
/// included.
///
/// The chain ends within the transport's [`DEFAULT_OBSERVER_TIMEOUT`] per
/// observer, as the transport detaches the target at an observer that runs
/// out of time, or skips a `BestEffort` one. The rest allows for Chrome's
/// round trips around the chain.
///
/// [`DEFAULT_OBSERVER_TIMEOUT`]: zendriver_transport::DEFAULT_OBSERVER_TIMEOUT
fn tab_setup_budget(observers: usize) -> Duration {
    let observers = u32::try_from(observers).unwrap_or(u32::MAX);
    zendriver_transport::DEFAULT_OBSERVER_TIMEOUT.saturating_mul(observers) + Duration::from_secs(5)
}

/// Run the post-connect CDP handshake and assemble [`BrowserInner`].
///
/// Shared by [`BrowserBuilder::launch`] and [`BrowserBuilder::connect`]: both
/// arrive here with a live [`Connection`] (observer chain already attached)
/// and need the same sequence — discover the main page target, build the
/// `BrowserInner` and wire the registrar to it, enable browser-scoped
/// auto-attach, and wait for the registrar to set up the main tab.
///
/// The only spawn-vs-attach differences are carried in [`FinishConnect`]: the
/// owned `Child` / `TempDir` (present only for `launch`) and the
/// `owns_process` flag.
///
/// # Errors
///
/// Returns [`ZendriverError::Navigation`] if Chrome lists no page target,
/// the errors of [`BrowserInner::wait_for_tab`] for the main tab, and the
/// errors of the CDP calls.
pub(crate) async fn finish_connect(
    args: FinishConnect,
) -> Result<Arc<BrowserInner>, ZendriverError> {
    let FinishConnect {
        conn,
        registrar,
        tab_setup_budget,
        child,
        job,
        owned_tmp,
        extension_dirs,
        debug_host_port,
        ws_url,
        owns_process,
        #[cfg(feature = "tracker-blocking")]
        tracker_matcher,
        #[cfg(feature = "interception")]
        proxy_auth,
    } = args;

    // Discover the initial page target via Target.getTargets.
    //
    // POLLED, not a single call. Chrome prints `DevTools listening on ws://...` as soon as its
    // DevTools server is up, which happens BEFORE it has created the initial page target. A
    // driver that connects on the banner and immediately asks for targets can therefore get an
    // empty list from a perfectly healthy browser, and this used to be a hard error:
    //
    //     browser launch: navigation failed: no initial target found
    //
    // `guard_handshake` does not cover it — that bounds a handshake which HANGS, and this one
    // succeeds and returns nothing.
    //
    // Measured on a Windows 11 box, from the banner to the first page target: Chrome for
    // Testing 146 needed 62-68 ms and stock Chrome 151 needed 28-31 ms, while the single call
    // landed around 15 ms. The slower browser failed 3 launches out of 4; the faster one
    // usually won. Nothing about either browser was unhealthy — the check was simply early.
    //
    // The deadline is generous because the cost of waiting is paid only on a launch that would
    // otherwise have failed outright: a browser that already has its target returns on the
    // first iteration, before any sleep.
    let list = poll_initial_targets(&conn).await?;
    let no_targets = Vec::new();
    let targets = list["targetInfos"].as_array().unwrap_or(&no_targets);
    // The first page target. A target of another type (a worker, say) is no
    // tab to drive.
    let target_id = targets
        .iter()
        .find(|t| t["type"] == "page")
        .and_then(|t| t["targetId"].as_str())
        .ok_or_else(|| ZendriverError::Navigation("no initial page target found".into()))?
        .to_string();
    let default_context_id = find_default_context_id(&conn, targets).await;

    // Every *other* page target is a window we are not driving. Chrome opens
    // some on its own (a Windows first-run window, a `chrome://newtab/`), and
    // `.find()`-ing one target used to silently discard the rest: invisible to
    // `Browser::tabs()`, and closed by nothing — `close()` only ever killed the
    // one tracked PID. Collect them now, and sweep them before auto-attach,
    // which would set each of them up as a tab.
    //
    // Only for a Chrome we spawned. On the `connect` path those extra pages are
    // the user's own tabs in their own browser; closing them would be
    // destructive and is emphatically not ours to do: they are set up as tabs
    // instead, except Chrome's own pages, which the registrar leaves out.
    // Non-page targets (workers, etc.) are never swept — they are not windows.
    let others = targets
        .iter()
        .filter(|t| t["type"] == "page" && t["targetId"] != target_id.as_str());
    let mut strays = Vec::new();
    let mut user_tabs = Vec::new();
    for page in others {
        let Some(id) = page["targetId"].as_str() else {
            continue;
        };
        if owns_process {
            strays.push(id.to_string());
        } else if !is_chrome_page(page["url"].as_str().unwrap_or_default()) {
            user_tabs.push(id.to_string());
        }
    }

    // The registrar needs the `BrowserInner` to set up any tab, the main tab
    // included, so it's built (without its main tab) and wired before
    // auto-attach. From here on, a failure drops it, which shuts the
    // connection down.
    let inner = Arc::new(BrowserInner {
        conn,
        main_target_id: target_id.clone(),
        main_tab: OnceLock::new(),
        tab_setup_budget,
        default_context_id,
        download_behaviors: Default::default(),
        #[cfg(feature = "expect")]
        downloads: Default::default(),
        // The child is moved in only at the end, once the handshake has
        // succeeded: until then `guard_handshake` owns the cleanup, and if
        // the budget expires, the child is still in the slot and gets killed
        // there.
        child: tokio::sync::Mutex::new(None),
        // From here on, this `BrowserInner` holds the job. When the
        // handshake fails or runs out of time, the `BrowserInner` drops with
        // the handshake future (or a little later, if a registrar run on a
        // target still holds it), and so does the job, which kills the whole
        // Chrome tree.
        job,
        _user_data: owned_tmp,
        _extension_dirs: extension_dirs,
        owns_process,
        tabs: tokio::sync::RwLock::new(HashMap::new()),
        debug_host_port,
        ws_url,
        tabs_changed: tokio::sync::Notify::new(),
        #[cfg(feature = "interception")]
        context_proxy_auth: tokio::sync::Mutex::new(HashMap::new()),
        #[cfg(feature = "tracker-blocking")]
        tracker_matcher,
        #[cfg(feature = "interception")]
        proxy_auth,
    });
    registrar.set_browser(Arc::downgrade(&inner));

    // Best-effort: a stray we cannot close is worth a warning, not a failed
    // launch — the caller has a perfectly usable browser either way.
    for stray in strays {
        match inner
            .conn
            .call_raw("Target.closeTarget", json!({ "targetId": stray }), None)
            .await
        {
            Ok(_) => debug!(target_id = %stray, "closed stray page target at connect"),
            Err(e) => {
                warn!(target_id = %stray, error = %e, "could not close stray page target");
            }
        }
    }

    // Enable auto-attach with debugger-pause. Sent at browser scope (no
    // session_id), so Chrome attaches every page target that exists (the main
    // target included; not paused, as they're running already) before it
    // replies, and every page target that appears later (paused until the
    // observer chain on it has run). The observer chain runs once on each,
    // and its last observer, the registrar, sets up each one's tab.
    let mut main_events = inner.tab_setup_events();
    let user_tabs: Vec<_> = user_tabs
        .into_iter()
        .map(|id| (id, inner.tab_setup_events()))
        .collect();
    inner
        .conn
        .call_raw("Target.setAutoAttach", auto_attach_params(), None)
        .await?;
    let main_tab = inner.wait_for_tab(&mut main_events, &target_id).await?;
    drop(main_events);
    let unset = inner.main_tab.set(main_tab);
    assert!(unset.is_ok(), "only finish_connect sets the main tab");

    // On `connect`, the user's other tabs, which are set up meanwhile, so
    // that `Browser::tabs` lists them once `connect` returns. A tab that
    // isn't set up (it closed, say) is only logged; a connection that ends
    // fails `connect`.
    let inner_ref = &inner;
    let waits = user_tabs.into_iter().map(|(id, mut events)| async move {
        match inner_ref.wait_for_tab(&mut events, &id).await {
            Ok(_) => Ok(()),
            Err(ZendriverError::TabSetup { reason, .. }) => {
                warn!(target_id = %id, reason, "a tab open at connect was not set up");
                Ok(())
            }
            Err(e) => Err(e),
        }
    });
    for waited in futures::future::join_all(waits).await {
        waited?;
    }

    let child = child
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    *inner.child.lock().await = child;
    Ok(inner)
}

/// `body` decoded from chunked transfer encoding, once its last (empty)
/// chunk is in; `None` before then, or if the framing is malformed.
fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&body[..line_end]).ok()?;
        // A chunk size may carry `;extensions`.
        let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
        if size == 0 {
            return Some(out);
        }
        let rest = &body[line_end + 2..];
        out.extend_from_slice(rest.get(..size)?);
        body = rest.get(size..)?.strip_prefix(b"\r\n")?;
    }
}

/// The body of the HTTP response that starts `buf`, once all of it is in
/// `buf`: its `Content-Length` bytes, or its chunks up to the last one
/// under `Transfer-Encoding: chunked`. `None` while more is needed, and
/// when neither header says where the body ends (then it ends when the
/// server closes the connection).
fn complete_body(buf: &[u8]) -> Option<Vec<u8>> {
    let header_end = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let headers = String::from_utf8_lossy(&buf[..header_end]);
    let header = |name: &str| {
        headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    let body = &buf[header_end..];
    if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        return dechunk(body);
    }
    let len: usize = header("content-length")?.parse().ok()?;
    body.get(..len).map(<[u8]>::to_vec)
}

/// `endpoint` as an error shows it: a URL without its user info, query and
/// fragment, which may hold secrets (a password, a token).
fn shown_endpoint(endpoint: &str) -> String {
    let Ok(mut url) = url::Url::parse(endpoint) else {
        return endpoint.to_string();
    };
    let secret = !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some();
    if !secret {
        return endpoint.to_string();
    }
    // Both fail only for a URL that can't have user info.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.into()
}

/// A [`BrowserError::ConnectEndpoint`] for `endpoint`, saying `reason`.
fn endpoint_error(endpoint: &str, reason: impl Into<String>) -> ZendriverError {
    BrowserError::ConnectEndpoint {
        endpoint: shown_endpoint(endpoint),
        reason: reason.into(),
    }
    .into()
}

/// At most the first 200 characters of `text`, for an error message.
fn excerpt(text: &str) -> String {
    const MAX: usize = 200;
    let text = text.trim();
    match text.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// The `webSocketDebuggerUrl` in `raw`, the whole HTTP/1.x reply to
/// `GET /json/version` (as much of it as arrived before the connection
/// closed, or until its body was complete).
///
/// # Errors
///
/// Why there is none, to put in a [`BrowserError::ConnectEndpoint`]: the
/// headers never ended, the status isn't `200`, or the body isn't JSON with
/// a string `webSocketDebuggerUrl`.
fn parse_ws_from_json_version(raw: &[u8]) -> Result<String, String> {
    let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        let reply = String::from_utf8_lossy(raw);
        return Err(format!(
            "the reply to GET /json/version ended before its headers did: {}",
            excerpt(&reply)
        ));
    };
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let status = head.lines().next().unwrap_or_default();
    // Without a `Content-Length` or chunks, the body ended at the close.
    let body = complete_body(raw).unwrap_or_else(|| raw[head_end + 4..].to_vec());
    let body = String::from_utf8_lossy(&body);
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(format!(
            "GET /json/version got `{status}`: {}",
            excerpt(&body)
        ));
    }
    let json: serde_json::Value = serde_json::from_str(body.trim()).map_err(|e| {
        format!(
            "the reply to GET /json/version isn't JSON ({e}): {}",
            excerpt(&body)
        )
    })?;
    json["webSocketDebuggerUrl"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "the reply to GET /json/version has no webSocketDebuggerUrl string: {}",
                excerpt(&body)
            )
        })
}

/// Resolve a `webSocketDebuggerUrl` from a DevTools HTTP base `url` (the
/// parsed `endpoint`, whose scheme is `http`) by issuing a minimal
/// `GET /json/version` over a raw [`tokio::net::TcpStream`].
///
/// Hand-rolled (HTTP/1.1, read headers then the body they delimit, parse the
/// JSON body) so the always-on dependency set does not grow an HTTP client —
/// `connect`'s `ws://` path needs no HTTP at all, and the `fetcher`-gated
/// `reqwest` must not leak into the default build. Mirrors nodriver /
/// zendriver-py, which read the same `webSocketDebuggerUrl` field.
///
/// Chrome's DevTools HTTP server never answers HTTP/1.0, and keeps an
/// HTTP/1.1 connection open after the response whatever `Connection` says,
/// so the body is delimited by its `Content-Length` (or, through a proxy,
/// its chunks), not by the close. It refuses a `Host` that isn't an IP
/// address or `localhost`, so for any other host name the request names the
/// address dialled instead.
///
/// # Errors
///
/// [`BrowserError::ConnectEndpoint`] when `url` has no host, the TCP
/// round-trip fails, or the reply has no `webSocketDebuggerUrl` (see
/// [`parse_ws_from_json_version`]); [`BrowserError::WsTimeout`] when it
/// takes longer than [`JSON_VERSION_TIMEOUT`].
async fn resolve_ws_from_http(endpoint: &str, url: &url::Url) -> Result<String, ZendriverError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    // The address to dial: an IPv6 host without the brackets the URL has.
    let host = match url.host() {
        Some(url::Host::Domain(domain)) => domain.to_string(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        None => return Err(endpoint_error(endpoint, "it has no host")),
    };
    let port = url.port_or_known_default().unwrap_or(80);
    // The `Host` header as the URL spells it, brackets included.
    let authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let failed = |what: &str, e: std::io::Error| endpoint_error(endpoint, format!("{what}: {e}"));

    let response = timeout(JSON_VERSION_TIMEOUT, async {
        let mut stream = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| failed(&format!("connecting to port {port} of {host} failed"), e))?;
        let host_header = match url.host() {
            Some(url::Host::Domain(domain)) if !domain.eq_ignore_ascii_case("localhost") => stream
                .peer_addr()
                .map_err(|e| failed("reading the dialled address failed", e))?
                .to_string(),
            _ => authority.to_string(),
        };
        let req = format!(
            "GET /json/version HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| failed("sending GET /json/version failed", e))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while complete_body(&buf).is_none() {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| failed("reading the reply to GET /json/version failed", e))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok::<Vec<u8>, ZendriverError>(buf)
    })
    .await
    .map_err(|_| BrowserError::WsTimeout)??;

    parse_ws_from_json_version(&response).map_err(|reason| endpoint_error(endpoint, reason))
}

/// The browser WebSocket URL that `connect`'s `endpoint` names: a `ws://`
/// or `wss://` endpoint is one, and an `http://` one is asked for it
/// ([`resolve_ws_from_http`]). The scheme is matched in any case.
///
/// # Errors
///
/// [`BrowserError::ConnectEndpoint`] when `endpoint` isn't a URL or has
/// another scheme (`https` included: Chrome's DevTools HTTP server has no
/// TLS), and what [`resolve_ws_from_http`] returns.
pub(crate) async fn resolve_ws_url(endpoint: &str) -> Result<String, ZendriverError> {
    let url = url::Url::parse(endpoint)
        .map_err(|e| endpoint_error(endpoint, format!("it isn't a URL ({e})")))?;
    match url.scheme() {
        "ws" | "wss" => Ok(url.into()),
        "http" => resolve_ws_from_http(endpoint, &url).await,
        "https" => Err(endpoint_error(
            endpoint,
            "Chrome's DevTools HTTP server has no TLS, so use http://",
        )),
        other => Err(endpoint_error(
            endpoint,
            format!("its scheme is {other}; connect takes ws, wss or http"),
        )),
    }
}

/// The improved copy of Chrome to launch in place of `exe`; see
/// [`BrowserBuilder::improve_chrome_binary`].
///
/// # Errors
/// [`BrowserError::ImproveChromeBinary`] when zendriver can't improve it.
async fn improved_executable(exe: PathBuf) -> Result<PathBuf, BrowserError> {
    #[cfg(target_os = "linux")]
    {
        // Reading and scanning a 300 MB executable takes a while.
        let executable = exe.clone();
        tokio::task::spawn_blocking(move || crate::improve_binary::improved_chrome(&executable))
            .await
            .map_err(|e| BrowserError::ImproveChromeBinary {
                executable: exe,
                reason: e.to_string(),
            })?
    }
    #[cfg(not(target_os = "linux"))]
    Err(BrowserError::ImproveChromeBinary {
        executable: exe,
        reason: "only Linux's Chrome can be improved so far".into(),
    })
}

/// Resolve every entry in `extensions` to an unpacked-extension *directory*,
/// in place, returning the tempdirs that back any unzipped `.crx` archives.
///
/// `--load-extension` only accepts directories, so a `.crx` file is unzipped
/// into a fresh [`TempDir`] and the slot is rewritten to that directory.
/// Entries that are already directories pass through unchanged. The returned
/// tempdirs MUST be kept alive for as long as Chrome runs (they are parked on
/// [`BrowserInner`]); dropping one deletes the extracted extension out from
/// under the running browser.
///
/// A `.crx` is a ZIP with a short binary header (magic `Cr24` + version +
/// signature lengths) prepended; we locate the embedded ZIP by scanning for
/// the local-file-header magic (`PK\x03\x04`) and unzip from there, so both
/// CRX2 and CRX3 layouts work without parsing the header fields.
///
/// # Errors
///
/// Returns [`BrowserError::ExtensionLoad`] when a configured path does not
/// exist, when a `.crx` cannot be read / contains no ZIP payload / fails to
/// unzip, or when an entry is neither a directory nor a `.crx` file.
async fn resolve_extension_dirs(
    extensions: &mut [PathBuf],
) -> Result<Vec<TempDir>, ZendriverError> {
    let mut tempdirs = Vec::new();
    for slot in extensions.iter_mut() {
        if slot.is_dir() {
            continue;
        }
        let is_crx = slot
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("crx"));
        if !is_crx {
            return Err(BrowserError::ExtensionLoad {
                path: slot.clone(),
                reason: if slot.exists() {
                    "extension path is neither a directory nor a .crx file".into()
                } else {
                    "extension path does not exist".into()
                },
            }
            .into());
        }
        let (dir, td) = unzip_crx(slot).await?;
        *slot = dir;
        tempdirs.push(td);
    }
    Ok(tempdirs)
}

/// Unzip a single `.crx` at `crx_path` into a fresh [`TempDir`], returning the
/// extracted directory path alongside the owning tempdir handle.
///
/// The blocking ZIP walk runs on [`tokio::task::spawn_blocking`]. A hostile
/// `.crx` can't escape the tempdir: `zip`'s `enclosed_name` re-roots an
/// absolute entry path and resolves `..` lexically (refusing a `..` that
/// climbs above the archive root), and on Unix symlink entries are refused.
async fn unzip_crx(crx_path: &Path) -> Result<(PathBuf, TempDir), ZendriverError> {
    let crx_path = crx_path.to_path_buf();
    let td = tempfile::Builder::new()
        .prefix("zendriver-ext-")
        .tempdir()
        .map_err(BrowserError::SpawnFailed)?;
    let dest = td.path().to_path_buf();
    let dest_for_blocking = dest.clone();
    let crx_for_blocking = crx_path.clone();

    tokio::task::spawn_blocking(move || unzip_crx_blocking(&crx_for_blocking, &dest_for_blocking))
        .await
        .map_err(|e| BrowserError::ExtensionLoad {
            path: crx_path.clone(),
            reason: format!("unzip task join error: {e}"),
        })??;

    Ok((dest, td))
}

/// Synchronous `.crx` → directory unzip body (runs on a blocking thread).
fn unzip_crx_blocking(crx_path: &Path, dest_dir: &Path) -> Result<(), ZendriverError> {
    use std::io::Cursor;

    let bytes = std::fs::read(crx_path).map_err(|e| BrowserError::ExtensionLoad {
        path: crx_path.to_path_buf(),
        reason: format!("read failed: {e}"),
    })?;
    // A `.crx` prepends a binary header before the ZIP. Find the first ZIP
    // local-file-header signature (`PK\x03\x04`) and treat everything from
    // there as the archive. A bare `.zip` (no CRX header) also works since the
    // signature is at offset 0.
    let zip_start = bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4B, 0x03, 0x04])
        .ok_or_else(|| BrowserError::ExtensionLoad {
            path: crx_path.to_path_buf(),
            reason: "no ZIP payload found in .crx".into(),
        })?;
    let mut archive = zip::ZipArchive::new(Cursor::new(&bytes[zip_start..])).map_err(|e| {
        BrowserError::ExtensionLoad {
            path: crx_path.to_path_buf(),
            reason: format!("not a valid ZIP: {e}"),
        }
    })?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| BrowserError::ExtensionLoad {
                path: crx_path.to_path_buf(),
                reason: format!("zip entry {i}: {e}"),
            })?;
        // `enclosed_name` re-roots an absolute path and resolves `..`
        // lexically, and refuses what it cannot place inside `dest_dir` (a
        // `..` that climbs above the archive root, for one).
        let Some(rel_path) = entry.enclosed_name() else {
            return Err(BrowserError::ExtensionLoad {
                path: crx_path.to_path_buf(),
                reason: format!(
                    "zip entry has unsafe path: {}",
                    String::from_utf8_lossy(entry.name_raw())
                ),
            }
            .into());
        };
        // Refuse symlink entries — the primary zip-slip follow-on vector.
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            const S_IFMT: u32 = 0o170_000;
            const S_IFLNK: u32 = 0o120_000;
            if mode & S_IFMT == S_IFLNK {
                return Err(BrowserError::ExtensionLoad {
                    path: crx_path.to_path_buf(),
                    reason: format!("zip entry {rel_path:?} is a symlink; refusing"),
                }
                .into());
            }
        }
        let out_path = dest_dir.join(&rel_path);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| BrowserError::ExtensionLoad {
                path: crx_path.to_path_buf(),
                reason: format!("mkdir {out_path:?}: {e}"),
            })?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| BrowserError::ExtensionLoad {
                path: crx_path.to_path_buf(),
                reason: format!("mkdir {parent:?}: {e}"),
            })?;
        }
        let mut out =
            std::fs::File::create(&out_path).map_err(|e| BrowserError::ExtensionLoad {
                path: crx_path.to_path_buf(),
                reason: format!("create {out_path:?}: {e}"),
            })?;
        std::io::copy(&mut entry, &mut out).map_err(|e| BrowserError::ExtensionLoad {
            path: crx_path.to_path_buf(),
            reason: format!("write {out_path:?}: {e}"),
        })?;
    }
    Ok(())
}

impl BrowserBuilder {
    /// Spawn Chrome and attach. Returns once the main tab is bound.
    ///
    /// When a [`StealthProfile`] is set (the default), this:
    /// 1. Resolves a [`zendriver_stealth::Fingerprint`] from the resolved
    ///    Chrome executable.
    /// 2. Adds the profile's [`StealthObserver`] to the observer chain (see
    ///    [`BrowserBuilder::observer`] for the chain's order).
    /// 3. Appends the profile's stealth flags to the launch argv, and, for a
    ///    headless launch, its screen switches (see
    ///    [`StealthProfile::native`]); and starts Chrome with the language
    ///    list that a persona or the profile configures (`--accept-lang`)
    ///    and, on Unix, in their timezone (`TZ`; see
    ///    [`BrowserBuilder::env`]).
    /// 4. Sends `Target.setAutoAttach { waitForDebuggerOnStart: true }` at
    ///    browser scope so the actor can route pauses through observers
    ///    before any page script runs.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Navigation`] when the URL given to
    /// [`Self::proxy`] doesn't parse (before anything starts),
    /// [`ZendriverError::Browser`] when Chrome can't be discovered
    /// or spawned, [`ZendriverError::Stealth`] when fingerprint resolution
    /// fails or the configured screen is one that headless Chrome can't take
    /// (see [`StealthObserver::headless_flags`]),
    /// [`ZendriverError::Transport`] when the WebSocket attach times out, and
    /// [`ZendriverError::TabSetup`] when the main tab isn't set up (see that
    /// variant for when).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder().launch().await?;
    /// # browser.close().await?;
    /// # Ok(()) }
    /// ```
    pub async fn launch(mut self) -> Result<Browser, ZendriverError> {
        self.check_proxy()?;

        // 1. Resolve Chrome executable.
        // Precedence: explicit `.executable(...)` > `CHROME_BIN` env var >
        // per-channel platform discovery. The env-var hop lets CI (and local
        // devs pointing at Canary / a downloaded Chrome-for-Testing build)
        // override the discovery path without code changes. The configured
        // `channel` (default `Auto`) only steers the final discovery step.
        let mut exe = match self.executable.clone() {
            Some(p) => p,
            None => match std::env::var("CHROME_BIN").ok().filter(|s| !s.is_empty()) {
                Some(p) => PathBuf::from(p),
                None => find_chrome_executable_for_channel(self.channel)?,
            },
        };
        if self.improve_chrome_binary {
            exe = improved_executable(exe).await?;
        }

        // 1b. Resolve extensions: unzip any `.crx` into a tempdir and rewrite
        // `self.extensions` to the resolved unpacked-directory paths so
        // `build_flags` emits `--load-extension=<dir,…>`. Directory entries
        // pass through untouched. The returned tempdirs are handed to
        // `BrowserInner` below so the extracted dirs outlive Chrome.
        let extension_dirs = resolve_extension_dirs(&mut self.extensions).await?;

        // 2. Resolve the per-tab InputProfile. When `.input_profile(..)` was
        // not called this follows the active `StealthProfile`'s timing
        // (`Spoofed` → humanized `spoofed()`, `Native`/`Off` → `native()`); an
        // explicit `.input_profile(..)` decouples input timing from the stealth
        // selection (see `resolved_input_profile`). Cached on the
        // `TabRegistrar` so it can build fresh per-Tab controllers without
        // re-resolving the profile each time.
        let input_profile = self.resolved_input_profile();

        // 3. Build the `TabRegistrar` observer. Holds a `OnceLock` for the
        // `Weak<BrowserInner>` that `finish_connect` wires — observers must
        // be passed to `connect_with_observers` before the `BrowserInner`
        // exists, so the weak ref is filled in later. Retained here so
        // `finish_connect` can `set_browser`.
        let registrar = Arc::new(TabRegistrar::new(input_profile));

        // 4. Resolve fingerprint + build observer chain + profile flags.
        // Chain order (see `assemble_observer_chain`): stealth → user-supplied
        // observers → force-open-shadow-roots → tab registrar LAST, the
        // ready barrier.
        let mut timezone = None;
        let (stealth_obs, extra_flags): (Option<Arc<dyn TargetObserver>>, Vec<String>) =
            if let Some(ref profile) = self.stealth {
                // BrowserBuilder is the authority: when it set a backend, it
                // overrides whatever the profile carried, so the argv can
                // never contain two conflicting `--use-angle=` values.
                let profile = match self.gpu_backend {
                    Some(backend) => profile.clone().gpu_backend(backend),
                    None => profile.clone(),
                };
                let fp = profile.resolve_fingerprint(&exe, &self.env)?;
                // Fill the language and the timezone from the geo resolver
                // (if `.geo_auto()` / `.geo_resolver(..)` set one), before
                // `resolved_persona()` reads `persona_overlay`. Fail-soft,
                // and a no-op when both are already set.
                #[cfg(feature = "geo")]
                self.apply_geo_overlay(&fp).await;
                let observer =
                    StealthObserver::with_persona(profile.clone(), fp, self.resolved_persona()?);
                let mut flags = profile.build_flags();
                flags.extend(self.headless_stealth_flags(&observer, &flags)?);
                flags.extend(self.stealth_language_flag(&observer, &flags));
                timezone = observer.timezone().map(str::to_owned);
                (Some(Arc::new(observer)), flags)
            } else {
                (None, Vec::new())
            };
        let observers = assemble_observer_chain(
            stealth_obs,
            &self.extra_observers,
            self.force_open_shadow_roots,
            registrar.clone(),
        );

        // 5. Allocate user_data_dir (or use a TempDir we keep alive until shutdown).
        let (user_data_path, owned_tmp) = match self.user_data_dir.clone() {
            Some(p) => (p, None),
            None => {
                let td = tempfile::Builder::new()
                    .prefix("zendriver-")
                    .tempdir()
                    .map_err(BrowserError::SpawnFailed)?;
                (td.path().to_path_buf(), Some(td))
            }
        };

        // Write Chrome profile preferences (popup suppression for owned temp
        // profiles; explicit user prefs always). Best-effort — see preferences.rs.
        crate::preferences::write_preferences(
            &user_data_path,
            owned_tmp.is_some(),
            &self.preferences,
        );

        // The ANGLE backend flags are emitted by `build_flags` already, and
        // the stealth profile emits them too when it carries a backend.
        // Chrome would accept both, but two conflicting `--use-angle=` values
        // in the argv are a debugging trap, so `launch_flags` drops the
        // repeats of that pair. It also merges the feature switches. Every
        // other flag of the profile is appended as it is, also one that
        // `build_flags` passes too, like `--no-first-run`.
        let mut flags = self.launch_flags(&user_data_path, extra_flags);
        // CI-friendly defaults: when running under CI (the runner sets
        // `CI=true`), Chrome's user-namespace sandbox refuses to start
        // because the GitHub-Actions / Docker container runs as root,
        // and the small /dev/shm in the container OOMs the renderer on
        // real workloads. Auto-add `--no-sandbox` and
        // `--disable-dev-shm-usage` unless the caller already supplied
        // them (so explicit user opt-in still wins).
        if std::env::var("CI").is_ok() {
            for needed in ["--no-sandbox", "--disable-dev-shm-usage"] {
                if !flags.iter().any(|f| f == needed) {
                    flags.push(needed.into());
                }
            }
        }
        info!(executable = %exe.display(), "launching chrome");

        // Drop any `DevToolsActivePort` left behind by a previous run before we
        // spawn. The default `user_data_dir` is a fresh tempdir so there is
        // nothing to find, but a caller-supplied dir can carry a stale file
        // naming a long-dead port — which the poll below would otherwise
        // resolve instantly and hand us an endpoint that dials nothing.
        let _ = std::fs::remove_file(user_data_path.join(DEVTOOLS_ACTIVE_PORT_FILE));

        // 6. Spawn chrome + parse WS URL.
        let mut cmd = Command::new(&exe);
        cmd.args(&flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in self.chrome_env(timezone.as_deref()) {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }

        // Take Chrome out of our console's Ctrl+C group, so an interactive
        // Ctrl+C cannot signal it behind our back and race the orchestrated
        // shutdown in `close()`. See [`CREATE_NEW_PROCESS_GROUP`].
        //
        // `creation_flags` here is tokio's own inherent method on its
        // `Command`, so no `std::os::windows::process::CommandExt` import is
        // needed (importing it is an unused-import warning, not a no-op).
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);

        let mut child = cmd.spawn().map_err(BrowserError::SpawnFailed)?;

        // Confine Chrome's whole process tree to a job object, immediately —
        // before its first `.await`, so nothing can be scheduled between the
        // spawn and the assignment.
        //
        // Job membership is inherited by processes spawned *after* assignment,
        // which is every Chrome helper that matters: chrome.exe has to complete
        // a good deal of startup before it forks its first crashpad/GPU child,
        // and this runs within microseconds of the spawn returning.
        //
        // `CREATE_SUSPENDED` + assign-before-resume would close that window
        // formally, and it was considered and rejected: resuming demands the
        // main *thread* handle, which neither `std` nor `tokio`'s `Command`
        // exposes. Recovering it means a ToolHelp thread snapshot plus
        // `OpenThread`/`ResumeThread` — raw FFI well past what `win32job`
        // covers, in a crate that denies `unsafe_code`, to close a race whose
        // realistic width is a few instructions. Not a trade worth making. It
        // is *not* the stderr readiness path that blocks this; that would
        // survive a suspended start.
        //
        // Never fails: see [`ProcessJob::confine`].
        let job = ProcessJob::confine(&child);

        // Read stderr line-by-line until we see the DevTools URL.
        let stderr = child.stderr.take().ok_or(BrowserError::DevtoolsParse)?;
        let mut lines = BufReader::new(stderr).lines();

        // Race two independent sources for the endpoint, inside one
        // `WS_ENDPOINT_TIMEOUT` budget; first to resolve wins.
        //
        // Reading the `DevTools listening on` line off *this* child's piped
        // stderr is the historical path and stays primary. But it couples
        // "learn the debug port" to "this exact process writes to the pipe we
        // handed it", which is a stronger assumption than it looks on Windows.
        // `DevToolsActivePort` is Chrome's own record of the port it bound and
        // does not depend on the pipe at all.
        //
        // Deliberately additive: an stderr EOF still fails fast with
        // `DevtoolsParse` exactly as before (a closed pipe means the child
        // exited — a bad flag, a profile lock — and no port file is coming), so
        // a genuinely failed launch does not start waiting out the budget. The
        // poll can only ever win *earlier*; it never delays a failure.
        let ws_url = timeout(WS_ENDPOINT_TIMEOUT, async {
            tokio::select! {
                res = async {
                    while let Ok(Some(line)) = lines.next_line().await {
                        debug!(line = %line, "chrome stderr");
                        if let Some(url) = parse_devtools_line(&line) {
                            return Ok::<String, ZendriverError>(url);
                        }
                    }
                    Err(BrowserError::DevtoolsParse.into())
                } => res,
                url = poll_devtools_active_port(&user_data_path) => {
                    debug!(ws_url = %url, "resolved endpoint from DevToolsActivePort");
                    Ok(url)
                }
            }
        })
        .await
        .map_err(|_| launch_timeout_error(self.effective_gpu_backend()))??;

        // 7–12. WS dial + shared post-connect handshake (main-tab discovery,
        // BrowserInner construction, registrar wiring, auto-attach, the main
        // tab's setup).
        // Identical for spawn (`launch`) and attach (`connect`); the only
        // differences are the owned `Child` / `TempDir` we hand it and the
        // `owns_process` flag (true here — we spawned Chrome).
        #[cfg(feature = "tracker-blocking")]
        let tracker_matcher = self.build_tracker_matcher().await?;

        // Everything from here to a live `BrowserInner` runs under a single
        // budget. `WS_ENDPOINT_TIMEOUT` above only guards Chrome *advertising*
        // its endpoint; the dial and the CDP round-trips that follow used to be
        // unbounded, so a Chrome that came up but never answered CDP hung
        // `launch()` forever. `guard_handshake` bounds them and kills the
        // child we spawned on expiry, so a failed launch is retryable and
        // leaves no orphan `chrome.exe`.
        let child_slot: ChildSlot = Arc::new(std::sync::Mutex::new(Some(child)));
        // The main tab's setup gets its own budget on top, so that a long
        // observer chain fails as such, not as a handshake timeout.
        let tab_setup_budget = tab_setup_budget(observers.len());
        let budget = HANDSHAKE_TIMEOUT + tab_setup_budget;
        let inner = guard_handshake(budget, &child_slot, async {
            debug!(ws_url = %ws_url, "connecting to chrome");
            let conn = zendriver_transport::connect_with_observers(&ws_url, observers).await?;
            finish_connect(FinishConnect {
                conn,
                registrar,
                tab_setup_budget,
                child: child_slot.clone(),
                job,
                owned_tmp,
                extension_dirs,
                debug_host_port: debug_host_port_from_ws(&ws_url),
                ws_url: Some(ws_url.clone()),
                owns_process: true,
                #[cfg(feature = "tracker-blocking")]
                tracker_matcher,
                #[cfg(feature = "interception")]
                proxy_auth: self.proxy_auth.clone().map(Into::into),
            })
            .await
        })
        .await?;

        // 12b. `GpuBackend::Native` promises a hardware-accelerated surface,
        // so confirm Chrome actually built one before handing the caller a
        // browser. Chrome starting is NOT that confirmation: on a GPU-less
        // Ubuntu 24 VM, Chrome 150 launched fine under `Native` and then
        // returned `null` from both `canvas.getContext('webgl')` and
        // `getContext('webgl2')` — a browser strictly *more* detectable than
        // the default, and one the stealth WebGL patch cannot repair (it
        // patches prototypes; there is no context to patch).
        //
        // Only `Native` is checked: it is the one backend that claims
        // hardware. `Disabled`/`SwiftShader` promise software and deliver it.
        if self.effective_gpu_backend() == GpuBackend::Native
            && !native_webgl_is_hardware_accelerated(&inner.conn).await
        {
            warn!(
                "chrome came up without hardware-accelerated WebGL despite \
                 gpu_backend(GpuBackend::Native); failing the launch",
            );
            // Terminate the Chrome we spawned — a failed launch must not leak
            // a process. `Browser::close` is the same orchestrated shutdown a
            // caller performs (`Browser.close` round-trip, then kill the child
            // and, on Windows, its job tree).
            let _ = Browser { inner }.close().await;
            // No fallback to SwiftShader: switching backends silently would
            // serve a software rasterizer's values under a "native" label,
            // exactly the incoherent fingerprint that naming a backend exists
            // to avoid. The caller decides.
            return Err(BrowserError::GpuBackendUnavailable.into());
        }

        // 13. If a custom downloads_dir was set, send the default context's
        // downloads (current tabs and future ones) into it. See
        // cdpdriver/zendriver#88.
        if let Some(dir) = self.downloads_dir.clone() {
            let mode = crate::download_behavior::DownloadMode::Directory(dir);
            inner
                .download_behaviors
                .set(&inner.conn, None, mode)
                .await?;
        }

        Ok(Browser { inner })
    }

    /// Attach to an already-running Chrome debug session instead of spawning
    /// a new process.
    ///
    /// `endpoint` is detected by scheme:
    /// - `ws://…` / `wss://…` — used directly as the DevTools browser
    ///   WebSocket URL (the `webSocketDebuggerUrl` Chrome prints to stderr as
    ///   `DevTools listening on …`).
    /// - `http://host:port` — a DevTools HTTP base; `connect` performs
    ///   `GET /json/version` on that host and port (ignoring any path) and
    ///   reads `webSocketDebuggerUrl` from the JSON body (matching nodriver /
    ///   zendriver-py). An IPv6 host goes
    ///   in brackets: `http://[::1]:9222`. `https://` is rejected: Chrome's
    ///   DevTools HTTP server speaks plain HTTP only.
    ///
    /// The connected [`Browser`] does **not** own the Chrome process: its
    /// [`Browser::close`] shuts down only the transport, and dropping it does
    /// **not** terminate Chrome. Use this to drive a long-lived browser you
    /// started elsewhere.
    ///
    /// `.stealth(profile)` and `.observer(..)` still apply, to the tabs
    /// already open when you connect as well as to every page opened later:
    /// the browser-wide `Target.setAutoAttach { flatten: true }` attaches
    /// both, and the observer chain runs on each. In a tab that was already
    /// open, the current document has run its scripts already, so only what
    /// an observer does at once, or registers for the next document, takes
    /// effect there. `connect` sets up each open tab as a [`Tab`], except
    /// Chrome's own pages (such as `chrome://newtab/`) other than the main
    /// tab's, and returns once they are set up, so that [`Browser::tabs`]
    /// lists them; a tab that isn't set up (it closed meanwhile, say) is only
    /// logged. The first page that Chrome lists is the main tab.
    ///
    /// The spawn-only builder fields — [`BrowserBuilder::executable`],
    /// [`BrowserBuilder::user_data_dir`], [`BrowserBuilder::downloads_dir`],
    /// [`BrowserBuilder::env`], [`BrowserBuilder::env_remove`], and any
    /// launch flags ([`BrowserBuilder::arg`] / headless / sandbox / channel /
    /// lang / user-agent) — are **ignored** on the connect path, since no
    /// process is launched. So are the stealth profile's own launch flags
    /// ([`StealthProfile::build_flags`]): the Chrome you connect to hides
    /// `navigator.webdriver`, limits WebRTC to the proxy, and (in headless)
    /// has the profile's screen only if it was started with them.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Navigation`] when the URL given to
    /// [`Self::proxy`] doesn't parse (before `endpoint` is touched),
    /// [`BrowserError::ConnectEndpoint`] (in
    /// [`ZendriverError::Browser`]) when `endpoint` isn't a `ws://`,
    /// `wss://` or `http://` URL, or an `http://` endpoint's
    /// `/json/version` gives no `webSocketDebuggerUrl` (the error says why,
    /// with the reply's status and the start of its body);
    /// [`BrowserError::WsTimeout`] when that reply takes too long;
    /// [`ZendriverError::Transport`] when the WebSocket attach fails; and
    /// [`ZendriverError::TabSetup`] when the main tab isn't set up (see that
    /// variant for when).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// // Chrome already started with `--remote-debugging-port=9222`.
    /// let browser = zendriver::Browser::builder()
    ///     .connect("http://127.0.0.1:9222").await?;
    /// let tab = browser.main_tab();
    /// tab.goto("https://example.com").await?;
    /// // Does NOT kill the Chrome we attached to:
    /// browser.close().await?;
    /// # Ok(()) }
    /// ```
    // `mut` is only exercised by `apply_geo_overlay` under the `geo` feature;
    // without it, `self` is never mutated in this body.
    #[cfg_attr(not(feature = "geo"), allow(unused_mut))]
    pub async fn connect(mut self, endpoint: impl Into<String>) -> Result<Browser, ZendriverError> {
        self.check_proxy()?;
        let endpoint = endpoint.into();

        let ws_url = resolve_ws_url(&endpoint).await?;

        // Resolve the per-tab InputProfile (decoupled from `StealthProfile`,
        // see `resolved_input_profile`) + build the observer chain exactly
        // like `launch` does (stealth observer → user observers →
        // force-open-shadow-roots → tab registrar LAST, the ready barrier).
        // The spawn-only branches (`executable`, flags, TempDir) are
        // intentionally skipped — `connect` never launches a process.
        let registrar = Arc::new(TabRegistrar::new(self.resolved_input_profile()));
        let mut stealth_obs: Option<Arc<dyn TargetObserver>> = None;
        if let Some(profile) = self.stealth.clone() {
            // No executable to resolve a fingerprint from on the connect path;
            // fall back to the profile's default fingerprint.
            let fp = profile.resolve_fingerprint(Path::new(""), &[])?;
            // Fill the language and the timezone from the geo resolver (same
            // as `launch`), before `resolved_persona()` reads
            // `persona_overlay`.
            #[cfg(feature = "geo")]
            self.apply_geo_overlay(&fp).await;
            let observer = StealthObserver::with_persona(profile, fp, self.resolved_persona()?);
            stealth_obs = Some(Arc::new(observer));
        }
        let observers = assemble_observer_chain(
            stealth_obs,
            &self.extra_observers,
            self.force_open_shadow_roots,
            registrar.clone(),
        );

        debug!(ws_url = %ws_url, "attaching to running chrome");
        let tab_setup_budget = tab_setup_budget(observers.len());
        let conn = zendriver_transport::connect_with_observers(&ws_url, observers).await?;

        // Same post-connect handshake as `launch`, but with no owned process:
        // no `Child`, no `TempDir`, no job, `owns_process = false`.
        let inner = finish_connect(FinishConnect {
            conn,
            registrar,
            tab_setup_budget,
            child: ChildSlot::default(),
            // We attached to a Chrome we did not spawn. Confining someone
            // else's browser to our job would kill it — and every tab they had
            // open — when this process exits.
            job: ProcessJob::none(),
            owned_tmp: None,
            extension_dirs: Vec::new(),
            debug_host_port: debug_host_port_from_ws(&ws_url),
            ws_url: Some(ws_url),
            owns_process: false,
            #[cfg(feature = "tracker-blocking")]
            tracker_matcher: None,
            #[cfg(feature = "interception")]
            proxy_auth: self.proxy_auth.clone().map(Into::into),
        })
        .await?;

        Ok(Browser { inner })
    }
}

#[cfg(feature = "fetcher")]
impl BrowserBuilder {
    /// Ensure Chrome is downloaded + cached, then use its path.
    ///
    /// The default [`zendriver_fetcher::Fetcher`] resolves the latest stable
    /// Chrome for Testing build for the host platform and caches it under
    /// the OS-conventional cache dir. For custom version pinning, channel
    /// selection, or cache placement, build a [`zendriver_fetcher::Fetcher`]
    /// directly and call `.executable(path)` yourself.
    ///
    /// Gated by the `fetcher` cargo feature.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder()
    ///     .ensure_chrome().await?
    ///     .launch().await?;
    /// # browser.close().await?;
    /// # Ok(()) }
    /// ```
    pub async fn ensure_chrome(self) -> Result<Self, ZendriverError> {
        let path = zendriver_fetcher::Fetcher::new().ensure_chrome().await?;
        Ok(self.executable(path))
    }
}

/// A browser permission that can be granted or denied via
/// [`Browser::grant_permissions`].
///
/// Mirrors the CDP [`Browser.PermissionType`][1] enum. Each variant maps to a
/// camelCase wire string via [`PermissionType::as_cdp`]; the full set is
/// available as [`PermissionType::ALL`] (used by
/// [`Browser::grant_all_permissions`]).
///
/// [1]: https://chromedevtools.github.io/devtools-protocol/tot/Browser/#type-PermissionType
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PermissionType {
    /// `accessibilityEvents` — accessibility event delivery.
    AccessibilityEvents,
    /// `audioCapture` — microphone access (alias of [`Self::Microphone`] on
    /// the wire).
    AudioCapture,
    /// `backgroundSync` — Background Sync API.
    BackgroundSync,
    /// `backgroundFetch` — Background Fetch API.
    BackgroundFetch,
    /// Camera access. Ergonomic alias of [`Self::VideoCapture`]; both map to
    /// the `videoCapture` wire string.
    Camera,
    /// `clipboardReadWrite` — unsanitized clipboard read + write.
    ClipboardReadWrite,
    /// `clipboardSanitizedWrite` — sanitized clipboard write.
    ClipboardSanitizedWrite,
    /// `displayCapture` — screen / window capture.
    DisplayCapture,
    /// `durableStorage` — persistent storage grant.
    DurableStorage,
    /// `geolocation` — location access.
    Geolocation,
    /// `idleDetection` — Idle Detection API.
    IdleDetection,
    /// `localFonts` — local font enumeration.
    LocalFonts,
    /// `midi` — Web MIDI access (no SysEx).
    Midi,
    /// `midiSysex` — Web MIDI access including SysEx messages.
    MidiSysex,
    /// Microphone access. Ergonomic alias of [`Self::AudioCapture`]; both map
    /// to the `audioCapture` wire string.
    Microphone,
    /// `nfc` — Web NFC access.
    Nfc,
    /// `notifications` — desktop notifications.
    Notifications,
    /// `paymentHandler` — Payment Handler API.
    PaymentHandler,
    /// `periodicBackgroundSync` — Periodic Background Sync API.
    PeriodicBackgroundSync,
    /// `protectedMediaIdentifier` — protected media (EME) identifier.
    ProtectedMediaIdentifier,
    /// `sensors` — generic sensor access (accelerometer, gyroscope, …).
    Sensors,
    /// `storageAccess` — Storage Access API.
    StorageAccess,
    /// `topLevelStorageAccess` — top-level Storage Access API.
    TopLevelStorageAccess,
    /// `videoCapture` — camera access (alias of [`Self::Camera`] on the wire).
    VideoCapture,
    /// `videoCapturePanTiltZoom` — camera pan/tilt/zoom control.
    VideoCapturePanTiltZoom,
    /// `wakeLockScreen` — screen wake lock.
    WakeLockScreen,
    /// `wakeLockSystem` — system wake lock.
    WakeLockSystem,
    /// `windowManagement` — multi-screen window placement.
    WindowManagement,
}

impl PermissionType {
    /// Every [`PermissionType`] variant — the list
    /// [`Browser::grant_all_permissions`] grants.
    ///
    /// Mirrors nodriver's `grant_all_permissions`: the complete CDP permission
    /// set. `Camera` / `Microphone` are intentionally omitted because they are
    /// wire-string aliases of [`Self::VideoCapture`] / [`Self::AudioCapture`]
    /// (CDP would reject the duplicate strings).
    pub const ALL: &'static [PermissionType] = &[
        PermissionType::AccessibilityEvents,
        PermissionType::AudioCapture,
        PermissionType::BackgroundSync,
        PermissionType::BackgroundFetch,
        PermissionType::ClipboardReadWrite,
        PermissionType::ClipboardSanitizedWrite,
        PermissionType::DisplayCapture,
        PermissionType::DurableStorage,
        PermissionType::Geolocation,
        PermissionType::IdleDetection,
        PermissionType::LocalFonts,
        PermissionType::Midi,
        PermissionType::MidiSysex,
        PermissionType::Nfc,
        PermissionType::Notifications,
        PermissionType::PaymentHandler,
        PermissionType::PeriodicBackgroundSync,
        PermissionType::ProtectedMediaIdentifier,
        PermissionType::Sensors,
        PermissionType::StorageAccess,
        PermissionType::TopLevelStorageAccess,
        PermissionType::VideoCapture,
        PermissionType::VideoCapturePanTiltZoom,
        PermissionType::WakeLockScreen,
        PermissionType::WakeLockSystem,
        PermissionType::WindowManagement,
    ];

    /// The camelCase CDP wire string for this permission (e.g. `"geolocation"`,
    /// `"videoCapture"`).
    ///
    /// # Examples
    ///
    /// ```
    /// use zendriver::PermissionType;
    /// assert_eq!(PermissionType::ClipboardReadWrite.as_cdp(), "clipboardReadWrite");
    /// ```
    #[must_use]
    pub fn as_cdp(&self) -> &'static str {
        match self {
            PermissionType::AccessibilityEvents => "accessibilityEvents",
            // `Camera` / `Microphone` map to the same wire strings, so both
            // alias spellings collapse here.
            PermissionType::AudioCapture | PermissionType::Microphone => "audioCapture",
            PermissionType::BackgroundSync => "backgroundSync",
            PermissionType::BackgroundFetch => "backgroundFetch",
            PermissionType::ClipboardReadWrite => "clipboardReadWrite",
            PermissionType::ClipboardSanitizedWrite => "clipboardSanitizedWrite",
            PermissionType::DisplayCapture => "displayCapture",
            PermissionType::DurableStorage => "durableStorage",
            PermissionType::Geolocation => "geolocation",
            PermissionType::IdleDetection => "idleDetection",
            PermissionType::LocalFonts => "localFonts",
            PermissionType::Midi => "midi",
            PermissionType::MidiSysex => "midiSysex",
            PermissionType::Nfc => "nfc",
            PermissionType::Notifications => "notifications",
            PermissionType::PaymentHandler => "paymentHandler",
            PermissionType::PeriodicBackgroundSync => "periodicBackgroundSync",
            PermissionType::ProtectedMediaIdentifier => "protectedMediaIdentifier",
            PermissionType::Sensors => "sensors",
            PermissionType::StorageAccess => "storageAccess",
            PermissionType::TopLevelStorageAccess => "topLevelStorageAccess",
            PermissionType::VideoCapture | PermissionType::Camera => "videoCapture",
            PermissionType::VideoCapturePanTiltZoom => "videoCapturePanTiltZoom",
            PermissionType::WakeLockScreen => "wakeLockScreen",
            PermissionType::WakeLockSystem => "wakeLockSystem",
            PermissionType::WindowManagement => "windowManagement",
        }
    }
}

impl Browser {
    /// Construct a fresh [`BrowserBuilder`] (with stealth on by default).
    ///
    /// Equivalent to [`BrowserBuilder::new`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder().launch().await?;
    /// # browser.close().await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn builder() -> BrowserBuilder {
        BrowserBuilder::new()
    }

    /// Test-only constructor that wraps a caller-built [`BrowserInner`] in a
    /// [`Browser`] handle without going through [`BrowserBuilder::launch`].
    #[cfg(test)]
    pub(crate) fn test_only_from_inner(inner: std::sync::Arc<BrowserInner>) -> Self {
        Browser { inner }
    }

    /// Attach to an already-running Chrome debug session instead of spawning.
    ///
    /// Shortcut for [`Browser::builder().connect(endpoint)`][BrowserBuilder::connect]
    /// — see that method for endpoint formats (`ws://…` / `http://host:port`),
    /// the non-owning lifecycle (`close` / drop never kill the attached
    /// process), and which builder fields are ignored on the connect path.
    ///
    /// # Errors
    ///
    /// Same as [`BrowserBuilder::connect`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::connect("http://127.0.0.1:9222").await?;
    /// # browser.close().await?;
    /// # Ok(()) }
    /// ```
    pub async fn connect(endpoint: impl Into<String>) -> Result<Browser, ZendriverError> {
        BrowserBuilder::new().connect(endpoint).await
    }

    /// Handle for the tab that exists when Chrome launches, or, on a browser
    /// from [`BrowserBuilder::connect`], for the first tab that Chrome listed
    /// then.
    ///
    /// The main tab is set up before `launch` or `connect` returns, and is
    /// the same [`Tab`] across every clone of this [`Browser`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// let tab = browser.main_tab();
    /// tab.goto("https://example.com").await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn main_tab(&self) -> Tab {
        self.inner
            .main_tab
            .get()
            .expect("finish_connect sets the main tab before a Browser exists")
            .clone()
    }

    /// Raw root [`Connection`] for browser-scope CDP commands.
    ///
    /// Escape hatch for advanced users who need to send CDP commands at
    /// browser scope (no `sessionId`) that the high-level API doesn't wrap.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// let conn = browser.cdp();
    /// let info = conn.call_raw("SystemInfo.getInfo", serde_json::json!({}), None).await?;
    /// println!("{info}");
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn cdp(&self) -> &Connection {
        &self.inner.conn
    }

    /// Cookie store of the default `BrowserContext`, which every tab shares
    /// except those opened in an isolated [`crate::BrowserContext`] (use
    /// [`Tab::cookies`] for those). The jar sends `Storage.*Cookies`
    /// commands on the browser's root [`Connection`] (no `sessionId`).
    ///
    /// Cheap to call — [`crate::CookieJar`] is an `Arc`-backed handle, and
    /// each invocation constructs a fresh wrapper around the cloned
    /// connection.
    #[must_use]
    pub fn cookies(&self) -> crate::CookieJar {
        crate::CookieJar::new(self.inner.conn.clone())
    }

    /// Route the downloads of Chrome's default browser context into `dir` at
    /// runtime, keeping each file's server-suggested name.
    ///
    /// Dispatches `Browser.setDownloadBehavior { behavior: "allow",
    /// downloadPath: <dir> }` on the root [`Connection`] (browser scope, no
    /// `sessionId`), so the setting applies to the default context's current
    /// tabs and any future ones. Chrome keeps the setting per browser
    /// context, so the tabs of a [`crate::BrowserContext`] don't use it (see
    /// [`Tab::set_download_path`]). `dir` must already exist.
    ///
    /// This is the runtime counterpart to
    /// [`BrowserBuilder::downloads_dir`](crate::BrowserBuilder::downloads_dir)
    /// (which sets the same behavior at launch). `set_download_path` simply
    /// lets downloads land in a known directory with their natural names;
    /// [`Tab::expect_download`] awaits one, and finds it there (see
    /// [`Tab::set_download_path`] for how the two combine).
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Transport`] / `Cdp` if the CDP call fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// browser.set_download_path("/tmp/downloads").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_download_path(&self, dir: impl Into<PathBuf>) -> Result<(), ZendriverError> {
        let mode = crate::download_behavior::DownloadMode::Directory(dir.into());
        self.inner
            .download_behaviors
            .set(&self.inner.conn, None, mode)
            .await
    }

    /// Create a new isolated [`crate::BrowserContext`] bound to an optional
    /// proxy.
    ///
    /// Wraps the CDP [`Target.createBrowserContext`][1] command: when
    /// `proxy_server` is `Some`, the returned context routes all network
    /// traffic through that upstream (mirroring Chrome's `--proxy-server`
    /// flag — e.g. `"http://host:port"` or
    /// `"http://user:pass@host:port"`). When `proxy_bypass_list` is `Some`,
    /// hosts matching the pattern (e.g. `"<-loopback>"` or
    /// `"*.internal.example.com"`) bypass the proxy. Either field is
    /// **omitted** from the params when `None`, not sent as `null` — some
    /// CDP versions reject unknown null fields.
    ///
    /// Drop the returned handle to schedule asynchronous disposal via
    /// `Target.disposeBrowserContext`.
    ///
    /// [1]: https://chromedevtools.github.io/devtools-protocol/tot/Target/#method-createBrowserContext
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Navigation`] if the CDP response is missing
    /// the `browserContextId` field; bubbles up any transport-level error
    /// from the underlying `call_raw`.
    pub async fn create_browser_context_with(
        &self,
        proxy_server: Option<&str>,
        proxy_bypass_list: Option<&str>,
    ) -> Result<crate::BrowserContext, ZendriverError> {
        let id = self
            .inner
            .create_browser_context_raw(proxy_server, proxy_bypass_list)
            .await?;
        Ok(crate::BrowserContext {
            browser: self.inner.clone(),
            id,
        })
    }

    /// Create a new default [`crate::BrowserContext`] (no proxy, no bypass).
    ///
    /// Convenience wrapper over [`Browser::create_browser_context_with`]
    /// called with both arguments as `None`.
    ///
    /// # Errors
    ///
    /// Same as [`Browser::create_browser_context_with`].
    pub async fn create_browser_context(&self) -> Result<crate::BrowserContext, ZendriverError> {
        self.create_browser_context_with(None, None).await
    }

    /// Start building an isolated [`crate::BrowserContext`] with an optional
    /// proxy and per-context credentials.
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder().launch().await?;
    /// let ctx = browser
    ///     .browser_context()
    ///     .proxy("http://user:pass@host:3128")
    ///     .proxy_bypass("<-loopback>")
    ///     .build()
    ///     .await?;
    /// let tab = ctx.new_tab().await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn browser_context(&self) -> crate::BrowserContextBuilder {
        crate::BrowserContextBuilder::new(self.inner.clone())
    }

    /// Open a new tab navigated to `about:blank`.
    ///
    /// Returns once an internal tab registrar has registered the new [`Tab`]
    /// in the browser's tab registry — typically within a few milliseconds
    /// of `Target.createTarget`'s response.
    ///
    /// Internally:
    /// 1. Sends `Target.createTarget { url: "about:blank" }` at browser
    ///    scope (no session_id) — the response includes the new `targetId`.
    /// 2. Waits for a [`Tab`] whose [`Tab::target_id`] matches to appear in
    ///    the internal tabs registry. The tab registrar adds it once the
    ///    observer chain has run on the target that auto-attach attached. The
    ///    wait ends at once if the target is detached first (unless the
    ///    browser's events overflowed their queue, or the connection was
    ///    reconnected, meanwhile), and otherwise after 5 s for each observer
    ///    in the chain, plus 5 s.
    /// 3. Returns the matching [`Tab`] on success.
    ///
    /// # Background tabs
    ///
    /// The new tab comes to the front of its window, and the tab that was in
    /// front becomes a background tab. On Linux, Chrome gives a background
    /// tab's page its viewport as its window: `screenY` grows by the height
    /// of what is above the page in the window (87 CSS pixels in a headless
    /// launch, by default), and `outerHeight` shrinks to `innerHeight`.
    /// Chrome 157 does this both headless and headed, even with no stealth,
    /// and the page sees its whole window again once its tab is back in
    /// front. (On Windows 11, Chrome 157 under `native` doesn't: a
    /// background tab's page keeps its whole window there. macOS wasn't
    /// measured.) Chrome without stealth also hides a background tab. But
    /// under [`StealthProfile::native`] (the default), focus emulation
    /// (`Emulation.setFocusEmulationEnabled`) keeps every tab visible and
    /// focused, on every platform. On Linux, a background tab's page is
    /// therefore visible and focused while it has a window that Chrome
    /// without stealth gives only to a hidden page. So on Linux, to work in
    /// several pages at the same time, open each with
    /// [`Browser::new_window`], which puts it in front of a window of its
    /// own.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::TabSetup`] if the new tab isn't set up (see
    /// that variant for when); the new target is then closed.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder().launch().await?;
    /// let tab = browser.new_tab().await?;
    /// tab.goto("https://example.com").await?;
    /// # Ok(()) }
    /// ```
    pub async fn new_tab(&self) -> Result<Tab, ZendriverError> {
        self.new_tab_at("about:blank").await
    }

    /// Open a new tab navigated to `url`.
    ///
    /// Behaves identically to [`Browser::new_tab`] but with a custom initial
    /// URL passed to `Target.createTarget`. The returned [`Tab`] handle is
    /// ready as soon as the internal tab registrar observer registers it,
    /// usually before the page has arrived; callers can issue
    /// `.wait_for_load()` if they need to block on the navigation.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// let tab = browser.new_tab_at("https://example.com").await?;
    /// tab.wait_for_load().await?;
    /// # Ok(()) }
    /// ```
    pub async fn new_tab_at(&self, url: impl Into<String>) -> Result<Tab, ZendriverError> {
        self.create_target(url.into(), false).await
    }

    /// Open a new top-level OS window navigated to `about:blank`.
    ///
    /// Like [`Browser::new_tab`] but passes `newWindow: true` to
    /// `Target.createTarget`, so Chrome opens a separate browser window rather
    /// than a tab in the existing one. The returned [`Tab`] is registered via
    /// the same observer path as `new_tab`. Mirrors nodriver's
    /// `get(new_window=True)`.
    ///
    /// Under [`StealthProfile::native`], open each page that you work in at
    /// the same time as others this way, so that each page is in front of
    /// its window: see "Background tabs" at [`Browser::new_tab`].
    ///
    /// # Errors
    ///
    /// Same as [`Browser::new_tab`]: [`ZendriverError::TabSetup`] if the
    /// new window's tab isn't set up.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder().launch().await?;
    /// let win = browser.new_window().await?;
    /// win.goto("https://example.com").await?;
    /// # Ok(()) }
    /// ```
    pub async fn new_window(&self) -> Result<Tab, ZendriverError> {
        self.create_target("about:blank".to_string(), true).await
    }

    /// Open a new top-level OS window navigated to `url`.
    ///
    /// [`Browser::new_window`] with a custom initial URL. Issue
    /// `.wait_for_load()` on the returned [`Tab`] to block on the navigation.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// let win = browser.new_window_at("https://example.com").await?;
    /// win.wait_for_load().await?;
    /// # Ok(()) }
    /// ```
    pub async fn new_window_at(&self, url: impl Into<String>) -> Result<Tab, ZendriverError> {
        self.create_target(url.into(), true).await
    }

    /// Shared path behind [`Browser::new_tab_at`] (`new_window = false`) and
    /// [`Browser::new_window_at`] (`new_window = true`).
    async fn create_target(&self, url: String, new_window: bool) -> Result<Tab, ZendriverError> {
        let mut params = json!({});
        if new_window {
            params["newWindow"] = serde_json::Value::Bool(true);
        }
        self.inner.create_tab(url, params).await
    }

    /// Snapshot of all currently-registered tabs.
    ///
    /// Order is unspecified (the registry is a [`HashMap`] keyed by
    /// `sessionId`). Includes the main tab plus any tabs opened via
    /// [`Browser::new_tab`] or by page scripts (e.g. `window.open`) that
    /// auto-attach has wired into the registrar, and on a browser from
    /// [`BrowserBuilder::connect`], the tabs that were open when it connected.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// for tab in browser.tabs().await {
    ///     println!("tab {}: {}", tab.target_id(), tab.url().await?);
    /// }
    /// # Ok(()) }
    /// ```
    pub async fn tabs(&self) -> Vec<Tab> {
        self.inner.tabs.read().await.values().cloned().collect()
    }

    /// Count of currently-registered tabs.
    ///
    /// Equivalent to `self.tabs().await.len()` but avoids the `Vec`
    /// allocation.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// assert_eq!(browser.tab_count().await, 1);
    /// # Ok(()) }
    /// ```
    pub async fn tab_count(&self) -> usize {
        self.inner.tabs.read().await.len()
    }

    /// Re-establish a dropped connection to the **same** still-running Chrome
    /// process (scoped reconnect — see the invalidation caveat below).
    ///
    /// When a CDP call returns [`ZendriverError::Disconnected`] the WebSocket
    /// died but the Chrome process is typically still alive — its browser-level
    /// `/devtools/browser/<id>` endpoint survives. `reconnect` re-dials that
    /// endpoint on the existing [`Connection`] (so raw event subscribers stay
    /// attached to the same broadcast bus), re-applies the WebSocket size
    /// config, re-arms `Target.setAutoAttach { flatten: true }` — which
    /// re-fires the observer chain so the stealth patches re-inject on every
    /// target — and refreshes the tab registry.
    ///
    /// # Handle invalidation — IMPORTANT
    ///
    /// Re-attaching to Chrome's targets yields **new `sessionId`s**. Every
    /// [`Tab`], `Frame`, and `Element` handle obtained before the reconnect
    /// caches a now-stale session id and **must not be reused** — calls on
    /// them will fail. (A tab with its own socket has that socket closed,
    /// along with its interception rules.) After `reconnect` returns,
    /// **re-acquire** handles:
    ///
    /// - live page handles via [`Browser::tabs`] (the registry is rebuilt from
    ///   the re-attached targets);
    /// - **not** via [`Browser::main_tab`], which still returns the
    ///   pre-reconnect handle (its cached session id is stale). Swapping the
    ///   cached main-tab handle in place is part of the deferred
    ///   transparent-reconnect work; for now treat `main_tab()` as invalid
    ///   after a reconnect and use `tabs()`.
    ///
    /// # What is NOT restored (deferred)
    ///
    /// This is the scoped v1. It does **not** replay per-feature domain arming
    /// (a `Network.enable` with parameters of your own — the default one is
    /// part of every tab's setup —, active `Fetch` interception rules,
    /// `DOMStorage.enable`,
    /// download behavior, …) that individual features turned on before the
    /// drop — re-arm those yourself after reconnecting. The browser's own
    /// options (stealth, tracker blocking, proxy credentials) are applied to
    /// every rebuilt tab. Transparent
    /// handle-preserving reconnect (session-id remap so existing `Tab`s keep
    /// working) is tracked as follow-up work.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Disconnected`] if this browser was constructed
    /// without a known ws endpoint (e.g. a test harness) so there is nothing to
    /// re-dial, and [`ZendriverError::Transport`] / [`ZendriverError::Cdp`] if
    /// the re-dial or the post-reconnect handshake fails. On a failed re-dial
    /// the existing (dead) connection is left untouched.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # async fn do_work(_t: &zendriver::Tab) -> zendriver::Result<()> { Ok(()) }
    /// // A long-running scraper that survives a dropped socket:
    /// let tab = browser.main_tab();
    /// if let Err(zendriver::ZendriverError::Disconnected) = do_work(&tab).await {
    ///     browser.reconnect().await?; // re-dial the same Chrome process
    ///     // Old handles are stale now — re-acquire from the rebuilt registry:
    ///     let tab = browser.tabs().await.into_iter().next().unwrap();
    ///     do_work(&tab).await?;
    /// }
    /// # Ok(()) }
    /// ```
    pub async fn reconnect(&self) -> Result<(), ZendriverError> {
        let ws_url = self
            .inner
            .ws_url
            .clone()
            .ok_or(ZendriverError::Disconnected)?;

        // Re-dial onto the SAME Connection (same event bus, same observer
        // chain). Dials first; only swaps the live socket on success, so a
        // failed reconnect doesn't tear down a connection that might recover.
        // On success, forget the download settings: they belonged to the old
        // socket's session, and Chrome dropped them with it.
        let redial = async { Ok(self.inner.conn.redial(&ws_url).await?) };
        self.inner
            .download_behaviors
            .replace_connection(redial)
            .await?;

        // Drop the stale tab registry — every entry's session id is invalid
        // now. The re-armed auto-attach below re-populates it from the
        // re-attached targets via the `TabRegistrar` observer. A stale tab
        // that has its own socket still reaches its target, so its trackers
        // and interception would keep running beside the rebuilt tab's:
        // close that socket.
        let mut tabs = self.inner.tabs.write().await;
        for tab in tabs.values().chain(self.inner.main_tab.get()) {
            if tab.session().is_root() {
                tab.session().connection().shutdown();
            }
        }
        tabs.clear();
        drop(tabs);

        // Re-arm browser-scoped auto-attach. Chrome re-fires
        // `Target.attachedToTarget` for every existing target, which runs the
        // observer chain again — stealth re-injects on each target, and the
        // registrar re-inserts a fresh `Tab` (with a fresh session id) for each
        // page. `flatten: true` re-applies the single-socket flat session model.
        self.inner
            .conn
            .call_raw("Target.setAutoAttach", auto_attach_params(), None)
            .await?;

        // Wake any `new_tab_at` waiters now that the registry has been reset
        // and is being repopulated by the observer chain.
        self.inner.tabs_changed.notify_waiters();
        Ok(())
    }

    /// Graceful shutdown of the Chrome subprocess.
    ///
    /// Asks Chrome to quit over CDP (`Browser.close`) first, then falls back to
    /// SIGTERM / wait 5s / SIGKILL if it refuses, never answers, or answers but
    /// does not exit. Cleans up the `user_data_dir` tempdir if one was
    /// allocated at launch time.
    ///
    /// The whole teardown — the CDP quit, acquiring the internal child lock,
    /// the grace waits, and the final reap — is bounded by a single hard
    /// deadline ([`BROWSER_CLOSE_DEADLINE`]), so `close()` always returns even
    /// if a phase wedges (an un-acquirable lock, a process stuck in
    /// uninterruptible sleep that never reaps). Callers do not need to wrap
    /// `close()` in their own timeout.
    ///
    /// The CDP quit matters because the signal path only ever targets the
    /// single `chrome.exe` PID we tracked at spawn. Any *other* window Chrome
    /// opened (a first-run window, a `chrome://newtab/`) is not that PID's
    /// business on Windows, where there is no SIGTERM to cascade — so it
    /// survives `close()` and orphans forever. `Browser.close` is Chrome's
    /// protocol-native quit: it closes every window and exits the whole tree.
    ///
    /// For a browser produced by [`BrowserBuilder::connect`] (we did not spawn
    /// Chrome) this shuts down only the transport and leaves the attached
    /// process running — `Browser.close` is never sent, since quitting a
    /// browser we merely attached to would take the user's windows with it.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// let browser = zendriver::Browser::builder().launch().await?;
    /// // ... drive the browser ...
    /// browser.close().await?;
    /// # Ok(()) }
    /// ```
    pub async fn close(self) -> Result<(), ZendriverError> {
        self.close_within(BROWSER_CLOSE_TIMEOUT).await
    }

    /// [`Browser::close`] with an injectable budget for the `Browser.close`
    /// round-trip, so tests can exercise the timeout→hard-kill fallback
    /// without waiting out the real [`BROWSER_CLOSE_TIMEOUT`].
    pub(crate) async fn close_within(
        self,
        browser_close_budget: Duration,
    ) -> Result<(), ZendriverError> {
        self.close_within_deadline(browser_close_budget, BROWSER_CLOSE_DEADLINE)
            .await
    }

    /// [`Browser::close_within`] with the overall hard deadline also injectable,
    /// so tests can prove the whole close stays bounded when an inner phase
    /// (lock acquisition, the final reap) would otherwise block forever,
    /// without waiting out the real [`BROWSER_CLOSE_DEADLINE`].
    pub(crate) async fn close_within_deadline(
        self,
        browser_close_budget: Duration,
        overall_deadline: Duration,
    ) -> Result<(), ZendriverError> {
        // Attached (non-owning) sessions must never terminate the process we
        // connected to — only the transport is torn down. Spawn-only below.
        // Bounded and non-blocking, so it needs no deadline.
        if !self.inner.owns_process {
            self.inner.conn.shutdown();
            return Ok(());
        }

        // Bound the ENTIRE owning teardown under one deadline. Previously only
        // the `Browser.close` round-trip was bounded; the child-lock
        // acquisition and the post-signal reap were not, so a wedge in either
        // hung the caller forever. The single outer timeout covers every phase
        // — quit, lock, grace waits, reap — while the per-phase budgets inside
        // still return the common case promptly.
        match timeout(overall_deadline, self.close_owning(browser_close_budget)).await {
            Ok(res) => res,
            Err(_elapsed) => {
                warn!(
                    deadline = ?overall_deadline,
                    "browser close exceeded its hard deadline; abandoning teardown (process may be left behind)",
                );
                Ok(())
            }
        }
    }

    /// The owning-process teardown body, run under the deadline established by
    /// [`Browser::close_within_deadline`]. Split out so a single `timeout`
    /// bounds every phase; borrows `&self` because the outer wrapper owns the
    /// `Browser` for the duration of the call.
    async fn close_owning(&self, browser_close_budget: Duration) -> Result<(), ZendriverError> {
        // As it quits, Chrome resets its DevTools sockets: the browser's, and
        // each tab's own (a tab on a flat session has none, and uses the
        // browser's). Declare that beforehand, so that their actors log the
        // reset at debug, not as an error. Only the log level changes: a
        // tab's own socket works until Chrome resets it, and the reset ends
        // any wait in flight on that tab. The browser's socket is shut down
        // below once the quit is answered, so it may never see the reset.
        self.inner.conn.expect_disconnect();
        let tabs = self.inner.tabs.read().await;
        for tab in tabs.values().chain(self.inner.main_tab.get()) {
            tab.session().connection().expect_disconnect();
        }
        drop(tabs);

        // Ask Chrome to quit over the protocol. This must precede
        // `conn.shutdown()` — that tears down the very transport the command
        // travels over.
        let quit = timeout(
            browser_close_budget,
            self.inner.conn.call_raw("Browser.close", json!({}), None),
        )
        .await;
        let outcome = match quit {
            // Chrome acknowledged the quit.
            Ok(Ok(_)) => QuitOutcome::Accepted,
            // The transport is gone — stopped by a caller-requested
            // `shutdown()` / `reconnect()`, reachable from outside via the
            // public `Browser::cdp`. No reply can arrive, so the grace could
            // only expire; go straight to signals.
            //
            // What we must NOT say is that nothing was sent. `Shutdown` is
            // returned both for an enqueue that failed before the frame was
            // written and for a written, pending command drained by a
            // cancelled actor (`SHUTDOWN_DRAIN_CODE`). In the second case the
            // quit is on the wire and Chrome may already be acting on it.
            Ok(Err(zendriver_transport::CallError::Transport(
                zendriver_transport::TransportError::Shutdown,
            ))) => {
                warn!(
                    "Browser.close could not complete: the transport was already shut down, so \
                     it may never have reached chrome; falling back to signal shutdown",
                );
                QuitOutcome::Unanswerable
            }
            // Chrome commonly drops the socket on quit instead of replying, so
            // a transport that dies here usually means the quit landed. Usually
            // is not certainly: a local write that failed before the frame left
            // this process surfaces as the same `Disconnected`, and the
            // transport deliberately gives both the same variant so a caller's
            // reconnect-on-`Disconnected` recovery fires either way. Grace it,
            // but never report it as an acknowledgement.
            Ok(Err(zendriver_transport::CallError::Transport(_))) => QuitOutcome::TransportDied,
            // Chrome never answered. Unreachable while `browser_close_budget`
            // (3s) stays far tighter than the transport's per-call default
            // (180s) — the outer timeout below wins — but matched explicitly
            // so a retuned budget can never make this report "refused", which
            // it categorically is not: nothing was heard, let alone declined.
            Ok(Err(e @ zendriver_transport::CallError::Timeout { .. })) => {
                warn!(error = %e, "Browser.close went unanswered; falling back to signal shutdown");
                QuitOutcome::Unanswerable
            }
            // An RPC refusal means Chrome heard us and declined — nothing to
            // wait for, go straight to signals.
            Ok(Err(e)) => {
                warn!(error = %e, "Browser.close was refused; falling back to signal shutdown");
                QuitOutcome::Unanswerable
            }
            Err(_elapsed) => {
                warn!(
                    budget = ?browser_close_budget,
                    "Browser.close went unanswered; falling back to signal shutdown",
                );
                QuitOutcome::Unanswerable
            }
        };

        self.inner.conn.shutdown();

        let mut child_guard = self.inner.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            if outcome.may_be_in_flight() {
                // A quit may still be working — give Chrome the grace to
                // actually exit. If it does, no signal is ever sent and the
                // whole process tree went down with it.
                if let Ok(Ok(_status)) = timeout(SHUTDOWN_GRACE, child.wait()).await {
                    return Ok(());
                }
                // Report what was observed, not what was assumed. Only
                // `Accepted` is Chrome telling us it took the quit; on
                // `TransportDied` the command may never have reached Chrome at
                // all, so claiming it "accepted" states a fact we do not have.
                if outcome == QuitOutcome::Accepted {
                    warn!("chrome accepted Browser.close but did not exit; hard-killing");
                } else {
                    warn!(
                        "the transport died during Browser.close and chrome did not exit; \
                         the quit may never have reached it — hard-killing",
                    );
                }
            }
            // Try graceful exit first. On Unix, tokio's `start_kill` is
            // `kill(pid, SIGKILL)` — too aggressive for graceful shutdown.
            // We send SIGTERM ourselves and fall back to SIGKILL on timeout.
            #[cfg(unix)]
            {
                if let Some(pid) = child.id() {
                    // SIGTERM gives Chrome a chance to flush + clean up; SIGKILL fallback below.
                    // Safety: just sending a signal to a known pid; no shared state.
                    #[allow(unsafe_code)]
                    unsafe {
                        libc::kill(pid as i32, libc::SIGTERM);
                    }
                }
            }
            #[cfg(not(unix))]
            {
                // Close the job first: on Windows this is the only step that
                // reaches Chrome's renderer/GPU/utility/crashpad children.
                // `start_kill` is a `TerminateProcess` against the one tracked
                // `chrome.exe`, and nothing on Windows cascades that to the
                // tree, so on its own it orphans every helper.
                if self.inner.job.kill_tree() {
                    debug!("closed chrome's job object; its whole process tree is terminating");
                }
                // Still sent unconditionally. When a job exists this is
                // redundant (the OS has already terminated this pid); when
                // confinement was refused it is the entire kill, exactly as
                // before this fix. The `wait`/`kill` fallback below covers both.
                let _ = child.start_kill();
            }
            match timeout(SHUTDOWN_GRACE, child.wait()).await {
                Ok(Ok(_status)) => {}
                _ => {
                    let _ = child.kill().await;
                }
            }
        }
        Ok(())
    }

    /// Grant `perms` to `origin` (or browser-wide when `origin` is `None`).
    ///
    /// Wraps the CDP [`Browser.grantPermissions`][1] command, sent at browser
    /// scope (no `sessionId`). Each [`PermissionType`] is mapped to its
    /// camelCase wire string. When `origin` is `Some`, the grant is scoped to
    /// that origin (e.g. `"https://example.com"`); when `None`, the `origin`
    /// key is omitted so the grant applies browser-wide.
    ///
    /// Granting a permission pre-authorizes it without the usual user prompt —
    /// useful for unattended automation that would otherwise stall on a
    /// permission dialog (geolocation, clipboard, notifications, …).
    ///
    /// [1]: https://chromedevtools.github.io/devtools-protocol/tot/Browser/#method-grantPermissions
    ///
    /// # Errors
    ///
    /// Bubbles up any transport-level error from the underlying `call_raw`
    /// (e.g. the connection was shut down).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use zendriver::PermissionType;
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// browser
    ///     .grant_permissions(
    ///         &[PermissionType::Geolocation, PermissionType::Notifications],
    ///         Some("https://example.com"),
    ///     )
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub async fn grant_permissions(
        &self,
        perms: &[PermissionType],
        origin: Option<&str>,
    ) -> Result<(), ZendriverError> {
        let mut params = serde_json::Map::new();
        let permissions: Vec<serde_json::Value> = perms
            .iter()
            .map(|p| serde_json::Value::String(p.as_cdp().to_string()))
            .collect();
        params.insert("permissions".into(), serde_json::Value::Array(permissions));
        // Omit `origin` entirely when None — a browser-wide grant. Some CDP
        // versions reject an explicit null here.
        if let Some(o) = origin {
            params.insert("origin".into(), serde_json::Value::String(o.to_string()));
        }
        self.inner
            .conn
            .call_raw(
                "Browser.grantPermissions",
                serde_json::Value::Object(params),
                None,
            )
            .await?;
        Ok(())
    }

    /// Grant every [`PermissionType`] browser-wide.
    ///
    /// Convenience wrapper over [`Browser::grant_permissions`] called with
    /// [`PermissionType::ALL`] and no origin — mirrors nodriver /
    /// zendriver-py's `grant_all_permissions`. Pre-authorizes the full CDP
    /// permission set so automated runs never stall on a permission prompt.
    ///
    /// # Errors
    ///
    /// Same as [`Browser::grant_permissions`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// browser.grant_all_permissions().await?;
    /// # Ok(()) }
    /// ```
    pub async fn grant_all_permissions(&self) -> Result<(), ZendriverError> {
        self.grant_permissions(PermissionType::ALL, None).await
    }

    /// Reset all previously-granted permissions to their default prompt state.
    ///
    /// Wraps the CDP [`Browser.resetPermissions`][1] command, sent at browser
    /// scope (no `sessionId`). Clears every override installed via
    /// [`Browser::grant_permissions`] / [`Browser::grant_all_permissions`].
    ///
    /// [1]: https://chromedevtools.github.io/devtools-protocol/tot/Browser/#method-resetPermissions
    ///
    /// # Errors
    ///
    /// Bubbles up any transport-level error from the underlying `call_raw`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// browser.reset_permissions().await?;
    /// # Ok(()) }
    /// ```
    pub async fn reset_permissions(&self) -> Result<(), ZendriverError> {
        self.inner
            .conn
            .call_raw("Browser.resetPermissions", json!({}), None)
            .await?;
        Ok(())
    }

    /// The browser's product string, e.g. `"Chrome/148.0.7778.181"` (or
    /// `"HeadlessChrome/..."` under `--headless=new`).
    ///
    /// Wraps the CDP [`Browser.getVersion`][1] command, sent at browser scope
    /// (no `sessionId`) — returns the `product` field from the response.
    ///
    /// [1]: https://chromedevtools.github.io/devtools-protocol/tot/Browser/#method-getVersion
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Navigation`] if the CDP response is missing
    /// the `product` field; bubbles up any transport-level error from the
    /// underlying `call_raw`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// let version = browser.version().await?;
    /// println!("{version}"); // e.g. "Chrome/148.0.7778.181"
    /// # Ok(()) }
    /// ```
    pub async fn version(&self) -> Result<String, ZendriverError> {
        let res = self
            .inner
            .conn
            .call_raw("Browser.getVersion", json!({}), None)
            .await?;
        res.get("product")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                ZendriverError::Navigation("Browser.getVersion returned no product".into())
            })
    }
}

/// Hard-shutdown fallback. `Drop` cannot be async, so it cannot perform the
/// SIGTERM-then-wait-then-SIGKILL dance [`Browser::close`] runs. Instead:
///
/// 1. [`Connection::shutdown`] signals the transport actor to stop reading;
///    pending CDP calls fail with a transport error.
/// 2. The child [`std::process::Child`] is dropped via tokio's
///    `kill_on_drop(true)` (set at spawn time), which sends `SIGKILL`
///    immediately — Chrome gets no grace period to flush state.
/// 3. The optional `user_data_dir` [`TempDir`] is dropped, deleting the
///    profile.
///
/// In short: dropping the [`Browser`] is the panic-safety / scope-exit path.
/// For a graceful shutdown that flushes Chrome state cleanly, call
/// [`Browser::close`] explicitly before the [`Browser`] goes out of scope.
///
/// For a browser produced by [`BrowserBuilder::connect`] (`owns_process ==
/// false`) there is no owned `Child`, so step 2 is a no-op: dropping detaches
/// the transport but never signals the attached Chrome process.
impl Drop for BrowserInner {
    fn drop(&mut self) {
        self.conn.shutdown();
        // We can't `.await` in Drop. If `close()` was not called explicitly,
        // we rely on `kill_on_drop(true)` set on the spawned Command, which
        // causes tokio to SIGKILL the child when the Child is dropped.
        // The TempDir for user_data_dir is dropped here too.
        //
        // On Windows `kill_on_drop` has the same blind spot as every other
        // single-pid kill — it does not reach Chrome's helper processes. The
        // `job` field covers them without needing a line of code here: dropping
        // it closes the last handle to a `KILL_ON_JOB_CLOSE` job, which is
        // itself the syscall that terminates the tree. That is also why it
        // survives paths that never run Drop at all (a `SIGKILL`, an end-task
        // from Task Manager): Windows closes our handles as it tears us down,
        // and the tree dies with them.
        //
        // Attached (`connect`) browsers hold no `Child` — `owns_process` is
        // false and the field is `None` — so nothing is killed here.
        debug_assert!(
            self.owns_process || self.child.try_lock().map(|g| g.is_none()).unwrap_or(true),
            "a non-owning Browser must not hold a Child handle",
        );
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn candidate_paths_is_nonempty() {
        let v = candidate_paths_for_channel(Channel::Auto);
        assert!(!v.is_empty());
    }

    /// An environment variable's value may be a secret, so `Debug` shows
    /// only its name.
    #[test]
    fn debug_shows_env_names_but_not_values() {
        let builder = BrowserBuilder::new()
            .env("API_KEY", "hunter2")
            .env_remove("WAYLAND_SOCKET");
        let debug = format!("{builder:?}");
        assert!(debug.contains("API_KEY=<redacted>"), "{debug}");
        assert!(debug.contains("WAYLAND_SOCKET (removed)"), "{debug}");
        assert!(!debug.contains("hunter2"), "{debug}");
    }

    /// Chrome must start in the timezone that stealth presents, and a
    /// caller who names `TZ` must still get their way: their changes are
    /// applied after ours.
    #[cfg(unix)]
    #[test]
    fn chrome_env_puts_the_stealth_timezone_before_the_callers_changes() {
        let tz = |value: &str| (OsString::from("TZ"), Some(OsString::from(value)));
        let builder = BrowserBuilder::new();
        assert_eq!(builder.chrome_env(None), []);
        assert_eq!(builder.chrome_env(Some("Asia/Tokyo")), [tz("Asia/Tokyo")]);

        let builder = BrowserBuilder::new().env("TZ", "UTC").env_remove("TZ");
        assert_eq!(
            builder.chrome_env(Some("Asia/Tokyo")),
            [tz("Asia/Tokyo"), tz("UTC"), (OsString::from("TZ"), None)]
        );
    }

    /// Only a tz database name may become `TZ`: libc would open a path as a
    /// file in every Chrome process, and reads a POSIX offset or an empty
    /// string differently than the CDP override does.
    #[test]
    fn only_a_tz_database_name_becomes_tz() {
        for name in [
            "UTC",
            "Asia/Tokyo",
            "America/Argentina/Buenos_Aires",
            "Etc/GMT+5",
        ] {
            assert!(super::is_tz_database_name(name), "{name}");
        }
        for other in [
            "",
            "/etc/passwd",
            ":/etc/localtime",
            "../../home/user/file",
            "Asia/../x",
            "Asia//Tokyo",
            "Asia/Tokyo/",
            "GMT+5:30",
            "GMT+0530",
            "Asia/To\0kyo",
            "PST8PDT",
        ] {
            assert!(!super::is_tz_database_name(other), "{other:?}");
        }
        #[cfg(unix)]
        assert_eq!(BrowserBuilder::new().chrome_env(Some("/tmp/fifo")), []);
    }

    #[test]
    #[should_panic(expected = "contain neither '=' nor NUL")]
    fn env_rejects_a_name_with_an_equals_sign() {
        let _ = BrowserBuilder::new().env("A=B", "c");
    }

    /// A [`ProcessJob::none`] confines nothing, so it must report that it
    /// killed nothing — that `false` is what tells `close()` to fall back to
    /// the single-PID kill instead of assuming the tree is already dying.
    ///
    /// This is the whole of what a non-Windows host can assert about the type:
    /// the real `CreateJobObjectW` / `AssignProcessToJobObject` path is
    /// `#[cfg(windows)]` and is not compiled here. It does lock the contract
    /// that the graceful-degradation path depends on, on every platform.
    #[test]
    fn a_job_that_confines_nothing_reports_no_kill_and_is_idempotent() {
        let job = ProcessJob::none();
        assert!(
            !job.kill_tree(),
            "an empty ProcessJob must report false so close() falls back to the single-PID kill",
        );
        assert!(!job.kill_tree(), "kill_tree must be idempotent");
    }

    #[test]
    fn builder_accepts_persona_and_overrides() {
        // Exercises the re-exported `zendriver::{Persona, Surface, Strategy}`
        // and the full resolve pipeline: base persona → overlay → surface
        // override. No browser launched — `resolved_persona` is `&self`.
        let b = Browser::builder()
            .persona(Persona::builder().device_memory_gb(16).build())
            .persona_overlay(r#"{"timezone":"UTC"}"#.parse().unwrap())
            .surface(Surface::Audio, Strategy::Native);
        let p = b.resolved_persona().unwrap();
        assert_eq!(p.device_memory_gb, Some(16));
        assert_eq!(p.timezone.as_deref(), Some("UTC"));
        assert_eq!(
            p.audio.as_ref().and_then(|a| a.strategy),
            Some(Strategy::Native),
            "surface override must set the audio strategy"
        );
    }

    #[test]
    fn explicit_input_profile_wins_even_with_stealth_off() {
        // Opt-in `input_profile(..)` must apply regardless of the stealth
        // setting — the whole point of decoupling input timing from stealth
        // selection.
        let b = Browser::builder()
            .stealth(StealthProfile::off())
            .input_profile(InputProfile::coherent());
        assert_eq!(b.resolved_input_profile(), InputProfile::coherent());
    }

    #[test]
    fn explicit_native_override_wins_even_with_stealth_spoofed() {
        // Opt-in `input_profile(native())` is an explicit opt-out — it must
        // win even when stealth is spoofed (which would otherwise imply
        // humanized timing).
        let b = Browser::builder()
            .stealth(StealthProfile::spoofed())
            .input_profile(InputProfile::native());
        assert_eq!(b.resolved_input_profile(), InputProfile::native());
    }

    #[test]
    fn no_input_profile_call_defaults_to_native_with_stealth_off() {
        let b = Browser::builder().stealth(StealthProfile::off());
        assert_eq!(
            b.resolved_input_profile(),
            InputProfile::native(),
            "no explicit input_profile() call must resolve to today's native default"
        );
    }

    #[test]
    fn no_input_profile_call_defaults_to_native_with_stealth_native() {
        // `Browser::builder()` seeds `stealth: Some(StealthProfile::native())`
        // (stealth ON in native mode, the default path) — resolved input
        // timing must still be exactly today's native default with no
        // explicit call.
        let b = Browser::builder();
        assert_eq!(
            b.resolved_input_profile(),
            InputProfile::native(),
            "no explicit input_profile() call must resolve to today's default for the default stealth path"
        );
    }

    #[test]
    fn no_input_profile_call_defaults_to_spoofed_with_stealth_spoofed() {
        // THE regression case: before `input_profile()`/`resolved_input_profile()`
        // existed, production resolved input timing as
        // `stealth.map_or_else(InputProfile::native, |sp| sp.input_profile())`,
        // so a spoofed-stealth browser got humanized (`spoofed()`) input
        // timing by default. With no explicit `.input_profile(..)` call,
        // that mapping must be preserved — falling back to `native()`
        // unconditionally would silently defeat spoofed stealth's realism.
        let b = Browser::builder().stealth(StealthProfile::spoofed());
        assert_eq!(
            b.resolved_input_profile(),
            InputProfile::spoofed(),
            "no explicit input_profile() call must still follow spoofed stealth's humanized timing"
        );
    }

    #[test]
    fn seed_persists_in_user_data_dir() {
        // Two builders pointed at the same profile dir (no explicit seed) must
        // resolve to the SAME seed: the first writes `.zd_persona_seed`, the
        // second reads it back.
        let dir = tempfile::tempdir().unwrap();
        let s1 = Browser::builder()
            .user_data_dir(dir.path())
            .resolved_persona()
            .unwrap()
            .seed
            .unwrap();
        let s2 = Browser::builder()
            .user_data_dir(dir.path())
            .resolved_persona()
            .unwrap()
            .seed
            .unwrap();
        assert_eq!(s1, s2, "same profile dir → same seed across builders");
    }

    #[test]
    fn explicit_seed_overrides_user_data_dir_persistence() {
        // An explicitly-pinned seed must win over the persisted one.
        let dir = tempfile::tempdir().unwrap();
        let pinned = Browser::builder()
            .persona(Persona::builder().seed(Seed::from_u64(777)).build())
            .user_data_dir(dir.path())
            .resolved_persona()
            .unwrap()
            .seed
            .unwrap();
        assert_eq!(pinned, Seed::from_u64(777));
        // And the persistence file is NOT consulted/created for the pinned seed.
        assert!(!dir.path().join(".zd_persona_seed").exists());
    }

    #[test]
    fn corrupt_seed_file_is_a_hard_error_not_a_silent_rotation() {
        // A `.zd_persona_seed` that exists but doesn't parse as a base-10
        // u64 (hand-edited garbage, or a truncated write that landed on a
        // non-numeric prefix) must fail loudly. The pre-fix behavior
        // silently minted a fresh random identity here — dangerous for a
        // credentialed persistent profile, since the fingerprint would
        // rotate without the caller ever knowing.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".zd_persona_seed"), "not-a-seed").unwrap();

        let err = Browser::builder()
            .user_data_dir(dir.path())
            .resolved_persona()
            .unwrap_err();
        assert!(
            matches!(err, ZendriverError::PersonaSeed { .. }),
            "expected ZendriverError::PersonaSeed, got {err:?}"
        );
    }

    #[test]
    fn truncated_seed_file_is_a_hard_error() {
        // Same defect, different corruption shape: an empty file (as a
        // crash mid-write, pre-atomic-fix, would have left behind).
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".zd_persona_seed"), "").unwrap();

        let err = Browser::builder()
            .user_data_dir(dir.path())
            .resolved_persona()
            .unwrap_err();
        assert!(
            matches!(err, ZendriverError::PersonaSeed { .. }),
            "expected ZendriverError::PersonaSeed, got {err:?}"
        );
    }

    #[test]
    fn concurrent_create_race_converges_on_winners_seed() {
        // Simulates the `AlreadyExists` branch of `write_seed_atomic`
        // directly: by the time this racer's atomic persist runs, another
        // racer has ALREADY fully written+persisted its own seed to `path`
        // (the only way `path` can exist at this point, since nothing else
        // in `persisted_seed` creates it eagerly). The loser must detect the
        // collision and adopt the winner's seed rather than keep the
        // freshly-generated one it was about to persist — no duplicate
        // write, no divergent identity.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".zd_persona_seed");
        let winner = Seed::from_u64(424_242);
        std::fs::write(&path, winner.value().to_string()).unwrap();

        let resolved = write_seed_atomic(dir.path(), &path).unwrap();
        assert_eq!(
            resolved, winner,
            "the loser of the create race must converge on the winner's seed, not mint its own"
        );
    }

    #[test]
    fn concurrent_first_use_across_threads_converges_on_one_seed() {
        // Real (not simulated) concurrency on a brand-new `user_data_dir`:
        // several threads race `persisted_seed` for the very first time.
        // Whichever thread's atomic persist wins, every thread must observe
        // the SAME resolved seed — none may silently keep a value the
        // others don't agree on.
        const RACERS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();
        let barrier = Arc::new(std::sync::Barrier::new(RACERS));

        let handles: Vec<_> = (0..RACERS)
            .map(|_| {
                let dir_path = dir_path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    persisted_seed(&dir_path).unwrap()
                })
            })
            .collect();
        let seeds: Vec<Seed> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let first = seeds[0];
        assert!(
            seeds.iter().all(|s| *s == first),
            "every racing thread must converge on the same seed: {seeds:?}"
        );
    }

    /// Minimal [`TargetObserver`] stub for chain-ordering tests — does
    /// nothing on attach, just carries a distinguishing [`TargetObserver::name`].
    struct NamedObserver(&'static str);

    #[async_trait::async_trait]
    impl TargetObserver for NamedObserver {
        async fn on_target_attached(
            &self,
            _session: PausedSession<'_>,
        ) -> Result<(), ObserverError> {
            Ok(())
        }

        fn name(&self) -> &'static str {
            self.0
        }
    }

    #[test]
    fn observer_chain_ends_with_tab_registrar() {
        // The tab-registrar observer is the ready barrier described on its
        // doc comment: it must run LAST, after stealth, every user-supplied
        // observer (in registration order), and the opt-in shadow-root
        // observer. This is the strongest assertion obtainable without a
        // live Chrome — `assemble_observer_chain` is the exact ordering
        // logic `launch`/`connect` hand to `connect_with_observers`, and
        // observers run serially in registration order (see the transport
        // actor), so this ordering is what makes a `Tab` unobservable via
        // `Browser::tabs`/`Browser::new_tab` until every other observer has
        // finished. A true end-to-end assertion (a `Tab` handle literally
        // not existing until a slow user observer completes) needs a live
        // Chrome target-attach round trip and is out of scope for a unit test.
        let stealth: Arc<dyn TargetObserver> = Arc::new(NamedObserver("stealth-stub"));
        let extra: Vec<Arc<dyn TargetObserver>> = vec![
            Arc::new(NamedObserver("user-1")),
            Arc::new(NamedObserver("user-2")),
        ];
        let registrar = Arc::new(TabRegistrar::new(zendriver_stealth::InputProfile::native()));

        let chain = assemble_observer_chain(Some(stealth), &extra, true, registrar);

        let names: Vec<&str> = chain.iter().map(|o| o.name()).collect();
        assert_eq!(
            names,
            vec![
                "child-auto-attach",
                "stealth-stub",
                "user-1",
                "user-2",
                "force-open-shadow-roots",
                "tab-registrar",
            ],
        );
    }

    #[test]
    fn observer_chain_registrar_last_even_with_no_stealth_or_extras() {
        // Degenerate case: no stealth profile, no user observers, shadow
        // roots off. The registrar must still be present and last.
        let registrar = Arc::new(TabRegistrar::new(zendriver_stealth::InputProfile::native()));
        let chain = assemble_observer_chain(None, &[], false, registrar);
        let names: Vec<&str> = chain.iter().map(|o| o.name()).collect();
        assert_eq!(names, vec!["child-auto-attach", "tab-registrar"]);
    }

    /// [`TargetObserver`] that records the type of each target it is given,
    /// and then the id of each session whose end it is told of.
    struct KindRecorder(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl TargetObserver for KindRecorder {
        fn name(&self) -> &'static str {
            "kind-recorder"
        }

        async fn on_target_attached(
            &self,
            session: PausedSession<'_>,
        ) -> Result<(), ObserverError> {
            let mut kinds = self.0.lock().expect("kinds");
            kinds.push(session.target_info.kind.clone());
            Ok(())
        }

        async fn on_target_detached(&self, session_id: &str) {
            self.0.lock().expect("kinds").push(session_id.to_owned());
        }
    }

    /// `BrowserBuilder::observer` promises `page` and `iframe` targets only,
    /// so the dedicated workers and worklets that Chrome attaches don't
    /// reach a caller's observer, and neither do their ends; they are still
    /// released.
    #[tokio::test]
    async fn a_callers_observer_sees_only_pages_and_iframes() {
        use zendriver_transport::testing::MockConnection;

        let recorder = Arc::new(KindRecorder(std::sync::Mutex::new(Vec::new())));
        let registrar = Arc::new(TabRegistrar::new(zendriver_stealth::InputProfile::native()));
        let callers = [recorder.clone() as Arc<dyn TargetObserver>];
        let chain = assemble_observer_chain(None, &callers, false, registrar);
        let (mut mock, conn) = MockConnection::pair_with_observers(chain);
        for kind in ["page", "iframe", "worker", "worklet"] {
            mock.emit_event(
                "Target.attachedToTarget",
                json!({
                    "sessionId": format!("S-{kind}"),
                    "targetInfo": { "targetId": format!("T-{kind}"), "type": kind, "url": "" },
                    "waitingForDebugger": true,
                }),
            )
            .await;
            loop {
                let (method, id) = mock
                    .recv_cmd_timeout(Duration::from_secs(2))
                    .await
                    .expect("no command");
                mock.reply(id, json!({})).await;
                if method == "Runtime.runIfWaitingForDebugger" {
                    break;
                }
            }
        }
        assert_eq!(*recorder.0.lock().expect("kinds"), ["page", "iframe"]);

        for kind in ["worker", "worklet", "iframe"] {
            let detached = json!({ "sessionId": format!("S-{kind}") });
            mock.emit_event("Target.detachedFromTarget", detached).await;
        }
        // The observers are told in tasks of their own; the iframe's end
        // comes last, so the others' would have been recorded by then.
        for _ in 0..200 {
            if recorder.0.lock().expect("kinds").len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        conn.shutdown();
        assert_eq!(
            *recorder.0.lock().expect("kinds"),
            ["page", "iframe", "S-iframe"]
        );
    }

    /// Chrome reports an out-of-process iframe only to the session of its
    /// parent frame's target, so each page and each such iframe turns on
    /// auto-attach on its own session, while paused. A worker's own session
    /// turns none on.
    #[tokio::test]
    async fn child_auto_attach_arms_the_session_of_a_page_and_of_an_iframe() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![
                Arc::new(ChildTargetAutoAttach) as Arc<dyn TargetObserver>
            ]);
        for (kind, arms) in [("page", true), ("iframe", true), ("worker", false)] {
            let session_id = format!("S-{kind}");
            mock.emit_event(
                "Target.attachedToTarget",
                json!({
                    "sessionId": session_id,
                    "targetInfo": { "targetId": format!("T-{kind}"), "type": kind, "url": "" },
                    "waitingForDebugger": true,
                }),
            )
            .await;
            let budget = Duration::from_secs(2);
            if arms {
                let (method, id) = mock.recv_cmd_timeout(budget).await.expect("no command");
                assert_eq!(method, "Target.setAutoAttach");
                let sent = mock.last_sent().clone();
                assert_eq!(sent["sessionId"], session_id, "{sent}");
                assert_eq!(
                    sent["params"],
                    json!({
                        "autoAttach": true,
                        "waitForDebuggerOnStart": true,
                        "flatten": true,
                        "filter": [
                            { "type": "iframe" },
                            { "type": "worker" },
                            { "type": "worklet" },
                            { "exclude": true },
                        ],
                    }),
                );
                mock.reply(id, json!({})).await;
            }
            let (method, id) = mock.recv_cmd_timeout(budget).await.expect("no command");
            assert_eq!(method, "Runtime.runIfWaitingForDebugger", "{kind}");
            assert_eq!(mock.last_sent()["sessionId"], session_id);
            mock.reply(id, json!({})).await;
        }
        conn.shutdown();
    }

    #[cfg(feature = "geo")]
    #[test]
    fn geo_locale_sets_overlay() {
        let builder = Browser::builder().geo_locale("US");
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale.as_deref(), Some("en-US"));
    }

    #[cfg(feature = "geo")]
    #[test]
    fn geo_locale_preserves_explicit_timezone() {
        // Precedence regression guard: `geo::persona` now derives a
        // `.timezone` in addition to locale/languages. An explicit
        // `.persona_overlay(..)` timezone (with no locale) must survive
        // `.geo_locale(..)` merging in — the merge must be
        // `derived.overlay(existing)`, not `existing.overlay(derived)`,
        // or the derived timezone clobbers the pinned one.
        let overlay = Persona::builder().timezone("Asia/Tokyo").build();
        let builder = Browser::builder().persona_overlay(overlay).geo_locale("US");
        let p = builder.resolved_persona().unwrap();
        assert_eq!(
            p.timezone.as_deref(),
            Some("Asia/Tokyo"),
            "explicit timezone must win over the geo-derived one"
        );
        assert_eq!(p.locale.as_deref(), Some("en-US"));
    }

    /// The fingerprint of `builder`'s stealth profile, resolved the way
    /// `connect` does: without a Chrome binary.
    #[cfg(feature = "geo")]
    fn stealth_fingerprint(builder: &BrowserBuilder) -> Fingerprint {
        let profile = builder.stealth.as_ref().expect("a stealth profile");
        profile
            .resolve_fingerprint(Path::new(""), &[])
            .expect("fingerprint")
    }

    /// Run `builder`'s geo step with [`stealth_fingerprint`].
    #[cfg(feature = "geo")]
    async fn apply_geo(builder: &mut BrowserBuilder) {
        let fingerprint = stealth_fingerprint(builder);
        builder.apply_geo_overlay(&fingerprint).await;
    }

    /// A [`zendriver_stealth::geo::GeoResolver`] stub that always resolves to
    /// a fixed country and counts how many times it was probed, so tests can
    /// assert the probe fired (or, when there was nothing to fill, did NOT
    /// fire).
    #[cfg(feature = "geo")]
    struct StubCountryResolver {
        cc: &'static str,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(feature = "geo")]
    #[async_trait::async_trait]
    impl zendriver_stealth::geo::GeoResolver for StubCountryResolver {
        async fn resolve(&self) -> Option<zendriver_stealth::geo::ResolvedGeo> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            zendriver_stealth::geo::Country::try_from(self.cc)
                .ok()
                .map(|country| zendriver_stealth::geo::ResolvedGeo {
                    country,
                    timezone: None,
                })
        }
    }

    /// A [`zendriver_stealth::geo::GeoResolver`] stub that resolves to a
    /// fixed country AND an exact probe timezone, so tests can assert the
    /// exact zone wins over the country-representative one.
    #[cfg(feature = "geo")]
    struct StubGeoResolver {
        cc: &'static str,
        timezone: Option<&'static str>,
    }

    #[cfg(feature = "geo")]
    #[async_trait::async_trait]
    impl zendriver_stealth::geo::GeoResolver for StubGeoResolver {
        async fn resolve(&self) -> Option<zendriver_stealth::geo::ResolvedGeo> {
            zendriver_stealth::geo::Country::try_from(self.cc)
                .ok()
                .map(|country| zendriver_stealth::geo::ResolvedGeo {
                    country,
                    timezone: self.timezone.map(str::to_string),
                })
        }
    }

    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn geo_resolver_augments_persona_at_launch() {
        // Drives `apply_geo_overlay` directly (no Chrome launched) — a stub
        // resolver reporting "DE" must land as the `de-DE` locale overlay.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut builder = Browser::builder().geo_resolver(StubCountryResolver {
            cc: "DE",
            calls: calls.clone(),
        });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale.as_deref(), Some("de-DE"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A resolver that gives up is NOT "this IP has no country". The
    /// persona quietly keeps its default US-English locale behind whatever
    /// exit IP the proxy actually has, which is the exact incoherence the
    /// geo overlay exists to prevent — and nothing downstream can report
    /// it, so `apply_geo_overlay` has to.
    ///
    /// The resolver here is installed through the public
    /// [`BrowserBuilder::geo_resolver`] and `geo_auto()` is never called,
    /// which is why the warning must not be prefixed with that builder
    /// method's name.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn a_resolver_that_gives_up_warns_without_naming_geo_auto() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // `StubCountryResolver` yields `None` for anything `Country` cannot
        // parse — the stand-in for a probe that failed.
        let mut builder = Browser::builder().geo_resolver(StubCountryResolver {
            cc: "XYZ",
            calls: calls.clone(),
        });
        // Resolved outside the capture: without a Chrome binary, it warns.
        let fingerprint = stealth_fingerprint(&builder);
        let geo_step = builder.apply_geo_overlay(&fingerprint);
        let ((), logs) = crate::log_capture::with_captured_logs(geo_step).await;

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the probe must actually have been attempted",
        );
        let warning = crate::log_capture::sole_warning(&logs);
        assert!(
            warning.starts_with("geo overlay:"),
            "the warning must name the overlay, not a builder method the caller never used: \
             {warning}",
        );
        assert!(
            !warning.contains("geo_auto"),
            "unexpected geo_auto reference: {warning}",
        );
        assert!(
            builder.persona_overlay.is_none(),
            "a failed probe must not invent a locale overlay",
        );
    }

    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn explicit_geo_locale_wins_and_skips_probe() {
        // An explicit `.geo_locale("US")` must win over a `.geo_resolver(..)`
        // reporting a different country, AND the probe must never fire:
        // `geo_locale` sets the language and the timezone, which is all that
        // a probe could fill.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut builder = Browser::builder()
            .geo_locale("US")
            .geo_resolver(StubCountryResolver {
                cc: "DE",
                calls: calls.clone(),
            });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale.as_deref(), Some("en-US"));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "with the language and the timezone set, the probe has nothing to fill"
        );
    }

    /// The MCP layer sets the base `.persona(..)`, not the overlay, so a
    /// locale there must be kept like one in `.persona_overlay(..)`. The
    /// timezone, which the persona leaves unset, still comes from the probe:
    /// "this language, and the exit IP's timezone".
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn base_persona_locale_is_kept_and_the_timezone_is_still_filled() {
        let mut builder = Browser::builder()
            .persona(Persona::builder().locale("ja-JP").build())
            .geo_resolver(StubGeoResolver {
                cc: "DE",
                timezone: Some("Europe/Berlin"),
            });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale.as_deref(), Some("ja-JP"));
        assert_eq!(
            p.languages, None,
            "German languages beside a Japanese locale would be a browser that cannot exist"
        );
        assert_eq!(p.timezone.as_deref(), Some("Europe/Berlin"));
    }

    /// `languages` alone sets the language too: it outranks `locale` (see
    /// `Persona::languages`), so a derived locale beside it would be dead
    /// weight at best. The list is in the base persona, where the probe's
    /// languages once replaced it.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn pinned_languages_are_kept_without_a_derived_locale() {
        let languages = vec!["en-GB".to_string(), "en".to_string()];
        let mut builder = Browser::builder()
            .persona(Persona::builder().languages(languages.clone()).build())
            .geo_resolver(StubGeoResolver {
                cc: "DE",
                timezone: Some("Europe/Berlin"),
            });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.languages, Some(languages));
        assert_eq!(p.locale, None);
        assert_eq!(p.timezone.as_deref(), Some("Europe/Berlin"));
    }

    /// An empty `languages` list counts as unset, so the derived language
    /// must replace it rather than lose to it in the merge.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn an_empty_languages_list_is_filled() {
        let mut builder = Browser::builder()
            .persona_overlay(Persona::builder().languages(Vec::new()).build())
            .geo_resolver(StubGeoResolver {
                cc: "DE",
                timezone: None,
            });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale.as_deref(), Some("de-DE"));
        assert_eq!(
            p.languages,
            Some(vec!["de-DE".to_string(), "de".to_string()])
        );
    }

    /// A timezone in the base `.persona(..)` is as explicit as one in the
    /// overlay: the probe's zone must not replace it.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn base_persona_timezone_is_kept() {
        let mut builder = Browser::builder()
            .persona(Persona::builder().timezone("Asia/Tokyo").build())
            .geo_resolver(StubGeoResolver {
                cc: "US",
                timezone: Some("America/Los_Angeles"),
            });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.timezone.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(p.locale.as_deref(), Some("en-US"));
    }

    /// A pin of the stealth profile sets its part too. That is where MCP's
    /// `browser_stealth_set` puts a timezone or a locale, so the probe must
    /// fill only the other part.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn stealth_profile_pins_are_kept() {
        let geo = || StubGeoResolver {
            cc: "US",
            timezone: Some("America/Los_Angeles"),
        };
        let mut builder = Browser::builder()
            .stealth(StealthProfile::native().timezone("Asia/Tokyo"))
            .geo_resolver(geo());
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(
            p.timezone, None,
            "the profile's timezone must stay in effect"
        );
        assert_eq!(p.locale.as_deref(), Some("en-US"));

        let mut builder = Browser::builder()
            .stealth(StealthProfile::native().locale("ja-JP"))
            .geo_resolver(geo());
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale, None, "the profile's locale must stay in effect");
        assert_eq!(p.languages, None);
        assert_eq!(p.timezone.as_deref(), Some("America/Los_Angeles"));
    }

    /// What counts is the persona as resolved: an empty overlay list hides
    /// the base persona's list, which leaves the language unset.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn an_empty_overlay_list_over_a_base_list_is_filled() {
        let base = Persona::builder()
            .languages(vec!["fr-FR".to_string()])
            .build();
        let mut builder = Browser::builder()
            .persona(base)
            .persona_overlay(Persona::builder().languages(Vec::new()).build())
            .geo_resolver(StubGeoResolver {
                cc: "DE",
                timezone: None,
            });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale.as_deref(), Some("de-DE"));
        assert_eq!(
            p.languages,
            Some(vec!["de-DE".to_string(), "de".to_string()])
        );
    }

    /// With the language and the timezone both set, even across the base
    /// persona and the overlay, there is nothing to fill: no request.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn language_and_timezone_both_set_skips_the_probe() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut builder = Browser::builder()
            .persona(Persona::builder().locale("ja-JP").build())
            .persona_overlay(Persona::builder().timezone("Asia/Tokyo").build())
            .geo_resolver(StubCountryResolver {
                cc: "DE",
                calls: calls.clone(),
            });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.locale.as_deref(), Some("ja-JP"));
        assert_eq!(p.timezone.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn failed_probe_leaves_existing_overlay_untouched() {
        // M4(a): a resolver reporting `None` (network down, bad proxy,
        // unrecognized country, ...) must fail soft — an already-set overlay
        // is left exactly as the caller wrote it.
        struct NoneResolver;
        #[async_trait::async_trait]
        impl zendriver_stealth::geo::GeoResolver for NoneResolver {
            async fn resolve(&self) -> Option<zendriver_stealth::geo::ResolvedGeo> {
                None
            }
        }
        let overlay = Persona::builder().timezone("UTC").build();
        let mut builder = Browser::builder()
            .persona_overlay(overlay)
            .geo_resolver(NoneResolver);
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.timezone.as_deref(), Some("UTC"));
        assert_eq!(p.locale, None);
    }

    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn geo_overlay_merges_with_existing_overlay_fields() {
        // M4(b): a `.persona_overlay(..)` with no locale set (e.g. just
        // `device_memory_gb`) must be preserved AND have the geo-derived
        // locale/languages folded in — the two must compose, not clobber.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let overlay = Persona::builder().device_memory_gb(16).build();
        let mut builder =
            Browser::builder()
                .persona_overlay(overlay)
                .geo_resolver(StubCountryResolver {
                    cc: "DE",
                    calls: calls.clone(),
                });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.device_memory_gb, Some(16));
        assert_eq!(p.locale.as_deref(), Some("de-DE"));
        assert!(p.languages.is_some());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn geo_overlay_preserves_explicit_timezone_while_filling_locale() {
        // A `.persona_overlay(..)` that pins only `.timezone` (no locale)
        // must keep that timezone: the probe's result (here with only the
        // country's representative zone) fills the language alone.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let overlay = Persona::builder().timezone("Asia/Tokyo").build();
        let mut builder =
            Browser::builder()
                .persona_overlay(overlay)
                .geo_resolver(StubCountryResolver {
                    cc: "DE",
                    calls: calls.clone(),
                });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(
            p.timezone.as_deref(),
            Some("Asia/Tokyo"),
            "explicit timezone must survive the geo-derived overlay merge"
        );
        assert_eq!(p.locale.as_deref(), Some("de-DE"));
        assert!(p.languages.is_some());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Core of this change: a resolver that knows the EXACT probe timezone
    /// (e.g. `IpApiResolver` parsing ip-api's `timezone` field) must have
    /// that exact zone land in the resolved persona — NOT the
    /// country-representative zone `geo::persona` would derive alone
    /// (`US` -> `America/New_York`).
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn geo_overlay_uses_exact_probe_timezone_over_representative() {
        let mut builder = Browser::builder().geo_resolver(StubGeoResolver {
            cc: "US",
            timezone: Some("America/Los_Angeles"),
        });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.timezone.as_deref(), Some("America/Los_Angeles"));
        assert_eq!(p.locale.as_deref(), Some("en-US"));
    }

    /// A resolver reporting `timezone: None` (source doesn't know the exact
    /// zone) must fall back to the country-representative zone — same
    /// behavior as before this change.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn geo_overlay_falls_back_to_representative_timezone_when_probe_has_none() {
        let mut builder = Browser::builder().geo_resolver(StubGeoResolver {
            cc: "US",
            timezone: None,
        });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(p.timezone.as_deref(), Some("America/New_York"));
    }

    /// An explicit `.persona_overlay(..)` timezone must win over the
    /// resolver's EXACT probe timezone, not just over the country's
    /// representative one. The probe still runs, for the language.
    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn explicit_timezone_wins_over_exact_probe_timezone() {
        let overlay = Persona::builder().timezone("Asia/Tokyo").build();
        let mut builder =
            Browser::builder()
                .persona_overlay(overlay)
                .geo_resolver(StubGeoResolver {
                    cc: "US",
                    timezone: Some("America/Los_Angeles"),
                });
        apply_geo(&mut builder).await;
        let p = builder.resolved_persona().unwrap();
        assert_eq!(
            p.timezone.as_deref(),
            Some("Asia/Tokyo"),
            "explicit timezone must win over the exact probe timezone"
        );
        assert_eq!(p.locale.as_deref(), Some("en-US"), "locale still fills in");
    }

    #[cfg(feature = "geo")]
    #[tokio::test]
    async fn geo_auto_mirrors_proxy_and_credentials_into_resolver() {
        // M4(c) / C1: `geo_auto()` must thread BOTH the userinfo-stripped
        // server AND its credentials into the `IpApiResolver` it builds, end
        // to end — a wiremock server standing in for the upstream proxy
        // only responds when it sees a `Proxy-Authorization` header. Before
        // the C1 fix, `geo_auto()` only mirrored `p.server` and dropped
        // `p.credentials`, so this probe would have gone out unauthenticated
        // and (against a real auth-requiring proxy) failed with a silent
        // 407.
        let proxy = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::header_exists("Proxy-Authorization"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_string(r#"{"countryCode":"DE"}"#),
            )
            .mount(&proxy)
            .await;

        let builder = Browser::builder()
            .proxy(format!("http://bob:s3cret@{}", proxy.address()))
            .geo_auto();
        let resolver = builder
            .geo_resolver
            .clone()
            .expect("geo_auto sets a resolver");
        assert_eq!(
            resolver.resolve().await.map(|g| g.country),
            Some(zendriver_stealth::geo::Country::try_from("DE").unwrap())
        );
    }

    #[test]
    fn find_chrome_executable_returns_err_when_none_exist() {
        // Force an empty PATH and assert ExecutableNotFound on a system
        // without any default-location binaries. We can't reliably do this
        // cross-platform without mocking, so we just test the type signature
        // by calling the function in a save way:
        let _ = find_chrome_executable();
    }

    #[test]
    fn parse_devtools_line_extracts_ws_url() {
        let line = "DevTools listening on ws://127.0.0.1:54321/devtools/browser/abc-def-123\n";
        assert_eq!(
            parse_devtools_line(line).as_deref(),
            Some("ws://127.0.0.1:54321/devtools/browser/abc-def-123")
        );
    }

    #[test]
    fn parse_devtools_line_returns_none_for_unrelated() {
        assert!(parse_devtools_line("loading extension foo").is_none());
        assert!(parse_devtools_line("DevTools listening on http://x").is_none());
    }

    #[test]
    fn parse_devtools_line_handles_prefixed_log_lines() {
        // Real Chrome stderr is sometimes prefixed with [pid:tid:date:level].
        let line = "[12345:1234:0102/030405.000000:INFO:browser.cc] DevTools listening on ws://localhost:1/devtools/browser/x";
        assert_eq!(
            parse_devtools_line(line).as_deref(),
            Some("ws://localhost:1/devtools/browser/x")
        );
    }

    #[test]
    fn debug_host_port_from_ws_extracts_authority() {
        assert_eq!(
            debug_host_port_from_ws("ws://127.0.0.1:9222/devtools/browser/abc").as_deref(),
            Some("127.0.0.1:9222")
        );
        assert_eq!(
            debug_host_port_from_ws("wss://example.test:1/x").as_deref(),
            Some("example.test:1")
        );
        // No path component still yields the authority.
        assert_eq!(
            debug_host_port_from_ws("ws://localhost:5555").as_deref(),
            Some("localhost:5555")
        );
        // Non-ws schemes / garbage → None.
        assert_eq!(debug_host_port_from_ws("http://x:1/y"), None);
        assert_eq!(debug_host_port_from_ws("nonsense"), None);
    }

    #[test]
    fn build_flags_default_is_headless() {
        let b = BrowserBuilder::new();
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(flags.iter().any(|f| f == "--headless=new"));
        assert!(flags.iter().any(|f| f == "--disable-gpu"));
        assert!(flags.iter().any(|f| f == "--user-data-dir=/tmp/x"));
        assert!(flags.iter().any(|f| f == "--remote-debugging-port=0"));
    }

    #[test]
    fn build_flags_default_still_emits_disable_gpu() {
        let b = Browser::builder();
        let flags = b.build_flags(Path::new("/tmp/zd-test"));
        assert!(flags.iter().any(|f| f == "--disable-gpu"));
    }

    #[test]
    fn build_flags_native_gpu_backend_omits_disable_gpu() {
        let b = Browser::builder().gpu_backend(GpuBackend::Native);
        let flags = b.build_flags(Path::new("/tmp/zd-test"));
        assert!(
            !flags.iter().any(|f| f == "--disable-gpu"),
            "Native backend must not disable the GPU, got: {flags:?}"
        );
        assert!(
            flags.iter().any(|f| f == "--headless=new"),
            "headless must be unaffected by the GPU backend"
        );
    }

    #[test]
    fn build_flags_native_gpu_backend_emits_angle_flags() {
        let b = Browser::builder().gpu_backend(GpuBackend::Native);
        let flags = b.build_flags(Path::new("/tmp/zd-test"));
        assert!(
            flags.iter().any(|f| f == "--use-gl=angle"),
            "got: {flags:?}"
        );
        assert!(
            flags.iter().any(|f| f.starts_with("--use-angle=")),
            "got: {flags:?}"
        );
    }

    #[test]
    fn build_flags_swiftshader_backend_keeps_disable_gpu() {
        let b = Browser::builder().gpu_backend(GpuBackend::SwiftShader);
        let flags = b.build_flags(Path::new("/tmp/zd-test"));
        assert!(flags.iter().any(|f| f == "--disable-gpu"));
    }

    #[test]
    fn build_flags_profile_only_native_backend_omits_disable_gpu() {
        // Backend set only via `StealthProfile::gpu_backend`, never through
        // `BrowserBuilder::gpu_backend` — this is the path Finding 1 missed:
        // `build_flags` used to read only `self.gpu_backend` (`None` here),
        // resolving to `Disabled` and pushing `--disable-gpu` alongside the
        // profile's own `--use-angle=` flags.
        let b =
            Browser::builder().stealth(StealthProfile::native().gpu_backend(GpuBackend::Native));
        let flags = b.build_flags(Path::new("/tmp/zd-test"));
        assert!(
            !flags.iter().any(|f| f == "--disable-gpu"),
            "profile-only Native backend must not disable the GPU, got: {flags:?}"
        );
        assert!(
            flags.iter().any(|f| f.starts_with("--use-angle=")),
            "profile-only Native backend must still emit an ANGLE backend, got: {flags:?}"
        );
    }

    #[test]
    fn build_flags_builder_backend_wins_over_profile_backend() {
        let b = Browser::builder()
            .stealth(StealthProfile::native().gpu_backend(GpuBackend::Native))
            .gpu_backend(GpuBackend::SwiftShader);
        let flags = b.build_flags(Path::new("/tmp/zd-test"));
        assert!(
            flags.iter().any(|f| f == "--disable-gpu"),
            "builder's SwiftShader must win and keep --disable-gpu, got: {flags:?}"
        );
        assert!(
            flags.iter().any(|f| f == "--use-angle=swiftshader"),
            "got: {flags:?}"
        );
        assert!(
            !flags.iter().any(|f| f == "--use-angle=metal"
                || f == "--use-angle=d3d11"
                || f == "--use-angle=vulkan"),
            "the profile's Native backend must not leak through, got: {flags:?}"
        );
    }

    #[test]
    fn build_flags_profile_disabled_backend_is_unchanged() {
        // Profile carries the default `GpuBackend::Disabled` — today's argv
        // must be byte-for-byte identical.
        let b = Browser::builder().stealth(StealthProfile::native());
        let flags = b.build_flags(Path::new("/tmp/zd-test"));
        assert!(flags.iter().any(|f| f == "--disable-gpu"));
    }

    #[test]
    fn merge_launch_flags_preserves_duplicate_multiplicity_for_default_backend() {
        // Regression guard: `merge_launch_flags` must dedup ONLY the ANGLE
        // pair, never any other flag. `build_flags` and the stealth profile's
        // own `shared_stealth_flags` (zendriver-stealth/src/flags.rs) both
        // independently emit `--no-first-run` / `--no-default-browser-check`
        // / `--password-store=basic` — for the default `GpuBackend::Disabled`
        // path (which emits no ANGLE flags at all) the merged argv must still
        // carry those in their original, pre-dedup multiplicity, so the
        // "byte-for-byte today's behavior" guarantee for `Disabled` holds.
        let base = Browser::builder()
            .stealth(StealthProfile::native())
            .build_flags(Path::new("/tmp/zd-test"));
        let extra = StealthProfile::native().build_flags();
        let merged = super::merge_launch_flags(base, extra, GpuBackend::Disabled);

        for dup in [
            "--no-first-run",
            "--no-default-browser-check",
            "--password-store=basic",
        ] {
            assert_eq!(
                merged.iter().filter(|f| *f == dup).count(),
                2,
                "{dup} must appear twice (once from build_flags, once from the \
                 profile) under the default GpuBackend::Disabled, got: {merged:?}"
            );
        }
    }

    /// The `blink-settings` switches in `flags`.
    fn blink_settings_switches(flags: &[String]) -> Vec<&str> {
        flags
            .iter()
            .map(String::as_str)
            .filter(|f| super::blink_settings_value(f).is_some())
            .collect()
    }

    /// The switches that `launch` adds to `builder`'s argv for a headless
    /// launch under its stealth profile.
    fn headless_stealth_flags_of(builder: &BrowserBuilder) -> Vec<String> {
        let profile = builder.stealth.clone().expect("a stealth profile");
        let fingerprint = profile
            .resolve_fingerprint(Path::new(""), &[])
            .expect("fingerprint");
        let observer = StealthObserver::new(profile.clone(), fingerprint);
        builder
            .headless_stealth_flags(&observer, &profile.build_flags())
            .expect("a screen that Chrome accepts")
    }

    #[test]
    fn a_headless_native_launch_gets_a_screen_and_a_window_that_fills_it() {
        let flags = headless_stealth_flags_of(&Browser::builder());
        assert_eq!(flags.len(), 3, "{flags:?}");
        assert!(
            flags[0].starts_with("--screen-info={1920x1080 "),
            "{flags:?}"
        );
        assert_eq!(
            flags[1..],
            ["--window-size=1920,1032", "--window-position=0,0"]
        );
    }

    /// The `--accept-lang` switch that `launch` adds to `builder`'s argv
    /// under its stealth profile.
    fn stealth_language_flag_of(builder: &BrowserBuilder) -> Option<String> {
        let profile = builder.stealth.clone().expect("a stealth profile");
        let fingerprint = profile
            .resolve_fingerprint(Path::new(""), &[])
            .expect("fingerprint");
        let persona = builder.resolved_persona().expect("persona");
        let observer = StealthObserver::with_persona(profile.clone(), fingerprint, persona);
        builder.stealth_language_flag(&observer, &profile.build_flags())
    }

    /// Workers read Chrome's own language list, so a launch must give Chrome
    /// the persona's; and a caller who passes the switch, with `arg` or in
    /// the stealth profile, must keep their own.
    #[test]
    fn a_launch_gives_chrome_the_personas_languages_unless_the_caller_does() {
        let german = || Persona::builder().locale("de-DE").build();
        let builder = Browser::builder().persona_overlay(german());
        assert_eq!(
            stealth_language_flag_of(&builder).as_deref(),
            Some("--accept-lang=de-DE,de")
        );

        let by_arg = Browser::builder()
            .persona_overlay(german())
            .arg("--accept-lang=fr");
        assert_eq!(stealth_language_flag_of(&by_arg), None);
        let by_profile = Browser::builder()
            .persona_overlay(german())
            .stealth(StealthProfile::native().arg("--accept-lang=fr"));
        assert_eq!(stealth_language_flag_of(&by_profile), None);
    }

    #[test]
    fn a_headed_launch_gets_no_screen_switches() {
        let builder = Browser::builder().headless(false);
        assert_eq!(headless_stealth_flags_of(&builder), Vec::<String>::new());
    }

    /// zendriver's window switches describe its own screen, so they go with
    /// it, whether the caller passes `--screen-info` with
    /// `BrowserBuilder::arg` or with the stealth profile's own `arg`.
    #[test]
    fn the_callers_screen_info_drops_all_of_zendrivers_switches() {
        let builder_arg = Browser::builder().arg("--screen-info={1280x720}");
        let profile_arg =
            Browser::builder().stealth(StealthProfile::native().arg("--screen-info={1280x720}"));
        for builder in [builder_arg, profile_arg] {
            assert_eq!(headless_stealth_flags_of(&builder), Vec::<String>::new());
        }
    }

    #[test]
    fn the_callers_window_size_drops_only_zendrivers() {
        let flags = headless_stealth_flags_of(&Browser::builder().arg("--window-size=1280,720"));
        assert!(flags[0].starts_with("--screen-info="), "{flags:?}");
        assert_eq!(flags[1..], ["--window-position=0,0"]);
    }

    /// A configured screen that zendriver would reject doesn't fail the
    /// launch when the caller's `--screen-info` replaces it.
    #[test]
    fn the_callers_screen_info_skips_checking_the_configured_screen() {
        let unusable: zendriver_stealth::ScreenSpec =
            serde_json::from_str(r#"{"width": 1920, "height": 1080, "device_pixel_ratio": 0.25}"#)
                .expect("screen JSON");
        let profile = StealthProfile::native().screen(unusable);
        let fingerprint = profile
            .resolve_fingerprint(Path::new(""), &[])
            .expect("fingerprint");
        let observer = StealthObserver::new(profile.clone(), fingerprint);
        let builder = Browser::builder().stealth(profile.clone());
        assert!(
            builder
                .headless_stealth_flags(&observer, &profile.build_flags())
                .is_err(),
            "zendriver must reject that screen"
        );
        let builder = builder.arg("--screen-info={1366x768}");
        assert_eq!(
            builder
                .headless_stealth_flags(&observer, &profile.build_flags())
                .expect("the caller's screen"),
            Vec::<String>::new()
        );
    }

    /// The argv that `launch` passes to Chrome for `builder`, without the
    /// screen switches (see `headless_stealth_flags_of`).
    fn launch_flags_of(builder: &BrowserBuilder) -> Vec<String> {
        let profile_flags = builder
            .stealth
            .as_ref()
            .map(StealthProfile::build_flags)
            .unwrap_or_default();
        builder.launch_flags(Path::new("/tmp/zd-test"), profile_flags)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn launch_flags_give_headless_pages_a_mouse_unless_stealth_is_off() {
        let mouse = format!(
            "--blink-settings={}",
            StealthProfile::native().pointer_blink_settings().join(",")
        );
        for profile in [StealthProfile::native(), StealthProfile::spoofed()] {
            let flags = launch_flags_of(&Browser::builder().stealth(profile));
            assert_eq!(blink_settings_switches(&flags), [&mouse], "{flags:?}");
        }
        let off = launch_flags_of(&Browser::builder().stealth(StealthProfile::off()));
        assert!(blink_settings_switches(&off).is_empty(), "{off:?}");
        let headed = launch_flags_of(&Browser::builder().headless(false));
        assert!(blink_settings_switches(&headed).is_empty(), "{headed:?}");
    }

    /// The mouse goes in front of the settings of the caller's last
    /// `--blink-settings`, the one Chrome reads: here the stealth profile's,
    /// whose flags come after the builder's.
    #[test]
    #[cfg(target_os = "linux")]
    fn launch_flags_put_the_mouse_in_front_of_the_callers_last_switch() {
        let profile = StealthProfile::native().arg("--blink-settings=from=profile");
        let builder = Browser::builder()
            .stealth(profile.clone())
            .arg("--blink-settings=from=builder");
        let flags = launch_flags_of(&builder);
        let mouse = profile.pointer_blink_settings().join(",");
        let last = format!("--blink-settings={mouse},from=profile");
        assert_eq!(
            blink_settings_switches(&flags),
            ["--blink-settings=from=builder", &last]
        );
    }

    /// Off Linux, Chrome gives headless pages a pointer of its own.
    #[test]
    #[cfg(not(target_os = "linux"))]
    fn launch_flags_add_no_blink_settings_off_linux() {
        let flags = launch_flags_of(&Browser::builder());
        assert!(blink_settings_switches(&flags).is_empty(), "{flags:?}");
    }

    /// The value of each switch named `switch` in `flags`.
    fn switch_values<'a>(flags: &'a [String], switch: &str) -> Vec<&'a str> {
        let named = |flag: &'a String| match super::parse_switch(flag) {
            Some((name, value)) if name == switch => Some(value),
            _ => None,
        };
        flags.iter().filter_map(named).collect()
    }

    /// Chrome reads only the last `--disable-features`, so the base features,
    /// the profile's and the caller's must share one switch. It takes the
    /// union of every `--disable-blink-features` itself.
    #[test]
    fn launch_flags_merge_the_features_of_builder_profile_and_caller() {
        let profile = StealthProfile::native().arg("--enable-features=FromProfile");
        let builder = Browser::builder()
            .stealth(profile)
            .arg("--disable-features=FromCaller,IsolateOrigins")
            .arg("--disable-blink-features=FromCaller")
            .arg("--enable-features=FromCaller");
        let flags = launch_flags_of(&builder);
        assert_eq!(
            switch_values(&flags, "disable-features"),
            [
                "PasswordManagerOnboarding,AutofillServerCommunication,FromCaller,IsolateOrigins,\
                 DisableLoadExtensionCommandLineSwitch,site-per-process"
            ],
        );
        assert_eq!(
            switch_values(&flags, "enable-features"),
            ["FromCaller,FromProfile"],
        );
        assert_eq!(
            switch_values(&flags, "disable-blink-features"),
            ["FromCaller", "AutomationControlled"],
        );
    }

    #[test]
    fn merge_feature_switches_merges_into_the_first_occurrence() {
        let merge = |flags: &[&str]| {
            super::merge_feature_switches(flags.iter().map(|f| f.to_string()).collect())
        };
        assert_eq!(
            merge(&[
                "--a",
                "--disable-features=X,Y",
                "--enable-features=E",
                "-disable-features=Y,,Z",
                "--disable-features",
                "--b",
            ]),
            [
                "--a",
                "--disable-features=X,Y,Z",
                "--enable-features=E",
                "--b"
            ]
        );
        // After `--`, Chrome reads no switches; and one occurrence stays as
        // it is.
        let untouched = ["-enable-features=A,,A", "--", "--enable-features=B"];
        assert_eq!(merge(&untouched), untouched);
    }

    /// `add_blink_settings` of `flags` and the settings `a=1,b=2`.
    fn add_ab(flags: &[&str]) -> Vec<String> {
        let flags = flags.iter().map(|f| f.to_string()).collect();
        super::add_blink_settings(flags, &["a=1", "b=2"])
    }

    #[test]
    fn add_blink_settings_prefixes_the_last_switch_in_any_spelling() {
        assert_eq!(
            add_ab(&["--blink-settings=x=1", "--c", "-blink-settings=b=3"]),
            [
                "--blink-settings=x=1",
                "--c",
                "--blink-settings=a=1,b=2,b=3"
            ]
        );
        for empty in ["--blink-settings", "--blink-settings=", "-blink-settings"] {
            assert_eq!(
                add_ab(&["--blink-settings=x=1", empty]),
                ["--blink-settings=x=1", "--blink-settings=a=1,b=2"]
            );
        }
    }

    #[test]
    fn add_blink_settings_without_a_switch_adds_one_before_any_terminator() {
        assert_eq!(
            add_ab(&["--blink-settingsx=1", "about:blank"]),
            [
                "--blink-settingsx=1",
                "about:blank",
                "--blink-settings=a=1,b=2"
            ]
        );
        assert_eq!(
            add_ab(&["--c", "--", "--blink-settings=x=1"]),
            [
                "--c",
                "--blink-settings=a=1,b=2",
                "--",
                "--blink-settings=x=1"
            ]
        );
    }

    #[test]
    fn add_blink_settings_without_settings_changes_nothing() {
        let flags = vec![
            "--blink-settings=x=1".to_string(),
            "--blink-settings=".to_string(),
        ];
        assert_eq!(super::add_blink_settings(flags.clone(), &[]), flags);
    }

    #[test]
    fn build_flags_headful_never_emits_disable_gpu_regardless_of_backend() {
        for backend in [
            GpuBackend::Disabled,
            GpuBackend::SwiftShader,
            GpuBackend::Native,
        ] {
            let b = Browser::builder().headless(false).gpu_backend(backend);
            let flags = b.build_flags(Path::new("/tmp/zd-test"));
            assert!(
                !flags.iter().any(|f| f == "--disable-gpu"),
                "headful must never disable the GPU, backend={backend:?}"
            );
        }
    }

    #[test]
    fn native_backend_maps_ws_timeout_to_gpu_error() {
        let e = super::launch_timeout_error(GpuBackend::Native);
        assert!(
            matches!(e, BrowserError::GpuBackendUnavailable),
            "Native must report a GPU-specific failure, got: {e:?}"
        );
        // The message must name the knob and the escape hatch, without
        // implying zendriver performed a fallback itself.
        let msg = e.to_string();
        assert!(msg.contains("gpu_backend"), "got: {msg}");
        assert!(msg.contains("SwiftShader"), "got: {msg}");
    }

    #[test]
    fn non_native_backends_keep_the_plain_ws_timeout() {
        assert!(matches!(
            super::launch_timeout_error(GpuBackend::Disabled),
            BrowserError::WsTimeout
        ));
        assert!(matches!(
            super::launch_timeout_error(GpuBackend::SwiftShader),
            BrowserError::WsTimeout
        ));
    }

    /// The status a real `GpuBackend::Native` launch produced on the darwin
    /// dev host (Chrome 150.0.7871.186, Apple M4 Pro) must pass, alongside the
    /// other stems Chrome builds for an accelerated feature.
    #[test]
    fn hardware_webgl_statuses_pass_the_native_check() {
        for status in ["enabled", "enabled_on", "enabled_force", "enabled_force_on"] {
            assert_eq!(
                super::classify_webgl_feature_status(status),
                super::WebglAcceleration::Hardware,
                "{status} reports hardware WebGL and must not fail a Native launch",
            );
        }
    }

    /// Software and unavailable statuses must fail. `enabled_readback` is the
    /// measured `GpuBackend::SwiftShader` status on the same host — a `Native`
    /// launch reporting it landed on the software rasterizer, which is the
    /// whole point of the check.
    #[test]
    fn software_and_unavailable_webgl_statuses_fail_the_native_check() {
        for status in [
            "enabled_readback",
            "software",
            "software_only",
            "disabled_software",
            "disabled_off",
            "disabled_off_ok",
            "unavailable_software",
            "unavailable_off",
            "unavailable_off_ok",
        ] {
            assert_eq!(
                super::classify_webgl_feature_status(status),
                super::WebglAcceleration::NotHardware,
                "{status} is not hardware WebGL and must fail a Native launch",
            );
        }
    }

    /// A status string this build has never seen means "cannot verify", never
    /// "no GPU". Chrome is free to add stems; inventing a failure out of an
    /// unknown one would reject working GPUs.
    #[test]
    fn an_unrecognized_webgl_status_is_unverifiable_not_a_failure() {
        for status in ["", "enabled_quantum", "who_knows", "ENABLED"] {
            assert_eq!(
                super::classify_webgl_feature_status(status),
                super::WebglAcceleration::Unrecognized,
                "{status:?} is unknown, so it must be unverifiable rather than a failure",
            );
        }
    }

    #[test]
    fn build_flags_suppresses_password_popups() {
        let b = BrowserBuilder::new();
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(flags.iter().any(|f| f == "--password-store=basic"));
        assert!(flags.iter().any(|f| f == "--disable-save-password-bubble"));
        assert!(
            flags
                .iter()
                .any(|f| f.contains("PasswordManagerOnboarding"))
        );
    }

    #[test]
    fn build_flags_no_headless_when_disabled() {
        let b = BrowserBuilder::new().headless(false);
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(!flags.iter().any(|f| f.starts_with("--headless")));
        assert!(!flags.iter().any(|f| f == "--disable-gpu"));
    }

    #[test]
    fn build_flags_includes_extra_args_in_order() {
        let b = BrowserBuilder::new()
            .arg("--proxy-server=http://x")
            .arg("--lang=en-US");
        let flags = b.build_flags(Path::new("/tmp/x"));
        let proxy = flags
            .iter()
            .position(|f| f == "--proxy-server=http://x")
            .unwrap();
        let lang = flags.iter().position(|f| f == "--lang=en-US").unwrap();
        assert!(proxy < lang);
    }

    #[test]
    fn proxy_stores_parsed_and_strips_userinfo_arg() {
        let b = Browser::builder().proxy("http://bob:pw@host:3128");
        let p = b.proxy.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(p.server, "http://host:3128");
        assert_eq!(p.credentials, Some(("bob".into(), "pw".into())));
        // proxy_auth auto-wired from userinfo (field only exists under the
        // `interception` feature, which answers the proxy's challenges).
        #[cfg(feature = "interception")]
        assert_eq!(b.proxy_auth, Some(("bob".into(), "pw".into())));

        // At launch, the userinfo-stripped `--proxy-server=` flag is emitted.
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(flags.iter().any(|f| f == "--proxy-server=http://host:3128"));
    }

    /// A proxy URL that doesn't parse fails `launch` and `connect` before they
    /// start or reach a browser (otherwise a missing executable, and an
    /// endpoint on port 1, where nothing listens here, would fail them
    /// another way), with an error that keeps the password out.
    #[tokio::test]
    async fn an_invalid_proxy_url_fails_launch_and_connect() {
        let builder = Browser::builder()
            .executable("/nonexistent/chrome")
            .proxy("bob:s3cret@proxy.example:8080");
        for result in [
            builder.clone().launch().await,
            builder.connect("ws://127.0.0.1:1/devtools/browser/x").await,
        ] {
            let Err(ZendriverError::Navigation(reason)) = result else {
                panic!("expected a Navigation error, got {result:?}");
            };
            assert!(reason.contains("proxy URL"), "{reason}");
            assert!(!reason.contains("s3cret"), "the password leaked: {reason}");
        }
    }

    #[cfg(feature = "interception")]
    #[test]
    fn a_later_proxy_url_replaces_the_credentials_of_an_earlier_one() {
        let b = Browser::builder().proxy("http://bob:pw@one:3128");
        let b = b.proxy("http://amy:pw2@two:3128");
        assert_eq!(b.proxy_auth, Some(("amy".into(), "pw2".into())));
        let b = b.proxy("http://three:3128");
        assert_eq!(b.proxy_auth, None);

        // Credentials given with `proxy_auth` stay.
        let b = Browser::builder()
            .proxy_auth("cat", "pw3")
            .proxy("http://bob:pw@one:3128");
        assert_eq!(b.proxy_auth, Some(("cat".into(), "pw3".into())));
    }

    #[test]
    fn a_later_valid_proxy_url_replaces_an_invalid_one() {
        let b = Browser::builder()
            .proxy("not a url")
            .proxy("http://host:3128");
        assert!(b.check_proxy().is_ok());
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(flags.iter().any(|f| f == "--proxy-server=http://host:3128"));
    }

    #[test]
    fn build_flags_appends_about_blank_start_page() {
        // Default launch must open the initial tab on about:blank (the final
        // positional argument), not Chrome's New Tab Page — the NTP's own
        // requests would otherwise pollute `wait_for_idle`'s in-flight set.
        let flags = BrowserBuilder::new().build_flags(Path::new("/tmp/x"));
        assert_eq!(
            flags.last().map(String::as_str),
            Some("about:blank"),
            "about:blank must be the final positional arg in {flags:?}"
        );
        assert_eq!(
            flags.iter().filter(|f| f.as_str() == "about:blank").count(),
            1,
            "exactly one start page expected in {flags:?}"
        );
    }

    #[test]
    fn build_flags_user_positional_url_suppresses_about_blank() {
        // A caller-supplied positional start URL wins; we must not also append
        // about:blank (which would open a second, blank tab).
        let flags = BrowserBuilder::new()
            .arg("https://example.com")
            .build_flags(Path::new("/tmp/x"));
        assert!(
            !flags.iter().any(|f| f == "about:blank"),
            "explicit positional URL should suppress about:blank in {flags:?}"
        );
        assert_eq!(
            flags.last().map(String::as_str),
            Some("https://example.com"),
            "explicit start URL should remain the final arg in {flags:?}"
        );
    }

    // ----- C4: lang / user_agent / sandbox / channel ---------------------

    #[test]
    fn lang_flag_present() {
        let b = BrowserBuilder::new().lang("en-US");
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(flags.iter().any(|f| f == "--lang=en-US"));
    }

    #[test]
    fn user_agent_flag_present() {
        let b = BrowserBuilder::new().user_agent("MyAgent/1.0");
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(flags.iter().any(|f| f == "--user-agent=MyAgent/1.0"));
    }

    #[test]
    fn sandbox_false_adds_no_sandbox() {
        let b = BrowserBuilder::new().sandbox(false);
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(flags.iter().any(|f| f == "--no-sandbox"));
    }

    #[test]
    fn sandbox_default_on_omits_no_sandbox() {
        // Default builder (sandbox on) must NOT emit --no-sandbox from
        // build_flags. The CI auto-add lives in `launch`, not build_flags,
        // so this is unaffected by the CI env var.
        let b = BrowserBuilder::new();
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(!flags.iter().any(|f| f == "--no-sandbox"));
    }

    // ----- C2: expert mode -----------------------------------------------

    #[test]
    fn expert_adds_web_security_and_site_isolation_flags() {
        let b = BrowserBuilder::new().expert(true);
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(
            flags.iter().any(|f| f == "--disable-web-security"),
            "expected --disable-web-security in {flags:?}"
        );
        assert!(
            flags.iter().any(|f| f == "--disable-site-isolation-trials"),
            "expected --disable-site-isolation-trials in {flags:?}"
        );
    }

    #[test]
    fn expert_off_omits_expert_flags() {
        let flags = BrowserBuilder::new().build_flags(Path::new("/tmp/x"));
        assert!(!flags.iter().any(|f| f == "--disable-web-security"));
        assert!(!flags.iter().any(|f| f == "--disable-site-isolation-trials"));
    }

    // ----- C3: extensions ------------------------------------------------

    #[test]
    fn extensions_add_load_and_disable_except_flags() {
        let b = BrowserBuilder::new().add_extension("a").add_extension("b");
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(
            flags.iter().any(|f| f == "--load-extension=a,b"),
            "expected --load-extension=a,b in {flags:?}"
        );
        assert!(
            flags.iter().any(|f| f == "--disable-extensions-except=a,b"),
            "expected --disable-extensions-except=a,b in {flags:?}"
        );
        assert!(
            flags
                .iter()
                .any(|f| f == "--enable-unsafe-extension-debugging"),
            "expected --enable-unsafe-extension-debugging in {flags:?}"
        );
    }

    #[test]
    fn extensions_force_disable_load_extension_feature_even_off_profile() {
        // Stealth Off + extensions: build_flags is stealth-agnostic, so the
        // DisableLoadExtensionCommandLineSwitch feature must ride in the base
        // --disable-features line whenever extensions are present (otherwise
        // an Off-profile launch silently fails to load them on Chrome 136+).
        let b = BrowserBuilder::new()
            .stealth(StealthProfile::off())
            .add_extension("ext");
        let flags = b.build_flags(Path::new("/tmp/x"));
        assert!(
            flags.iter().any(|f| f.starts_with("--disable-features=")
                && f.contains("DisableLoadExtensionCommandLineSwitch")),
            "expected DisableLoadExtensionCommandLineSwitch in a --disable-features line: {flags:?}"
        );
    }

    #[test]
    fn no_extensions_omits_extension_flags() {
        // Default builder must not emit any extension flags (keeps the default
        // argv + snapshots unchanged).
        let flags = BrowserBuilder::new().build_flags(Path::new("/tmp/x"));
        assert!(!flags.iter().any(|f| f.starts_with("--load-extension")));
        assert!(
            !flags
                .iter()
                .any(|f| f.starts_with("--disable-extensions-except"))
        );
        assert!(
            !flags
                .iter()
                .any(|f| f == "--enable-unsafe-extension-debugging")
        );
        assert!(
            !flags
                .iter()
                .any(|f| f.contains("DisableLoadExtensionCommandLineSwitch")),
            "default build must not carry the extension feature toggle: {flags:?}"
        );
    }

    #[tokio::test]
    async fn resolve_extension_dirs_passes_through_directories() {
        // A directory entry is used as-is (no tempdir allocated).
        let dir = tempfile::tempdir().unwrap();
        let mut exts = vec![dir.path().to_path_buf()];
        let tempdirs = resolve_extension_dirs(&mut exts).await.unwrap();
        assert!(
            tempdirs.is_empty(),
            "directories should not allocate tempdirs"
        );
        assert_eq!(exts, vec![dir.path().to_path_buf()]);
    }

    #[tokio::test]
    async fn resolve_extension_dirs_unzips_crx_to_tempdir() {
        // Build a minimal CRX (CRX3-ish: `Cr24` magic + a fake header, then a
        // ZIP carrying manifest.json) and assert it unzips to a real dir.
        use std::io::Write;
        let mut zip_buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
            w.start_file("manifest.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(br#"{"name":"t","version":"1","manifest_version":3}"#)
                .unwrap();
            w.finish().unwrap();
        }
        // Prepend a token CRX header before the ZIP payload.
        let mut crx = Vec::new();
        crx.extend_from_slice(b"Cr24");
        crx.extend_from_slice(&3u32.to_le_bytes()); // version
        crx.extend_from_slice(&0u32.to_le_bytes()); // header length (ignored)
        crx.extend_from_slice(&zip_buf);

        let crx_file = tempfile::Builder::new().suffix(".crx").tempfile().unwrap();
        std::fs::write(crx_file.path(), &crx).unwrap();

        let mut exts = vec![crx_file.path().to_path_buf()];
        let tempdirs = resolve_extension_dirs(&mut exts).await.unwrap();
        assert_eq!(tempdirs.len(), 1, "crx should allocate one tempdir");
        // The slot was rewritten to the extracted directory…
        assert!(exts[0].is_dir(), "crx slot should resolve to a directory");
        assert_ne!(exts[0], crx_file.path());
        // …and the manifest landed inside it.
        assert!(exts[0].join("manifest.json").is_file());
    }

    #[tokio::test]
    async fn resolve_extension_dirs_errors_on_missing_path() {
        let mut exts = vec![PathBuf::from("/nonexistent/zzz-does-not-exist")];
        let err = resolve_extension_dirs(&mut exts).await.unwrap_err();
        assert!(
            matches!(
                err,
                ZendriverError::Browser(BrowserError::ExtensionLoad { .. })
            ),
            "expected ExtensionLoad, got {err:?}"
        );
    }

    #[test]
    fn channel_brave_resolves_brave_path() {
        // Probe the candidate-path table directly so the test does not
        // require Brave to be installed. Every Brave candidate path must
        // mention "brave" somewhere (per-OS install dirs / binary names),
        // compared case-insensitively (Linux uses lowercase `brave-browser`,
        // macOS/Windows use `Brave Browser` / `Brave-Browser`).
        let paths = candidate_paths_for_channel(Channel::Brave);
        assert!(!paths.is_empty(), "Brave channel must yield candidates");
        assert!(
            paths
                .iter()
                .all(|p| p.to_string_lossy().to_lowercase().contains("brave")),
            "every Brave candidate path should reference Brave: {paths:?}"
        );
    }

    #[test]
    fn channel_edge_resolves_edge_path() {
        let paths = candidate_paths_for_channel(Channel::Edge);
        assert!(!paths.is_empty(), "Edge channel must yield candidates");
        assert!(
            paths
                .iter()
                .all(|p| p.to_string_lossy().to_lowercase().contains("edge")),
            "every Edge candidate path should reference Edge: {paths:?}"
        );
    }

    /// A non-admin Chrome installs itself under `%LOCALAPPDATA%`, which the
    /// candidate table never checked — so discovery found nothing on such a
    /// box and `launch()` failed unless an explicit path was configured.
    ///
    /// Ordering is the other half of the contract: callers take the first
    /// candidate that *exists*, so the machine-wide `Program Files` entries
    /// must stay ahead of the per-user one. This is purely a fallback for
    /// machines that had no answer before; it must never re-point a machine
    /// that already resolves a system-wide install.
    ///
    /// Reads the ambient `LOCALAPPDATA` rather than setting it: `set_var` is
    /// `unsafe` in edition 2024 and the workspace denies `unsafe_code`. Windows
    /// always defines it, so the guard is a formality there.
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_chrome_candidates_include_the_per_user_install_after_program_files() {
        let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) else {
            return;
        };
        let local = PathBuf::from(local);

        let paths = candidate_paths_for_channel(Channel::Chrome);
        let per_user = local.join(r"Google\Chrome\Application\chrome.exe");

        let per_user_at = paths.iter().position(|p| *p == per_user);
        assert!(
            per_user_at.is_some(),
            "the per-user %LOCALAPPDATA% chrome.exe must be a candidate: {paths:?}",
        );

        let program_files_at = paths
            .iter()
            .position(|p| p.to_string_lossy().contains(r"Program Files\Google"));
        if let (Some(system), Some(user)) = (program_files_at, per_user_at) {
            assert!(
                system < user,
                "machine-wide Program Files must be tried before the per-user \
                 install, or a box with both would change which binary it \
                 launches: {paths:?}",
            );
        }
    }

    #[test]
    fn channel_auto_includes_chrome_family_candidates() {
        // Auto preserves the historical first-found behavior: it offers both
        // the Chrome and Chromium fallbacks (so neither a Chrome-only nor a
        // Chromium-only box regresses). `find_chrome_executable()` delegates
        // straight to this table.
        let paths = candidate_paths_for_channel(Channel::Auto);
        assert!(!paths.is_empty(), "Auto must yield candidates");
        let joined = paths
            .iter()
            .map(|p| p.to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
            .join("|");
        assert!(
            joined.contains("chrom"),
            "Auto candidates should reference a Chrome/Chromium binary: {paths:?}"
        );
    }

    #[test]
    fn default_launch_flags_snapshot() {
        let b = BrowserBuilder::new();
        let flags = b.build_flags(std::path::Path::new("/tmp/test-user-data"));
        insta::assert_yaml_snapshot!("default_launch_flags", flags);
    }

    #[tokio::test]
    async fn reconnect_without_ws_url_errors_disconnected() {
        use zendriver_transport::testing::MockConnection;
        // `test_only_browser_from_conn` builds a browser with `ws_url: None`
        // (no real Chrome was dialed), so there's nothing to re-dial — the
        // reconnect attempt must surface `Disconnected` rather than panic or
        // hang.
        let (_mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn);
        let res = browser.reconnect().await;
        assert!(
            matches!(res, Err(ZendriverError::Disconnected)),
            "reconnect with no ws_url must error Disconnected, got {res:?}"
        );
    }

    #[test]
    fn non_headless_launch_flags_snapshot() {
        let b = BrowserBuilder::new().headless(false);
        let flags = b.build_flags(std::path::Path::new("/tmp/test-user-data"));
        insta::assert_yaml_snapshot!("non_headless_launch_flags", flags);
    }

    // ----- TabRegistrar observer (P4 T2) ---------------------------------

    /// Mock-drive a `Target.attachedToTarget` event with `type=page` and
    /// assert the [`TabRegistrar`] inserts the new [`Tab`] into the
    /// browser-wide tabs registry. The initial main tab (manually seeded
    /// by `launch` step 12) accounts for the first entry; this test
    /// confirms a second attach grows the map to 2.
    #[tokio::test]
    async fn tab_registrar_inserts_page_target_into_tabs_map() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        // Seed a `BrowserInner` carrying a synthetic "main" tab — same
        // shape `launch` produces after step 12 (the main tab is inserted
        // under its real `sessionId`; here we use "S1" for the simulated
        // initial target).
        let inner = test_only_inner_from_conn(conn.clone());
        registrar.set_browser(Arc::downgrade(&inner));

        // Sanity: one entry to start.
        assert_eq!(inner.tabs.read().await.len(), 1);

        // Emit the attach event for a second page target. The actor will
        // dispatch the registrar observer; once it returns Ok the actor
        // releases the debugger via `Runtime.runIfWaitingForDebugger`,
        // which is our signal that the observer body finished.
        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S2",
                "targetInfo": {
                    "targetId": "T2",
                    "type": "page",
                    "url": "about:blank",
                    "attached": true,
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        answer_network_enable(&mut mock).await;
        let release_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Runtime.runIfWaitingForDebugger"),
        )
        .await
        .expect("debugger-release did not fire within 2s");
        mock.reply(release_id, json!({})).await;

        // Give the actor a moment to drop its strong ref to the observer's
        // upgraded Arc and let our `inner.tabs` write land.
        for _ in 0..20 {
            if inner.tabs.read().await.len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let tabs = inner.tabs.read().await;
        assert_eq!(tabs.len(), 2, "expected main + new tab in registry");
        assert!(tabs.contains_key("S1"), "main tab still registered");
        assert!(tabs.contains_key("S2"), "new tab registered by observer");

        drop(tabs);
        conn.shutdown();
    }

    /// A registrar over a mock browser connection whose registry holds the
    /// main tab, "S1", with a page target "T2" just attached as session
    /// "S2", paused. Returns the mock and the browser.
    async fn registrar_with_an_attached_page() -> (
        zendriver_transport::testing::MockConnection,
        Arc<BrowserInner>,
    ) {
        let registrar = Arc::new(TabRegistrar::new(zendriver_stealth::InputProfile::native()));
        let (mock, conn) = zendriver_transport::testing::MockConnection::pair_with_observers(vec![
            registrar.clone() as Arc<dyn TargetObserver>,
        ]);
        let inner = test_only_inner_from_conn(conn);
        registrar.set_browser(Arc::downgrade(&inner));
        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S2",
                "targetInfo": {
                    "targetId": "T2",
                    "type": "page",
                    "url": "about:blank",
                    "attached": true,
                },
                "waitingForDebugger": true,
            }),
        )
        .await;
        (mock, inner)
    }

    /// The methods of the commands sent within `window`, in order (consumed).
    async fn commands_within(
        mock: &mut zendriver_transport::testing::MockConnection,
        window: Duration,
    ) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + window;
        let mut methods = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Some((method, _id)) = mock.recv_cmd_timeout(left).await else {
                return methods;
            };
            methods.push(method);
        }
    }

    /// Wait up to 2s for the registry to hold `n` tabs.
    async fn wait_for_tabs(inner: &BrowserInner, n: usize) {
        for _ in 0..200 {
            if inner.tabs.read().await.len() == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the registry did not reach {n} tabs within 2s");
    }

    /// The registrar releases a page target, and registers its tab, only
    /// once the tab's `Network.enable` is answered.
    #[tokio::test]
    async fn registrar_registers_a_tab_only_after_its_network_enable_is_answered() {
        let (mut mock, inner) = registrar_with_an_attached_page().await;
        let enable_id = timeout(Duration::from_secs(2), mock.expect_cmd("Network.enable"))
            .await
            .expect("no Network.enable within 2s");

        // Unanswered: neither released nor registered.
        let sent = commands_within(&mut mock, Duration::from_millis(300)).await;
        assert!(
            !sent.iter().any(|m| m == "Runtime.runIfWaitingForDebugger"),
            "released before Network.enable was answered: {sent:?}"
        );
        assert_eq!(
            inner.tabs.read().await.len(),
            1,
            "registered before Network.enable was answered"
        );

        mock.reply(enable_id, json!({})).await;
        let release_id = timeout(
            Duration::from_secs(2),
            mock.expect_cmd("Runtime.runIfWaitingForDebugger"),
        )
        .await
        .expect("not released within 2s of the answer");
        mock.reply(release_id, json!({})).await;
        wait_for_tabs(&inner, 2).await;
        assert!(inner.tabs.read().await.contains_key("S2"));
    }

    /// A page target whose `Network.enable` Chrome refuses is detached, and
    /// its tab not registered.
    #[tokio::test]
    async fn registrar_detaches_a_target_whose_network_enable_is_refused() {
        let (mut mock, inner) = registrar_with_an_attached_page().await;
        let enable_id = timeout(Duration::from_secs(2), mock.expect_cmd("Network.enable"))
            .await
            .expect("no Network.enable within 2s");
        mock.reply_err(enable_id, -32000, "Not allowed").await;

        let detach_id = timeout(
            Duration::from_secs(2),
            mock.expect_cmd("Target.detachFromTarget"),
        )
        .await
        .expect("not detached within 2s of the refusal");
        assert_eq!(mock.last_sent()["params"]["sessionId"], "S2");
        mock.reply(detach_id, json!({})).await;
        assert_eq!(inner.tabs.read().await.len(), 1);
    }

    /// A page target that Chrome detaches before its `Network.enable` is
    /// answered is skipped quietly: its tab is not registered, and the
    /// registrar neither fails (which would detach the target again) nor
    /// waits for the answer.
    #[tokio::test]
    async fn registrar_skips_a_target_detached_before_its_network_enable_is_answered() {
        let (mut mock, inner) = registrar_with_an_attached_page().await;
        let _enable_id = timeout(Duration::from_secs(2), mock.expect_cmd("Network.enable"))
            .await
            .expect("no Network.enable within 2s");
        mock.emit_event(
            "Target.detachedFromTarget",
            json!({ "sessionId": "S2", "targetId": "T2" }),
        )
        .await;

        // The registrar returning Ok is what makes the actor release the
        // (gone) target; returning Err would make it detach instead.
        let sent = commands_within(&mut mock, Duration::from_millis(500)).await;
        assert!(
            sent.iter().any(|m| m == "Runtime.runIfWaitingForDebugger"),
            "the registrar did not return Ok promptly: {sent:?}"
        );
        assert!(
            !sent.iter().any(|m| m == "Target.detachFromTarget"),
            "the registrar failed: {sent:?}"
        );
        assert_eq!(inner.tabs.read().await.len(), 1);
    }

    /// A page target whose `Network.enable` goes unanswered past
    /// [`NETWORK_ENABLE_BUDGET`] is still released and registered (with a
    /// warning), the command left in flight: an existing page attached by
    /// `connect` or `reconnect` may be busy running script, which is what
    /// answers the command.
    #[tokio::test]
    async fn registrar_registers_a_tab_whose_network_enable_is_slow() {
        let (mut mock, inner) = registrar_with_an_attached_page().await;
        let enable_id = timeout(Duration::from_secs(2), mock.expect_cmd("Network.enable"))
            .await
            .expect("no Network.enable within 2s");

        let release_id = timeout(
            crate::tab::NETWORK_ENABLE_BUDGET + Duration::from_secs(2),
            mock.expect_cmd("Runtime.runIfWaitingForDebugger"),
        )
        .await
        .expect("not released within 2s past the enable budget");
        mock.reply(release_id, json!({})).await;
        wait_for_tabs(&inner, 2).await;
        // The late answer is consumed, not an error.
        mock.reply(enable_id, json!({})).await;
    }

    /// `finish_connect` returns only once the main tab's `Network.enable` is
    /// answered (or, past what this test waits, its budget has run out: see
    /// `Tab::enable_network`).
    #[tokio::test]
    async fn finish_connect_returns_only_after_the_main_tabs_network_enable_is_answered() {
        let (mut mock, args) = finish_connect_args(Vec::new());
        let mut fut = tokio::spawn(finish_connect(args));
        answer_targets(&mut mock, one_page()).await;
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;
        let enable_id = timeout(Duration::from_secs(2), mock.expect_cmd("Network.enable"))
            .await
            .expect("no Network.enable within 2s");

        assert!(
            timeout(Duration::from_millis(300), &mut fut).await.is_err(),
            "finish_connect returned before the main tab's Network.enable was answered"
        );

        mock.reply(enable_id, json!({})).await;
        let inner = timeout(Duration::from_secs(2), fut)
            .await
            .expect("finish_connect did not return within 2s of the answer")
            .unwrap()
            .unwrap();
        inner.conn.shutdown();
    }

    /// An observer that holds each target's chain until its `Notify` gets a
    /// permit.
    struct Gate(Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl TargetObserver for Gate {
        fn name(&self) -> &'static str {
            "gate"
        }

        async fn on_target_attached(&self, _: PausedSession<'_>) -> Result<(), ObserverError> {
            self.0.notified().await;
            Ok(())
        }
    }

    /// `finish_connect` returns the main tab that the registrar set up on the
    /// session that auto-attach opened on the main target, once the observer
    /// chain on that session has run, and attaches the target no second time:
    /// a second attach ran the chain once more, and nothing waited for either
    /// run.
    #[tokio::test]
    async fn finish_connect_returns_the_main_tab_once_its_observers_ran() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let (mut mock, args) = finish_connect_args(vec![Arc::new(Gate(gate.clone()))]);
        let fut = tokio::spawn(finish_connect(args));
        answer_targets(&mut mock, one_page()).await;
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;

        let mut sent = commands_within(&mut mock, Duration::from_millis(300)).await;
        assert_eq!(sent, Vec::<String>::new(), "sent while the observers ran");

        gate.notify_one();
        loop {
            let (method, id) = mock
                .recv_cmd_timeout(Duration::from_secs(2))
                .await
                .expect("no Network.enable within 2s of the observers' finish");
            let enable = method == "Network.enable";
            sent.push(method);
            if enable {
                mock.reply(id, json!({})).await;
                break;
            }
        }
        let inner = fut.await.unwrap().unwrap();
        while let Some((method, _)) = mock.try_recv_cmd() {
            sent.push(method);
        }
        assert!(
            !sent.iter().any(|m| m == "Target.attachToTarget"),
            "attached the main target once more: {sent:?}"
        );
        let main_tab = inner.main_tab.get().unwrap();
        assert_eq!(main_tab.session().session_id(), Some("S1"));
        assert!(inner.tabs.read().await.contains_key("S1"));
        inner.conn.shutdown();
    }

    /// An observer that fails on each target.
    struct Fail;

    #[async_trait::async_trait]
    impl TargetObserver for Fail {
        fn name(&self) -> &'static str {
            "fail"
        }

        async fn on_target_attached(&self, _: PausedSession<'_>) -> Result<(), ObserverError> {
            Err(ObserverError::Other("no".into()))
        }
    }

    /// When an observer fails on the main target, and so the transport
    /// detaches it, `finish_connect` fails at once, instead of handing out a
    /// main tab without its setup or waiting out its setup budget.
    #[tokio::test]
    async fn finish_connect_fails_at_once_when_an_observer_fails_on_the_main_target() {
        let (mut mock, args) = finish_connect_args(vec![Arc::new(Fail)]);
        let fut = tokio::spawn(finish_connect(args));
        answer_targets(&mut mock, one_page()).await;
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;
        let id = mock.expect_cmd("Target.detachFromTarget").await;
        mock.reply(id, json!({})).await;
        let detached = json!({ "sessionId": "S1", "targetId": "T1" });
        mock.emit_event("Target.detachedFromTarget", detached).await;

        let err = timeout(Duration::from_secs(2), fut)
            .await
            .expect("finish_connect did not fail within 2s of the detach")
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(err, ZendriverError::TabSetup { ref target_id, ref reason }
                if target_id == "T1" && reason.contains("detached")),
            "{err:?}"
        );
    }

    /// The detach of a session that an observer opened on the main target
    /// itself doesn't end the wait for the main tab: only the detach of the
    /// session that auto-attach opened, on which the chain runs, does.
    #[tokio::test]
    async fn finish_connect_ignores_the_detach_of_another_session_of_the_main_target() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let (mut mock, args) = finish_connect_args(vec![Arc::new(Gate(gate.clone()))]);
        let fut = tokio::spawn(finish_connect(args));
        answer_targets(&mut mock, one_page()).await;
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;
        emit_page_attach(&mock, "T1", "S9", "about:blank").await;
        let detached = json!({ "sessionId": "S9", "targetId": "T1" });
        mock.emit_event("Target.detachedFromTarget", detached).await;

        gate.notify_one();
        answer_network_enable(&mut mock).await;
        let inner = timeout(Duration::from_secs(2), fut)
            .await
            .expect("finish_connect did not return within 2s")
            .unwrap()
            .unwrap();
        assert_eq!(inner.main_tab.get().unwrap().target_id(), "T1");
        inner.conn.shutdown();
    }

    /// After an overflow swallowed auto-attach's attach of the target, the
    /// detach of a session that an observer opened on it can't be told from
    /// a failed setup, so it doesn't fail the wait: only the deadline does.
    #[tokio::test(start_paused = true)]
    async fn wait_for_tab_learns_no_session_after_an_overflow() {
        let (mock, conn) =
            zendriver_transport::testing::MockConnection::pair_with_session_queue_capacity(1);
        let inner = test_only_inner_with(conn.clone(), |inner| {
            inner.tab_setup_budget = Duration::from_secs(1);
        });
        let mut events = inner.tab_setup_events();
        let waiting = tokio::spawn({
            let inner = inner.clone();
            async move { inner.wait_for_tab(&mut events, "T7").await }
        });
        // Auto-attach's attach of T7 is lost in the overflow.
        for (target, session) in [("T2", "S2"), ("T3", "S3"), ("T7", "S7")] {
            emit_page_attach(&mock, target, session, "about:blank").await;
        }
        // Let the waiter read the queue and subscribe again.
        tokio::time::sleep(Duration::from_millis(10)).await;
        emit_page_attach(&mock, "T7", "S9", "about:blank").await;
        // Let the waiter read the attach before the detach comes (the queue
        // holds one event).
        tokio::time::sleep(Duration::from_millis(10)).await;
        let detached = json!({ "sessionId": "S9", "targetId": "T7" });
        mock.emit_event("Target.detachedFromTarget", detached).await;

        let err = waiting.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ZendriverError::TabSetup { ref reason, .. } if reason.contains("budget")),
            "{err:?}"
        );
        conn.shutdown();
    }

    /// `finish_connect` gives up on a main tab that isn't set up within its
    /// setup budget.
    #[tokio::test(start_paused = true)]
    async fn finish_connect_gives_up_on_a_main_tab_not_set_up_within_the_budget() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let (mut mock, mut args) = finish_connect_args(vec![Arc::new(Gate(gate))]);
        args.tab_setup_budget = Duration::from_secs(1);
        let fut = tokio::spawn(finish_connect(args));
        answer_targets(&mut mock, one_page()).await;
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;

        let err = fut.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ZendriverError::TabSetup { ref target_id, ref reason }
                if target_id == "T1" && reason.contains("budget of 1s")),
            "{err:?}"
        );
    }

    /// `connect` fails when the connection drops while it waits for the
    /// user's other tabs, instead of returning a browser that can do nothing.
    #[tokio::test]
    async fn finish_connect_fails_when_the_connection_drops_while_it_waits_for_a_tab() {
        let (mut mock, args) = finish_connect_args(Vec::new());
        let fut = tokio::spawn(finish_connect(args));
        let two_pages = json!({ "targetInfos": [
            { "targetId": "T1", "type": "page", "url": "about:blank" },
            { "targetId": "T2", "type": "page", "url": "about:blank" },
        ] });
        answer_targets(&mut mock, two_pages).await;
        answer_auto_attach(&mut mock, &[("T1", "S1"), ("T2", "S2")]).await;
        // Set up the main tab, leave the other one waiting, and give the
        // main tab's registration a moment, so that the drop hits the wait
        // for the other tab.
        loop {
            let id = timeout(Duration::from_secs(2), mock.expect_cmd("Network.enable"))
                .await
                .expect("no Network.enable of the main tab within 2s");
            if mock.last_sent()["sessionId"] == "S1" {
                mock.reply(id, json!({})).await;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        mock.disconnect();

        let err = timeout(Duration::from_secs(5), fut)
            .await
            .expect("finish_connect did not return within 5s of the drop")
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, ZendriverError::Disconnected), "{err:?}");
    }

    /// The main tab is set up even when its page is one of Chrome's own,
    /// which the registrar doesn't set up for other targets: on `connect`,
    /// the user's first tab may be a `chrome://newtab/`.
    #[tokio::test]
    async fn finish_connect_sets_up_a_main_tab_on_a_chrome_page() {
        let (mut mock, args) = finish_connect_args(Vec::new());
        let fut = tokio::spawn(finish_connect(args));
        let newtab = json!({ "targetId": "T1", "type": "page", "url": "chrome://newtab/" });
        answer_targets(&mut mock, json!({ "targetInfos": [newtab] })).await;
        let id = mock.expect_cmd("Target.setAutoAttach").await;
        emit_page_attach(&mock, "T1", "S1", "chrome://newtab/").await;
        mock.reply(id, json!({})).await;
        answer_network_enable(&mut mock).await;

        let inner = fut.await.unwrap().unwrap();
        assert_eq!(inner.main_tab.get().unwrap().target_id(), "T1");
        inner.conn.shutdown();
    }

    /// The `TabRegistrar` gives a page tab whose `browserContextId` has
    /// registered proxy credentials in `BrowserInner.context_proxy_auth`
    /// those credentials — no per-tab boilerplate. Drives the install
    /// (`Fetch.enable { handleAuthRequests: true }`) then a simulated auth
    /// challenge, and asserts `Fetch.continueWithAuth` carries the
    /// registered credentials.
    #[cfg(feature = "interception")]
    #[tokio::test]
    async fn tab_registrar_installs_context_proxy_auth() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        // Seed credentials for context CTX1.
        let inner = test_only_inner_with(conn.clone(), |inner| {
            inner.context_proxy_auth.get_mut().insert(
                "CTX1".into(),
                ("bob".to_string(), "s3cret".to_string()).into(),
            );
        });
        registrar.set_browser(Arc::downgrade(&inner));

        // Attach a page target that belongs to CTX1.
        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S2",
                "targetInfo": {
                    "targetId": "T2",
                    "type": "page",
                    "url": "about:blank",
                    "attached": true,
                    "browserContextId": "CTX1",
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        answer_network_enable(&mut mock).await;
        // The install sends `Fetch.enable { handleAuthRequests: true }`.
        let enable_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Fetch.enable"),
        )
        .await
        .expect("Fetch.enable not sent");
        let enable = mock.last_sent();
        assert_eq!(enable["params"]["handleAuthRequests"], true);
        mock.reply(enable_id, json!({})).await;

        // Simulate an auth challenge; the tab's interception must answer
        // with the creds. Scoped to session S2: the tab's interception only
        // reads its own session's events.
        mock.emit_event_for_session(
            "Fetch.authRequired",
            json!({
                "requestId": "R1",
                "authChallenge": { "source": "Proxy", "origin": "http://proxy", "scheme": "basic", "realm": "" },
            }),
            "S2",
        )
        .await;

        let auth_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Fetch.continueWithAuth"),
        )
        .await
        .expect("Fetch.continueWithAuth not sent");
        let sent = mock.last_sent();
        assert_eq!(
            sent["params"]["authChallengeResponse"]["response"],
            "ProvideCredentials"
        );
        assert_eq!(sent["params"]["authChallengeResponse"]["username"], "bob");
        assert_eq!(
            sent["params"]["authChallengeResponse"]["password"],
            "s3cret"
        );
        mock.reply(auth_id, json!({})).await;

        conn.shutdown();
    }

    /// A page tab whose context has both tracker blocking (`tracker_matcher`)
    /// and per-context proxy auth (`context_proxy_auth`) gets both: the
    /// credentials, and `browser.trackers` as its first entry, both applied
    /// before the target resumes.
    #[cfg(all(test, feature = "tracker-blocking"))]
    #[tokio::test]
    async fn tab_registrar_applies_tracker_blocking_and_auth_before_the_target_runs() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        // Seed both a tracker matcher and proxy credentials for CTX1.
        let inner = test_only_inner_with(conn.clone(), |inner| {
            inner.context_proxy_auth.get_mut().insert(
                "CTX1".into(),
                ("bob".to_string(), "s3cret".to_string()).into(),
            );
            inner.tracker_matcher = Some(Arc::new(crate::HostMatcher::new([
                "evil.example".to_string()
            ])));
        });
        registrar.set_browser(Arc::downgrade(&inner));

        // Attach a page target that belongs to CTX1 — both tracker-blocking
        // and context proxy auth apply to this tab.
        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S2",
                "targetInfo": {
                    "targetId": "T2",
                    "type": "page",
                    "url": "about:blank",
                    "attached": true,
                    "browserContextId": "CTX1",
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        let mut sent = Vec::new();
        while let Some((method, id)) = mock
            .recv_cmd_timeout(std::time::Duration::from_millis(300))
            .await
        {
            sent.push((method, mock.last_sent()["params"].clone()));
            mock.reply(id, json!({})).await;
        }
        let methods: Vec<&str> = sent.iter().map(|(m, _)| m.as_str()).collect();
        let enables: Vec<&serde_json::Value> = sent
            .iter()
            .filter(|(m, _)| m == "Fetch.enable")
            .map(|(_, p)| p)
            .collect();
        let last = enables
            .last()
            .unwrap_or_else(|| panic!("no Fetch.enable: {methods:?}"));
        assert_eq!(last["handleAuthRequests"], true);
        assert_eq!(
            last["patterns"],
            json!([{ "urlPattern": "*", "requestStage": "Request" }])
        );
        let resumed = methods
            .iter()
            .position(|m| *m == "Runtime.runIfWaitingForDebugger")
            .unwrap_or_else(|| panic!("never resumed: {methods:?}"));
        let enabled_after = methods[resumed..].contains(&"Fetch.enable");
        assert!(
            !enabled_after,
            "a Fetch.enable after the resume: {methods:?}"
        );

        // The credentials alone ask for the same patterns: the entry itself
        // shows that tracker blocking is on, and it blocks a tracker.
        let tab = inner.tabs.read().await.get("S2").cloned().unwrap();
        let snapshot = tab.interceptor().snapshot(false).await.unwrap();
        assert_eq!(snapshot.entries[0].label.as_deref(), Some(TRACKER_LABEL));
        assert_eq!(tab.tracker_blocking(), Some(snapshot.entries[0].id));
        assert!(snapshot.proxy_auth.is_some());
        let tracker = json!({
            "requestId": "R1",
            "request": { "url": "https://cdn.evil.example/t.js", "method": "GET", "headers": {} },
        });
        mock.emit_event_for_session("Fetch.requestPaused", tracker, "S2")
            .await;
        mock.expect_cmd("Fetch.failRequest").await;
        assert_eq!(
            mock.last_sent()["params"],
            json!({ "requestId": "R1", "errorReason": "BlockedByClient" })
        );

        conn.shutdown();
    }

    // ----- Browser::new_tab + tabs + tab_count (P4 T3) -------------------

    /// When an observer fails on a new tab's target, so that the transport
    /// detaches it, `new_tab` fails with `TabSetup`, and closes the target,
    /// which no `Tab` would track.
    #[tokio::test]
    async fn new_tab_closes_the_target_when_its_tab_is_not_set_up() {
        let registrar = Arc::new(TabRegistrar::new(zendriver_stealth::InputProfile::native()));
        let (mut mock, conn) =
            zendriver_transport::testing::MockConnection::pair_with_observers(vec![
                Arc::new(Fail),
                registrar.clone(),
            ]);
        let inner = test_only_inner_from_conn(conn);
        registrar.set_browser(Arc::downgrade(&inner));
        let browser = Browser {
            inner: inner.clone(),
        };
        let fut = tokio::spawn(async move { browser.new_tab().await });

        let id = mock.expect_cmd("Target.createTarget").await;
        mock.reply(id, json!({ "targetId": "T2" })).await;
        emit_page_attach(&mock, "T2", "S2", "about:blank").await;
        let id = mock.expect_cmd("Target.detachFromTarget").await;
        mock.reply(id, json!({})).await;
        let detached = json!({ "sessionId": "S2", "targetId": "T2" });
        mock.emit_event("Target.detachedFromTarget", detached).await;
        let id = timeout(
            Duration::from_secs(2),
            mock.expect_cmd("Target.closeTarget"),
        )
        .await
        .expect("the target was not closed within 2s");
        assert_eq!(mock.last_sent()["params"]["targetId"], "T2");
        mock.reply(id, json!({ "success": true })).await;

        let err = fut.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ZendriverError::TabSetup { ref target_id, .. } if target_id == "T2"),
            "{err:?}"
        );
        inner.conn.shutdown();
    }

    /// End-to-end mock-drive of [`Browser::new_tab`]: send `Target.createTarget`,
    /// emit the corresponding `Target.attachedToTarget`, and assert the
    /// returned [`Tab`] matches the target_id from the create response while
    /// [`Browser::tabs`] grows to 2 entries.
    #[tokio::test]
    async fn new_tab_creates_target_then_returns_registered_tab() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        // Same launch-step-12 shape as the T2 test: synthetic main tab seeded
        // under S1/T1 so the registry starts at len=1.
        let inner = test_only_inner_from_conn(conn.clone());
        registrar.set_browser(Arc::downgrade(&inner));
        let browser = Browser {
            inner: inner.clone(),
        };

        // Drive `Browser::new_tab` from a spawned task so we can satisfy
        // both the `Target.createTarget` reply AND the
        // `Runtime.runIfWaitingForDebugger` reply from this thread.
        let fut = tokio::spawn({
            let b = browser.clone();
            async move { b.new_tab().await }
        });

        // Satisfy Target.createTarget with the targetId we will use in the
        // attach event below.
        let create_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Target.createTarget"),
        )
        .await
        .expect("Target.createTarget not sent within 2s");
        assert_eq!(mock.last_sent()["params"]["url"], "about:blank");
        mock.reply(create_id, json!({ "targetId": "T2" })).await;

        // Emit the attach event for the new target — this fires the
        // TabRegistrar observer which inserts T2 into `inner.tabs`.
        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S2",
                "targetInfo": {
                    "targetId": "T2",
                    "type": "page",
                    "url": "about:blank",
                    "attached": true,
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        answer_network_enable(&mut mock).await;
        // Actor releases the debugger after the observer returns Ok.
        let release_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Runtime.runIfWaitingForDebugger"),
        )
        .await
        .expect("debugger-release did not fire within 2s");
        mock.reply(release_id, json!({})).await;

        // `Browser::new_tab` wakes when the registrar inserts the tab —
        // give it up to 2s wall-clock to see that.
        let new_tab = tokio::time::timeout(std::time::Duration::from_secs(2), fut)
            .await
            .expect("new_tab future did not resolve within 2s")
            .expect("spawned task panicked")
            .expect("new_tab returned Err");

        assert_eq!(new_tab.target_id(), "T2");
        assert_eq!(browser.tab_count().await, 2);
        let all = browser.tabs().await;
        assert_eq!(all.len(), 2);
        let target_ids: std::collections::HashSet<_> =
            all.iter().map(|t| t.target_id().to_string()).collect();
        assert!(target_ids.contains("T1"));
        assert!(target_ids.contains("T2"));

        conn.shutdown();
    }

    /// [`Browser::new_window_at`] must pass `newWindow: true` to
    /// `Target.createTarget` (vs `new_tab_at`, which omits the flag), while
    /// reusing the same registrar-wait registration path.
    #[tokio::test]
    async fn new_window_at_passes_new_window_true() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        let inner = test_only_inner_from_conn(conn.clone());
        registrar.set_browser(Arc::downgrade(&inner));
        let browser = Browser {
            inner: inner.clone(),
        };

        let fut = tokio::spawn({
            let b = browser.clone();
            async move { b.new_window_at("https://example.com").await }
        });

        let create_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Target.createTarget"),
        )
        .await
        .expect("Target.createTarget not sent within 2s");
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["url"], "https://example.com");
        assert_eq!(
            sent["params"]["newWindow"], true,
            "new_window_at must set newWindow:true"
        );
        mock.reply(create_id, json!({ "targetId": "TW" })).await;

        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "SW",
                "targetInfo": {
                    "targetId": "TW",
                    "type": "page",
                    "url": "https://example.com",
                    "attached": true,
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        answer_network_enable(&mut mock).await;
        let release_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Runtime.runIfWaitingForDebugger"),
        )
        .await
        .expect("debugger-release did not fire within 2s");
        mock.reply(release_id, json!({})).await;

        let win = tokio::time::timeout(std::time::Duration::from_secs(2), fut)
            .await
            .expect("new_window_at future did not resolve within 2s")
            .expect("spawned task panicked")
            .expect("new_window_at returned Err");
        assert_eq!(win.target_id(), "TW");

        conn.shutdown();
    }

    /// Mock-drive a `Target.detachedFromTarget` event with the second tab's
    /// `sessionId` and assert the [`TabRegistrar::on_target_detached`]
    /// handler removes it from the browser-wide tabs registry. Counterpart
    /// to the attach-event test above; together they cover the registry's
    /// full lifecycle wired through actor → observer.
    #[tokio::test]
    async fn tab_registrar_removes_session_on_detached_event() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        // Seed `BrowserInner` with two tabs (S1/T1 = main, S2/T2 = extra).
        let inner = test_only_inner_from_conn(conn.clone());
        let session = SessionHandle::new(conn.clone(), "S2");
        let extra_tab = Tab::new_for_test_in(session, Arc::downgrade(&inner), "T2", None);
        inner.tabs.write().await.insert("S2".to_string(), extra_tab);
        registrar.set_browser(Arc::downgrade(&inner));

        assert_eq!(inner.tabs.read().await.len(), 2);

        // The actor dispatches `on_target_detached` from a background
        // `tokio::spawn`, so emit the event then poll until the registry
        // shrinks (same pattern as the attach test above).
        mock.emit_event(
            "Target.detachedFromTarget",
            json!({ "sessionId": "S2", "targetId": "T2" }),
        )
        .await;

        for _ in 0..50 {
            if inner.tabs.read().await.len() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let tabs = inner.tabs.read().await;
        assert_eq!(tabs.len(), 1, "expected S2 to be removed from registry");
        assert!(tabs.contains_key("S1"), "main tab still registered");
        assert!(!tabs.contains_key("S2"), "detached tab removed");

        drop(tabs);
        conn.shutdown();
    }

    // ----- Browser::cookies (P4 T10) -------------------------------------

    /// [`Browser::cookies`] returns a [`crate::CookieJar`] bound to the
    /// browser's root [`zendriver_transport::Connection`]. A `.set(...)` call
    /// must dispatch `Storage.setCookies` on that connection — confirming the
    /// jar shares the browser's CDP channel (not a per-tab session channel).
    #[tokio::test]
    async fn browser_cookies_returns_jar_bound_to_browser_connection() {
        use crate::cookies::Cookie;
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());
        let jar = browser.cookies();

        let fut = tokio::spawn(async move {
            jar.set(Cookie {
                name: "sid".into(),
                value: "abc".into(),
                domain: ".example.com".into(),
                path: "/".into(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
                url: None,
                ..Default::default()
            })
            .await
        });

        let id = mock.expect_cmd("Storage.setCookies").await;
        let params = &mock.last_sent()["params"];
        let arr = params["cookies"]
            .as_array()
            .expect("setCookies payload must carry a cookies array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "sid");
        // Browser-scope command — no session_id.
        assert!(mock.last_sent().get("sessionId").is_none());
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    /// Smoke test for the empty-tabs case: [`Browser::tabs`] returns a
    /// (typically 1-entry) snapshot and [`Browser::tab_count`] agrees.
    #[tokio::test]
    async fn tabs_and_tab_count_agree_on_initial_state() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (_mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        let inner = test_only_inner_from_conn(conn.clone());
        let browser = Browser { inner };

        assert_eq!(browser.tab_count().await, 1);
        let tabs = browser.tabs().await;
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].target_id(), "T1");

        conn.shutdown();
    }

    // ----- OOPIF Frame attach (P4 T16) -----------------------------------

    /// Mock-drive a `Target.attachedToTarget` event with `type=iframe` and
    /// a `targetId` that matches an already-known frame_id in the parent
    /// tab's frames map. Asserts the [`TabRegistrar`] dispatches to the
    /// OOPIF branch (instead of the page branch) and replaces the parent's
    /// same-id frame entry with a [`crate::frame::Frame`] whose session is
    /// the OOPIF's distinct child session (`S2` in the fixture, not the
    /// parent tab's `S1`).
    ///
    /// The pre-seeded parent-frame entry simulates the
    /// `Page.frameAttached` event a real Chrome would emit on the parent's
    /// session before announcing the OOPIF target — `register_oopif_frame`
    /// uses that entry to locate the owning tab.
    #[tokio::test]
    async fn tab_registrar_attaches_oopif_frame_under_parent_tab() {
        use crate::frame::Frame;
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        // Seed BrowserInner with one parent tab.
        let inner = test_only_inner_from_conn(conn.clone());
        registrar.set_browser(Arc::downgrade(&inner));

        // Pre-seed the parent tab's frames map after `Arc::new_cyclic`
        // resolves (we need the live `Weak<TabInner>` for the placeholder
        // Frame). Simulates `Page.frameAttached` having already registered
        // the host iframe under frame_id "F_OOPIF" before the OOPIF
        // target announces itself. The placeholder Frame shares the
        // parent tab's session so we can later assert that the post-
        // attach entry carries a DIFFERENT session.
        {
            let main_tab = inner.tabs.read().await.get("S1").cloned().unwrap();
            let parent_session = main_tab.session().clone();
            let placeholder = Frame::new(
                "F_OOPIF".to_string(),
                Some("FROOT".to_string()),
                String::new(),
                None,
                parent_session,
                Arc::downgrade(&main_tab.inner),
            );
            main_tab
                .inner
                .frames
                .write()
                .await
                .insert("F_OOPIF".to_string(), placeholder);
        }

        // Sanity: parent tab is the only tab, parent has the placeholder
        // entry whose session matches the parent's "S1".
        assert_eq!(inner.tabs.read().await.len(), 1);
        let parent_tab = inner.tabs.read().await.get("S1").cloned().unwrap();
        {
            let frames = parent_tab.inner.frames.read().await;
            let placeholder = frames.get("F_OOPIF").expect("placeholder seeded");
            assert_eq!(placeholder.session().session_id(), Some("S1"));
        }

        // Emit the OOPIF attach event. The actor will dispatch the
        // registrar's `on_target_attached` which routes to the iframe
        // branch; once it returns Ok the actor releases the debugger.
        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S2",
                "targetInfo": {
                    "targetId": "F_OOPIF",
                    "type": "iframe",
                    "url": "https://oopif.example.com/",
                    "attached": true,
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        let release_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Runtime.runIfWaitingForDebugger"),
        )
        .await
        .expect("debugger-release did not fire within 2s");
        mock.reply(release_id, json!({})).await;

        // Poll until the replacement lands.
        for _ in 0..50 {
            let frames = parent_tab.inner.frames.read().await;
            if frames
                .get("F_OOPIF")
                .is_some_and(|f| f.session().session_id() == Some("S2"))
            {
                break;
            }
            drop(frames);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Parent tab's frames map still holds an F_OOPIF entry — but now
        // bound to S2 (the OOPIF's distinct child session). Browser-wide
        // tabs map is unchanged (OOPIFs do NOT become new tabs).
        let frames = parent_tab.inner.frames.read().await;
        let oopif = frames
            .get("F_OOPIF")
            .expect("OOPIF frame registered on parent");
        assert_eq!(
            oopif.session().session_id(),
            Some("S2"),
            "OOPIF frame must carry the child session, not the parent's",
        );
        assert_eq!(oopif.id(), "F_OOPIF");
        drop(frames);
        assert_eq!(
            inner.tabs.read().await.len(),
            1,
            "OOPIF must not be registered as a tab",
        );

        conn.shutdown();
    }

    /// Mock-drive a `Target.attachedToTarget` event with `type=iframe` whose
    /// `targetId` does NOT match any frame in any tab. Asserts the
    /// registrar logs + skips registration (no crash, no spurious entry).
    #[tokio::test]
    async fn tab_registrar_skips_oopif_when_parent_unknown() {
        use zendriver_transport::testing::MockConnection;

        let input_profile = zendriver_stealth::InputProfile::native();
        let registrar = Arc::new(TabRegistrar::new(input_profile.clone()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);

        let inner = test_only_inner_from_conn(conn.clone());
        registrar.set_browser(Arc::downgrade(&inner));

        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S_ORPHAN",
                "targetInfo": {
                    "targetId": "F_NOWHERE",
                    "type": "iframe",
                    "url": "https://orphan.example.com/",
                    "attached": true,
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        // Observer must still complete + release the debugger even when
        // the orphan branch warns and skips. Without this Chrome would
        // hang the OOPIF target indefinitely.
        let release_id = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mock.expect_cmd("Runtime.runIfWaitingForDebugger"),
        )
        .await
        .expect("debugger-release did not fire within 2s");
        mock.reply(release_id, json!({})).await;

        // Browser-wide tabs registry is unchanged; the parent tab's
        // frames map is still empty (no placeholder was seeded).
        assert_eq!(inner.tabs.read().await.len(), 1);
        let parent_tab = inner.tabs.read().await.get("S1").cloned().unwrap();
        assert!(parent_tab.inner.frames.read().await.is_empty());

        conn.shutdown();
    }

    // ----- BrowserInner::dispose_browser_context (per-context proxy) -----

    /// Asserts [`BrowserInner::dispose_browser_context`] issues exactly one
    /// `Target.disposeBrowserContext` CDP command at browser scope (no
    /// `sessionId`) carrying the supplied `browserContextId`, and that the
    /// awaited future resolves `Ok` once the mock replies.
    ///
    /// Wired into the per-context proxy support series: [`crate::BrowserContext`]'s
    /// `Drop` impl calls this method to release the context when the handle
    /// goes out of scope.
    #[tokio::test]
    async fn dispose_browser_context_sends_target_dispose() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let inner = test_only_inner_from_conn(conn.clone());

        let inner_for_task = inner.clone();
        let fut =
            tokio::spawn(async move { inner_for_task.dispose_browser_context("ctx-abc").await });

        let id = mock.expect_cmd("Target.disposeBrowserContext").await;
        assert_eq!(mock.last_sent()["params"]["browserContextId"], "ctx-abc");
        // Browser-scope command — no session_id.
        assert!(mock.last_sent().get("sessionId").is_none());
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    // ----- Browser::create_browser_context[_with] (per-context proxy) ----

    /// Asserts [`Browser::create_browser_context_with`] sends a
    /// `Target.createBrowserContext` command carrying `proxyServer` and
    /// `proxyBypassList` exactly as supplied, and that the returned
    /// [`BrowserContext`] handle exposes the `browserContextId` from the
    /// CDP reply.
    #[tokio::test]
    async fn create_browser_context_with_sends_correct_cdp() {
        use zendriver_transport::testing::MockConnection;
        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move {
                b.create_browser_context_with(
                    Some("http://user:pass@p.webshare.io:80"),
                    Some("<-loopback>"),
                )
                .await
            }
        });

        let id = mock.expect_cmd("Target.createBrowserContext").await;
        let sent = mock.last_sent();
        assert_eq!(
            sent["params"]["proxyServer"],
            "http://user:pass@p.webshare.io:80"
        );
        assert_eq!(sent["params"]["proxyBypassList"], "<-loopback>");
        mock.reply(id, json!({ "browserContextId": "ctx-new" }))
            .await;

        let ctx = fut.await.unwrap().unwrap();
        assert_eq!(ctx.id(), "ctx-new");

        conn.shutdown();
    }

    /// Asserts that when both `proxy_server` and `proxy_bypass_list` are
    /// `None`, neither key is sent as a non-null value. CDP rejects unknown
    /// null fields on some commands, so the implementation must **omit**
    /// the keys entirely from the params object (a `null` value is also
    /// accepted for forward-compat, but `Some(value)` of any kind would
    /// fail the assertion).
    #[tokio::test]
    async fn create_browser_context_without_proxy_omits_fields() {
        use zendriver_transport::testing::MockConnection;
        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move { b.create_browser_context_with(None, None).await }
        });

        let id = mock.expect_cmd("Target.createBrowserContext").await;
        let sent = mock.last_sent();
        let proxy_server_field = sent["params"].get("proxyServer");
        assert!(proxy_server_field.is_none() || proxy_server_field.unwrap().is_null());
        let bypass_field = sent["params"].get("proxyBypassList");
        assert!(bypass_field.is_none() || bypass_field.unwrap().is_null());

        mock.reply(id, json!({ "browserContextId": "ctx-plain" }))
            .await;

        let ctx = fut.await.unwrap().unwrap();
        assert_eq!(ctx.id(), "ctx-plain");

        conn.shutdown();
    }

    // ----- Browser::grant_permissions / reset_permissions (C5) -----------

    /// [`Browser::grant_permissions`] maps each [`PermissionType`] to its
    /// CDP camelCase string and dispatches `Browser.grantPermissions` at
    /// browser scope (no `sessionId`) carrying both the `permissions` array
    /// and the supplied `origin`.
    #[tokio::test]
    async fn grant_permissions_dispatches_with_mapped_strings_and_origin() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move {
                b.grant_permissions(
                    &[
                        PermissionType::Geolocation,
                        PermissionType::VideoCapture,
                        PermissionType::ClipboardReadWrite,
                    ],
                    Some("https://example.com"),
                )
                .await
            }
        });

        let id = mock.expect_cmd("Browser.grantPermissions").await;
        let sent = mock.last_sent();
        let perms = sent["params"]["permissions"]
            .as_array()
            .expect("permissions must be an array");
        assert_eq!(
            perms,
            &vec![
                json!("geolocation"),
                json!("videoCapture"),
                json!("clipboardReadWrite"),
            ]
        );
        assert_eq!(sent["params"]["origin"], "https://example.com");
        // Browser-scope command — no session_id.
        assert!(sent.get("sessionId").is_none());
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    /// When `origin` is `None`, the `origin` key is omitted entirely from the
    /// params (granted browser-wide), not sent as `null`.
    #[tokio::test]
    async fn grant_permissions_omits_origin_when_none() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move {
                b.grant_permissions(&[PermissionType::Notifications], None)
                    .await
            }
        });

        let id = mock.expect_cmd("Browser.grantPermissions").await;
        let sent = mock.last_sent();
        assert_eq!(
            sent["params"]["permissions"].as_array().unwrap(),
            &vec![json!("notifications")]
        );
        let origin_field = sent["params"].get("origin");
        assert!(
            origin_field.is_none() || origin_field.unwrap().is_null(),
            "origin must be omitted when None"
        );
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    /// [`Browser::reset_permissions`] dispatches `Browser.resetPermissions`
    /// at browser scope.
    #[tokio::test]
    async fn reset_permissions_dispatches() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move { b.reset_permissions().await }
        });

        let id = mock.expect_cmd("Browser.resetPermissions").await;
        // Browser-scope command — no session_id.
        assert!(mock.last_sent().get("sessionId").is_none());
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    /// `grant_all_permissions` sends the full [`PermissionType::ALL`] list as
    /// mapped CDP strings, with no origin (browser-wide).
    #[tokio::test]
    async fn grant_all_permissions_sends_full_list() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move { b.grant_all_permissions().await }
        });

        let id = mock.expect_cmd("Browser.grantPermissions").await;
        let sent = mock.last_sent();
        let perms = sent["params"]["permissions"]
            .as_array()
            .expect("permissions must be an array");
        assert_eq!(perms.len(), PermissionType::ALL.len());
        // Spot-check a couple of the mapped strings are present.
        assert!(perms.contains(&json!("geolocation")));
        assert!(perms.contains(&json!("midiSysex")));
        let origin_field = sent["params"].get("origin");
        assert!(origin_field.is_none() || origin_field.unwrap().is_null());
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    #[test]
    fn permission_type_as_cdp_round_trips_known_strings() {
        assert_eq!(PermissionType::Geolocation.as_cdp(), "geolocation");
        assert_eq!(PermissionType::VideoCapture.as_cdp(), "videoCapture");
        assert_eq!(PermissionType::AudioCapture.as_cdp(), "audioCapture");
        assert_eq!(
            PermissionType::ClipboardReadWrite.as_cdp(),
            "clipboardReadWrite"
        );
        assert_eq!(PermissionType::MidiSysex.as_cdp(), "midiSysex");
    }

    // ----- BrowserBuilder::connect (C1) ----------------------------------

    /// A body is complete once its `Content-Length` bytes, or its last
    /// chunk, are in, and not before; without either header, only the close
    /// ends it.
    #[test]
    fn complete_body_follows_content_length_or_chunks() {
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n";
        assert_eq!(complete_body(b"HTTP/1.1 200 OK\r\nContent-"), None);
        assert_eq!(complete_body(format!("{head}abc").as_bytes()), None);
        assert_eq!(
            complete_body(format!("{head}abcd").as_bytes()).unwrap(),
            b"abcd"
        );
        assert_eq!(
            complete_body(format!("{head}abcdEXTRA").as_bytes()).unwrap(),
            b"abcd"
        );
        let lower = b"HTTP/1.1 200 OK\r\ncontent-length:  2\r\n\r\nab";
        assert_eq!(complete_body(lower).unwrap(), b"ab");
        assert_eq!(complete_body(b"HTTP/1.1 200 OK\r\n\r\nbody"), None);
        let huge = b"HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\nab";
        assert_eq!(complete_body(huge), None);

        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let chunks = "3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n";
        for cut in [chunks.len() - 5, chunks.len() - 9] {
            let partial = format!("{chunked}{}", &chunks[..cut]);
            assert_eq!(complete_body(partial.as_bytes()), None, "cut at {cut}");
        }
        let whole = format!("{chunked}{chunks}");
        assert_eq!(complete_body(whole.as_bytes()).unwrap(), b"abcde");
    }

    /// Answer one `/json/version` request at `bind` the way Chrome's
    /// DevTools HTTP server does: HTTP/1.1 with a `Content-Length`, then
    /// keep the connection open. Returns the address, the request it got
    /// (once it has it), and the server's task; or `None` if `bind` can't be
    /// bound.
    async fn serve_like_chrome(
        bind: &str,
    ) -> Option<(
        std::net::SocketAddr,
        tokio::sync::oneshot::Receiver<String>,
        tokio::task::JoinHandle<()>,
    )> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(bind).await.ok()?;
        let addr = listener.local_addr().unwrap();
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 1024];
            let n = stream.read(&mut request).await.unwrap();
            let _ = request_tx.send(String::from_utf8_lossy(&request[..n]).into_owned());
            let body = r#"{"webSocketDebuggerUrl":"ws://host/devtools/browser/x"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            // Keep the connection open well past the client's patience.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        Some((addr, request_rx, server))
    }

    /// The HTTP lookup sends HTTP/1.1, reads the body by its length (not to
    /// the close), and dials an IPv6 host without its brackets. The scheme
    /// may be in any case.
    #[tokio::test]
    async fn resolve_ws_url_reads_a_kept_open_http_1_1_response() {
        // Skipped where the host has no IPv6 loopback.
        for (bind, host) in [("127.0.0.1:0", "127.0.0.1"), ("[::1]:0", "[::1]")] {
            let Some((addr, request, server)) = serve_like_chrome(bind).await else {
                continue;
            };
            let endpoint = format!("HTTP://{host}:{}", addr.port());
            let ws = tokio::time::timeout(Duration::from_secs(5), resolve_ws_url(&endpoint))
                .await
                .expect("resolve_ws_url waited for the close")
                .unwrap();
            assert_eq!(ws, "ws://host/devtools/browser/x");
            let request = request.await.unwrap();
            let want = format!(
                "GET /json/version HTTP/1.1\r\nHost: {host}:{}\r\n",
                addr.port()
            );
            assert!(request.starts_with(&want), "{request}");
            server.abort();
        }
    }

    /// A `ws://` or `wss://` endpoint, in any case, is the WebSocket URL;
    /// `https://` (Chrome's DevTools server has no TLS), other schemes and
    /// endpoints that aren't URLs are rejected before any dial, naming the
    /// endpoint.
    #[tokio::test]
    async fn resolve_ws_url_takes_ws_and_rejects_other_schemes() {
        let ws = "ws://127.0.0.1:9222/devtools/browser/abc";
        assert_eq!(resolve_ws_url(ws).await.unwrap(), ws);
        let upper = "WSS://127.0.0.1:9222/devtools/browser/abc";
        let wss = "wss://127.0.0.1:9222/devtools/browser/abc";
        assert_eq!(resolve_ws_url(upper).await.unwrap(), wss);
        // The error names the endpoint, without what may be secret in it.
        for (given, shown) in [
            (
                "https://user:pw@127.0.0.1:9222/x?token=t#f",
                "https://127.0.0.1:9222/x",
            ),
            ("ftp://127.0.0.1:9222", "ftp://127.0.0.1:9222"),
            ("http://", "http://"),
            ("127.0.0.1:9222", "127.0.0.1:9222"),
        ] {
            match resolve_ws_url(given).await {
                Err(ZendriverError::Browser(BrowserError::ConnectEndpoint {
                    endpoint, ..
                })) => {
                    assert_eq!(endpoint, shown);
                }
                other => panic!("{given}: {other:?}"),
            }
        }
    }

    /// The reply to `GET /json/version` gives its `webSocketDebuggerUrl`;
    /// otherwise the error says why, with the status and the body.
    #[test]
    fn parse_ws_from_json_version_reads_the_url_or_says_why_not() {
        let ws = "ws://127.0.0.1:9222/devtools/browser/abc";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{{\"Browser\":\"Chrome/120.0.0.0\",\"webSocketDebuggerUrl\":\"{ws}\"}}"
        );
        assert_eq!(parse_ws_from_json_version(resp.as_bytes()).unwrap(), ws);

        let cases: [(&[u8], &[&str]); 4] = [
            (
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot thereEXTRA",
                &["`HTTP/1.1 404 Not Found`", ": not there"],
            ),
            (
                b"HTTP/1.1 200 OK\r\n\r\n{\"Browser\":\"Chrome/120\"}",
                &["no webSocketDebuggerUrl", "Chrome/120"],
            ),
            (b"HTTP/1.1 200 OK\r\n\r\n<html>", &["isn't JSON", "<html>"]),
            (
                b"HTTP/1.1 200 OK\r\nContent-",
                &["ended before its headers"],
            ),
        ];
        for (reply, wants) in cases {
            let why = parse_ws_from_json_version(reply).unwrap_err();
            for want in wants {
                assert!(why.contains(want), "{why:?} lacks {want:?}");
            }
        }
        let long = format!("HTTP/1.1 500 Oops\r\n\r\n{}", "x".repeat(1000));
        let why = parse_ws_from_json_version(long.as_bytes()).unwrap_err();
        assert!(why.ends_with(&format!("{}…", "x".repeat(200))), "{why}");
    }

    /// The `connect` post-connect handshake (`finish_connect`) drives the same
    /// CDP sequence as launch over a [`MockConnection`] — proving the `ws://`
    /// connect path attaches via the already-established transport rather than
    /// spawning a process — and produces a `BrowserInner` that does NOT own a
    /// process: `owns_process` is false and no `Child` handle is held.
    #[tokio::test]
    async fn connect_ws_endpoint_does_not_spawn() {
        // Run the exact post-connect handshake `connect` invokes: no child,
        // no tempdir, owns_process = false.
        let (mut mock, mut args) = finish_connect_args(Vec::new());
        let ws_url = "ws://127.0.0.1:9222/devtools/browser/abc";
        args.debug_host_port = debug_host_port_from_ws(ws_url);
        args.ws_url = Some(ws_url.to_string());
        let fut = tokio::spawn(finish_connect(args));

        // 1. Initial-target discovery.
        answer_targets(&mut mock, one_page()).await;

        // 2. Browser-scoped auto-attach.
        let id = mock.expect_cmd("Target.setAutoAttach").await;
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["flatten"], true);
        // Workers must NOT be auto-attached: a debugger session on a service
        // worker keeps Chrome from ever terminating it, leaking one renderer per
        // worker under a long-lived context.
        assert_eq!(
            sent["params"]["filter"],
            json!([{ "type": "page" }, { "type": "iframe" }, { "exclude": true }]),
        );
        assert!(
            sent.get("sessionId").is_none(),
            "auto-attach is browser-scope"
        );
        // Chrome attaches the existing page before it answers.
        emit_page_attach(&mock, "T1", "S1", "about:blank").await;
        mock.reply(id, json!({})).await;
        answer_network_enable(&mut mock).await;

        let inner = fut.await.unwrap().unwrap();

        // Ownership: attached, not spawned.
        assert!(!inner.owns_process, "connect path must not own the process");
        assert!(
            inner.child.lock().await.is_none(),
            "connect path holds no Child handle",
        );
        // Main tab registered under the auto-attach's sessionId.
        assert_eq!(inner.tabs.read().await.len(), 1);
        assert!(inner.tabs.read().await.contains_key("S1"));

        inner.conn.shutdown();
    }

    /// The arguments of `finish_connect` for a `connect` (no process, nothing
    /// owned) to a mock Chrome whose observer chain is `observers` and then a
    /// registrar.
    ///
    /// Returns the mock Chrome, and the arguments.
    fn finish_connect_args(
        mut observers: Vec<Arc<dyn TargetObserver>>,
    ) -> (zendriver_transport::testing::MockConnection, FinishConnect) {
        let registrar = Arc::new(TabRegistrar::new(zendriver_stealth::InputProfile::native()));
        observers.push(registrar.clone());
        let (mock, conn) =
            zendriver_transport::testing::MockConnection::pair_with_observers(observers);
        let args = FinishConnect {
            conn,
            registrar,
            tab_setup_budget: Duration::from_secs(5),
            child: ChildSlot::default(),
            job: ProcessJob::none(),
            owned_tmp: None,
            extension_dirs: Vec::new(),
            debug_host_port: None,
            ws_url: None,
            owns_process: false,
            #[cfg(feature = "tracker-blocking")]
            tracker_matcher: None,
            #[cfg(feature = "interception")]
            proxy_auth: None,
        };
        (mock, args)
    }

    /// A reply to `Target.getTargets` that lists one page, `T1`.
    fn one_page() -> serde_json::Value {
        json!({ "targetInfos": [{ "targetId": "T1", "type": "page", "url": "about:blank" }] })
    }

    /// Emit Chrome's auto-attach of the page `target_id` at `url`, which
    /// exists already and so isn't paused, under `session_id`: as Chrome does
    /// for each existing page before it answers a browser-scoped
    /// `Target.setAutoAttach`.
    async fn emit_page_attach(
        mock: &zendriver_transport::testing::MockConnection,
        target_id: &str,
        session_id: &str,
        url: &str,
    ) {
        let target_info = json!({ "targetId": target_id, "type": "page", "url": url });
        let params = json!({
            "sessionId": session_id,
            "targetInfo": target_info,
            "waitingForDebugger": false,
        });
        mock.emit_event("Target.attachedToTarget", params).await;
    }

    /// Answer `finish_connect`'s `Target.setAutoAttach` as Chrome does: attach
    /// each of the existing `pages` (target id, session id) before the reply.
    async fn answer_auto_attach(
        mock: &mut zendriver_transport::testing::MockConnection,
        pages: &[(&str, &str)],
    ) {
        let id = mock.expect_cmd("Target.setAutoAttach").await;
        for (target_id, session_id) in pages {
            emit_page_attach(mock, target_id, session_id, "about:blank").await;
        }
        mock.reply(id, json!({})).await;
    }

    /// Play Chrome's part in `finish_connect` with the one page `T1`, which
    /// auto-attach attaches under the session `S1`.
    async fn answer_handshake_of_one_page(mock: &mut zendriver_transport::testing::MockConnection) {
        answer_targets(mock, one_page()).await;
        answer_auto_attach(mock, &[("T1", "S1")]).await;
        answer_network_enable(mock).await;
    }

    /// Answer the handshake's `Target.getTargets` with `reply`, and its
    /// `Target.getBrowserContexts` with the default context `CTX_DEFAULT`.
    async fn answer_targets(
        mock: &mut zendriver_transport::testing::MockConnection,
        reply: serde_json::Value,
    ) {
        let id = mock.expect_cmd("Target.getTargets").await;
        mock.reply(id, reply).await;
        let id = mock.expect_cmd("Target.getBrowserContexts").await;
        let contexts = json!({ "browserContextIds": [], "defaultBrowserContextId": "CTX_DEFAULT" });
        mock.reply(id, contexts).await;
    }

    /// Answer the `Network.enable` of a tab being built, which the code that
    /// builds the tab awaits before it hands the tab out, within 5s in all.
    /// Returns the `targetId` of every `Target.closeTarget` sent before it,
    /// so a test of the sweep can see what was closed.
    async fn answer_network_enable(
        mock: &mut zendriver_transport::testing::MockConnection,
    ) -> Vec<serde_json::Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut closes = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Some((method, id)) = mock.recv_cmd_timeout(left).await else {
                panic!("no Network.enable within 5s; closed before that: {closes:?}");
            };
            if method == "Target.closeTarget" {
                closes.push(mock.last_sent()["params"]["targetId"].clone());
            }
            if method == "Network.enable" {
                mock.reply(id, json!({})).await;
                return closes;
            }
        }
    }

    /// A connected (non-owning) [`Browser`] has `owns_process == false`, and
    /// [`Browser::close`] tears down only the transport: it returns `Ok`
    /// without attempting process termination (there is no `Child` to kill,
    /// and the `owns_process` guard short-circuits before the kill path).
    #[tokio::test]
    async fn connect_sets_owns_process_false_and_skips_kill() {
        let (mut mock, args) = finish_connect_args(Vec::new());
        let fut = tokio::spawn(finish_connect(args));
        answer_handshake_of_one_page(&mut mock).await;

        let inner = fut.await.unwrap().unwrap();
        assert!(!inner.owns_process);

        let browser = Browser { inner };
        // close() on a non-owning browser: shuts the transport, skips the
        // kill path entirely. No panic, no hang, returns Ok.
        browser.close().await.unwrap();
    }

    /// Build a `finish_connect` future wired to a mock Chrome that never
    /// answers a single CDP command — the exact shape of the symptom-1 stall
    /// (Chrome printed its WS endpoint, then its CDP responder went silent).
    /// Returns the mock, which the caller MUST hold alive: dropping it closes
    /// the transport and drains in-flight calls, turning the hang into a
    /// prompt `Disconnected` and defeating the test.
    fn never_answering_handshake(
        child: ChildSlot,
    ) -> (
        zendriver_transport::testing::MockConnection,
        impl std::future::Future<Output = Result<Arc<BrowserInner>, ZendriverError>>,
    ) {
        let (mock, mut args) = finish_connect_args(Vec::new());
        args.child = child;
        args.owns_process = true;
        (mock, finish_connect(args))
    }

    /// T1: a handshake that never completes must surface the dedicated
    /// `HandshakeTimeout` — NOT `WsTimeout` (the endpoint was fine) and not an
    /// infinite hang, which is the bug this replaces.
    #[tokio::test]
    async fn handshake_timeout_reports_handshake_timeout_within_budget() {
        let slot: ChildSlot = ChildSlot::default();
        let (_mock, fut) = never_answering_handshake(slot.clone());

        let budget = Duration::from_millis(150);
        let started = std::time::Instant::now();
        let err = guard_handshake(budget, &slot, fut).await.unwrap_err();

        assert!(
            matches!(err, ZendriverError::Browser(BrowserError::HandshakeTimeout)),
            "expected HandshakeTimeout, got {err:?}",
        );
        assert!(
            started.elapsed() < budget * 20,
            "must fail inside the budget, took {:?}",
            started.elapsed(),
        );
    }

    /// T1, the load-bearing half: a launch whose handshake times out must
    /// leave **no orphan `chrome.exe`**. The child is spawned exactly the way
    /// `launch` spawns Chrome (`kill_on_drop(true)`), parked in the same
    /// `ChildSlot` the real handshake uses, and must be dead — not merely
    /// dropped-and-maybe-reaped-later — by the time the guard returns.
    ///
    /// Unix-only because the liveness probe is `kill(pid, 0)`; the
    /// slot-drained assertion above covers the cross-platform contract.
    #[cfg(unix)]
    #[tokio::test]
    async fn handshake_timeout_leaves_no_orphan_child() {
        let mut cmd = Command::new("sleep");
        cmd.arg("300")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = cmd.spawn().expect("spawn stand-in child");
        let pid = child.id().expect("child has a pid") as i32;

        // Sanity: the stand-in is actually running before we start.
        #[allow(unsafe_code)]
        let alive_before = unsafe { libc::kill(pid, 0) } == 0;
        assert!(alive_before, "stand-in child should be alive pre-handshake");

        let slot: ChildSlot = Arc::new(std::sync::Mutex::new(Some(child)));
        let (_mock, fut) = never_answering_handshake(slot.clone());

        let err = guard_handshake(Duration::from_millis(150), &slot, fut)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ZendriverError::Browser(BrowserError::HandshakeTimeout)
        ));

        // The guard must have taken the child out of the slot...
        assert!(
            slot.lock().unwrap().is_none(),
            "guard must drain the child slot",
        );
        // ...and reaped it, so the pid is gone (ESRCH), not a live orphan and
        // not a zombie waiting on tokio's orphan queue.
        #[allow(unsafe_code)]
        let alive_after = unsafe { libc::kill(pid, 0) } == 0;
        assert!(
            !alive_after,
            "handshake timeout must leave no orphan chrome process (pid {pid} still alive)",
        );
    }

    /// T1: the guard is transparent on the happy path — a handshake that
    /// completes inside the budget returns its `BrowserInner` untouched, and
    /// `finish_connect` (not the guard) owns the child by then.
    /// A browser that already has its target must not be delayed at all: the first poll
    /// returns and no sleep is paid. This is the healthy path and it is the one that must stay
    /// fast, since it is every launch on every fast host.
    #[tokio::test]
    async fn poll_initial_targets_returns_on_the_first_response() {
        use zendriver_transport::testing::MockConnection;
        let (mut mock, conn) = MockConnection::pair();
        let fut = tokio::spawn(async move { poll_initial_targets(&conn).await });

        let id = mock.expect_cmd("Target.getTargets").await;
        mock.reply(
            id,
            json!({ "targetInfos": [{ "targetId": "T1", "type": "page", "url": "about:blank" }] }),
        )
        .await;

        let out = fut.await.expect("join").expect("poll");
        assert_eq!(out["targetInfos"].as_array().map(Vec::len), Some(1));
        // Exactly one call: a healthy browser must not be polled twice.
        assert!(
            mock.try_recv_cmd().is_none(),
            "expected no second getTargets"
        );
    }

    /// The default context is the one Chrome names (145 and later), else
    /// the first page's context that DevTools didn't create; after a failed
    /// call, the first page's context.
    #[tokio::test]
    async fn find_default_context_id_asks_chrome() {
        use zendriver_transport::testing::MockConnection;
        let targets = json!([
            { "targetId": "T0", "type": "service_worker", "browserContextId": "W" },
            { "targetId": "T1", "type": "page", "browserContextId": "ISO" },
            { "targetId": "T2", "type": "page", "browserContextId": "DEF" },
        ]);
        let cases = [
            (
                json!({ "browserContextIds": ["ISO"], "defaultBrowserContextId": "NEW" }),
                Some("NEW"),
            ),
            (json!({ "browserContextIds": ["ISO"] }), Some("DEF")),
            (json!({ "browserContextIds": ["ISO", "DEF"] }), None),
        ];
        for (reply, want) in cases {
            let (mut mock, conn) = MockConnection::pair();
            let targets = targets.as_array().unwrap().clone();
            let fut = tokio::spawn(async move { find_default_context_id(&conn, &targets).await });
            let id = mock.expect_cmd("Target.getBrowserContexts").await;
            mock.reply(id, reply).await;
            assert_eq!(fut.await.unwrap().as_deref(), want);
        }
        let (mut mock, conn) = MockConnection::pair();
        let targets = targets.as_array().unwrap().clone();
        let fut = tokio::spawn(async move { find_default_context_id(&conn, &targets).await });
        let id = mock.expect_cmd("Target.getBrowserContexts").await;
        mock.reply_err(id, -32000, "Not allowed").await;
        assert_eq!(fut.await.unwrap().as_deref(), Some("ISO"));
    }

    /// The regression this exists for. Chrome prints its DevTools banner before creating the
    /// initial target, so an early `getTargets` sees an empty list from a healthy browser.
    /// Measured worst case was ~70 ms on a slow Windows host against a ~15 ms check, which
    /// failed 3 launches in 4 with `no initial target found`. A list with no page in it (only
    /// an extension's service worker, say) is retried the same way.
    #[tokio::test]
    async fn poll_initial_targets_retries_a_list_without_a_page() {
        use zendriver_transport::testing::MockConnection;
        let (mut mock, conn) = MockConnection::pair();
        let fut = tokio::spawn(async move { poll_initial_targets(&conn).await });

        // An empty response, as a browser still starting up would give, then
        // one with only a worker.
        let worker = json!({ "targetId": "W1", "type": "service_worker", "url": "chrome-extension://x/sw.js" });
        for reply in [
            json!({ "targetInfos": [] }),
            json!({ "targetInfos": [worker] }),
        ] {
            let id = mock.expect_cmd("Target.getTargets").await;
            mock.reply(id, reply).await;
        }
        // Then the page appears.
        let id = mock.expect_cmd("Target.getTargets").await;
        mock.reply(
            id,
            json!({ "targetInfos": [{ "targetId": "T9", "type": "page", "url": "about:blank" }] }),
        )
        .await;

        let out = fut.await.expect("join").expect("poll");
        assert_eq!(
            out["targetInfos"][0]["targetId"], "T9",
            "the page that appeared after the responses without one must be returned"
        );
    }

    /// The timeout changes WHEN we give up, not WHAT we conclude. A browser that never creates
    /// a page target must still surface the caller's "no initial page target found" rather than
    /// hanging or inventing one.
    #[tokio::test(start_paused = true)]
    async fn poll_initial_targets_gives_up_and_returns_the_empty_list() {
        use zendriver_transport::testing::MockConnection;
        let (mut mock, conn) = MockConnection::pair();
        let fut = tokio::spawn(async move { poll_initial_targets(&conn).await });

        // Answer every poll with nothing until the driver gives up. `start_paused` lets tokio
        // auto-advance the clock whenever every task is idle, so the 5s deadline costs no wall
        // time, though the clock has to be advanced by hand (see below). `try_recv_cmd` is
        // used rather than `expect_cmd` because the latter PANICS once
        // the driver stops sending, which is exactly the state this test drives it into.
        let mut answered = 0;
        for _ in 0..10_000 {
            if let Some((method, id)) = mock.try_recv_cmd() {
                assert_eq!(method, "Target.getTargets");
                mock.reply(id, json!({ "targetInfos": [] })).await;
                answered += 1;
            } else if fut.is_finished() {
                break;
            } else {
                // `start_paused` auto-advances only when the runtime is IDLE, and a loop that
                // yields is never idle — so drive the clock explicitly instead.
                tokio::time::advance(Duration::from_millis(50)).await;
            }
        }
        assert!(fut.is_finished(), "poll_initial_targets never gave up");

        let out = fut.await.expect("join").expect("poll");
        assert_eq!(
            out["targetInfos"].as_array().map(Vec::len),
            Some(0),
            "the last (empty) response must be returned so the caller's error still fires"
        );
        assert!(
            answered > 1,
            "expected repeated polling, saw {answered} call(s)"
        );
    }

    #[tokio::test]
    async fn guard_handshake_passes_through_a_successful_handshake() {
        let slot: ChildSlot = ChildSlot::default();
        let (mut mock, fut) = never_answering_handshake(slot.clone());

        let guarded = tokio::spawn({
            let slot = slot.clone();
            async move { guard_handshake(Duration::from_secs(30), &slot, fut).await }
        });

        answer_handshake_of_one_page(&mut mock).await;

        let inner = guarded.await.unwrap().expect("handshake should succeed");
        assert!(inner.tabs.read().await.contains_key("S1"));
        inner.conn.shutdown();
    }

    /// Build an *owning* `Browser` (as `launch` produces) wired to a mock
    /// Chrome, with `child` standing in for the spawned `chrome.exe`. Drives
    /// the post-connect handshake to completion and hands back the mock so the
    /// test can keep asserting on CDP traffic — notably what `close()` sends.
    ///
    /// Unix-only to match its callers, which need a stand-in child process
    /// (`sleep 300`) and `libc::kill` to observe the close ordering.
    #[cfg(unix)]
    async fn owning_browser_with_child(
        child: Option<Child>,
    ) -> (zendriver_transport::testing::MockConnection, Browser) {
        let (mut mock, mut args) = finish_connect_args(Vec::new());
        args.child = Arc::new(std::sync::Mutex::new(child));
        args.owns_process = true;
        let fut = tokio::spawn(finish_connect(args));

        answer_handshake_of_one_page(&mut mock).await;

        let inner = fut.await.unwrap().unwrap();
        (mock, Browser { inner })
    }

    /// Spawn a long-lived stand-in for `chrome.exe`, spawned the way `launch`
    /// spawns Chrome. Returns the child and its pid.
    #[cfg(unix)]
    fn spawn_stand_in_chrome() -> (Child, i32) {
        let mut cmd = Command::new("sleep");
        cmd.arg("300")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = cmd.spawn().expect("spawn stand-in child");
        let pid = child.id().expect("child has a pid") as i32;
        (child, pid)
    }

    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        #[allow(unsafe_code)]
        unsafe {
            libc::kill(pid, 0) == 0
        }
    }

    /// T2: `close()` must ask Chrome to quit over CDP **before** it reaches for
    /// an OS signal. `Browser.close` closes every window and exits the whole
    /// process tree; the signal path only ever targets the single tracked PID,
    /// which is how a second Chrome window survives `close()` and orphans.
    #[cfg(unix)]
    #[tokio::test]
    async fn close_sends_browser_close_before_any_process_kill() {
        let (child, pid) = spawn_stand_in_chrome();
        let (mut mock, browser) = owning_browser_with_child(Some(child)).await;

        let closing = tokio::spawn(async move { browser.close().await });

        // If close() killed the process first (the old behavior), this would
        // hang — nothing would ever be sent.
        let id = mock.expect_cmd("Browser.close").await;
        assert!(
            mock.last_sent().get("sessionId").is_none(),
            "Browser.close is browser-scope, not session-scope",
        );
        // The graceful request went out while the process was still alive:
        // ordering proven, not just presence.
        assert!(
            pid_alive(pid),
            "Browser.close must be sent before the process is killed",
        );

        mock.reply(id, json!({})).await;
        closing.await.unwrap().expect("close should succeed");

        // The stand-in never exits on its own, so the hard-kill safety net
        // still had to finish the job — close() must not leave it running.
        assert!(!pid_alive(pid), "close() must leave no surviving process");
    }

    /// T2: the hard-kill fallback is the safety net for a wedged renderer that
    /// never answers `Browser.close`. It must still fire when the graceful
    /// request times out — a browser that ignores CDP must not become
    /// un-closable.
    #[cfg(unix)]
    #[tokio::test]
    async fn close_hard_kills_when_browser_close_times_out() {
        let (child, pid) = spawn_stand_in_chrome();
        let (mut mock, browser) = owning_browser_with_child(Some(child)).await;

        // Never reply: Chrome heard nothing back. Hold the mock so the
        // transport stays up and the call genuinely hangs rather than draining.
        let closing =
            tokio::spawn(async move { browser.close_within(Duration::from_millis(150)).await });
        let _id = mock.expect_cmd("Browser.close").await;

        closing
            .await
            .unwrap()
            .expect("close must succeed via the fallback");
        assert!(
            !pid_alive(pid),
            "a Browser.close timeout must still hard-kill the process (pid {pid} alive)",
        );
        drop(mock);
    }

    /// A quit that never reached the socket must not be recorded as one Chrome
    /// accepted. `close()` classified *every* `CallError::Transport` as an
    /// acknowledgement, so a `Browser.close` that failed to be sent at all
    /// bought Chrome the full `SHUTDOWN_GRACE` to act on a message it had
    /// never received — stalling teardown, then logging that "chrome accepted
    /// Browser.close", which is a statement about bytes that never left this
    /// process.
    ///
    /// `TransportError::Shutdown` is the unambiguous half of that: the actor
    /// was stopped by a caller-requested `shutdown()`, so the enqueue failed
    /// cleanly and nothing is in flight. Reachable from outside through the
    /// public `Browser::cdp`.
    #[cfg(unix)]
    #[tokio::test]
    async fn close_skips_the_grace_when_the_quit_was_never_sent() {
        let (child, pid) = spawn_stand_in_chrome();
        // `_mock` is held (named, not bare `_`) for the whole test so the
        // actor's only route out is the cancellation below. Dropping it would
        // end the inbound stream instead, which the actor latches as an
        // unexpected disconnect — a different classification than the one
        // under test.
        let (_mock, browser) = owning_browser_with_child(Some(child)).await;

        // Tear the transport down before close() can send its quit.
        browser.cdp().shutdown();

        let start = tokio::time::Instant::now();
        let closed = tokio::time::timeout(Duration::from_secs(20), browser.close()).await;
        let elapsed = start.elapsed();

        closed
            .expect("close() must not hang")
            .expect("close() returns Ok via the signal fallback");

        // The stand-in never exits on its own, so an unsent quit misread as an
        // ack burns the whole 5s `SHUTDOWN_GRACE` waiting for it to. The
        // signal path is the only thing that can end this process, and there
        // was never a reason to delay reaching for it.
        assert!(
            elapsed < SHUTDOWN_GRACE,
            "an unsent Browser.close must not wait out the {SHUTDOWN_GRACE:?} grace; took {elapsed:?}",
        );
        assert!(!pid_alive(pid), "close() must leave no surviving process");
    }

    /// The whole close must stay bounded even when a phase that is otherwise
    /// unbounded would block forever. Here we wedge the child-lock acquisition
    /// (previously an unbounded `child.lock().await`) by holding the lock for
    /// the entire close attempt; the overall deadline must still make
    /// `close()` return promptly instead of hanging the caller.
    #[cfg(unix)]
    #[tokio::test]
    async fn close_stays_bounded_when_child_lock_is_wedged() {
        let (child, pid) = spawn_stand_in_chrome();
        // `_mock` (named, not bare `_`) is held to end of scope so the
        // transport stays up and the unanswered `Browser.close` times out at
        // its budget rather than draining early.
        let (_mock, browser) = owning_browser_with_child(Some(child)).await;

        // Wedge the lock-acquisition phase: hold the child lock via a second
        // handle to the same inner state for the whole close attempt.
        let inner = browser.inner.clone();
        let held = inner.child.lock().await;

        // Tiny quit budget (unanswered → falls through fast) + tiny overall
        // deadline. Without deadline-bounded lock acquisition this would block
        // forever on `child.lock().await`; the outer 5s guard would then fire
        // and fail the test.
        let start = tokio::time::Instant::now();
        let closed = tokio::time::timeout(
            Duration::from_secs(5),
            browser.close_within_deadline(Duration::from_millis(50), Duration::from_millis(300)),
        )
        .await;

        assert!(
            closed.is_ok(),
            "close() hung past its deadline while the child lock was held",
        );
        closed
            .unwrap()
            .expect("a deadline-bounded close returns Ok (best-effort teardown)");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "close() should return shortly after its 300ms deadline, took {:?}",
            start.elapsed(),
        );

        // The reap was abandoned (the lock was never acquired), so the
        // stand-in is still alive under our held guard — clean it up.
        drop(held);
        drop(inner);
        #[allow(unsafe_code)]
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }

    /// T2 safety: a browser produced by `connect()` was attached to, not
    /// spawned. `Browser.close` would quit *the user's* Chrome — every window,
    /// not just ours. It must never be sent on a non-owning handle.
    #[tokio::test]
    async fn close_never_sends_browser_close_on_a_non_owning_browser() {
        let (mut mock, args) = finish_connect_args(Vec::new());
        let fut = tokio::spawn(finish_connect(args));
        answer_handshake_of_one_page(&mut mock).await;
        let inner = fut.await.unwrap().unwrap();

        Browser { inner }.close().await.unwrap();

        // Drain everything still queued from the handshake (tab setup emits
        // e.g. `Page.enable`) and assert the quit is not among it.
        let mut sent = Vec::new();
        while let Some((method, _id)) = mock.try_recv_cmd() {
            sent.push(method);
        }
        assert!(
            !sent.iter().any(|m| m == "Browser.close"),
            "close() on an attached browser must never quit the user's Chrome; sent: {sent:?}",
        );
    }

    /// T3: when Chrome hands back more than one page target, `finish_connect`
    /// used to `.find()` the first and silently discard the rest — leaving
    /// every extra window open, untracked by `Browser::tabs()`, and closable by
    /// nothing. The first page is the main tab, and every other page is swept.
    #[tokio::test]
    async fn finish_connect_drives_one_page_and_closes_every_other() {
        let (mut mock, mut args) = finish_connect_args(Vec::new());
        args.owns_process = true;
        let fut = tokio::spawn(finish_connect(args));

        // Two page targets — the double-window symptom.
        answer_targets(
            &mut mock,
            json!({ "targetInfos": [
                { "targetId": "T1", "type": "page", "url": "about:blank" },
                { "targetId": "T2", "type": "page", "url": "chrome://newtab/" },
            ] }),
        )
        .await;

        // The loser is closed, not abandoned, and before auto-attach, so that
        // it isn't set up as a tab first.
        let id = mock.expect_cmd("Target.closeTarget").await;
        assert_eq!(
            mock.last_sent()["params"]["targetId"],
            "T2",
            "the non-chosen page target must be swept",
        );
        mock.reply(id, json!({ "success": true })).await;
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;
        answer_network_enable(&mut mock).await;

        // The first page is the main tab.
        let inner = fut.await.unwrap().unwrap();
        assert_eq!(inner.main_tab.get().unwrap().target_id(), "T1");
        assert!(inner.tabs.read().await.contains_key("S1"));

        // Exactly one close — no sweep of the target we are driving.
        let mut closes = 0;
        while let Some((method, _)) = mock.try_recv_cmd() {
            if method == "Target.closeTarget" {
                closes += 1;
            }
        }
        assert_eq!(closes, 0, "no close beyond the single extra page");

        inner.conn.shutdown();
    }

    /// A stalled per-tab dial must fall back to the flat session, not lose the tab.
    #[tokio::test(start_paused = true)]
    async fn tab_registrar_falls_back_when_the_per_tab_dial_stalls() {
        use zendriver_transport::testing::MockConnection;

        // Bound but never accepted: TCP connects, the upgrade never gets a reply.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_port = listener.local_addr().unwrap().to_string();

        let registrar = Arc::new(TabRegistrar::new(zendriver_stealth::InputProfile::native()));
        let (mut mock, conn) =
            MockConnection::pair_with_observers(vec![registrar.clone() as Arc<dyn TargetObserver>]);
        let inner = test_only_inner_with(conn.clone(), |inner| {
            inner.debug_host_port = Some(host_port);
        });
        registrar.set_browser(Arc::downgrade(&inner));

        mock.emit_event(
            "Target.attachedToTarget",
            json!({
                "sessionId": "S2",
                "targetInfo": {
                    "targetId": "T2",
                    "type": "page",
                    "url": "about:blank",
                    "attached": true,
                },
                "waitingForDebugger": true,
            }),
        )
        .await;

        // Release means the registrar returned, detach means it timed out.
        let outcome = loop {
            let (method, id) = mock
                .recv_cmd_timeout(std::time::Duration::from_secs(60))
                .await
                .expect("registrar never finished the attach");
            if method == "Network.enable" {
                mock.reply(id, json!({})).await;
            }
            if method == "Runtime.runIfWaitingForDebugger" || method == "Target.detachFromTarget" {
                break (method, id);
            }
        };
        assert_eq!(outcome.0, "Runtime.runIfWaitingForDebugger");
        mock.reply(outcome.1, json!({})).await;

        let tabs = inner.tabs.read().await;
        let tab = tabs
            .get("S2")
            .expect("tab registered despite the stalled dial");
        assert_eq!(tab.session().session_id(), Some("S2"));

        drop(tabs);
        drop(listener);
        conn.shutdown();
    }

    /// The registrar skips the initial attach, so `finish_connect` must dial
    /// the main tab's socket itself.
    #[tokio::test]
    #[allow(
        clippy::result_large_err,
        reason = "tungstenite's handshake callback signature"
    )]
    async fn finish_connect_gives_the_main_tab_its_own_socket() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        // Fake DevTools server: accepts one WebSocket and reports its path.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_port = listener.local_addr().unwrap().to_string();
        let (path_tx, path_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &Request, resp: Response| {
                    let _ = path_tx.send(req.uri().path().to_string());
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            // Answer every command on this socket: the main tab's
            // `Network.enable` goes over it, and `finish_connect` awaits it.
            use futures::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let command: serde_json::Value = serde_json::from_str(&text).unwrap();
                let reply = json!({ "id": command["id"], "result": {} }).to_string();
                ws.send(Message::text(reply)).await.unwrap();
            }
        });

        let (mut mock, mut args) = finish_connect_args(Vec::new());
        args.debug_host_port = Some(host_port);
        args.owns_process = true;
        let fut = tokio::spawn(finish_connect(args));

        answer_targets(&mut mock, one_page()).await;
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;

        let inner = fut.await.unwrap().unwrap();
        let path = tokio::time::timeout(std::time::Duration::from_secs(5), path_rx)
            .await
            .expect("finish_connect never dialed a socket for the main tab")
            .unwrap();
        assert_eq!(path, "/devtools/page/T1");
        let main_tab = inner.main_tab.get().unwrap();
        assert!(main_tab.session().is_root());
        // Keyed by the flat session id, which is what detach events carry.
        assert!(inner.tabs.read().await.contains_key("S1"));

        main_tab.session().connection().shutdown();
        inner.conn.shutdown();
        drop(server);
    }

    /// T3: a lone page target is the normal case — nothing to sweep, and the
    /// sweep must not close the target we just attached to.
    #[tokio::test]
    async fn finish_connect_sweeps_nothing_when_there_is_one_page() {
        let (mut mock, mut args) = finish_connect_args(Vec::new());
        args.owns_process = true;
        let fut = tokio::spawn(finish_connect(args));

        answer_targets(
            &mut mock,
            json!({ "targetInfos": [
                { "targetId": "T1", "type": "page", "url": "about:blank" },
                // A non-page target must never be swept — it is not a window.
                { "targetId": "W1", "type": "service_worker", "url": "https://x.test/sw.js" },
            ] }),
        )
        .await;
        // Auto-attach leaves the worker out.
        answer_auto_attach(&mut mock, &[("T1", "S1")]).await;

        // Bounded for the same reason: sweeping the worker (or the main tab's
        // page) would block on a reply that never comes.
        let mut closes = answer_network_enable(&mut mock).await;
        let inner = timeout(Duration::from_secs(5), fut)
            .await
            .expect("finish_connect must not block sweeping a non-page target")
            .unwrap()
            .unwrap();

        while let Some((method, _)) = mock.try_recv_cmd() {
            if method == "Target.closeTarget" {
                closes.push(mock.last_sent()["params"]["targetId"].clone());
            }
        }
        assert!(
            closes.is_empty(),
            "a single page (plus a worker) must trigger no sweep; closed: {closes:?}",
        );
        inner.conn.shutdown();
    }

    /// T3 safety: the sweep must never run on the `connect` path. Those extra
    /// pages are the user's own tabs in their own browser — closing them would
    /// be destructive and is not ours to do. `finish_connect` is shared between
    /// `launch` and `connect`, so this is gated on `owns_process`, not implied.
    #[tokio::test]
    async fn finish_connect_never_sweeps_tabs_of_a_browser_it_did_not_spawn() {
        // Attached, not spawned — this is the user's Chrome.
        let (mut mock, args) = finish_connect_args(Vec::new());
        let fut = tokio::spawn(finish_connect(args));

        answer_targets(
            &mut mock,
            json!({ "targetInfos": [
                { "targetId": "T1", "type": "page", "url": "https://mail.test/" },
                { "targetId": "T2", "type": "page", "url": "https://docs.test/" },
                { "targetId": "T3", "type": "page", "url": "https://news.test/" },
            ] }),
        )
        .await;
        answer_auto_attach(&mut mock, &[("T1", "S1"), ("T2", "S2"), ("T3", "S3")]).await;

        // Bounded: a sweep here would block on a `closeTarget` reply the mock
        // never sends, so a regression must fail cleanly rather than hang.
        let mut closes = Vec::new();
        for _ in 0..3 {
            closes.extend(answer_network_enable(&mut mock).await);
        }
        let inner = timeout(Duration::from_secs(5), fut)
            .await
            .expect("finish_connect must not block sweeping tabs it does not own")
            .unwrap()
            .unwrap();

        while let Some((method, _)) = mock.try_recv_cmd() {
            if method == "Target.closeTarget" {
                closes.push(mock.last_sent()["params"]["targetId"].clone());
            }
        }
        assert!(
            closes.is_empty(),
            "connect() must not close the user's tabs; closed: {closes:?}",
        );
        // Each of the user's tabs is set up as a tab by the time connect
        // returns, the first as the main one.
        assert_eq!(inner.main_tab.get().unwrap().target_id(), "T1");
        assert_eq!(inner.tabs.read().await.len(), 3);
        inner.conn.shutdown();
    }

    /// T3: no page target at all still fails cleanly — the sweep rework must
    /// not turn "nothing to attach to" into a panic or a hang, and a target of
    /// another type (here, a service worker) is no main tab.
    ///
    /// `getTargets` is now POLLED rather than called once, so the mock has to keep answering
    /// until the driver gives up; a single reply would leave the second call unanswered and
    /// the failure would arrive as a 180s `CdpTimeout` instead of the clean `Navigation` this
    /// asserts. The conclusion is unchanged — that is the point of the polling change.
    #[tokio::test(start_paused = true)]
    async fn finish_connect_errors_cleanly_without_a_page_target() {
        let (mut mock, mut args) = finish_connect_args(Vec::new());
        args.owns_process = true;
        let fut = tokio::spawn(finish_connect(args));

        // Answer every poll with only a worker until the driver stops asking. The clock is
        // advanced by hand because `start_paused` only auto-advances while the runtime is idle,
        // and this loop never is.
        let worker = json!({ "targetId": "W1", "type": "service_worker", "url": "chrome-extension://x/sw.js" });
        for _ in 0..10_000 {
            if let Some((method, id)) = mock.try_recv_cmd() {
                assert_eq!(method, "Target.getTargets");
                mock.reply(id, json!({ "targetInfos": [worker] })).await;
            } else if fut.is_finished() {
                break;
            } else {
                tokio::time::advance(Duration::from_millis(50)).await;
            }
        }

        let err = fut.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ZendriverError::Navigation(ref m) if m.contains("no initial page target")),
            "expected a clean Navigation error, got {err:?}",
        );
    }

    /// T6: Chrome writes the port it actually bound plus the browser target
    /// path into `DevToolsActivePort`. That file is a second, independent
    /// source for the endpoint — it does not depend on reading this exact
    /// child's piped stderr.
    #[test]
    fn parse_devtools_active_port_builds_a_ws_url() {
        assert_eq!(
            parse_devtools_active_port("54321\n/devtools/browser/abc-def-123\n").as_deref(),
            Some("ws://127.0.0.1:54321/devtools/browser/abc-def-123"),
        );
        // No trailing newline is still valid.
        assert_eq!(
            parse_devtools_active_port("9222\n/devtools/browser/x").as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/x"),
        );
    }

    /// T6: the file is read while Chrome may still be writing it. A partial or
    /// malformed read must yield nothing so the poll keeps waiting, rather than
    /// resolving a bogus endpoint we would then fail to dial.
    #[test]
    fn parse_devtools_active_port_rejects_partial_or_malformed_files() {
        for bad in [
            "",                              // not created yet / empty
            "54321",                         // port written, path not yet
            "54321\n",                       // ...still no path
            "\n/devtools/browser/x",         // no port
            "notaport\n/devtools/browser/x", // garbage port
            "54321\ndevtools/browser/x",     // path is not absolute
            "99999999\n/devtools/browser/x", // port out of range
        ] {
            assert!(
                parse_devtools_active_port(bad).is_none(),
                "must reject {bad:?}",
            );
        }
    }

    /// T6: the poll resolves as soon as Chrome writes the file, and tolerates
    /// the file not existing yet (the normal case — we start polling before
    /// Chrome has created it).
    #[tokio::test]
    async fn poll_devtools_active_port_waits_for_the_file_then_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();

        let poll = tokio::spawn(async move { poll_devtools_active_port(&path).await });

        // Nothing there yet: the poll must still be waiting, not resolved.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!poll.is_finished(), "must wait while the file is absent");

        std::fs::write(
            dir.path().join("DevToolsActivePort"),
            "45678\n/devtools/browser/from-file\n",
        )
        .unwrap();

        let url = timeout(Duration::from_secs(5), poll)
            .await
            .expect("poll should resolve once the file lands")
            .unwrap();
        assert_eq!(url, "ws://127.0.0.1:45678/devtools/browser/from-file");
    }

    #[test]
    fn preference_accumulates_on_builder() {
        let b = Browser::builder()
            .preference("a.b", serde_json::json!(false))
            .preference("c", serde_json::json!(1));
        assert_eq!(b.preferences.len(), 2);
        assert_eq!(b.preferences[0].0, "a.b");
    }

    #[cfg(feature = "tracker-blocking")]
    #[tokio::test]
    async fn tracker_sources_accumulate_and_build_a_matcher() {
        let b = Browser::builder()
            .tracker_blocklist_add(["custom-tracker.test".to_string()])
            .tracker_blocklist_add(["another.test".to_string()]);
        let matcher = b
            .build_tracker_matcher()
            .await
            .unwrap()
            .expect("matcher built");
        assert!(matcher.is_blocked("custom-tracker.test"));
        assert!(matcher.is_blocked("sub.another.test"));
        assert!(!matcher.is_blocked("not-listed.test"));

        // No sources, no bundled toggle -> None (blocking stays off).
        let none = Browser::builder().build_tracker_matcher().await.unwrap();
        assert!(none.is_none());

        // Bundled toggle alone builds a matcher containing a known entry.
        let bundled = Browser::builder()
            .block_trackers(true)
            .build_tracker_matcher()
            .await
            .unwrap()
            .expect("bundled matcher");
        assert!(bundled.is_blocked("doubleclick.net"));
    }

    // ----- Browser::version (CDP Browser.getVersion) -----------------------

    /// [`Browser::version`] sends `Browser.getVersion` at browser scope (no
    /// `sessionId`) and returns the response's `product` field verbatim.
    #[tokio::test]
    async fn version_returns_product_string_from_browser_get_version() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move { b.version().await }
        });

        let id = mock.expect_cmd("Browser.getVersion").await;
        assert!(mock.last_sent().get("sessionId").is_none());
        mock.reply(
            id,
            json!({
                "protocolVersion": "1.3",
                "product": "Chrome/148.0.7778.181",
                "revision": "@abc123",
                "userAgent": "Mozilla/5.0 ...",
                "jsVersion": "13.0"
            }),
        )
        .await;

        let version = fut.await.unwrap().unwrap();
        assert_eq!(version, "Chrome/148.0.7778.181");

        conn.shutdown();
    }

    /// A `Browser.getVersion` response missing `product` must surface
    /// [`ZendriverError::Navigation`], not panic or silently return an empty
    /// string.
    #[tokio::test]
    async fn version_missing_product_field_is_a_navigation_error() {
        use zendriver_transport::testing::MockConnection;

        let (mut mock, conn) = MockConnection::pair();
        let browser = test_only_browser_from_conn(conn.clone());

        let fut = tokio::spawn({
            let b = browser.clone();
            async move { b.version().await }
        });

        let id = mock.expect_cmd("Browser.getVersion").await;
        mock.reply(id, json!({ "protocolVersion": "1.3" })).await;

        let err = fut.await.unwrap().unwrap_err();
        assert!(
            matches!(err, ZendriverError::Navigation(_)),
            "expected Navigation error, got: {err:?}"
        );

        conn.shutdown();
    }
}
