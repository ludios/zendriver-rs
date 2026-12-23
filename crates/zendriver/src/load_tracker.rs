//! Whether one frame is loading, followed from Chrome's
//! `Page.frameStartedLoading` / `Page.frameStoppedLoading` — internal.
//!
//! Chrome (checked on 156) sends that pair for every kind of navigation of
//! a frame: cross-document, same-document (fragment, `pushState`),
//! back/forward (including a back-forward-cache restore), reload, a
//! download, and an error page. A navigation that starts while another is
//! loading sends a second start and no stop in between. So the frame is
//! loading exactly when a start has arrived since the last stop.
//!
//! A tracker gets the events of its session that arrive after it is
//! created, in order and without gaps until its subscription ends
//! ([`SessionHandle::events`]), so create it before the action that
//! navigates. A tracker for a load that may have begun before it was
//! created asks the page first whether that load has finished
//! ([`Initial::has_finished`]).

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::Peekable;
use futures::{FutureExt, Stream, StreamExt};
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::warn;
use zendriver_transport::{CallError, DialogInfo, SessionEnd, SessionHandle};

use crate::dialog::unless_dialog;
use crate::error::{Result, ZendriverError, wait_ended};

/// What happened to the followed frame, as far as its events tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Started,
    Stopped,
    /// The session's events ended, for this reason. No change follows it.
    Ended(SessionEnd),
}

/// What a [`LoadTracker`] knows of its load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    Loading,
    Loaded,
    /// The session's events ended, for this reason, while it was loading.
    Ended(SessionEnd),
}

/// Whether the current document has loaded: `"complete"` if so.
const READY_STATE: &str = "document.readyState";

/// Whether a new tab has left `about:blank` and loaded: `"complete"` if so.
const LEFT_BLANK: &str = "location.href === 'about:blank' ? 'blank' : document.readyState";

/// The load a [`LoadTracker`] waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Initial {
    /// A navigation the caller is about to start: loading until it starts
    /// and then stops. A stop before the start belongs to an earlier load.
    Navigating,
    /// A new tab's first navigation, which may not have started: loading
    /// until the page has left `about:blank` and loaded, or a stop arrives.
    NewTab,
    /// The first load of a tab that a page has opened and that hasn't
    /// started to run: loading until a stop arrives, or the tab is at
    /// `about:blank`, which is then a page like any other. Chrome sends a stop
    /// also when the tab doesn't get a page (a download, a site that responds
    /// with 204), but doesn't always send a start (seen with Chrome 159).
    Popup,
    /// The current document's: loading until it has loaded, or a stop
    /// arrives.
    Current,
}

impl Initial {
    /// Ask Chrome on `session` whether this load, which may have begun
    /// before the tracker, has finished already. Turns the Page domain on
    /// first, so that every event after the answer is delivered.
    async fn has_finished(self, session: &SessionHandle) -> Result<bool, CallError> {
        if self == Self::Navigating {
            return Ok(false);
        }
        let ask = |method, params| session.call_through_dialogs(method, params);
        ask("Page.enable", json!({})).await?;
        let expression = match self {
            Self::NewTab => LEFT_BLANK,
            Self::Navigating | Self::Current => READY_STATE,
            // The page can't tell: until its site responds, it is a blank
            // document too. Chrome gives the target the URL `about:blank`
            // only once it is there for good, and an empty one before that.
            Self::Popup => {
                let info = ask("Target.getTargetInfo", json!({})).await?;
                let url = info["targetInfo"]["url"].as_str().unwrap_or_default();
                return Ok(url.starts_with("about:blank"));
            }
        };
        let params = json!({ "expression": expression, "returnByValue": true });
        let reply = ask("Runtime.evaluate", params).await?;
        Ok(reply["result"]["value"] == "complete")
    }
}

/// The changes of frame `frame_id` that `session` receives from now on, in
/// the order Chrome sent them, ending with [`Change::Ended`].
fn changes(
    session: &SessionHandle,
    frame_id: &str,
) -> impl Stream<Item = Change> + Send + Unpin + use<> {
    let frame_id = frame_id.to_owned();
    let events = session.events(&["Page.frameStartedLoading", "Page.frameStoppedLoading"]);
    Box::pin(events.filter_map(move |next| {
        let change = match next {
            Err(end) => Some(Change::Ended(end)),
            Ok(event) if event.params["frameId"] != frame_id.as_str() => None,
            Ok(event) => match event.method.as_str() {
                "Page.frameStartedLoading" => Some(Change::Started),
                "Page.frameStoppedLoading" => Some(Change::Stopped),
                other => unreachable!("not subscribed to {other}"),
            },
        };
        std::future::ready(change)
    }))
}

