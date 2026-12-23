//! Tabs that a page opens, through the tools, against real Chrome: the result
//! of the action names the new tab, and the agent can work in it.

#![cfg(all(feature = "integration-tests", target_os = "linux"))]
#![allow(clippy::panic)]

mod support;

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::{McpServer, Transport};
use zendriver_testkit::FixtureServer;
use zendriver_testkit::axum::Router;
use zendriver_testkit::axum::response::Html;
use zendriver_testkit::axum::routing::get;

/// The fixture server, plus `/silent`, whose site never responds, and
/// `/alerts`, whose page shows an alert.
async fn start_fixtures() -> FixtureServer {
    let alerts = Html("<!doctype html><script>alert('Hello')</script>");
    let routes = Router::new()
        .route("/silent", get(std::future::pending::<&'static str>))
        .route("/alerts", get(move || async move { alerts }));
    FixtureServer::start_with(routes).await
}

/// Start a server whose browser shows `/plain` of `fixtures`.
async fn open(fixtures: &FixtureServer) -> McpServer {
    let mut server = McpServer::start(Transport::Stdio).await;
    let url = fixtures.url("127.0.0.1", "/plain");
    server.open_at(json!({}), &url).await;
    server
}

/// Make the page of the current tab consist of `markup`.
async fn show(server: &McpServer, markup: &str) {
    let expression = format!("document.body.innerHTML = {}", json!(markup));
    server
        .call("browser_evaluate", json!({ "expression": expression }))
        .await;
}

/// The value of `expression` in the page of the current tab.
async fn evaluate(server: &McpServer, expression: &str) -> Value {
    let reply = server
        .call("browser_evaluate", json!({ "expression": expression }))
        .await;
    reply["value"].clone()
}

/// The tab that `result`, the result of an action, says the page opened.
fn opened(result: &Value) -> &Value {
    let tab = &result["opened_tab"];
    assert!(tab["id"].is_string(), "{result} doesn't name a new tab");
    tab
}

/// The id of the only tab that isn't the current one.
async fn id_of_the_other_tab(server: &McpServer) -> String {
    let listed = server.call("browser_tab_list", json!({})).await;
    let tabs = listed["tabs"].as_array().expect("tabs");
    let mut others = tabs.iter().filter(|tab| tab["is_current"] == false);
    let (Some(tab), None) = (others.next(), others.next()) else {
        panic!("{listed} doesn't have exactly one other tab");
    };
    tab["id"].as_str().expect("an id").to_owned()
}

/// Every tool that can make a page open a tab names the tab, which isn't the
/// current one until the agent switches to it.
#[tokio::test]
async fn an_action_names_the_tab_that_it_opens() {
    const LINK: &str = "<a id=open href='/plain?title=New' target=_blank>link</a>";
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    let first = server.call("browser_status", json!({})).await["current_tab"]["id"].clone();
    // A viewport position on the link.
    show(&server, LINK).await;
    let middle = "(() => { const r = document.querySelector('#open').getBoundingClientRect(); \
                  return { x: r.x + r.width / 2, y: r.y + r.height / 2 } })()";
    let at = evaluate(&server, middle).await;
    for (tool, arguments) in [
        ("browser_click", json!({ "css": "#open" })),
        ("browser_tap", json!({ "css": "#open" })),
        ("browser_press", json!({ "css": "#open", "key": "Enter" })),
        (
            "browser_key_sequence",
            json!({ "css": "#open", "sequence": [{ "key": "Enter" }] }),
        ),
        (
            "browser_mouse",
            json!({ "action": "click", "x": at["x"], "y": at["y"] }),
        ),
    ] {
        let result = server.call(tool, arguments).await;
        let id = &opened(&result)["id"];
        assert_eq!(opened(&result).get("closed"), None, "{tool}: {result}");

        let listed = server.call("browser_tab_list", json!({})).await;
        let tabs = listed["tabs"].as_array().expect("tabs");
        assert_eq!(tabs.len(), 2, "{tool}: {listed}");
        for tab in tabs {
            let is_first = tab["id"] == first;
            assert_eq!(tab["is_current"], is_first, "{tool}: {listed}");
            let opener = (!is_first).then_some(&first);
            assert_eq!(tab.get("opener_id"), opener, "{tool}: {listed}");
        }

        server
            .call("browser_tab_switch", json!({ "tab_id": id }))
            .await;
        let wait = json!({ "url_substr": "title=New" });
        server.call("browser_wait_for_url", wait).await;
        assert_eq!(evaluate(&server, "document.title").await, "New", "{tool}");
        server.call("browser_tab_close", json!({})).await;
        server
            .call("browser_tab_switch", json!({ "tab_id": first }))
            .await;
    }
}

/// `wait_for_navigation` waits for the page in the new tab, whether the action
/// opens the tab at once or the page's script does so later.
#[tokio::test]
async fn wait_for_navigation_waits_for_the_page_in_the_new_tab() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    let slow = fixtures.url("127.0.0.1", "/slow-load?delay_ms=700");
    for (tool, key, markup) in [
        (
            "browser_press",
            Some("Enter"),
            "<a id=open href='/slow-load?delay_ms=700' target=_blank>link</a>",
        ),
        (
            "browser_click",
            None,
            "<button id=open onclick=\"setTimeout(() => window.open('/slow-load?delay_ms=700'), \
             300)\">script</button>",
        ),
    ] {
        show(&server, markup).await;
        let since = fixtures.requests_to("/slow-resource").len();
        let mut action = json!({ "css": "#open", "wait_for_navigation": true });
        if let Some(key) = key {
            action["key"] = json!(key);
        }
        let result = server.call(tool, action).await;
        fixtures
            .last_responded_at_after("/slow-resource", since)
            .unwrap_or_else(|| panic!("{markup}: the reply came before the page had loaded"));
        assert_eq!(opened(&result)["url"], slow, "{result}");
    }
}

/// A click that opens a tab and also navigates this one: the wait is for this
/// tab's page, and it doesn't matter that the new tab's page can't be loaded.
#[tokio::test]
async fn a_page_that_opens_a_tab_and_navigates_is_waited_for_itself() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    let markup = "<a id=open href='/slow-load?delay_ms=700' \
                  onclick=\"window.open('http://127.0.0.1:1/')\">link</a>";
    show(&server, markup).await;
    let click = json!({ "css": "#open", "wait_for_navigation": true });
    let result = server.call("browser_click", click).await;
    opened(&result);
    fixtures
        .last_responded_at("/slow-resource")
        .expect("the reply came before the page had loaded");
    let path = evaluate(&server, "location.pathname").await;
    assert_eq!(path, "/slow-load");
}

