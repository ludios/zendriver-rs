//! `zendriver-mcp` driving a real Chrome, over stdio and over HTTP: a
//! browsing round trip works, and no way of stopping the server leaves its
//! Chrome running.
//!
//! Tests named `known_bug_*` reproduce an open bug, named in their
//! `#[ignore]` reason; the fix deletes the `#[ignore]` and the prefix.
//!
//! The server launches Chrome itself, without the `*.test` host mapping, so
//! these load the fixture pages from `127.0.0.1`.
//!
//! Linux only: [`ChromeTree`] finds the server's Chrome by command line,
//! and the shutdown tests send Unix signals.

#![cfg(all(feature = "integration-tests", target_os = "linux"))]
#![allow(clippy::panic)]

mod support;

use std::time::{Duration, Instant};

use rmcp::ServiceError;
use serde_json::{Value, json};
use support::{McpServer, Transport, params};
use zendriver_testkit::{
    ChromeTree, FixtureServer, PROBE_JS, PROBE_PATH, assert_not_before, check_known_disagreements,
    disagreements,
};

/// How long the server gets to exit once told to stop.
const SERVER_EXIT_WITHIN: Duration = Duration::from_secs(10);

/// How long Chrome's processes get to exit once the server has stopped or
/// closed the browser.
const CHROME_EXIT_WITHIN: Duration = Duration::from_secs(10);

/// Panic unless every process of `chrome` exits within
/// [`CHROME_EXIT_WITHIN`]. `after` says what should have made it exit. (The
/// survivors die with the [`McpServer`].)
async fn assert_chrome_exits(chrome: &ChromeTree, after: &str) {
    if let Err(survivors) = chrome.wait_gone(CHROME_EXIT_WITHIN).await {
        panic!(
            "{} Chrome process(es) still running {CHROME_EXIT_WITHIN:?} after {after}:\n  {}",
            survivors.len(),
            survivors.join("\n  "),
        );
    }
}

/// Load a page through `transport`, read it back, and close the browser.
async fn browse_and_close(transport: Transport) {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(transport).await;
    let url = fixtures.url("127.0.0.1", "/plain?title=Hello");
    server.open_at(json!({}), &url).await;
    let title = server
        .call(
            "browser_evaluate",
            json!({ "expression": "document.title" }),
        )
        .await;
    assert_eq!(title["value"], "Hello");

    let mut chrome = server.chrome();
    assert!(chrome.snapshot_by_command_line().await > 1);
    server.call("browser_close", json!({})).await;
    assert_chrome_exits(&chrome, "browser_close").await;
}

#[tokio::test]
async fn browse_and_close_over_stdio() {
    browse_and_close(Transport::Stdio).await;
}

#[tokio::test]
async fn browse_and_close_over_http() {
    browse_and_close(Transport::Http).await;
}

/// A single-selector `text_regex` is a JavaScript `RegExp`: a lookbehind,
/// which Rust's `regex` crate lacks, matches; and a pattern that JavaScript
/// can't parse makes the call return at once an error that quotes
/// JavaScript's `SyntaxError`, instead of waiting out the timeout and
/// reporting `found: false`.
#[tokio::test]
async fn text_regex_is_javascript_syntax() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let url = fixtures.url("127.0.0.1", "/plain?title=Hello");
    server.open_at(json!({}), &url).await;

    let found = server
        .call("browser_find", json!({ "text_regex": "(?<=He)llo" }))
        .await;
    assert_eq!(
        found["element"]["attrs"]["id"], "heading",
        "the match must be /plain's h1, not an ancestor: {found}"
    );

    let started = Instant::now();
    let err = server
        .try_call(
            "browser_find",
            json!({ "text_regex": "(?i)hello", "timeout_ms": 30_000 }),
        )
        .await
        .expect_err("a pattern that JavaScript rejects must fail the call");
    let elapsed = started.elapsed();
    assert!(
        err.contains("regex is probably invalid") && err.contains("Invalid group"),
        "got {err}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "failed after {elapsed:?}, so it polled instead of failing at once"
    );

    let mut chrome = server.chrome();
    chrome.snapshot_by_command_line().await;
    server.call("browser_close", json!({})).await;
    assert_chrome_exits(&chrome, "browser_close").await;
}

/// How a test stops the server.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// Disconnect the client: for stdio, close the server's stdin.
    Disconnect,
    /// Send a signal, e.g. `"TERM"`.
    Signal(&'static str),
}