/// Whether a change is already waiting in `changes`, without waiting for
/// one.
fn change_queued(changes: &mut Peekable<impl Stream<Item = Change> + Unpin>) -> bool {
    Pin::new(changes).peek().now_or_never().flatten().is_some()
}

/// Feed `changes` into `load`, for the load `initial`. `session` is the
/// one the changes come from, for [`Initial::has_finished`].
async fn follow(
    changes: impl Stream<Item = Change> + Unpin,
    session: SessionHandle,
    initial: Initial,
    load: watch::Sender<Load>,
) {
    let mut changes = changes.peekable();
    let finished = initial.has_finished(&session).await.unwrap_or_else(|e| {
        if !matches!(e, CallError::Transport(_)) {
            warn!(error = %e, ?initial, "Chrome didn't say whether the frame has loaded; taking it as loading");
        }
        false
    });
    // A change that arrived while Chrome answered is newer than the answer,
    // so the frame stays loading until that change is taken.
    if finished && !change_queued(&mut changes) {
        load.send_replace(Load::Loaded);
    }
    // Whether a stop ends the load the tracker waits for: for a navigation,
    // only once the navigation has started.
    let mut started = initial != Initial::Navigating;
    while let Some(change) = changes.next().await {
        match change {
            Change::Started => {
                started = true;
                load.send_replace(Load::Loading);
            }
            Change::Stopped => {
                if started {
                    load.send_replace(Load::Loaded);
                }
            }
            Change::Ended(end) => {
                // A load that finished stays finished.
                load.send_if_modified(|load| {
                    let loading = *load == Load::Loading;
                    if loading {
                        *load = Load::Ended(end);
                    }
                    loading
                });
                return;
            }
        }
    }
}

/// Wait for the next `Page.frameStoppedLoading` of frame `frame_id` on
/// `session`, whatever started that load.
///
/// # Errors
///
/// [`ZendriverError::Timeout`] if none arrives within `within`; the error
/// of [`wait_ended`] if the session's events end first, and that of
/// [`unless_dialog`] if a dialog is open.
pub(crate) async fn next_stop(
    session: &SessionHandle,
    frame_id: &str,
    within: Duration,
) -> Result<()> {
    let mut changes = changes(session, frame_id);
    let stop = async {
        while let Some(change) = changes.next().await {
            match change {
                Change::Started => {}
                Change::Stopped => return Ok(()),
                Change::Ended(end) => return Err(wait_ended(end, "the frame to load")),
            }
        }
        Err(wait_ended(SessionEnd::Shutdown, "the frame to load"))
    };
    tokio::time::timeout(within, unless_dialog(session, None, stop))
        .await
        .unwrap_or(Err(ZendriverError::Timeout(within)))
}

/// Follows whether one frame is loading, in a task that runs until the
/// tracker is dropped or the session's events end.
#[derive(Debug)]
pub(crate) struct LoadTracker {
    /// The followed frame's session.
    session: SessionHandle,
    /// The dialog that was open before the navigation. Chrome closes it when
    /// the new document replaces the old one, which can be after its reply
    /// to the command that navigates.
    old_dialog: Option<Arc<DialogInfo>>,
    load: watch::Receiver<Load>,
    task: JoinHandle<()>,
}

impl LoadTracker {
    /// Follow frame `frame_id` on `session`, starting from `initial`.
    fn start(session: &SessionHandle, frame_id: &str, initial: Initial) -> Self {
        let changes = changes(session, frame_id);
        let (load_tx, load) = watch::channel(Load::Loading);
        let task = tokio::spawn(follow(changes, session.clone(), initial, load_tx));
        Self {
            session: session.clone(),
            old_dialog: None,
            load,
            task,
        }
    }

    /// For a caller that is about to start a navigation of the main frame,
    /// whose id is `frame_id`, on `session`: loading until a load starts
    /// and then stops (normally that navigation's; TODO.md lists the ways
    /// another load's can count instead).
    pub(crate) fn before_navigating(session: &SessionHandle, frame_id: &str) -> Self {
        let mut tracker = Self::start(session, frame_id, Initial::Navigating);
        tracker.old_dialog = session.open_dialog();
        tracker
    }

