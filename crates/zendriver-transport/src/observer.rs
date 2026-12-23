//! [`TargetObserver`] trait — fires on each new attached target while the
//! target is paused at the debugger.

use std::sync::{Mutex, PoisonError};

use serde_json::Value;
use tokio::sync::oneshot;
use tracing::debug;

use crate::connection::Connection;
use crate::error::CallError;
use crate::frame::CdpRpcError;

/// Observer fired on every new [`Target.attachedToTarget`] event before the
/// debugger releases the target.
///
/// The actor walks every registered observer serially (registration order)
/// on each new target. An observer can fail three ways: it returns `Err`, it
/// panics, or it exceeds the observer timeout. `Err` and panics always fail
/// the target's setup: the actor stops the chain, so later observers don't
/// run, and closes the target if it is a tab that a page has opened, or else
/// detaches from it. (A detached tab runs without its setup, and nobody would
/// ever close one that a page has opened.) What happens on
/// *timeout* depends on [`TargetObserver::failure_policy`]:
/// [`ObserverFailurePolicy::Required`] (the default) also fails the setup;
/// [`ObserverFailurePolicy::BestEffort`] fails open on timeout only — the
/// actor skips just that one observer and continues on to the rest of the
/// chain (registration order preserved), then releases the debugger once
/// every remaining observer has run, so a non-critical, slow observer can't
/// hang the target *or* block observers registered after it.
///
/// One kind of target can't be set up like that: a tab that can't reach its
/// opener, as a `target="_blank"` link opens it. Chrome answers most commands
/// to it only after its release, once its site has responded. An observer
/// sets it up with [`PausedSession::apply`], which doesn't wait for such an
/// answer. The transport awaits the answers after the release, and one that
/// is a refusal fails the setup too. So such a tab may run for a moment before
/// the transport closes it.
///
/// `zendriver-stealth::StealthObserver` implements this trait to install
/// patches on every new page target before the page's first script runs.
///
/// Reachable via `zendriver`'s re-exports (`zendriver::TargetObserver`) — prefer
/// that over depending on this crate directly; see the crate-root docs.
///
/// [`Target.attachedToTarget`]: https://chromedevtools.github.io/devtools-protocol/tot/Target/#event-attachedToTarget
#[async_trait::async_trait]
pub trait TargetObserver: Send + Sync {
    /// Called once per new target, after attach and before debugger release.
    /// Observer MUST complete and return before the target resumes execution.
    /// Observers run serially in registration order; returning `Err` fails the
    /// target's setup.
    async fn on_target_attached(&self, session: PausedSession<'_>) -> Result<(), ObserverError>;

    /// Called when a target detaches. Default: no-op.
    async fn on_target_detached(&self, _session_id: &str) {}

    /// Called when the setup of the target of session `session_id` has
    /// ended, for every observer in the chain. Default: no-op.
    ///
    /// `outcome` is `Ok` once the target runs and Chrome has accepted every
    /// command that an observer gave to [`PausedSession::apply`]. For a tab
    /// that can't reach its opener, that takes until its site has responded,
    /// which may be never. It is `Err` when the setup failed; the transport
    /// detaches or closes the target once this has returned for every
    /// observer. (Then the chain may have stopped before this observer's
    /// [`Self::on_target_attached`].)
    ///
    /// Not called for a target that went away during its setup.
    async fn on_target_setup_ended(&self, _session_id: &str, _outcome: Result<(), &ObserverError>) {
    }

    /// Stable identifier used in actor diagnostics (`error!` / `warn!` records).
    fn name(&self) -> &'static str;

    /// How the actor should treat this observer when its `on_target_attached`
    /// future exceeds the observer timeout.
    ///
    /// Defaults to [`ObserverFailurePolicy::Required`] — fail closed. This is
    /// a **behavior change** for any pre-existing impl that doesn't override
    /// this method: a hung observer used to be silently skipped (the actor
    /// released the debugger and the page ran without that observer's setup);
    /// now it fails the target's setup, the same way an `Err` or panic
    /// already did. Override to return [`ObserverFailurePolicy::BestEffort`]
    /// to opt a specific, non-critical observer back into the old fail-open
    /// timeout behavior: the actor logs and skips *only this observer*, then
    /// continues running the rest of the chain (registration order
    /// preserved) exactly as if it had returned `Ok`. Errors and panics are
    /// unaffected by this policy — they always fail the setup regardless of
    /// which variant is returned here.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use zendriver_transport::{
    ///     ObserverError, ObserverFailurePolicy, PausedSession, TargetObserver,
    /// };
    ///
    /// /// A telemetry hook: nice to have, but must never block a page from
    /// /// loading if it hangs.
    /// struct OptionalTelemetry;
    ///
    /// #[async_trait::async_trait]
    /// impl TargetObserver for OptionalTelemetry {
    ///     async fn on_target_attached(
    ///         &self,
    ///         _session: PausedSession<'_>,
    ///     ) -> Result<(), ObserverError> {
    ///         Ok(())
    ///     }
    ///
    ///     fn name(&self) -> &'static str {
    ///         "optional-telemetry"
    ///     }
    ///
    ///     fn failure_policy(&self) -> ObserverFailurePolicy {
    ///         ObserverFailurePolicy::BestEffort
    ///     }
    /// }
    /// ```
    fn failure_policy(&self) -> ObserverFailurePolicy {
        ObserverFailurePolicy::Required
    }
}

/// How the actor reacts when a [`TargetObserver`] exceeds the observer
/// timeout — see [`TargetObserver::failure_policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ObserverFailurePolicy {
    /// Fail closed (the default): a timeout is treated the same as an `Err`
    /// or a panic — it fails the target's setup.
    Required,
    /// Fail open on timeout only: the actor logs a warning and skips *just
    /// this observer*, then continues running any observers registered
    /// after it (registration order preserved) exactly as if this one had
    /// returned `Ok`. The debugger is released
    /// (`Runtime.runIfWaitingForDebugger`) once the rest of the chain has
    /// run, so the page runs without this observer's setup rather than
    /// being detached — and observers later in the chain are not abandoned
    /// on account of this one's timeout. Errors and panics from this
    /// observer still fail the setup — only the timeout branch is relaxed.
    BestEffort,
}

