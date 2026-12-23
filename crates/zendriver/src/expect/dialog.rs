//! [`DialogExpectation`], the wait behind [`crate::Tab::expect_dialog`]
//! (gated `expect`).
//!
//! It resolves with the first `Page.javascriptDialogOpening` on the tab's
//! session, whatever the dialog's kind, text and URL.
//!
//! An expectation claims the dialog
//! ([`SessionHandle::claim_next_dialog`]), and hands the claim on to the
//! [`Dialog`] that it resolves with. So the tab's other calls wait for the
//! caller to answer it, instead of failing as they do for a dialog that
//! nobody expects.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::StreamExt;
use tokio::time::Sleep;
use zendriver_transport::{DialogClaim, SessionEvents, SessionHandle};

use crate::dialog::Dialog;
use crate::error::{Result, ZendriverError};

/// Default outer timeout for a [`DialogExpectation`] — matches the rest of
/// the high-level surface (`wait_for_load`, etc).
const DEFAULT_EXPECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Awaitable handle returned by [`crate::Tab::expect_dialog`]. Resolves with
/// the first [`Dialog`] that opens, or [`ZendriverError::Timeout`] if none
/// opens within the configured timeout.
///
/// Implements [`Future`] directly — `.await` works without calling
/// `.matched()`. The `.matched()` accessor exists for parity with the
/// Playwright-style fluent API.
#[derive(Debug)]
#[must_use = "it holds the tab's next dialog back for whoever awaits it"]
pub struct DialogExpectation {
    session: SessionHandle,
    /// The claim on the dialog; `None` once it was handed on.
    claim: Option<DialogClaim>,
    /// The session's `Page.javascriptDialogOpening` events.
    opening: SessionEvents,
    timeout: Duration,
    /// Armed by the first poll, so that [`Self::timeout`] applies.
    sleep: Option<Pin<Box<Sleep>>>,
}

impl DialogExpectation {
    /// Expect the next dialog that opens in `session`.
    pub(crate) fn new(session: &SessionHandle) -> Self {
        let (claim, opening) = session.claim_next_dialog();
        Self {
            session: session.clone(),
            claim: Some(claim),
            opening,
            timeout: DEFAULT_EXPECT_TIMEOUT,
            sleep: None,
        }
    }

    /// Override the default 30s timeout.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let dialog = tab.expect_dialog().timeout(Duration::from_secs(5)).await?;
    /// # let _ = dialog;
    /// # Ok(()) }
    /// ```
    pub fn timeout(mut self, dur: Duration) -> Self {
        self.timeout = dur;
        // Reset any already-armed sleep — the next poll will rebuild it
        // with the new deadline.
        self.sleep = None;
        self
    }

    /// Playwright-style alias for `.await`.
    ///
    /// Functionally identical to awaiting the expectation directly.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let dialog = tab.expect_dialog().matched().await?;
    /// dialog.dismiss().await?;
    /// # Ok(()) }
    /// ```
    pub async fn matched(self) -> Result<Dialog> {
        self.await
    }
}

impl Future for DialogExpectation {
    type Output = Result<Dialog>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        // The event first: if it has come already, return without ever
        // arming the timer.
        if let Poll::Ready(event) = this.opening.poll_next_unpin(cx) {
            return Poll::Ready(match (event, this.claim.take()) {
                (Some(Ok(event)), Some(claim)) => {
                    let info = Arc::new(claim.dialog(&event));
                    Ok(Dialog::new(info, &this.session, Some(claim)))
                }
                // The events ended (the tab closed, the connection died, ...).
                // A dialog may have opened just before, so reporting a plain
                // timeout would be a lie.
                _ => Err(ZendriverError::EventStreamIncomplete),
            });
        }

