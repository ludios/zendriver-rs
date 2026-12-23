//! Which elements the text queries find, against real Chrome: the selectors
//! `text`, `text_exact` and `text_regex`, and the text predicates.

#![cfg(feature = "integration-tests")]
#![allow(clippy::panic)]

use serde_json::json;
use zendriver::query::FindAllBuilder;
use zendriver::{Browser, Tab};
use zendriver_testkit::{
    FixtureServer, SITE_A, TestBrowser, assert_eventually, eval, launch_for_test, load,
};

/// Launch a browser with an empty page whose `<title>` is `title`.
async fn open(server: &FixtureServer, title: &str) -> (TestBrowser, Tab) {
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    load(&tab, &server.url(SITE_A, &format!("/plain?title={title}"))).await;
    (browser, tab)
}

/// What `query` finds in `tab`: each element as its id, or else its tag name.
/// `visible_only` is what to set that option to.
async fn found(query: FindAllBuilder<'_>, visible_only: bool) -> Vec<String> {
    let elements = query
        .visible_only(visible_only)
        .timeout(std::time::Duration::ZERO)
        .many_or_empty()
        .await
        .expect("the query runs");
    let mut names = Vec::new();
    for element in elements {
        names.push(
            element
                .evaluate("el.id || el.localName")
                .await
                .expect("name"),
        );
    }
    names
}

/// Every kind of text query finds the innermost elements with the text, that
/// is, not the elements around those, and not what no person reads. An
/// invisible element doesn't hide a visible one around it.
#[tokio::test]
async fn text_queries_find_the_innermost_elements_that_show_the_text() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "Buy").await;
    // Each page, what is found in it, and what if only visible elements count.
    let cases: [(&str, &[&str], &[&str]); 18] = [
        // Like the "login" link on Hacker News.
        (
            "<table><td><span><a id=a>Buy</a></span></table>",
            &["a"],
            &["a"],
        ),
        (
            "<p id=a>Buy</p><p id=b><b id=c>Buy</b></p>",
            &["a", "c"],
            &["a", "c"],
        ),
        (
            "<script>Buy</script><style>Buy</style><div><script>Buy</script></div>",
            &[],
            &[],
        ),
        ("<noscript>Buy</noscript><template>Buy</template>", &[], &[]),
        // Invisible in one way or another, with nothing visible around it that
        // shows the text.
        ("<div id=a style='display:none'>Buy</div>", &["a"], &[]),
        (
            "<div><b id=a style='display:none'>Buy</b></div>",
            &["a"],
            &[],
        ),
        (
            "<div><b id=a style='visibility:hidden'>Buy</b></div>",
            &["a"],
            &[],
        ),
        ("<div><b id=a style='opacity:0'>Buy</b></div>", &["a"], &[]),
        ("<div style='opacity:0'><b id=a>Buy</b></div>", &["a"], &[]),
        // An invisible copy in a visible element that shows the text too.
        (
            "<button id=a>Buy<i id=b style='display:none'>Buy</i></button>",
            &["a", "b"],
            &["a"],
        ),
        // An element without a box of its own.
        (
            "<button id=a><i id=b style='display:contents'>Buy</i></button>",
            &["a", "b"],
            &["a"],
        ),
        // CSS changes only how the text looks.
        (
            "<b id=a style='text-transform:lowercase'>Buy</b>",
            &["a"],
            &["a"],
        ),
        ("<b id=a>  Buy\n </b>", &["a"], &["a"]),
        // The text is in several elements.
        ("<p id=a><b>B</b><i>uy</i></p>", &["a"], &["a"]),
        // An element shows its value.
        ("<input id=a type=submit value=Buy>", &["a"], &["a"]),
        (
            "<input id=a value=Buy><textarea id=b>Buy</textarea>",
            &["b"],
            &["b"],
        ),
        // The name of an icon, which isn't on the page.
        (
            "<a><svg id=a width=9 height=9><title>Buy</title></svg></a>",
            &["title"],
            &[],
        ),
        // A form whose controls have the names of what the query calls.
        (
            "<form><input name=closest><input name=matches><input name=querySelector>\
             <b id=a>Buy</b></form>",
            &["a"],
            &["a"],
        ),
    ];

    for (body, all, visible) in cases {
        eval(&tab, &format!("document.body.innerHTML = {}", json!(body))).await;
        for (visible_only, expected) in [(false, all), (true, visible)] {
            for (name, query) in [
                ("text", tab.find_all().text("buy")),
                ("text_exact", tab.find_all().text_exact(" Buy ")),
                ("text_regex", tab.find_all().text_regex("^\\s*Buy\\s*$")),
                ("containing_text", tab.find_all().containing_text("Buy")),
                ("text_equals", tab.find_all().text_equals("Buy")),
                ("text_matches", tab.find_all().text_matches("^\\s*Buy\\s*$")),
            ] {
                let found = found(query, visible_only).await;
                assert_eq!(
                    found, expected,
                    "{name}, visible_only({visible_only}): {body}"
                );
            }
        }
    }

    browser.close().await;
}

