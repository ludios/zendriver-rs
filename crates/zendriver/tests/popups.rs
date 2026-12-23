//! Tabs that a page opens (`Tab::expect_popup`, `Tab::opener_id`) against
//! real Chrome and the fixture server.
//!
//! Chrome opens them in two ways. One that can reach its opener
//! (`window.open(url)`) answers its setup commands while it is paused, like a
//! tab from `Browser::new_tab`. One that can't (a `target="_blank"` link,
//! unless it has `rel="opener"`) answers most of them only once it runs and
//! its site has responded.

#![cfg(feature = "integration-tests")]
#![allow(clippy::panic, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tracing::Level;
use zendriver::{Browser, ObserverError, PausedSession, Tab, TargetObserver, ZendriverError};
use zendriver_testkit::axum::Router;
use zendriver_testkit::axum::http::StatusCode;
use zendriver_testkit::axum::response::Html;
use zendriver_testkit::axum::routing::get;
use zendriver_testkit::{
    FixtureServer, Logs, SITE_A, SITE_B, TestBrowser, assert_eventually, eval, launch_for_test,
    load,
};

/// How long the site behind `/slow` takes to respond.
const SLOW: Duration = Duration::from_millis(700);

/// The fixture server, plus:
/// - `/slow`, whose site responds after [`SLOW`], with a page that notes in
///   `window.atFirstScript` what its first script sees;
/// - `/very-slow`, which responds after 3 s;
/// - `/silent`, which never responds;
/// - `/opens-later`, which opens a tab 300 ms after a click anywhere in it;
/// - `/no-content`, which responds with 204.
async fn start_server() -> FixtureServer {
    let first_script = Html(
        "<!doctype html><title>Slow</title><script>\
         window.atFirstScript = { mark: window.__mark, webdriver: navigator.webdriver, \
         ua: navigator.userAgent }</script>",
    );
    let routes = Router::new()
        .route(
            "/slow",
            get(move || async move {
                tokio::time::sleep(SLOW).await;
                first_script
            }),
        )
        .route(
            "/very-slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                "late"
            }),
        )
        .route(
            "/opens-later",
            get(|| async {
                Html(
                    "<body style='height: 100vh; margin: 0' \
                     onclick=\"setTimeout(() => window.open('/plain'), 300)\">",
                )
            }),
        )
        .route("/silent", get(std::future::pending::<&'static str>))
        .route("/no-content", get(|| async { StatusCode::NO_CONTENT }));
    FixtureServer::start_with(routes).await
}

/// Load a page in `tab` that consists of `markup`, whose element `#open` opens
/// a tab.
async fn load_opener(server: &FixtureServer, tab: &Tab, markup: &str) {
    load(tab, &server.url(SITE_A, "/plain")).await;
    let html = json!(format!("<!doctype html>{markup}"));
    eval(tab, &format!("document.write({html}); document.close(); 0")).await;
}

/// Click `#open` in `tab`, and return the tab that opens.
async fn click_open(tab: &Tab) -> zendriver::Result<Tab> {
    let element = tab.find().css("#open").one().await.unwrap();
    let mut popup = tab.expect_popup();
    assert_eq!(popup.opened(), None, "a tab before the click");
    element.click().await.unwrap();
    assert!(
        popup.opened().is_some(),
        "the click has returned, and it hasn't opened a tab"
    );
    popup.await
}

/// How many page targets Chrome has, whether or not zendriver tracks them.
async fn page_targets(browser: &Browser) -> usize {
    let reply = browser
        .main_tab()
        .session()
        .connection()
        .call_raw("Target.getTargets", json!({}), None)
        .await
        .unwrap();
    let targets = reply["targetInfos"].as_array().unwrap();
    targets.iter().filter(|t| t["type"] == "page").count()
}

/// An observer that sets a mark in every page, and that has a command which
/// Chrome refuses for the tabs that a page has opened.
#[derive(Debug, Default)]
struct Mark {
    refused_in_popups: bool,
}

#[async_trait::async_trait]
impl TargetObserver for Mark {
    fn name(&self) -> &'static str {
        "mark"
    }

    async fn on_target_attached(&self, session: PausedSession<'_>) -> Result<(), ObserverError> {
        session.apply("Page.enable", json!({})).await?;
        let script = json!({ "source": "window.__mark = 'set'" });
        session
            .apply("Page.addScriptToEvaluateOnNewDocument", script)
            .await?;
        if self.refused_in_popups && session.target_info.opener_id.is_some() {
            let invalid = json!({ "timezoneId": "Nowhere/Land" });
            session
                .apply("Emulation.setTimezoneOverride", invalid)
                .await?;
        }
        Ok(())
    }
}

