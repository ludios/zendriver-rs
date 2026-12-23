//! JavaScript dialogs, against real Chrome: a call never hangs on one, each
//! can be answered, the answer reaches the page, and the tab works on
//! afterwards.

#![cfg(feature = "integration-tests")]
#![allow(clippy::panic)]

use std::future::Future;
use std::time::Duration;

use zendriver::{Browser, Dialog, DialogType, Key, SpecialKey, Tab, ZendriverError};
use zendriver_testkit::{FixtureServer, SITE_A, SITE_B, TestBrowser, eval, launch_for_test};

/// The path of the page with a button for each kind of dialog.
const DIALOGS: &str = "/dialogs";

/// Launch a browser and open `path` of `server` in its main tab.
async fn open(server: &FixtureServer, path: &str) -> (TestBrowser, Tab) {
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    tab.goto(server.url(SITE_A, path)).await.expect("goto");
    (browser, tab)
}

/// The result of `call`, which must come soon: a call that waits for a dialog
/// that nobody answers takes three minutes to fail. `what` names the call.
async fn soon<T>(what: &str, call: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .unwrap_or_else(|_| panic!("{what} hangs"))
}

/// Click the element that `css` selects in `tab`.
async fn click(tab: &Tab, css: &str) {
    let element = tab.find().css(css).one().await.expect("find");
    soon(&format!("the click on {css}"), element.click())
        .await
        .expect("click");
}

/// The dialog that is open in `tab`, which must be a `dialog_type` with
/// `message`.
fn open_dialog(tab: &Tab, dialog_type: DialogType, message: &str) -> Dialog {
    let dialog = tab.dialog().expect("a dialog is open");
    assert_eq!(dialog.dialog_type, dialog_type);
    assert_eq!(dialog.message, message);
    dialog
}

/// Panic unless `error` is a [`ZendriverError::DialogOpen`] with `message`.
fn assert_dialog_open(error: &ZendriverError, message: &str) {
    match error {
        ZendriverError::DialogOpen { message: m, .. } => assert_eq!(m, message),
        other => panic!("expected DialogOpen, got {other:?}"),
    }
}

/// What the page of `tab` shows as the answer to its last dialog, as JSON.
async fn answer(tab: &Tab) -> String {
    let answer = "document.getElementById('answer').textContent";
    soon("evaluate", tab.evaluate_main::<String>(answer))
        .await
        .expect("evaluate")
}

