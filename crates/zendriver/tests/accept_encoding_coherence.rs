//! Real-Chrome probe documenting that `Accept-Encoding` is **not** correctable
//! over CDP: Chrome's network service owns the header. A stealth profile that
//! pins a pre-`zstd` Chrome major (120) on a `zstd`-capable binary (>=123) still
//! advertises `zstd` on the wire — the Accept-Encoding-vs-User-Agent mismatch
//! that `zendriver_stealth` only *warns* about (it cannot fix it).
//!
//! Verified the negative result against Chrome 148:
//!   - `Network.setExtraHTTPHeaders` for `Accept-Encoding` is silently dropped.
//!   - `--disable-features=ZstdContentEncoding` is inert on current builds.
//!
//! See `docs/superpowers/specs/2026-06-02-header-coherence-design.md`.
//!
//! Needs a real Chrome **>= 123**.

#![cfg(feature = "integration-tests")]

use zendriver::Browser;
use zendriver::stealth::StealthProfile;
use zendriver_testkit::{FixtureServer, launch_for_test, load};

/// With a forced claimed-major skew (claim Chrome 120 on a >=123 binary), the
/// navigation request STILL advertises the binary's encodings (`zstd` present) —
/// proving the header is binary-controlled and the stealth layer is right to
/// only warn. Exactly one `Accept-Encoding` header (no duplication) is asserted
/// to rule out any accidental append.
#[tokio::test]
async fn pinned_chrome_major_leaks_binary_accept_encoding() {
    let server = FixtureServer::start().await;
    // Claim Chrome 120 (pre-`zstd`). On a real >=123 binary this is a skew the
    // stealth layer warns about but cannot correct.
    let profile = StealthProfile::spoofed().chrome_full_version("120.0.6099.234");
    let browser = launch_for_test(Browser::builder().stealth(profile)).await;
    // Over plain HTTP, Chrome offers `br` and `zstd` only to a loopback host.
    let url = server.url("127.0.0.1", "/plain");
    load(&browser.main_tab(), &url).await;

    let requests = server.requests_to("/plain");
    assert_eq!(requests.len(), 1, "{requests:?}");
    let user_agent = requests[0].header("user-agent").expect("a User-Agent");
    assert!(user_agent.contains("Chrome/120."), "{user_agent}");
    let encodings: Vec<_> = requests[0]
        .headers
        .get_all("accept-encoding")
        .iter()
        .collect();
    // Exactly one Accept-Encoding header — the binary's, undisturbed.
    assert_eq!(encodings.len(), 1, "{encodings:?}");
    let encoding = encodings[0].to_str().expect("an ASCII header");
    assert!(
        encoding.contains("zstd"),
        "expected the >=123 binary to leak `zstd` despite the claimed major; \
         got {encoding:?} (is this Chrome older than 123?)",
    );
    browser.close().await;
}