/// Launch a browser that sets every page up with `observer` too.
async fn launch_with(observer: Mark) -> TestBrowser {
    launch_for_test(Browser::builder().observer(Arc::new(observer))).await
}

/// Every way in which a page opens a tab gives a [`Tab`] that knows its
/// opener, that is set up before its page's first script, and that can wait
/// for the page, though its site takes a while to respond.
#[tokio::test]
async fn every_way_to_open_a_tab_gives_one_that_is_set_up_and_loads() {
    let server = start_server().await;
    let browser = launch_with(Mark::default()).await;
    let main = browser.main_tab();
    for markup in [
        "<a id=open href=/slow target=_blank>link</a>",
        "<a id=open href=/slow target=_blank rel=opener>link that keeps its opener</a>",
        "<form action=/slow target=_blank><button id=open>form</button></form>",
        "<button id=open onclick=\"window.open('/slow')\">script</button>",
        "<button id=open onclick=\"window.open('/slow', '_blank', 'noopener')\">script</button>",
        "<button id=open onclick=\"window.open('').location = '/slow'\">script, later</button>",
    ] {
        load_opener(&server, &main, markup).await;
        let tab = click_open(&main).await.expect(markup);
        assert_eq!(tab.opener_id(), Some(main.target_id()), "{markup}");
        assert_eq!(browser.tabs().await.len(), 2, "{markup}");
        tab.wait_for_load().await.expect(markup);
        let seen = eval(&tab, "window.atFirstScript").await;
        assert_eq!(seen["mark"], "set", "{markup}: {seen}");
        assert_eq!(seen["webdriver"], false, "{markup}: {seen}");
        let ua = seen["ua"].as_str().unwrap();
        assert!(!ua.contains("Headless"), "{markup}: {ua}");
        tab.close().await.unwrap();
        assert_eventually(Duration::from_secs(5), "the tab closes", || async {
            browser.tabs().await.len() == 1
        })
        .await;
    }
    for request in server.requests_to("/slow") {
        let ua = request.header("user-agent").unwrap();
        assert!(!ua.contains("Headless"), "a request says {ua}");
    }
    assert_eq!(main.opener_id(), None);
    browser.logs().assert_none_at_least(Level::WARN);
    browser.close().await;
}

/// `wait_for_load` returns for a tab that stays blank, and for one whose site
/// can't be reached.
#[tokio::test]
async fn the_first_load_of_a_tab_without_a_page_ends() {
    let server = start_server().await;
    let browser = launch_for_test(Browser::builder()).await;
    let main = browser.main_tab();
    for markup in [
        "<button id=open onclick=\"window.open('')\">script</button>",
        "<button id=open onclick=\"window.open('', '_blank', 'noopener')\">script</button>",
        "<button id=open onclick=\"window.open('/no-content')\">script</button>",
        "<a id=open href=/no-content target=_blank>link</a>",
        "<a id=open href=about:blank target=_blank>link</a>",
        "<a id=open href=about:blank#part target=_blank>link</a>",
        "<a id=open href=http://127.0.0.1:1/ target=_blank>link</a>",
    ] {
        load_opener(&server, &main, markup).await;
        let tab = click_open(&main).await.expect(markup);
        let started = Instant::now();
        tab.wait_for_load().await.expect(markup);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "{markup}: {took:?}");
        tab.close().await.unwrap();
    }
    browser.close().await;
}