#[tokio::test]
async fn a_click_returns_when_it_opens_a_dialog_and_the_answer_reaches_the_page() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");
    assert!(tab.dialog().is_none());

    let alert = ("#alert", DialogType::Alert, "Saved");
    let confirm = ("#confirm", DialogType::Confirm, "Delete it?");
    let prompt = ("#prompt", DialogType::Prompt, "Your name?");
    // The dialog, whether to accept it, the text to enter, and what the page
    // then sees.
    for ((button, dialog_type, message), accept, text, seen) in [
        (alert, true, None, r#""closed""#),
        (alert, false, None, r#""closed""#),
        (confirm, true, None, "true"),
        (confirm, false, None, "false"),
        (prompt, true, Some("Alice"), r#""Alice""#),
        (prompt, true, Some(""), r#""""#),
        (prompt, true, None, r#""Anonymous""#),
        (prompt, false, None, "null"),
    ] {
        click(&tab, button).await;
        let dialog = open_dialog(&tab, dialog_type, message);

        let error = soon("evaluate", tab.evaluate_main::<i32>("1"))
            .await
            .expect_err("the page stands still");
        assert_dialog_open(&error, message);
        let error = soon("find", tab.find().css("#alert").one())
            .await
            .expect_err("the page stands still");
        assert_dialog_open(&error, message);

        let answered = async {
            if accept {
                dialog.accept(text.map(str::to_owned)).await
            } else {
                dialog.dismiss().await
            }
        };
        soon("the answer", answered).await.expect("answer");
        assert_eq!(answer(&tab).await, seen, "{button}, accept: {accept}");
        assert!(tab.dialog().is_none());
    }
    browser.close().await;
}

/// A press that opens a dialog before the button or key is released is
/// complete too, though the page never gets the release.
#[tokio::test]
async fn a_press_that_opens_a_dialog_succeeds() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");
    let confirm = tab.find().css("#confirm").one().await.expect("find");

    for expect in [false, true] {
        let expected = expect.then(|| tab.expect_dialog());
        soon("the press", confirm.press(Key::Special(SpecialKey::Enter)))
            .await
            .expect("press");
        let dialog = match expected {
            Some(expected) => soon("expect_dialog", expected).await.expect("dialog"),
            None => open_dialog(&tab, DialogType::Confirm, "Delete it?"),
        };
        dialog.accept(None).await.expect("accept");
        assert_eq!(answer(&tab).await, "true");

        let expected = expect.then(|| tab.expect_dialog());
        click(&tab, "#down").await;
        let dialog = match expected {
            Some(expected) => soon("expect_dialog", expected).await.expect("dialog"),
            None => open_dialog(&tab, DialogType::Alert, "Down"),
        };
        dialog.accept(None).await.expect("accept");
        assert_eq!(answer(&tab).await, "true", "the page saw no click");
    }
    // Neither the key nor the button is stuck.
    click(&tab, "#alert").await;
    open_dialog(&tab, DialogType::Alert, "Saved");
    browser.close().await;
}

/// The page gets the end of the touch once the dialog is closed. If Chrome
/// never got it, it would ignore the next tap.
#[tokio::test]
async fn a_tap_that_opens_a_dialog_ends_after_the_answer() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");
    let button = tab.find().css("#touch").one().await.expect("find");
    for _ in 0..2 {
        soon("the tap", button.tap()).await.expect("tap");
        let dialog = open_dialog(&tab, DialogType::Alert, "Touched");
        dialog.accept(None).await.expect("accept");
        let lifted = async {
            while answer(&tab).await != r#""lifted""# {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        soon("the end of the touch", lifted).await;
        eval(&tab, "document.getElementById('answer').textContent = ''").await;
    }
    browser.close().await;
}

#[tokio::test]
async fn expect_dialog_answers_dialogs_of_scripts_and_clicks() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");

    let error = soon("evaluate", tab.evaluate_main::<bool>("confirm('Sure?')"))
        .await
        .expect_err("nobody expects the dialog");
    assert_dialog_open(&error, "Sure?");
    let dialog = open_dialog(&tab, DialogType::Confirm, "Sure?");
    dialog.dismiss().await.expect("dismiss");

    // A click that opens the dialog can be awaited before the expectation,
    // which alone hands the dialog out.
    let expected = tab.expect_dialog();
    click(&tab, "#prompt").await;
    let dialog = soon("expect_dialog", expected)
        .await
        .expect("expect_dialog");
    assert!(tab.dialog().is_none(), "the dialog is claimed");
    dialog.accept(Some("Bob".into())).await.expect("accept");
    assert_eq!(answer(&tab).await, r#""Bob""#);

    // The second dialog opens as soon as the first is answered.
    let script = "[confirm('One?'), prompt('Two?', 'two')].join()";
    let expected = tab.expect_dialog();
    let answers = async {
        let first = expected.await?;
        assert_eq!(first.message, "One?");
        let second = tab.expect_dialog();
        first.accept(None).await?;
        second.await?.accept(None).await
    };
    let both = async { tokio::try_join!(tab.evaluate_main::<String>(script), answers) };
    let (seen, ()) = soon("the script", both).await.expect("both answered");
    assert_eq!(seen, "true,two");
    browser.close().await;
}

#[tokio::test]
async fn a_dialog_that_nobody_expects_doesnt_stop_goto_or_reload() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");

    click(&tab, "#alert").await;
    soon("reload", tab.reload()).await.expect("reload");
    soon("wait_for_load", tab.wait_for_load())
        .await
        .expect("wait_for_load");
    assert!(tab.dialog().is_none());

    click(&tab, "#confirm").await;
    let plain = server.url(SITE_A, "/plain");
    soon("goto", tab.goto(&plain)).await.expect("goto");
    soon("wait_for_load", tab.wait_for_load())
        .await
        .expect("wait_for_load");
    assert!(tab.dialog().is_none());
    assert_eq!(eval(&tab, "location.href").await, plain);
    browser.close().await;
}

/// A caller who has got a dialog from `expect_dialog` can leave the page
/// instead of answering. The dialog can't be answered after that.
#[tokio::test]
async fn goto_leaves_a_page_while_its_expected_dialog_is_unanswered() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");
    let expected = tab.expect_dialog();
    click(&tab, "#alert").await;
    let dialog = soon("expect_dialog", expected).await.expect("dialog");
    let plain = server.url(SITE_A, "/plain");
    soon("goto", tab.goto(&plain)).await.expect("goto");
    soon("wait_for_load", tab.wait_for_load())
        .await
        .expect("wait_for_load");
    assert_eq!(eval(&tab, "location.href").await, plain);
    let error = dialog.accept(None).await.expect_err("it's closed");
    assert!(matches!(error, ZendriverError::Cdp { .. }), "{error:?}");
    browser.close().await;
}

/// Set a mark in the page of `tab`, and have the page open an `alert` with
/// `message` after `ms` milliseconds.
async fn mark_and_alert(tab: &Tab, message: &str, ms: u32) {
    let script = format!("window.old = true; setTimeout(() => alert('{message}'), {ms}); 0");
    tab.evaluate_main::<i32>(&script).await.expect("evaluate");
}

/// While a navigation waits for the server, the old page still runs. A
/// dialog that it showed before the navigation closes by itself and doesn't
/// count; one that it opens later does, and the wait can go on after it.
#[tokio::test]
async fn waits_go_on_when_the_page_being_left_shows_a_dialog() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "/slow-load?first_byte_ms=700&delay_ms=0").await;
    tab.wait_for_load().await.expect("wait_for_load");

    for wait in ["expect_navigation", "wait_for_url"] {
        mark_and_alert(&tab, "Old", 0).await;
        let shown = async {
            while tab.dialog().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        soon("the dialog", shown).await;
        let navigation = tab.expect_navigation();
        soon("reload", tab.reload()).await.expect("reload");
        let waited = if wait == "expect_navigation" {
            navigation
        } else {
            tab.wait_for_url("/slow-load")
        };
        soon(wait, waited).await.expect(wait);
        assert_eq!(eval(&tab, "'old' in window").await, false, "{wait}");
        tab.wait_for_load().await.expect("wait_for_load");
    }

    mark_and_alert(&tab, "Late", 200).await;
    soon("reload", tab.reload()).await.expect("reload");
    let error = soon("wait_for_load", tab.wait_for_load())
        .await
        .expect_err("the dialog opens before the new page comes");
    assert_dialog_open(&error, "Late");
    let dialog = open_dialog(&tab, DialogType::Alert, "Late");
    dialog.accept(None).await.expect("accept");
    soon("wait_for_load", tab.wait_for_load())
        .await
        .expect("wait_for_load");
    assert_eq!(eval(&tab, "'old' in window").await, false);
    browser.close().await;
}

