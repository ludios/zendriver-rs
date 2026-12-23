//! JavaScript dialogs through the tools, against real Chrome: a result names
//! the open dialog, `browser_handle_dialog` answers it, and a call never hangs.
//!
//! All but the last test also run in a build without the `expect` feature:
//!
//! ```bash
//! cargo test -p zendriver-mcp --no-default-features --features integration-tests --test dialogs
//! ```

#![cfg(all(feature = "integration-tests", target_os = "linux"))]
#![allow(clippy::panic)]

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::{McpServer, Transport};
use zendriver_testkit::{FixtureServer, assert_eventually};

/// Start a server whose browser shows `path` of `fixtures`.
async fn open(fixtures: &FixtureServer, path: &str) -> McpServer {
    let mut server = McpServer::start(Transport::Stdio).await;
    server.open(json!({})).await;
    let url = fixtures.url("127.0.0.1", path);
    call(&server, "browser_goto", json!({ "url": url })).await;
    server
}

/// Call `tool` with `arguments`. It must answer soon: a call that waits for a
/// dialog that nobody answers takes three minutes to fail.
async fn try_call(server: &McpServer, tool: &str, arguments: Value) -> Result<Value, String> {
    tokio::time::timeout(Duration::from_secs(10), server.try_call(tool, arguments))
        .await
        .unwrap_or_else(|_| panic!("{tool} hangs"))
}

/// [`try_call`], panicking on an error.
async fn call(server: &McpServer, tool: &str, arguments: Value) -> Value {
    try_call(server, tool, arguments)
        .await
        .unwrap_or_else(|e| panic!("{tool}: {e}"))
}

/// What the page shows as the answer to its last dialog, as JSON.
async fn answer(server: &McpServer) -> String {
    let expression = "document.getElementById('answer').textContent";
    let reply = call(
        server,
        "browser_evaluate",
        json!({ "expression": expression }),
    )
    .await;
    reply["value"].as_str().expect("a string").to_owned()
}

#[tokio::test]
async fn an_action_reports_the_dialog_that_it_opens_and_the_tool_answers_it() {
    let fixtures = FixtureServer::start().await;
    let server = open(&fixtures, "/dialogs").await;
    let alert = json!({ "dialog_type": "alert", "message": "Saved" });
    let confirm = json!({ "dialog_type": "confirm", "message": "Delete it?" });
    let prompt = json!({
        "dialog_type": "prompt", "message": "Your name?", "default_prompt": "Anonymous",
    });
    // The action, the dialog it opens, the answer, and what the page then
    // sees.
    for (tool, arguments, dialog, input, seen) in [
        (
            "browser_click",
            json!({ "css": "#alert" }),
            &alert,
            json!({ "accept": true }),
            r#""closed""#,
        ),
        (
            "browser_click",
            json!({ "css": "#confirm", "wait_for_navigation": true }),
            &confirm,
            json!({ "accept": true }),
            "true",
        ),
        (
            "browser_press",
            json!({ "css": "#confirm", "key": "Enter", "wait_for_navigation": true }),
            &confirm,
            json!({ "accept": false }),
            "false",
        ),
        (
            "browser_click",
            json!({ "css": "#prompt" }),
            &prompt,
            json!({ "accept": true, "prompt_text": "Alice" }),
            r#""Alice""#,
        ),
        (
            "browser_click",
            json!({ "css": "#prompt" }),
            &prompt,
            json!({ "accept": true }),
            r#""Anonymous""#,
        ),
        (
            "browser_click",
            json!({ "css": "#prompt" }),
            &prompt,
            json!({ "accept": false }),
            "null",
        ),
    ] {
        let done = call(&server, tool, arguments).await;
        assert_eq!(done, json!({ "ok": true, "dialog": dialog }), "{tool}");

        let status = call(&server, "browser_status", json!({})).await;
        assert_eq!(status["current_tab"]["title"], "Dialogs");
        assert_eq!(&status["current_tab"]["dialog"], dialog);
        for tool in ["browser_html", "browser_screenshot"] {
            let error = try_call(&server, tool, json!({}))
                .await
                .expect_err("the page stands still");
            let message = dialog["message"].as_str().expect("a message");
            assert!(error.contains(message), "{tool}: {error}");
            assert!(error.contains("`browser_handle_dialog`"), "{tool}: {error}");
        }

        let answered = call(&server, "browser_handle_dialog", input).await;
        assert_eq!(answered, json!({ "handled": dialog }));
        assert_eq!(answer(&server).await, seen);
    }
    let error = try_call(&server, "browser_handle_dialog", json!({ "accept": true }))
        .await
        .expect_err("no dialog is open");
    assert!(
        error.contains("doesn't show a JavaScript dialog"),
        "{error}"
    );
}

