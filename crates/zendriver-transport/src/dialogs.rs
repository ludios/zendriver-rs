//! The JavaScript dialogs (`alert`, `confirm`, `prompt`, `beforeunload`) of
//! a connection's sessions, and what a command does when one is open.
//!
//! While a dialog is open, the page's renderer process waits for its answer.
//! Chrome keeps a command that needs the renderer until then, and
//! acknowledges a mouse or key event without delivering it. (Checked on
//! Chrome 159, headless and headful, by sending each command that zendriver
//! uses while an `alert()` was open.)
//!
//! So [`Routes`] follows Chrome's two dialog events
//! here, and [`Connection::call_raw`](crate::connection::Connection::call_raw)
//! fails such a command with
//! [`CallError::DialogOpen`](crate::error::CallError::DialogOpen), unless
//! somebody has claimed the dialog ([`DialogClaim`]): then the command waits
//! for the claimant to answer it.
//!
//! Chrome reports a dialog of any frame on the page target's session, and
//! only if the session enabled the `Page` domain before the dialog opened. So
//! the dialog of a cross-site iframe, which has a process and a session of its
//! own, fails the commands of the page's session too, although the page's
//! process would answer them; and a command on the iframe's session waits.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::watch;

use crate::error::CallError;
use crate::frame::RawEvent;
use crate::routes::{self, Routes};
use crate::session::SessionHandle;

/// The kind of a JavaScript dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogType {
    /// `window.alert(...)`.
    Alert,
    /// The question whether to leave the page, which a `beforeunload`
    /// handler asked for.
    Beforeunload,
    /// `window.confirm(...)`.
    Confirm,
    /// `window.prompt(...)`.
    Prompt,
}

impl DialogType {
    /// The kind's name in the DevTools protocol, e.g. `"alert"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Beforeunload => "beforeunload",
            Self::Confirm => "confirm",
            Self::Prompt => "prompt",
        }
    }

    /// The kind that the protocol calls `name`. Chrome has only these four;
    /// another one would be taken for an `alert`.
    fn from_cdp(name: &str) -> Self {
        match name {
            "beforeunload" => Self::Beforeunload,
            "confirm" => Self::Confirm,
            "prompt" => Self::Prompt,
            _ => Self::Alert,
        }
    }
}

impl std::fmt::Display for DialogType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What Chrome says about a dialog when it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogInfo {
    /// Which of its session's dialogs it is, counting from 1.
    number: u64,
    /// The dialog's kind.
    pub dialog_type: DialogType,
    /// The text that the page passed; empty for a `beforeunload`.
    pub message: String,
    /// The text that a `prompt` is prefilled with. `None` for the other
    /// kinds, and for a `prompt` without one (or with an empty one: Chrome
    /// doesn't tell these apart).
    pub default_prompt: Option<String>,
    /// The URL of the frame that opened the dialog.
    pub url: String,
}

impl DialogInfo {
    /// Read the `params` of the `Page.javascriptDialogOpening` of the dialog
    /// number `number` of its session.
    fn from_event(params: &Value, number: u64) -> Self {
        let text = |name: &str| params[name].as_str().unwrap_or_default().to_owned();
        Self {
            number,
            dialog_type: DialogType::from_cdp(&text("type")),
            message: text("message"),
            default_prompt: Some(text("defaultPrompt")).filter(|text| !text.is_empty()),
            url: text("url"),
        }
    }
}

impl std::fmt::Display for DialogInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            dialog_type,
            message,
            ..
        } = self;
        write!(f, "a JavaScript {dialog_type} dialog is open: {message:?}")
    }
}

/// How a command fares while a dialog is open in its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Needs {
    /// Chrome answers it all the same.
    Browser,
    /// It navigates: Chrome closes an open dialog as if it had been
    /// dismissed, unless that is a `beforeunload`, for whose answer the
    /// navigation waits.
    Navigation,
    /// A mouse, key or touch event: Chrome acknowledges most of them at once
    /// but doesn't deliver them.
    Input,
    /// The caller can do without the reply, but Chrome needs the command. The
    /// end of a press is one: the page has got the press, and a dialog that
    /// the press opened takes the end of it from the page, also when a person
    /// holds the mouse; but without the end of a touch, Chrome would ignore
    /// the next one. `Page.enable` is another: it has taken effect before, or
    /// the dialog wouldn't be known. So is the switch for the interception of
    /// file choosers, because the page can't open one meanwhile.
    Sent,
    /// Chrome doesn't answer it until the dialog is closed.
    Page,
}

