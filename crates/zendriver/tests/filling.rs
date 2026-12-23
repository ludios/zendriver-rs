//! Filling elements against real Chrome, by typing (`Element::type_text`,
//! `type_text_fast`, `type_keys`) and by setting values (`set_value`,
//! `select_options`): what lands in the element, what the page sees, and that
//! an element that can't be filled is an error that changes nothing.

#![cfg(feature = "integration-tests")]
#![allow(clippy::panic)]

use serde_json::json;
use zendriver::{Browser, Key, KeySequence, SpecialKey, Tab, ZendriverError};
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

/// Load a page in `tab` that consists of `markup`.
async fn load_markup(server: &FixtureServer, tab: &Tab, markup: &str) {
    load(tab, &server.url(SITE_A, "/plain")).await;
    let markup = json!(format!("<!doctype html>{markup}"));
    eval(
        tab,
        &format!("document.open(); document.write({markup}); document.close()"),
    )
    .await;
}

/// The reason in a [`ZendriverError::NotFillable`], which `result` must be.
/// `what` names the call.
fn refusal(what: &str, result: Result<(), ZendriverError>) -> String {
    match result {
        Err(ZendriverError::NotFillable(reason)) => reason,
        other => panic!("{what}: expected NotFillable, got {other:?}"),
    }
}

/// Typing into an element that can't take the text is an error, and the text
/// doesn't land in the field that had the focus before.
#[tokio::test]
async fn typing_refuses_an_element_that_takes_no_text() {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    load_markup(
        &server,
        &tab,
        "<input id=before value=keep>\
         <div id=plain>text</div>\
         <div contenteditable><p id=paragraph>text</p></div>\
         <input id=readonly readonly value=keep>\
         <textarea id=readonly-area readonly>keep</textarea>\
         <button id=button onclick='window.clicked = true'>button</button>\
         <a id=link href='#x'>link</a>\
         <input id=checkbox type=checkbox>",
    )
    .await;
    let before = tab.find().css("#before").one().await.expect("find");

    for (id, reason) in [
        ("plain", "doesn't take the focus"),
        ("paragraph", "doesn't take the focus"),
        ("readonly", "read-only"),
        ("readonly-area", "read-only"),
        ("button", "<button>"),
        ("link", "<a>"),
        ("checkbox", "<input type=\"checkbox\">"),
    ] {
        let element = tab.find().css(format!("#{id}")).one().await.expect("find");
        for typing in [
            "type_text",
            "type_text_fast",
            "type_keys",
            "clear_by_deleting",
        ] {
            before.focus().await.expect("focus");
            let what = format!("{typing} on #{id}");
            let result = match typing {
                "type_text" => element.type_text("a b").await,
                "type_text_fast" => element.type_text_fast("a b").await,
                "type_keys" => element.type_keys(KeySequence::new().text("a b")).await,
                _ => element.clear_by_deleting().await,
            };
            let refused = refusal(&what, result);
            assert!(refused.contains(reason), "{what}: {refused}");
        }
    }
    let state = "[before.value, plain.textContent, readonly.value, checkbox.checked, \
                  document.getElementById('readonly-area').value, window.clicked ?? false]";
    assert_eq!(
        eval(&tab, state).await,
        json!(["keep", "text", "keep", false, "keep", false])
    );

    // Keys without text still go to such an element.
    let button = tab.find().css("#button").one().await.expect("find");
    button
        .press(Key::Special(SpecialKey::Enter))
        .await
        .expect("press");
    button
        .type_keys(KeySequence::new().key(SpecialKey::Tab))
        .await
        .expect("type_keys without text");
    assert_eq!(eval(&tab, "window.clicked").await, json!(true));

    browser.close().await;
}