    /// For a new tab, whose main frame's id is `frame_id`, on `session`:
    /// loading until its first navigation, which may not have started, has
    /// left `about:blank` and loaded. Asks the page in the tracker's task;
    /// the caller doesn't wait for the answer.
    pub(crate) fn for_new_tab(session: &SessionHandle, frame_id: &str) -> Self {
        Self::start(session, frame_id, Initial::NewTab)
    }

    /// For a tab that a page has opened, and that Chrome hasn't started to
    /// run yet; its main frame's id is `frame_id`, on `session`: loading
    /// until its first load has ended.
    pub(crate) fn for_popup(session: &SessionHandle, frame_id: &str) -> Self {
        Self::start(session, frame_id, Initial::Popup)
    }

    /// For the current document of frame `frame_id` on `session`: loading
    /// until it has loaded. Asks the page in the tracker's task; the caller
    /// doesn't wait for the answer.
    pub(crate) fn current(session: &SessionHandle, frame_id: &str) -> Self {
        Self::start(session, frame_id, Initial::Current)
    }

    /// The dialog that was open before the navigation, if there was one.
    pub(crate) fn old_dialog(&self) -> Option<&Arc<DialogInfo>> {
        self.old_dialog.as_ref()
    }

    /// Wait until the frame isn't loading. This can be called again after an
    /// error, e.g. once the dialog that held the load up is closed.
    ///
    /// # Errors
    ///
    /// [`ZendriverError::Timeout`] if it is still loading after `within`;
    /// the error of [`wait_ended`] if the session's events end first, and
    /// that of [`unless_dialog`] if a dialog holds the load up.
    pub(crate) async fn wait(&mut self, within: Duration) -> Result<()> {
        let settled = async {
            match self.load.wait_for(|load| *load != Load::Loading).await {
                Err(_) => Err(ZendriverError::Navigation(
                    "the frame's load tracker stopped while waiting for it to load".into(),
                )),
                Ok(load) => match *load {
                    Load::Ended(end) => Err(wait_ended(end, "the frame to load")),
                    Load::Loading | Load::Loaded => Ok(()),
                },
            }
        };
        tokio::time::timeout(
            within,
            unless_dialog(&self.session, self.old_dialog.as_ref(), settled),
        )
        .await
        .unwrap_or(Err(ZendriverError::Timeout(within)))
    }
}

