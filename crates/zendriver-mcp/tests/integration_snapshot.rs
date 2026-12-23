//! `browser_html`, `browser_screenshot`, `browser_evaluate` and
//! `browser_evaluate_main` against a real Chrome.
//!
//! Linux only: `support` finds the server's Chrome by command line.

#![cfg(all(feature = "integration-tests", target_os = "linux"))]
#![allow(clippy::panic)]

mod support;

use base64::Engine as _;
use serde_json::json;
use support::{McpServer, Transport};
use zendriver_testkit::FixtureServer;

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The tools return a page's HTML (whole, and inside one element), its
/// picture, and the values of expressions evaluated in it.
#[tokio::test]
async fn snapshot_and_evaluate_tools_read_a_page() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let url = fixtures.url("127.0.0.1", "/plain?title=Hello");
    server.open_at(json!({}), &url).await;

    let html = server.call("browser_html", json!({})).await;
    let html = html.as_str().expect("browser_html returns text");
    assert!(html.contains(r#"<h1 id="heading">Hello</h1>"#), "{html}");

    let inside_h1 = server
        .call("browser_html", json!({ "selector": { "css": "h1" } }))
        .await;
    assert_eq!(inside_h1, "Hello");

    let shot = server
        .try_call_result("browser_screenshot", json!({}))
        .await
        .expect("browser_screenshot");
    let image = shot
        .content
        .iter()
        .find_map(|c| c.as_image())
        .expect("a screenshot has an image content block");
    assert_eq!(image.mime_type, "image/png");
    let png = base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .expect("the image is base64");
    assert!(png.starts_with(PNG_MAGIC), "{:?}", &png[..png.len().min(8)]);
    assert!(png.len() > 100, "only {} bytes", png.len());
    let metadata = shot.structured_content.expect("structured content");
    assert_eq!(metadata["format"], "png");
    assert_eq!(metadata["byte_len"], json!(png.len()));

    let sum = server
        .call("browser_evaluate", json!({ "expression": "1 + 2" }))
        .await;
    assert_eq!(sum["value"], 3);

    let title = server
        .call(
            "browser_evaluate_main",
            json!({ "expression": "document.title" }),
        )
        .await;
    assert_eq!(title["value"], "Hello");

    server.call("browser_close", json!({})).await;
}

/// `browser_html` and `browser_scroll` read the page where the page's own
/// scripts can't see it: a page that counts the calls of its getters counts
/// none.
#[tokio::test]
async fn a_page_does_not_see_html_and_scroll_reads() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/below-fold"))
        .await;
    let count_reads = "window.reads = [];
        for (const [holder, name] of [[Element.prototype, 'outerHTML'], [window, 'scrollX'],
                                      [window, 'scrollY']]) {
          const own = Object.getOwnPropertyDescriptor(holder, name);
          const get = function () { reads.push(name); return own.get.call(this); };
          Object.defineProperty(holder, name, { ...own, get });
        }
        [document.body.outerHTML, scrollX, scrollY];
        reads.splice(0)";
    let own_reads = server
        .call(
            "browser_evaluate_main",
            json!({ "expression": count_reads }),
        )
        .await;
    assert_eq!(
        own_reads["value"],
        json!(["outerHTML", "scrollX", "scrollY"]),
        "the page's getters don't count"
    );

    server.call("browser_html", json!({})).await;
    let scrolled = server.call("browser_scroll", json!({ "dy": 200 })).await;
    assert!(scrolled["scroll_y"].as_f64() > Some(0.0), "{scrolled}");
    let reads = server
        .call("browser_evaluate_main", json!({ "expression": "reads" }))
        .await;
    assert_eq!(reads["value"], json!([]));
}

/// `browser_html` cuts a page longer than `max_chars` between two characters
/// and says how much is missing. With `trim: false` it refuses instead, since
/// a caller that asks for the exact markup may parse it.
#[tokio::test]
async fn html_over_the_limit_is_cut_or_refused() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/plain"))
        .await;
    // Two bytes per character, so a cut that counts bytes comes too early.
    let fill = "document.body.textContent = 'é'.repeat(60_000); 0";
    server
        .call("browser_evaluate", json!({ "expression": fill }))
        .await;

    let whole = server
        .call("browser_html", json!({ "max_chars": 1_000_000 }))
        .await;
    let whole = whole.as_str().expect("browser_html returns text");
    assert!(whole.ends_with("</html>"), "the page is whole");
    let total = whole.chars().count();

    let cut = server.call("browser_html", json!({})).await;
    let cut = cut.as_str().expect("browser_html returns text");
    let kept: String = whole.chars().take(40_000).collect();
    let marker = cut.strip_prefix(&kept).expect("the page's first part");
    let omitted = format!("{} of {total} characters", total - 40_000);
    assert!(marker.contains(&omitted), "{marker}");
    assert!(marker.contains("`max_chars`"), "{marker}");
    // Claude Code saves a longer reply to a file.
    assert!(cut.chars().count() <= 50_000, "{marker}");

    let exact = server
        .call(
            "browser_html",
            json!({ "trim": false, "max_chars": 1_000_000 }),
        )
        .await;
    let exact = exact.as_str().expect("browser_html returns text");
    assert!(exact.ends_with("</html>"), "the page is whole");
    let refused = server
        .try_call("browser_html", json!({ "trim": false }))
        .await
        .expect_err("exact markup over the limit");
    let size = format!("{} characters", exact.chars().count());
    assert!(refused.contains(&size), "{refused}");
    assert!(refused.contains("`max_chars`"), "{refused}");
}
