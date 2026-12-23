//! Filling elements against real Chrome: what lands in the element, and what
//! the page sees.

#![cfg(feature = "integration-tests")]
#![allow(clippy::panic)]

use serde_json::json;
use zendriver::{Browser, KeySequence, Tab};
use zendriver_testkit::{FixtureServer, SITE_A, TestBrowser, eval, launch_for_test, load};

/// Launch a browser and load the fixture server's `/controls` in its main tab.
async fn open_controls(server: &FixtureServer) -> (TestBrowser, Tab) {
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    load(&tab, &server.url(SITE_A, "/controls")).await;
    (browser, tab)
}

/// An emoji of several code points is typed whole, however long it is, into
/// every kind of field. No key types it, so the page must not see a `keypress`
/// for it: without a `keydown`, that would give the automation away.
#[tokio::test]
async fn an_emoji_is_typed_whole_and_without_key_events() {
    const TEXT: &str = "Ada é👩‍💻🇯🇵👍🏽!";
    let server = FixtureServer::start().await;
    let (browser, tab) = open_controls(&server).await;
    eval(
        &tab,
        "window.keys = []; \
         for (const type of ['keydown', 'keypress']) \
           document.addEventListener(type, e => keys.push(`${type} ${e.key}`))",
    )
    .await;

    for id in ["name", "notes", "editable"] {
        let field = tab.find().css(format!("#{id}")).one().await.expect("find");
        let content = match id {
            "editable" => "document.getElementById('editable').textContent".to_string(),
            _ => format!("document.getElementById('{id}').value"),
        };
        for typing in ["type_text", "type_text_fast", "type_keys"] {
            eval(&tab, &format!("{content} = ''")).await;
            let typed = match typing {
                "type_text" => field.type_text(TEXT).await,
                "type_text_fast" => field.type_text_fast(TEXT).await,
                _ => field.type_keys(KeySequence::new().text(TEXT)).await,
            };
            typed.unwrap_or_else(|e| panic!("{typing} into #{id}: {e}"));
            assert_eq!(
                eval(&tab, &content).await,
                json!(TEXT),
                "{typing} into #{id}"
            );
        }
    }

    let pressed = eval(&tab, "keys.filter(key => /[^ -~]/.test(key))").await;
    assert_eq!(pressed, json!([]), "a character without a key was pressed");

    browser.close().await;
}
