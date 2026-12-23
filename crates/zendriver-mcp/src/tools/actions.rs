//! Element action handlers — `browser_click`, `_hover`, `_type`, `_press`,
//! `_set_value`, `_clear`, `_focus`, `_scroll_into_view`, `_upload`.
//!
//! Every handler shares the same skeleton:
//!
//! 1. Lock the session, fetch the current tab via
//!    [`crate::tools::common::current_tab`].
//! 2. Resolve the selector to an [`zendriver::Element`] via
//!    [`crate::tools::find::resolve`].
//! 3. Invoke the corresponding `Element::*` method (with options when the
//!    tool accepts them).
//! 4. Reply with an [`AckOutput`]. A tool whose action can lead to another
//!    page or tab (a click, a key press) watches for those with an
//!    [`Aftermath`], which makes the reply, an [`ActionOutput`].
//!
//! ## Key string → `zendriver::Key` mapping
//!
//! [`parse_key`] accepts named special keys (case-insensitive: "Enter",
//! "enter", "ENTER" all work) AND single ASCII characters (typed as
//! `Key::Char(c)`). Unknown names surface as an error listing the
//! accepted special-key names — surfacing typos to the agent rather than
//! silently mis-firing as a `Char` literal.
//!
//! ## MouseButton mapping
//!
//! [`MouseButtonArg`] mirrors the three buttons agents typically dispatch
//! (`Left / Middle / Right`). Back/forward thumb buttons exist on
//! [`zendriver::MouseButton`] but are intentionally not exposed over the
//! wire — they're rarely useful and add an enum-variant churn cost we
//! don't need yet.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;
use zendriver::{
    ClickOptions, Key, KeySequence, MouseButton, NavigationExpectation, PopupExpectation,
    SessionEvents, SpecialKey, Tab, TransportError, ZendriverError,
};

use crate::errors::McpServerError;
use crate::selectors::Selector;
use crate::state::SessionState;
use crate::tools::common::{ModifierArg, current_tab, modifiers_to_bits};
use crate::tools::dialogs::{OpenDialog, unless_dialog};
use crate::tools::find::resolve;

// ---------- shared output ------------------------------------------------

/// `{ ok: true }` reply of the tools that have nothing else to report but an
/// open dialog. A failure is reported as an error, never as `ok: false`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AckOutput {
    /// Always `true` for successful returns.
    pub ok: bool,
    /// The JavaScript dialog that the page shows now, if there is one. The
    /// page stands still until `browser_handle_dialog` answers it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<OpenDialog>,
}

impl AckOutput {
    /// The reply of a tool that has done its work on `tab`.
    pub(crate) fn on(tab: &Tab) -> Self {
        Self {
            ok: true,
            dialog: OpenDialog::on(tab),
        }
    }
}

/// Reply of a tool whose action can make the page open a tab: a click, a tap
/// or a key press.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ActionOutput {
    /// `ok`, and the dialog that the current tab shows. In the JSON, its
    /// fields are those of this struct.
    #[serde(flatten)]
    pub ack: AckOutput,
    /// The tab that the page opened (a `target="_blank"` link,
    /// `window.open`), if it has opened one by now: `browser_tab_list` shows
    /// one that a script opens later. The current tab stays the same: to
    /// work in the new one, call `browser_tab_switch` with its `id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_tab: Option<OpenedTab>,
}

/// Wait until the page of the new tab `tab` has loaded, or shows a dialog.
///
/// # Errors
///
/// [`McpServerError::Failed`], whose text names the tab, if its page can't be
/// loaded, or hasn't loaded at `deadline`; the error of
/// [`Tab::wait_for_load`], if the tab closes, say.
async fn wait_for_page(tab: &Tab, deadline: Instant) -> Result<(), McpServerError> {
    let failed = |what: &str| {
        McpServerError::Failed(format!(
            "The page opened tab `{}`, {what}. Use `browser_tab_switch` to look at that tab.",
            tab.target_id()
        ))
    };
    let loaded = async {
        loop {
            match tab.wait_for_load().await {
                // It gives up after 30 s, whatever the deadline.
                Err(ZendriverError::Timeout(_)) => {}
                loaded => return loaded,
            }
        }
    };
    let Ok(loaded) = tokio::time::timeout_at(deadline, loaded).await else {
        return Err(failed("which hasn't loaded in time"));
    };
    unless_dialog(loaded)?;
    // Chrome shows a page of its own instead of one that it can't load. The
    // tab's URL is that of the page it can't load.
    let shown = tab.evaluate::<String>("location.href");
    if let Ok(Ok(url)) = tokio::time::timeout_at(deadline, shown).await
        && url.starts_with("chrome-error:")
    {
        return Err(failed("whose page can't be loaded"));
    }
    Ok(())
}