/// With a page open over `transport`, stop the server by `stop`, and check
/// that the server exits and then its Chrome does too.
async fn chrome_exits_when_server_stops(transport: Transport, stop: Stop) {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(transport).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/plain"))
        .await;
    let mut chrome = server.chrome();
    assert!(chrome.snapshot_by_command_line().await > 1);

    match stop {
        Stop::Disconnect => server.close_stdin().await,
        Stop::Signal(signal) => server.signal(signal),
    }
    let what = format!("{stop:?} over {transport:?}");
    if server.wait_exit(SERVER_EXIT_WITHIN).await.is_none() {
        panic!(
            "server still running {SERVER_EXIT_WITHIN:?} after {what}; its log:\n{}",
            server.stderr()
        );
    }
    assert_chrome_exits(&chrome, &what).await;
}

#[tokio::test]
async fn chrome_exits_when_stdin_closes() {
    chrome_exits_when_server_stops(Transport::Stdio, Stop::Disconnect).await;
}

/// The server closes the browser and exits, though its stdin stays open.
#[tokio::test]
async fn chrome_exits_on_sigterm_over_stdio() {
    chrome_exits_when_server_stops(Transport::Stdio, Stop::Signal("TERM")).await;
}

#[tokio::test]
#[ignore = "known bug, TODO P0 'MCP shutdown leaves Chrome running': Chrome outlives a \
            SIGKILLed server"]
async fn known_bug_chrome_exits_on_sigkill_over_stdio() {
    chrome_exits_when_server_stops(Transport::Stdio, Stop::Signal("KILL")).await;
}

#[tokio::test]
async fn chrome_exits_on_sigterm_over_http() {
    chrome_exits_when_server_stops(Transport::Http, Stop::Signal("TERM")).await;
}

#[tokio::test]
#[ignore = "known bug, TODO P0 'MCP shutdown leaves Chrome running': Chrome outlives a \
            SIGKILLed server"]
async fn known_bug_chrome_exits_on_sigkill_over_http() {
    chrome_exits_when_server_stops(Transport::Http, Stop::Signal("KILL")).await;
}

/// The stealth consistency probe (see `zendriver_testkit::disagreements`)
/// through MCP's `spoof_windows`, which launches what `zendriver`'s
/// `stealth_probe.rs` calls `spoofed win32`: the disagreements are that
/// profile's known ones.
///
/// Leaves out the hardware fields, which disagree here only on some hosts:
/// `browser_open` takes a whole persona, not an overlay, so this can't pin
/// them as `stealth_probe.rs` does.
#[tokio::test]
async fn probe_agrees_under_spoof_windows() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let url = fixtures.url("127.0.0.1", PROBE_PATH);
    server
        .open_at(json!({ "stealth_profile": "spoof_windows" }), &url)
        .await;
    let probe = server
        .call("browser_evaluate_main", json!({ "expression": PROBE_JS }))
        .await;
    let found = disagreements(&probe["value"], &fixtures.requests());

    let chrome = server.chrome();
    server.call("browser_close", json!({})).await;
    assert_chrome_exits(&chrome, "browser_close").await;

    let host_dependent = ["hardwareConcurrency", "deviceMemory"];
    if let Err(mismatch) = check_known_disagreements("spoofed win32", &found, &host_dependent) {
        panic!("{mismatch}");
    }
}

/// `browser_back` and `browser_reload` report the page that they navigated
/// to, once its `load` event has fired (MCP #4).
#[tokio::test]
async fn history_tools_wait_for_the_page_they_reach() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let first = fixtures.url("127.0.0.1", "/plain?title=First");
    server.open_at(json!({}), &first).await;
    let second = fixtures.url("127.0.0.1", "/plain?title=Second");
    server.call("browser_goto", json!({ "url": second })).await;
    let back = server.call("browser_back", json!({})).await;
    assert_eq!(
        (back["url"].as_str(), back["title"].as_str()),
        (Some(first.as_str()), Some("First")),
        "browser_back reported {back}"
    );

    // `fresh=1`: each load of the page asks for the slow resource anew.
    let slow = fixtures.url("127.0.0.1", "/slow-load?fresh=1");
    server.call("browser_goto", json!({ "url": slow })).await;
    let since = fixtures.requests_to("/slow-resource").len();
    server.call("browser_reload", json!({})).await;
    let returned = Instant::now();
    let answered = fixtures
        .last_responded_at_after("/slow-resource", since)
        .expect("browser_reload returned before the page's slow resource was answered");
    assert_not_before(returned, answered, "browser_reload: the slow resource");
}

/// How long a selector tool may look for an element before giving up.
const FIND_WITHIN_MS: u64 = 2000;

