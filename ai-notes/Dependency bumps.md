# Dependency bumps

Done 2026-11-14 (`7f00a5f96` onward) and 2026-12-16.

- `~/.cargo/config.toml` sets `registry.global-min-publish-age = "3 days"`; cargo 1.100 honors it (stable 1.99 ignored it). `rust-version` (1.88) drives the MSRV-aware resolver. So `cargo update --dry-run --verbose` lists what a lockfile update would take and why the rest stays ("requires Rust 1.95", "published 9 hours ago").
- For a major bump, query `https://crates.io/api/v1/crates/NAME/versions` per direct dependency (list them with `cargo metadata --no-deps`); a version with build metadata (`1.2.3+spec-1.1.0`) has a `-` that isn't a pre-release.
- Read each major bump's changelog for changes that still compile: toml 0.9 made `parse::<toml::Value>()` parse a value, not a document; zip 7 made `enclosed_name` re-root absolute names and resolve `..`; axum 0.8 panics on `/:param` routes. Don't call an API "unchanged" without reading its implementation.
- A workspace-wide clippy hides a dev-dependency that a crate needs only for feature unification (tokio-test once enabled tokio's `test-util`). After removing or bumping one, also run `cargo clippy -p CRATE --all-targets [--all-features]`; CI's `cargo test -p zendriver --features geo --lib` would catch it.
- A semver-compatible update can still fail `clippy -D warnings` with a deprecation: rustls 0.23.48 deprecated ring's provider (ring lacks post-quantum key exchange), and the workspace expects that deprecation (see `zendriver::tls`). So run the gates on the lockfile update before committing it, and give such a crate its own commit.
- The public-API check uses `--omit blanket-impls`, so dependency churn doesn't change the baseline.
- The whole gate (fmt, the two clippys of CLAUDE.md, lib and doc tests, then `--features integration-tests` with ~2280 real-Chrome tests) takes about 5 minutes with a warm target dir.

Held back as of 2026-12-16, by the MSRV (raising it is the user's call): sysinfo 0.39+ (Rust 1.95), serial_test 4 (1.93.1), uuid 1.29 and zip 9.9 (1.89).

rmcp is pinned at `=2.2.0`, to match proxybroker-rs, which has since moved to `=3.7.0`. rmcp 3 implements MCP 2026-07-28, which drops sessions (SEP-2567): over HTTP, rmcp 3 serves every request of a client that negotiates 2026-07-28 statelessly, whatever `legacy_session_mode` says. zendriver-mcp's HTTP transport gives each MCP session its own Chrome, so moving to rmcp 3 needs a decision on where a browser's state lives for such clients.
