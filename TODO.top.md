# TODO.top: what an agent that uses the MCP server needs first

This file ranks the work on `zendriver-mcp` as a model meets it, from driving the server over stdio the way an agent does on 2026-12-20. It doesn't rank that work against the security and shutdown items of P0 in [TODO.md](TODO.md): the two lists can be worked on side by side.

**How it was measured:** `zendriver-mcp` built from `7bbb892146d3` with the default features, Chrome 159.0.8154.112, headless, profile `auto`, every tool argument at its default unless an item says otherwise. The client and the scenarios are in `../zd-agent-eval/`, beside the repository's main checkout and outside git (so a `git clone --shared` lacks them): `mcp.py` is a small stdio client, `list.py` measures `tools/list`, `s1.py`–`s6.py` are the scenarios, the `cdp-*.mjs` scripts check single facts about Chrome over raw CDP (run them with `node`), and `www/` is the local page, served with `python3 -m http.server 8765` in that directory and opened as `http://127.0.0.1:8765/index.html`. Sizes are the length of the JSON text of a reply, in thousands of characters.

**Rules:**
- As in TODO.md, every fix lands with a test that fails before the fix, against real Chrome where the behaviour depends on Chrome.
- An item that shares work with TODO.md names the item there. The fix deletes from TODO.md what it closed (a whole item, or only the part that it closed), and replaces the item's body here with `Done in <commit>`, so that the numbers that other items refer to stay.
- Before proposing a new public API or a new tool, survey how the other projects name and implement it, and show the comparison with the question (see `ai-notes/What the user wants.md`). A name in this file is a placeholder until then, unless an entry marked **Decided** gives it.
- An item marked **Decision** needs the user's answer before its code.

**The order** is: 1 and 2 (done), the deletions of 5c, 5e, 3, 4a–4d, 4f, 5a together with 5b and the merges of 5c, 4e, the server flags of 5c, 5d, 6. The items keep their old numbers, because other items refer to them. The next section says which items depend on which.

## Working on this from several sessions

- **Claim an item before starting it:** append `(taken YYYY-MM-DD by SESSION)` to its title, where SESSION is the first 8 characters of your session file's name, and commit that one line by itself. Remove the claim if you stop without finishing.
- **Order within the MCP crate:**
  - The `target` field of 5a and the refs of 5b are one design. They and the merges of 5c land together, so that callers change once. The other parts of 5a can land earlier.
  - 4e comes after 5b, which may make it unnecessary.
  - A schema snapshot is one file for each input or output type, so two items conflict there only when they change the same type (`Selector`, `AckOutput`, `ElementState`).
- **Order within the library:**
  - 4a comes before 5d, which extends the tree walk that 4a writes in `crates/zendriver/src/query/selectors.rs`.
  - 3 and 6 both change how `browser.rs` sets up a new target.
- **Independent of everything else:** the setter fix of 4b (`element/actions.rs`) and 4d (`input/keyboard.rs`).

---

## 1. Two small fixes that help every call

### 1a. Report a tool's failure as a result with `isError: true`

Done in `1ea67a589ea3`.

### 1b. Delete `return_snapshot`, and give `browser_html` a size limit

Done in `64227bea4972` (the deletion), `40726bac64d9` and `092a6ae0cd58` (the limit: `max_chars`, 40,000 by default), `5ad72f11587d` and `0e5e4cf7e9d2` (`Frame::content`), `df9c0268bff1` (the scroll offset), and `cf1ae9e16836` and `f7c70dd9c50a` (what `trim` deleted by mistake).

`trim` removes only comments, scripts, styles and extra whitespace, because removing more wouldn't show an agent the page. On four large pages (`https://github.com/rust-lang/rust`, `https://en.wikipedia.org/wiki/Chromium_(web_browser)`, `https://www.youtube.com/results?search_query=rust+async` and `https://www.reddit.com/r/rust/`), attributes are 53–86% of the trimmed HTML, and at most 4% of the visible text is within the first 50,000 characters, even with the contents of SVGs and `<head>` removed as well (measured 2026-12-23; `html-composition.py` in `../zd-agent-eval/` gives the composition).

---

## 2. A JavaScript dialog must not hang the tab's calls

Done in `3387ea6c9554` (the library) and `27a42de1d953` (the tools). Fixes after their reviews: `59d6ca37ad03` and `4e642d765b9f`.

A tab leaves an unexpected `alert`, `confirm` or `prompt` open and fails the calls that need the page, but accepts an unexpected `beforeunload`. The user chose this on 2026-12-23, and didn't want an option for it for now. TODO.md lists the three cases in which a call can still wait 180 s ("JavaScript dialogs that a tab's calls still wait for").