impl Needs {
    /// How the command `method` with `params` fares. One that nobody has tried,
    /// because zendriver doesn't send it, mostly counts as [`Self::Page`].
    pub(crate) fn of(method: &str, params: &Value) -> Self {
        let domain = method.split('.').next().unwrap_or_default();
        match (domain, method) {
            (_, "Page.enable" | "Page.setInterceptFileChooserDialog") => Self::Sent,
            ("Input", _) => match params["type"].as_str() {
                Some("mouseReleased" | "keyUp" | "touchEnd" | "touchCancel") => Self::Sent,
                _ => Self::Input,
            },
            ("Browser" | "Fetch" | "IO" | "Storage" | "SystemInfo", _) => Self::Browser,
            (_, "Target.setAutoAttach") => Self::Page,
            ("Target", _) => Self::Browser,
            (
                _,
                "Emulation.setGeolocationOverride"
                | "Network.loadNetworkResource"
                | "Network.setCookie"
                | "Page.bringToFront"
                | "Page.getNavigationHistory"
                | "Page.handleJavaScriptDialog",
            ) => Self::Browser,
            (_, "Page.navigate" | "Page.navigateToHistoryEntry" | "Page.reload") => {
                Self::Navigation
            }
            _ => Self::Page,
        }
    }
}

/// The dialogs of one session.
#[derive(Debug, Default)]
struct SessionDialogs {
    /// How many dialogs have opened so far; so also the number of the latest
    /// one, counting from 1.
    opened: u64,
    /// The latest dialog, while it is open.
    open: Option<Arc<DialogInfo>>,
    /// Whether an answer to that dialog is on its way ([`Answer`]).
    answered: bool,
    /// For each claim, the number of the dialog that the claimant answers.
    claims: Vec<u64>,
    /// Whether the connection accepts an unclaimed `beforeunload`.
    accept_beforeunload: bool,
}

/// The dialogs of every session of one connection. A session is named by its
/// `sessionId`, and the connection's root session by `None`.
#[derive(Debug, Default)]
pub(crate) struct Dialogs {
    by_session: HashMap<Option<String>, SessionDialogs>,
}

impl Dialogs {
    /// The dialog that is open in `session`.
    pub(crate) fn open(&self, session: &Option<String>) -> Option<&Arc<DialogInfo>> {
        self.by_session.get(session)?.open.as_ref()
    }

    /// The dialog that is open in `session`, if nobody has claimed it or is
    /// answering it.
    pub(crate) fn unclaimed(&self, session: &Option<String>) -> Option<&Arc<DialogInfo>> {
        let dialogs = self.by_session.get(session)?;
        let claimed = dialogs.answered || dialogs.claims.contains(&dialogs.opened);
        dialogs.open.as_ref().filter(|_| !claimed)
    }

    /// Whether `event` is one that [`Self::apply`] wants.
    pub(crate) fn wants(event: &RawEvent) -> bool {
        matches!(
            event.method.as_str(),
            "Page.javascriptDialogOpening" | "Page.javascriptDialogClosed"
        )
    }

    /// Take in `event`, a `Page.javascriptDialogOpening` or `-Closed`.
    ///
    /// Returns the dialog if the caller has to accept it, with an
    /// [`Answer`]: a `beforeunload` that nobody has claimed, in a session
    /// that wants it ([`Self::accept_beforeunload`]).
    pub(crate) fn apply(&mut self, event: &RawEvent) -> Option<Arc<DialogInfo>> {
        let dialogs = self.by_session.entry(event.session_id.clone()).or_default();
        if event.method != "Page.javascriptDialogOpening" {
            dialogs.open = None;
            return None;
        }
        dialogs.opened += 1;
        let number = dialogs.opened;
        dialogs.claims.retain(|claim| *claim >= number);
        let info = Arc::new(DialogInfo::from_event(&event.params, number));
        dialogs.answered = info.dialog_type == DialogType::Beforeunload
            && dialogs.accept_beforeunload
            && !dialogs.claims.contains(&number);
        dialogs.open = Some(info.clone());
        dialogs.answered.then_some(info)
    }

    /// The state of `session`, if its dialog number `number` is open.
    fn session_showing(
        &mut self,
        session: &Option<String>,
        number: u64,
    ) -> Option<&mut SessionDialogs> {
        let dialogs = self.by_session.get_mut(session)?;
        let shown = dialogs.open.as_ref()?.number == number;
        shown.then_some(dialogs)
    }