/// How long to watch whether a new tab that doesn't show a page closes. Chrome
/// closes one in which a download has started (after some 10 ms on an idle
/// machine), but keeps one whose site has sent nothing to show.
const DOWNLOAD_TAB_CLOSES_WITHIN: Duration = Duration::from_millis(500);

/// A tab that a page opened.
#[derive(Debug, Serialize, JsonSchema, PartialEq, Eq)]
pub struct OpenedTab {
    /// CDP target id of the tab, for `browser_tab_switch` / `_close`.
    pub id: String,
    /// URL of its page. Absent if the site hasn't responded yet, or has sent
    /// nothing to show.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The JavaScript dialog that the tab shows now, if there is one. To
    /// answer it, switch to the tab and call `browser_handle_dialog`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<OpenDialog>,
    /// Why the tab is closed again, if it is: a download started in it, say,
    /// or its setup failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
}

impl OpenedTab {
    /// Describe `new_tab`, the outcome of a wait for a new tab: at once, or
    /// once its page has loaded, for which it gets until `load_by`.
    ///
    /// # Errors
    ///
    /// That of the wait for the tab, or that of [`wait_for_page`]. But a tab
    /// that has closed isn't an error: the description says so.
    async fn new(
        new_tab: Result<Tab, ZendriverError>,
        load_by: Option<Instant>,
    ) -> Result<Self, McpServerError> {
        let tab = match new_tab {
            Ok(tab) => tab,
            Err(ZendriverError::TabSetup { target_id, reason }) => {
                return Ok(Self {
                    id: target_id,
                    url: None,
                    dialog: None,
                    closed: Some(reason),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut loaded = Ok(());
        if let Some(deadline) = load_by {
            loaded = wait_for_page(&tab, deadline).await;
        }
        let closes_by = Instant::now() + DOWNLOAD_TAB_CLOSES_WITHIN;
        let mut url = None;
        let mut closed = None;
        loop {
            match tab.url().await {
                Ok(at) => url = Some(at.into()),
                Err(ZendriverError::TabSetup { reason, .. }) => closed = Some(reason),
                Err(ZendriverError::Transport(error))
                    if matches!(*error, TransportError::SessionDetached) =>
                {
                    closed = Some("The tab closed, as it does if a download starts in it.".into());
                }
                // It doesn't show a page (yet).
                Err(ZendriverError::Navigation(_)) => {
                    if loaded.is_ok() && Instant::now() < closes_by {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                }
                Err(error) => return Err(error.into()),
            }
            break;
        }
        if closed.is_none() {
            loaded?;
        }
        Ok(Self {
            id: tab.target_id().to_owned(),
            url,
            dialog: OpenDialog::on(&tab),
            closed,
        })
    }
}

// ---------- MouseButton + Key wire shapes --------------------------------

/// MCP-layer mouse button enum, mapped to [`zendriver::MouseButton`].
///
/// Only the three commonly-dispatched buttons; thumb buttons (Back /
/// Forward) are deliberately omitted to keep the schema small.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MouseButtonArg {
    /// Primary button (default).
    #[default]
    Left,
    /// Middle button (scroll wheel click).
    Middle,
    /// Secondary button.
    Right,
}

impl From<MouseButtonArg> for MouseButton {
    fn from(b: MouseButtonArg) -> Self {
        match b {
            MouseButtonArg::Left => MouseButton::Left,
            MouseButtonArg::Middle => MouseButton::Middle,
            MouseButtonArg::Right => MouseButton::Right,
        }
    }
}

/// Map a wire key string onto a [`zendriver::Key`].
///
/// Accepts (case-insensitive) every variant of
/// [`zendriver::SpecialKey`] by its CamelCase name, OR a single ASCII
/// character which becomes [`Key::Char(c)`][zendriver::Key::Char].
/// Unknown multi-character strings surface as an error listing
/// every accepted special-key name.
pub fn parse_key(s: &str) -> Result<Key, McpServerError> {
    // Single-char fast path: any single Unicode scalar becomes Char(c).
    let mut chars = s.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Ok(Key::Char(c));
    }
    let special = match s.to_ascii_lowercase().as_str() {
        "enter" | "return" => SpecialKey::Enter,
        "tab" => SpecialKey::Tab,
        "escape" | "esc" => SpecialKey::Escape,
        "backspace" => SpecialKey::Backspace,
        "delete" | "del" => SpecialKey::Delete,
        "space" => SpecialKey::Space,
        "arrowup" | "up" => SpecialKey::ArrowUp,
        "arrowdown" | "down" => SpecialKey::ArrowDown,
        "arrowleft" | "left" => SpecialKey::ArrowLeft,
        "arrowright" | "right" => SpecialKey::ArrowRight,
        "home" => SpecialKey::Home,
        "end" => SpecialKey::End,
        "pageup" => SpecialKey::PageUp,
        "pagedown" => SpecialKey::PageDown,
        "insert" | "ins" => SpecialKey::Insert,
        "capslock" => SpecialKey::CapsLock,
        "numlock" => SpecialKey::NumLock,
        "scrolllock" => SpecialKey::ScrollLock,
        "printscreen" => SpecialKey::PrintScreen,
        "pause" => SpecialKey::Pause,
        "contextmenu" => SpecialKey::ContextMenu,
        "f1" => SpecialKey::F1,
        "f2" => SpecialKey::F2,
        "f3" => SpecialKey::F3,
        "f4" => SpecialKey::F4,
        "f5" => SpecialKey::F5,
        "f6" => SpecialKey::F6,
        "f7" => SpecialKey::F7,
        "f8" => SpecialKey::F8,
        "f9" => SpecialKey::F9,
        "f10" => SpecialKey::F10,
        "f11" => SpecialKey::F11,
        "f12" => SpecialKey::F12,
        _ => {
            return Err(McpServerError::InvalidInput(format!(
                "Unknown key `{s}`. Accepted special keys: Enter, Tab, Escape, Backspace, Delete, Space, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, Insert, CapsLock, NumLock, ScrollLock, PrintScreen, Pause, ContextMenu, F1..F12. Single characters (e.g. `a`, `?`) are typed as `Key::Char`."
            )));
        }
    };
    Ok(Key::Special(special))
}

// ---------- browser_click ------------------------------------------------

/// Input for `browser_click`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClickInput {
    #[serde(flatten)]
    pub selector: Selector,
    /// Which mouse button to dispatch. Default: `left`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button: Option<MouseButtonArg>,
    /// `clickCount` for the CDP dispatch (set `2` for a double-click in
    /// a single call). Default: `1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub click_count: Option<u32>,
    /// When `true`, wait for the page that the click leads to, armed before
    /// it: the reply comes once the new document has loaded, in this tab or,
    /// if this one doesn't navigate, in one that the page opens, which
    /// `opened_tab` then describes. A navigation that stays in the document
    /// (`pushState`, a fragment) ends the wait at once; one that fails is an
    /// error, and so is a page that takes longer than
    /// `navigation_timeout_ms`. A JavaScript dialog ends the wait too: answer
    /// it, then use `browser_wait_for_url`. Default: `false`.
    #[serde(default)]
    pub wait_for_navigation: bool,
    /// How many milliseconds `wait_for_navigation` waits. Default: 30000.
    #[serde(default = "default_navigation_timeout_ms")]
    pub navigation_timeout_ms: u64,
}

const fn default_navigation_timeout_ms() -> u64 {
    30_000
}

/// How long after it has opened a tab a page may still start a navigation of
/// its own for the same action. A link whose `onclick` opens a tab does so
/// about a millisecond after the new tab is set up.
const NAVIGATES_WITHIN: Duration = Duration::from_millis(100);

/// The next navigation of the page that an action is on, watched from before
/// the action.
struct OwnNavigation {
    ends: NavigationExpectation,
    /// The starts of loads in the tab's frames.
    starts: SessionEvents,
}

impl OwnNavigation {
    /// Watch for the next navigation of `tab`, for at most `within` from the
    /// first wait for it.
    fn watch(tab: &Tab, within: Duration) -> Self {
        Self {
            ends: tab.expect_navigation().timeout(within),
            starts: tab.session().events(&["Page.frameStartedLoading"]),
        }
    }

    /// Wait for the navigation of `tab` (the one given to [`Self::watch`]) if
    /// it has started, or does so within [`NAVIGATES_WITHIN`]. Returns its
    /// outcome, or `None` if it doesn't start.
    async fn if_it_starts(&mut self, tab: &Tab) -> Option<Result<(), ZendriverError>> {
        let main_frame_starts = async {
            loop {
                match self.starts.next().await {
                    // The main frame's id is the target's.
                    Some(Ok(event)) if event.params["frameId"] == tab.target_id() => return,
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => std::future::pending().await,
                }
            }
        };
        tokio::time::timeout(NAVIGATES_WITHIN, main_frame_starts)
            .await
            .ok()?;
        Some((&mut self.ends).await.map(drop))
    }
}

/// What an action may lead to: a tab that the page opens and, if the caller
/// wants to wait for it, the page's next navigation. Watched from before the
/// action, so that neither can be missed.
pub(crate) struct Aftermath {
    /// The tab whose page the action is on.
    tab: Tab,
    popup: PopupExpectation,
    /// `None` if the caller doesn't want to wait for a page.
    navigation: Option<OwnNavigation>,
    /// How long [`Self::report`] waits for a page.
    within: Duration,
}

impl Aftermath {
    /// Watch for what the next action on `tab` leads to. To call before the
    /// action. If `wait`, [`Self::report`] waits for the page that the action
    /// leads to, for at most `timeout_ms` milliseconds.
    pub(crate) fn watch(tab: &Tab, wait: bool, timeout_ms: u64) -> Self {
        let within = Duration::from_millis(timeout_ms);
        Self {
            tab: tab.clone(),
            popup: tab.expect_popup().timeout(within),
            navigation: wait.then(|| OwnNavigation::watch(tab, within)),
            within,
        }
    }

    /// [`Self::watch`] for a tool that doesn't wait for a page.
    pub(crate) fn watch_for_a_tab(tab: &Tab) -> Self {
        Self::watch(tab, false, default_navigation_timeout_ms())
    }

    /// The reply of the tool. To call after the action.
    ///
    /// Without a wait, it has the tab that the page has opened by now, if any.
    /// With one, it comes once the page has navigated or, if it opens a tab
    /// and doesn't navigate itself, once that tab has loaded. A dialog ends
    /// the wait too, on either page.
    ///
    /// # Errors
    ///
    /// Those of the wait: a timeout, a page that didn't load.
    pub(crate) async fn report(self) -> Result<ActionOutput, McpServerError> {
        let Self {
            tab,
            mut popup,
            navigation,
            within,
        } = self;
        let deadline = Instant::now() + within;
        let mut new_tab = None;
        let mut load_by = None;
        if let Some(mut navigation) = navigation {
            tokio::select! {
                biased;
                waited = &mut popup => {
                    new_tab = Some(waited);
                    match navigation.if_it_starts(&tab).await {
                        Some(navigated) => unless_dialog(navigated)?,
                        None => load_by = Some(deadline),
                    }
                }
                navigated = &mut navigation.ends => match navigated {
                    // It is the new tab that takes long.
                    Err(ZendriverError::Timeout(_)) if popup.opened().is_some() => {
                        load_by = Some(deadline);
                    }
                    navigated => unless_dialog(navigated.map(drop))?,
                },
            }
        }
        if new_tab.is_none() && popup.opened().is_some() {
            new_tab = Some(popup.await);
        }
        let opened_tab = match new_tab {
            None | Some(Err(ZendriverError::DialogOpen { .. })) => None,
            Some(new_tab) => Some(OpenedTab::new(new_tab, load_by).await?),
        };
        Ok(ActionOutput {
            ack: AckOutput::on(&tab),
            opened_tab,
        })
    }
}

/// Click an element with realistic Bezier-path cursor approach + the full
/// actionability gate.
///
/// Always routes through [`zendriver::Element::click_with`] (even with
/// no overrides) so the per-call options struct stays the single source
/// of truth.
pub async fn click(
    state: Arc<Mutex<SessionState>>,
    input: ClickInput,
) -> Result<ActionOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    let opts = ClickOptions {
        button: input.button.unwrap_or_default().into(),
        click_count: input.click_count.unwrap_or(1),
        ..Default::default()
    };
    let aftermath = Aftermath::watch(&tab, input.wait_for_navigation, input.navigation_timeout_ms);
    el.click_with(opts).await?;
    // Other tools go on while the page loads.
    drop(s);
    aftermath.report().await
}

// ---------- browser_hover ------------------------------------------------

/// Input for `browser_hover`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HoverInput {
    #[serde(flatten)]
    pub selector: Selector,
}

