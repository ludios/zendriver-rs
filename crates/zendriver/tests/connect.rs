//! Connecting to a Chrome that something else launched, against real
//! Chrome.

#![cfg(feature = "integration-tests")]
#![allow(clippy::panic)]

use std::time::Duration;

use futures::StreamExt;
use tokio::time::timeout;
use zendriver::{Browser, BrowserError, NetworkDeliveryBoundary, NetworkEvent, ZendriverError};
use zendriver_testkit::{FixtureServer, launch_for_test};

/// Far less than an expectation's default timeout.
const PROMPTLY: Duration = Duration::from_secs(5);

/// The DevTools HTTP address of `browser`, as Chrome's
/// `--remote-debugging-port` serves it.
fn http_endpoint(browser: &Browser) -> String {
    let inspector = browser.main_tab().inspector_url().expect("inspector url");
    let host_port = inspector
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("unexpected inspector url {inspector}"));
    format!("http://{host_port}")
}

/// `connect` with the DevTools HTTP address reaches the browser (BR #1).
#[tokio::test]
async fn connect_by_http_url() {
    let browser = launch_for_test(Browser::builder()).await;
    let connected = Browser::connect(http_endpoint(&browser))
        .await
        .expect("connect by HTTP URL");
    let tab = connected.new_tab().await.expect("new_tab");
    let two: i64 = tab.evaluate_main("1 + 1").await.expect("evaluate_main");
    assert_eq!(two, 2);
    connected.close().await.expect("close the connection");
    browser.close().await;
}

/// `connect` to an HTTP server that isn't Chrome's DevTools fails with an
/// error that names the endpoint and says what the server answered.
#[tokio::test]
async fn connect_to_another_http_server_says_what_it_answered() {
    let server = FixtureServer::start().await;
    let endpoint = format!("http://127.0.0.1:{}", server.port());
    match Browser::connect(endpoint.clone()).await {
        Err(ZendriverError::Browser(BrowserError::ConnectEndpoint {
            endpoint: named,
            reason,
        })) => {
            assert_eq!(named, endpoint);
            assert!(reason.contains("404 Not Found"), "{reason}");
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("connected to the fixture server"),
    }
}

/// `connect` sets up a tab for each page that is open when it connects.
#[tokio::test]
async fn connect_sets_up_a_tab_for_each_open_page() {
    let browser = launch_for_test(Browser::builder()).await;
    let second = browser.new_tab().await.expect("new_tab");
    let mut open = vec![browser.main_tab().target_id().to_string()];
    open.push(second.target_id().to_string());
    open.sort();

    let connected = Browser::connect(http_endpoint(&browser))
        .await
        .expect("connect by HTTP URL");
    let mut tabs: Vec<String> = connected
        .tabs()
        .await
        .iter()
        .map(|t| t.target_id().to_string())
        .collect();
    tabs.sort();
    assert_eq!(tabs, open);
    connected.close().await.expect("close the connection");
    browser.close().await;
}

/// Ending a connection to a Chrome that goes on running, by `close()` or by
/// dropping the `Browser`, ends what was waiting on a tab that the caller
/// still holds: an expectation fails with `EventStreamIncomplete`, and a
/// monitor's last event says that the connection ended. Chrome's own exit
/// can't be what ends them here.
#[tokio::test]
async fn ending_a_connection_ends_the_waits_on_a_tab() {
    let browser = launch_for_test(Browser::builder()).await;
    for by_close in [true, false] {
        let connected = Browser::connect(http_endpoint(&browser))
            .await
            .expect("connect by HTTP URL");
        let tab = connected.main_tab();
        let expectation = tab.expect_request("never-requested");
        let monitor = tab.monitor().start().await.expect("start a monitor");

        if by_close {
            connected.close().await.expect("close the connection");
        } else {
            drop(connected);
        }
        let matched = timeout(PROMPTLY, expectation.matched())
            .await
            .expect("the expectation outlived the connection");
        assert!(
            matches!(matched, Err(ZendriverError::EventStreamIncomplete)),
            "closed: {by_close}: {matched:?}"
        );
        let events: Vec<NetworkEvent> = timeout(PROMPTLY, monitor.collect())
            .await
            .expect("the monitor's stream outlived the connection");
        assert!(
            matches!(
                events.last(),
                Some(NetworkEvent::DeliveryBoundary(
                    NetworkDeliveryBoundary::Disconnected { .. }
                        | NetworkDeliveryBoundary::Shutdown { .. }
                ))
            ),
            "closed: {by_close}: {events:?}"
        );
    }
    let two: i64 = browser
        .main_tab()
        .evaluate_main("1 + 1")
        .await
        .expect("Chrome goes on running");
    assert_eq!(two, 2);
    browser.close().await;
}