/// The page opens a dialog while it loads, and two in a row from a timer.
#[tokio::test]
async fn dialogs_that_no_action_opened_are_reported_too() {
    let fixtures = FixtureServer::start().await;
    let server = open(&fixtures, "/plain").await;
    let url = fixtures.url("127.0.0.1", "/dialogs?during_load=1");
    let frames = call(&server, "browser_frame_list", json!({})).await;
    let frame = &frames["frames"][0]["id"];
    let loading = json!({ "dialog_type": "alert", "message": "Loading" });
    let accept = json!({ "accept": true });
    for (tool, arguments) in [
        ("browser_goto", json!({ "url": url })),
        ("browser_goto", json!({ "url": url, "wait_for": "idle" })),
        (
            "browser_frame_goto",
            json!({ "url": url, "frame_id": frame }),
        ),
    ] {
        let reached = call(&server, tool, arguments).await;
        assert_eq!(reached["dialog"], loading, "{tool}");
        call(&server, "browser_handle_dialog", accept.clone()).await;
        call(&server, "browser_wait_for_load", json!({})).await;
    }

    let two = "void setTimeout(() => { alert('One'); alert('Two'); show('both'); })";
    call(
        &server,
        "browser_evaluate_main",
        json!({ "expression": two }),
    )
    .await;
    assert_eventually(Duration::from_secs(5), "a dialog opens", || async {
        let tabs = call(&server, "browser_tab_list", json!({})).await;
        tabs["tabs"][0]["dialog"]["message"] == "One"
    })
    .await;
    let answered = call(&server, "browser_handle_dialog", accept.clone()).await;
    assert_eq!(answered["handled"]["message"], "One");
    assert_eq!(answered["dialog"]["message"], "Two");
    call(&server, "browser_handle_dialog", accept).await;
    assert_eq!(answer(&server).await, r#""both""#);
}

#[tokio::test]
async fn a_page_that_asks_before_it_is_left_is_left() {
    let fixtures = FixtureServer::start().await;
    let server = open(&fixtures, "/dialogs").await;
    call(&server, "browser_click", json!({ "css": "#guard" })).await;
    let url = fixtures.url("127.0.0.1", "/plain");
    let reached = call(&server, "browser_goto", json!({ "url": url })).await;
    assert_eq!(reached, json!({ "url": url, "title": "Plain" }));
}

/// With `dialog_action`, an expectation answers the dialog as soon as it
/// opens, a prompt with its default text; without, `browser_handle_dialog`
/// does.
#[cfg(feature = "expect")]
#[tokio::test]
async fn an_expectation_answers_a_dialog_only_if_told_to() {
    let fixtures = FixtureServer::start().await;
    let server = open(&fixtures, "/dialogs").await;
    let register = async |arguments: Value| {
        let registered = call(&server, "browser_expect_register", arguments).await;
        json!({ "expectation_id": registered["expectation_id"] })
    };

    let expectation = register(json!({ "kind": "dialog", "dialog_action": "accept" })).await;
    let confirm = json!({ "expression": "confirm('Sure?')" });
    let sure = call(&server, "browser_evaluate_main", confirm).await;
    assert_eq!(sure["value"], true);
    let matched = call(&server, "browser_expect_await", expectation).await;
    assert_eq!(matched["event"]["dialog_type"], "confirm");
    assert_eq!(matched["event"]["driven"], "accept");

    let click = json!({ "css": "#prompt" });
    let expectation = register(json!({ "kind": "dialog", "dialog_action": "accept" })).await;
    call(&server, "browser_click", click).await;
    call(&server, "browser_expect_await", expectation).await;
    assert_eq!(answer(&server).await, r#""Anonymous""#);

    let expectation = register(json!({ "kind": "dialog" })).await;
    let press = json!({ "css": "#prompt", "key": "Enter" });
    let pressed = call(&server, "browser_press", press).await;
    assert_eq!(pressed["dialog"]["message"], "Your name?");
    let matched = call(&server, "browser_expect_await", expectation).await;
    assert_eq!(matched["event"]["message"], "Your name?");
    let bob = json!({ "accept": true, "prompt_text": "Bob" });
    call(&server, "browser_handle_dialog", bob).await;
    assert_eq!(answer(&server).await, r#""Bob""#);

    // A page may open a dialog when it gets a response whose body the
    // expectation is to fetch.
    let matcher = json!({ "url_substr": "/plain" });
    let response = json!({ "kind": "response", "matcher": matcher, "fetch_body": true });
    let expectation = register(response).await;
    let script = "void fetch('/plain').then(r => r.text()).then(() => alert('Got it'))";
    let script = json!({ "expression": script });
    call(&server, "browser_evaluate_main", script).await;
    let alert = register(json!({ "kind": "dialog" })).await;
    let shown = call(&server, "browser_expect_await", alert).await;
    assert_eq!(shown["event"]["message"], "Got it");
    let accept = json!({ "accept": true });
    call(&server, "browser_handle_dialog", accept).await;
    let matched = call(&server, "browser_expect_await", expectation).await;
    assert!(matched["event"]["body_len"].as_u64() > Some(0));
}