/// A click that opens a tab and also starts something in this tab that doesn't
/// lead to another page: the wait is for the new tab's page.
#[tokio::test]
async fn a_page_that_opens_a_tab_and_stays_isnt_waited_for_itself() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    for link in [
        "href='#'",
        "href='#' target=_self onpointerdown=\"history.pushState({}, '', '/plain?pushed')\"",
        "href=/download",
    ] {
        let markup = format!(
            "<a id=open {link} onclick=\"window.open('/slow-load?delay_ms=700')\">link</a>"
        );
        show(&server, &markup).await;
        let since = fixtures.requests_to("/slow-resource").len();
        let click = json!({
            "css": "#open", "wait_for_navigation": true, "navigation_timeout_ms": 20_000,
        });
        let result = server.call("browser_click", click).await;
        opened(&result);
        fixtures
            .last_responded_at_after("/slow-resource", since)
            .unwrap_or_else(|| panic!("{link}: the reply came before the new tab had loaded"));
    }
}

/// A click that opens a tab and also leads this one to a page that doesn't
/// load: the error says so, and names the new tab.
#[tokio::test]
async fn an_error_of_the_pages_own_navigation_names_the_new_tab() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    let page = fixtures.url("127.0.0.1", "/plain");
    for (link, why) in [
        ("/silent", "hasn't loaded in time"),
        ("http://127.0.0.1:1/", "can't be loaded"),
    ] {
        let markup = format!("<a id=open href='{link}' onclick=\"window.open('/plain')\">link</a>");
        show(&server, &markup).await;
        let click = json!({
            "css": "#open", "wait_for_navigation": true, "navigation_timeout_ms": 2_000,
        });
        let error = server
            .try_call("browser_click", click)
            .await
            .expect_err(link);
        let id = id_of_the_other_tab(&server).await;
        assert!(
            error.contains(why) && error.contains(&id),
            "{link}: {error}"
        );
        server
            .call("browser_tab_close", json!({ "tab_id": id }))
            .await;
        server.call("browser_goto", json!({ "url": page })).await;
    }
}

