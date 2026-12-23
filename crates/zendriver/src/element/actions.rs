//! [`Element`] actions: `click` / `hover` / `focus` / `scroll_into_view` /
//! `set_value` / `select_options` / `set_text` / `clear` / `upload_files` /
//! `mouse_drag` / `flash` / `highlight_overlay`.
//!
//! Each action wraps its CDP dispatch sequence in an internal "refresh on
//! stale" wrapper so a stale handle (post-navigation, post-React-rerender)
//! transparently re-resolves once and retries.
//!
//! `hover` / `hover_fast`:
//!   1. `scroll_into_view` — bring the element into the viewport so its
//!      bbox center is a real, dispatchable coordinate.
//!   2. Actionability gate (`visible + stable + receives_pointer`) — avoids
//!      mid-transition hover races and overlay occlusion. Pointer events
//!      are dispatched at the geometric center, so the element must be the
//!      actual hit-test target there. `enabled` is left off — hover doesn't
//!      activate the element, so disabled controls still accept mouseover.
//!   3. Compute bbox center (`x + width / 2`, `y + height / 2`).
//!   4. Dispatch the mouse-move via the shared [`crate::input::InputController`].
//!      `hover` uses a realistic Bezier path; `hover_fast` uses a single
//!      teleport dispatch for test/automation paths.
//!
//! `focus`: `scroll_into_view`, then the actionability gate (visible +
//! enabled — no pointer or stability requirement; focus routes through the
//! focused element, not the cursor's position), then `el.focus()` in the main
//! world. The scroll leads for the same reason it does under `hover` and
//! `click`: the visibility check is a viewport intersection, so a field below
//! the fold — the ordinary case for a sign-up or checkout form, and the whole
//! typing surface (`type_text`, `press`, `type_keys`) focuses first — would
//! otherwise fail the gate outright.
//!
//! `scroll_into_view`: no actionability gate (this *is* the visibility
//! prereq other actions wait for). Sends `DOM.scrollIntoViewIfNeeded`,
//! Chrome's own scroll, which moves nothing when the element is already in
//! view, as a person wouldn't, and is instant, so the post-scroll bbox is
//! final by the time the next CDP call runs.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::element::Element;
use crate::error::{Result, ZendriverError};
use crate::input::keyboard::{Key, KeyModifiers, SpecialKey};
use crate::input::mouse::{self, MouseButton};
use crate::query::actionability::{self, ActionabilityCheck};

/// Default deadline for the actionability gate before each action. Matches
/// the value the spec calls out for P3; per-call override land in P4 when
/// the per-action options structs grow.
const DEFAULT_ACTIONABILITY_TIMEOUT: Duration = Duration::from_secs(5);

/// Fills a form control, and fires bubbled `input` and `change` events.
///
/// `wanted` is an array: the one value to set, or, when `asOptions`, the
/// options to choose, each named by its value or else by its label. Returns
/// null, or, having changed nothing, the reason why the element can't be
/// filled so.
///
/// An `<input>` or a `<textarea>` is assigned through its prototype's own
/// `value` setter, because React shadows it, on each such element, with a
/// setter that keeps a copy of the value (`_valueTracker`). An assignment
/// through that one updates the copy too, so React finds nothing new when it
/// gets the `input` event, skips `onChange`, and reverts the field on the next
/// render. (This runs in zendriver's isolated world, whose own wrapper of the
/// element never has React's setter; the prototype's setter is what it reaches
/// either way.)
const FILL_JS: &str = r#"function(el, wanted, asOptions) {
    const tag = `<${this.localName}>`;
    if (this instanceof HTMLSelectElement) {
        const options = [...this.options];
        const tidy = text => text.trim().replace(/\s+/g, ' ');
        const chosen = [];
        for (const name of wanted) {
            const option = options.find(o => o.value === name)
                ?? (asOptions ? options.find(o => tidy(o.label) === tidy(name)) : undefined);
            if (!option) {
                const listed = options.slice(0, 20)
                    .map(o => JSON.stringify(asOptions ? tidy(o.label) : o.value)).join(', ');
                const more = options.length > 20 ? `, and ${options.length - 20} more` : '';
                return `none of its options has the value${asOptions ? ' or the label' : ''} `
                    + `${JSON.stringify(name)}; it has ${listed || 'no options'}${more}`;
            }
            if (asOptions && option.matches(':disabled')) {
                return `its option ${JSON.stringify(name)} is disabled`;
            }
            chosen.push(option);
        }
        if (asOptions && this.matches(':disabled')) return `the ${tag} is disabled`;
        if (!this.multiple && chosen.length !== 1) {
            return `the ${tag} takes exactly one option, not ${chosen.length}`;
        }
        for (const option of options) option.selected = chosen.includes(option);
    } else if (asOptions) {
        return `a ${tag} has no options to choose, only a <select> does`;
    } else {
        const kind = [HTMLInputElement, HTMLTextAreaElement].find(k => this instanceof k);
        if (!kind) return `a ${tag} has no value to set`;
        const setter = Object.getOwnPropertyDescriptor(kind.prototype, 'value').set;
        const [value] = wanted;
        if (kind === HTMLInputElement && value) {
            // An input drops a value that its type doesn't allow, such as a
            // number that isn't one, and is empty then.
            const probe = document.createElement('input');
            probe.type = this.type;
            setter.call(probe, value);
            if (!probe.value) {
                return `an <input type="${this.type}"> doesn't take the value ${JSON.stringify(value)}`;
            }
        }
        setter.call(this, value);
    }
    this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    this.dispatchEvent(new Event('change', { bubbles: true }));
    return null;
}"#;

/// Focuses the element with the native `focus()` of the world it runs in,
/// and returns whether the element should get its own `focus()` instead:
/// whether it is a custom element (its name has a `-`) that didn't take
/// the focus, neither itself nor inside it (in its shadow root, which
/// counts as itself, or in a descendant). See [`Element::focus`].
const FOCUS_JS: &str = "function(){ \
        this.focus(); \
        const active = this.getRootNode().activeElement; \
        const focused = active === this || this.contains(active); \
        return !focused && this.localName.includes('-'); \
    }";

/// Returns the length of the value that Backspace deletes from: that of the
/// focused element, looking into open shadow roots, if it has a string
/// `value`; else the element's own `value`'s; else 0.
const VALUE_LEN_JS: &str = "function(){ \
        let active = document.activeElement; \
        while (active && active.shadowRoot && active.shadowRoot.activeElement) { \
            active = active.shadowRoot.activeElement; \
        } \
        const v = active && typeof active.value === 'string' ? active.value : this.value; \
        return typeof v === 'string' ? v.length : 0; \
    }";

/// Extra Backspace presses [`Element::clear_by_deleting`] issues beyond the
/// reported value length — covers off-by-one reporting and IME composition
/// tails so a near-empty field still ends up fully cleared.
const CLEAR_BY_DELETING_SLACK: usize = 2;

/// Hard ceiling on Backspace presses in [`Element::clear_by_deleting`].
/// Bounds the keystroke loop so a pathological / lying `value.length` can't
/// spin it unboundedly.
const CLEAR_BY_DELETING_MAX: usize = 4096;

/// How often [`Element::clear_by_deleting`] re-reads the field to see whether
/// it is already empty. Each Backspace is a CDP round-trip, so probing lets the
/// common case (the select-all chord cleared the whole value in one stroke)
/// exit after a single extra read instead of spending the full budget; probing
/// every stroke would double the round-trips on fields that do need them.
const PROBE_EVERY_N_BACKSPACES: usize = 16;