/// A command that [`PausedSession::apply`] has sent and whose answer the
/// actor awaits after the target's release.
#[derive(Debug)]
pub(crate) struct Unanswered {
    /// The [`TargetObserver::name`] of the observer that sent it.
    pub(crate) observer: &'static str,
    pub(crate) method: String,
    /// Gets the answer; closes without one if the connection's actor dies.
    pub(crate) reply: oneshot::Receiver<Result<Value, CdpRpcError>>,
    /// Whether a refusal doesn't matter.
    pub(crate) tolerates: fn(&CallError) -> bool,
}

/// Turn `answer`, Chrome's answer to the setup command `method`, into the
/// result of the setup. A refusal for which `tolerates` returns `true` counts
/// as success.
pub(crate) fn check_answer(
    method: String,
    answer: Result<Value, CallError>,
    tolerates: fn(&CallError) -> bool,
) -> Result<(), ObserverError> {
    match answer {
        Ok(_) => Ok(()),
        Err(error @ CallError::Rpc(..)) if tolerates(&error) => {
            debug!(%method, %error, "Chrome refused a setup command that isn't required");
            Ok(())
        }
        Err(error @ CallError::Rpc(..)) => Err(ObserverError::Refused { method, error }),
        Err(error) => Err(ObserverError::Call(error)),
    }
}