    /// From now on, have every `beforeunload` of `session` accepted that
    /// nobody has claimed.
    pub(crate) fn accept_beforeunload(&mut self, session: Option<String>) {
        self.by_session
            .entry(session)
            .or_default()
            .accept_beforeunload = true;
    }

    /// Forget the session `session`, which has ended.
    pub(crate) fn forget(&mut self, session: &Option<String>) {
        self.by_session.remove(session);
    }

    /// Forget every session.
    pub(crate) fn clear(&mut self) {
        self.by_session.clear();
    }
}

/// Wait until `find` finds something in `dialogs`, now or after a change, and
/// return it.
pub(crate) async fn until<T>(
    dialogs: &mut watch::Receiver<Dialogs>,
    find: impl Fn(&Dialogs) -> Option<T>,
) -> T {
    let mut found = None;
    let changed = dialogs.wait_for(|dialogs| {
        found = find(dialogs);
        found.is_some()
    });
    let gone = changed.await.is_err();
    match found {
        Some(found) if !gone => found,
        // The connection is gone, so nothing will change any more.
        _ => std::future::pending().await,
    }
}

/// Run `exchange`, which sends a command on the session `session` and waits
/// for Chrome's reply, but don't let one of the `dialogs` hold it up. `needs`
/// says what the command needs. See [`Connection::call_raw`](crate::connection::Connection::call_raw).
pub(crate) async fn guard(
    mut dialogs: watch::Receiver<Dialogs>,
    session: &Option<String>,
    needs: Needs,
    exchange: impl Future<Output = Result<Value, CallError>>,
) -> Result<Value, CallError> {
    if needs == Needs::Browser {
        return exchange.await;
    }
    if needs == Needs::Input {
        // Chrome would drop the event now, so hold it back while somebody is
        // about to answer the dialog.
        until(&mut dialogs, |dialogs| {
            let open = dialogs.open(session).is_some();
            let claimed = open && dialogs.unclaimed(session).is_none();
            (!claimed).then_some(())
        })
        .await;
    }
    let blocker = |dialogs: &Dialogs| {
        let dialog = dialogs.unclaimed(session)?;
        let blocks = needs != Needs::Navigation || dialog.dialog_type == DialogType::Beforeunload;
        blocks.then(|| CallError::DialogOpen(dialog.clone()))
    };
    if needs != Needs::Sent {
        let blocked = blocker(&dialogs.borrow());
        if let Some(error) = blocked {
            return Err(error);
        }
    }
    if matches!(needs, Needs::Input | Needs::Sent) {
        let opened = |dialogs: &Dialogs| dialogs.open(session).map(|_| ());
        return tokio::select! {
            // The exchange first, so that the command is sent in any case.
            biased;
            reply = exchange => reply,
            () = until(&mut dialogs, opened) => Ok(json!({})),
        };
    }
    tokio::select! {
        biased;
        reply = exchange => reply,
        error = until(&mut dialogs, blocker) => Err(error),
    }
}

/// The promise to answer one dialog of a session: commands that need the
/// page then wait for the answer instead of failing. Dropping the claim takes
/// the promise back, so drop it only once the dialog is answered, or to leave
/// it to somebody else.
#[derive(Debug)]
pub struct DialogClaim {
    session: SessionHandle,
    /// The number of the claimed dialog, among those of the session.
    number: u64,
}

impl DialogClaim {
    /// The claimed dialog, of whose opening `event` tells.
    pub fn dialog(&self, event: &RawEvent) -> DialogInfo {
        DialogInfo::from_event(&event.params, self.number)
    }

    /// Claim the next dialog that opens in `session`. `routes` are those of
    /// the session's connection.
    pub(crate) fn next(session: &SessionHandle, routes: &Routes) -> Self {
        let mut number = 0;
        let key = session.session_id().map(str::to_owned);
        routes.dialogs.send_modify(|dialogs| {
            let dialogs = dialogs.by_session.entry(key).or_default();
            number = dialogs.opened + 1;
            dialogs.claims.push(number);
        });
        Self {
            session: session.clone(),
            number,
        }
    }
}