/// Hover the cursor over an element's bbox center (realistic Bezier path).
pub async fn hover(
    state: Arc<Mutex<SessionState>>,
    input: HoverInput,
) -> Result<AckOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    el.hover().await?;
    Ok(AckOutput::on(&tab))
}

// ---------- browser_tap ---------------------------------------------------

/// Input for `browser_tap`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TapInput {
    #[serde(flatten)]
    pub selector: Selector,
}

/// Tap an element's bbox center: a touch `touchStart`/`touchEnd` pair, not
/// a mouse click.
///
/// Same scroll/actionability-gate/bbox-center path as `browser_click`, but
/// dispatches `Input.dispatchTouchEvent` instead of `Input.dispatchMouseEvent`
/// — for pages that branch on touch vs mouse input. Touch only (no pen /
/// pressure / tilt); see [`zendriver::Element::tap`]'s rustdoc for the
/// touch-capability-emulation caveat.
pub async fn tap(
    state: Arc<Mutex<SessionState>>,
    input: TapInput,
) -> Result<ActionOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    let aftermath = Aftermath::watch_for_a_tab(&tab);
    el.tap().await?;
    drop(s);
    aftermath.report().await
}

// ---------- browser_type -------------------------------------------------

/// Input for `browser_type`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TypeInput {
    #[serde(flatten)]
    pub selector: Selector,
    /// Text to type, character-by-character with realistic timing.
    pub text: String,
    /// When `true`, call `clear()` on the element before typing.
    /// Useful for replacing the contents of a pre-filled input. Default: `false`.
    #[serde(default)]
    pub clear_first: bool,
}