/// A page that opens a tab and then shows a dialog: the result has both, and
/// comes at once, though the new tab's page doesn't load while the dialog is
/// open.
#[tokio::test]
async fn a_dialog_after_the_new_tab_ends_the_wait_for_its_page() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    show(
        &server,
        "<button id=open onclick=\"window.open('/plain'); alert('Opened')\">button</button>",
    )
    .await;
    let started = Instant::now();
    let click = json!({ "css": "#open", "wait_for_navigation": true });
    let result = server.call("browser_click", click).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10), "{took:?}");
    opened(&result);
    assert_eq!(result["dialog"]["message"], "Opened", "{result}");
}

/// A dialog that the new tab's page shows ends the wait, and is reported as
/// that tab's.
#[tokio::test]
async fn a_dialog_in_the_new_tab_is_reported_with_the_tab() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    show(&server, "<a id=open href=/alerts target=_blank>link</a>").await;
    let click = json!({ "css": "#open", "wait_for_navigation": true });
    let result = server.call("browser_click", click).await;
    assert_eq!(opened(&result)["dialog"]["message"], "Hello", "{result}");
    assert_eq!(result.get("dialog"), None, "{result}");
}

/// A new tab whose page doesn't load: without a wait, the click succeeds and
/// the tab can be closed; with one, the error names the tab, however short the
/// wait.
#[tokio::test]
async fn a_new_tab_whose_page_doesnt_load_is_named() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    show(
        &server,
        "<a id=silent href=/silent target=_blank>silent</a>
         <a id=refused href=http://127.0.0.1:1/ target=_blank>refused</a>",
    )
    .await;

    let started = Instant::now();
    let click = json!({ "css": "#silent", "navigation_timeout_ms": 1 });
    let result = server.call("browser_click", click).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(opened(&result).get("url"), None, "{result}");
    let close = json!({ "tab_id": opened(&result)["id"] });
    server.call("browser_tab_close", close).await;

    for (link, within_ms, why) in [
        ("#silent", 300, "hasn't loaded in time"),
        ("#refused", 30_000, "can't be loaded"),
    ] {
        let click = json!({
            "css": link, "wait_for_navigation": true, "navigation_timeout_ms": within_ms,
        });
        let error = server
            .try_call("browser_click", click)
            .await
            .expect_err(link);
        assert!(error.contains(why), "{link}: {error}");
        let id = id_of_the_other_tab(&server).await;
        assert!(error.contains(&id), "{link}: {error} doesn't name {id}");
        server
            .call("browser_tab_close", json!({ "tab_id": id }))
            .await;
    }
}

/// A link to a download: Chrome closes the new tab again, and that isn't an
/// error.
#[tokio::test]
async fn a_new_tab_that_a_download_closes_is_reported_as_closed() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    show(
        &server,
        "<a id=open href=/download target=_blank>report.csv</a>",
    )
    .await;
    for wait in [false, true] {
        let click = json!({ "css": "#open", "wait_for_navigation": wait });
        let result = server.call("browser_click", click).await;
        assert!(opened(&result)["closed"].is_string(), "{wait}: {result}");
    }
}

/// The result of a click that only navigates this tab doesn't have the field.
#[tokio::test]
async fn a_click_that_doesnt_open_a_tab_doesnt_name_one() {
    let fixtures = start_fixtures().await;
    let server = open(&fixtures).await;
    show(&server, "<a id=here href='/plain?title=Here'>here</a>").await;
    let click = json!({ "css": "#here", "wait_for_navigation": true });
    let result = server.call("browser_click", click).await;
    assert_eq!(result, json!({ "ok": true }));
    assert_eq!(evaluate(&server, "document.title").await, "Here");
}