/// `.below` also matches a `display: none` button earlier in the page,
/// which the default `visible_only` skips.
#[tokio::test]
async fn click_reaches_a_button_below_the_fold() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/below-fold"))
        .await;
    server
        .call(
            "browser_click",
            json!({ "css": ".below", "timeout_ms": FIND_WITHIN_MS }),
        )
        .await;
    let clicked = server
        .call(
            "browser_evaluate_main",
            json!({ "expression": "window.belowClicked === true" }),
        )
        .await;
    assert_eq!(clicked["value"], true, "the click didn't reach #below");
}

#[tokio::test]
async fn scroll_into_view_finds_an_off_screen_element() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/below-fold"))
        .await;
    server
        .call(
            "browser_scroll_into_view",
            json!({ "css": "#below", "timeout_ms": FIND_WITHIN_MS }),
        )
        .await;
    let visible = server
        .call(
            "browser_evaluate",
            json!({ "expression":
                "document.getElementById('below').getBoundingClientRect().top < innerHeight" }),
        )
        .await;
    assert_eq!(visible["value"], true, "#below is still off screen");
}

/// The names of the cookies in a `browser_cookies_get` result.
fn cookie_names(result: &Value) -> Vec<String> {
    result["cookies"]
        .as_array()
        .expect("a cookies array")
        .iter()
        .map(|c| c["name"].as_str().expect("a cookie name").to_string())
        .collect()
}

#[tokio::test]
async fn cookies_get_by_url_and_delete() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let url = fixtures.url("127.0.0.1", "/plain");
    server.open_at(json!({}), &url).await;
    server
        .call(
            "browser_evaluate_main",
            json!({ "expression": "document.cookie = 'flavour=oat'" }),
        )
        .await;
    let all = server.call("browser_cookies_get", json!({})).await;
    assert_eq!(
        cookie_names(&all),
        ["flavour"],
        "browser_cookies_get without a url"
    );

    let by_url = server
        .call("browser_cookies_get", json!({ "url": url }))
        .await;
    assert_eq!(
        cookie_names(&by_url),
        ["flavour"],
        "browser_cookies_get by url"
    );
    server
        .call(
            "browser_cookies_delete",
            json!({ "name": "flavour", "domain": "127.0.0.1" }),
        )
        .await;
    let left = server.call("browser_cookies_get", json!({})).await;
    assert!(
        cookie_names(&left).is_empty(),
        "browser_cookies_delete left {left}"
    );
}

/// Call `tool` with `arguments`, which lead the tab to `url`, a `/slow-load`
/// page of `fixtures`. Assert that the reply comes once that page has loaded.
async fn assert_replies_after_load(
    fixtures: &FixtureServer,
    server: &McpServer,
    tool: &str,
    arguments: Value,
    url: &str,
) {
    let since = fixtures.requests_to("/slow-resource").len();
    server.call(tool, arguments).await;
    let returned = Instant::now();
    let answered = fixtures
        .last_responded_at_after("/slow-resource", since)
        .unwrap_or_else(|| panic!("{tool} returned before the page's slow resource was answered"));
    assert_not_before(returned, answered, &format!("{tool}: the slow resource"));
    let state = server
        .call(
            "browser_evaluate",
            json!({ "expression": "location.href + ' ' + document.readyState" }),
        )
        .await;
    assert_eq!(state["value"], format!("{url} complete"));
}

/// `browser_click` with `wait_for_navigation` replies once the page the
/// click leads to has loaded.
#[tokio::test]
async fn click_with_wait_for_navigation_waits_for_the_page_it_leads_to() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let start = fixtures.url("127.0.0.1", "/plain?link=/slow-load");
    server.open_at(json!({}), &start).await;
    let click = json!({
        "css": "#link",
        "wait_for_navigation": true,
        "timeout_ms": FIND_WITHIN_MS,
    });
    let url = fixtures.url("127.0.0.1", "/slow-load");
    assert_replies_after_load(&fixtures, &server, "browser_click", click, &url).await;
}

/// `browser_press` with `wait_for_navigation`: Enter submits the form, and
/// the reply comes once the result page has loaded.
#[tokio::test]
async fn press_with_wait_for_navigation_waits_for_the_page_it_leads_to() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/form"))
        .await;
    let lead_to_slow_page = "document.querySelector('#form').action = '/slow-load'";
    server
        .call(
            "browser_evaluate",
            json!({ "expression": lead_to_slow_page }),
        )
        .await;
    server
        .call(
            "browser_type",
            json!({ "css": "#q", "text": "hello", "timeout_ms": FIND_WITHIN_MS }),
        )
        .await;
    let press = json!({
        "css": "#q",
        "key": "Enter",
        "wait_for_navigation": true,
        "timeout_ms": FIND_WITHIN_MS,
    });
    let url = fixtures.url("127.0.0.1", "/slow-load?q=hello");
    assert_replies_after_load(&fixtures, &server, "browser_press", press, &url).await;
}