/// Type `text` into an element with realistic per-character timing.
///
/// When `clear_first: true`, the element's `value` is reset to `''` (via
/// `Element::clear`) before typing — useful for replacing the contents
/// of a pre-filled input without an explicit two-call sequence.
pub async fn type_text(
    state: Arc<Mutex<SessionState>>,
    input: TypeInput,
) -> Result<AckOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    if input.clear_first {
        el.clear().await?;
    }
    el.type_text(&input.text).await?;
    Ok(AckOutput::on(&tab))
}

// ---------- browser_press ------------------------------------------------

/// Input for `browser_press`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PressInput {
    #[serde(flatten)]
    pub selector: Selector,
    /// Named special key (e.g. "Enter", "Tab", "ArrowUp") OR a single
    /// character (e.g. "a"). Special-key names are case-insensitive.
    pub key: String,
    /// Modifier keys to hold while pressing `key` (a chord, e.g.
    /// `["ctrl"]` + `key: "a"` for select-all). Default none.
    #[serde(default)]
    pub modifiers: Vec<ModifierArg>,
    /// When `true`, wait for the page that the key press leads to (Enter in
    /// a form, say), armed before it: the reply comes once the new document
    /// has loaded, in this tab or, if this one doesn't navigate, in one that
    /// the page opens, which `opened_tab` then describes. A navigation that
    /// stays in the document (`pushState`, a fragment) ends the wait at once;
    /// one that fails is an error, and so is a page that takes longer than
    /// `navigation_timeout_ms`. A JavaScript dialog ends the wait too: answer
    /// it, then use `browser_wait_for_url`. Default: `false`.
    #[serde(default)]
    pub wait_for_navigation: bool,
    /// How many milliseconds `wait_for_navigation` waits. Default: 30000.
    #[serde(default = "default_navigation_timeout_ms")]
    pub navigation_timeout_ms: u64,
}