/// Scope passed to [`TargetObserver::on_target_attached`] — a session whose
/// target is paused at the debugger (unless [`Self::waiting_for_debugger`] is
/// `false`), plus a back-reference to the connection for CDP calls scoped to
/// that session.
#[derive(Debug)]
pub struct PausedSession<'a> {
    /// CDP `sessionId` for the newly attached target.
    pub session_id: &'a str,
    /// Decoded `targetInfo` payload (target id, kind, url, ...).
    pub target_info: &'a TargetInfo,
    /// Whether the target is paused at its start, until the observers have
    /// run. `false` for one that was running already when zendriver attached
    /// to it, as after a `connect` or a reconnect.
    pub waiting_for_debugger: bool,
    pub(crate) conn: &'a Connection,
    /// The [`Connection::connection_generation`] whose socket attached the
    /// session.
    pub(crate) generation: u64,
    /// The [`TargetObserver::name`] of the observer this was made for.
    pub(crate) observer: &'static str,
    /// Where [`Self::apply`] puts the commands whose answers the actor awaits
    /// after the release. `None` if Chrome answers while the target is
    /// paused.
    pub(crate) unanswered: Option<&'a Mutex<Vec<Unanswered>>>,
}

impl<'a> PausedSession<'a> {
    /// Send `method`, a command that sets the target up, with `params`, and
    /// have a refusal fail the target's setup.
    ///
    /// Waits for Chrome's answer, unless the target is one to which Chrome
    /// answers only after the release (see [`Self::answers_while_paused`]).
    /// For such a target, this returns once the command is on its way; the
    /// transport awaits the answer after the release, and fails the setup by
    /// itself if it is an error.
    ///
    /// Either way, Chrome gets the commands in the order of the calls, and one
    /// that sets a page up (`Page.addScriptToEvaluateOnNewDocument`, an
    /// `Emulation` override) takes effect before the page's first script. But
    /// what `Runtime.evaluate` runs, for example, may run after that script
    /// on a target that answers late. And a tab from a Ctrl, Shift or middle
    /// click on a link has sent its first request already when Chrome reports
    /// it, so that request goes out without the setup, and if the site
    /// responds at once, the page's first scripts run without it too.
    ///
    /// # Errors
    ///
    /// [`ObserverError::Refused`] if Chrome has answered with an error, and
    /// [`ObserverError::Call`] if it couldn't answer: for the observer to
    /// return, since only that fails the setup.
    pub async fn apply(
        &self,
        method: impl Into<String>,
        params: Value,
    ) -> Result<(), ObserverError> {
        self.apply_tolerating(method, params, |_| false).await
    }

    /// [`Self::apply`], but a refusal ([`CallError::Rpc`]) for which
    /// `tolerates` returns `true` counts as success.
    ///
    /// # Errors
    ///
    /// Those of [`Self::apply`].
    pub async fn apply_tolerating(
        &self,
        method: impl Into<String>,
        params: Value,
        tolerates: fn(&CallError) -> bool,
    ) -> Result<(), ObserverError> {
        let method = method.into();
        let Some(unanswered) = self.unanswered else {
            let answer = self.call(method.clone(), params).await;
            return check_answer(method, answer, tolerates);
        };
        let session_id = Some(self.session_id.to_owned());
        let reply = self
            .conn
            .enqueue(method.clone(), params, session_id)
            .await?;
        let sent = Unanswered {
            observer: self.observer,
            method,
            reply,
            tolerates,
        };
        unanswered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sent);
        Ok(())
    }

    /// Whether Chrome answers every command while the target is paused.
    ///
    /// `false` for a tab that can't reach its opener, as opened by a
    /// `target="_blank"` link, or by `window.open` with `noopener`. Until
    /// such a tab is released and its site has responded, Chrome doesn't
    /// answer the commands that its page's renderer process implements:
    /// `Page.enable`, `Network.enable`, `Runtime.evaluate` and most others.
    #[must_use]
    pub fn answers_while_paused(&self) -> bool {
        self.unanswered.is_none()
    }

    /// Send a CDP command scoped to this paused session's `sessionId`, and
    /// wait for Chrome's answer.
    ///
    /// For a command whose answer the observer needs. For any other, use
    /// [`Self::apply`]: where [`Self::answers_while_paused`] is `false`, an
    /// observer that waits here for one of the answers that come late runs
    /// into its timeout.
    pub async fn call(
        &self,
        method: impl Into<String>,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, CallError> {
        self.conn
            .call_raw(method, params, Some(self.session_id.to_string()))
            .await
    }

    /// A handle to the newly attached session, for an observer that keeps
    /// one (e.g. zendriver's `TabRegistrar`). Unlike
    /// [`SessionHandle::new`](crate::SessionHandle::new), it knows which
    /// socket attached the session, so if a
    /// [`Connection::reconnect`] replaced that socket before this call, its
    /// [`events`](crate::SessionHandle::events) end at once with
    /// [`SessionEnd::Reconnected`](crate::SessionEnd::Reconnected).
    #[must_use]
    pub fn session_handle(&self) -> crate::SessionHandle {
        crate::SessionHandle::in_generation(
            self.conn.clone(),
            self.session_id.to_owned(),
            self.generation,
        )
    }

    /// The underlying [`Connection`]. Observers that need to spawn
    /// additional [`crate::SessionHandle`]s clone this to bind a fresh
    /// handle; [`Self::session_handle`] is the handle for the newly
    /// attached `sessionId`.
    #[must_use]
    pub fn connection(&self) -> &'a Connection {
        self.conn
    }
}