#[tokio::test]
async fn a_dialog_holds_up_only_its_own_tab_which_can_still_be_closed() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");
    click(&tab, "#prompt").await;

    let other = soon("new_tab", browser.new_tab()).await.expect("new_tab");
    let url = server.url(SITE_B, DIALOGS);
    soon("goto", other.goto(&url)).await.expect("goto");
    soon("wait_for_load", other.wait_for_load())
        .await
        .expect("wait_for_load");
    assert_eq!(answer(&other).await, "");
    assert!(other.dialog().is_none());

    open_dialog(&tab, DialogType::Prompt, "Your name?");
    soon("close", tab.close()).await.expect("close");
    assert_eq!(answer(&other).await, "");
    browser.close().await;
}

#[tokio::test]
async fn beforeunload_is_accepted_unless_it_is_expected() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, DIALOGS).await;
    tab.wait_for_load().await.expect("wait_for_load");
    let plain = server.url(SITE_A, "/plain");

    // Expected, and dismissed: the page stays.
    click(&tab, "#guard").await;
    let expected = tab.expect_dialog();
    let stay = async {
        let dialog = expected.await.expect("expect_dialog");
        assert_eq!(dialog.dialog_type, DialogType::Beforeunload);
        dialog.dismiss().await.expect("dismiss");
    };
    let (gone, ()) = soon("goto", async { tokio::join!(tab.goto(&plain), stay) }).await;
    gone.expect_err("the navigation was cancelled");
    assert_eq!(answer(&tab).await, "");

    // Expected, but not answered: goto fails, and the dialog is there to be
    // answered.
    let expected = tab.expect_dialog();
    let ignore = async { drop(expected.await.expect("expect_dialog")) };
    let (gone, ()) = soon("goto", async { tokio::join!(tab.goto(&plain), ignore) }).await;
    assert_dialog_open(&gone.expect_err("nobody answers the dialog"), "");
    let dialog = open_dialog(&tab, DialogType::Beforeunload, "");
    dialog.dismiss().await.expect("dismiss");
    assert_eq!(answer(&tab).await, "");

    // Not expected: a link, goto and reload all leave the page.
    let navigation = tab.expect_navigation();
    click(&tab, "#leave").await;
    soon("the navigation", navigation)
        .await
        .expect("expect_navigation");
    assert_eq!(eval(&tab, "location.href").await, plain);

    for leave in ["goto", "reload"] {
        tab.goto(server.url(SITE_A, DIALOGS)).await.expect("goto");
        tab.wait_for_load().await.expect("wait_for_load");
        click(&tab, "#guard").await;
        let left = async {
            if leave == "goto" {
                tab.goto(&plain).await
            } else {
                tab.reload().await
            }
        };
        soon(leave, left).await.expect(leave);
        soon("wait_for_load", tab.wait_for_load())
            .await
            .expect("wait_for_load");
        assert!(tab.dialog().is_none(), "{leave}");
    }
    browser.close().await;
}

#[tokio::test]
async fn waits_report_a_dialog_that_holds_the_page_up_and_can_be_repeated() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "/plain").await;
    tab.wait_for_load().await.expect("wait_for_load");

    let mut navigation = tab.expect_navigation();
    let url = server.url(SITE_A, "/dialogs?during_load=1");
    soon("goto", tab.goto(&url)).await.expect("goto");
    let error = soon("wait_for_load", tab.wait_for_load())
        .await
        .expect_err("the page can't load");
    assert_dialog_open(&error, "Loading");
    let error = soon("wait_for_idle", tab.wait_for_idle())
        .await
        .expect_err("the page can't load");
    assert_dialog_open(&error, "Loading");
    let error = soon("expect_navigation", &mut navigation)
        .await
        .expect_err("the page can't load");
    assert_dialog_open(&error, "Loading");

    let dialog = open_dialog(&tab, DialogType::Alert, "Loading");
    dialog.accept(None).await.expect("accept");
    soon("expect_navigation", &mut navigation)
        .await
        .expect("expect_navigation");
    soon("wait_for_load", tab.wait_for_load())
        .await
        .expect("wait_for_load");
    assert_eq!(answer(&tab).await, "");
    browser.close().await;
}
