# zendriver-rs — project instructions

For guidance on how to program and make commits, @AGENTS.md takes precedence over anything here.

## Before every push (REQUIRED)

This repo doesn't run CI, so nothing else checks the formatting, the lints or
the tests. AGENTS.md has the commands for the tests. Run these and fix what they
find **before** pushing:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --locked --fix --allow-dirty --allow-staged
```

Then confirm that both gates pass:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

- `clippy --fix` auto-applies machine-applicable lints; review the diff, then
  hand-fix anything `--fix` couldn't.

These build **default features** only. If you touched feature-gated code
(`interception` / `expect` / `monitor` / `cloudflare` / `imperva` / `datadome` /
`fetcher` / `geo` / `tracker-blocking` / `fingerprints`), or the real-Chrome
tests, also run:

```bash
cargo clippy -p zendriver --all-features --all-targets --locked -- -D warnings
cargo clippy -p zendriver-mcp --all-features --all-targets --locked -- -D warnings
cargo test -p zendriver --features geo --lib --locked
```

For the `zendriver-fetch` CLI (the fetcher's `cli` feature):

```bash
cargo clippy -p zendriver-fetcher --all-targets --features cli --locked -- -D warnings
cargo test -p zendriver-fetcher --bins --features cli --locked
```

`cargo test` skips the `#[ignore]`d tests. Most of them launch Chrome, and a few
need the internet. If you touched what they cover, run them too:

```bash
cargo test --workspace --features integration-tests,zendriver-mcp/fingerprints --locked --no-fail-fast -- \
    --ignored --skip known_bug_ --skip swiftshader_tier_matches_recorded_baseline \
    --skip a_held_handle_stops_tracking_after_the_rename_swap
```

The last two skipped tests fail for known reasons (2026-12-23): TODO.md explains
the first, and the second's `#[ignore]` says why.

## Schema snapshots (zendriver-mcp)

After changing any MCP tool input/output type, regenerate + accept the `insta`
JSON-schema snapshots and ensure none stay pending:

```bash
cargo test -p zendriver-mcp --test schema_snapshots --all-features --locked
cargo insta accept --all
```

Commit the updated `crates/zendriver-mcp/tests/snapshots/*.snap` — the wire
shape is reviewed.

## MCP coverage (REQUIRED before finishing a PR)

`zendriver-mcp` must track the `zendriver` surface as closely as practical:
every user-facing capability should be reachable through an MCP tool. So
**any PR that adds or changes a public API MUST be validated against
`zendriver-mcp`** before it is finished — add/extend the corresponding tool,
or consciously record why the API is out of scope.

For each new or changed public item in a PR (a `BrowserBuilder` option, a
`Tab`/`Frame`/`Element` method, a new type or feature):

- Ask: is it reachable via a tool under `crates/zendriver-mcp/src/tools/`? If
  it should be and isn't, add/extend the tool (then run the schema-snapshot
  step above for the I/O change).
- If it is **deliberately not exposed**, record it in
  `crates/zendriver-mcp/mcp-coverage-ledger.toml` with an `excluded = "<reason>"`
  entry (otherwise add `covered = "<tool-name>"`). Legitimate non-goals:
  APIs that don't fit a request/response tool
  (e.g. a `Stream`-returning subscription like `tab.monitor()`), internal
  `pub(crate)` items, or purely-Rust ergonomics with no agent-facing value.

Treat a public API with no MCP tool and no ledger entry as a coverage gap to
close. `tests/public_api.rs` enforces this: it diffs the current `zendriver`
public API against `public-api-baseline.txt` and fails if any new item is missing
from the ledger. Run it yourself (needs `cargo-public-api` v0.52.0, and the nightly that the test
names in `TOOLCHAIN`):

```bash
cargo test -p zendriver-mcp --features public-api-check --test public_api --locked
```

If you intentionally changed the public API, regenerate the baseline:

```bash
cargo +nightly-2026-06-10 public-api -p zendriver --all-features --omit blanket-impls > crates/zendriver-mcp/public-api-baseline.txt
```

## Documentation sync (REQUIRED before finishing a PR)

Three doc surfaces must stay in sync with the public API. Any PR that adds or
changes a user-facing capability MUST update **all three** (or consciously note
why a surface doesn't apply) before it is finished:

1. **READMEs** (`README.md` + `crates/zendriver-mcp/README.md`) — feature
   matrix, install examples, the MCP tool count, and the "what agents get"
   bullets. The tool count appears verbatim in several places — grep for the
   old number and replace every hit.
2. **Rustdocs** — doc comments on every new/changed public item (`BrowserBuilder`
   option, `Tab`/`Frame`/`Element` method, new type, feature flag). These render
   on docs.rs, so keep examples `no_run`-compilable.
3. **The mdBook** (`docs/book/src/`) — add or extend the relevant chapter
   (a new `BrowserBuilder` option → its feature's chapter; a new MCP tool →
   `mcp.md`, including the tool count + category table). Confirm it still builds:
   `mdbook build docs/book`.

The published MCP tool count = tools compiled with the default features
(`cargo install zendriver-mcp`); `--all-features` adds the opt-in
`fingerprints` / `geo` tools. Treat a shipped behavior change with a stale
README / rustdoc / book as an incomplete PR — same bar as the MCP coverage
check above.

## Workspace layout

9-crate workspace (`edition = 2024`, MSRV 1.95). Roles:

| Crate | Role |
|-------|------|
| `zendriver` | Core: async browser automation over the Chrome DevTools Protocol. The public API everything extends. |
| `zendriver-transport` | Internal WebSocket + CDP routing actor (plumbing). |
| `zendriver-stealth` | Anti-detection patches + personas. |
| `zendriver-fingerprints` | Real-device persona sources (pool + generative). |
| `zendriver-interception` | Network interception via the `Fetch.*` CDP domain. |
| `zendriver-cloudflare` | Cloudflare Turnstile bypass. |
| `zendriver-imperva` | Imperva WAF / Incapsula bypass. |
| `zendriver-fetcher` | Chromium binary downloader (Chrome for Testing / ungoogled-chromium / snapshots), plus the `zendriver-fetch` CLI behind the non-default `cli` feature. |
| `zendriver-mcp` | MCP server exposing the `zendriver` surface as agent tools (see MCP coverage above). |

Capability crates are wired into `zendriver` behind features (`interception` /
`cloudflare` / `imperva` / `datadome` / `fetcher` / `expect` / `monitor` /
`geo` / `tracker-blocking`), which `zendriver-mcp` re-exposes behind matching
MCP features (plus `fingerprints`).

Real-Chrome tests share their fixtures through `zendriver-testkit`
(unpublished, dev-only): `FixtureServer` (canned local pages, with `a.test` /
`b.test` as two sites), `launch_for_test` (headless, captured logs, and a
check on close that Chrome's whole process tree exited), timing helpers, and
the stealth consistency probe. Prefer it to a hand-rolled
`Browser::builder()` + `MockServer`. In `zendriver-mcp`, `tests/support/`
drives the built server over stdio or HTTP and cleans up its Chrome; newer
real-Chrome tests use it.

A real-Chrome test that reproduces an open bug is named `known_bug_*` and
`#[ignore]`d, with the bug in the reason; the fix deletes both. The stealth
tests list known-broken cases in a table instead (`KNOWN_DISAGREEMENTS` in
`zendriver-testkit`'s `probe.rs`, `KNOWN_BUGS` in `stealth_conformance.rs`),
and fail when a listed case starts passing.
