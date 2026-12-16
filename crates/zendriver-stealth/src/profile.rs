//! Profile types: ProfileKind enum, Platform enum, PerFieldOverride struct,
//! plus the StealthProfile builder.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::StealthError;
use crate::fingerprint::{Fingerprint, UserAgentMetadata};
use crate::persona::specs::ScreenSpec;

/// Stealth modes shipped by the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileKind {
    /// No stealth applied. Browser is launched stock; no JS patches, no UA scrub.
    Off,
    /// Launch flags (including a screen for headless Chrome) + UA scrub
    /// (HeadlessChrome → Chrome) + Emulation overrides. No JS bootstrap (see
    /// [`StealthProfile::native`]). Default.
    Native,
    /// Native + a JS bootstrap that patches what Chrome can't be told over CDP
    /// or at launch (see [`StealthProfile::spoofed`]). Each patch replaces a
    /// Chrome function with a JS one, which lie-detecting scripts can find.
    Spoofed,
}

/// JS `navigator.platform` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Platform {
    Win32,
    MacIntel,
    LinuxX86_64,
}

impl Platform {
    /// Map to the `navigator.platform` string Chrome reports for that OS.
    #[must_use]
    pub fn js_string(self) -> &'static str {
        match self {
            Platform::Win32 => "Win32",
            Platform::MacIntel => "MacIntel",
            Platform::LinuxX86_64 => "Linux x86_64",
        }
    }

    /// CDP `userAgentMetadata.platform` value (no version).
    #[must_use]
    pub fn ch_platform(self) -> &'static str {
        match self {
            Platform::Win32 => "Windows",
            Platform::MacIntel => "macOS",
            Platform::LinuxX86_64 => "Linux",
        }
    }

    /// UA-string OS token (the bit inside parentheses).
    #[must_use]
    pub fn ua_token(self) -> &'static str {
        match self {
            Platform::Win32 => "Windows NT 10.0; Win64; x64",
            Platform::MacIntel => "Macintosh; Intel Mac OS X 10_15_7",
            Platform::LinuxX86_64 => "X11; Linux x86_64",
        }
    }
}

/// Blink settings of a desktop whose only pointing device is a mouse or a
/// touchpad: a fine pointer that can hover. 4 is Blink's
/// `PointerType::kPointerFineType` and 2 its `HoverType::kHoverHoverType`
/// (`web_preferences.mojom`); the `available*` settings are bit sets of the
/// same values.
const MOUSE_BLINK_SETTINGS: &[&str] = &[
    "availablePointerTypes=4",
    "primaryPointerType=4",
    "availableHoverTypes=2",
    "primaryHoverType=2",
];

/// Whether a desktop Chrome of major `chrome_major` can report
/// `navigator.deviceMemory` as `gb`: a power of two, from 2 to 32 since
/// Chrome 146 (Chromium's `ApproximatedDeviceMemory`), and from 1 to 8
/// before (leaving out 0.25 and 0.5, which `gb` can't express).
fn desktop_chrome_reports_device_memory(gb: u32, chrome_major: u32) -> bool {
    let range = if chrome_major >= 146 { 2..=32 } else { 1..=8 };
    gb.is_power_of_two() && range.contains(&gb)
}