/// An element that takes the focus gets the text even if it isn't a field,
/// because the page can read the keys itself.
#[tokio::test]
async fn typing_reaches_whatever_reads_the_keys() {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    load_markup(
        &server,
        &tab,
        "<canvas id=canvas tabindex=0></canvas>\
         <div id=terminal tabindex=0>terminal</div>\
         <button id=combobox role=combobox>pick</button>\
         <input id=late readonly onfocus='this.readOnly = false'>\
         <select id=select><option>Apple<option>Banana</select>\
         <div id=wrapper tabindex=0 onfocus='inner.focus()'><input id=inner></div>\
         <div id=host></div>\
         <iframe id=frame srcdoc='<body contenteditable></body>'></iframe>\
         <script>\
           window.keys = '';\
           addEventListener('keydown', e => keys += e.key);\
           host.attachShadow({ mode: 'open', delegatesFocus: true }).innerHTML = '<input>';\
         </script>",
    )
    .await;

    for id in [
        "canvas", "terminal", "combobox", "late", "select", "wrapper", "host",
    ] {
        eval(&tab, "keys = ''").await;
        let element = tab.find().css(format!("#{id}")).one().await.expect("find");
        element
            .type_text_fast("ba")
            .await
            .unwrap_or_else(|e| panic!("type into #{id}: {e}"));
        assert_eq!(eval(&tab, "keys").await, json!("ba"), "#{id}");
    }
    // With nothing focused, `<body>` has the focus.
    eval(&tab, "keys = ''; document.activeElement.blur()").await;
    let body = tab.find().css("body").one().await.expect("find");
    body.type_text_fast("ba").await.expect("type into <body>");
    assert_eq!(eval(&tab, "keys").await, json!("ba"), "<body>");

    let state = "[late.value, select.value, inner.value, host.shadowRoot.firstChild.value]";
    assert_eq!(eval(&tab, state).await, json!(["ba", "Banana", "ba", "ba"]));

    browser.close().await;
}

/// The page's record of `input` and `change` events on `#target` since the
/// last call, as `[type, value at that time]`, and the element's value now.
const TAKE_EVENTS: &str = "[events.splice(0), target.value]";

/// A script that records the events that [`TAKE_EVENTS`] takes.
const RECORD_EVENTS: &str = "<script>\
     window.events = [];\
     for (const type of ['input', 'change'])\
       document.addEventListener(type, e => events.push([type, e.target.value]));\
     </script>";