/// When Chrome refuses a setup command of a tab that a page opened, the tab
/// closes, and whoever waits for it learns why. One that can reach its opener
/// closes before it has run.
#[tokio::test]
async fn a_refused_setup_command_closes_the_new_tab_and_says_why() {
    let server = start_server().await;
    let browser = launch_with(Mark {
        refused_in_popups: true,
    })
    .await;
    let main = browser.main_tab();
    for (markup, runs_first) in [
        ("<a id=open href=/slow target=_blank>link</a>", true),
        (
            "<button id=open onclick=\"window.open('/slow')\">script</button>",
            false,
        ),
    ] {
        load_opener(&server, &main, markup).await;
        let requests = server.requests_to("/slow").len();
        let logs = Logs::from_now_on();
        let error = click_open(&main).await.expect_err(markup);
        let ZendriverError::TabSetup { reason, .. } = &error else {
            panic!("{markup}: {error:?}");
        };
        assert!(
            reason.contains("Emulation.setTimezoneOverride"),
            "{markup}: {reason}"
        );
        assert_eventually(Duration::from_secs(5), "the tab closes", || async {
            browser.tabs().await.len() == 1 && page_targets(&browser).await == 1
        })
        .await;
        let logged = logs.at_least(Level::ERROR);
        assert_eq!(logged.len(), 1, "{markup}: {logged:?}");
        let logged = logged[0].to_string();
        assert!(
            logged.contains("Emulation.setTimezoneOverride"),
            "{markup}: {logged}"
        );
        let requested = server.requests_to("/slow").len() > requests;
        assert_eq!(requested, runs_first, "{markup}: whether the page ran");
    }
    browser.close().await;
}

/// The setup of a link's tab can also fail after the tab was handed out,
/// because its site was slow to respond: a call on it then says why it is
/// closed.
#[tokio::test]
async fn a_tab_that_closes_after_it_was_handed_out_says_why() {
    let server = start_server().await;
    let browser = launch_with(Mark {
        refused_in_popups: true,
    })
    .await;
    let main = browser.main_tab();
    let markup = "<a id=open href=/very-slow target=_blank>link</a>";
    load_opener(&server, &main, markup).await;

    let tab = click_open(&main)
        .await
        .expect("the tab, before its site responds");
    for error in [
        tab.wait_for_load().await.expect_err("a load"),
        tab.title().await.expect_err("a title"),
    ] {
        assert!(
            matches!(&error, ZendriverError::TabSetup { reason, .. }
                if reason.contains("Emulation.setTimezoneOverride")),
            "{error:?}"
        );
    }
    browser.close().await;
}

/// A link to a site that never responds gives a tab too, which the caller can
/// close.
#[tokio::test]
async fn a_tab_whose_site_never_responds_can_be_closed() {
    let server = start_server().await;
    let browser = launch_for_test(Browser::builder()).await;
    let main = browser.main_tab();
    load_opener(
        &server,
        &main,
        "<a id=open href=/silent target=_blank>link</a>",
    )
    .await;

    let started = Instant::now();
    let tab = click_open(&main).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    tab.close().await.unwrap();
    assert_eventually(Duration::from_secs(5), "the tab closes", || async {
        browser.tabs().await.len() == 1 && page_targets(&browser).await == 1
    })
    .await;
    browser.close().await;
}

/// A link that starts a download in a new tab: Chrome closes the tab again,
/// and the expectation says so.
#[tokio::test]
async fn a_tab_that_chrome_opened_for_a_download_is_reported_as_closed() {
    let server = start_server().await;
    let browser = launch_for_test(Browser::builder()).await;
    let main = browser.main_tab();
    load_opener(
        &server,
        &main,
        "<a id=open href=/download target=_blank>file</a>",
    )
    .await;
    match click_open(&main).await {
        // Chrome closes it some milliseconds after it has answered the setup.
        Ok(_) | Err(ZendriverError::TabSetup { .. }) => {}
        Err(error) => panic!("{error:?}"),
    }
    assert_eventually(Duration::from_secs(5), "the tab closes", || async {
        browser.tabs().await.len() == 1
    })
    .await;
    browser.close().await;
}