/// Per-call knobs for [`Element::click_with`].
///
/// `Default` matches the behavior of [`Element::click`]: a left, single,
/// realistic click at the element's bbox center with no modifiers held and
/// full actionability gating. Override fields individually for richer
/// dispatches (right-click, modifier-held click, raw teleport, etc.).
///
/// # Examples
///
/// ```no_run
/// # async fn ex() -> zendriver::Result<()> {
/// use zendriver::{ClickOptions, MouseButton};
/// # let browser = zendriver::Browser::builder().launch().await?;
/// # let tab = browser.main_tab();
/// let el = tab.find().css("button").one().await?;
/// el.click_with(ClickOptions {
///     button: MouseButton::Right,
///     click_count: 2,
///     ..Default::default()
/// }).await?;
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ClickOptions {
    /// Which mouse button to dispatch. [`MouseButton::Left`] by default.
    pub button: MouseButton,
    /// Modifier keys held during the dispatch. Empty by default.
    pub modifiers: KeyModifiers,
    /// Number of press/release pairs to emit. `1` by default; `2` sends the
    /// two pairs carrying `clickCount` 1 then 2 that Chrome produces for a
    /// real double-click, rather than one pair carrying `clickCount: 2`
    /// (which a page counting `mousedown` events cannot distinguish from a
    /// single click). `0` is treated as `1`.
    pub click_count: u32,
    /// Skip the actionability gate when true. Use sparingly — bypasses the
    /// visibility/stability/pointer checks. Mirrors Playwright's
    /// `force: true`.
    pub force: bool,
    /// Bezier-interpolated cursor path (`true`) vs single teleport
    /// dispatch (`false`). `true` by default; the `click_fast` shortcut
    /// flips this for deterministic test paths.
    pub realistic: bool,
    /// Click position relative to the element's bbox top-left
    /// (`(dx, dy)`). `None` clicks at the bbox center.
    pub position: Option<(f64, f64)>,
}

impl Default for ClickOptions {
    fn default() -> Self {
        Self {
            button: MouseButton::Left,
            modifiers: KeyModifiers::empty(),
            click_count: 1,
            force: false,
            realistic: true,
            position: None,
        }
    }
}

/// An error if `refusal`, the result of a page function that returns null or
/// the reason why the element can't be filled, is a reason.
pub(crate) fn not_fillable(refusal: &Value) -> Result<()> {
    match refusal["value"].as_str() {
        Some(reason) => Err(ZendriverError::NotFillable(reason.to_string())),
        None => Ok(()),
    }
}

impl Element {
    /// Click this element with realistic defaults.
    ///
    /// Left button, single click, Bezier-path cursor approach, and the full
    /// actionability gate. Equivalent to
    /// `click_with(ClickOptions::default())`. For right-click / modifier-held
    /// / double-click / raw-teleport variations, use [`Element::click_with`].
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::NotActionable`] when the actionability gate
    /// times out, [`ZendriverError::ElementStale`] when the handle can't be
    /// refreshed.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let btn = tab.find().css("button#submit").one().await?;
    /// btn.click().await?;
    /// # Ok(()) }
    /// ```
    pub async fn click(&self) -> Result<()> {
        self.click_with(ClickOptions::default()).await
    }

    /// Click this element with a deterministic raw teleport.
    ///
    /// Skips the Bezier interpolation [`Element::click`] uses and bypasses
    /// the actionability gate. Equivalent to
    /// `click_with(ClickOptions { realistic: false, force: true, ..Default::default() })`.
    /// Intended for test paths and fast automation flows where realism
    /// and per-action gating get in the way.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let btn = tab.find().css("button").one().await?;
    /// btn.click_fast().await?;
    /// # Ok(()) }
    /// ```
    pub async fn click_fast(&self) -> Result<()> {
        self.click_with(ClickOptions {
            realistic: false,
            force: true,
            ..Default::default()
        })
        .await
    }

    /// Click this element with explicit [`ClickOptions`].
    ///
    /// See module docs for the dispatch sequence — same shape as `hover`
    /// (scroll → gate → bbox math → pointer dispatch) but emits the
    /// `mousePressed` + `mouseReleased` pair after the cursor arrives.
    /// `opts.force` skips the actionability gate; `opts.position` shifts
    /// the click point off bbox-center.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use zendriver::{ClickOptions, MouseButton};
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let row = tab.find().css("tr.contact").one().await?;
    /// row.click_with(ClickOptions {
    ///     button: MouseButton::Right,
    ///     ..Default::default()
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub async fn click_with(&self, opts: ClickOptions) -> Result<()> {
        self.with_refresh(|| async move {
            self.scroll_point_into_view(opts.position).await?;
            if !opts.force {
                actionability::wait_actionable(
                    self,
                    ActionabilityCheck {
                        hit_point: opts.position,
                        ..ActionabilityCheck::FULL
                    },
                    DEFAULT_ACTIONABILITY_TIMEOUT,
                )
                .await?;
            }
            let bbox = self
                .bounding_box()
                .await?
                .ok_or_else(|| ZendriverError::Navigation("element has no bounding box".into()))?;
            let (tx, ty) = match opts.position {
                Some((dx, dy)) => (bbox.x + dx, bbox.y + dy),
                None => (bbox.x + bbox.width / 2.0, bbox.y + bbox.height / 2.0),
            };
            let input = self.inner.tab.input().clone();
            mouse::click_at(&input, &self.inner.tab, tx, ty, &opts).await
        })
        .await
    }

    /// Tap this element's bbox center.
    ///
    /// Mirrors [`Element::click`]'s dispatch shape — `scroll_into_view` →
    /// full actionability gate → bbox center — but ends in
    /// [`crate::Tab::tap`] (a `touchStart`/`touchEnd` pair) instead of a
    /// mouse press/release. No `Emulation.setTouchEmulationEnabled` call:
    /// see [`crate::Tab::tap`]'s rustdoc for why a bare dispatch is enough
    /// and what it deliberately does *not* emulate (touch-capability
    /// signals — `ontouchstart`/`maxTouchPoints` — belong with Phase-7
    /// mobile device emulation).
    ///
    /// Scope is touch only: no pressure / pen / stylus / tilt input.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::NotActionable`] when the actionability gate
    /// times out, [`ZendriverError::ElementStale`] when the handle can't be
    /// refreshed.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let btn = tab.find().css("button#submit").one().await?;
    /// btn.tap().await?;
    /// # Ok(()) }
    /// ```
    pub async fn tap(&self) -> Result<()> {
        self.with_refresh(|| async move {
            self.scroll_point_into_view(None).await?;
            actionability::wait_actionable(
                self,
                ActionabilityCheck::FULL,
                DEFAULT_ACTIONABILITY_TIMEOUT,
            )
            .await?;
            let bbox = self
                .bounding_box()
                .await?
                .ok_or_else(|| ZendriverError::Navigation("element has no bounding box".into()))?;
            let cx = bbox.x + bbox.width / 2.0;
            let cy = bbox.y + bbox.height / 2.0;
            self.inner.tab.tap(cx, cy).await
        })
        .await
    }