impl Drop for DialogClaim {
    fn drop(&mut self) {
        let key = self.session.session_id().map(str::to_owned);
        routes::lock(&self.session.connection().inner.routes)
            .dialogs
            .send_modify(|dialogs| {
                if let Some(dialogs) = dialogs.by_session.get_mut(&key)
                    && let Some(at) = dialogs.claims.iter().position(|n| *n == self.number)
                {
                    dialogs.claims.swap_remove(at);
                }
            });
    }
}

/// An answer to one dialog, on its way to Chrome. Meanwhile, nobody else can
/// answer the dialog, and commands wait for it to close. Dropping this before
/// Chrome has closed the dialog, because the answer failed or its caller gave
/// up, leaves the dialog to others again.
#[derive(Debug)]
pub(crate) struct Answer {
    session: SessionHandle,
    /// The number of the dialog, among those of the session.
    number: u64,
}

impl Answer {
    /// The answer to `dialog` of `session`, which [`Dialogs::apply`] returned.
    pub(crate) fn to_accepted(session: SessionHandle, dialog: &DialogInfo) -> Self {
        Self {
            session,
            number: dialog.number,
        }
    }

    /// Start to answer `dialog` of `session`. `None` if it isn't open any
    /// more, or is being answered.
    pub(crate) fn start(session: &SessionHandle, dialog: &DialogInfo) -> Option<Self> {
        let key = session.session_id().map(str::to_owned);
        let mut started = false;
        routes::lock(&session.connection().inner.routes)
            .dialogs
            .send_if_modified(|dialogs| {
                if let Some(shown) = dialogs.session_showing(&key, dialog.number)
                    && !shown.answered
                {
                    shown.answered = true;
                    started = true;
                }
                started
            });
        started.then(|| Self::to_accepted(session.clone(), dialog))
    }