/// The major of `full` when `full` is a full Chrome version, such as
/// `"126.0.6478.126"`: four numbers joined by dots, each a `u32` written
/// without a leading zero (Chrome writes `0`, never `00` or `0126`), the
/// major from 1 to 9999.
fn major_of_full_version(full: &str) -> Option<u32> {
    let mut parts = full.split('.');
    let mut numbers = [0u32; 4];
    for number in &mut numbers {
        let part = parts.next()?;
        let canonical = part == "0" || !part.starts_with('0');
        if !canonical || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    if parts.next().is_some() || !(1..=9999).contains(&numbers[0]) {
        return None;
    }
    Some(numbers[0])
}

/// Where the Chrome version of the fingerprint being resolved came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionSource {
    /// The probe read it from the Chrome being launched.
    Probed,
    /// The caller gave a whole fingerprint with `StealthProfile::fingerprint`.
    Override,
    /// Nothing read it, so it is the fallback: `connect` doesn't probe, and
    /// a launch's probe can fail.
    Fallback,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub(crate) struct PerFieldOverride {
    pub memory_gb: Option<u32>,
    pub cpu_count: Option<u32>,
    pub chrome_major: Option<u32>,
    pub chrome_full: Option<String>,
    pub platform: Option<Platform>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub languages: Option<Vec<String>>,
    pub ua_string: Option<String>,
    pub ua_metadata: Option<UserAgentMetadata>,
    pub screen: Option<ScreenSpec>,
}

/// Stealth configuration passed to `BrowserBuilder::stealth(...)`.
#[derive(Debug, Clone)]
pub struct StealthProfile {
    pub(crate) kind: ProfileKind,
    pub(crate) extra_flags: Vec<String>,
    pub(crate) fingerprint_override: Option<Fingerprint>,
    pub(crate) per_field: PerFieldOverride,
    pub(crate) bypass_csp: bool,
    pub(crate) native_isolation: bool,
    /// Skip the WebGL vendor/renderer identity patch (and the coupled WebGPU
    /// value/fabrication spoof) for `spoofed`, independent of the real
    /// render-process site-isolation launch flags. See
    /// [`native_webgl`](Self::native_webgl) for the caller-facing setter.
    pub(crate) native_webgl: bool,
    /// GPU backend for the launch flags. Defaults to
    /// [`GpuBackend::Disabled`] — today's behavior. `BrowserBuilder` overrides
    /// this at launch when its own `gpu_backend` was set.
    pub(crate) gpu_backend: crate::GpuBackend,
    // Wired by `BrowserBuilder::stealth` in Task 17.
    #[allow(dead_code)]
    pub(crate) user_data_dir: Option<PathBuf>,
}

impl StealthProfile {
    /// No stealth: stock browser launch.
    ///
    /// Use this when you want a bare-bones Chrome with none of the launch
    /// flags or CDP overrides applied — e.g. when verifying that a problem
    /// reproduces in vanilla Chrome.
    ///
    /// ```
    /// use zendriver_stealth::StealthProfile;
    /// let p = StealthProfile::off();
    /// assert!(p.build_flags().is_empty());
    /// ```
    #[must_use]
    pub fn off() -> Self {
        Self {
            kind: ProfileKind::Off,
            extra_flags: Vec::new(),
            fingerprint_override: None,
            per_field: PerFieldOverride::default(),
            bypass_csp: false,
            native_isolation: false,
            native_webgl: false,
            gpu_backend: crate::GpuBackend::Disabled,
            user_data_dir: None,
        }
    }

    /// Launch flags + UA scrub + Emulation overrides, and no JS bootstrap.
    /// The default when stealth is requested.
    ///
    /// Under headless, the launch flags also give Chrome a screen: the
    /// configured one (see [`screen`](Self::screen)), else 1920x1080 with a
    /// 48-pixel taskbar, through Chrome's `--screen-info` switch, and windows
    /// that fill that screen's work area, through `--window-size` and
    /// `--window-position`. So Chrome itself reports a screen, window and
    /// viewport that agree, with no `Emulation.setDeviceMetricsOverride` and
    /// nothing patched in the page, to the page in front of each window.
    /// (On Linux, Chrome gives a background tab's page its viewport as its
    /// window.) The front page's viewport is the window minus the browser's
    /// toolbars, which headless Chrome emulates: 1920x945 by default
    /// (1904x937 on Windows, where the window also has a border).
    /// A `--screen-info` or `--window-size` switch that the caller passes
    /// wins over these. A headed Chrome reports the real display and window.
    /// (Headless Chrome takes `--screen-info` from version 135 on Linux, 136
    /// on Windows and 138 on macOS; an older one ignores it.)
    ///
    /// ```
    /// use zendriver_stealth::StealthProfile;
    /// let p = StealthProfile::native();
    /// assert!(!p.build_flags().is_empty());
    /// ```
    #[must_use]
    pub fn native() -> Self {
        Self {
            kind: ProfileKind::Native,
            extra_flags: Vec::new(),
            fingerprint_override: None,
            per_field: PerFieldOverride::default(),
            bypass_csp: false,
            native_isolation: false,
            native_webgl: false,
            gpu_backend: crate::GpuBackend::Disabled,
            user_data_dir: None,
        }
    }

    /// `native` + a JS bootstrap that patches what Chrome can't be told over
    /// CDP or at launch: `navigator.deviceMemory`, the WebGL and WebGPU
    /// values, noise on canvas, audio and client rects, fonts, and hardware
    /// hints (see [`Persona`](crate::Persona)). It also sends
    /// `Emulation.setHardwareConcurrencyOverride`, and, for a CPU count
    /// other than the host's, `Emulation.setCPUPerformanceOverride` with the
    /// tier that Chrome would most likely give that count
    /// (`navigator.cpuPerformance`; Chrome 153 on).
    ///
    /// Each patch replaces a Chrome function with a JS one, which
    /// lie-detecting scripts (such as creepjs) can find, so use `spoofed`
    /// only when the page must see a device other than this one.
    ///
    /// The bootstrap installs on pages whose Content Security Policy forbids
    /// every script, without [`bypass_csp`](Self::bypass_csp).
    ///
    /// ```
    /// use zendriver_stealth::StealthProfile;
    /// let p = StealthProfile::spoofed();
    /// assert!(!p.bypass_csp_enabled());
    /// ```
    #[must_use]
    pub fn spoofed() -> Self {
        Self {
            kind: ProfileKind::Spoofed,
            extra_flags: Vec::new(),
            fingerprint_override: None,
            per_field: PerFieldOverride::default(),
            bypass_csp: false,
            native_isolation: false,
            native_webgl: false,
            gpu_backend: crate::GpuBackend::Disabled,
            user_data_dir: None,
        }
    }

    /// Override the auto-detected [`Fingerprint`] wholesale.
    ///
    /// Use this when you need to pin a specific Chrome version / platform /
    /// hardware combination across runs (e.g. to keep request fingerprints
    /// stable across CI invocations).
    #[must_use]
    pub fn fingerprint(mut self, f: Fingerprint) -> Self {
        self.fingerprint_override = Some(f);
        self
    }
    /// Override `navigator.deviceMemory` (in GB) under `spoofed`, the profile
    /// that patches it, with `gb` verbatim.
    ///
    /// Chrome itself reports a power of two ([Device Memory spec][spec]): on
    /// desktop, from 2 to 32 since Chrome 146, and from 0.25 to 8 before. A
    /// value that the claimed Chrome major can't report is a tell, so
    /// resolving a `spoofed` fingerprint logs a warning for one (but keeps it).
    ///
    /// [spec]: https://www.w3.org/TR/device-memory/
    #[must_use]
    pub fn memory_gb(mut self, gb: u32) -> Self {
        self.per_field.memory_gb = Some(gb);
        self
    }
    /// Override `navigator.hardwareConcurrency` (the CPU count) under
    /// `spoofed`, the profile that overrides it, with `n` verbatim. When `n`
    /// isn't the host's count, `navigator.cpuPerformance` reports the tier
    /// that Chrome would most likely give it (on Chrome 153 or newer).
    ///
    /// Chrome refuses `0` (and counts above `i32::MAX`); the page then
    /// reports the host's count, and a warning says so.
    #[must_use]
    pub fn cpu_count(mut self, n: u32) -> Self {
        self.per_field.cpu_count = Some(n);
        self
    }
    /// Override the reported Chrome major version (e.g. `125`).
    ///
    /// UA-CH also reports a full version (`fullVersionList`), which zendriver
    /// doesn't invent. So a major that isn't the launched Chrome's needs
    /// [`chrome_full_version`](Self::chrome_full_version) too, or resolving the
    /// fingerprint fails with [`StealthError::InvalidOverride`]. A major that
    /// is the launched Chrome's keeps that Chrome's full version. When
    /// zendriver didn't read the Chrome's version (`connect` doesn't, and a
    /// launch's probe can fail), any major needs the full version.
    ///
    /// Under [`off`](Self::off), and beside a
    /// [`user_agent_metadata`](Self::user_agent_metadata) pin (which gives
    /// UA-CH), a full version can't reach the page, so the major alone is
    /// enough there.
    #[must_use]
    pub fn chrome_version(mut self, major: u32) -> Self {
        self.per_field.chrome_major = Some(major);
        self
    }
    /// Override the reported full Chrome version, such as `"126.0.6478.126"`
    /// (four numbers), and with it the major (`126`), which
    /// [`chrome_version`](Self::chrome_version) may then only repeat. Give a
    /// version that a real Chrome release has: UA-CH's `fullVersionList`
    /// reports it verbatim (its older `uaFullVersion` still reports the
    /// launched Chrome's version).
    ///
    /// Resolving the fingerprint fails with [`StealthError::InvalidOverride`]
    /// when `full` isn't four numbers (each without a leading zero, the major
    /// from 1 to 9999) or names another major than `chrome_version`.
    #[must_use]
    pub fn chrome_full_version(mut self, full: impl Into<String>) -> Self {
        self.per_field.chrome_full = Some(full.into());
        self
    }
    /// Override the reported [`Platform`] (`navigator.platform` + UA OS
    /// token + UAM `platform`).
    #[must_use]
    pub fn platform(mut self, p: Platform) -> Self {
        self.per_field.platform = Some(p);
        self
    }
    /// Override the reported locale (e.g. `"en-US"`, `"fr-FR"`).
    ///
    /// Adds `--lang=...` to the launch flags, and — unless
    /// [`languages`](Self::languages) is also set — sends
    /// `Emulation.setLocaleOverride` and supplies the `Accept-Language` list
    /// derived from it (`"fr-FR"` → `fr-FR,fr`).
    ///
    /// When both are set, the list wins the two CDP surfaces and only the
    /// `--lang` flag still follows this value; see
    /// [`languages`](Self::languages) for why.
    #[must_use]
    pub fn locale(mut self, l: impl Into<String>) -> Self {
        self.per_field.locale = Some(l.into());
        self
    }
    /// Override the reported language list (drives `navigator.languages`, the
    /// q-weighted `Accept-Language`, and `Emulation.setLocaleOverride` from
    /// its first entry). When unset, all three are derived from
    /// [`locale`](Self::locale) instead.
    ///
    /// The list outranks [`locale`](Self::locale) on all three because a real
    /// Chrome always reports `navigator.language` as `navigator.languages[0]`:
    /// setting both to disagreeing values describes a browser that cannot
    /// exist, and a `language` outside the advertised list is the more
    /// visible half of that contradiction. An empty list counts as unset.
    #[must_use]
    pub fn languages(mut self, langs: impl IntoIterator<Item = String>) -> Self {
        self.per_field.languages = Some(langs.into_iter().collect());
        self
    }
    /// Override the reported timezone via `Emulation.setTimezoneOverride`
    /// (IANA name, e.g. `"America/Los_Angeles"`). On Unix, `zendriver` also
    /// launches Chrome with `TZ` set to it (see its `BrowserBuilder::env`).
    #[must_use]
    pub fn timezone(mut self, tz: impl Into<String>) -> Self {
        self.per_field.timezone = Some(tz.into());
        self
    }
    /// Override the reported User-Agent string verbatim.
    ///
    /// Skips the composed-from-fingerprint step — prefer
    /// [`platform`](Self::platform) +
    /// [`chrome_full_version`](Self::chrome_full_version) unless you need an
    /// exact UA string.
    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.per_field.ua_string = Some(ua.into());
        self
    }
    /// Override the reported UA-CH (`userAgentMetadata`) wholesale.
    ///
    /// Skips the composed-from-fingerprint step entirely — the resolved
    /// [`Fingerprint::ua_metadata`] equals exactly what's passed here.
    /// Prefer this over hand-composing individual UA-CH fields when you
    /// need an exact, pre-built [`UserAgentMetadata`] (e.g. captured from a
    /// real browser). For persona-driven, field-wise UA-CH overrides that
    /// fall back to the derived value per sub-field, use a
    /// [`Persona`](crate::Persona)'s `ua.ua_metadata`
    /// ([`UaMetadata`](crate::UaMetadata)) instead, threaded via
    /// [`StealthObserver::with_persona`](crate::StealthObserver::with_persona).
    #[must_use]
    pub fn user_agent_metadata(mut self, m: UserAgentMetadata) -> Self {
        self.per_field.ua_metadata = Some(m);
        self
    }
    /// Override the reported screen wholesale, replacing the default of
    /// 1920x1080 with a 48-pixel taskbar.
    ///
    /// Under [`native`](Self::native) and [`spoofed`](Self::spoofed), a
    /// headless Chrome that zendriver launches gets this screen (see
    /// [`native`](Self::native)), and its window fills the work area that the
    /// `avail_*` fields describe. A headed Chrome, or one that
    /// `Browser::connect` attaches to, keeps its own screen. Like
    /// [`user_agent_metadata`](Self::user_agent_metadata), this is a
    /// profile-level pin; a [`Persona`](crate::Persona)'s `screen` field
    /// (threaded via
    /// [`StealthObserver::with_persona`](crate::StealthObserver::with_persona))
    /// takes precedence when both are set.
    #[must_use]
    pub fn screen(mut self, s: ScreenSpec) -> Self {
        self.per_field.screen = Some(s);
        self
    }
    /// Under [`native`](Self::native) and [`spoofed`](Self::spoofed), send
    /// `Page.setBypassCSP`, so the page's own Content Security Policy blocks
    /// nothing. Off by default; [`off`](Self::off) never sends it.
    ///
    /// The `spoofed` bootstrap doesn't need it: Chrome runs the bootstrap
    /// through DevTools, which CSP doesn't restrict. And a page can detect
    /// it, by loading a script that its policy forbids.
    #[must_use]
    pub fn bypass_csp(mut self, on: bool) -> Self {
        self.bypass_csp = on;
        self
    }
    /// Opt in to Chrome's **real** render-process site isolation:
    /// `IsolateOrigins`/`site-per-process` stay enabled — the launch flags
    /// omit the isolation-disabling `--disable-features=...` entries the
    /// library applies by default. Affects **only** the launch flags.
    ///
    /// # This is a trade-off, not a strict improvement
    ///
    /// The default this opts out of exists for a reason: disabling site
    /// isolation keeps every frame in one render process, which makes CDP
    /// target attachment simpler. Turning real isolation back on is useful
    /// when you want Chrome's stock process-isolation security boundary for a
    /// test harness. It is orthogonal to stealth — it changes no JS
    /// fingerprint surface.
    ///
    /// To skip the WebGL/WebGPU identity patch — a separate stealth axis this
    /// setter used to bundle in — use [`native_webgl`](Self::native_webgl).
    /// Set both to reproduce the pre-split `native_isolation(true)` behavior.
    ///
    /// Off by default. [`native`](Self::native) and [`spoofed`](Self::spoofed)
    /// are unaffected unless you call this explicitly, so existing callers
    /// see no behavior change.
    ///
    /// ```
    /// use zendriver_stealth::StealthProfile;
    /// let p = StealthProfile::spoofed().native_isolation(true);
    /// assert!(!p.build_flags().iter().any(|f| f.contains("IsolateOrigins")));
    /// assert!(p.native_isolation_enabled());
    /// ```
    #[must_use]
    pub fn native_isolation(mut self, on: bool) -> Self {
        self.native_isolation = on;
        self
    }

    /// Skip the WebGL vendor/renderer value-substitution patch (and the
    /// coupled WebGPU value/fabrication spoof, kept coherent with it) for the
    /// [`spoofed`](Self::spoofed) profile — the host's real
    /// `WebGLRenderingContext.getParameter`/`getSupportedExtensions` (and
    /// `navigator.gpu`) values pass through unpatched instead of reporting the
    /// coherent GPU identity `patches/webgl.js` spoofs by default (every
    /// readable parameter resolved from one capability tier, defaulting to an
    /// Apple Metal device).
    ///
    /// # This is a trade-off, not a strict improvement
    ///
    /// The WebGL patch is itself an anti-WAF *coherence* defense — some WAFs
    /// (Imperva/Incapsula) cross-check the WebGL identity against other
    /// signals and flag a real, host-specific renderer string as a bot tell
    /// when it doesn't match the rest of the spoofed fingerprint. Turning this
    /// on trades that coherence-with-a-fake-identity for coherence-with-the-
    /// real-host: useful when you need the host's actual GPU behavior
    /// (WebGL-heavy rendering/testing, screenshot fidelity) and evasion is not
    /// the priority. It is **not** "more stealthy" than the default — it
    /// removes an anti-detection defense.
    ///
    /// WebGL/WebGPU stay coherent: when this drops the WebGL patch, the
    /// separate WebGPU **value** adapter spoof (driven by the
    /// [`Persona`](crate::Persona) `webgpu` surface, `Value` by default) is
    /// skipped too, so `navigator.gpu` reports the real host adapter rather
    /// than one derived from a renderer the WebGL patch no longer applies. An
    /// explicit WebGPU [`Strategy::Block`](crate::Strategy) (hiding
    /// `navigator.gpu`) is renderer-neutral and is still honored.
    ///
    /// Independent of [`native_isolation`](Self::native_isolation), which only
    /// changes Chrome's launch flags. Set both to reproduce the pre-split
    /// `native_isolation(true)` bundle.
    ///
    /// Off by default — existing callers see no behavior change.
    ///
    /// ```
    /// use zendriver_stealth::StealthProfile;
    /// let p = StealthProfile::spoofed().native_webgl(true);
    /// // Axis 2 only: the launch flags are unchanged from a plain spoofed
    /// // profile — real site isolation stays disabled by default.
    /// assert!(p.build_flags().iter().any(|f| f.contains("IsolateOrigins")));
    /// assert!(p.native_webgl_enabled());
    /// ```
    #[must_use]
    pub fn native_webgl(mut self, on: bool) -> Self {
        self.native_webgl = on;
        self
    }

    /// Select the GPU backend Chrome renders WebGL / WebGPU with.
    ///
    /// Defaults to [`GpuBackend::Disabled`](crate::GpuBackend::Disabled),
    /// which reproduces zendriver's historical flags exactly. See
    /// [`GpuBackend`](crate::GpuBackend) for what each variant costs.
    ///
    /// ```
    /// use zendriver_stealth::{GpuBackend, StealthProfile};
    /// let flags = StealthProfile::spoofed().gpu_backend(GpuBackend::Native).build_flags();
    /// assert!(flags.iter().any(|f| f.starts_with("--use-angle=")));
    /// ```
    #[must_use]
    pub fn gpu_backend(mut self, backend: crate::GpuBackend) -> Self {
        self.gpu_backend = backend;
        self
    }
    /// Add a single extra Chrome launch flag (e.g. `"--proxy-server=..."`).
    ///
    /// [`build_flags`](Self::build_flags) returns it after the profile's own
    /// flags, as it is. So a `--disable-features` here is a second such
    /// switch, of which Chrome reads only the last; a launch through
    /// zendriver's `BrowserBuilder` merges them into one.
    #[must_use]
    pub fn arg(mut self, flag: impl Into<String>) -> Self {
        self.extra_flags.push(flag.into());
        self
    }
    /// Add a batch of Chrome launch flags.
    #[must_use]
    pub fn args(mut self, flags: impl IntoIterator<Item = String>) -> Self {
        self.extra_flags.extend(flags);
        self
    }

    // Consumed by `StealthObserver` in Task 13.
    #[allow(dead_code)]
    pub(crate) fn kind(&self) -> ProfileKind {
        self.kind
    }

    /// Apply the [`chrome_full_version`](Self::chrome_full_version) and
    /// [`chrome_version`](Self::chrome_version) pins to `fp`, whose version
    /// came from `source`.
    ///
    /// # Errors
    /// [`StealthError::InvalidOverride`] when the full version isn't one (see
    /// `major_of_full_version`), when the two pins name different majors, or
    /// when only a major is pinned, UA-CH would report a full version of it,
    /// and `fp`'s version isn't a known one of that major.
    #[allow(clippy::result_large_err)]
    fn apply_chrome_version(
        &self,
        fp: &mut Fingerprint,
        source: VersionSource,
    ) -> Result<(), StealthError> {
        let pinned_major = self.per_field.chrome_major;
        if let Some(full) = &self.per_field.chrome_full {
            let Some(major) = major_of_full_version(full) else {
                return Err(StealthError::InvalidOverride(format!(
                    "chrome_full_version({full:?}) isn't a full Chrome version, \
                     such as \"126.0.6478.126\""
                )));
            };
            if let Some(c) = pinned_major
                && c != major
            {
                return Err(StealthError::InvalidOverride(format!(
                    "chrome_version({c}) names another major than chrome_full_version({full:?})"
                )));
            }
            fp.chrome_major = major;
            fp.chrome_full = full.clone();
        } else if let Some(c) = pinned_major {
            // Under `off`, the observer applies nothing; under a UA-CH pin,
            // UA-CH comes from the pin. Either way, only the UA string's
            // `Chrome/c.0.0.0`, which `compose_ua_string` takes from the major
            // of `chrome_full`, can show the version.
            if self.kind == ProfileKind::Off || self.per_field.ua_metadata.is_some() {
                fp.chrome_major = c;
                fp.chrome_full = format!("{c}.0.0.0");
                return Ok(());
            }
            let known = match source {
                VersionSource::Probed => "the Chrome being launched",
                VersionSource::Override => "the fingerprint given with .fingerprint(..)",
                VersionSource::Fallback => {
                    return Err(StealthError::InvalidOverride(format!(
                        "chrome_version({c}) needs chrome_full_version too: zendriver didn't \
                         read the Chrome's version (connect() doesn't, and a launch's probe \
                         failed), and UA-CH reports a full version"
                    )));
                }
            };
            if c != fp.chrome_major {
                return Err(StealthError::InvalidOverride(format!(
                    "chrome_version({c}) isn't the major of {known} ({}), so UA-CH needs a \
                     full version of Chrome {c}: give it with chrome_full_version",
                    fp.chrome_major
                )));
            }
        }
        Ok(())
    }

    /// Resolve the final [`Fingerprint`]: either the explicit override or an
    /// auto-detected baseline, with per-field tweaks (`platform`, `locale`,
    /// `memory_gb`, …) applied on top.
    ///
    /// `chrome_exe` is probed for its Chrome major: by reading the binary's PE
    /// version resource on Windows, and by running `--version` on Unix (Windows
    /// Chrome answers `--version` by launching a browser that never exits, so it
    /// must not be executed there). Either probe failing falls back to a
    /// baked-in default, so the resolver never errors solely on Chrome being
    /// unavailable.
    ///
    /// `chrome_env` holds the changes to the inherited environment that
    /// Chrome will be launched with, in order: `(name, Some(value))` sets a
    /// variable, and `(name, None)` removes it. The Unix probe runs Chrome
    /// with them too, so that a Chrome which needs one of them (such as
    /// `LD_LIBRARY_PATH`) to run at all still gets its version read.
    ///
    /// # Errors
    /// Returns [`StealthError::SystemInfo`] when total-RAM detection fails
    /// (it runs unless a whole fingerprint is given), and
    /// [`StealthError::InvalidOverride`]
    /// when the Chrome version pins can't be honored (see
    /// [`chrome_version`](Self::chrome_version) and
    /// [`chrome_full_version`](Self::chrome_full_version)).
    // `StealthError` is large because `PatchFailed` wraps `CallError` (~152B).
    // Boxing it would cross the Task 5 file scope; bypass per-fn instead.
    #[allow(clippy::result_large_err)]
    pub fn resolve_fingerprint(
        &self,
        chrome_exe: &Path,
        chrome_env: &[(OsString, Option<OsString>)],
    ) -> Result<Fingerprint, StealthError> {
        let (mut fp, source) = match &self.fingerprint_override {
            Some(fp) => (fp.clone(), VersionSource::Override),
            None => {
                let (fp, version_read) =
                    Fingerprint::auto_detect_reporting_probe(chrome_exe, chrome_env)?;
                let source = if version_read {
                    VersionSource::Probed
                } else {
                    VersionSource::Fallback
                };
                (fp, source)
            }
        };
        // The Accept-Encoding the *real* binary advertises, captured before the
        // claimed-major override below (used only to warn on an uncorrectable skew).
        let binary_major = fp.chrome_major;
        if let Some(p) = self.per_field.platform {
            fp.platform = p;
        }
        self.apply_chrome_version(&mut fp, source)?;
        if let Some(n) = self.per_field.cpu_count {
            fp.cpu_count = n;
        }
        if let Some(g) = self.per_field.memory_gb {
            if self.kind == ProfileKind::Spoofed
                && !desktop_chrome_reports_device_memory(g, fp.chrome_major)
            {
                tracing::warn!(
                    memory_gb = g,
                    chrome_major = fp.chrome_major,
                    "stealth: a desktop Chrome of this major can't report this \
                     navigator.deviceMemory, so a page can tell; reporting it as asked",
                );
            }
            fp.memory_gb = g;
        }
        // Always recompose so `ua_metadata.{platform_version, architecture,
        // bitness}` track any `platform` / `chrome_major` overrides applied
        // above; then the explicit UA and UA-CH pins replace what it composed.
        fp.recompose();
        self.apply_ua_pins(&mut fp);
        // Screen has no "derived" baseline (unlike UA-CH) — `Fingerprint`
        // never had a screen concept before this, so leaving it `None` here
        // is exactly today's behavior (the observer's fixed 1920x1080).
        if let Some(s) = self.per_field.screen {
            fp.screen = Some(s);
        }
        if let Some(ref tz) = self.per_field.timezone {
            fp.timezone = Some(tz.clone());
        }
        if let Some(ref locale) = self.per_field.locale {
            fp.locale = Some(locale.clone());
        }
        if let Some(ref langs) = self.per_field.languages {
            fp.languages = Some(langs.clone());
        }
        // Accept-Encoding coherence is observable but NOT correctable over CDP:
        // Chrome's network service owns the header and ignores
        // `Network.setExtraHTTPHeaders` for it (verified, Chrome 148). When a
        // claimed major (from `chrome_full_version` or a whole fingerprint)
        // straddles the `zstd`/Chrome-123 boundary vs the launched binary, the
        // request advertises the binary's encodings — an Accept-Encoding vs
        // User-Agent mismatch we can only warn about.
        if let Some(coherent) = crate::headers::accept_encoding_skew(binary_major, fp.chrome_major)
        {
            tracing::warn!(
                claimed_major = fp.chrome_major,
                binary_major,
                coherent_accept_encoding = coherent,
                "stealth: claimed Chrome major advertises a different Accept-Encoding \
                 than the launched binary; Chrome controls this header and CDP cannot \
                 override it, so requests will leak the binary's encodings — claim \
                 the binary's major to stay coherent",
            );
        }
        Ok(fp)
    }

    /// Replace `fp`'s UA string and UA client hints with this profile's
    /// pins of them ([`user_agent`](Self::user_agent),
    /// [`user_agent_metadata`](Self::user_agent_metadata)), if any. Each
    /// pin replaces its value outright: a field-wise UA-CH override is what
    /// a [`Persona`](crate::Persona)'s `ua.ua_metadata` is for, resolved in
    /// the observer against the fingerprint instead.
    pub(crate) fn apply_ua_pins(&self, fp: &mut Fingerprint) {
        if let Some(ref ua) = self.per_field.ua_string {
            fp.ua_string = ua.clone();
        }
        if let Some(ref uam) = self.per_field.ua_metadata {
            fp.ua_metadata = uam.clone();
        }
    }

    /// Composed Chrome launch flag list: per-profile defaults plus any
    /// extras added via [`arg`](Self::arg) / [`args`](Self::args), with a
    /// `--lang=<locale>` flag injected when [`locale`](Self::locale) is set.
    ///
    /// ```
    /// use zendriver_stealth::StealthProfile;
    /// let flags = StealthProfile::native().locale("fr-FR").build_flags();
    /// assert!(flags.iter().any(|f| f == "--lang=fr-FR"));
    /// ```
    pub fn build_flags(&self) -> Vec<String> {
        let mut flags =
            crate::flags::flags_for_profile(self.kind, self.native_isolation, self.gpu_backend);
        if let Some(ref locale) = self.per_field.locale {
            flags.push(format!("--lang={locale}"));
        }
        flags.extend(self.extra_flags.iter().cloned());
        flags
    }

    /// Blink settings that make pages see this profile's pointing device, as
    /// `name=value` items of Chrome's `--blink-settings` switch.
    ///
    /// They are for a Chrome whose pages would otherwise see no pointing
    /// device. Headless Chrome on Linux has no input devices, so its pages
    /// match `(pointer: none)`, `(hover: none)`, `(any-pointer: none)` and
    /// `(any-hover: none)`: rare on a desktop, and flagged by bot detectors.
    /// (On macOS, Chrome always reports a mouse; on Windows, it reports the
    /// host's real devices, even when headless.) No CDP command can make
    /// these media features report a mouse: `Emulation.setEmulatedMedia`
    /// ignores them, and `Emulation.setTouchEmulationEnabled` gives them a
    /// touchscreen's values.
    ///
    /// Every [`Platform`] is a desktop operating system, so
    /// [`native`](Self::native) and [`spoofed`](Self::spoofed) return the
    /// settings of a mouse: a fine pointer that can hover. [`off`](Self::off)
    /// returns none, so that pages see Chrome's own values. A persona of a
    /// touch device would need other settings (a coarse pointer that can't
    /// hover), and a matching `navigator.maxTouchPoints`.
    ///
    /// Sending `Emulation.setTouchEmulationEnabled` with `enabled: false`
    /// (even if touch emulation was never on) puts back Chrome's own values,
    /// until the page navigates again.
    ///
    /// ```
    /// use zendriver_stealth::StealthProfile;
    /// let settings = StealthProfile::native().pointer_blink_settings();
    /// assert!(settings.contains(&"primaryPointerType=4"));
    /// assert!(StealthProfile::off().pointer_blink_settings().is_empty());
    /// ```
    #[must_use]
    pub fn pointer_blink_settings(&self) -> &'static [&'static str] {
        match self.kind {
            ProfileKind::Off => &[],
            ProfileKind::Native | ProfileKind::Spoofed => MOUSE_BLINK_SETTINGS,
        }
    }

    /// Whether the [`bypass_csp`](Self::bypass_csp) opt-in is on. `false`
    /// unless explicitly set.
    pub fn bypass_csp_enabled(&self) -> bool {
        self.bypass_csp
    }

    /// Whether the [`native_isolation`](Self::native_isolation) opt-in is
    /// active for this profile. `false` unless explicitly set.
    #[must_use]
    pub fn native_isolation_enabled(&self) -> bool {
        self.native_isolation
    }

    /// Whether the [`native_webgl`](Self::native_webgl) opt-in is active for
    /// this profile. `false` unless explicitly set.
    #[must_use]
    pub fn native_webgl_enabled(&self) -> bool {
        self.native_webgl
    }

    /// The GPU backend selected on this profile
    /// (default: [`GpuBackend::Disabled`](crate::GpuBackend::Disabled)).
    #[must_use]
    pub fn selected_gpu_backend(&self) -> crate::GpuBackend {
        self.gpu_backend
    }

    /// Returns the input-realism profile appropriate for this stealth profile.
    /// `spoofed` returns realistic timings; `native` and `off` return zero-overhead.
    #[must_use]
    pub fn input_profile(&self) -> crate::InputProfile {
        match self.kind {
            ProfileKind::Spoofed => crate::InputProfile::spoofed(),
            ProfileKind::Native | ProfileKind::Off => crate::InputProfile::native(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn platform_js_string_matches_chrome_output() {
        assert_eq!(Platform::Win32.js_string(), "Win32");
        assert_eq!(Platform::MacIntel.js_string(), "MacIntel");
        assert_eq!(Platform::LinuxX86_64.js_string(), "Linux x86_64");
    }

    #[test]
    fn platform_ch_platform_uses_no_version() {
        assert_eq!(Platform::MacIntel.ch_platform(), "macOS");
    }

    #[test]
    fn platform_ua_token_includes_arch() {
        assert!(Platform::Win32.ua_token().contains("Win64; x64"));
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod profile_tests {
    use super::*;
    use crate::fingerprint::UserAgentMetadata;

    #[test]
    fn off_profile_has_no_flags_no_patches() {
        let p = StealthProfile::off();
        assert_eq!(p.kind, ProfileKind::Off);
        assert!(p.build_flags().is_empty());
    }

    #[test]
    fn native_profile_has_flags() {
        let p = StealthProfile::native();
        assert_eq!(p.kind, ProfileKind::Native);
        assert!(!p.build_flags().is_empty());
    }

    #[test]
    fn bypass_csp_off_by_default_on_every_profile() {
        assert!(!StealthProfile::off().bypass_csp_enabled());
        assert!(!StealthProfile::native().bypass_csp_enabled());
        assert!(!StealthProfile::spoofed().bypass_csp_enabled());
    }

    #[test]
    fn native_isolation_off_by_default_on_every_profile() {
        assert!(!StealthProfile::off().native_isolation_enabled());
        assert!(!StealthProfile::native().native_isolation_enabled());
        assert!(!StealthProfile::spoofed().native_isolation_enabled());
    }

    #[test]
    fn native_isolation_toggle_sets_flag() {
        let p = StealthProfile::spoofed().native_isolation(true);
        assert!(p.native_isolation_enabled());
    }

    #[test]
    fn native_isolation_build_flags_omit_isolate_origins() {
        let flags = StealthProfile::native()
            .native_isolation(true)
            .build_flags();
        assert!(!flags.iter().any(|f| f.contains("IsolateOrigins")));
    }

    #[test]
    fn default_native_build_flags_still_disable_isolation_regression_guard() {
        // Existing default (no opt-in) must be unchanged.
        let flags = StealthProfile::native().build_flags();
        assert!(flags.iter().any(|f| f.contains("IsolateOrigins")));
    }

    #[test]
    fn native_webgl_off_by_default_on_every_profile() {
        assert!(!StealthProfile::off().native_webgl_enabled());
        assert!(!StealthProfile::native().native_webgl_enabled());
        assert!(!StealthProfile::spoofed().native_webgl_enabled());
    }

    #[test]
    fn native_webgl_toggle_sets_flag() {
        let p = StealthProfile::spoofed().native_webgl(true);
        assert!(p.native_webgl_enabled());
        // The WebGL axis is independent — it must not flip the isolation axis.
        assert!(!p.native_isolation_enabled());
    }

    #[test]
    fn native_webgl_true_native_isolation_false_build_flags_unaffected() {
        // The split is real, not cosmetic: toggling axis 2 (WebGL patch skip)
        // alone must leave the launch-flag list (axis 1) byte-for-byte equal to
        // a plain spoofed profile.
        let baseline = StealthProfile::spoofed().build_flags();
        let webgl_only = StealthProfile::spoofed().native_webgl(true).build_flags();
        assert_eq!(baseline, webgl_only);
    }

    #[test]
    fn native_isolation_true_native_webgl_false_build_flags_omit_isolate_origins() {
        // Axis 1 alone still drops the isolation-disabling features from the
        // launch flags, matching the pre-split behavior.
        let flags = StealthProfile::spoofed()
            .native_isolation(true)
            .build_flags();
        assert!(!flags.iter().any(|f| f.contains("IsolateOrigins")));
        assert!(!flags.iter().any(|f| f.contains("site-per-process")));
    }

    // --- gpu_backend opt-in (Task 2) ----------------------------------------

    #[test]
    fn stealth_profile_gpu_backend_defaults_to_disabled() {
        assert_eq!(
            StealthProfile::spoofed().build_flags(),
            StealthProfile::spoofed()
                .gpu_backend(crate::GpuBackend::Disabled)
                .build_flags(),
            "Disabled must be indistinguishable from not setting a backend"
        );
    }

    #[test]
    fn stealth_profile_gpu_backend_reaches_build_flags() {
        let flags = StealthProfile::spoofed()
            .gpu_backend(crate::GpuBackend::Native)
            .build_flags();
        assert!(flags.iter().any(|f| f.starts_with("--use-angle=")));
        assert!(
            !flags.iter().any(|f| f.contains("swiftshader")),
            "got: {flags:?}"
        );
    }

    #[test]
    fn builder_chains_set_fields() {
        let p = StealthProfile::spoofed()
            .memory_gb(16)
            .cpu_count(10)
            .chrome_version(125)
            .platform(Platform::MacIntel)
            .locale("en-US")
            .timezone("America/Los_Angeles")
            .arg("--proxy-server=http://x");
        assert_eq!(p.per_field.memory_gb, Some(16));
        assert_eq!(p.per_field.cpu_count, Some(10));
        assert_eq!(p.per_field.chrome_major, Some(125));
        assert_eq!(p.per_field.platform, Some(Platform::MacIntel));
        assert_eq!(p.per_field.locale.as_deref(), Some("en-US"));
        assert_eq!(p.per_field.timezone.as_deref(), Some("America/Los_Angeles"));
        assert!(
            p.extra_flags
                .contains(&"--proxy-server=http://x".to_string())
        );
    }

    #[test]
    fn build_flags_includes_locale_arg_when_set() {
        let flags = StealthProfile::native().locale("fr-FR").build_flags();
        assert!(flags.iter().any(|f| f == "--lang=fr-FR"));
    }

    #[test]
    fn spoofed_profile_uses_spoofed_input_profile() {
        let ip = StealthProfile::spoofed().input_profile();
        assert!(ip.typo_rate > 0.0);
    }

    #[test]
    fn native_profile_uses_native_input_profile() {
        let ip = StealthProfile::native().input_profile();
        assert_eq!(ip.typo_rate, 0.0);
    }

    #[test]
    fn off_profile_uses_native_input_profile() {
        let ip = StealthProfile::off().input_profile();
        assert_eq!(ip.typo_rate, 0.0);
    }

    #[test]
    fn resolve_fingerprint_with_explicit_override_skips_autodetect() {
        let fp = Fingerprint {
            platform: Platform::Win32,
            chrome_major: 120,
            chrome_full: "120.0.6099.234".into(),
            cpu_count: 8,
            memory_gb: 8,
            ua_string: String::new(),
            ua_metadata: UserAgentMetadata::realistic(Platform::Win32, 120, "120.0.6099.234"),
            timezone: None,
            locale: None,
            languages: None,
            screen: None,
        };
        let p = StealthProfile::native()
            .fingerprint(fp.clone())
            .platform(Platform::MacIntel);
        // Pass a path that doesn't exist; if it tried to probe, it'd fail.
        let resolved = p
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
            .unwrap();
        assert_eq!(resolved.platform, Platform::MacIntel); // per-field override applied
    }

    #[test]
    fn profile_languages_resolve_into_fingerprint() {
        let profile = StealthProfile::native().languages(["fr-FR".into(), "fr".into()]);
        let fp = Fingerprint {
            platform: Platform::Win32,
            chrome_major: 120,
            chrome_full: "120.0.6099.234".into(),
            cpu_count: 8,
            memory_gb: 8,
            ua_string: String::new(),
            ua_metadata: UserAgentMetadata::realistic(Platform::Win32, 120, "120.0.6099.234"),
            timezone: None,
            locale: None,
            languages: None,
            screen: None,
        };
        let profile = profile.fingerprint(fp);
        let resolved = profile
            .resolve_fingerprint(std::path::Path::new("/nonexistent-chrome"), &[])
            .expect("resolve ok");
        assert_eq!(resolved.languages.unwrap(), vec!["fr-FR", "fr"]);
    }

    fn bare_fp() -> Fingerprint {
        Fingerprint {
            platform: Platform::Win32,
            chrome_major: 120,
            chrome_full: "120.0.6099.234".into(),
            cpu_count: 8,
            memory_gb: 8,
            ua_string: String::new(),
            ua_metadata: UserAgentMetadata::realistic(Platform::Win32, 120, "120.0.6099.234"),
            timezone: None,
            locale: None,
            languages: None,
            screen: None,
        }
    }

    /// Resolve `profile` against [`bare_fp`] (Chrome 120.0.6099.234), with no
    /// probe of a Chrome.
    fn resolve_with(profile: StealthProfile) -> Result<Fingerprint, StealthError> {
        profile
            .fingerprint(bare_fp())
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
    }

    #[test]
    fn pinning_the_fingerprints_major_keeps_its_full_version() {
        let fp = Fingerprint {
            chrome_full: "120.0.6099.71".into(),
            ..bare_fp()
        };
        let resolved = StealthProfile::native()
            .chrome_version(120)
            .fingerprint(fp)
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
            .unwrap();
        assert_eq!(resolved.chrome_major, 120);
        assert_eq!(resolved.chrome_full, "120.0.6099.71");
    }

    #[test]
    fn a_major_alone_is_enough_where_a_full_version_cant_reach_the_page() {
        let metadata = UserAgentMetadata::realistic(Platform::Win32, 126, "126.0.6478.126");
        for profile in [
            StealthProfile::off().chrome_version(126),
            StealthProfile::native()
                .chrome_version(126)
                .user_agent_metadata(metadata.clone()),
        ] {
            let resolved = resolve_with(profile).unwrap();
            assert_eq!(resolved.chrome_major, 126);
            assert!(
                resolved.ua_string.contains("Chrome/126.0.0.0"),
                "{}",
                resolved.ua_string
            );
        }
    }

    #[test]
    fn a_major_alone_fails_when_the_chromes_version_wasnt_read() {
        // No fingerprint is given and the probe of a missing Chrome fails,
        // so the fingerprint holds the fallback version, whatever its major.
        let fallback = Fingerprint::auto_detect(std::path::Path::new("/nonexistent"), &[])
            .unwrap()
            .chrome_major;
        let err = StealthProfile::native()
            .chrome_version(fallback)
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
            .unwrap_err();
        assert!(err.to_string().contains("didn't read"), "{err}");
    }

    #[test]
    fn another_major_needs_a_full_version() {
        let err = resolve_with(StealthProfile::native().chrome_version(126)).unwrap_err();
        assert!(matches!(err, StealthError::InvalidOverride(_)), "{err:?}");
        assert!(err.to_string().contains("chrome_full_version"), "{err}");

        for profile in [
            StealthProfile::native().chrome_full_version("126.0.6478.126"),
            StealthProfile::native()
                .chrome_version(126)
                .chrome_full_version("126.0.6478.126"),
        ] {
            let resolved = resolve_with(profile).unwrap();
            assert_eq!(resolved.chrome_major, 126);
            assert_eq!(resolved.chrome_full, "126.0.6478.126");
            assert!(
                resolved
                    .ua_metadata
                    .full_version_list
                    .iter()
                    .any(|b| b.version == "126.0.6478.126"),
                "{:?}",
                resolved.ua_metadata.full_version_list
            );
        }
    }

    #[test]
    fn a_full_version_must_be_four_numbers_of_the_pinned_major() {
        for profile in [
            StealthProfile::native().chrome_full_version("126"),
            StealthProfile::native().chrome_full_version("126.0.6478"),
            StealthProfile::native().chrome_full_version("126.0.6478.x"),
            StealthProfile::native().chrome_full_version("126.0.6478.126.1"),
            StealthProfile::native().chrome_full_version("0126.0.6478.126"),
            StealthProfile::native().chrome_full_version("126.00.6478.126"),
            StealthProfile::native().chrome_full_version("0.0.6478.126"),
            StealthProfile::native().chrome_full_version("10000.0.1.2"),
            StealthProfile::native().chrome_full_version("126.0.6478.99999999999"),
            StealthProfile::native()
                .chrome_version(125)
                .chrome_full_version("126.0.6478.126"),
        ] {
            let err = resolve_with(profile).unwrap_err();
            assert!(matches!(err, StealthError::InvalidOverride(_)), "{err:?}");
        }
    }

    #[test]
    fn explicit_cpu_count_and_memory_gb_are_kept_verbatim() {
        for (cpu, mem) in [(1, 3), (64, 64), (0, 0)] {
            let resolved =
                resolve_with(StealthProfile::native().cpu_count(cpu).memory_gb(mem)).unwrap();
            assert_eq!((resolved.cpu_count, resolved.memory_gb), (cpu, mem));
        }
    }

    #[test]
    fn device_memory_that_chrome_reports_depends_on_the_major() {
        assert!(desktop_chrome_reports_device_memory(1, 145));
        assert!(desktop_chrome_reports_device_memory(8, 145));
        assert!(!desktop_chrome_reports_device_memory(16, 145));
        assert!(!desktop_chrome_reports_device_memory(1, 146));
        assert!(desktop_chrome_reports_device_memory(32, 146));
        assert!(!desktop_chrome_reports_device_memory(64, 159));
        assert!(!desktop_chrome_reports_device_memory(12, 159));
    }

    #[test]
    fn custom_ua_metadata_replaces_recompose_derived_when_supplied() {
        let custom = UserAgentMetadata::realistic(Platform::MacIntel, 150, "150.0.7500.0");
        let profile = StealthProfile::native()
            .fingerprint(bare_fp())
            .user_agent_metadata(custom.clone());
        let resolved = profile
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
            .unwrap();
        // Equals the SUPPLIED value exactly, not the recompose()-derived one
        // (which would be `realistic(Win32, 120, ...)` from `bare_fp()`).
        assert_eq!(resolved.ua_metadata, custom);
    }

    #[test]
    fn absent_ua_metadata_override_keeps_recompose_derived_behavior() {
        let profile = StealthProfile::native().fingerprint(bare_fp());
        let resolved = profile
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
            .unwrap();
        // No override → today's behavior: recompose()-derived from platform
        // + chrome_major, i.e. matches `UserAgentMetadata::realistic` for the
        // fingerprint's own (unoverridden) platform/version.
        assert_eq!(
            resolved.ua_metadata,
            UserAgentMetadata::realistic(Platform::Win32, 120, "120.0.6099.234")
        );
    }

    #[test]
    fn custom_screen_resolves_onto_fingerprint_when_supplied() {
        let screen = ScreenSpec::new(1536, 864, 1.25);
        let profile = StealthProfile::native()
            .fingerprint(bare_fp())
            .screen(screen);
        let resolved = profile
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
            .unwrap();
        assert_eq!(resolved.screen, Some(screen));
    }

    #[test]
    fn absent_screen_override_leaves_fingerprint_screen_none() {
        let profile = StealthProfile::native().fingerprint(bare_fp());
        let resolved = profile
            .resolve_fingerprint(std::path::Path::new("/nonexistent"), &[])
            .unwrap();
        // No override → today's behavior: no screen field influence at all.
        assert_eq!(resolved.screen, None);
    }
}