    /// Hover the cursor over this element's bbox center.
    ///
    /// Uses a realistic Bezier-interpolated mouse path. See module docs for
    /// the full sequence (`scroll_into_view` → actionability gate → bbox
    /// center → dispatch). Use [`Element::hover_fast`] when the cursor path
    /// doesn't matter.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let nav = tab.find().css("nav.dropdown").one().await?;
    /// nav.hover().await?;
    /// # Ok(()) }
    /// ```
    pub async fn hover(&self) -> Result<()> {
        self.with_refresh(|| async move {
            self.scroll_point_into_view(None).await?;
            actionability::wait_actionable(
                self,
                ActionabilityCheck::HOVER,
                DEFAULT_ACTIONABILITY_TIMEOUT,
            )
            .await?;
            let bbox = self
                .bounding_box()
                .await?
                .ok_or_else(|| ZendriverError::Navigation("element has no bounding box".into()))?;
            let cx = bbox.x + bbox.width / 2.0;
            let cy = bbox.y + bbox.height / 2.0;
            let input = self.inner.tab.input().clone();
            mouse::move_realistic(&input, &self.inner.tab, cx, cy, KeyModifiers::empty()).await
        })
        .await
    }

    /// Hover the cursor over this element's bbox center via a single
    /// teleport.
    ///
    /// Skips the Bezier interpolation [`Element::hover`] does — same
    /// actionability gate + bbox math, but no human-pointer modeling.
    /// Intended for paths where deterministic timing matters more than
    /// realism.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let el = tab.find().css("button").one().await?;
    /// el.hover_fast().await?;
    /// # Ok(()) }
    /// ```
    pub async fn hover_fast(&self) -> Result<()> {
        self.with_refresh(|| async move {
            self.scroll_point_into_view(None).await?;
            actionability::wait_actionable(
                self,
                ActionabilityCheck::HOVER,
                DEFAULT_ACTIONABILITY_TIMEOUT,
            )
            .await?;
            let bbox = self
                .bounding_box()
                .await?
                .ok_or_else(|| ZendriverError::Navigation("element has no bounding box".into()))?;
            let cx = bbox.x + bbox.width / 2.0;
            let cy = bbox.y + bbox.height / 2.0;
            let input = self.inner.tab.input().clone();
            mouse::move_raw(&input, &self.inner.tab, cx, cy, KeyModifiers::empty()).await
        })
        .await
    }

    /// Move keyboard focus to this element by calling `el.focus()`.
    ///
    /// Calls the native `focus()` in zendriver's isolated world, which page
    /// scripts don't see. A custom element (one whose name has a `-`) may
    /// implement focusing in page JavaScript, with its own `focus()` method,
    /// rather than with a shadow root that delegates focus; then the native
    /// call leaves it unfocused, and this calls the element's own `focus()`
    /// in the page's main world, where page scripts can see the call.
    ///
    /// Gated by an actionability check (visible + enabled) so disabled
    /// controls + hidden elements surface a [`ZendriverError::NotActionable`]
    /// error rather than silently no-op on the page side. Reused by
    /// [`Element::type_text`] / [`Element::press`] — they focus first so
    /// keystrokes reach this element.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let input = tab.find().css("input[name=email]").one().await?;
    /// input.focus().await?;
    /// # Ok(()) }
    /// ```
    pub async fn focus(&self) -> Result<()> {
        self.with_refresh(|| async move {
            self.scroll_into_view().await?;
            actionability::wait_actionable(
                self,
                ActionabilityCheck::TEXT_INPUT,
                DEFAULT_ACTIONABILITY_TIMEOUT,
            )
            .await?;
            let res = self.call_on_main(FOCUS_JS, json!([])).await?;
            if res.get("value") == Some(&json!(true)) {
                let _: serde_json::Value = self.evaluate_main("el.focus()").await?;
            }
            Ok(())
        })
        .await
    }

    /// Scroll this element into view, if it isn't already, with Chrome's
    /// own `DOM.scrollIntoViewIfNeeded`.
    ///
    /// In each scroll container (and the page), an element that is already
    /// fully in view isn't scrolled at all; one that is partly in view is
    /// usually scrolled just far enough to be in view; and any other is
    /// centered. (An element bigger than the viewport that covers it counts
    /// as in view.) So an element under a sticky header counts as in view
    /// and stays under it. The scroll is instant, so the post-scroll bbox is
    /// final by the time the next CDP call (e.g. `bounding_box`) runs.
    ///
    /// An element with no box (under `display: none`) or one that the page
    /// has removed isn't scrolled, and raises no error; an action's
    /// actionability gate, which follows its scroll, then reports it not
    /// visible. Click, tap, hover, [`Element::flash`] and
    /// [`Element::mouse_drag`] scroll the point they dispatch at instead of
    /// the whole element, so that the point is in view even when the
    /// element is bigger than the viewport.
    ///
    /// No actionability gate: this method IS the visibility prerequisite
    /// for the other actions; gating it on visibility would deadlock.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let footer = tab.find().css("footer").one().await?;
    /// footer.scroll_into_view().await?;
    /// # Ok(()) }
    /// ```
    pub async fn scroll_into_view(&self) -> Result<()> {
        self.scroll_rect_into_view(None).await
    }

    /// Send `DOM.scrollIntoViewIfNeeded` for this element, or for `rect` of
    /// it (`{ x, y, width, height }` in CSS pixels, relative to its border
    /// box's top-left corner). An element with no box, or one that the page
    /// has removed, is left alone, with no error (see
    /// [`Element::scroll_into_view`]).
    async fn scroll_rect_into_view(&self, rect: Option<Value>) -> Result<()> {
        self.with_refresh(|| async {
            let object_id = self.remote_object_id_cloned().await?;
            let mut params = json!({ "objectId": object_id });
            if let Some(rect) = &rect {
                params["rect"] = rect.clone();
            }
            let res = self
                .inner
                .tab
                .call("DOM.scrollIntoViewIfNeeded", params)
                .await;
            match res {
                Err(ZendriverError::Cdp { ref message, .. })
                    if message.contains("does not have a layout object")
                        || message.contains("Node is detached from document") =>
                {
                    Ok(())
                }
                other => other.map(drop),
            }
        })
        .await
    }

    /// Scroll the point of this element that a pointer action dispatches at
    /// into view, if it isn't already: `point`, an offset from the top-left
    /// corner of the element's [`Element::bounding_box`], or else the box's
    /// centre. Asks Chrome for a one-pixel rect there, so an element bigger
    /// than the viewport is scrolled until that point is in view.
    pub(crate) async fn scroll_point_into_view(&self, point: Option<(f64, f64)>) -> Result<()> {
        let Some(bbox) = self.bounding_box().await? else {
            return self.scroll_rect_into_view(None).await;
        };
        let (dx, dy) = point.unwrap_or((bbox.width / 2.0, bbox.height / 2.0));
        let rect = json!({ "x": dx, "y": dy, "width": 1, "height": 1 });
        self.scroll_rect_into_view(Some(rect)).await
    }