    /// Send the answer, with the `params` of `Page.handleJavaScriptDialog`.
    /// Chrome reports the dialog as closed before it replies.
    pub(crate) async fn send(self, params: Value) -> Result<(), CallError> {
        self.session
            .call("Page.handleJavaScriptDialog", params)
            .await?;
        Ok(())
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        let key = self.session.session_id().map(str::to_owned);
        routes::lock(&self.session.connection().inner.routes)
            .dialogs
            .send_if_modified(|dialogs| {
                let shown = dialogs.session_showing(&key, self.number);
                shown.map(|shown| shown.answered = false).is_some()
            });
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::connection::Connection;
    use crate::error::TransportError;
    use crate::session::INVALID_PARAMS;
    use crate::testing::MockConnection;
    use std::time::Duration;
    use tokio::task::JoinHandle;

    /// The most that anything here may take; far below a call's budget.
    const SOON: Duration = Duration::from_secs(2);
    /// Long enough to see that something doesn't happen.
    const A_WHILE: Duration = Duration::from_millis(100);

    type Reply = Result<Value, CallError>;

    /// A mock Chrome with a session `S1`.
    fn start() -> (MockConnection, Connection, SessionHandle) {
        let (mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");
        (mock, conn, session)
    }

    /// Start the call of `method` in a task.
    fn call(session: &SessionHandle, method: &'static str) -> JoinHandle<Reply> {
        let session = session.clone();
        tokio::spawn(async move { session.call(method, json!({})).await })
    }

    /// The outcome of `call`, which must come soon.
    async fn outcome(call: JoinHandle<Reply>) -> Reply {
        tokio::time::timeout(SOON, call).await.unwrap().unwrap()
    }

    /// Have Chrome send the event `method` on session `S1`, and wait until
    /// the actor has handled it.
    async fn send(mock: &MockConnection, conn: &Connection, method: &str, params: Value) {
        let mut events = Box::pin(conn.subscribe_raw());
        mock.emit_event_for_session(method, params, "S1").await;
        futures::StreamExt::next(&mut events).await.unwrap();
    }

    /// Open a dialog of kind `kind` in session `S1`, and wait until the
    /// connection knows of it.
    async fn open(mock: &MockConnection, conn: &Connection, kind: &str) {
        let opening = json!({
            "url": "https://x.test/", "message": "Delete it?", "type": kind, "defaultPrompt": "",
        });
        send(mock, conn, "Page.javascriptDialogOpening", opening).await;
    }

    async fn close(mock: &MockConnection, conn: &Connection) {
        let closed = json!({ "result": true, "userInput": "" });
        send(mock, conn, "Page.javascriptDialogClosed", closed).await;
    }

    /// Assert that `reply` is the failure that names the dialog of [`open`].
    #[track_caller]
    fn assert_dialog_open(reply: Reply) {
        match reply {
            Err(CallError::DialogOpen(dialog)) => assert_eq!(dialog.message, "Delete it?"),
            other => panic!("expected DialogOpen, got {other:?}"),
        }
    }

    #[test]
    fn display_names_the_kind_and_the_message() {
        let dialog = DialogInfo::from_event(&json!({ "type": "confirm", "message": "Sure?" }), 1);
        assert_eq!(
            CallError::DialogOpen(Arc::new(dialog)).to_string(),
            r#"a JavaScript confirm dialog is open: "Sure?""#
        );
    }

    /// A command that needs the page fails when a dialog opens while it is
    /// under way, and at once, without being sent, while the dialog is open.
    /// One that doesn't need the page, and the calls of other sessions, are
    /// sent and answered; and so is everything once the dialog is closed.
    #[tokio::test]
    async fn an_unclaimed_dialog_fails_the_commands_that_need_the_page() {
        let (mut mock, conn, session) = start();
        let under_way = call(&session, "Runtime.evaluate");
        mock.expect_cmd("Runtime.evaluate").await;
        open(&mock, &conn, "confirm").await;
        assert_dialog_open(outcome(under_way).await);
        assert_eq!(session.open_dialog().unwrap().message, "Delete it?");

        assert_dialog_open(outcome(call(&session, "DOM.getDocument")).await);
        assert_dialog_open(outcome(call(&session, "Input.dispatchMouseEvent")).await);
        assert_eq!(mock.try_recv_cmd(), None, "neither was sent");
        let answered = call(&session, "Target.getTargetInfo");
        let id = mock.expect_cmd("Target.getTargetInfo").await;
        mock.reply(id, json!({ "ok": 1 })).await;
        assert_eq!(outcome(answered).await.unwrap(), json!({ "ok": 1 }));
        let elsewhere = call(&SessionHandle::new(conn.clone(), "S2"), "Runtime.evaluate");
        let id = mock.expect_cmd("Runtime.evaluate").await;
        mock.reply(id, json!({})).await;
        outcome(elsewhere).await.unwrap();

        close(&mock, &conn).await;
        assert_eq!(session.open_dialog(), None);
        let after = call(&session, "DOM.getDocument");
        let id = mock.expect_cmd("DOM.getDocument").await;
        mock.reply(id, json!({})).await;
        outcome(after).await.unwrap();
        conn.shutdown();
    }

    /// The input event that made the page open a dialog has been delivered.
    /// A reply that came before the dialog counts too.
    #[tokio::test]
    async fn what_happened_before_the_dialog_succeeds() {
        for kind in ["alert", "beforeunload"] {
            let (mut mock, conn, session) = start();
            let evaluate = call(&session, "Runtime.evaluate");
            let id = mock.expect_cmd("Runtime.evaluate").await;
            let click = call(&session, "Input.dispatchMouseEvent");
            mock.expect_cmd("Input.dispatchMouseEvent").await;
            mock.reply(id, json!({ "answer": 42 })).await;
            open(&mock, &conn, kind).await;
            assert_eq!(outcome(evaluate).await.unwrap(), json!({ "answer": 42 }));
            outcome(click).await.unwrap();
            conn.shutdown();
        }
    }

    /// While a dialog is open, claimed or not, the end of a press is sent
    /// but doesn't wait for a reply, and neither does `Page.enable`.
    #[tokio::test]
    async fn some_commands_only_have_to_be_sent() {
        let (mut mock, conn, session) = start();
        let (claim, _) = session.claim_next_dialog();
        open(&mock, &conn, "alert").await;
        let mut claim = Some(claim);
        for _ in ["claimed", "unclaimed"] {
            for (method, kind) in [
                ("Input.dispatchMouseEvent", "mouseReleased"),
                ("Input.dispatchKeyEvent", "keyUp"),
                ("Input.dispatchTouchEvent", "touchEnd"),
                ("Page.enable", ""),
            ] {
                let sent = session.call(method, json!({ "type": kind }));
                tokio::time::timeout(SOON, sent).await.unwrap().unwrap();
                let sent = tokio::time::timeout(SOON, mock.expect_cmd(method)).await;
                assert!(sent.is_ok(), "{method} wasn't sent");
            }
            claim.take();
        }
        assert!(session.open_dialog().is_some());
        conn.shutdown();
    }

    /// While a claimed dialog is open, a command that is under way waits for
    /// its reply, a new one is sent and waits too, and a new input event is
    /// held back until the dialog is closed.
    #[tokio::test]
    async fn commands_wait_for_a_claimed_dialog() {
        let (mut mock, conn, session) = start();
        let (claim, _) = session.claim_next_dialog();
        let under_way = call(&session, "Runtime.evaluate");
        let first = mock.expect_cmd("Runtime.evaluate").await;
        open(&mock, &conn, "confirm").await;
        assert_eq!(session.open_dialog(), None, "it's the claimant's to answer");
        let click = call(&session, "Input.dispatchMouseEvent");
        tokio::time::sleep(A_WHILE).await;
        let later = call(&session, "DOM.getDocument");
        // Were the click sent, it would come first.
        let second = mock.expect_cmd("DOM.getDocument").await;
        assert!(!under_way.is_finished() && !click.is_finished());

        close(&mock, &conn).await;
        mock.reply(first, json!({ "result": true })).await;
        mock.reply(second, json!({})).await;
        assert_eq!(outcome(under_way).await.unwrap(), json!({ "result": true }));
        outcome(later).await.unwrap();
        let id = mock.expect_cmd("Input.dispatchMouseEvent").await;
        mock.reply(id, json!({})).await;
        outcome(click).await.unwrap();

        // The claim was for that dialog only.
        open(&mock, &conn, "confirm").await;
        assert_dialog_open(outcome(call(&session, "DOM.getDocument")).await);
        drop(claim);
        conn.shutdown();
    }

    /// Dropping the claim without an answer fails whatever waits for it.
    #[tokio::test]
    async fn a_dropped_claim_fails_the_waiting_commands() {
        let (mut mock, conn, session) = start();
        let (claim, _) = session.claim_next_dialog();
        let under_way = call(&session, "Runtime.evaluate");
        mock.expect_cmd("Runtime.evaluate").await;
        open(&mock, &conn, "beforeunload").await;
        let click = call(&session, "Input.dispatchMouseEvent");
        tokio::time::sleep(A_WHILE).await;
        assert!(!under_way.is_finished() && !click.is_finished());
        drop(claim);
        assert!(matches!(
            outcome(under_way).await,
            Err(CallError::DialogOpen(_))
        ));
        assert!(matches!(
            outcome(click).await,
            Err(CallError::DialogOpen(_))
        ));
        conn.shutdown();
    }

    /// A session that wants it accepts a `beforeunload` that nobody claimed,
    /// and commands wait for that instead of failing.
    #[tokio::test]
    async fn an_unclaimed_beforeunload_is_accepted() {
        let (mut mock, conn, session) = start();
        session.accept_beforeunload();
        let under_way = call(&session, "Runtime.evaluate");
        let evaluate = mock.expect_cmd("Runtime.evaluate").await;
        open(&mock, &conn, "beforeunload").await;
        let answer = mock.expect_cmd("Page.handleJavaScriptDialog").await;
        assert_eq!(mock.last_sent()["params"], json!({ "accept": true }));
        assert_eq!(mock.last_sent()["sessionId"], "S1");
        assert_eq!(session.open_dialog(), None);
        close(&mock, &conn).await;
        mock.reply(answer, json!({})).await;
        mock.reply(evaluate, json!({})).await;
        outcome(under_way).await.unwrap();
        conn.shutdown();
    }

    /// If Chrome doesn't take the automatic answer, the `beforeunload` is
    /// left to whoever else can answer it.
    #[tokio::test]
    async fn a_beforeunload_that_cant_be_accepted_is_reported() {
        let (mut mock, conn, session) = start();
        session.accept_beforeunload();
        open(&mock, &conn, "beforeunload").await;
        let id = mock.expect_cmd("Page.handleJavaScriptDialog").await;
        let waiting = call(&session, "Runtime.evaluate");
        mock.expect_cmd("Runtime.evaluate").await;
        mock.reply_err(id, -32000, "Not now").await;
        assert_dialog_open(outcome(waiting).await);
        assert!(session.open_dialog().is_some());
        conn.shutdown();
    }

    /// Answer `dialog` of `session` in a task.
    fn answer(
        session: &SessionHandle,
        dialog: &Arc<DialogInfo>,
    ) -> JoinHandle<Result<(), CallError>> {
        let session = session.clone();
        let dialog = dialog.clone();
        tokio::spawn(async move {
            session
                .answer_dialog(&dialog, json!({ "accept": true }))
                .await
        })
    }

    /// Only the first answer to a dialog is sent, and only while that dialog
    /// is open: another one would answer the dialog that opens next.
    #[tokio::test]
    async fn an_answer_goes_to_no_other_dialog() {
        let (mut mock, conn, session) = start();
        open(&mock, &conn, "confirm").await;
        let first = session.open_dialog().unwrap();
        let answering = answer(&session, &first);
        let id = mock.expect_cmd("Page.handleJavaScriptDialog").await;
        assert_eq!(session.open_dialog(), None, "it's being answered");
        let refused = |reply| matches!(reply, Err(CallError::Rpc(INVALID_PARAMS, ..)));
        assert!(refused(answer(&session, &first).await.unwrap()));

        close(&mock, &conn).await;
        open(&mock, &conn, "confirm").await;
        mock.reply(id, json!({})).await;
        answering.await.unwrap().unwrap();
        let second = session.open_dialog().unwrap();
        assert_ne!(first, second, "same text, but another dialog");
        assert!(refused(answer(&session, &first).await.unwrap()));
        assert_eq!(mock.try_recv_cmd(), None, "neither refused answer was sent");

        // A caller that gives up leaves the dialog to others.
        let abandoned = answer(&session, &second);
        mock.expect_cmd("Page.handleJavaScriptDialog").await;
        abandoned.abort();
        let _ = abandoned.await;
        assert_eq!(session.open_dialog(), Some(second));
        conn.shutdown();
    }

    /// A navigation goes on while an `alert` is open, but fails while a
    /// `beforeunload` is open that nobody will answer.
    #[tokio::test]
    async fn a_navigation_fails_only_at_an_unclaimed_beforeunload() {
        let (mut mock, conn, session) = start();
        open(&mock, &conn, "alert").await;
        let navigate = call(&session, "Page.navigate");
        let id = mock.expect_cmd("Page.navigate").await;
        tokio::time::sleep(A_WHILE).await;
        assert!(!navigate.is_finished());
        close(&mock, &conn).await;
        mock.reply(id, json!({})).await;
        outcome(navigate).await.unwrap();

        let (claim, _) = session.claim_next_dialog();
        let navigate = call(&session, "Page.navigate");
        mock.expect_cmd("Page.navigate").await;
        open(&mock, &conn, "beforeunload").await;
        tokio::time::sleep(A_WHILE).await;
        assert!(!navigate.is_finished(), "the claimant may still answer");
        drop(claim);
        assert_dialog_open(outcome(navigate).await);
        assert_dialog_open(outcome(call(&session, "Page.navigate")).await);
        assert_eq!(mock.try_recv_cmd(), None, "it wasn't sent");
        conn.shutdown();
    }

    /// `call_through_dialogs` waits, however the dialog is answered.
    #[tokio::test]
    async fn call_through_dialogs_waits() {
        let (mut mock, conn, session) = start();
        open(&mock, &conn, "alert").await;
        let asker = session.clone();
        let ask = tokio::spawn(async move {
            asker
                .call_through_dialogs("Runtime.evaluate", json!({}))
                .await
        });
        let id = mock.expect_cmd("Runtime.evaluate").await;
        tokio::time::sleep(A_WHILE).await;
        assert!(!ask.is_finished());
        close(&mock, &conn).await;
        mock.reply(id, json!({})).await;
        outcome(ask).await.unwrap();
        conn.shutdown();
    }

    /// An open dialog ends with its session, and with the connection: a
    /// command fails with the reason for that, instead of waiting for an
    /// answer to the dialog.
    #[tokio::test]
    async fn a_dialog_ends_with_its_session_and_its_connection() {
        let (mock, conn, session) = start();
        open(&mock, &conn, "alert").await;
        let detach = json!({ "sessionId": "S1" });
        send(&mock, &conn, "Target.detachedFromTarget", detach).await;
        assert_eq!(session.open_dialog(), None);

        let (mock, conn, session) = start();
        let (_claim, _) = session.claim_next_dialog();
        open(&mock, &conn, "alert").await;
        let click = call(&session, "Input.dispatchMouseEvent");
        tokio::time::sleep(A_WHILE).await;
        assert!(!click.is_finished());
        mock.disconnect();
        assert!(matches!(
            outcome(click).await,
            Err(CallError::Transport(TransportError::Disconnected))
        ));
    }
}
