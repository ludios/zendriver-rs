# TODO.top: what an agent that uses the MCP server needs first

This file ranks the work on `zendriver-mcp` as a model meets it, from driving the server over stdio the way an agent does on 2026-12-20. It doesn't rank that work against the security and shutdown items of P0 in [TODO.md](TODO.md): the two lists can be worked on side by side.

**How it was measured:** `zendriver-mcp` built from `7bbb892146d3` with the default features, Chrome 159.0.8154.112, headless, profile `auto`, every tool argument at its default unless an item says otherwise. The client and the scenarios are in `../zd-agent-eval/`, beside the repository's main checkout and outside git (so a `git clone --shared` lacks them): `mcp.py` is a small stdio client, `list.py` measures `tools/list`, `s1.py`–`s6.py` are the scenarios, the `cdp-*.mjs` scripts check single facts about Chrome over raw CDP (run them with `node`), and `www/` is the local page, served with `python3 -m http.server 8765` in that directory and opened as `http://127.0.0.1:8765/index.html`. Sizes are the length of the JSON text of a reply, in thousands of characters.

**Rules:**
- As in TODO.md, every fix lands with a test that fails before the fix, against real Chrome where the behaviour depends on Chrome.
- An item that shares work with TODO.md names the item there. The fix deletes from TODO.md what it closed (a whole item, or only the part that it closed), and replaces the item's body here with `Done in <commit>`, so that the numbers that other items refer to stay.
- Before proposing a new public API or a new tool, survey how the other projects name and implement it, and show the comparison with the question (see `ai-notes/What the user wants.md`). Names in this file, such as `target`, are placeholders until then.
- An item marked **Decision** needs the user's answer before its code.

**The order** is: the deletions of 1b and 5c, 1a, the rest of 1b, 5e, 2, 3, 4a–4d, 4f, 5a together with 5b and the merges of 5c, 4e, the server flags of 5c, 5d, 6. The items keep their old numbers, because other items refer to them. The next section says which items depend on which.

## Working on this from several sessions

- **Claim an item before starting it:** append `(taken YYYY-MM-DD by SESSION)` to its title, where SESSION is the first 8 characters of your session file's name, and commit that one line by itself. Remove the claim if you stop without finishing.
- **Order within the MCP crate:**
  - 1a changes how every tool reports a failure. Only the deletions of 1b and 5c come before it, because they leave fewer tools to change. Land it before anything else that edits `crates/zendriver-mcp/src/errors.rs` or `src/tools/`: that includes the message in 4a and the MCP parts of 3, 4b, 4c, 4e and 4f.
  - 5e comes before the MCP part of 2. It's small, and the tool that answers a dialog must not wait for the lock.
  - The `target` field of 5a and the refs of 5b are one design. They and the merges of 5c land together, so that callers change once. The other parts of 5a can land earlier.
  - 4e comes after 5b, which may make it unnecessary.
  - A schema snapshot is one file for each input or output type, so two items conflict there only when they change the same type (`Selector`, `ActionOutput`, `ElementState`).
- **Order within the library:**
  - 4a comes before 5d, which extends the tree walk that 4a writes in `crates/zendriver/src/query/selectors.rs`.
  - 3 and 6 both change how `browser.rs` sets up a new target. So does 2, if its subscription goes into that setup.
- **Independent of everything else:** the setter fix of 4b (`element/actions.rs`) and 4d (`input/keyboard.rs`).

---

## 1. Two small fixes that help every call (taken 2026-12-23 by e7d69262)

### 1a. Report a tool's failure as a result with `isError: true`

