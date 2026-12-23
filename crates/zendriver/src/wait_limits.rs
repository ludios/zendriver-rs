//! What ends an expectation before the thing it waits for happens: its
//! timeout, or a JavaScript dialog that holds the page up — internal.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::time::Sleep;
use zendriver_transport::{DialogInfo, SessionHandle};

use crate::error::ZendriverError;

/// How long an expectation waits unless told otherwise.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The limits of one wait for something that the page of a session does.
pub(crate) struct WaitLimits {
    timeout: Duration,
    /// Armed by the first poll, so that [`Self::set_timeout`] applies.
    sleep: Option<Pin<Box<Sleep>>>,
    session: SessionHandle,
    /// A dialog that doesn't end the wait, because what the caller waits for
    /// will close it.
    known_dialog: Option<Arc<DialogInfo>>,
    /// Waits for a dialog that would hold the page up; `None` until it is
    /// polled, and again once it has found one.
    dialog: Option<Pin<Box<dyn Future<Output = Arc<DialogInfo>> + Send + Sync>>>,
}

impl WaitLimits {
    /// The limits of a wait for the page of `session`: 30 s, and any dialog
    /// but `known_dialog` that nobody has promised to answer.
    pub(crate) fn new(session: &SessionHandle, known_dialog: Option<Arc<DialogInfo>>) -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            sleep: None,
            session: session.clone(),
            known_dialog,
            dialog: None,
        }
    }

    /// Wait for at most `timeout`, counted from the next poll.
    pub(crate) fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
        self.sleep = None;
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Ready with [`ZendriverError::DialogOpen`] when a dialog is open. The
    /// wait can go on after that, once the dialog is answered.
    pub(crate) fn poll_dialog(&mut self, cx: &mut Context<'_>) -> Poll<ZendriverError> {
        let dialog = self.dialog.get_or_insert_with(|| {
            let session = self.session.clone();
            let known = self.known_dialog.clone();
            Box::pin(async move { session.wait_for_dialog(known.as_ref()).await })
        });
        let open = std::task::ready!(dialog.as_mut().poll(cx));
        self.dialog = None;
        Poll::Ready(ZendriverError::dialog_open(&open))
    }

    /// Ready with [`ZendriverError::Timeout`] once the timeout has elapsed.
    pub(crate) fn poll_timeout(&mut self, cx: &mut Context<'_>) -> Poll<ZendriverError> {
        let timeout = self.timeout;
        let sleep = self
            .sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        sleep
            .as_mut()
            .poll(cx)
            .map(|()| ZendriverError::Timeout(timeout))
    }
}