/// Focus an element + dispatch a single keystroke.
///
/// `key` accepts either a special-key name (Enter, Tab, etc.) or a single
/// character — see [`parse_key`] for the full accept list.
pub async fn press(
    state: Arc<Mutex<SessionState>>,
    input: PressInput,
) -> Result<ActionOutput, McpServerError> {
    let key = parse_key(&input.key)?;
    let mods = modifiers_to_bits(&input.modifiers);
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    let aftermath = Aftermath::watch(&tab, input.wait_for_navigation, input.navigation_timeout_ms);
    if mods.is_empty() {
        el.press(key).await?;
    } else {
        el.press_with(key, mods).await?;
    }
    // Other tools go on while the page loads.
    drop(s);
    aftermath.report().await
}

// ---------- browser_key_sequence -----------------------------------------

/// One step in a [`KeySequenceInput`]: either literal text or a key press
/// (optionally a modifier chord). Exactly one of `text` / `key` must be set.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyStep {
    /// Literal text to type (grapheme-by-grapheme). Mutually exclusive with
    /// `key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Key to press — a special-key name or single character (see
    /// `browser_press`). Mutually exclusive with `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Modifiers held while pressing `key` (ignored for `text`).
    #[serde(default)]
    pub modifiers: Vec<ModifierArg>,
}

