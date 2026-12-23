//! `browser_find`, `browser_find_all` and `browser_element_state` against a
//! real Chrome.
//!
//! Linux only: `support` finds the server's Chrome by command line.

#![cfg(all(feature = "integration-tests", target_os = "linux"))]
#![allow(clippy::panic)]

mod support;

use serde_json::{Value, json};
use support::{McpServer, Transport};
use zendriver_testkit::FixtureServer;

/// The three tools describe the elements of a page, and `browser_find`
/// reports a missing element as `found: false`, not as an error.
#[tokio::test]
async fn find_tools_describe_the_elements_of_a_page() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let url = fixtures.url("127.0.0.1", "/plain?title=Hello");
    server.open_at(json!({}), &url).await;

    let found = server.call("browser_find", json!({ "css": "h1" })).await;
    assert_eq!(found["found"], true, "{found}");
    assert_eq!(found["element"]["tag"], "h1", "{found}");
    assert_eq!(found["element"]["text_snippet"], "Hello", "{found}");

    let all = server
        .call("browser_find_all", json!({ "css": "p, a" }))
        .await;
    let elements = all["elements"].as_array().expect("elements is an array");
    let ids: Vec<&Value> = elements.iter().map(|e| &e["attrs"]["id"]).collect();
    assert_eq!(ids, ["host", "link"], "{all}");

    let state = server
        .call(
            "browser_element_state",
            json!({ "css": "h1", "include": "text_attrs" }),
        )
        .await;
    assert_eq!(state["exists"], true, "{state}");
    assert_eq!(state["text"], "Hello", "{state}");
    assert_eq!(state["inner_html"], "Hello", "{state}");
    assert_eq!(state["outer_html"], r#"<h1 id="heading">Hello</h1>"#);
    assert_eq!(state["attrs"]["id"], "heading", "{state}");
    // `text_attrs` leaves out what the other presets report.
    for field in ["visible", "enabled", "bounding_box", "bounding_box_page"] {
        assert!(state.get(field).is_none(), "{field} in {state}");
    }

    let missing = server
        .call(
            "browser_find",
            json!({ "css": "#definitely-not-here", "timeout_ms": 250 }),
        )
        .await;
    assert_eq!(missing["found"], false, "{missing}");

    server.call("browser_close", json!({})).await;
}