    /// Set the `value` of this `<input>`, `<textarea>` or `<select>`, and fire
    /// bubbled `input` and `change` events.
    ///
    /// On a `<select>`, `value` is the value of the option to choose. To
    /// choose by the label that a person sees, or several options, use
    /// [`Element::select_options`].
    ///
    /// Assigns through the element's *native* prototype value-setter rather
    /// than a direct `this.value =` so React's per-instance `_valueTracker`
    /// can't silently revert the change on the next render. Bypasses
    /// keydown/keyup (use [`Element::type_text`] for a real keystroke
    /// sequence) but the bubbled `input` + `change` events let React-style
    /// controlled inputs see the update through their onChange handlers.
    ///
    /// No actionability gate — `set_value` is the fast-path for tests +
    /// automation flows that don't care about visibility/enabledness. If
    /// you need the gate, focus the element first then call this.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::NotFillable`], and leaves the element as it
    /// was, when the element has no value to set, when no option of a
    /// `<select>` has this value, or when an `<input>` of this type doesn't
    /// take it (`"abc"` in a `type="number"`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let input = tab.find().css("input[name=q]").one().await?;
    /// input.set_value("rust async").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_value(&self, value: impl AsRef<str>) -> Result<()> {
        self.fill(&[value.as_ref()], false).await
    }

    /// Choose `options` in this `<select>`, and fire bubbled `input` and
    /// `change` events.
    ///
    /// Each string names one option, by its `value`, or, if no option has that
    /// value, by its label: the text that a person sees (runs of whitespace
    /// count as one space). The first such option in the document is chosen.
    ///
    /// A `<select multiple>` takes any number of options, and none of its
    /// other options stay selected, so an empty slice deselects all. Any other
    /// `<select>` takes exactly one.
    ///
    /// The element doesn't need to be visible, because pages hide the
    /// `<select>` behind a styled control of their own.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::NotFillable`], and leaves the selection as it
    /// was, when a string names none of the options, when the `<select>` or
    /// the option is disabled, when the number of options is wrong, or when
    /// the element isn't a `<select>`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let country = tab.find().css("select[name=country]").one().await?;
    /// country.select_options(&["Japan"]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn select_options<S: AsRef<str>>(&self, options: &[S]) -> Result<()> {
        let options: Vec<&str> = options.iter().map(AsRef::as_ref).collect();
        self.fill(&options, true).await
    }

    /// Clear this element's `value` by setting it to the empty string + firing
    /// bubbled `input` and `change` events.
    ///
    /// The same as [`Element::set_value`] with an empty string: React
    /// controlled inputs don't revert the clear on the next render, and an
    /// element without a value, or a `<select>` without an empty option, is
    /// an error. For a contenteditable, and for inputs that ignore a
    /// programmatic value-set entirely (custom keystroke handling), use
    /// [`Element::clear_by_deleting`].
    ///
    /// No actionability gate — same rationale as [`Element::set_value`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let input = tab.find().css("input").one().await?;
    /// input.clear().await?;
    /// # Ok(()) }
    /// ```
    pub async fn clear(&self) -> Result<()> {
        self.set_value("").await
    }

    /// Run [`FILL_JS`] on this element with `wanted` and `as_options`, and
    /// turn the reason that it gives into an error.
    async fn fill(&self, wanted: &[&str], as_options: bool) -> Result<()> {
        self.with_refresh(|| async move {
            let args = json!([{ "value": wanted }, { "value": as_options }]);
            let refusal = self.call_on_main(FILL_JS, args).await?;
            not_fillable(&refusal)
        })
        .await
    }

    /// Replace this element's text content with `value`.
    ///
    /// Sets `this.textContent = value` from zendriver's isolated world (the
    /// DOM it changes is the page's). Ports nodriver's
    /// `Element.set_text` (element.py:771), which writes the first text-child
    /// node's value via `DOM.setNodeValue`; assigning `textContent` is the
    /// simpler equivalent with the same observable result — the element's
    /// rendered text is replaced (and any child element nodes are dropped,
    /// matching `textContent` assignment semantics).
    ///
    /// Unlike [`Element::set_value`] this targets the element's *text*, not a
    /// form control's `value`, and fires no `input` / `change` events (a
    /// `textContent` write isn't a user edit). For `<input>` / `<textarea>`
    /// value edits use [`Element::set_value`] / [`Element::type_text`].
    ///
    /// No actionability gate — same fast-path rationale as
    /// [`Element::set_value`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let heading = tab.find().css("h1").one().await?;
    /// heading.set_text("New title").await?;
    /// # Ok(()) }
    /// ```
    pub async fn set_text(&self, value: impl AsRef<str>) -> Result<()> {
        let value = value.as_ref().to_string();
        self.with_refresh(|| {
            let value = value.clone();
            async move {
                // Leading `el` absorbs the element handle `call_on_main`
                // prepends, so `v` binds to the caller's text; the body reads
                // the element off `this`, which `Runtime.callFunctionOn` binds
                // to it.
                let _ = self
                    .call_on_main(
                        "function(el, v){ this.textContent = v; }",
                        json!([{ "value": value }]),
                    )
                    .await?;
                Ok(())
            }
        })
        .await
    }

    /// Clear this element by keystroke: focus, select-all, then press
    /// Backspace until the field empties.
    ///
    /// A real-keystroke fallback for inputs that ignore a programmatic
    /// value-set (e.g. fields with custom `onKeyDown` handling that
    /// [`Element::clear`] can't drive). Sequence:
    ///
    /// 1. [`Element::focus`] the element, and check that it takes text (see
    ///    [`Element::type_text`]).
    /// 2. Select-all chord — `Cmd+A` on macOS, `Ctrl+A` elsewhere — so the
    ///    whole value is selected before deletion.
    /// 3. Read the length of the focused field's `value` to size a Backspace
    ///    budget: that many presses plus a small slack
    ///    ([`CLEAR_BY_DELETING_SLACK`]), bounded by [`CLEAR_BY_DELETING_MAX`].
    /// 4. Press [`SpecialKey::Backspace`] up to that budget, re-reading
    ///    that length every [`PROBE_EVERY_N_BACKSPACES`] strokes and
    ///    returning as soon as the field reports empty. The budget is a
    ///    ceiling, not a keystroke count: a field the select-all chord
    ///    already cleared costs 16 strokes and a probe, not `len + slack`.
    ///
    /// The length is read in zendriver's isolated world, from the focused
    /// element, looking into open shadow roots (so a custom element's inner
    /// `<input>` counts), and otherwise from this element's own `value`.
    /// A field whose text it can't read that way, such as one in a closed
    /// shadow root, reads as empty: then this presses only the slack, which
    /// leaves the field partly filled if the select-all chord didn't take.
    ///
    /// Deletes backward (Backspace) only — never forward-Delete — because
    /// `VK_DELETE` at caret position 0 is treated as a backward delete on some
    /// VM environments, which would no-op and spin forever.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let input = tab.find().css("input.react-controlled").one().await?;
    /// input.clear_by_deleting().await?;
    /// # Ok(()) }
    /// ```
    pub async fn clear_by_deleting(&self) -> Result<()> {
        self.with_refresh(|| async move {
            self.focus_for_typing().await?;
            // Select-all so the field's whole value is highlighted; Backspace
            // then clears the selection in one stroke before falling back to
            // per-character deletion for any stragglers.
            let select_all = if cfg!(target_os = "macos") {
                KeyModifiers::META
            } else {
                KeyModifiers::CTRL
            };
            self.press_with(Key::Char('a'), select_all).await?;

            let len = self.value_len().await?;
            let presses = len
                .saturating_add(CLEAR_BY_DELETING_SLACK)
                .min(CLEAR_BY_DELETING_MAX);
            // Re-probe the value periodically and stop as soon as it is empty
            // instead of always spending the full `len + slack` budget. Every
            // `press` is a CDP round-trip (and re-runs the focus gate), so on a
            // field the select-all chord already cleared this caps thousands of
            // round-trips at `PROBE_EVERY_N_BACKSPACES` strokes plus one probe,
            // matching what the rustdoc's step 4 promises. The cadence keeps the
            // probe overhead proportional rather than doubling the round-trips
            // on short fields.
            for i in 0..presses {
                // Deliberately never probes within the first
                // `PROBE_EVERY_N_BACKSPACES` strokes: `CLEAR_BY_DELETING_SLACK`
                // exists precisely because `value.length` under-reports on
                // off-by-one and IME-composition tails, so exiting early on a
                // near-empty field would trust the number the slack is there to
                // distrust. Long fields are where the budget actually hurts, and
                // by stroke 16 a reported-empty field really is empty.
                if i > 0 && i % PROBE_EVERY_N_BACKSPACES == 0 && self.value_len().await? == 0 {
                    return Ok(());
                }
                self.press(Key::Special(SpecialKey::Backspace)).await?;
            }
            Ok(())
        })
        .await
    }

    /// Length of the value that Backspace deletes from (see
    /// [`VALUE_LEN_JS`]).
    ///
    /// Used by [`Element::clear_by_deleting`] to size its Backspace budget and
    /// then to detect early that the field is already empty.
    async fn value_len(&self) -> Result<usize> {
        let res = self.call_on_main(VALUE_LEN_JS, json!([])).await?;
        Ok(res
            .get("value")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0))
    }

    /// Attach files to this `<input type="file">` element via
    /// `DOM.setFileInputFiles`.
    ///
    /// Bypasses the OS file picker entirely — CDP wires the paths straight
    /// into the input's `FileList`, and the page sees a normal `change`
    /// event from the input.
    ///
    /// Scope is direct `<input type="file">` only — the element this is
    /// called on must be the input itself. For a button/label that opens
    /// the picker indirectly (e.g. a JS handler that calls
    /// `hiddenInput.click()`, or any custom upload widget), use
    /// [`Tab::expect_file_chooser`](crate::Tab::expect_file_chooser)
    /// (feature `expect`) instead — it intercepts `Page.fileChooserOpened`
    /// so it works regardless of what triggered the picker. Paths are
    /// passed as their lossy `to_string_lossy()` representation, matching
    /// CDP's UTF-8 string contract.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let file_input = tab.find().css("input[type=file]").one().await?;
    /// file_input.upload_files(&["/tmp/photo.jpg"]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn upload_files<P: AsRef<Path>>(&self, paths: &[P]) -> Result<()> {
        let files: Vec<String> = paths
            .iter()
            .map(|p| p.as_ref().to_string_lossy().into_owned())
            .collect();
        self.with_refresh(|| {
            let files = files.clone();
            async move {
                let backend_node_id = self.backend_node_id_cloned().await?;
                let _ = self
                    .inner
                    .tab
                    .call(
                        "DOM.setFileInputFiles",
                        json!({
                            "files": files,
                            "backendNodeId": backend_node_id,
                        }),
                    )
                    .await?;
                Ok(())
            }
        })
        .await
    }

    /// Flash a transient colored dot at this element's bbox center.
    ///
    /// Scrolls the element into view, computes its bbox center, then injects
    /// a small absolutely-positioned `<div>` there that removes itself after
    /// `duration`. A debugging aid for eyeballing where pointer actions land
    /// against a headful Chrome — no input state changes, not for production.
    ///
    /// Ports nodriver's `Element.flash` (element.py:913): nodriver resolves
    /// the node, takes its position, and calls `Tab.flash_point(*center)`
    /// (its richer self-animating overlay is commented out and its `duration`
    /// argument unused). This mirrors the same dot-at-center behavior but
    /// honors `duration` for the self-removal timer rather than hardcoding it,
    /// matching the sibling [`crate::Tab::flash_point`] dispatch shape.
    ///
    /// No-ops gracefully (returns `Ok`) when the element has no box (e.g.
    /// `display: none`), since there is nothing to point at.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # use std::time::Duration;
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let btn = tab.find().css("button").one().await?;
    /// btn.flash(Duration::from_millis(500)).await?;
    /// # Ok(()) }
    /// ```
    pub async fn flash(&self, duration: Duration) -> Result<()> {
        let ms = duration.as_millis();
        self.with_refresh(|| async move {
            self.scroll_point_into_view(None).await?;
            let bbox = match self.bounding_box().await? {
                Some(b) => b,
                // No box to point at — nothing to flash.
                None => return Ok(()),
            };
            let cx = bbox.x + bbox.width / 2.0;
            let cy = bbox.y + bbox.height / 2.0;
            // Inject the dot from the isolated world with the element bound (house
            // pattern); the args carry the viewport-center coords + lifetime.
            // Leading `el` absorbs the element handle `call_on_main` prepends,
            // so `cx`/`cy`/`ms` line up with the args passed below.
            // The dot is `position:fixed` so the coords are viewport-relative,
            // matching `bounding_box`'s frame and `Tab::flash_point`.
            let js = "function(el, cx, cy, ms){ \
                    const d = document.createElement('div'); \
                    d.style.cssText = 'position:fixed;left:'+cx+'px;top:'+cy+'px;\
width:10px;height:10px;margin:-5px 0 0 -5px;border-radius:50%;background:red;\
z-index:2147483647;pointer-events:none;opacity:0.85;'; \
                    document.body.appendChild(d); \
                    setTimeout(() => d.remove(), ms); \
                }";
            let _ = self
                .call_on_main(
                    js,
                    json!([{ "value": cx }, { "value": cy }, { "value": ms }]),
                )
                .await?;
            Ok(())
        })
        .await
    }

    /// Highlight this element DevTools-inspector style.
    ///
    /// Enables the Overlay domain, then dispatches `Overlay.highlightNode`
    /// with this element's backend node id and a default
    /// [`HighlightConfig`](https://chromedevtools.github.io/devtools-protocol/tot/Overlay/#type-HighlightConfig)
    /// (content/padding/border/margin boxes + info tooltip), painting the
    /// familiar colored box-model overlay over the element.
    ///
    /// Ports nodriver's `Element.highlight_overlay` (element.py:1001).
    /// nodriver toggles the highlight on repeat calls via an internal
    /// `_is_highlighted` flag; this is the show-only half — the overlay
    /// persists until a navigation, an `Overlay.hideHighlight`, or another
    /// highlight replaces it. A debug-visualization helper, not a production
    /// path.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let el = tab.find().css(".target").one().await?;
    /// el.highlight_overlay().await?;
    /// # Ok(()) }
    /// ```
    pub async fn highlight_overlay(&self) -> Result<()> {
        self.with_refresh(|| async move {
            let backend_node_id = self.backend_node_id_cloned().await?;
            // Overlay.highlightNode is a no-op unless the Overlay domain is
            // enabled; enable it first (idempotent).
            let _ = self.inner.tab.call("Overlay.enable", json!({})).await?;
            let _ = self
                .inner
                .tab
                .call(
                    "Overlay.highlightNode",
                    json!({
                        "backendNodeId": backend_node_id,
                        "highlightConfig": {
                            "showInfo": true,
                            "showExtensionLines": true,
                            "showStyles": true,
                            "contentColor": { "r": 111, "g": 168, "b": 220, "a": 0.66 },
                            "paddingColor": { "r": 147, "g": 196, "b": 125, "a": 0.55 },
                            "borderColor":  { "r": 255, "g": 229, "b": 153, "a": 0.66 },
                            "marginColor":  { "r": 246, "g": 178, "b": 107, "a": 0.66 },
                        },
                    }),
                )
                .await?;
            Ok(())
        })
        .await
    }

    /// Drag this element's bbox center to the viewport point `to`, holding
    /// the left button, over `steps` interpolated hops.
    ///
    /// Scrolls the element into view, computes its bbox center, then drives
    /// the drag via [`crate::Tab::mouse_drag`] (press at the center → linearly
    /// interpolated `mouseMoved` frames → release at `to`). A larger `steps`
    /// makes the drag look smoother / more human (nodriver suggests 50–100 for
    /// "very smooth"); `0` or `1` collapses to a single hop straight to `to`.
    ///
    /// Ports nodriver's `Element.mouse_drag` (element.py:596): nodriver takes
    /// the element's center, resolves the destination (another element's
    /// center or a coordinate, optionally relative), and forwards to
    /// `Tab.mouse_drag`. This is the coordinate-destination form; the source
    /// is always this element's center.
    ///
    /// # Errors
    ///
    /// Returns [`ZendriverError::Navigation`] when the element has no bounding
    /// box (nothing to drag from); propagates transport / CDP errors from the
    /// underlying dispatches.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// // Drag a slider handle to (320, 300) over 40 smooth steps.
    /// let handle = tab.find().css(".slider-handle").one().await?;
    /// handle.mouse_drag((320.0, 300.0), 40).await?;
    /// # Ok(()) }
    /// ```
    pub async fn mouse_drag(&self, to: (f64, f64), steps: usize) -> Result<()> {
        self.with_refresh(|| async move {
            self.scroll_point_into_view(None).await?;
            let bbox = self
                .bounding_box()
                .await?
                .ok_or_else(|| ZendriverError::Navigation("element has no bounding box".into()))?;
            let cx = bbox.x + bbox.width / 2.0;
            let cy = bbox.y + bbox.height / 2.0;
            // Reuse the Tab's drag primitive (don't duplicate the
            // press/move/release dispatch sequence).
            self.inner.tab.mouse_drag((cx, cy), to, steps).await
        })
        .await
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tab::Tab;
    use crate::test_support::{
        expect, js_params, serve_call, serve_focus, serve_focus_for_typing, serve_gate_probes,
        serve_scroll_point_into_view,
    };
    use zendriver_transport::SessionHandle;
    use zendriver_transport::testing::MockConnection;

    /// Chrome's two answers for an element it can't scroll to, one with no
    /// box and one that the page removed, leave `scroll_into_view` with no
    /// error, so that the action's gate decides.
    #[tokio::test]
    async fn scroll_into_view_leaves_an_element_without_a_box_alone() {
        for message in [
            "Node does not have a layout object",
            "Node is detached from document",
        ] {
            let (mut mock, conn) = MockConnection::pair();
            let tab = Tab::new_for_test(SessionHandle::new(conn.clone(), "S1"));
            let el = Element::from_jsret(tab, 99, "R1".to_string());
            let fut = tokio::spawn(async move { el.scroll_into_view().await });
            let id = expect(&mut mock, "DOM.scrollIntoViewIfNeeded").await;
            mock.reply_err(id, -32000, message).await;
            fut.await
                .unwrap()
                .unwrap_or_else(|e| panic!("{message}: {e}"));
            conn.shutdown();
        }
    }

    #[tokio::test]
    async fn hover_dispatches_input_dispatchmouseevent_with_type_mousemoved() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        // `Tab::new_for_test` seeds an `InputController` from the native
        // profile (fast: 10 px/ms ⇒ 0.5 ms segment delay; zero jitter ⇒
        // stable Bezier output) with deterministic seed 42 — pinning the
        // RNG path in case a future profile tweak adds entropy.
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab.clone(), 99, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.hover().await }
        });

        // Step 1: scroll_into_view.
        serve_scroll_point_into_view(&mut mock).await;

        // Step 2: actionability gate — visible → stable → receives_pointer
        // (gate order is visible → enabled → stable → receives_pointer, and
        // hover doesn't require enabled).
        serve_gate_probes(&mut mock, ActionabilityCheck::HOVER).await;

        // Step 3: bounding_box → DOM.getBoxModel.
        let id = expect(&mut mock, "DOM.getBoxModel").await;
        mock.reply(
            id,
            json!({
                "model": {
                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "border":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "margin":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "width":  100,
                    "height": 50
                }
            }),
        )
        .await;

        // Step 4: mouse move — Bezier path emits N=9..=61
        // `Input.dispatchMouseEvent { type: mouseMoved }` calls. Drain
        // each one, asserting type=mouseMoved along the way; stop once
        // the future completes (no more dispatches arrive within the
        // window).
        let mut saw_mouse_moved = false;
        loop {
            let next = tokio::time::timeout(
                Duration::from_millis(500),
                mock.expect_cmd("Input.dispatchMouseEvent"),
            )
            .await;
            match next {
                Ok(id) => {
                    let sent = mock.last_sent();
                    let kind = sent["params"]["type"].as_str().unwrap_or("");
                    assert_eq!(
                        kind, "mouseMoved",
                        "hover should only emit mouseMoved events"
                    );
                    saw_mouse_moved = true;
                    mock.reply(id, json!({})).await;
                }
                Err(_) => break,
            }
        }

        let res = fut.await.unwrap();
        res.unwrap();
        assert!(
            saw_mouse_moved,
            "expected at least one Input.dispatchMouseEvent with type=mouseMoved"
        );
        conn.shutdown();
    }

    #[tokio::test]
    async fn click_dispatches_mousemoved_then_mousepressed_then_mousereleased() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        // `Tab::new_for_test` seeds the native input profile (fast, zero
        // jitter) with deterministic seed 42. Bezier path still emits N
        // mouseMoved frames, then exactly one mousePressed + one
        // mouseReleased — the per-tab `InputController` lives on `TabInner`
        // since P4 T0 (no `Browser::input()` dance any more).
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab.clone(), 99, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.click().await }
        });

        // Step 1: scroll_into_view.
        let rect = serve_scroll_point_into_view(&mut mock).await;
        assert_eq!(
            (rect["x"].as_f64(), rect["y"].as_f64()),
            (Some(50.0), Some(25.0))
        );

        // Step 2: actionability gate (FULL = visible → enabled → stable →
        // receives_pointer); reply true to each.
        serve_gate_probes(&mut mock, ActionabilityCheck::FULL).await;

        // Step 3: bounding_box → DOM.getBoxModel.
        let id = expect(&mut mock, "DOM.getBoxModel").await;
        mock.reply(
            id,
            json!({
                "model": {
                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "border":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "margin":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "width":  100,
                    "height": 50
                }
            }),
        )
        .await;

        // Step 4: dispatch sequence. Bezier emits N mouseMoved frames, then
        // exactly one mousePressed + one mouseReleased. Walk all
        // `Input.dispatchMouseEvent` calls and assert ordering: every
        // mouseMoved precedes mousePressed, which precedes mouseReleased.
        let mut saw_pressed = false;
        let mut saw_released = false;
        let mut last_kind = String::new();
        loop {
            let next = tokio::time::timeout(
                Duration::from_millis(500),
                mock.expect_cmd("Input.dispatchMouseEvent"),
            )
            .await;
            match next {
                Ok(id) => {
                    let sent = mock.last_sent();
                    let kind = sent["params"]["type"].as_str().unwrap_or("").to_string();
                    match kind.as_str() {
                        "mouseMoved" => {
                            assert!(
                                !saw_pressed && !saw_released,
                                "mouseMoved arrived after mousePressed/Released"
                            );
                        }
                        "mousePressed" => {
                            assert!(!saw_pressed, "duplicate mousePressed");
                            assert!(!saw_released, "mousePressed after mouseReleased");
                            saw_pressed = true;
                        }
                        "mouseReleased" => {
                            assert!(saw_pressed, "mouseReleased before mousePressed");
                            assert!(!saw_released, "duplicate mouseReleased");
                            saw_released = true;
                        }
                        other => panic!("unexpected dispatch type: {other}"),
                    }
                    last_kind = kind;
                    mock.reply(id, json!({})).await;
                }
                Err(_) => break,
            }
        }

        let res = fut.await.unwrap();
        res.unwrap();
        assert!(saw_pressed, "expected a mousePressed dispatch");
        assert!(saw_released, "expected a mouseReleased dispatch");
        assert_eq!(
            last_kind, "mouseReleased",
            "final dispatch should be mouseReleased"
        );
        conn.shutdown();
    }

    #[tokio::test]
    async fn tap_dispatches_touchstart_at_bbox_center_then_touchend_empty() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab.clone(), 99, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.tap().await }
        });

        // Step 1: scroll_into_view.
        serve_scroll_point_into_view(&mut mock).await;

        // Step 2: actionability gate (FULL = visible → enabled → stable →
        // receives_pointer), matching `click`'s gate.
        serve_gate_probes(&mut mock, ActionabilityCheck::FULL).await;

        // Step 3: bounding_box → DOM.getBoxModel. Box top-left (10,20),
        // 100x50 ⇒ center (60, 45).
        let id = expect(&mut mock, "DOM.getBoxModel").await;
        mock.reply(
            id,
            json!({
                "model": {
                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "border":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "margin":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "width":  100,
                    "height": 50
                }
            }),
        )
        .await;

        // Step 4: touchStart at the bbox center, then touchEnd empty.
        let id = expect(&mut mock, "Input.dispatchTouchEvent").await;
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["type"], "touchStart");
        let points = sent["params"]["touchPoints"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["x"], 60.0);
        assert_eq!(points[0]["y"], 45.0);
        mock.reply(id, json!({})).await;

        let id = expect(&mut mock, "Input.dispatchTouchEvent").await;
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["type"], "touchEnd");
        assert_eq!(sent["params"]["touchPoints"].as_array().unwrap().len(), 0);
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    /// `set_value`, `clear` and `select_options` pass what they want after the
    /// element, where [`FILL_JS`] reads it, and report the reason that it
    /// returns.
    #[tokio::test]
    async fn filling_passes_its_wishes_and_reports_a_refusal() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab, 7, "R1".to_string());
        assert_eq!(js_params(FILL_JS), ["el", "wanted", "asOptions"]);

        let fut = tokio::spawn({
            let e = el.clone();
            async move {
                e.set_value("hello").await?;
                e.clear().await?;
                e.select_options(&["a", "b"]).await
            }
        });

        let ok = json!({ "type": "object", "value": null });
        let refusal = json!({ "type": "string", "value": "it is a teapot" });
        for (wanted, as_options, reply) in [
            (json!(["hello"]), false, ok.clone()),
            (json!([""]), false, ok),
            (json!(["a", "b"]), true, refusal),
        ] {
            let params = serve_call(&mut mock, reply).await;
            assert_eq!(params["functionDeclaration"], FILL_JS);
            assert_eq!(
                params["arguments"],
                json!([{ "objectId": "R1" }, { "value": wanted }, { "value": as_options }])
            );
        }

        match fut.await.unwrap() {
            Err(ZendriverError::NotFillable(reason)) => assert_eq!(reason, "it is a teapot"),
            other => panic!("expected NotFillable, got {other:?}"),
        }
        conn.shutdown();
    }

    #[tokio::test]
    async fn set_text_assigns_textcontent_with_value() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab, 7, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.set_text("New title").await }
        });

        let id = expect(&mut mock, "Runtime.callFunctionOn").await;
        let sent = mock.last_sent();
        let decl = sent["params"]["functionDeclaration"].as_str().unwrap();
        // Faithful-simpler port of nodriver's DOM.setNodeValue: assign
        // textContent so the element's rendered text is replaced.
        assert!(decl.contains("textContent"));
        // call_on_main prepends the element {objectId:...}; the user-supplied
        // value lands at arguments[1].
        let args = sent["params"]["arguments"].as_array().unwrap();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0]["objectId"], "R1");
        assert_eq!(args[1]["value"], "New title");
        // The body must READ it at arguments[1] too. Without the leading `el`
        // the assigned parameter binds to the element handle and the element's
        // text becomes "[object HTMLDivElement]" instead of the caller's text.
        assert_eq!(
            js_params(decl),
            vec!["el", "v"],
            "assigned parameter must bind to the caller's text, not the element"
        );
        mock.reply(id, json!({ "result": { "type": "undefined" } }))
            .await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    #[tokio::test]
    async fn clear_by_deleting_focuses_then_selects_then_backspaces() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab, 7, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.clear_by_deleting().await }
        });

        // Step 1: the focus, and the check that the element takes text.
        serve_focus_for_typing(&mut mock).await;

        // Step 2: select-all chord via press_with(Key::Char('a'), Ctrl|Meta).
        // press_with focuses first, then emits the chord, with the modifier as
        // real key events of its own, so in four dispatches: modifier keyDown →
        // 'a' keyDown → 'a' keyUp → modifier keyUp. Ctrl on Windows/Linux, Meta
        // on macOS.
        serve_focus(&mut mock).await;
        let ctrl = i64::from(KeyModifiers::CTRL.cdp_bits());
        let meta = i64::from(KeyModifiers::META.cdp_bits());
        // 1: modifier keyDown (Meta or Control).
        let id = expect(&mut mock, "Input.dispatchKeyEvent").await;
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["type"], "keyDown");
        let mod_key = sent["params"]["key"].as_str().unwrap();
        assert!(
            mod_key == "Meta" || mod_key == "Control",
            "select-all chord must wrap with a Meta/Control keyDown, got {mod_key}"
        );
        mock.reply(id, json!({})).await;
        // 2: 'a' keyDown with the modifier bit set.
        let id = expect(&mut mock, "Input.dispatchKeyEvent").await;
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["type"], "keyDown");
        assert_eq!(sent["params"]["key"], "a");
        let mods = sent["params"]["modifiers"].as_i64().unwrap();
        assert!(
            mods == ctrl || mods == meta,
            "select-all 'a' must hold Ctrl or Meta, got {mods}"
        );
        mock.reply(id, json!({})).await;
        // 3: 'a' keyUp.
        let id = expect(&mut mock, "Input.dispatchKeyEvent").await;
        assert_eq!(mock.last_sent()["params"]["type"], "keyUp");
        mock.reply(id, json!({})).await;
        // 4: modifier keyUp.
        let id = expect(&mut mock, "Input.dispatchKeyEvent").await;
        assert_eq!(mock.last_sent()["params"]["type"], "keyUp");
        mock.reply(id, json!({})).await;

        // Step 3: read current value length via call_on_main. Reply length 0
        // so only the fixed slack-count of Backspaces follows — keeps the
        // remaining frame sequence deterministic regardless of the value the
        // page reports.
        let id = expect(&mut mock, "Runtime.callFunctionOn").await;
        let sent = mock.last_sent();
        assert!(
            sent["params"]["functionDeclaration"]
                .as_str()
                .unwrap()
                .contains(".value")
        );
        mock.reply(id, json!({ "result": { "value": 0, "type": "number" } }))
            .await;

        // Step 4: with reported length 0 the impl still presses Backspace a
        // small fixed slack number of times so a near-empty field still gets
        // a couple of deletes. Each press(Backspace) re-focuses, then
        // dispatches rawKeyDown + keyUp for the Backspace virtual key. The
        // whole sequence is deterministic; drive every frame explicitly.
        let mut saw_backspace = false;
        for _ in 0..CLEAR_BY_DELETING_SLACK {
            serve_focus(&mut mock).await;
            // rawKeyDown for Backspace (never forward Delete).
            let id = expect(&mut mock, "Input.dispatchKeyEvent").await;
            let sent = mock.last_sent();
            assert_eq!(sent["params"]["type"], "rawKeyDown");
            assert_eq!(sent["params"]["key"], "Backspace");
            assert_ne!(sent["params"]["key"], "Delete", "must never forward-Delete");
            saw_backspace = true;
            mock.reply(id, json!({})).await;
            // keyUp.
            let id = expect(&mut mock, "Input.dispatchKeyEvent").await;
            assert_eq!(mock.last_sent()["params"]["type"], "keyUp");
            mock.reply(id, json!({})).await;
        }

        let res = fut.await.unwrap();
        res.unwrap();
        assert!(saw_backspace, "expected at least one Backspace keyDown");
        conn.shutdown();
    }

    #[tokio::test]
    async fn upload_files_dispatches_dom_set_file_input_files_with_paths() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab, 42, "R1".to_string());

        let paths: &[&std::path::Path] = &[
            std::path::Path::new("/tmp/a.txt"),
            std::path::Path::new("/tmp/b.pdf"),
        ];

        let fut = tokio::spawn({
            let e = el.clone();
            let paths: Vec<std::path::PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
            async move { e.upload_files(&paths).await }
        });

        let id = expect(&mut mock, "DOM.setFileInputFiles").await;
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["backendNodeId"], 42);
        let files = sent["params"]["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], "/tmp/a.txt");
        assert_eq!(files[1], "/tmp/b.pdf");
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    #[tokio::test]
    async fn flash_injects_self_removing_overlay_at_bbox_center() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab, 42, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.flash(Duration::from_millis(500)).await }
        });

        // Step 1: scroll_into_view.
        serve_scroll_point_into_view(&mut mock).await;

        // Step 2: bounding_box → DOM.getBoxModel. Box top-left (10,20), 100x50
        // ⇒ center (60, 45).
        let id = expect(&mut mock, "DOM.getBoxModel").await;
        mock.reply(
            id,
            json!({
                "model": {
                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "border":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "margin":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "width":  100,
                    "height": 50
                }
            }),
        )
        .await;

        // Step 3: overlay injected via Runtime.callFunctionOn carrying the
        // dot-building JS (createElement + setTimeout/remove), with the
        // viewport-center coords + duration passed as arguments.
        let id = expect(&mut mock, "Runtime.callFunctionOn").await;
        let sent = mock.last_sent();
        let decl = sent["params"]["functionDeclaration"].as_str().unwrap();
        assert!(decl.contains("createElement"), "should build a dot element");
        assert!(
            decl.contains("setTimeout") && decl.contains("remove"),
            "should self-remove"
        );
        let args = sent["params"]["arguments"].as_array().unwrap();
        // call_on_main prepends the element {objectId}; then cx, cy, ms.
        assert_eq!(args.len(), 4);
        assert_eq!(args[0]["objectId"], "R1");
        assert_eq!(args[1]["value"], 60.0); // center x
        assert_eq!(args[2]["value"], 45.0); // center y
        assert_eq!(args[3]["value"], 500); // duration ms
        // Each coordinate must be read at the index it was sent. Without the
        // leading `el` every parameter shifts by one: the dot is positioned
        // at the stringified element, and `ms` reads undefined.
        assert_eq!(
            js_params(decl),
            vec!["el", "cx", "cy", "ms"],
            "coords/duration must bind to the parameters the body reads"
        );
        mock.reply(id, json!({ "result": { "type": "undefined" } }))
            .await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    #[tokio::test]
    async fn highlight_overlay_enables_then_highlights_backend_node() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab, 42, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.highlight_overlay().await }
        });

        // Step 1: Overlay.enable (highlightNode is a no-op without it).
        let id = expect(&mut mock, "Overlay.enable").await;
        mock.reply(id, json!({})).await;

        // Step 2: Overlay.highlightNode { backendNodeId, highlightConfig }.
        let id = expect(&mut mock, "Overlay.highlightNode").await;
        let sent = mock.last_sent();
        assert_eq!(sent["params"]["backendNodeId"], 42);
        assert!(
            sent["params"]["highlightConfig"].is_object(),
            "should carry a HighlightConfig"
        );
        mock.reply(id, json!({})).await;

        fut.await.unwrap().unwrap();
        conn.shutdown();
    }

    #[tokio::test]
    async fn mouse_drag_resolves_bbox_then_drives_drag_from_center() {
        let (mut mock, conn) = MockConnection::pair();
        let sess = SessionHandle::new(conn.clone(), "S1");
        let tab = Tab::new_for_test(sess);
        let el = Element::from_jsret(tab, 42, "R1".to_string());

        let fut = tokio::spawn({
            let e = el.clone();
            async move { e.mouse_drag((300.0, 200.0), 4).await }
        });

        // Step 1: scroll_into_view.
        serve_scroll_point_into_view(&mut mock).await;

        // Step 2: bounding_box → DOM.getBoxModel. Box top-left (10,20), 100x50
        // ⇒ center (60, 45) = the drag source.
        let id = expect(&mut mock, "DOM.getBoxModel").await;
        mock.reply(
            id,
            json!({
                "model": {
                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "border":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "margin":  [10.0, 20.0, 110.0, 20.0, 110.0, 70.0, 10.0, 70.0],
                    "width":  100,
                    "height": 50
                }
            }),
        )
        .await;

        // Step 3: Tab::mouse_drag dispatch sequence — mousePressed(left) at the
        // center (60,45), ≥1 mouseMoved, then mouseReleased(left) at the
        // destination (300,200). Drain all and assert ordering + endpoints.
        let mut kinds: Vec<String> = Vec::new();
        loop {
            let next = tokio::time::timeout(
                Duration::from_millis(500),
                mock.expect_cmd("Input.dispatchMouseEvent"),
            )
            .await;
            match next {
                Ok(id) => {
                    let sent = mock.last_sent();
                    let kind = sent["params"]["type"].as_str().unwrap_or("").to_string();
                    if kind == "mousePressed" {
                        assert_eq!(sent["params"]["button"], "left");
                        assert_eq!(sent["params"]["x"], 60.0, "press at bbox center x");
                        assert_eq!(sent["params"]["y"], 45.0, "press at bbox center y");
                    }
                    if kind == "mouseReleased" {
                        assert_eq!(sent["params"]["button"], "left");
                        assert_eq!(sent["params"]["x"], 300.0, "release at destination x");
                        assert_eq!(sent["params"]["y"], 200.0, "release at destination y");
                    }
                    kinds.push(kind);
                    mock.reply(id, json!({})).await;
                }
                Err(_) => break,
            }
        }

        fut.await.unwrap().unwrap();
        assert_eq!(kinds.first().map(String::as_str), Some("mousePressed"));
        assert_eq!(kinds.last().map(String::as_str), Some("mouseReleased"));
        assert!(
            kinds.iter().any(|k| k == "mouseMoved"),
            "expected at least one mouseMoved between press and release"
        );
        conn.shutdown();
    }
}