/// Input for `browser_key_sequence`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeySequenceInput {
    #[serde(flatten)]
    pub selector: Selector,
    /// Ordered steps to dispatch: a mix of typed text and (chorded) key
    /// presses. Example: `[{ "key": "a", "modifiers": ["ctrl"] }, { "text":
    /// "replacement" }]` selects-all then types over it.
    pub sequence: Vec<KeyStep>,
}

/// Focus an element + dispatch a mixed text / key-chord sequence in order.
pub async fn key_sequence(
    state: Arc<Mutex<SessionState>>,
    input: KeySequenceInput,
) -> Result<ActionOutput, McpServerError> {
    // Build the lib sequence up front so a bad key name fails before we touch
    // the browser.
    let mut seq = KeySequence::new();
    for step in &input.sequence {
        match (&step.text, &step.key) {
            (Some(text), None) => seq = seq.text(text.clone()),
            (None, Some(key_str)) => {
                let key = parse_key(key_str)?;
                let mods = modifiers_to_bits(&step.modifiers);
                if mods.is_empty() {
                    match key {
                        Key::Special(sk) => seq = seq.key(sk),
                        Key::Char(_) => seq = seq.chord(key, mods),
                    }
                } else {
                    seq = seq.chord(key, mods);
                }
            }
            _ => {
                return Err(McpServerError::InvalidInput(
                    "each sequence step must set exactly one of `text` or `key`".into(),
                ));
            }
        }
    }
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    let aftermath = Aftermath::watch_for_a_tab(&tab);
    el.type_keys(seq).await?;
    drop(s);
    aftermath.report().await
}

// ---------- browser_set_value --------------------------------------------

/// Which property `browser_set_value` writes.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SetValueMode {
    /// Set the element's `.value` property + fire `input`/`change` (form
    /// fields). Default.
    #[default]
    Value,
    /// Set the element's `textContent` (non-form elements like `<div>`).
    Text,
}

/// Input for `browser_set_value`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetValueInput {
    #[serde(flatten)]
    pub selector: Selector,
    /// New value / text for the element.
    pub value: String,
    /// Whether `value` targets the `.value` property (form fields) or
    /// `textContent` (other elements). Default `value`.
    #[serde(default)]
    pub mode: SetValueMode,
}

/// Set an element's `value` (or `textContent`) directly.
///
/// `mode: value` (default) sets `.value` + fires bubbled `input`/`change`
/// events (React-style controlled inputs). `mode: text` sets `textContent`
/// for non-form elements. Faster than [`type_text`] when keystroke realism
/// doesn't matter.
pub async fn set_value(
    state: Arc<Mutex<SessionState>>,
    input: SetValueInput,
) -> Result<AckOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    match input.mode {
        SetValueMode::Value => el.set_value(&input.value).await,
        SetValueMode::Text => el.set_text(&input.value).await,
    }?;
    Ok(AckOutput::on(&tab))
}

// ---------- browser_clear ------------------------------------------------

/// How `browser_clear` empties an element.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClearMode {
    /// Reset `.value` to empty + fire `input` (fast). Default.
    #[default]
    Value,
    /// Focus + select-all + Backspace (emits real key events some inputs
    /// require). Slower but more faithful to user behavior.
    Backspace,
}

/// Input for `browser_clear`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClearInput {
    #[serde(flatten)]
    pub selector: Selector,
    /// Clearing strategy. Default `value`.
    #[serde(default)]
    pub mode: ClearMode,
}

/// Clear an element's value (directly, or by deleting keystroke-by-keystroke).
pub async fn clear(
    state: Arc<Mutex<SessionState>>,
    input: ClearInput,
) -> Result<AckOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    match input.mode {
        ClearMode::Value => el.clear().await,
        ClearMode::Backspace => el.clear_by_deleting().await,
    }?;
    Ok(AckOutput::on(&tab))
}