/// `browser_wait_for_url` after a click: it skips the `/hop` page on the way
/// and reports the page at the URL.
#[tokio::test]
async fn wait_for_url_reports_the_page_at_the_url() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    // The destination is encoded within the hop's URL, so that the pattern
    // can't match the hop.
    let start = fixtures.url(
        "127.0.0.1",
        "/plain?link=/hop%3Fto%3D%252Fplain%253Ftitle%253DFinal",
    );
    server.open_at(json!({}), &start).await;
    server
        .call(
            "browser_click",
            json!({ "css": "#link", "timeout_ms": FIND_WITHIN_MS }),
        )
        .await;
    let reached = server
        .call(
            "browser_wait_for_url",
            json!({ "url_substr": "title=Final" }),
        )
        .await;
    let url = fixtures.url("127.0.0.1", "/plain?title=Final");
    assert_eq!(
        (reached["url"].as_str(), reached["title"].as_str()),
        (Some(url.as_str()), Some("Final")),
        "browser_wait_for_url reported {reached}"
    );
    assert_eq!(
        fixtures.requests_to("/hop").len(),
        1,
        "the hop page was visited"
    );
    let err = server
        .try_call("browser_wait_for_url", json!({}))
        .await
        .expect_err("neither url_substr nor url_regex");
    assert!(err.contains("exactly one"), "{err}");
}

/// The text of the failed result that `tool` answers `arguments` with.
/// Panics if the tool succeeds, or if the failure comes as a JSON-RPC error,
/// which a client may not show to its model.
async fn failure_text(server: &McpServer, tool: &str, arguments: Value) -> String {
    let result = server
        .client()
        .call_tool(params(tool, arguments))
        .await
        .unwrap_or_else(|e| panic!("{tool} answered with a JSON-RPC error: {e}"));
    assert_eq!(result.is_error, Some(true), "{tool} succeeded: {result:?}");
    let [block] = &result.content[..] else {
        panic!("{tool}: not one content block: {result:?}");
    };
    block.as_text().expect("a text block").text.clone()
}

/// A tool's failure, a wrong argument included, is a result whose text says
/// what went wrong. A call to a tool that doesn't exist is a JSON-RPC error.
#[tokio::test]
async fn a_failed_tool_call_is_a_result_that_says_what_went_wrong() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    let not_open = failure_text(&server, "browser_html", json!({})).await;
    assert!(not_open.contains("`browser_open`"), "{not_open}");

    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/form"))
        .await;
    let missing = json!({ "css": "#absent", "timeout_ms": 0 });
    let failures = [
        ("browser_click", missing.clone(), "#absent"),
        (
            "browser_press",
            json!({ "css": "#q", "key": "Entr" }),
            "Unknown key `Entr`",
        ),
        (
            "browser_find",
            json!({ "css": "#q[" }),
            "is not a valid selector",
        ),
        (
            "browser_evaluate",
            json!({ "expression": "nowhere.x" }),
            "nowhere is not defined",
        ),
        ("browser_click", json!({ "ccs": "#q" }), "unknown field"),
    ];
    for (tool, arguments, says) in failures {
        let text = failure_text(&server, tool, arguments.clone()).await;
        assert!(text.contains(says), "{tool} {arguments}: {text}");
    }

    // For these two, a missing element is an answer.
    let found = server.call("browser_find", missing.clone()).await;
    assert_eq!(found, json!({ "found": false }));
    let state = server.call("browser_element_state", missing).await;
    assert_eq!(state, json!({ "exists": false }));

    let unknown = params("browser_no_such_tool", json!({}));
    let unknown = server.client().call_tool(unknown).await;
    assert!(
        matches!(unknown, Err(ServiceError::McpError(_))),
        "{unknown:?}"
    );
}

/// The value of `expression` in the page that `server` shows.
async fn evaluate(server: &McpServer, expression: &str) -> Value {
    let reply = server
        .call("browser_evaluate", json!({ "expression": expression }))
        .await;
    reply["value"].clone()
}