/// `set_value` on a `<select>` chooses the option with that value. When none
/// has it, that's an error, and the selection stays.
#[tokio::test]
async fn set_value_chooses_an_option_by_its_value() {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    let markup = format!(
        "<select id=target><option value=a>Apple<option value=b selected>Banana</select>{RECORD_EVENTS}"
    );
    load_markup(&server, &tab, &markup).await;
    let select = tab.find().css("#target").one().await.expect("find");

    select.set_value("a").await.expect("set_value");
    assert_eq!(
        eval(&tab, TAKE_EVENTS).await,
        json!([[["input", "a"], ["change", "a"]], "a"])
    );

    for absent in ["Banana", "c"] {
        let refused = refusal("an absent value", select.set_value(absent).await);
        assert!(refused.contains(r#"it has "a", "b""#), "{refused}");
    }
    refusal("clear without an empty option", select.clear().await);
    assert_eq!(eval(&tab, TAKE_EVENTS).await, json!([[], "a"]));

    browser.close().await;
}

/// `set_value` reports an element without a value, and a value that the
/// input's type would drop, and leaves the element as it was.
#[tokio::test]
async fn set_value_refuses_what_the_element_wouldnt_keep() {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    for (markup, value, bad, good) in [
        ("<input id=target type=number value=1>", "1", "one", "2.5"),
        (
            "<input id=target type=date value=2026-01-02>",
            "2026-01-02",
            "3 January 2026",
            "2026-01-03",
        ),
        ("<input id=target value=x>", "x", "", "y"),
        ("<textarea id=target>x</textarea>", "x", "", "y\nz"),
    ] {
        load_markup(&server, &tab, &format!("{markup}{RECORD_EVENTS}")).await;
        let field = tab.find().css("#target").one().await.expect("find");
        if !bad.is_empty() {
            let refused = refusal(markup, field.set_value(bad).await);
            assert!(refused.contains(bad), "{refused}");
            assert_eq!(
                eval(&tab, TAKE_EVENTS).await,
                json!([[], value]),
                "{markup}"
            );
        }
        field.set_value(good).await.expect("set_value");
        field.clear().await.expect("clear");
        assert_eq!(
            eval(&tab, TAKE_EVENTS).await,
            json!([
                [
                    ["input", good],
                    ["change", good],
                    ["input", ""],
                    ["change", ""]
                ],
                ""
            ]),
            "{markup}"
        );
    }

    load_markup(&server, &tab, "<div id=target contenteditable>text</div>").await;
    let div = tab.find().css("#target").one().await.expect("find");
    refusal("set_value on a <div>", div.set_value("x").await);
    refusal("clear on a <div>", div.clear().await);
    assert_eq!(eval(&tab, "target.textContent").await, json!("text"));

    browser.close().await;
}

/// `select_options` finds an option by its value, then by its label, and
/// changes nothing when it can't choose all that it was asked for.
#[tokio::test]
async fn select_options_goes_by_value_and_then_by_label() {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    let options = "<option value=a>Apple\
         <option value=b selected>\n  Banana \n (ripe)\n\
         <option value=Apple>Cherry\
         <option value=d disabled>Durian\
         <option value=e1>Elderberry<option value=e2>Elderberry\
         <option value=f label=Fig>-";
    let chosen = "[events.splice(0).map(([type]) => type), \
                   [...target.selectedOptions].map(o => o.value)]";
    let changed = json!(["input", "change"]);

    load_markup(
        &server,
        &tab,
        &format!("<select id=target>{options}</select>{RECORD_EVENTS}"),
    )
    .await;
    let select = tab.find().css("#target").one().await.expect("find");
    for (name, value) in [
        ("a", "a"),
        ("Banana (ripe)", "b"),
        // A value goes before a label.
        ("Apple", "Apple"),
        // The first of two options with the same label.
        ("Elderberry", "e1"),
        ("Fig", "f"),
    ] {
        select.select_options(&[name]).await.expect("select");
        assert_eq!(
            eval(&tab, chosen).await,
            json!([changed, [value]]),
            "{name}"
        );
    }
    for (names, reason) in [
        (
            vec!["Grape"],
            r#"it has "Apple", "Banana (ripe)", "Cherry""#,
        ),
        (vec!["Durian"], "disabled"),
        (vec!["a", "b"], "exactly one"),
        (vec![], "exactly one"),
    ] {
        let refused = refusal(&format!("{names:?}"), select.select_options(&names).await);
        assert!(refused.contains(reason), "{names:?}: {refused}");
    }
    assert_eq!(eval(&tab, chosen).await, json!([[], ["f"]]));
    eval(&tab, "target.disabled = true").await;
    let refused = refusal("a disabled <select>", select.select_options(&["a"]).await);
    assert!(refused.contains("disabled"), "{refused}");

    load_markup(
        &server,
        &tab,
        &format!("<select id=target multiple>{options}</select>{RECORD_EVENTS}"),
    )
    .await;
    let select = tab.find().css("#target").one().await.expect("find");
    select.select_options(&["Fig", "a"]).await.expect("select");
    assert_eq!(eval(&tab, chosen).await, json!([changed, ["a", "f"]]));
    refusal(
        "one of two is absent",
        select.select_options(&["b", "x"]).await,
    );
    assert_eq!(eval(&tab, chosen).await, json!([[], ["a", "f"]]));
    select
        .select_options::<&str>(&[])
        .await
        .expect("select none");
    assert_eq!(eval(&tab, chosen).await, json!([changed, []]));

    let body = tab.find().css("body").one().await.expect("find");
    let refused = refusal("a <body>", body.select_options(&["a"]).await);
    assert!(refused.contains("<body>"), "{refused}");

    browser.close().await;
}