/// Errors an observer may return to indicate it failed to set up its slice of
/// the new target.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ObserverError {
    /// A CDP call dispatched from inside the observer failed.
    #[error("call failed: {0}")]
    Call(#[from] CallError),

    /// Chrome refused a command that sets the target up (see
    /// [`PausedSession::apply`]).
    #[error("Chrome refused {method}: {error}")]
    Refused {
        /// The CDP method, e.g. `Emulation.setTimezoneOverride`.
        method: String,
        /// What Chrome answered.
        #[source]
        error: CallError,
    },

    /// The observer exceeded its per-target timeout. The actor surfaces this
    /// when constructing diagnostic output; observers don't construct it
    /// themselves.
    #[error("observer timed out after {0:?}")]
    Timeout(std::time::Duration),

    /// The observer panicked. Carries the downcast panic payload.
    #[error("observer panicked: {0}")]
    Panicked(String),

    /// Catch-all for observer-defined failures that don't fit the typed
    /// variants above.
    #[error("{0}")]
    Other(String),
}

/// Decoded `targetInfo` payload from `Target.attachedToTarget` / `targetCreated`.
///
/// Mirrors CDP's [`Target.TargetInfo`] but only deserializes the fields used
/// downstream by observers + zendriver core.
///
/// [`Target.TargetInfo`]: https://chromedevtools.github.io/devtools-protocol/tot/Target/#type-TargetInfo
#[derive(Debug, Clone, serde::Deserialize)]
pub struct TargetInfo {
    /// CDP target id (stable across `attach` / `detach` cycles).
    #[serde(rename = "targetId")]
    pub target_id: String,
    /// Target kind (`"page"`, `"iframe"`, `"worker"`, ...). Observers key off
    /// this: the stealth observer sets up `page` and `iframe` targets only.
    #[serde(rename = "type")]
    pub kind: String,
    /// Initial URL the target is at — typically `about:blank` at attach time.
    pub url: String,
    /// Document title, when present.
    #[serde(default)]
    pub title: Option<String>,
    /// Whether a debugger is currently attached.
    #[serde(default)]
    pub attached: bool,
    /// Browser-context id this target belongs to (incognito / profile split).
    #[serde(default, rename = "browserContextId")]
    pub browser_context_id: Option<String>,
    /// The target id of the page that opened this one, by a link, a form or
    /// `window.open`; also when the link says `rel="noopener"`. `None` for a
    /// page that opened otherwise: by `Target.createTarget`, by hand, or by a
    /// Ctrl, Shift or middle click on a link.
    #[serde(default, rename = "openerId")]
    pub opener_id: Option<String>,
    /// Whether the page's script can reach its opener (`window.opener`).
    #[serde(default, rename = "canAccessOpener")]
    pub can_access_opener: bool,
    /// `frameId` of the iframe element that hosts this target, when present.
    /// Chrome populates this for `kind == "iframe"` OOPIF targets (Chromium
    /// 90+); used by [`crate::TargetObserver`] implementations to attach the
    /// OOPIF's child session to its hosting frame in the parent tab's frame
    /// tree. Not present for `kind == "page"` and may be absent on older
    /// Chromium versions even for iframe targets, in which case attach
    /// observers fall back to matching `target_id` against the frame tree.
    #[serde(default, rename = "openerFrameId")]
    pub opener_frame_id: Option<String>,
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::error::TransportError;
    use crate::testing::MockConnection;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn display_observer_error_timeout_includes_duration() {
        let e = ObserverError::Timeout(std::time::Duration::from_secs(5));
        assert_eq!(e.to_string(), "observer timed out after 5s");
    }

