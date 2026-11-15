//! `Tab::scroll_with` against real Chrome: where the gesture is made decides
//! what it scrolls.

#![cfg(feature = "integration-tests")]
#![allow(clippy::panic)]

use std::time::Duration;

use zendriver::{Browser, ScrollOptions, Tab};
use zendriver_testkit::axum::Router;
use zendriver_testkit::axum::response::Html;
use zendriver_testkit::axum::routing::get;
use zendriver_testkit::{FixtureServer, assert_eventually, eval, launch_for_test, load};

/// A page 3000 px tall and wide with `#box`, a scrollable element whose
/// content is 3000 px tall. The box's left edge is 300 px right of the
/// default point `(100, 100)` of [`Tab::scroll_with`], so a gesture there
/// misses it.
const PAGE: &str = r#"<!doctype html>
<body style="margin: 0; height: 3000px; width: 3000px">
<div id="box" style="position: absolute; left: 400px; top: 50px; width: 300px; height: 300px; overflow-y: scroll">
  <div style="height: 3000px"></div>
</div>
</body>"#;

/// The fixture's one route: `/page`, serving [`PAGE`].
fn routes() -> Router {
    Router::new().route("/page", get(|| async { Html(PAGE) }))
}

/// `[window.scrollY, box.scrollTop]` of [`PAGE`] in `tab`.
async fn offsets(tab: &Tab) -> (f64, f64) {
    let value = eval(
        tab,
        "[window.scrollY, document.getElementById('box').scrollTop]",
    )
    .await;
    serde_json::from_value(value).expect("two numbers")
}

#[tokio::test]
async fn the_gesture_scrolls_what_is_at_its_point() {
    let server = FixtureServer::start_with(routes()).await;
    let browser = launch_for_test(Browser::builder()).await;
    let tab = browser.main_tab();
    load(&tab, &server.url("127.0.0.1", "/page")).await;

    let b = tab
        .select("#box")
        .await
        .expect("#box")
        .bounding_box()
        .await
        .expect("bounding_box")
        .expect("a box");
    tab.scroll_with(ScrollOptions {
        dy: -400.0,
        at: Some((b.x + b.width / 2.0, b.y + b.height / 2.0)),
        ..Default::default()
    })
    .await
    .expect("a gesture at the box's center");
    assert_eventually(Duration::from_secs(5), "the box is scrolled", || async {
        offsets(&tab).await.1 > 0.0
    })
    .await;
    let (page, box_top) = offsets(&tab).await;
    assert_eq!(page, 0.0, "a gesture over the box scrolled the page");

    tab.scroll_down(400.0)
        .await
        .expect("a gesture at (100, 100)");
    assert_eventually(Duration::from_secs(5), "the page is scrolled", || async {
        offsets(&tab).await.0 > 0.0
    })
    .await;
    assert_eq!(
        offsets(&tab).await.1,
        box_top,
        "a gesture beside the box scrolled the box"
    );

    // A negative dx scrolls right.
    tab.scroll_with(ScrollOptions {
        dx: -400.0,
        ..Default::default()
    })
    .await
    .expect("a horizontal gesture at (100, 100)");
    assert_eventually(
        Duration::from_secs(5),
        "the page is scrolled right",
        || async {
            eval(&tab, "window.scrollX")
                .await
                .as_f64()
                .is_some_and(|x| x > 0.0)
        },
    )
    .await;

    let outside = tab
        .scroll_with(ScrollOptions {
            dy: -400.0,
            at: Some((100_000.0, 100.0)),
            ..Default::default()
        })
        .await;
    let refused = outside.expect_err("a gesture outside the viewport");
    assert!(
        refused.to_string().contains("Position out of bounds"),
        "{refused}"
    );
    browser.close().await;
}
