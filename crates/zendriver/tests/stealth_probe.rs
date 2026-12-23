//! The stealth consistency probe under each stealth profile: the identity a
//! page reads in its main world, a same-origin iframe and a dedicated worker
//! must match each other and the HTTP headers.
//!
//! Fields and sources are listed on [`disagreements`]. A disagreement that
//! is a known, open bug is listed in
//! [`KNOWN_DISAGREEMENTS`](zendriver_testkit::KNOWN_DISAGREEMENTS): the test
//! fails on any disagreement that isn't listed, and on any listed one that's
//! gone (fixed, so delete its row).
//!
//! Linux only: the known disagreements depend on the host OS (a Win32
//! persona on a Linux host leaks Linux).

#![cfg(all(feature = "integration-tests", target_os = "linux"))]
#![allow(clippy::panic)]

use serde_json::{Value, json};
use zendriver::stealth::{Platform, StealthProfile};
use zendriver::{Browser, BrowserBuilder, Persona};
use zendriver_testkit::{
    FixtureServer, PINNED_HARDWARE, PROBE_JS, PROBE_PATH, check_known_disagreements, disagreements,
    eval, launch_for_test, load, wait_loaded,
};

/// Load the probe in a browser launched from `builder`, and check that its
/// disagreements are exactly `profile`'s known ones. Returns the probe's
/// readings (see [`PROBE_JS`]).
async fn check(profile: &str, builder: BrowserBuilder) -> Value {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(builder).await;
    let tab = browser.main_tab();
    load(&tab, &server.url("127.0.0.1", PROBE_PATH)).await;
    let probe = eval(&tab, PROBE_JS).await;
    let found = disagreements(&probe, &server.requests());
    browser.close().await;

    if let Err(mismatch) = check_known_disagreements(profile, &found, &[]) {
        panic!("{mismatch}\nProbe: {probe:#}");
    }
    probe
}

/// A persona's language differs from the one that Chrome starts with, so it
/// shows where the persona's doesn't reach. The override gives it to pages
/// and iframes only: the worker reads Chrome's own list, and its requests
/// carry that list, so a launch has to give Chrome the persona's list too.
#[tokio::test]
async fn probe_agrees_with_a_personas_language() {
    let german: Persona = r#"{"locale": "de-DE"}"#.parse().expect("persona JSON");
    let probe = check("native", Browser::builder().persona_overlay(german)).await;
    // Agreeing on Chrome's own language would be no proof.
    assert_eq!(probe["worker"]["languages"], json!(["de-DE", "de"]));
}

/// `profile` with the page's hardware pinned (see [`PINNED_HARDWARE`]).
fn spoofed(profile: StealthProfile) -> BrowserBuilder {
    let pinned: Persona = PINNED_HARDWARE.parse().expect("persona JSON");
    Browser::builder().stealth(profile).persona_overlay(pinned)
}

#[tokio::test]
async fn probe_agrees_with_stealth_off() {
    check("off", Browser::builder().stealth(StealthProfile::off())).await;
}

#[tokio::test]
async fn probe_agrees_by_default() {
    check("default", Browser::builder()).await;
}

#[tokio::test]
async fn probe_agrees_under_native() {
    check(
        "native",
        Browser::builder().stealth(StealthProfile::native()),
    )
    .await;
}

#[tokio::test]
async fn probe_agrees_under_spoofed() {
    check("spoofed", spoofed(StealthProfile::spoofed())).await;
}

/// A tab that a `target="_blank"` link opens gets the same setup, though
/// Chrome accepts it only once the tab runs.
#[tokio::test]
async fn probe_agrees_in_a_tab_that_a_link_opens() {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(spoofed(StealthProfile::spoofed())).await;
    let main = browser.main_tab();
    load(&main, &server.url("127.0.0.1", "/plain")).await;
    let link = format!("<a id=link href={PROBE_PATH} target=_blank>Probe</a>");
    let link = Value::String(link);
    eval(&main, &format!("document.body.innerHTML = {link}")).await;
    let link = main.find().css("#link").one().await.expect("the link");
    let popup = main.expect_popup();
    link.click().await.expect("a click on the link");
    let tab = popup.await.expect("the link's tab");
    wait_loaded(&tab, &server.url("127.0.0.1", PROBE_PATH)).await;
    let probe = eval(&tab, PROBE_JS).await;
    let found = disagreements(&probe, &server.requests());
    browser.close().await;
    if let Err(mismatch) = check_known_disagreements("spoofed", &found, &[]) {
        panic!("{mismatch}\nProbe: {probe:#}");
    }
}

/// The book's example, and what MCP's `spoof_windows` launches.
///
/// The page's `navigator.platform` is the persona's, also after the
/// cross-process navigation to the probe. Chrome keeps that override in the
/// page's settings, which each DevTools session on the page rewrites with its
/// own after such a navigation, so a second session without the override would
/// bring the host's back.
#[tokio::test]
async fn probe_agrees_under_spoofed_win32() {
    let profile = StealthProfile::spoofed().platform(Platform::Win32);
    let probe = check("spoofed win32", spoofed(profile)).await;
    assert_eq!(probe["main"]["platform"], "Win32");
}
