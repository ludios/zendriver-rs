# TODO.top: what an agent that uses the MCP server needs first

These items come before P0 of [TODO.md](TODO.md). They rank what goes wrong for a model that drives `zendriver-mcp`, as measured on 2026-12-20 by driving the server over stdio the way an agent does.

**How it was measured:** `zendriver-mcp` built from `7bbb892146d3` with the default features, Chrome 159.0.8154.112, headless, profile `auto`. The sites were Hacker News, GitHub, Wikipedia, Reddit, YouTube, Booking and Amazon, plus a local page with a dialog button, a `target="_blank"` link, a `<select>`, an open shadow root, a same-site iframe and a cross-site iframe. The client and the scenarios are in `../zd-agent-eval/` (beside the repository, not in git): `mcp.py` is a small stdio client, `list.py` measures `tools/list`, `s1.py`–`s6.py` are the scenarios, and `www/` is the local page (serve it with `python3 -m http.server 8765` in that directory).

**Rules:** as in TODO.md. Every fix lands with a test that fails before the fix, against real Chrome where the behaviour depends on Chrome. An item that is also in TODO.md names it there: the fix ticks the TODO.md item and deletes the item here. Before proposing a new public API or a new tool, survey how the other projects name and implement it and show the comparison with the question (see `ai-notes/What the user wants.md`). An item marked **Decision** needs the user's answer before its code.

**The order** is 1 → 6. Within a number, the letters are independent of each other unless an item says otherwise.

## Working on this from several sessions

- **Claim an item before starting it:** append `(taken YYYY-MM-DD)` to its title, and commit that one line by itself.
- **These touch the same files, so don't run them side by side:**
  - 1a changes how every tool reports a failure. Land it before any other item that edits `crates/zendriver-mcp/src/tools/`.
  - 5a rewrites the selector input of 14 tools, and 5b builds on it. Both regenerate most schema snapshots. So does any item that changes a tool's input or output (1b, 2, 4b, 4c, 4e): two of those at once will conflict in `crates/zendriver-mcp/tests/snapshots/`.
  - 3 and 6 both change how `browser.rs` sets up a new target.
- **These are library-only and independent of each other:** 4a (`query/selectors.rs`), 4b (`element/actions.rs`), 4d (`input/`), 5d (`query/`), and the library half of 2 (`tab.rs`, `expect/dialog.rs`).

---

## 1. Two small fixes that help every call

### 1a. Report a tool's failure as a result with `isError: true`

