# MCP server (`zendriver-mcp`)

`zendriver-mcp` is a [Model Context Protocol](https://modelcontextprotocol.io/)
server that exposes zendriver-rs through 76 MCP tools (77 with the
optional `fingerprints` feature), so any
MCP-compatible client (Claude Desktop, Claude Code, custom agents) can
drive a real, stealth-by-default Chrome browser.

> **Using Claude Code?** The [`zendriver` plugin](./plugin.md) installs this
> server plus scraping skills, commands, and a subagent in two commands — see
> the [plugin chapter](./plugin.md).

## Install

```bash
cargo install zendriver-mcp
```

The default build enables `interception`, `expect`, `cloudflare`,
`imperva`, `datadome`, `monitor`, `fetcher`, and `tracker-blocking`. The
`fingerprints` and `geo` features are opt-in (add
`--features fingerprints,geo`). For a lean build:

```bash
cargo install zendriver-mcp --no-default-features
```

## Claude Desktop

```json
{
  "mcpServers": {
    "zendriver": {
      "command": "zendriver-mcp"
    }
  }
}
```

## HTTP mode

```bash
zendriver-mcp --http 127.0.0.1:8765
```

Bind localhost-only by default. It is the operator's responsibility to
expose the endpoint via a reverse proxy + mTLS / network policy for
remote access.

## CLI flags

```text
zendriver-mcp [OPTIONS]

OPTIONS:
    --http <ADDR>                  Run streamable HTTP transport on ADDR
                                   (e.g. 127.0.0.1:8765). Default: stdio.
    --stealth-profile <KIND>       Default stealth profile.
                                   [auto|native|spoof_macos|spoof_linux|spoof_windows]
                                   Default: auto
    --log <FILTER>                 Tracing log filter (EnvFilter syntax).
                                   Default: info
    -h, --help
    -V, --version
```

## Tool surface

76 tools across these categories (77 with the optional `fingerprints`
feature):

| Category               | Tools                                                                                                                       | Count |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------- | ----: |
| Lifecycle              | `browser_open / _close / _status`                                                                                           |     3 |
| Navigation             | `browser_goto / _back / _forward / _reload / _wait_for_idle / _wait_for_load / _wait_for_url / _bypass_insecure_warning`    |     8 |
| Scroll / Window        | `browser_scroll / _get_window / _set_window`                                                                                |     3 |
| Tabs                   | `browser_tab_list / _new / _switch / _close / _activate`                                                                    |     5 |
| Find                   | `browser_find / _find_all`                                                                                                  |     2 |
| Actions                | `browser_click / _hover / _tap / _type / _press / _key_sequence / _mouse / _set_value / _select_option / _clear / _focus / _scroll_into_view / _upload` |    13 |
| Reads                  | `browser_element_state / _get_links / _search_resources`                                                                    |     3 |
| Snapshots / Export     | `browser_html / _screenshot / _pdf / _save_mhtml`                                                                           |     4 |
| Dialogs                | `browser_handle_dialog`                                                                                                     |     1 |
| Eval                   | `browser_evaluate / _evaluate_main`                                                                                         |     2 |
| Network                | `browser_request`                                                                                                           |     1 |
| Cookies                | `browser_cookies_get / _set / _delete / _clear / _persist`                                                                  |     5 |
| Storage                | `browser_storage_get / _set / _delete / _clear`                                                                             |     4 |
| Downloads              | `browser_download / _set_download_path`                                                                                     |     2 |
| Frames                 | `browser_frame_list / _frame_goto`                                                                                          |     2 |
| Stealth                | `browser_set_stealth_profile / _set_user_agent`                                                                             |     2 |
| Interception (gated)   | `browser_intercept_add_rule / _move_rule / _remove_rule / _list_rules / _clear_rules`                                       |     5 |
| Expect (gated)         | `browser_expect_register / _await / _cancel`                                                                                |     3 |
| Cloudflare (gated)     | `browser_solve_turnstile`                                                                                                   |     1 |
| GPU catalogue          | `browser_gpu_devices`                                                                                                       |     1 |
| Imperva (gated)        | `browser_solve_imperva`                                                                                                     |     1 |
| DataDome (gated)       | `browser_solve_datadome`                                                                                                   |     1 |
| Fetcher (gated)        | `browser_install_chrome`                                                                                                    |     1 |
| Monitor (gated)        | `browser_monitor_start / _read / _stop`                                                                                    |     3 |
| Fingerprint (gated)    | `browser_fingerprint_generate`                                                                                             |     1 |

`browser_gpu_devices` lists the measured GPU device catalogue so an agent can
claim a specific real GPU. Its `renderer` field goes straight into a persona's
`webgl.unmasked_renderer` and selects the capability tier, WebGPU adapter and
vendor by itself — see the
[fingerprint chapter](fingerprint.md#naming-a-gpu-from-the-device-catalogue).

All find / action tools share a `Selector` arg — one-of `css | xpath |
text | text_exact | text_regex | role`, or bs4-like predicate mode (`tag`
+ `attrs: [{ name, op, value, case_insensitive }]`, with `op` one of
`eq | contains | starts_with | ends_with | has | regex`), plus modifiers
`nth / visible_only / timeout_ms / frame_id`. In predicate mode, `text` /
`text_exact` double as `containing_text` / `text_equals` post-filters;
`text_case_insensitive: bool` makes either comparison case-insensitive.
A text selector gives only the innermost elements with the text: the link,
not the table cell around it. To get the cell, add `tag: "td"`.
`AttrPredicate.case_insensitive` does the same for `eq | contains |
starts_with | ends_with`. It is rejected for `has`, which has no value to
fold case on, and for `regex`, whose pattern is made case-insensitive by
wrapping it in a `(?i:…)` group (Chrome 125 or newer; JavaScript rejects a
bare `(?i)` prefix). The same `(?i:…)` group is the only way to make
`text_regex` case-insensitive. `text_regex` is JavaScript `RegExp` syntax
in both modes (so a lookbehind such as `(?<=Total: )\d+` works). A
selector whose css, xpath or regex the page can't run is an error that
quotes the browser's message, rather than `found: false`. `browser_pdf`
and `browser_save_mhtml` return a binary-output shape (`{
byte_len, saved_path? , base64? }`): bytes go to `save_path` on the MCP
host when given, else base64-inline (capped at 5 MiB). The default
build enables `interception` / `expect` / `cloudflare` / `imperva` /
`datadome` / `monitor` / `fetcher` / `tracker-blocking`; `fingerprints`
and `geo` are opt-in.

`browser_html` cuts HTML that is longer than `max_chars` characters (default
40,000), and adds a note that says how many it left out. With `trim: false`,
which asks for the exact markup, longer HTML is an error that gives its
size. The limit bounds only the reply: the whole HTML is still read from
Chrome. On a large site the first 40,000 characters are often mostly `<head>`
and navigation, so pass a `selector` for the part you want, or read the
page's text with `browser_evaluate` and `document.body.innerText`.

A page that shows a JavaScript dialog (`alert`, `confirm` or `prompt`) stands
still until the dialog is answered. The tools don't wait for that. A click or
key press that opens the dialog succeeds and describes it in the `dialog` field
of its result, as do the navigation tools, `browser_status` and
`browser_tab_list`. A tool that needs the page fails at once, with an error
that quotes the dialog's message; so does one whose script opens the dialog,
such as `browser_set_value` on a field whose `change` handler asks something,
although it has had its effect. `browser_handle_dialog` answers the dialog of
the current tab: `accept: true` presses OK (with `prompt_text` for a `prompt`),
`accept: false` presses Cancel. A `beforeunload` dialog ("Leave site?") is
accepted by itself, so that the navigation goes on, unless
`browser_expect_register` was told to answer it. To answer a dialog the
moment it opens, for example so that `browser_evaluate_main` can return what
`confirm()` returned, register `browser_expect_register` with `kind: "dialog"`
and a `dialog_action` first. See [Dialogs](./expect.md#dialogs) for the rules
and their limits.

When a click, a tap or a key press makes the page open a tab (a
`target="_blank"` link, `window.open`), the result describes the new tab in
its `opened_tab` field: the `id`, the `url` (absent if the site hasn't
responded yet, or hasn't sent anything to show), a `dialog` that it shows, and, if the tab has closed again (as
it does when the link is a download), the reason in `closed`. The current tab
stays the same, so call `browser_tab_switch` with that `id` to work with the
new one. The field is absent if the page's script opens the tab only after the
reply (`wait_for_navigation: true` waits for such a tab too), or if the click
was a Ctrl, Shift or middle click, for which Chrome doesn't name the opener:
`browser_tab_list` shows such a tab too. There, a tab's
`opener_id` is the id of the tab whose page opened it. See
[Tabs that a page opens](./multi-tab.md#tabs-that-a-page-opens).

Full JSON Schema for every tool's input + output is captured in
`crates/zendriver-mcp/tests/snapshots/` and changes there require an
explicit `cargo insta accept` — the wire shape is reviewed.

## `browser_open` options

`browser_open` accepts opt-in third-party tracker / fingerprinter blocking:

- `block_trackers: bool` — enable blocking with the curated bundled list.
- `tracker_blocklist` — one of `{ "url": "..." }`, `{ "path": "..." }`, or
  `{ "domains": ["..."] }` to add custom hosts (implicitly enables blocking).
  Requires the default `tracker-blocking` feature.

The stealth-profile override accepts `geo_country` (ISO 3166-1 alpha-2, e.g.
`"DE"`) to derive a coherent `locale` + `Accept-Language`. The field is always
present in the schema but only takes effect when the `geo` feature is enabled.

`browser_open` also accepts:

- `proxy: string` — route the browser through an upstream proxy
  (`scheme://[user:pass@]host:port`); userinfo is auto-split into proxy-auth
  credentials, which every tab answers the proxy's `Fetch.authRequired`
  challenge with (requires the default `interception` feature). A URL that
  doesn't parse fails the call before a browser starts; an empty string
  means no proxy. Always present in the schema.
- `geo_auto: bool` — auto-derive the language (`locale` + `languages`) and
  the timezone from the exit IP via a proxied probe to `ip-api.com` (mirrors
  `proxy` above), instead of naming a country explicitly via `geo_country`.
  Makes at most one outbound request, only at launch, only when `true`.
  Makes none when an earlier launch in this server process, with the same
  `proxy` (or with none) and the same `geo_endpoint`, succeeded in its
  probe less than a minute ago or is still probing; the launch then uses
  that probe's result, which can be a failure if the probe was still
  running. Each
  of the two parts is filled only if nothing else sets it (`persona`, or
  the `locale` / `geo_country` / `timezone` of `browser_stealth_set`): with
  only a locale set, the locale is kept and the timezone is the exit IP's;
  with only a timezone set, the timezone is kept and the language is the exit
  IP's country's; with both set, no request is made. Requires the opt-in
  `geo` feature; always present in the schema (ignored with a logged warning
  on a non-`geo` build).
- `geo_endpoint: string` — override the probe endpoint (default
  `http://ip-api.com/json`); only meaningful with `geo_auto: true`. The probe
  of a custom endpoint goes through `proxy` too, like the default one's.
- `improve_chrome_binary: bool` — launch an improved copy of Chrome, whose
  executable zendriver patched (default `false`): in a headless launch, the
  user agent that shared and service workers read says `Chrome/`, not
  `HeadlessChrome/`. Only Linux's x86-64 Chrome can be improved; elsewhere,
  or for a Chrome build where zendriver doesn't find the place of a patch,
  `browser_open` fails. See
  [An improved Chrome binary](./stealth.md#an-improved-chrome-binary-improve_chrome_binary).
- `input_profile: "native" | "coherent"` — select input-timing realism
  (keyboard/mouse), **independent** of `stealth_profile`. When unset, the
  default follows the resolved stealth profile: a spoofed stealth profile
  (`spoof_macos`/`spoof_linux`/`spoof_windows`) implies `"coherent"`
  (human-paced typing, jittery mouse motion), while `auto`/`native` stealth
  implies `"native"` (zero-overhead, deterministic timing) — mirroring
  `BrowserBuilder::resolved_input_profile()`. Pass `"native"` or
  `"coherent"` explicitly to pin the input timing regardless of the stealth
  setting. Wraps `zendriver::stealth::InputProfile` via
  `BrowserBuilder::input_profile`; the output `input_profile` field always
  echoes the *resolved* value, not the raw request.
- `gpu_backend: "disabled" | "swift_shader" | "native"` — select the GPU
  backend Chrome renders WebGL/WebGPU with (default: `"disabled"`, today's
  historical flags). `"swift_shader"` forces ANGLE's software rasterizer
  explicitly. `"native"` drops `--disable-gpu` and renders on the host's real
  GPU — a fully coherent WebGL/WebGPU surface, but it reports **the host's**
  GPU (no identity control) and requires a usable GPU with no automatic
  fallback: the launch is validated against what Chrome actually initialized,
  and a host without hardware-accelerated WebGL fails outright rather than
  silently serving software rendering. See the
  [GPU backend chapter](gpu-backend.md) for the measured comparison and the
  `--disable-gpu`-alone hang this option exists to avoid.

## `browser_intercept_*` rules

A tab's interception is one ordered list of entries, and the first entry
that fits a paused request decides it ([Interception](./interception.md)
has the full procedure). `browser_intercept_list_rules` shows the current
tab's list in that order: each entry with its `index`, `rule_id`, `origin`
(`agent` for the agent's rules, `browser` for `browser.trackers`, the
tracker blocking of `browser_open`'s `block_trackers` /
`tracker_blocklist`), `pause`, its `pattern` or host set, and `action`.
Every tool that changes the list returns it, read after the change.

`browser_intercept_add_rule` requires a `position`: `"last"`, `"first"`,
`{ "before": rule_id }` or `{ "after": rule_id }`. A rule at `last` comes
after `browser.trackers`, so tracker requests stay blocked whatever the
rule does (but a request the rule sends to a tracker host, with
`redirect` or `modify_request`, isn't checked again); a rule at `first`
decides the tracker requests it fits, so a `continue` or `modify_request`
there sends them. An exception goes ahead
of the rule it excepts: `respond */api/health` placed `{ "before": <the
block */api/* rule> }` answers health checks, and the block takes the rest
of `/api/`.

`browser_intercept_move_rule` and `browser_intercept_remove_rule` take any
entry's `rule_id`, `browser.trackers` included; `browser_intercept_clear_rules`
removes only the agent's rules. A request that its deciding rule fails to
answer (Chrome refused the rule's response, say) is failed rather than
let through.

## `browser_monitor_*` options

`browser_monitor_start` accepts `capture_body_max_bytes: integer` (default
`1048576`, i.e. 1 MiB; `0` means unbounded) alongside `capture_bodies: bool` —
it bounds how much of each HTTP response body is captured per event. A body
over the cap is truncated to a prefix; `browser_monitor_read`'s `http` events
report the truncation via `body_truncated: bool` and `body_full_bytes:
integer` (the full pre-truncation length, regardless of how much was kept).
A body-fetch failure (e.g. Chrome already evicted the response) sets
`body_capture_error: string` instead of silently omitting `body` /
`body_base64` with no explanation.

`browser_monitor_start` also accepts `stream_bodies: bool` (default `false`)
to opt in to incremental body delivery: `browser_monitor_read` then emits
`http_data` chunk events (`request_id` + base64 `chunk_base64`) as each
response streams in, ahead of the completed `http` event for the same
request — correlate them by `request_id`, which `http` events now also carry.
Uses passive CDP `Network.streamResourceContent` (no request interception, no
response pausing) and filters by `url_pattern` like every other event (no
separate filter for streaming). Falls back gracefully to the whole-body path
on Chrome versions that don't support it (roughly pre-124) — the monitor
never errors out over this. See
[Network monitor](./network-monitor.md#streaming-bodies) for the full
mechanism.

`browser_monitor_read` can also return a `delivery_boundary` event: a lagged
subscription, a reconnected, disconnected, or shut-down transport, a
correlation-map eviction, or an undecodable payload on the underlying event
stream, surfaced
explicitly instead of silently dropped. Its `boundary` field is one of
`"lagged"` | `"reconnected"` | `"disconnected"` | `"shutdown"` |
`"correlation_evicted"` | `"decode_failed"` | `"unknown"`, with `generation` /
`missed` / `previous` / `url` populated depending on which. A
`"disconnected"`, `"reconnected"` or `"shutdown"` boundary means the underlying monitor's
correlator task has ended — no further events will ever
be buffered for that handle; call `browser_monitor_start` again for a fresh
one. See [Network monitor](./network-monitor.md#delivery-loss-boundaries) for
the full semantics.

## Stealth

Stealth is on by default (matching the `zendriver` library). Configure
the default fingerprint via `--stealth-profile` at server start; switch
live via `browser_set_stealth_profile` (takes effect on the next
`browser_open`).

## Troubleshooting

- **Logs go to stderr** in stdio mode — stdout is reserved for MCP
  JSON-RPC. Use `--log debug` for verbose CDP-call logging.
- **A tool that fails returns a result with `isError: true`**, a wrong
  argument included. Its text says what went wrong and, where another tool
  can help, names that tool (a missing element suggests a look at the page
  with `browser_html`, say). A call that doesn't reach a tool, such as one
  to an unknown tool, is a JSON-RPC error.
- **HTTP smoke test** binds `127.0.0.1:18765` by convention — if your
  environment has that port taken, set a different port via `--http`.
- **Real-Chrome integration tests** are gated behind cargo feature
  `integration-tests`: run them via
  `cargo test -p zendriver-mcp --features integration-tests`. Append
  `-- --include-ignored` to also run the `#[ignore]`d ones, many of which
  load live sites, and a few of which reproduce open bugs (`known_bug_*`).