- **Seen:** a missing element, a timeout, a JavaScript exception and "browser not open" each come back as a JSON-RPC error with code `-32600`, e.g. `{"code": -32600, "message": "No element matched ...", "data": {"suggested_next": "browser_html"}}`. Only an argument that doesn't deserialize comes back as a result with `isError: true` (`failed to deserialize parameters: unknown field ...`), because rmcp's router converts that one case. The MCP specification wants a failure that arises inside a tool (bad input values included) in the result, so that the model can read it and correct itself; a JSON-RPC error is for an unknown tool, a malformed request or a server fault. Clients differ in how much of a JSON-RPC error they show a model.
- **Scope:** two kinds of sites build the errors.
  - `map_error` in `errors.rs`, for `McpServerError` and the library's errors.
  - 43 direct `ErrorData::invalid_params` / `invalid_request` / `internal_error` calls in 16 files under `src/tools/`: an unknown key name, an unknown ARIA role, `selector` with `frame_id`, the timeout of `browser_expect_await`. These are the errors that a model corrects most easily, so they belong in the result too.
- **Fix candidate:** rmcp 2.2.0 sets `is_error` for a tool that returns `Result<T, E>` where `E` converts to a result's content and isn't `ErrorData` (`impl IntoCallToolResult for Result<T, E>` in rmcp's `handler/server/tool.rs`). So the tools can return `McpServerError`, once that implements `IntoContents` and has a variant for invalid input.
- **Simplification that comes with it:** `is_not_found` exists twice, in `tools/find.rs` and in `tools/reads.rs`. Each recognises "not found" by reading `suggested_next == "browser_html"` and the words "No element matched" out of an already-built `ErrorData`; `browser_find` and `browser_element_state` depend on it for `found: false` and `exists: false`. With a typed error up to the boundary, both match on `ZendriverError::ElementNotFound`, and `data.suggested_next` can go. The message texts already carry each hint. README.md, `docs/book/src/mcp.md` and the rustdoc in `errors.rs` say that the hint is in `_meta.suggested_next`; it is in the JSON-RPC error's `data`.
- **Shares with TODO.md:** "Suggested next step hints" (under MCP); and the section "Decided, not yet implemented", whose replacement for the `browser_html` hint of `NotActionable` waits for 5b.
- **Test** `mcp`: a missing selector, an unknown key name and an `expect_await` timeout each return a result whose `isError` is true and whose text says what was wrong; `browser_find` and `browser_element_state` on a missing element still answer `found: false` and `exists: false`; an unknown tool is still a JSON-RPC error.

### 1b. Delete `return_snapshot`, and give `browser_html` a size limit

- **Seen:** `browser_html` is the only view of a whole page besides a screenshot, and the messages for a missing element, a timeout and an element that isn't actionable advise calling it. Its output with `trim: true` (the default), against the page's visible text (`document.body.innerText`):

  | Page | `browser_html` | Visible text |
  |---|---:|---:|
  | `https://github.com/rust-lang/rust` | 280 KB | 3.6 KB |
  | `https://en.wikipedia.org/wiki/Chromium_(web_browser)` | 744 KB | 27.7 KB |
  | `https://www.youtube.com/results?search_query=rust+async` | 982 KB | 9.8 KB |
  | `https://www.reddit.com/r/rust/` | 750 KB | 16.6 KB |
  | `https://news.ycombinator.com/` | 35 KB | not measured |

- **Delete `return_snapshot`** (decided 2026-12-23) from the 15 tools that take it, with the `snapshot` field of their results, `snapshot_now` in `tools/actions.rs` and in `tools/navigation.rs`, and `page_snapshot` in `tools/common.rs`. It is off by default, and an agent that wants the page can call `browser_html`. A size limit on each of these results would have to be built and tested for each output shape, and 5b would then throw it away. Outside `src/`, only two calls in `tests/real_chrome.rs`, the schema snapshots, `docs/book/src/mcp.md`, `docs/book/src/navigation.md` and `.claude/skills/add-mcp-tool/SKILL.md` mention it. `ActionOutput` is then the same as `AckOutput`: keep one.
- **Fix candidate, `browser_html`:** a default limit on the returned text, and a marker at the cut that says how many characters were left out and how to get them (a larger limit, or a `selector`). This is a stopgap until 5b.
  - Say whether the limit bounds only the reply or also what is read from Chrome: today the whole `outerHTML` crosses CDP before Rust trims it.
  - `trim: false` is documented as byte-exact. Decide what it does at the limit (an error that names the size, rather than a marker inside markup that a program will parse).
  - Before deciding what `trim` removes beyond `<script>` and `<style>`, measure what the returned characters are on the four large pages (attributes, inline SVG, hidden subtrees).
- **The same read fails during a navigation.** On Reddit and Booking, `browser_html` right after `browser_goto` failed with `TypeError: Cannot read properties of null (reading 'outerHTML')`: `document.documentElement` is null for a moment. `Frame::content` (`crates/zendriver/src/frame/mod.rs`), which evaluates `document.documentElement.outerHTML`, should wait for the element or say that the document isn't ready.
- **A page can see this read.** `Frame::content` evaluates in the page's main world, so a page that replaces the `outerHTML` getter is told of each read (`cdp-dialogs-worlds-frames-ax.mjs`). It isn't told of a read in an isolated world, or of `DOM.getOuterHTML`, which `Tab::content` uses. Read in the isolated world (`evaluate` in place of `evaluate_main`), and do the same for `window.scrollX` and `scrollY` in `tools/scroll.rs`. The library has more such reads: see "A page can see some of our reads" in TODO.md, under "Stealth".
- **Shares with TODO.md:** "Page HTML has no size limit"; and `html_trim` deleting what follows a custom element whose name starts with `script` or `style` (under "Smaller MCP bugs"), which distorts the sizes above.
- **Test** `mcp`: on a page larger than the limit, the reply is within the limit, is valid text (a cut inside a multi-byte character would not be), and its marker gives the omitted count. On a page that counts the calls of its own `outerHTML` and `scrollX` getters, `browser_html` and `browser_scroll` add none.

---

## 2. A JavaScript dialog must not hang the tab's calls

- **Seen:** `browser_click` on a button whose handler calls `alert()` returned after 180 s with ``CDP call `Input.dispatchMouseEvent` did not complete within 180s``. After that, `browser_evaluate` and `browser_find` each took 180 s and failed on `Page.createIsolatedWorld`, and `browser_html` took 180 s and failed on `Page.getFrameTree`. `browser_status` answered at once. The errors don't mention a dialog, and a tool for answering a dialog that is already open doesn't exist: `browser_expect_register` with `kind: dialog` only catches one that opens after it. A reviewer found that `browser_tab_close` still closes such a tab (Chrome 159 accepts `Target.closeTarget` while an alert is open), which is the only way out short of `browser_close`.
- **The event is `Page.javascriptDialogOpening`** (and `Page.javascriptDialogClosed`). `crates/zendriver/src/expect/dialog.rs` subscribes to the right name. The name `Page.javascriptDialogOpened`, which Chrome doesn't have, is still written in the rustdoc of `Tab::expect_dialog` (`tab.rs`), in `ExpectKind::Dialog` (`tools/expect.rs`, and so in schema snapshots), in `docs/book/src/expect.md` and in a comment in `tests/integration_phase5.rs`. Correct those with this item.
- **What Chrome answers while a dialog is open:** the commands that don't need the renderer. With a `prompt()` open (`cdp-dialogs-worlds-frames-ax.mjs`, headless), `Target.getTargetInfo`, `Page.getNavigationHistory` and `Page.handleJavaScriptDialog` were answered. `Page.getFrameTree`, `Runtime.evaluate`, `Page.getLayoutMetrics`, `DOM.getDocument`, `Page.captureScreenshot` and `Accessibility.getFullAXTree` weren't. Which process implements a command doesn't settle it: the browser process implements `Page.captureScreenshot`, but needs the renderer to finish it. So try each command that the library sends with raw CDP. The answer decides which library calls can fail fast.
- **Fix candidate, library:** each `Tab` follows the two events from its setup on and knows whether a dialog is open. A call that needs the renderer then fails at once with an error that carries the dialog's type and message. The state needs a home outside `expect/`, which is behind the `expect` feature. A check in `Tab::call` alone isn't enough, because `Frame` and the selectors send commands on the session directly.
  - A call that is under way when the dialog opens (the click that caused it) should end when the dialog opens. Say what it reports. Don't end it by dropping its future: a dialog on `mousedown` would leave the button held (`input/mouse.rs` sets `buttons_held` before it awaits Chrome, and documents this).
  - One owner answers each dialog. `expect_dialog` with an action already answers the dialog that it matched, and without an action it promises to leave the dialog open; a default policy and an answering tool must not race it.
- **Fix candidate, MCP:** a result says when a dialog is open, and one tool answers it (accept or dismiss, with the text for a prompt). That tool and `browser_status` must not wait behind the call that the dialog blocks (see 5e). Related older bug, found by a reviewer: `browser_expect_register` with `dialog_action: accept` and without `dialog_prompt_text` submits an empty string, though its docs promise the prompt's default value. Leaving `promptText` out of `Page.handleJavaScriptDialog` doesn't fix it: Chrome submits an empty string then too. `MatchedDialog::accept` has to send the default text, which `Page.javascriptDialogOpening` carries as `defaultPrompt`.
- **Decision:** what a tab does with a dialog that nothing expected: leave it open and fail fast, dismiss it, or accept it. Survey first. When a listener isn't registered, Playwright accepts a `beforeunload` dialog, so that the navigation goes on, and dismisses the other kinds (`packages/playwright-core/src/server/dialog.ts`).
- **Shares with TODO.md:** under "Load tracking, left open", the `readyState` probe that blocks while a dialog is open; and "One lock serialises most tool calls".
- **Test** `chrome`: a new fixture page with buttons for `alert`, `confirm` and `prompt`, and a `beforeunload` handler that a navigation triggers. Check that each dialog opened, that the click returned, that the answer reached the page (the value of `confirm` and of `prompt`), and that calls work again afterwards. `mcp`: the same through the tools, also with `wait_for_navigation` on the click, and in a build without `expect`.

---

## 3. A `target="_blank"` link must open a tab that the agent can use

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
- **The message, in MCP (after 1a):** `browser_click` and `browser_press` share `await_navigation`. When its wait runs out, the input has already been sent, and the generic text advises a larger `timeout_ms` (the field is `navigation_timeout_ms`). Say that the click or key press was sent and that the wait for a navigation ran out, so that the agent doesn't repeat an Enter that submitted a form.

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
- **Fix candidate:** say in the schema which phase each number bounds, or let one number bound search and actionability together, for the whole family of action tools. Don't enforce a deadline by dropping the future of an input that is under way (see 2).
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
  - One field (`target` here) in place of the selector's fields, in every tool that takes them. This breaks existing callers (see `SEMVER.md`), so design it together with 5b's refs and land both at once. The old fields don't stay beside it, because the list would be longer for as long as it had both.
  - Output schemas: a client may validate `structuredContent` against them even when it doesn't show them to a model, so shorten their descriptions before considering their removal. Each tool's schema is a document of its own in `tools/list`, so two tools can't share a type's definition: the rule list goes out once for each tool that returns it.
- **What to expect:** the deletions and merges of 1b and 5c, with one `target` field of about 200 characters, make the input schemas and the descriptions about 36% smaller (computed from the `tools/list` of 2026-12-20, without the options that the merges add). A larger cut has to come from shorter descriptions.
- **Decision:** the name and grammar of that one field (survey Playwright's selector strings and what the other browser MCP servers take).
- **Shares with TODO.md:** "Tool list is about 215 KB", with its test: a size budget asserted on the real `tools/list` reply.

### 5b. A compact snapshot with element refs, and action results that say what changed

This is the remodel. The tools follow the shape of the Rust API, and the server lacks a view of the page made for a reader that pays for each token.

- **Seen:**
  - A whole page reaches the agent only as HTML (1b) or as a screenshot. `browser_find_all`, `browser_get_links` and `browser_element_state` return parts of it.
  - `browser_html` leaves out the content of shadow roots, and of iframes' documents (a registered frame's document can be read with `frame_id`, one call each). That Reddit page has 611 elements with an open shadow root.
  - `browser_click`, `browser_type` and `browser_press` answer `{"ok": true}`. (`return_snapshot`, which 1b deletes, adds the page's HTML.) They don't say whether the URL changed, a tab opened or a dialog opened. The agent finds out with more calls, or doesn't (3, 4a).
- **Fix candidate:** a snapshot tool that returns the page as an indented tree of roles and names, with a short ref for each element that can be acted on, including those in shadow roots and frames. The field of 5a takes a ref. Each action's result carries compact facts about what changed (the URL and title if they changed, a tab that opened, an open dialog). Keep the tree itself opt-in or within a budget, so that the most frequent calls stay small.
- **Say in the design:**
  - what a ref belongs to (session, tab, frame, document) and when it expires. An expired ref must fail as stale and must not be resolved again by a selector and an index, as `element/refresh.rs` does for handles;
  - which changes belong to an action. `browser_click` releases the session lock during its navigation wait, so a comparison of before and after can pick up another call's changes.
- **Decision:** build the snapshot from Chrome's accessibility tree (`Accessibility.getFullAXTree`), or from a script in the isolated world as Playwright's aria snapshot does. `role()` already queries the tree with `Accessibility.queryAXTree` (`crates/zendriver/src/query/selectors.rs`), so the comment at the top of `tools/snapshot.rs`, which says that zendriver lacks an AX API, is out of date. The comparison report is `ai-code-reviews/survey-of-other-projects-2026-11-07.md` (in the main checkout only).
- **Known about `getFullAXTree`** (`cdp-dialogs-worlds-frames-ax.mjs`, and `inspector_accessibility_agent.cc`):
  - It answers in a background tab, because it updates the tree itself, whereas `queryAXTree` waits for the next render (hence `AX_QUERY_BUDGET`).
  - It gave the live value of a text input and of a single `<select>`, and whether a checkbox was checked, and it included a button in a closed shadow root. A password came back masked, and a `<select multiple>` without a value.
  - It leaves out a field in an `aria-hidden` subtree, but not while that field has the focus.
  - One call covers one document. A button in a same-site iframe was missing, so each frame needs its own call (`frameId`), and a cross-site iframe needs one on its own session.
- **Research first, for the accessibility tree:** what `getFullAXTree` costs on the four large pages of 1b, and whether the page can observe that the tree was built.
- **Depends on:** 5a's field, which lands with it; 2 and 3 for the dialog and the new tab in a result; 6 for refs inside cross-site iframes (or scope the first version to the frames that the server lists).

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
- **Not settled, because each has a use of its own:**
  - `browser_set_stealth_profile` sets the profile and the overrides for later calls of `browser_open`. `browser_open` takes a profile and a persona, but not the overrides, so they would have to move there. The session default would then go, and with it TODO.md's "a per-launch `stealth_profile` becomes the session default".
  - `browser_bypass_insecure_warning` can't be replaced by typing into `<body>` once 4c refuses that.
  - `browser_set_user_agent`, `browser_search_resources` and `browser_gpu_devices`: ask whether anyone needs them.
  - Merges: `browser_evaluate` with `browser_evaluate_main`; back, forward and reload; the five `browser_intercept_*` tools; the five `browser_cookies_*` tools; the four `browser_storage_*` tools. A merge saves less than the count suggests, since each option still has to be described: compare the sizes before and after.
- **The risky options.** An agent reads pages that it can't trust, and a page can carry instructions. These give such instructions more reach:
  - reading local files: `browser_upload`, `file_chooser_paths` of `browser_expect_register`, a `file:` URL in any tool that navigates, `browser_cookies_persist` when it loads, `tracker_blocklist` of `browser_open`;
  - writing to a path on the host: `save_path` of `browser_screenshot`, `browser_pdf` and `browser_save_mhtml`; `save_to` of `browser_expect_register`; `browser_cookies_persist`; `browser_set_download_path`; `browser_download` (into the download directory); `cache_dir` of `browser_install_chrome`;
  - `browser_request` (sends requests with the browser's cookies), `browser_install_chrome` (downloads a binary), `browser_evaluate_main` (runs in the page's own world), and `proxy`, `preferences`, `geo_endpoint` and a `tracker_blocklist` from a URL (both make the server itself send a request) of `browser_open`.

  Whoever starts the server should say what it may reach, with flags of the server, as for Playwright's (`--allow-unrestricted-file-access`, `--output-dir`, `--proxy-server`). One check for each kind of access serves every tool that has it. **Decision:** the flags' names, and what is allowed without them (survey first).
- **Costs:** callers of a deleted tool break. `plugins/zendriver/skills/advanced/SKILL.md`, the READMEs, the book and the published tool counts change, and in the coverage ledger the API of a deleted or merged tool names the tool that still reaches it, or gets `excluded = "<reason>"` (the check reads only the `api` of each entry, so it doesn't notice the name of a tool that is gone). The tools come from upstream, so later changes that upstream makes to them won't fit.
- **Not measured:** whether a model chooses better among fewer tools. The eval sets in `crates/zendriver-mcp/tests/evaluations/` and `crates/zendriver-mcp/tests/evals/` could compare two lists, with tasks that don't name the tool to use.
- **Test** `mcp`: after `browser_tab_switch`, the page's `document.visibilityState` is `visible`; a touch click reaches a page that listens for `touchstart`, after scrolling to it. Over both transports: a call that needs an access that wasn't allowed is refused, and the error names the flag.

### 5d. `css` and `text` selectors don't enter shadow roots, and `role` does

- **Seen:** a button in an open shadow root isn't found by `css: "#shadowbtn"` or by `text: "Shadow button"`, and is found and clicked by `role: "button", role_name: "Shadow button"`.
- **Why:** `css` and `text` search with `querySelectorAll` and XPath, which stop at a shadow root, and `role` asks the accessibility tree, which includes closed roots too. An agent can't predict which selector reaches what.
- **Fix candidate:** `css` and `text` enter open roots, as Playwright's do (survey first). Keep what `role` reaches today: `crates/zendriver/tests/role_selector.rs` tests its reach into closed roots. Say what `css` and `text` do at a closed root. 4a comes first and leaves one tree walk for the text selectors, which this item extends: define the innermost match across a shadow boundary.
- **Test** `chrome`: a new fixture with an open and a closed root, for `css`, `text`, `text_exact` and `role`, from a tab and from an element.

### 5e. One lock for the whole session

- **Shares with TODO.md:** "One lock serialises most tool calls". Most tools hold `state.lock()` across their CDP calls (the waits listed there release it), so one slow call holds up `browser_status`, which itself asks Chrome for the URL and the title under the lock.
- **Fix candidate:** hold the lock only to read or change the session's state (a `Tab` is a cheap clone), and queue calls for each tab where their order matters. `browser_status` can go on asking Chrome: `Tab::url` and `Tab::title` send `Target.getTargetInfo`, which Chrome answers even while a dialog is open. Item 2 needs the dialog tool and the status outside any such queue.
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

  So the default profile got past both, and the load wait ended where it says it does. But the agent's next call sees a blank page, or the error of 1b. Research: how the other tools end a navigation wait on such a page (FlareSolverr polls for a title or a selector). A result that shows an empty page (5b) would let the agent wait by itself.
- **Amazon** answered `/s?k=usb+c+cable` with its "Sorry! Something went wrong!" page once and with a redirect to `/checkpoint/continue` once. Not investigated; the machine's IP address may be the cause.

## What keeps its shape

`Tab`, `Element` and the find builder: they need the fixes of 2, 4 and 5d. The frame model is already decided (6). The remodel is the MCP surface (5a–5c).