/// A page that asks first: the dialog ends the wait, which can go on once it
/// is answered.
#[tokio::test]
async fn a_dialog_before_the_tab_opens_ends_the_wait_until_it_is_answered() {
    let server = start_server().await;
    let browser = launch_for_test(Browser::builder()).await;
    let main = browser.main_tab();
    let markup =
        "<button id=open onclick=\"if (confirm('Sure?')) window.open('/plain')\">ask</button>";
    load_opener(&server, &main, markup).await;
    let button = main.find().css("#open").one().await.unwrap();
    let mut popup = main.expect_popup();
    button.click().await.unwrap();
    assert_eq!(popup.opened(), None);
    let error = (&mut popup).await.expect_err("a tab before the answer");
    assert!(
        matches!(error, ZendriverError::DialogOpen { .. }),
        "{error:?}"
    );
    main.dialog().unwrap().accept(None).await.unwrap();
    let tab = popup.await.unwrap();
    tab.wait_for_load().await.unwrap();
    assert_eq!(tab.url().await.unwrap().path(), "/plain");
    browser.close().await;
}

/// The timeout is for the page to open a tab. Once it has, the caller gets
/// it, however short the timeout and however slow the tab's site.
#[tokio::test]
async fn the_timeout_doesnt_hide_a_tab_that_has_opened() {
    let server = start_server().await;
    let browser = launch_for_test(Browser::builder()).await;
    let main = browser.main_tab();
    let markup = "<a id=open href=/slow target=_blank>link</a>";
    load_opener(&server, &main, markup).await;
    let link = main.find().css("#open").one().await.unwrap();
    let popup = main.expect_popup().timeout(SLOW / 10);
    link.click().await.unwrap();
    let tab = popup.await.unwrap();
    assert_eq!(tab.opener_id(), Some(main.target_id()));
    browser.close().await;
}

/// A tab that a cross-site iframe opens later than the action is the page's
/// too.
#[tokio::test]
async fn a_tab_that_an_iframe_opens_belongs_to_its_page() {
    let server = start_server().await;
    let browser = launch_for_test(Browser::builder()).await;
    let main = browser.main_tab();
    load(&main, &server.url(SITE_A, "/plain")).await;
    let frame = json!(server.url(SITE_B, "/opens-later"));
    let script = format!(
        "new Promise(loaded => {{
             const frame = document.createElement('iframe');
             frame.style = 'position: fixed; inset: 0';
             frame.src = {frame};
             frame.onload = () => loaded(0);
             document.body.append(frame);
         }})"
    );
    eval(&main, &script).await;
    let mut popup = main.expect_popup();
    main.mouse_click(50.0, 50.0).await.unwrap();
    assert_eq!(popup.opened(), None, "it opens later");
    let tab = popup.await.unwrap();
    assert_eq!(tab.opener_id(), Some(main.target_id()));
    tab.wait_for_load().await.unwrap();
    assert_eq!(tab.url().await.unwrap().path(), "/plain");
    browser.close().await;
}

/// A page that has closed can't open a tab any more, whether it closed after
/// the expectation was created or before.
#[tokio::test]
async fn the_wait_ends_when_the_opener_closes() {
    let browser = launch_for_test(Browser::builder()).await;
    let opener = browser.new_tab().await.unwrap();
    let closed = opener.clone();
    let created_before = opener.expect_popup();
    opener.close().await.unwrap();
    for popup in [created_before, closed.expect_popup()] {
        let started = Instant::now();
        let error = popup.await.expect_err("a tab");
        assert!(matches!(error, ZendriverError::Navigation(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
    browser.close().await;
}

/// A click that doesn't open a tab isn't reported as opening one, and a wait
/// for a tab ends with the timeout.
#[tokio::test]
async fn a_click_that_doesnt_open_a_tab_isnt_reported_as_opening_one() {
    let server = start_server().await;
    let browser = launch_for_test(Browser::builder()).await;
    let main = browser.main_tab();
    load_opener(&server, &main, "<button id=open>nothing</button>").await;
    let button = main.find().css("#open").one().await.unwrap();
    let mut popup = main.expect_popup().timeout(Duration::from_millis(300));
    button.click().await.unwrap();
    // Another tab, which this one didn't open.
    browser.new_tab().await.unwrap();
    assert_eq!(popup.opened(), None);
    let error = popup.await.expect_err("a tab");
    assert!(matches!(error, ZendriverError::Timeout(_)), "{error:?}");
    browser.close().await;
}