// ---------- browser_focus ------------------------------------------------

/// Input for `browser_focus`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FocusInput {
    #[serde(flatten)]
    pub selector: Selector,
}

/// Move keyboard focus to an element.
pub async fn focus(
    state: Arc<Mutex<SessionState>>,
    input: FocusInput,
) -> Result<AckOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    el.focus().await?;
    Ok(AckOutput::on(&tab))
}

// ---------- browser_scroll_into_view ------------------------------------

/// Input for `browser_scroll_into_view`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScrollInput {
    #[serde(flatten)]
    pub selector: Selector,
}

/// Scroll an element into view if it isn't already (see
/// [`zendriver::Element::scroll_into_view`]).
pub async fn scroll_into_view(
    state: Arc<Mutex<SessionState>>,
    input: ScrollInput,
) -> Result<AckOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    el.scroll_into_view().await?;
    Ok(AckOutput::on(&tab))
}

// ---------- browser_upload -----------------------------------------------

/// Input for `browser_upload`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadInput {
    #[serde(flatten)]
    pub selector: Selector,
    /// Absolute paths to attach to the `<input type="file">` element.
    pub paths: Vec<String>,
}

/// Attach files to an `<input type="file">` via CDP's
/// `DOM.setFileInputFiles`.
///
/// Bypasses the OS file picker. Paths must point at the file's location
/// on the host running the MCP server (not the client's machine) — CDP
/// reads the files server-side and wires them straight into the input's
/// `FileList`.
///
/// Scope is a direct `<input type="file">` only — `selector` must resolve
/// to the input itself. For a button/label that opens the picker
/// indirectly (a JS handler that clicks a hidden input, or any custom
/// upload widget), use `browser_expect_register` with
/// `kind: file_chooser` + `file_chooser_paths` instead: it intercepts
/// `Page.fileChooserOpened` so it works regardless of what triggered the
/// picker.
pub async fn upload(
    state: Arc<Mutex<SessionState>>,
    input: UploadInput,
) -> Result<AckOutput, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    let el = resolve(&tab, &input.selector).await?;
    el.upload_files(&input.paths).await?;
    Ok(AckOutput::on(&tab))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> Arc<Mutex<SessionState>> {
        Arc::new(Mutex::new(SessionState::new()))
    }

    /// Build a minimal css-only [`Selector`] for the no-browser error tests.
    fn css(s: &str) -> Selector {
        Selector {
            css: Some(s.into()),
            xpath: None,
            text: None,
            text_exact: None,
            text_regex: None,
            role: None,
            role_name: None,
            tag: None,
            attrs: vec![],
            text_case_insensitive: false,
            nth: None,
            visible_only: true,
            timeout_ms: 5000,
            frame_id: None,
        }
    }

    /// Convenience: assert `err` is the one that tells the agent to call
    /// `browser_open`.
    fn assert_suggests_browser_open(err: &McpServerError) {
        assert!(matches!(err, McpServerError::BrowserNotOpen), "{err:?}");
    }

    #[tokio::test]
    async fn click_with_no_browser_suggests_browser_open() {
        let err = click(
            fresh(),
            ClickInput {
                selector: css("button"),
                button: None,
                click_count: None,
                wait_for_navigation: false,
                navigation_timeout_ms: default_navigation_timeout_ms(),
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn hover_with_no_browser_suggests_browser_open() {
        let err = hover(fresh(), HoverInput { selector: css("a") })
            .await
            .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn tap_with_no_browser_suggests_browser_open() {
        let err = tap(
            fresh(),
            TapInput {
                selector: css("button"),
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn type_with_no_browser_suggests_browser_open() {
        let err = type_text(
            fresh(),
            TypeInput {
                selector: css("input"),
                text: "hello".into(),
                clear_first: false,
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn press_with_no_browser_suggests_browser_open() {
        // The parse_key path runs BEFORE the state lock, so we must pass a
        // valid key here — otherwise we'd be testing the key-parse error,
        // not the missing-browser one.
        let err = press(
            fresh(),
            PressInput {
                selector: css("input"),
                key: "Enter".into(),
                modifiers: Vec::new(),
                wait_for_navigation: false,
                navigation_timeout_ms: default_navigation_timeout_ms(),
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn set_value_with_no_browser_suggests_browser_open() {
        let err = set_value(
            fresh(),
            SetValueInput {
                selector: css("input"),
                value: "rust async".into(),
                mode: SetValueMode::Value,
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn clear_with_no_browser_suggests_browser_open() {
        let err = clear(
            fresh(),
            ClearInput {
                selector: css("input"),
                mode: ClearMode::Value,
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn focus_with_no_browser_suggests_browser_open() {
        let err = focus(
            fresh(),
            FocusInput {
                selector: css("input"),
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn scroll_into_view_with_no_browser_suggests_browser_open() {
        let err = scroll_into_view(
            fresh(),
            ScrollInput {
                selector: css("footer"),
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    #[tokio::test]
    async fn upload_with_no_browser_suggests_browser_open() {
        let err = upload(
            fresh(),
            UploadInput {
                selector: css("input[type=file]"),
                paths: vec!["/tmp/a.txt".into()],
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert_suggests_browser_open(&err);
    }

    // ---- parse_key -----------------------------------------------------

    #[test]
    fn parse_key_accepts_canonical_special_names() {
        assert_eq!(parse_key("Enter").unwrap(), Key::Special(SpecialKey::Enter));
        assert_eq!(parse_key("Tab").unwrap(), Key::Special(SpecialKey::Tab));
        assert_eq!(
            parse_key("Backspace").unwrap(),
            Key::Special(SpecialKey::Backspace)
        );
        assert_eq!(
            parse_key("ArrowUp").unwrap(),
            Key::Special(SpecialKey::ArrowUp)
        );
        assert_eq!(parse_key("F5").unwrap(), Key::Special(SpecialKey::F5));
    }

    #[test]
    fn parse_key_is_case_insensitive_for_special_names() {
        assert_eq!(parse_key("enter").unwrap(), Key::Special(SpecialKey::Enter));
        assert_eq!(parse_key("ENTER").unwrap(), Key::Special(SpecialKey::Enter));
        assert_eq!(
            parse_key("arrowdown").unwrap(),
            Key::Special(SpecialKey::ArrowDown)
        );
        assert_eq!(parse_key("ESC").unwrap(), Key::Special(SpecialKey::Escape));
    }

    #[test]
    fn parse_key_treats_single_char_as_char_variant() {
        assert_eq!(parse_key("a").unwrap(), Key::Char('a'));
        assert_eq!(parse_key("?").unwrap(), Key::Char('?'));
        // Single Unicode scalar should also route to Char.
        assert_eq!(parse_key("é").unwrap(), Key::Char('é'));
    }

    #[test]
    fn parse_key_rejects_unknown_special_with_accepted_list() {
        let err = parse_key("Zomg").expect_err("unknown key must error");
        assert!(err.to_string().contains("Unknown key `Zomg`"), "{err}");
        // The error must list valid alternatives so an agent can recover
        // without external docs — sample a few well-known names.
        assert!(err.to_string().contains("Enter"), "{err}");
        assert!(err.to_string().contains("Backspace"), "{err}");
        assert!(err.to_string().contains("F1..F12"), "{err}");
    }

    #[test]
    fn parse_key_accepts_arrow_aliases_and_return_alias() {
        // Friendlier aliases so agents don't have to remember the exact
        // CamelCase form.
        assert_eq!(
            parse_key("return").unwrap(),
            Key::Special(SpecialKey::Enter)
        );
        assert_eq!(parse_key("up").unwrap(), Key::Special(SpecialKey::ArrowUp));
        assert_eq!(
            parse_key("down").unwrap(),
            Key::Special(SpecialKey::ArrowDown)
        );
        assert_eq!(
            parse_key("left").unwrap(),
            Key::Special(SpecialKey::ArrowLeft)
        );
        assert_eq!(
            parse_key("right").unwrap(),
            Key::Special(SpecialKey::ArrowRight)
        );
    }

    // ---- MouseButtonArg ------------------------------------------------

    #[test]
    fn mouse_button_arg_maps_to_zendriver_variants() {
        assert_eq!(MouseButton::from(MouseButtonArg::Left), MouseButton::Left);
        assert_eq!(
            MouseButton::from(MouseButtonArg::Middle),
            MouseButton::Middle
        );
        assert_eq!(MouseButton::from(MouseButtonArg::Right), MouseButton::Right);
    }
}