    #[test]
    fn display_observer_error_panicked_includes_message() {
        let e = ObserverError::Panicked("oh no".into());
        assert_eq!(e.to_string(), "observer panicked: oh no");
    }

    #[test]
    fn target_info_deserializes_chrome_payload() {
        let json = r#"{"targetId":"T1","type":"page","url":"about:blank","attached":true}"#;
        let info: TargetInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.target_id, "T1");
        assert_eq!(info.kind, "page");
        assert_eq!(info.url, "about:blank");
        assert!(info.attached);
    }

    /// Sends the commands `First` and `Second` to each target, and records
    /// how the setups end. An error with the code -1 to `Second` doesn't
    /// matter.
    #[derive(Default)]
    struct Applies {
        /// The session id of each setup that has ended, with its error.
        ended: Mutex<Vec<(String, Option<String>)>>,
    }

    impl Applies {
        fn ended(&self) -> Vec<(String, Option<String>)> {
            self.ended.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl TargetObserver for Applies {
        async fn on_target_attached(
            &self,
            session: PausedSession<'_>,
        ) -> Result<(), ObserverError> {
            session.apply("First", json!({})).await?;
            session
                .apply_tolerating("Second", json!({}), |error| {
                    matches!(error, CallError::Rpc(-1, ..))
                })
                .await
        }

        async fn on_target_setup_ended(
            &self,
            session_id: &str,
            outcome: Result<(), &ObserverError>,
        ) {
            let error = outcome.err().map(ToString::to_string);
            let ended = (session_id.to_owned(), error);
            self.ended.lock().unwrap().push(ended);
        }

        fn name(&self) -> &'static str {
            "applies"
        }
    }

    const RELEASE: &str = "Runtime.runIfWaitingForDebugger";

    /// A connection with `observer`, to which Chrome has attached the paused
    /// page `T` in the session `S`. The page was opened by another one, which
    /// it can reach if `can_access_opener`.
    async fn attached_to(
        observer: Arc<dyn TargetObserver>,
        can_access_opener: bool,
    ) -> (MockConnection, Connection) {
        let (mock, conn) = MockConnection::pair_with_observers(vec![observer]);
        let target = json!({
            "targetId": "T", "type": "page", "url": "", "attached": true,
            "openerId": "O", "canAccessOpener": can_access_opener,
        });
        let params = json!({ "sessionId": "S", "targetInfo": target, "waitingForDebugger": true });
        mock.emit_event("Target.attachedToTarget", params).await;
        (mock, conn)
    }

    /// [`attached_to`] with an [`Applies`].
    async fn attached(can_access_opener: bool) -> (MockConnection, Connection, Arc<Applies>) {
        let observer = Arc::new(Applies::default());
        let (mock, conn) = attached_to(observer.clone(), can_access_opener).await;
        (mock, conn, observer)
    }

    /// The next command that the mock gets within a second: its method and
    /// id.
    async fn next(mock: &mut MockConnection) -> Option<(String, u64)> {
        mock.recv_cmd_timeout(Duration::from_secs(1)).await
    }

    /// Wait for the command `method`, which must be the next one, and return
    /// its id.
    async fn expect(mock: &mut MockConnection, method: &str) -> u64 {
        let (sent, id) = next(mock)
            .await
            .unwrap_or_else(|| panic!("the mock didn't receive {method}"));
        assert_eq!(sent, method);
        id
    }

    /// Chrome answers most commands to a page that can't reach its opener
    /// only once the page runs: so the transport releases it without the
    /// answers, and reports the end of the setup when it has them all.
    #[tokio::test]
    async fn a_page_that_cant_reach_its_opener_is_released_before_the_answers() {
        let (mut mock, conn, observer) = attached(false).await;
        let first = expect(&mut mock, "First").await;
        let second = expect(&mut mock, "Second").await;
        let release = expect(&mut mock, RELEASE).await;
        assert_eq!(mock.last_sent()["sessionId"], "S");

        mock.reply(first, json!({})).await;
        mock.reply(release, json!({})).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(observer.ended(), [], "without the second answer");
        mock.reply_err(second, -1, "an error that doesn't matter")
            .await;
        assert_eq!(next(&mut mock).await, None);
        assert_eq!(observer.ended(), [("S".to_owned(), None)]);
        conn.shutdown();
    }

    /// If one of those answers is a refusal, the transport closes the page,
    /// after it has told the observers. It doesn't wait for the other
    /// answers, which may never come.
    #[tokio::test]
    async fn a_page_that_cant_reach_its_opener_is_closed_for_a_refusal() {
        let (mut mock, conn, observer) = attached(false).await;
        expect(&mut mock, "First").await;
        let second = expect(&mut mock, "Second").await;
        expect(&mut mock, RELEASE).await;
        mock.reply_err(second, -32602, "not like this").await;
        expect(&mut mock, "Target.closeTarget").await;
        assert_eq!(mock.last_sent()["params"], json!({ "targetId": "T" }));
        let [(session_id, Some(error))] = &observer.ended()[..] else {
            panic!("{:?}", observer.ended());
        };
        assert_eq!(session_id, "S");
        assert_eq!(
            error,
            "Chrome refused Second: CDP RPC error [-32602] not like this"
        );
        conn.shutdown();
    }

    /// Every other page answers while it is paused: each command waits for
    /// the answer to the one before it. A refusal closes the page before its
    /// release, which only its opener still waits for.
    #[tokio::test]
    async fn a_page_that_can_reach_its_opener_is_closed_before_its_release_for_a_refusal() {
        let (mut mock, conn, observer) = attached(true).await;
        let first = expect(&mut mock, "First").await;
        let early = mock.recv_cmd_timeout(Duration::from_millis(50)).await;
        assert_eq!(early, None, "before the first answer");
        mock.reply(first, json!({})).await;
        let second = expect(&mut mock, "Second").await;
        mock.reply_err(second, -32602, "not like this").await;
        expect(&mut mock, "Target.closeTarget").await;
        assert_eq!(mock.last_sent()["params"], json!({ "targetId": "T" }));
        expect(&mut mock, RELEASE).await;
        assert_eq!(mock.last_sent()["sessionId"], "S");
        assert_eq!(next(&mut mock).await, None);
        assert_eq!(observer.ended().len(), 1);
        assert!(observer.ended()[0].1.is_some());
        conn.shutdown();
    }

    /// And its setup ends well once it is released.
    #[tokio::test]
    async fn a_page_that_can_reach_its_opener_is_released_after_the_answers() {
        let (mut mock, conn, observer) = attached(true).await;
        for method in ["First", "Second", RELEASE] {
            assert_eq!(observer.ended(), [], "before {method}");
            let id = expect(&mut mock, method).await;
            mock.reply(id, json!({})).await;
        }
        assert_eq!(next(&mut mock).await, None);
        assert_eq!(observer.ended(), [("S".to_owned(), None)]);
        conn.shutdown();
    }

    /// If Chrome refuses the release itself, the setup has failed too.
    #[tokio::test]
    async fn a_page_whose_release_is_refused_is_closed() {
        for can_access_opener in [false, true] {
            let (mut mock, conn, observer) = attached(can_access_opener).await;
            for method in ["First", "Second"] {
                let id = expect(&mut mock, method).await;
                mock.reply(id, json!({})).await;
            }
            let release = expect(&mut mock, RELEASE).await;
            mock.reply_err(release, -32000, "not now").await;
            expect(&mut mock, "Target.closeTarget").await;
            let error = observer.ended()[0].1.clone().expect("a failure");
            assert!(error.contains(RELEASE), "{can_access_opener}: {error}");
            conn.shutdown();
        }
    }

    /// A page that was running when Chrome attached it can open a dialog
    /// before it answers the release. The page is set up nevertheless, and
    /// stays attached.
    #[tokio::test]
    async fn a_dialog_during_the_release_doesnt_fail_the_setup() {
        let observer = Arc::new(Applies::default());
        let (mut mock, conn) = MockConnection::pair_with_observers(vec![observer.clone()]);
        let target = json!({
            "targetId": "T", "type": "page", "url": "https://a.test/", "attached": true,
        });
        let params = json!({ "sessionId": "S", "targetInfo": target, "waitingForDebugger": false });
        mock.emit_event("Target.attachedToTarget", params).await;
        for method in ["First", "Second"] {
            let id = expect(&mut mock, method).await;
            mock.reply(id, json!({})).await;
        }
        expect(&mut mock, RELEASE).await;
        let dialog = json!({ "url": "https://a.test/", "message": "Hi", "type": "alert" });
        mock.emit_event_for_session("Page.javascriptDialogOpening", dialog, "S")
            .await;
        assert_eq!(next(&mut mock).await, None);
        assert_eq!(observer.ended(), [("S".to_owned(), None)]);
        conn.shutdown();
    }

    /// Fails with the error of a session that isn't the target's.
    struct LostAnotherSession;

    #[async_trait::async_trait]
    impl TargetObserver for LostAnotherSession {
        async fn on_target_attached(&self, _: PausedSession<'_>) -> Result<(), ObserverError> {
            Err(CallError::Transport(TransportError::SessionDetached).into())
        }

        fn name(&self) -> &'static str {
            "lost another session"
        }
    }

    /// An observer that fails because another session has ended fails the
    /// setup like any other: the page is still there.
    #[tokio::test]
    async fn the_end_of_another_session_fails_the_setup() {
        let (mut mock, conn) = attached_to(Arc::new(LostAnotherSession), true).await;
        expect(&mut mock, "Target.closeTarget").await;
        expect(&mut mock, RELEASE).await;
        conn.shutdown();
    }

    /// The end of the connection isn't a failure of the setups that it ends.
    #[tokio::test]
    async fn a_setup_that_the_end_of_the_connection_ends_isnt_reported() {
        for can_access_opener in [false, true] {
            let (mut mock, conn, observer) = attached(can_access_opener).await;
            expect(&mut mock, "First").await;
            conn.shutdown();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(observer.ended(), [], "{can_access_opener}");
        }
    }

    /// A page that closes before it has answered everything is nothing to
    /// report, or to close.
    #[tokio::test]
    async fn the_setup_of_a_page_that_closes_isnt_reported_as_ended() {
        for can_access_opener in [false, true] {
            let (mut mock, conn, observer) = attached(can_access_opener).await;
            for method in ["First", "Second"] {
                let id = expect(&mut mock, method).await;
                if can_access_opener {
                    mock.reply(id, json!({})).await;
                }
            }
            expect(&mut mock, RELEASE).await;
            let params = json!({ "sessionId": "S", "targetId": "T" });
            mock.emit_event("Target.detachedFromTarget", params).await;
            assert_eq!(next(&mut mock).await, None);
            assert_eq!(observer.ended(), [], "{can_access_opener}");
            conn.shutdown();
        }
    }

    /// The page's site may never respond, and so Chrome never answer. The
    /// wait for that doesn't keep the connection alive.
    #[tokio::test]
    async fn the_wait_for_a_pages_answers_doesnt_keep_the_connection_alive() {
        let (mut mock, conn, _observer) = attached(false).await;
        for method in ["First", "Second", RELEASE] {
            expect(&mut mock, method).await;
        }
        let inner = Arc::downgrade(&conn.inner);
        drop(conn);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(inner.upgrade().is_none(), "something holds the connection");
    }
}