---

## 3. A `target="_blank"` link must open a tab that the agent can use (taken 2026-12-23 by bf714e4a)

- **Seen:** `browser_click` on such a link returns `{"ok": true}`, and `browser_tab_list` still shows one tab. A tab opened with `window.open(url)` does appear in the list.
- **Shares with TODO.md:** "A `target="_blank"` link opens a dead tab" (under P0, "Broken outright"), which has the full analysis and the fix candidate. The test is `known_bug_a_target_blank_link_opens_a_tab` in `crates/zendriver/tests/tab_registry.rs`.
- **Research and decision first:** when the setup commands are sent before `Runtime.runIfWaitingForDebugger` without awaiting each answer, does Chrome still run them before the page's first script? TODO.md records that a reviewer saw the first script run after a setup command that Chrome refused. So the fix has to say what a required observer's failure means then, with a test for that case; the existing test only checks that the tab reaches its page.
- **The registrar waits too, on another socket.** Not only the stealth observer awaits Chrome before the release: `TabRegistrar` (`browser.rs`) then opens a WebSocket of the tab's own (`per_tab_session`), and awaits `Network.enable` and the setup of interception on it. So once stealth's commands aren't awaited, the link's tab opens, but late: the registrar waits 2 s for the answer to `Network.enable`, as it does under `off` today, and with tracker blocking or proxy credentials it waits up to 2 s more for those, and may leave the tab without them. (With a slow dial, up to 2 s too, this passes the 5 s after which the target is detached.) Not awaiting these either isn't enough, because Chrome doesn't order the commands of two sockets, so the page's first request could precede them. Stage 3 of "One socket for every target" (TODO.md, under "Transport and input") deletes that second socket; decide whether to do it first.
- **MCP part:**
  - The click's result should say that a tab opened and give its id (see 5b). Attribute the tab by its opener, since another tab can open in the same interval, and a tab can register after the click has returned. Chrome sends the opener as `openerId`, which `TargetInfo` (`zendriver-transport/src/observer.rs`) doesn't read yet.
  - `wait_for_navigation: true` waits for the opener's main frame, which doesn't navigate here, so that click would time out. Say what it does when the click opens a tab.
  - **Decision:** whether the new tab becomes the current one.

---

## 4. Finding and filling must tell the truth

### 4a. `text_exact` must not pick a wrapper of the element that holds the text