/// The text of a transparent tooltip doesn't count as text of its button, nor
/// does the tooltip hide the button.
#[tokio::test]
async fn a_transparent_tooltip_doesnt_hide_its_button() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "Plain").await;
    eval(
        &tab,
        "document.body.innerHTML = '<div><button>Save<i style=\"opacity: 0\">Save all</i>\
         </button></div>'",
    )
    .await;

    let save = tab.find_all().text("save");
    assert_eq!(found(save, true).await, ["button"]);
    let all = tab.find_all().text("all");
    assert_eq!(found(all, true).await, [""; 0]);

    browser.close().await;
}

/// A query that waits for a menu item to fade in doesn't settle for the menu
/// around it.
#[tokio::test]
async fn a_query_waits_for_an_item_to_fade_in() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "Plain").await;
    eval(
        &tab,
        "document.body.innerHTML = '<ul><li style=\"opacity: 0\">Settings</li></ul>'; \
         setTimeout(() => document.querySelector('li').style.opacity = 1, 500)",
    )
    .await;

    let item = tab.find().text("settings").visible_only(true).one().await;
    let tag: String = item
        .expect("find")
        .evaluate("el.localName")
        .await
        .expect("tag");
    assert_eq!(tag, "li");

    browser.close().await;
}

/// `text_exact` folds the whitespace of XML, in the needle and on the page,
/// and only that.
#[tokio::test]
async fn text_exact_folds_whitespace_like_xpath() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "Plain").await;
    eval(
        &tab,
        "document.body.innerHTML = '<p id=a>Hello\\n   <b>world</b></p>\
         <p id=b>Hello<br>world</p><p id=c>&nbsp;Hello world</p><p id=d>it\\'s \"it\"</p>'",
    )
    .await;

    for (needle, expected) in [
        ("  Hello \t\n  world  ", &["a", "b"][..]),
        ("\u{a0}Hello world", &["c"]),
        (r#"it's "it""#, &["d"]),
        ("hello world", &[]),
    ] {
        let exact = tab.find_all().text_exact(needle);
        assert_eq!(found(exact, false).await, expected, "text_exact {needle:?}");
        let equals = tab.find_all().text_equals(needle);
        assert_eq!(
            found(equals, false).await,
            expected,
            "text_equals {needle:?}"
        );
    }

    browser.close().await;
}

/// The innermost of the elements that pass all predicates: an element that
/// fails another predicate doesn't count. One asked for by its tag is found
/// even if no person reads it.
#[tokio::test]
async fn text_predicates_combine_with_the_others() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "Plain").await;
    eval(
        &tab,
        "document.body.innerHTML = '<div id=a><div id=b class=card><h2 id=c>Buy</h2></div></div>\
         <script id=d>Buy</script>'",
    )
    .await;

    for (case, (query, expected)) in [
        (tab.find_all().containing_text("Buy"), "c"),
        (tab.find_all().tag("div").containing_text("Buy"), "b"),
        (tab.find_all().tag("div").text_equals_i("buy"), "b"),
        (tab.find_all().attr("id", "a").containing_text("Buy"), "a"),
        (tab.find_all().tag("script").containing_text("Buy"), "d"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(found(query, false).await, [expected], "case {case}");
    }

    browser.close().await;
}

/// The wide cell of the table has exactly the text of its link, and its middle
/// isn't on the link. A click on that text must reach the link.
#[tokio::test]
async fn a_click_on_the_text_of_a_table_cell_follows_its_link() {
    let server = FixtureServer::start().await;
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    for exact in [true, false] {
        load(&tab, &server.url(SITE_A, "/table-link")).await;
        let find = tab.find();
        let find = if exact {
            find.text_exact("README.md")
        } else {
            find.text("readme.md")
        };
        find.one()
            .await
            .expect("find")
            .click()
            .await
            .expect("click");
        assert_eventually(
            std::time::Duration::from_secs(5),
            "the link opens",
            || async { eval(&tab, "document.title").await != json!("Files") },
        )
        .await;
    }

    browser.close().await;
}

/// A `g` flag makes a JavaScript `RegExp`'s `test` start at its
/// `lastIndex`, which a match moves forward. The query reuses one `RegExp`
/// for every element, so each element must still be tested from the start
/// of its own text: all three `<p>`s match, not every other one.
#[tokio::test]
async fn a_global_regex_matches_every_element() {
    let server = FixtureServer::start().await;
    let (browser, tab) = open(&server, "Plain").await;
    eval(
        &tab,
        "document.body.innerHTML = '<p>Buy</p><p>Buy</p><p>Buy</p>'",
    )
    .await;

    let query = tab.find_all().text_regex_with_flags("^Buy$", "g");
    assert_eq!(found(query, false).await, ["p", "p", "p"]);

    browser.close().await;
}