/// The typing tools put the whole text into the field, emoji of several code
/// points included.
#[tokio::test]
async fn the_typing_tools_type_the_whole_text() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/controls"))
        .await;
    let text = "Ada 👩‍💻🇯🇵👍🏽 é";
    let field = "document.querySelector('#name').value";
    let calls = [
        ("browser_type", json!({ "css": "#name", "text": text })),
        (
            "browser_type",
            json!({ "css": "#name", "text": text, "clear_first": true }),
        ),
        (
            "browser_key_sequence",
            json!({
                "css": "#name",
                "sequence": [{ "key": "a", "modifiers": ["ctrl"] }, { "text": text }],
            }),
        ),
    ];
    for (tool, arguments) in calls {
        server.call(tool, arguments).await;
        assert_eq!(evaluate(&server, field).await, text, "{tool}");
        evaluate(&server, &format!("{field} += ' and more'")).await;
    }
}

/// `browser_type` fails on an element that can't take text, and the text
/// doesn't go to the field that had the focus.
#[tokio::test]
async fn typing_into_an_element_that_takes_no_text_fails() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/controls"))
        .await;
    evaluate(
        &server,
        "document.body.append(Object.assign(document.createElement('div'), \
         { id: 'plain', textContent: 'Plain' })); \
         notes.readOnly = true; document.querySelector('#name').focus()",
    )
    .await;

    for (css, says) in [
        ("#plain", "doesn't take the focus"),
        ("#notes", "read-only"),
        ("#agree", "ignores text"),
    ] {
        for clear_first in [false, true] {
            let arguments = json!({ "css": css, "text": " x", "clear_first": clear_first });
            let text = failure_text(&server, "browser_type", arguments).await;
            assert!(text.contains(says), "{css}: {text}");
        }
    }
    let fields = "[document.querySelector('#name').value, notes.value, agree.checked]";
    assert_eq!(
        evaluate(&server, fields).await,
        json!(["", "Some notes", false])
    );
}

/// `browser_select_option` chooses by value or by label, and one that doesn't
/// exist is an error that names the others.
#[tokio::test]
async fn select_option_chooses_by_value_or_label() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/controls"))
        .await;
    for (wanted, value) in [("cherry", "cherry"), ("Apple", "apple")] {
        let arguments = json!({ "css": "#fruit", "values": [wanted] });
        server.call("browser_select_option", arguments).await;
        assert_eq!(evaluate(&server, "fruit.value").await, value);
    }
    let arguments = json!({ "css": "#fruit", "values": ["Durian"] });
    let text = failure_text(&server, "browser_select_option", arguments).await;
    assert!(
        text.contains("Durian") && text.contains("Banana"),
        "the text must name the options: {text}"
    );
    assert_eq!(evaluate(&server, "fruit.value").await, "apple");
}

/// A click on a text goes to the link that has it, not to the middle of the
/// wide table cell around that.
#[tokio::test]
async fn click_by_text_follows_the_link_in_a_table_cell() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/table-link"))
        .await;
    let all = server
        .call("browser_find_all", json!({ "text_exact": "README.md" }))
        .await;
    let ids: Vec<&Value> = all["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .map(|element| &element["attrs"]["id"])
        .collect();
    assert_eq!(ids, ["readme-link"]);

    let click = json!({ "text_exact": "README.md", "wait_for_navigation": true });
    server.call("browser_click", click).await;
    assert_eq!(evaluate(&server, "document.title").await, "README");
}

/// When no page comes, the error of `wait_for_navigation` says that the input
/// was sent, so that the agent doesn't send a form twice.
#[tokio::test]
async fn a_wait_for_a_page_that_never_comes_says_that_the_input_was_sent() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/controls"))
        .await;
    for (tool, mut arguments) in [
        ("browser_click", json!({ "css": "#agree" })),
        ("browser_press", json!({ "css": "#name", "key": "Enter" })),
    ] {
        arguments["wait_for_navigation"] = json!(true);
        arguments["navigation_timeout_ms"] = json!(200);
        let text = failure_text(&server, tool, arguments).await;
        assert!(text.contains("was sent"), "{tool}: {text}");
        assert!(text.contains("200ms"), "{tool}: {text}");
    }
    assert_eq!(evaluate(&server, "agree.checked").await, true);
}

/// `browser_expect_await` says how long it waited for an expectation that
/// nothing met.
#[cfg(feature = "expect")]
#[tokio::test]
async fn an_expectation_that_nothing_meets_fails_after_its_timeout() {
    let fixtures = FixtureServer::start().await;
    let mut server = McpServer::start(Transport::Stdio).await;
    server
        .open_at(json!({}), &fixtures.url("127.0.0.1", "/plain"))
        .await;
    let expectation = server
        .call("browser_expect_register", json!({ "kind": "dialog" }))
        .await;
    let id = &expectation["expectation_id"];
    let arguments = json!({ "expectation_id": id, "timeout_ms": 50 });
    let text = failure_text(&server, "browser_expect_await", arguments).await;
    assert!(text.contains("50ms"), "{text}");
}