        // Lazily arm the timer on first poll so `timeout(...)` overrides
        // take effect.
        let timeout = this.timeout;
        let sleep = this
            .sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        match sleep.as_mut().poll(cx) {
            Poll::Ready(()) => {
                // Leave later dialogs to others, even if the caller keeps this.
                this.claim = None;
                Poll::Ready(Err(ZendriverError::Timeout(timeout)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::DialogType;
    use serde_json::json;
    use zendriver_transport::testing::MockConnection;

    /// Open a `prompt` in session `S1` of `mock`.
    async fn open_prompt(mock: &MockConnection) {
        let params = json!({
            "url": "https://example.com/form",
            "message": "What is your name?",
            "type": "prompt",
            "defaultPrompt": "Anonymous",
            "hasBrowserHandler": false,
        });
        mock.emit_event_for_session("Page.javascriptDialogOpening", params, "S1")
            .await;
    }

    /// Register an expectation, open a dialog, and assert that the
    /// expectation resolves with it. A call that needs the page waits for as
    /// long as the caller holds the dialog, and fails once they drop it
    /// without an answer.
    #[tokio::test]
    async fn expect_dialog_resolves_with_the_dialog_and_claims_it() {
        let (mut mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");

        let expectation = DialogExpectation::new(&session);
        let evaluate = tokio::spawn({
            let session = session.clone();
            async move { session.call("Runtime.evaluate", json!({})).await }
        });
        mock.expect_cmd("Runtime.evaluate").await;
        open_prompt(&mock).await;

        let dialog = tokio::time::timeout(Duration::from_secs(2), expectation)
            .await
            .expect("expectation did not resolve within 2s")
            .expect("expectation returned Err");
        assert_eq!(dialog.dialog_type, DialogType::Prompt);
        assert_eq!(dialog.message, "What is your name?");
        assert_eq!(dialog.default_prompt.as_deref(), Some("Anonymous"));
        assert_eq!(dialog.url, "https://example.com/form");

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!evaluate.is_finished(), "the caller may still answer");
        drop(dialog);
        let reply = tokio::time::timeout(Duration::from_secs(2), evaluate).await;
        let error = ZendriverError::from(reply.unwrap().unwrap().unwrap_err());
        assert!(
            matches!(error, ZendriverError::DialogOpen { .. }),
            "{error:?}"
        );
        conn.shutdown();
    }

    /// An expectation that was dropped doesn't claim the dialog.
    #[tokio::test]
    async fn a_dropped_expectation_claims_nothing() {
        let (mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");
        drop(DialogExpectation::new(&session));
        open_prompt(&mock).await;
        tokio::time::timeout(Duration::from_secs(2), session.wait_for_dialog(None))
            .await
            .expect("the dialog is unclaimed");
        conn.shutdown();
    }

    /// Register an expectation, then simulate a transport teardown
    /// (`SessionEnd::Disconnected`, via `MockConnection::disconnect`)
    /// before any dialog opens. The wait must resolve with
    /// `EventStreamIncomplete`, not `Timeout` — we lost the ability to
    /// observe the event, we didn't observe its genuine absence.
    #[tokio::test]
    async fn expect_dialog_returns_event_stream_incomplete_on_disconnect() {
        let (mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");

        let expectation = DialogExpectation::new(&session);

        mock.disconnect();

        let res = tokio::time::timeout(Duration::from_secs(2), expectation)
            .await
            .expect("expectation did not resolve within 2s after disconnect");
        assert!(
            matches!(res, Err(ZendriverError::EventStreamIncomplete)),
            "expected EventStreamIncomplete after transport teardown, got {res:?}",
        );

        conn.shutdown();
    }

    /// Register an expectation with a short timeout, emit no dialog and no
    /// teardown, and assert a genuine no-show still returns
    /// `ZendriverError::Timeout`.
    #[tokio::test]
    async fn expect_dialog_times_out() {
        let (_mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");

        let expectation = DialogExpectation::new(&session).timeout(Duration::from_millis(50));

        let res = expectation.await;
        match res {
            Err(ZendriverError::Timeout(d)) => {
                assert_eq!(d, Duration::from_millis(50));
            }
            other => panic!("expected Timeout(50ms), got {other:?}"),
        }

        conn.shutdown();
    }
}