- **Seen:** on `https://news.ycombinator.com/?p=2`, `browser_find_all` with `text_exact: "login"` returns a `<td>` (117 px wide), then a `<span>`, then the `<a>` (32 px wide, at the right edge of the cell). `browser_click` takes the first, clicks the middle of the cell, returns `{"ok": true}`, and the page doesn't navigate. With `wait_for_navigation: true` the same click fails after 30 s with advice to retry with a larger `timeout_ms`.
- **Shares with TODO.md:** "Text selectors pick the wrong element" (prefer the deepest rendered match; don't match `<title>`, `<script>`, `<style>`). The fixture is `/table-link`.
- **Fix candidate:** one JavaScript tree walk that takes the kind of match (substring, exact or regex) as a parameter. It replaces the XPath of `text_exact` and the separate scripts of `text` and `text_regex`, and 5d then only has to let it enter shadow roots. Don't repair the XPath: 5d would throw that away.
- **Say in the fix:**
  - what a query for several results keeps (`browser_find_all` above returns all three);
  - what a click does when the deepest match can't be clicked itself, such as a `<span>` with `pointer-events: none` inside a button: the hit test then finds the button, and `check_receives_pointer` accepts only the matched element or a descendant;
  - whether MCP's predicate mode follows (`tag` or `attrs` with `text_exact` goes through `text_equals` in `tools/find.rs`, another path);
  - that a hidden descendant must not displace a rendered ancestor. A reviewer found that the substring selector already has this fault: it narrows to the descendant before `visible_only` filters, and both are lost.
- **The message, in MCP (after 1a):** `browser_click` and `browser_press` share `await_navigation`. When its wait runs out, the input has already been sent, but the generic text says only that an operation timed out, and advises a retry with a larger timeout. Say that the click or key press was sent and that the wait for a navigation ran out, so that the agent doesn't repeat an Enter that submitted a form.

### 4b. `<select>`: `set_value` fails, and a tool for choosing an option is missing

- **Seen:** `browser_set_value` on a `<select>` fails with `TypeError: Illegal invocation`, and the value stays. An agent has to fall back on `browser_evaluate`, or on clicks and keys.
- **Library part, shares with TODO.md:** "`set_value` / `clear` throw on `<select>` and non-input elements". The `/controls` fixture has `<select id="fruit">`. A reviewer found that the right setter given a value that isn't among the options sets the value to the empty string without throwing, after which the helper fires `input` and `change` and reports success: say what an absent option does, and test that it leaves the selection alone.
- **MCP part, separate, with a survey first:** choosing an option by its label as well as by its value (Playwright has `selectOption`). It needs answers for duplicate labels and `multiple`.

### 4c. `browser_type` reports success on an element that can't take text

- **Seen:** `browser_type` with `css: "body > center"` and `text: "x"`, on Hacker News, returns `{"ok": true}`.
- **Where it goes wrong, found by a reviewer:** `Element::focus` returns `Ok` when `FOCUS_JS` reports that the focus didn't move (`crates/zendriver/src/element/actions.rs`), and the keys then go to the tab. So the text can land in whatever field had the focus before.
- **Fix candidate:** one check, before any side effect, that the element is focused and editable (a read-only input is focusable too). `type_text`, `type_text_fast`, `type_keys` with a text step, and MCP's `clear_first` all need it; a key press that isn't text (a shortcut on a button) must keep working. So must `Tab::bypass_insecure_connection_warning`, which types `thisisunsafe` into the `<body>` of Chrome's certificate warning with `type_text_fast`: the check would refuse that, so it has to send its keys another way.
- **Shares with TODO.md:** "`browser_type` reports success on elements you can't type into".
- **Test** `mcp`: with an input focused, `browser_type` on a plain `<div>` and on a read-only input each fail, and the input's value is unchanged.

### 4d. Typing an emoji fails midway

- **Seen:** `browser_type` with `Ada 👩‍💻` fails with `CDP RPC error [-32602] Invalid 'text' parameter`, and leaves `Ada ` in the field.
- **Shares with TODO.md:** "Grapheme clusters longer than 4 UTF-16 units fail". A reviewer saw Chrome 159 accept 3 units and refuse 4 (`🇯🇵`, `👍🏽`), so the limit is one lower than that title says.
- **Where:** `cluster_events` in `crates/zendriver/src/input/keyboard.rs`, which realistic typing, fast typing and `KeySequence::text` all call. Test the field's value through `browser_type` and through `browser_key_sequence`.

### 4e. `browser_element_state` reports neither `value` nor `checked`

- **Seen:** after clicking a checkbox, its state has `attrs`, `text`, the two HTML fields, the two boxes, `visible` and `enabled`, and doesn't say whether it is checked. The same goes for the text in an input and the chosen option of a `<select>`.
- **Do this after 5b, if the tool is still needed then.** 5b's snapshot can give the value and the checked state of most controls. It can't for a control that the accessibility tree leaves out (a hidden one), or for a password, and for a `<select multiple>` it lists the selected options instead of a value.
- **Fix candidate:** `value` and `checked` read from the element's live properties, not from its attributes, and `checked: false` written out.
- **Shares with TODO.md:** the section "Decided, not yet implemented" already decides how `in_viewport` gets filled (`Element::is_in_viewport()`); it is absent from every reply today. Don't design it again here.
- **Test** `mcp`: `/controls` lacks a checkbox and a text input; add them, or extend the checkbox page in `tests/integration_actions.rs`.

### 4f. `timeout_ms` doesn't bound the wait for actionability

- **Seen:** `browser_click` on a covered button with `timeout_ms: 2000` failed after 5 s. The selector's `timeout_ms` bounds only the search; click, hover, tap and focus then wait for actionability with a fixed budget of their own, and click and press have `navigation_timeout_ms` besides.
- **Fix candidate:** say in the schema which phase each number bounds, or let one number bound search and actionability together, for the whole family of action tools. Don't enforce a deadline by dropping the future of an input that is under way: a button would stay held, because `input/mouse.rs` sets `buttons_held` before it awaits Chrome, as its comment says.
- **Shares with TODO.md:** "`check_stable` waits on `requestAnimationFrame` with no timeout" (in a tab that isn't rendering, one check can outlast any budget); and "Decided, not yet implemented", which changes `wait_actionable` and `NotActionable`.

---

## 5. What the agent sees, and how many tools it is shown (taken 2026-12-23 by 59a3de80)

### 5a. Slim the tool schemas

- **Seen:** `tools/list` is 265 KB for 74 tools: 144 KB of input schemas, 84 KB of output schemas, 30 KB of descriptions. TODO.md's "about 215 KB" is the figure of October.
  - 16 tools carry the selector: 14 flatten it into their input (3.5 KB each), and `browser_html` and `browser_screenshot` take it as a nested `selector` (4.2 KB each). Together 57.5 KB.
  - `browser_open`'s input schema is 9 KB, of which the description of `geo_auto` is 1.6 KB.
  - Field descriptions are the rustdoc of the Rust types, so a model reads "[`AttrOp::Has`]", "mapped to [`zendriver::MouseButton`]" and "in v0". (The tools' own descriptions are written by hand in `server.rs`.)
  - The 13 output schemas over 2 KB total 53 KB: the five `browser_intercept_*` tools repeat the rule list (22 KB together), then `browser_monitor_read` (7.6 KB), `browser_set_stealth_profile` (5.5 KB), `browser_cookies_get` (5.1 KB). The 45 output schemas under 600 characters, such as that of `{ok: true}`, total 15 KB.
  - The server introduces itself as `{"name": "rmcp", "version": "2.2.0"}` and doesn't send `instructions`: `#[tool_handler]` generates `get_info` from rmcp's own build environment unless it is given `name`, `version` and `instructions` arguments.
- **Fix candidates, smallest first:**
  - Pass `name` and `instructions` to `#[tool_handler(router = ...)]` in `server.rs`. The instructions say what the usual loop is and which tool shows the page.
  - Write the field descriptions for the model, apart from the rustdoc, and measure what that saves with the input shape unchanged.
  - One field, `target`, in place of the selector's fields, in every tool that takes them except `browser_find` and `browser_find_all`. This breaks existing callers (see `SEMVER.md`), so design it together with 5b's refs and land both at once. The old fields don't stay beside it, because the list would be longer for as long as it had both.
  - Output schemas: a client may validate `structuredContent` against them even when it doesn't show them to a model, so shorten their descriptions before considering their removal. Each tool's schema is a document of its own in `tools/list`, so two tools can't share a type's definition: the rule list goes out once for each tool that returns it.
- **What to expect:** the deletions and merges of 1b and 5c, with one `target` field of about 200 characters, make the input schemas and the descriptions about 32% smaller (computed from the `tools/list` of 2026-12-20, with the full selector kept in `browser_find` and `browser_find_all`, and without the options that the merges add). A larger cut has to come from shorter descriptions.
- **Decided 2026-12-23:** the field is `target`, and it takes a ref from a snapshot, a CSS selector, or a string that begins with `text=`, `xpath=` or `role=`. If a selector matches several elements, the tool refuses and lists them with their refs. The full set of fields stays in `browser_find` and `browser_find_all`. The tool that 4b adds for choosing an option takes `target` too: 4b lands first, so its input changes here once. (Playwright's server takes a ref, a selector or a locator; chrome-devtools-mcp only a ref; vibheksoni/stealth-browser-mcp only a selector.)
- **The details of `target`** (worked out after the reviews of `5054dab19ad3`; the user wasn't asked about them):
  - `e` and digits is always a ref, never the CSS type selector `e12`: an expired ref must not turn into a selector. `css=` in front forces CSS.
  - `text=Save` matches as `text` does today (a substring, in any case), `text="Save"` as `text_exact`, `text=/^save$/i` as `text_regex`. These are Playwright's forms.
  - `role=button[name="Save"]` wants the whole accessible name, as in Playwright, although `role_name` of `browser_find` matches a substring. `name*=` matches a substring. Anything else of Playwright's syntax (`>>`, other attributes) is refused with an error that shows the accepted forms, rather than passed on as CSS.
  - `nth`, `frame_id`, `tag` and `attrs` go from these tools: `browser_find` and `browser_find_all` keep them, and return a ref for each element. `timeout_ms` stays (see 4f).
  - Hidden matches don't count, as `visible_only` does today, except for `browser_upload` (a file input is usually hidden) and the tools that only read (`browser_element_state`, `browser_html`).
  - The refusal lists the first few matches and the total, not all of them.
  - The action uses the element that the check found. `with_refresh` (`element/refresh.rs`) must not search again and take another one when the page changes in between.
- **Shares with TODO.md:** "Tool list is about 215 KB", with its test: a size budget asserted on the real `tools/list` reply.

### 5b. A compact snapshot with element refs, and action results that say what changed

This is the remodel. The tools follow the shape of the Rust API, and the server lacks a view of the page made for a reader that pays for each token.

- **Seen:**
  - A whole page reaches the agent only as HTML (1b) or as a screenshot. `browser_find_all`, `browser_get_links` and `browser_element_state` return parts of it.
  - `browser_html` leaves out the content of shadow roots, and of iframes' documents (a registered frame's document can be read with `frame_id`, one call each). That Reddit page has 611 elements with an open shadow root.
  - `browser_click`, `browser_type` and `browser_press` answer `{"ok": true}`, and name an open dialog (since 2). They don't say whether the URL changed or a tab opened. The agent finds out with more calls, or doesn't (3, 4a).
- **Fix candidate:** a snapshot tool that returns the page as an indented tree of roles and names, with a short ref for each element in the tree that can be acted on, including those in shadow roots and frames. (An element that the tree leaves out gets its ref from `browser_find`.) The field of 5a takes a ref. Each action's result carries compact facts about what changed (the URL and title if they changed, a tab that opened) beside the open dialog that it already names. Keep the tree itself opt-in or within a budget, so that the most frequent calls stay small.
- **Say in the design:**
  - what a ref belongs to: the MCP session keeps a map from the ref to the tab, the frame, the document (loader id) and the backend node id. A node keeps its ref, and a number is never given out again in that session, so an old ref can't name a new element. A ref whose document is gone, or whose node is no longer connected (`DOM.resolveNode` still resolves a removed node while the page's JavaScript holds it), fails as stale and isn't resolved again by a selector and an index, as `element/refresh.rs` does for handles;
  - how to see what the limit cut off: a snapshot of one subtree, named by `target`. So the containers (landmarks, dialogs, tables) need refs as well, and the cut says how much is missing;
  - which changes belong to an action. `browser_click` releases the session lock during its navigation wait, so a comparison of before and after can pick up another call's changes.
- **Decided 2026-12-23:** build the snapshot from Chrome's accessibility tree (`Accessibility.getFullAXTree`), in a library method `Tab::accessibility_snapshot()` that `browser_snapshot` calls. The alternative was a script in the isolated world, as Playwright's aria snapshot is: about 1,900 lines to port, blind to closed shadow roots, and its roles and names can differ from what `role()` finds. The names elsewhere: `ariaSnapshot()` on Playwright's page and locator, `page.accessibility.snapshot()` in Puppeteer, `browser_snapshot` and `take_snapshot` in the MCP servers of Playwright and Chrome DevTools; `Tab::snapshot()` alone could be taken for the MHTML snapshot. `role()` already queries the tree with `Accessibility.queryAXTree` (`crates/zendriver/src/query/selectors.rs`), so the comment at the top of `tools/snapshot.rs`, which says that zendriver lacks an AX API, is out of date. The comparison report is `ai-code-reviews/survey-of-other-projects-2026-11-07.md` (in the main checkout only).
- **Known about `getFullAXTree`** (`cdp-dialogs-worlds-frames-ax.mjs`, and `inspector_accessibility_agent.cc`):
  - It answers in a background tab: it walks the tree at once, whereas `queryAXTree` answers from a callback of the next accessibility update, which waits for a render (hence `AX_QUERY_BUDGET`).
  - It gave the live value of a text input and of a single `<select>`, and whether a checkbox was checked, and it included a button in a closed shadow root. A password came back masked, and a `<select multiple>` without a value.
  - It leaves out a field in an `aria-hidden` subtree, but not while that field has the focus.
  - One call covers one document. A button in a same-site iframe was missing, so each frame needs its own call (`frameId`), and a cross-site iframe needs one on its own session.
- **Measured 2026-12-23** (Chrome 159.0.8154.112, headless; `cdp-ax-*.mjs` and `cdp-content-visibility-sites.mjs`):
  - Cost, three calls in a row on each page (`cdp-ax-cost.mjs`; the outline is a rough one):

    | Page | `getFullAXTree` | Reply | Outline | Lines | Refs |
    |---|---:|---:|---:|---:|---:|
    | `https://github.com/rust-lang/rust` | 45, 31, 30 ms | 834 KB | 21.6 KB | 611 | 216 |
    | `https://en.wikipedia.org/wiki/Chromium_(web_browser)` | 132, 116, 106 ms | 3,109 KB | 82.6 KB | 2,564 | 800 |
    | `https://www.youtube.com/results?search_query=rust+async` | 48, 29, 30 ms | 1,065 KB | 18.5 KB | 427 | 169 |
    | `https://news.ycombinator.com/` | 24, 17, 17 ms | 565 KB | 17.1 KB | 461 | 196 |

    Reddit answered this script with a captcha. Measure it through zendriver: with 611 shadow hosts it may be the heaviest page.
  - The limit: Claude Code writes a tool's text of more than 50,000 characters or 25,000 tokens to a file instead of showing it (see `default_max_chars` in `tools/snapshot.rs`). An outline may take more tokens for each character than HTML does, so measure that.
  - A page with observers, event listeners and hooked getters saw nothing of the call (`cdp-ax-observable.mjs`). But the accessibility cache stays attached afterwards, and the page's own DOM work got about 20% slower (149 to 181 ms in one benchmark) until `Accessibility.disable`, which works even if `enable` was never sent. `role()` leaves the cache attached too: `queryAXTree` attaches it in the same way, and nothing in `crates/` sends `disable`.
  - So the library sends `disable` when the last accessibility call that is under way on a CDP session has ended, also when one fails or is cancelled: `disable` ends every call of that session. `role()` and the snapshot share this. It also ends an `Accessibility.enable` that a caller sent through `Tab::session()`; the rustdoc has to say so.
  - The tree lacks the content of an off-screen `content-visibility: auto` element (none of the 11 sites that loaded properly used that, of 13 tried), of `hidden=until-found` and of a closed `<details>`, and lists an `aria-hidden` subtree only as ignored nodes. A `<div onclick>` is a `generic` node like any other `<div>`; a `<div tabindex=0>` has `focusable`.
- **Depends on:** 5a's field, which lands with it; 3 for the new tab in a result (an open dialog is there since 2); 6 for refs inside cross-site iframes (or scope the first version to the frames that the server lists).

### 5c. Delete and merge tools, and put the risky options behind server flags

- **Decided 2026-12-23:** the list gets shorter because tools are deleted and merged. An earlier version of this item hid groups of tools behind a flag. That would have kept all the code and added the grouping to it, and it couldn't have switched off an option of a tool that stays.
- **Delete:**
  - `browser_frame_goto`. `Frame::goto` refuses every frame but the tab's main one, and `browser_goto` navigates that. The tool's description says that it works on a cross-site iframe, which is false.
  - `browser_focus`. `browser_type`, `browser_press` and `browser_key_sequence` focus the element themselves, in the same way, and `browser_type` with an empty `text` does nothing else. Only one use is lost once 4c lands: to focus an element that can't take text without also pressing a key or clicking.
- **Merge, because each of these does something that the other tool lacks today:**
  - `browser_clear` into `browser_set_value` and `browser_type`. Its `mode: value` runs the same script as `browser_set_value` with an empty `value`. Its `mode: backspace` selects all and then goes on deleting until the field is empty, for a field that ignores the script or select-all, and `browser_key_sequence` can't do that. Make it an option of `clear_first` in `browser_type`.
  - `browser_tab_activate` into `browser_tab_switch`. A switch only changes which tab the tools act on, so that tab can stay in the background, where it doesn't render (`role` queries and the stability check then wait for a frame). Let a switch bring the tab to the front, as Playwright's server does (`packages/playwright-core/src/tools/backend/context.ts`). In a headed browser that also takes the window from a person who is using it, so say whether to offer a way out.
  - `browser_tap` into `browser_click`, as an option. `browser_mouse` can tap too, but only at coordinates: it doesn't scroll to an element or wait until the element is actionable.
  - `browser_scroll_into_view` into `browser_scroll`, which takes a distance today, and optionally the point where the gesture is made: let it take an element instead.
- **Decided 2026-12-23:** don't delete `browser_set_user_agent`, `browser_search_resources` or `browser_gpu_devices`; and don't merge `browser_evaluate_main` into `browser_evaluate`, back, forward and reload into one tool, or the `browser_cookies_*`, `browser_storage_*` and `browser_intercept_*` families into one tool each.
- **Two that the user wasn't asked about** stay as they are:
  - `browser_set_stealth_profile` sets the profile and the overrides for later calls of `browser_open`. `browser_open` takes a profile and a persona, but not the overrides, so they would have to move there. The session default would then go, and with it TODO.md's "a per-launch `stealth_profile` becomes the session default".
  - `browser_bypass_insecure_warning` can't be replaced by typing into `<body>` once 4c refuses that.
- **The risky options.** An agent reads pages that it can't trust, and a page can carry instructions. These give such instructions more reach:
  - reading local files: `browser_upload`, `file_chooser_paths` of `browser_expect_register`, a `file:` URL in any tool that navigates, `browser_cookies_persist` when it loads, `tracker_blocklist` of `browser_open`;
  - writing to a path on the host: `save_path` of `browser_screenshot`, `browser_pdf` and `browser_save_mhtml`; `save_to` of `browser_expect_register`; `browser_cookies_persist`; `browser_set_download_path`; `browser_download` (into the download directory); `cache_dir` of `browser_install_chrome`;
  - `browser_request` (sends requests with the browser's cookies), `browser_install_chrome` (downloads a binary), `browser_evaluate_main` (runs in the page's own world), and `proxy`, `preferences`, `geo_endpoint` and a `tracker_blocklist` from a URL (both make the server itself send a request) of `browser_open`.

  Whoever starts the server should say what it may reach, with flags of the server, as for Playwright's (`--allow-unrestricted-file-access`, `--output-dir`, `--proxy-server`). One check for each kind of access serves every tool that has it. **Decided 2026-12-23:**
  - Without flags, tools read and write only in a private directory that the server makes for the session under the temp directory, where a relative path goes too, and in the directories that the client announces (MCP `roots`). The whole temp directory isn't allowed, because Chrome's profiles and other programs' files are in it.
  - `--workspace DIR` (repeatable) allows other directories. `--allow-unrestricted-file-access` lifts the limit, and also allows `file:` URLs (a `file:` page can open any other, so a directory can't bound them) and the `preferences` of `browser_open` (which can name a download directory). A refusal names the flag that would allow the call.
  - The other options of the list don't get a flag. `browser_goto` with `browser_evaluate` can already send almost any request; `proxy` could route the browser's traffic through a hostile host, but choosing a proxy for each `browser_open` is an ordinary use.
  - Elsewhere: Playwright's server allows the client's roots, or its working directory without them, and blocks `file:` URLs. chrome-devtools-mcp allows the client's roots and the temp directory, and has `--workspace`.
- **The details of the file check** (worked out after the reviews; the user wasn't asked about them):
  - It resolves symbolic links and `..`, for a new file in its nearest existing directory, and runs again right before a write that comes later (`save_to` of `browser_expect_register`). It guards against an agent that a page has misled, not against a program on the host that swaps a link in between.
  - It covers the paths that a caller names. The caches that the server chooses itself (`browser_install_chrome` without `cache_dir`, `improve_chrome_binary`, a `tracker_blocklist` from a URL) stay where they are. `browser_download` without a download path saves to `./downloads` today; it goes to the session's directory instead.
- **Costs:** callers of a deleted tool break, and so do those that save or upload elsewhere, open a `file:` URL (`crates/zendriver-mcp/tests/integration_actions.rs` does) or pass `preferences`. `plugins/zendriver/skills/advanced/SKILL.md`, the READMEs, the book and the published tool counts change, and in the coverage ledger the API of a deleted or merged tool names the tool that still reaches it, or gets `excluded = "<reason>"` (the check reads only the `api` of each entry, so it doesn't notice the name of a tool that is gone). The tools come from upstream, so later changes that upstream makes to them won't fit.
- **Not measured:** whether a model chooses better among fewer tools. The eval sets in `crates/zendriver-mcp/tests/evaluations/` and `crates/zendriver-mcp/tests/evals/` could compare two lists, with tasks that don't name the tool to use.
- **Test** `mcp`: after `browser_tab_switch`, the page's `document.visibilityState` turns from `hidden` to `visible` (under a profile without focus emulation, which makes every tab report `visible`); a touch click reaches a page that listens for `touchstart`, after scrolling to it. Over both transports, for each way to reach a file (upload, save, a later save, cookies, download, `file:` URL): a call that needs an access that wasn't allowed is refused, the error names the flag, and the file is untouched; a symbolic link out of an allowed directory is refused too.

### 5d. `css` and `text` selectors don't enter shadow roots, and `role` does

- **Seen:** a button in an open shadow root isn't found by `css: "#shadowbtn"` or by `text: "Shadow button"`, and is found and clicked by `role: "button", role_name: "Shadow button"`.
- **Why:** `css` and `text` search with `querySelectorAll` and XPath, which stop at a shadow root, and `role` asks the accessibility tree, which includes closed roots too. An agent can't predict which selector reaches what.
- **Fix candidate:** `css`, `text` and the predicates (`tag`, `attrs`) search each open root separately, with one function that lists the roots. So a selector doesn't match across a boundary: `my-dialog .ok` doesn't find a button in the shadow root of `my-dialog`, and `.ok` does. Playwright finds it with both, because its own CSS evaluator steps from a shadow root to the host; copying that needs a CSS parser. (Puppeteer has `pierce/` and `>>>`; Selenium wants the shadow root named; zendriver-python does so for CSS, while its text search enters shadow roots.) Matches in the root where the search starts come first, so callers of the library keep their first match; a tool that takes `target` can find a second match and refuse. The innermost text match is decided within each root. Finding the roots took 2.6 ms among YouTube's 8,255 elements and 0.5 ms among GitHub's 2,515, with 42 roots (`cdp-content-visibility-sites.mjs`). Keep what `role` reaches today: `crates/zendriver/tests/role_selector.rs` tests its reach into closed roots. Say what `css` and `text` do at a closed root. 4a comes first and leaves one tree walk for the text selectors, which this item extends.
- **Test** `chrome`: a new fixture with an open and a closed root, for `css`, `text`, `text_exact` and `role`, from a tab and from an element.

### 5e. One lock for the whole session

- **Shares with TODO.md:** "One lock serialises most tool calls". Most tools hold `state.lock()` across their CDP calls (the waits listed there release it), so one slow call holds up `browser_status`, which itself asks Chrome for the URL and the title under the lock.
- **Fix candidate:** hold the lock only to read or change the session's state (a `Tab` is a cheap clone), and queue calls for each tab where their order matters. `browser_status` can go on asking Chrome: `Tab::url` and `Tab::title` send `Target.getTargetInfo`, which Chrome answers even while a dialog is open. `browser_handle_dialog` and `browser_status` must stay outside any such queue: a call that waits for the answer to a dialog may be at its head.
- **Test** `mcp`: `browser_status` during a pending find on the same tab; a shutdown during a pending call, and during a pending `browser_open`, which must not publish its browser after the shutdown.

---

## 6. Cross-site iframes must be listed and usable

- **Seen:** `http://127.0.0.1:8765/index.html` embeds `/frame.html` twice, once from `127.0.0.1` and once from `localhost` (another site, so presumably an out-of-process iframe; its target wasn't inspected). `browser_frame_list` shows the main frame and the same-site iframe only. A selector with `frame_id` and `browser_html` with `frame_id` both need a listed frame, so the content of a cross-site iframe (a payment form, a consent dialog, an embedded sign-in, a challenge widget) is out of reach of everything but a screenshot and clicks by coordinates.
- **Shares with TODO.md:** the first three sub-items of "OOPIF fixes" (under P1, "Frames and elements"): keep the frame's entry when the iframe becomes remote, bind elements to the iframe's session, and record the right parent. That item's other sub-items stay open. Stage 2 of "One socket for every target" (under "Transport and input") has the decided model.
- **The parent:** `TargetInfo` and `frame/oopif.rs` read `openerFrameId`, which Chrome sets for a target that has an opener. For an iframe, Chrome sends `parentFrameId` instead (`cdp-dialogs-worlds-frames-ax.mjs`; `zendriver-cloudflare/src/detection.rs` already reads it). So `oopif.rs` finds the frame only by its target id, and then records the frame as its own parent. The rustdoc of `opener_frame_id` describes `parentFrameId`.
- **Clicks need the iframe's offset.** On the iframe's session, `DOM.getBoxModel` answers in the iframe's own coordinates, while `input/mouse.rs` sends the click on the page's session. With an iframe at (300, 200), a click sent there at the box's own coordinates missed, and it landed once the offset was added, or when it was sent on the iframe's session (`cdp-oopif-click.mjs`). Playwright adds the offset. An offset alone is wrong for an iframe that a CSS transform scales, so test one. The hit test before a click, the bounding boxes and the element screenshots have to use the same coordinates.
- **Test** `chrome`, on `/iframe-cross-site`: the frame is in `tab.frames()` with its URL and parent, and a click inside it has its effect on the page. Then navigate the child from same-site to cross-site and back, remove it, and check the list at each step; `frame/lifecycle.rs` removes an entry on every `Page.frameDetached`, whatever the reason, and `frame/oopif.rs` skips a nested remote frame whose parent was never registered. `mcp`: the same with `frame_id`.

---

## Unranked

- **`browser_goto` returns on a challenge page.**
  - Reddit (`/r/rust/`): returned after 0.2–0.3 s with the title `Reddit`, and `document.body` was null. Six seconds later the tab was at the same path with `?solution=...&js_challenge=1...` and showed the subreddit.
  - Booking (`/`): returned after 0.3–0.4 s with the title `booking.com` and an empty body. Six seconds later the tab was at `/?chal_t=...` and showed the site.

  So the default profile got past both, and the load wait ended where it says it does. But the agent's next call sees a blank page. Research: how the other tools end a navigation wait on such a page (FlareSolverr polls for a title or a selector). A result that shows an empty page (5b) would let the agent wait by itself.
- **Amazon** answered `/s?k=usb+c+cable` with its "Sorry! Something went wrong!" page once and with a redirect to `/checkpoint/continue` once. Not investigated; the machine's IP address may be the cause.

## What keeps its shape

`Tab`, `Element` and the find builder: they need the fixes of 4 and 5d. The frame model is already decided (6). The remodel is the MCP surface (5a–5c).