impl Drop for LoadTracker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::Value;
    use zendriver_transport::testing::MockConnection;

    const SHORT: Duration = Duration::from_millis(200);
    const LONG: Duration = Duration::from_secs(5);

    /// Emit `Page.frame{Started,Stopped}Loading` for `frame` on `session`.
    async fn emit(mock: &MockConnection, started: bool, frame: &str, session: &str) {
        let method = if started {
            "Page.frameStartedLoading"
        } else {
            "Page.frameStoppedLoading"
        };
        mock.emit_event_for_session(method, json!({ "frameId": frame }), session)
            .await;
    }
    /// A stop that arrives before the navigation's start belongs to an
    /// earlier load, and doesn't end the wait.
    #[tokio::test]
    async fn before_navigating_ignores_a_stop_before_the_start() {
        let (mock, conn) = MockConnection::pair();
        let mut tracker =
            LoadTracker::before_navigating(&SessionHandle::new(conn.clone(), "S1"), "F");
        emit(&mock, false, "F", "S1").await;
        let res = tracker.wait(SHORT).await;
        assert!(matches!(res, Err(ZendriverError::Timeout(_))), "{res:?}");
        conn.shutdown();
    }

    /// Only the followed frame on the followed session counts.
    #[tokio::test]
    async fn before_navigating_ends_at_the_frames_own_stop() {
        let (mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");
        let mut tracker = LoadTracker::before_navigating(&session, "F");
        emit(&mock, true, "F", "S1").await;
        emit(&mock, false, "G", "S1").await;
        emit(&mock, false, "F", "S2").await;
        let res = tracker.wait(SHORT).await;
        assert!(matches!(res, Err(ZendriverError::Timeout(_))), "{res:?}");

        let mut tracker = LoadTracker::before_navigating(&session, "F");
        emit(&mock, true, "F", "S1").await;
        emit(&mock, false, "F", "S1").await;
        tracker.wait(LONG).await.expect("the frame's own stop");
        conn.shutdown();
    }

    /// The tracker for the current document, or a new tab's, enables Page,
    /// asks the page, and starts from what it says: `"complete"` is loaded,
    /// anything else loading until a stop arrives.
    #[tokio::test]
    async fn current_and_new_tab_start_from_the_page() {
        let cases = [
            (false, READY_STATE, "complete", true),
            (false, READY_STATE, "loading", false),
            (true, LEFT_BLANK, "complete", true),
            (true, LEFT_BLANK, "blank", false),
        ];
        for (new_tab, expression, value, loaded) in cases {
            let (mut mock, conn) = MockConnection::pair();
            let session = SessionHandle::new(conn.clone(), "S1");
            let mut tracker = if new_tab {
                LoadTracker::for_new_tab(&session, "F")
            } else {
                LoadTracker::current(&session, "F")
            };
            let id = mock.expect_cmd("Page.enable").await;
            mock.reply(id, json!({})).await;
            let id = mock.expect_cmd("Runtime.evaluate").await;
            assert_eq!(mock.last_sent()["params"]["expression"], expression);
            mock.reply(id, json!({ "result": { "value": Value::from(value) } }))
                .await;
            if loaded {
                tracker.wait(LONG).await.expect("already loaded");
            } else {
                let waiting = tokio::spawn(async move { tracker.wait(LONG).await });
                emit(&mock, false, "F", "S1").await;
                waiting.await.unwrap().expect("loaded after it stopped");
            }
            conn.shutdown();
        }
    }

    /// Wait for the tracker to send `method`, and reply `reply`.
    async fn answer(mock: &mut MockConnection, method: &str, reply: Value) {
        let id = tokio::time::timeout(LONG, mock.expect_cmd(method))
            .await
            .unwrap_or_else(|_| panic!("the tracker didn't send {method}"));
        mock.reply(id, reply).await;
    }

    /// A change that arrives while the page answers is newer than the
    /// answer: a start that comes in while the tracker for the current
    /// document asks the page keeps it loading, though the page then says
    /// complete. (Only the outcome is checked: the tracker must not publish
    /// "loaded" before it takes the start, but on this test's current-thread
    /// runtime, no waiter could run in between anyway.)
    #[tokio::test]
    async fn a_start_during_the_question_beats_the_answer() {
        let (mut mock, conn) = MockConnection::pair();
        let mut tracker = LoadTracker::current(&SessionHandle::new(conn.clone(), "S1"), "F");
        answer(&mut mock, "Page.enable", json!({})).await;
        let id = tokio::time::timeout(LONG, mock.expect_cmd("Runtime.evaluate"))
            .await
            .expect("no question");
        // Chrome sends the event before the reply.
        emit(&mock, true, "F", "S1").await;
        mock.reply(id, json!({ "result": { "value": "complete" } }))
            .await;
        let res = tracker.wait(SHORT).await;
        assert!(matches!(res, Err(ZendriverError::Timeout(_))), "{res:?}");
        conn.shutdown();
    }

    /// The tracker for a tab that a page opens asks Chrome for the target's
    /// URL: at `about:blank`, the tab has loaded; with none yet, it is loading
    /// until a stop arrives, though Chrome didn't send a start.
    #[tokio::test]
    async fn a_popups_first_load_ends_at_about_blank_or_a_stop() {
        for (url, loaded) in [("about:blank", true), ("", false)] {
            let (mut mock, conn) = MockConnection::pair();
            let mut tracker = LoadTracker::for_popup(&SessionHandle::new(conn.clone(), "S1"), "F");
            answer(&mut mock, "Page.enable", json!({})).await;
            let info = json!({ "targetInfo": { "url": url } });
            answer(&mut mock, "Target.getTargetInfo", info).await;
            let early = tracker.wait(SHORT).await;
            assert_eq!(early.is_ok(), loaded, "at {url:?}: {early:?}");
            emit(&mock, false, "F", "S1").await;
            tracker.wait(LONG).await.expect("loaded after it stopped");
            conn.shutdown();
        }
    }

    /// When the page can't answer, the frame counts as loading until a stop
    /// arrives.
    #[tokio::test]
    async fn a_failed_question_waits_for_a_stop() {
        let (mut mock, conn) = MockConnection::pair();
        let mut tracker = LoadTracker::current(&SessionHandle::new(conn.clone(), "S1"), "F");
        let id = tokio::time::timeout(LONG, mock.expect_cmd("Page.enable"))
            .await
            .expect("no question");
        mock.reply_err(id, -32000, "No session with given id").await;
        let waiting = tokio::spawn(async move { tracker.wait(LONG).await });
        tokio::time::sleep(SHORT).await;
        assert!(!waiting.is_finished(), "loaded without an answer or a stop");
        emit(&mock, false, "F", "S1").await;
        waiting.await.unwrap().expect("loaded after it stopped");
        conn.shutdown();
    }

    /// When the socket dies, the wait ends at once with an error rather than
    /// at its timeout.
    #[tokio::test]
    async fn wait_ends_when_the_connection_dies() {
        let (mock, conn) = MockConnection::pair();
        let mut tracker =
            LoadTracker::before_navigating(&SessionHandle::new(conn.clone(), "S1"), "F");
        mock.disconnect();
        let res = tracker.wait(LONG).await;
        assert!(matches!(res, Err(ZendriverError::Navigation(_))), "{res:?}");
    }

    /// And when the connection is shut down.
    #[tokio::test]
    async fn wait_ends_when_the_connection_is_shut_down() {
        let (_mock, conn) = MockConnection::pair();
        let mut tracker =
            LoadTracker::before_navigating(&SessionHandle::new(conn.clone(), "S1"), "F");
        conn.shutdown();
        let res = tokio::time::timeout(LONG, tracker.wait(LONG))
            .await
            .unwrap();
        assert!(matches!(res, Err(ZendriverError::Navigation(_))), "{res:?}");
    }

    /// And when Chrome detaches the session (as `Tab::close` makes it do).
    #[tokio::test]
    async fn wait_ends_when_chrome_detaches_the_session() {
        let (mock, conn) = MockConnection::pair();
        let mut tracker = LoadTracker::before_navigating(&SessionHandle::new(conn, "S1"), "F");
        mock.emit_event("Target.detachedFromTarget", json!({ "sessionId": "S1" }))
            .await;
        let res = tokio::time::timeout(LONG, tracker.wait(LONG))
            .await
            .unwrap();
        assert!(matches!(res, Err(ZendriverError::Navigation(_))), "{res:?}");
    }

    /// And when a reconnect moves the connection to a new socket, where the
    /// session doesn't exist.
    #[tokio::test]
    async fn wait_ends_at_a_reconnect() {
        let (mut mock, conn) = MockConnection::pair();
        let mut tracker =
            LoadTracker::before_navigating(&SessionHandle::new(conn.clone(), "S1"), "F");
        mock.reconnect(&conn);
        let res = tokio::time::timeout(LONG, tracker.wait(LONG))
            .await
            .unwrap();
        assert!(matches!(res, Err(ZendriverError::Navigation(_))), "{res:?}");
    }

    /// A second start keeps the frame loading, and a start after the stop
    /// makes it loading again: only the last stop counts.
    #[tokio::test]
    async fn only_a_stop_after_every_start_ends_the_load() {
        let (mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");
        let tracker = LoadTracker::before_navigating(&session, "F");
        let mut load = tracker.load.clone();
        for (started, expected) in [
            (true, Load::Loading),
            (true, Load::Loading),
            (false, Load::Loaded),
            (true, Load::Loading),
            (false, Load::Loaded),
        ] {
            emit(&mock, started, "F", "S1").await;
            let seen = tokio::time::timeout(LONG, load.changed()).await;
            assert!(seen.is_ok(), "no change after {started}");
            assert_eq!(*load.borrow_and_update(), expected);
        }
        conn.shutdown();
    }

    /// A wait whose events overflowed their queue can't tell whether the
    /// frame loaded: `EventStreamIncomplete`, not `Navigation`.
    #[tokio::test]
    async fn wait_reports_an_overflow_as_incomplete() {
        let (mock, conn) = MockConnection::pair_with_session_queue_capacity(1);
        let mut tracker =
            LoadTracker::before_navigating(&SessionHandle::new(conn.clone(), "S1"), "F");
        for _ in 0..3 {
            emit(&mock, true, "F", "S1").await;
        }
        let res = tokio::time::timeout(LONG, tracker.wait(LONG))
            .await
            .unwrap();
        assert!(
            matches!(res, Err(ZendriverError::EventStreamIncomplete)),
            "{res:?}"
        );
        conn.shutdown();
    }
}