- **Seen:** a missing element, a timeout, a JavaScript exception and "browser not open" each come back as a JSON-RPC error with code `-32600`, e.g. `{"code": -32600, "message": "No element matched ...", "data": {"suggested_next": "browser_html"}}`. An argument that doesn't deserialize comes back as a result with `isError: true` (`failed to deserialize parameters: unknown field ...`). The MCP specification wants the first kind in the result too, so that the model reads the failure and corrects itself; a JSON-RPC error is for an unknown tool or a malformed request. Clients differ in what they show a model of a JSON-RPC error, and most drop its `data`, where `suggested_next` is.
- **Fix candidate:** convert in one place. rmcp 2.2.0 already does it for a tool that returns `Result<T, E>` where `E` converts to a result's content and isn't `ErrorData`: it sets `is_error` (`impl IntoCallToolResult for Result<T, E>` in rmcp's `handler/server/tool.rs`). So the tools can return `McpServerError`, once that implements `IntoContents`. Put the hint in the message text, where every client shows it.
- **Simplification that comes with it:** `find.rs` recognises "not found" by reading `suggested_next == "browser_html"` and the words "No element matched" out of an already-built `ErrorData` (`is_not_found`). With a typed error up to the boundary, it matches on `ZendriverError::ElementNotFound`, and `data.suggested_next` can go.
- **Also in TODO.md:** "Suggested next step hints" (under MCP).
- **Test** `mcp`: `browser_click` on a missing selector returns a result whose `isError` is true and whose text names the selector. `unit`: the mapping.

### 1b. Give `browser_html` and every `return_snapshot` a size limit

- **Seen:** `browser_html` is the only tool that shows the page's structure, and nearly every error message advises calling it. Its trimmed output against the page's visible text (`document.body.innerText`):

  | Page | `browser_html`, trimmed | Visible text |
  |---|---:|---:|
  | github.com/rust-lang/rust | 280 KB | 3.6 KB |
  | A Wikipedia article | 744 KB | 27.7 KB |
  | YouTube search results | 982 KB | 9.8 KB |
  | reddit.com/r/rust | 750 KB | 16.6 KB |
  | Hacker News front page | 35 KB | not measured |

- **Fix candidate:** a default limit, a marker at the cut that says how many bytes were left out and how to get them (`max_bytes`, or a `selector`), the same for `return_snapshot` on the action and navigation tools. First measure what the bytes are on those four pages (attributes, inline SVG, JSON in `<script type="application/json">`, hidden subtrees), then decide what `trim` removes. This is a stopgap until 5b.
- **Related, seen on Reddit and Booking:** while a page navigates, `browser_html` fails with `TypeError: Cannot read properties of null (reading 'outerHTML')`, because `document.documentElement` is null for a moment. `Frame::content` (`crates/zendriver/src/frame/mod.rs`) should wait for the element or report that the document isn't ready, in words that an agent can act on.
- **Simplification:** `snapshot_now` exists three times (`tools/common.rs`, `tools/navigation.rs`, `tools/actions.rs`). One copy, with the limit.
- **Also in TODO.md:** "Page HTML has no size limit".
- **Test** `mcp`: a page larger than the limit returns the marker.

---

## 2. A JavaScript dialog must not hang the session

- **Seen:** `browser_click` on a button whose handler calls `alert()` returned after 180 s with ``CDP call `Input.dispatchMouseEvent` did not complete within 180s``. After that, `browser_evaluate` and `browser_find` each took 180 s and failed on `Page.createIsolatedWorld`, and `browser_html` took 180 s and failed on `Page.getFrameTree`. `browser_status` answered at once. None of the errors mentions a dialog, and no tool can answer a dialog that is already open: `browser_expect_register` with `kind: dialog` only catches one that opens after it. The session is lost until `browser_close`. TODO.md mentions this only in passing ("a dialog can freeze the session", under the lock item).
- **Research first:** which CDP commands does Chrome answer while a dialog is open? The three above didn't. The ones that the browser process handles should (`Page.handleJavaScriptDialog` must). Read `content/browser/devtools/protocol/page_handler.cc` and the dialog tests under `third_party/blink/web_tests/inspector-protocol/`, then confirm with raw CDP. The answer decides which library calls can fail fast.
- **Fix candidate, library:** each `Tab` follows `Page.javascriptDialogOpened` / `Page.javascriptDialogClosed` from its setup on, and knows whether a dialog is open. A call that needs the renderer then fails at once with an error that carries the dialog's type and message. A call that is under way when the dialog opens (the click that caused it) returns as soon as the dialog opens.
- **Fix candidate, MCP:** every result says when a dialog is open, and one tool answers it (accept or dismiss, with the text for a prompt).
- **Decision:** what a tab does with a dialog that nothing expected: leave it open and fail fast, dismiss it, or accept it. Playwright dismisses a dialog that has no listener. Survey the others before asking.
- **Test** `chrome`: a new fixture page with buttons for `alert`, `confirm`, `prompt` and a `beforeunload` handler; the click returns, and the next call fails fast or succeeds, per the decision. `mcp`: the same through the tools.

---

## 3. A `target="_blank"` link must open a tab that the agent can use

- **Seen:** `browser_click` on such a link returns `{"ok": true}`, and `browser_tab_list` still shows one tab. A tab opened with `window.open(url)` does appear in the list.
- **Also in TODO.md:** "A `target="_blank"` link opens a dead tab" (under P0, "Broken outright"), which has the full analysis and the fix candidate. The test is `known_bug_a_target_blank_link_opens_a_tab` in `crates/zendriver/tests/tab_registry.rs`.
- **Research first:** when the setup commands are sent before `Runtime.runIfWaitingForDebugger` without awaiting each answer, does Chrome still run them before the page's first script? TODO.md records that a reviewer saw the first script run after a setup command that Chrome refused.
- **MCP part:** once the tab works, the click's result must say that a tab opened and give its id (see 5b). **Decision:** whether that tab becomes the current one.

---

## 4. Finding and filling must tell the truth

### 4a. `text_exact` must return the innermost match

- **Seen:** on `news.ycombinator.com/?p=2`, `browser_find_all` with `text_exact: "login"` returns a `<td>` (117 px wide), then a `<span>`, then the `<a>` (32 px wide, at the right edge of the cell). `browser_click` takes the first, clicks the middle of the cell, returns `{"ok": true}`, and the page doesn't navigate. With `wait_for_navigation: true` the same click fails after 30 s with advice to retry with a larger `timeout_ms`.
- **Also in TODO.md:** "Text selectors pick the wrong element" (prefer the deepest rendered match; don't match `<title>`, `<script>`, `<style>`). The fixture is `/table-link`.
- **Also fix the message:** when the click was sent and no navigation followed within `navigation_timeout_ms`, say that, instead of advising a larger timeout.

### 4b. `<select>`: `set_value` fails, and no tool chooses an option

- **Seen:** `browser_set_value` on a `<select>` fails with `TypeError: Illegal invocation`, and the value stays. An agent has to fall back on `browser_evaluate`.
- **Also in TODO.md:** "`set_value` / `clear` throw on `<select>` and non-input elements". The `/controls` fixture has a `<select id="fruit">`.
- **Beyond TODO.md:** an agent wants to choose an option by its label as well as by its value. Survey first (Playwright has `selectOption`).

### 4c. `browser_type` reports success on an element that can't take text

- **Seen:** `browser_type` with `css: "body > center"` returns `{"ok": true}`.
- **Also in TODO.md:** "`browser_type` reports success on elements you can't type into".

### 4d. Typing an emoji fails midway

- **Seen:** `browser_type` with `Ada 👩‍💻` fails with `CDP RPC error [-32602] Invalid 'text' parameter`, and leaves `Ada ` in the field.
- **Also in TODO.md:** "Grapheme clusters longer than 4 UTF-16 units fail".

### 4e. `browser_element_state` reports neither `value` nor `checked`

- **Seen:** after clicking a checkbox, the state of that checkbox has `attrs`, `text`, the two HTML fields, the boxes, `visible` and `enabled`, and nothing that says whether it is checked. The same goes for the text in an input and the chosen option of a `<select>`. `in_viewport` is still "always `None` in v0".
- **Test** `mcp`, on `/controls`.

### 4f. `timeout_ms` doesn't bound the wait for actionability

- **Seen:** `browser_click` on a covered button with `timeout_ms: 2000` failed after 5 s. The selector's `timeout_ms` bounds only the search; `click_with` then waits with its own default. One number should bound the whole call, or the schema should say what each bounds.

---

## 5. What the agent sees, and how many tools it is shown

### 5a. Slim the tool schemas. This hides nothing.

- **Seen:** `tools/list` is 265 KB for 74 tools (TODO.md's "about 215 KB" is the October figure): 144 KB of input schemas, 84 KB of output schemas, 30 KB of descriptions.
  - 14 tools each carry the flattened selector, about 3.6 KB a time, about 50 KB together.
  - `browser_open`'s input schema is 9 KB, of which the description of `geo_auto` is 1.6 KB.
  - The schema text is the rustdoc, so a model reads "[`AttrOp::Has`]", "mapped to [`zendriver::MouseButton`]" and "in v0".
  - Most of the output-schema bytes are a few types repeated: the rule list in each of the five `browser_intercept_*` tools (4.2–5.2 KB each), `browser_monitor_read` (7.6 KB), `browser_cookies_get` (5 KB). The 45 small ones (such as `{ok: true}`) total 15 KB.
  - The server introduces itself as `{"name": "rmcp", "version": "2.2.0"}` and sends no `instructions`, because `impl rmcp::ServerHandler for ZendriverServer {}` in `server.rs` leaves `get_info` to the default.
- **Fix candidate:** one `target` in place of the selector's fields; descriptions written for the model, apart from the rustdoc; `get_info` with the server's own name, version and a short `instructions` text (the usual loop, and which tool shows the page). Find out which clients pass output schemas to the model before deciding whether to keep them.
- **Decision:** the grammar of `target` (survey Playwright's selector strings and what the other browser MCP servers take), and whether the old fields stay for a while.
- **Also in TODO.md:** "Tool list is about 215 KB", with its test: a size budget asserted beside the schema snapshots.

### 5b. A compact snapshot with element refs, and action results that say what changed

This is the remodel. The MCP server mirrors the Rust API one tool per method, and so it lacks a model of the page made for a reader that pays per token.

- **Seen:**
  - The page reaches the agent only as HTML (1b), or as a screenshot.
  - `browser_html` leaves out shadow roots and iframes. That Reddit page has 611 elements with an open shadow root.
  - Every action answers `{"ok": true}`: nothing about a changed URL, a new tab or a dialog. The agent finds out with more calls, or doesn't (3, 4a).
  - Each action finds its element again from a selector that the agent wrote by reading HTML.
- **Fix candidate:** a snapshot tool that returns the page as an indented tree of roles and names, with a short ref for each element that can be acted on, across shadow roots and frames. `target` (5a) takes a ref. Each action's result carries what changed: the URL and title if they changed, a tab that opened, an open dialog, and the new snapshot or its difference.
- **Decision:** build the snapshot from Chrome's accessibility tree (`Accessibility.getFullAXTree`), or from a script in the isolated world as Playwright's aria snapshot does. `role()` already uses `Accessibility.queryAXTree` (`crates/zendriver/src/query/selectors.rs`), so the comment at the top of `tools/snapshot.rs` that zendriver has no AX API is out of date. The comparison report is in `ai-code-reviews/survey-of-other-projects-2026-11-07.md` (main checkout only).
- **Research first, for the accessibility tree:** what `getFullAXTree` costs on the four large pages of 1b; whether the page can observe that the tree was built; and how it behaves in a tab that isn't rendering (`queryAXTree` answers only after the next render: see `AX_QUERY_BUDGET`).
- **Depends on:** 5a for `target`, 2 and 3 for the dialog and the new tab in a result.

### 5c. Put the tools in groups, and leave some groups off by default

- **Measured:** with a core of 30 tools (open, navigate, find, click, type, tabs, frames, evaluate), the core's input schemas and descriptions are 84 KB and the other 44 tools' are 92 KB. So grouping removes about half, and 5a removes about as much from the core by itself. Do 5a first.
- **The stronger reason is safety.** An agent reads pages that it can't trust, and a page can carry instructions. These tools give such instructions more reach: `browser_upload` (reads local files), `browser_cookies_persist`, `browser_set_download_path` and `save_to` (write to paths on the host), `browser_request` (sends requests with the browser's cookies), `browser_install_chrome` (downloads a binary), `browser_evaluate_main` (runs in the page's own world).
- **Unmeasured:** whether a model chooses better among fewer tools. The list has near-duplicates (`browser_evaluate` / `browser_evaluate_main`, `browser_type` / `browser_set_value`, `browser_find` / `browser_element_state`, `browser_click` / `browser_tap` / `browser_mouse`). The eval sets in `crates/zendriver-mcp/tests/evaluations/` and `tests/evals/` could compare the two lists.
- **Costs:** an agent can't discover a tool that is off, so a person restarts the server with a flag; and it is one more thing to keep, with no code removed.
- **Decision:** which groups are on by default (the WAF solvers and interception are what this server has and Playwright's doesn't), the flag's name (survey: Playwright's MCP server has `--caps`), and new wording for CLAUDE.md's coverage rule: "reachable through a tool in some group".
- **Merges to consider with it:** `browser_evaluate` and `browser_evaluate_main`; back, forward and reload; the five `browser_intercept_*` tools.

### 5d. `css` and `text` selectors don't enter shadow roots, and `role` does

- **Seen:** a button in an open shadow root isn't found by `css: "#shadowbtn"` or by `text: "Shadow button"`, and is found and clicked by `role: "button", role_name: "Shadow button"`.
- **Why:** `css` and `text` run as script in the isolated world, and `role` asks the accessibility tree, which includes closed roots too. An agent can't predict which selector reaches what.
- **Fix candidate:** one rule for all three. Survey first: Playwright's `css` and `text` enter open roots.
- **Test** `chrome`: a new fixture with an open and a closed root.

### 5e. One lock for the whole session

- **Also in TODO.md:** "One lock serialises most tool calls". Each tool holds `state.lock()` across its CDP calls, so one slow call holds up `browser_status`. Item 2 removes the worst case; per-tab queues remove the rest.

---

## 6. Cross-site iframes must be listed and usable

- **Seen:** the local page embeds the same file twice, once from `127.0.0.1` and once from `localhost` (another site, so an out-of-process iframe). `browser_frame_list` shows the main frame and the same-site iframe only. So an agent can neither see nor act in a cross-site iframe: a payment form, a consent dialog, an embedded sign-in, a challenge widget.
- **Also in TODO.md:** "OOPIF fixes" (under P1, "Frames and elements"), and stage 2 of "One socket for every target" (under "Transport and input"). The model is decided there: a `Frame` for each out-of-process iframe, bound to that iframe's session, with elements bound to it.
- **Test** `chrome`, on `/iframe-cross-site`: the frame is in `tab.frames()` with its URL, and a click inside it works. `mcp`: the same with `frame_id`.

---

## Unranked

- **`browser_goto` returns on a challenge page.** On Reddit and Booking it returned after 0.3 s with a JavaScript challenge page (title `Reddit`, an empty body). The real page had replaced it a few seconds later, so the default profile passed both. The load wait did what it says, but the agent's next call sees a blank page, or the error of 1b. Research: how the other tools end a navigation wait on such a page (FlareSolverr polls for a title or a selector). 5b softens this, since the result would show an empty page.
- **Amazon** answered a search URL with its "Something went wrong" page once and with `/checkpoint/continue` once. Not investigated; the machine's IP address may be the cause.

## What doesn't need remodeling

`Tab`, `Element` and the find builder keep their shape: they need the fixes of 2, 4 and 5d. The frame model is already decided (6). The remodel is the MCP surface (5a–5c).
