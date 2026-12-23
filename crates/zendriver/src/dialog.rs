//! [`Dialog`], a JavaScript dialog that is open on a tab, and what a dialog
//! does to the tab's calls.
//!
//! While an `alert`, `confirm` or `prompt` is open, the page stands still. A
//! call that needs the page then fails at once with
//! [`ZendriverError::DialogOpen`], and [`Tab::dialog`](crate::Tab::dialog)
//! returns the dialog. With the `expect` feature, `Tab::expect_dialog`
//! announces that the caller will answer the next dialog, and other calls
//! wait for that. A `beforeunload` dialog that nobody expects is accepted, so
//! that the navigation goes on.
//!
//! The rules themselves are applied by the transport crate, to every command
//! of a session: see its `dialogs` module.

use std::future::Future;
use std::sync::Arc;

use serde_json::json;
use zendriver_transport::{DialogClaim, DialogInfo, SessionHandle};

use crate::error::{Result, ZendriverError};

pub use zendriver_transport::DialogType;

/// A JavaScript dialog that a page opened, to be accepted or dismissed.
///
/// [`Tab::dialog`](crate::Tab::dialog) returns the one that is open, and
/// `Tab::expect_dialog` (`expect` feature) waits for one.
///
/// # Examples
///
/// ```no_run
/// # async fn ex() -> zendriver::Result<()> {
/// # let browser = zendriver::Browser::builder().launch().await?;
/// # let tab = browser.main_tab();
/// tab.find().css("#delete").one().await?.click().await?;
/// if let Some(dialog) = tab.dialog() {
///     println!("the page asks: {}", dialog.message);
///     dialog.accept(None).await?;
/// }
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
pub struct Dialog {
    /// The kind of dialog.
    pub dialog_type: DialogType,
    /// The text that the page shows in it; empty for a `beforeunload`.
    pub message: String,
    /// The text that a `prompt` is prefilled with, if there is any. `None`
    /// for the other kinds.
    pub default_prompt: Option<String>,
    /// The URL of the frame that opened the dialog.
    pub url: String,
    /// The session of the dialog's tab.
    session: SessionHandle,
    /// Makes other calls wait for the answer, until every clone of the
    /// `Dialog` is dropped.
    _claim: Option<Arc<DialogClaim>>,
}

impl Dialog {
    /// The dialog `info`, which is open in `session`. `claim` is the claim
    /// on it, if the dialog was expected.
    pub(crate) fn new(
        info: &DialogInfo,
        session: &SessionHandle,
        claim: Option<DialogClaim>,
    ) -> Self {
        Self {
            dialog_type: info.dialog_type,
            message: info.message.clone(),
            default_prompt: info.default_prompt.clone(),
            url: info.url.clone(),
            session: session.clone(),
            _claim: claim.map(Arc::new),
        }
    }

    /// Press the dialog's OK button (for a `beforeunload`: leave the page).
    ///
    /// `prompt_text` is the text to enter in a `prompt` first. With `None`,
    /// the prompt keeps the text that the page prefilled it with
    /// ([`Self::default_prompt`]). The other kinds ignore it.
    ///
    /// # Errors
    ///
    /// [`ZendriverError::Cdp`] if no dialog is open any more: somebody else
    /// answered it, or the page is gone.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex(dialog: zendriver::Dialog) -> zendriver::Result<()> {
    /// dialog.accept(Some("Alice".into())).await?;
    /// # Ok(()) }
    /// ```
    pub async fn accept(self, prompt_text: Option<String>) -> Result<()> {
        // Chrome would submit an empty text if this left it out.
        let text = prompt_text.or_else(|| self.default_prompt.clone());
        self.answer(json!({ "accept": true, "promptText": text.unwrap_or_default() }))
            .await
    }

    /// Press the dialog's Cancel button (for a `beforeunload`: stay on the
    /// page). An `alert` just closes.
    ///
    /// # Errors
    ///
    /// Those of [`Self::accept`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex(dialog: zendriver::Dialog) -> zendriver::Result<()> {
    /// dialog.dismiss().await?;
    /// # Ok(()) }
    /// ```
    pub async fn dismiss(self) -> Result<()> {
        self.answer(json!({ "accept": false })).await
    }

    /// Send `params` as the answer.
    async fn answer(self, params: serde_json::Value) -> Result<()> {
        self.session
            .call("Page.handleJavaScriptDialog", params)
            .await?;
        Ok(())
    }
}

/// Run `wait`, a wait for something that the page of `session` does, but fail
/// with [`ZendriverError::DialogOpen`] when a dialog holds the page up that
/// nobody has promised to answer. The dialog `known` doesn't count: the
/// caller knows that what it waits for will close it.
pub(crate) async fn unless_dialog<T>(
    session: &SessionHandle,
    known: Option<&Arc<DialogInfo>>,
    wait: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        result = wait => result,
        dialog = session.wait_for_dialog(known) => Err(ZendriverError::dialog_open(&dialog)),
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use zendriver_transport::testing::MockConnection;

    /// What [`Dialog::accept`] and [`Dialog::dismiss`] send: a `prompt` is
    /// accepted with the given text, or else with its default.
    #[tokio::test]
    async fn answers_send_handle_java_script_dialog() {
        let (mut mock, conn) = MockConnection::pair();
        let session = SessionHandle::new(conn.clone(), "S1");
        let info = DialogInfo {
            dialog_type: DialogType::Prompt,
            message: "What is your name?".into(),
            default_prompt: Some("Anonymous".into()),
            url: "https://example.com/form".into(),
        };
        let dialog = Dialog::new(&info, &session, None);
        for (text, sent) in [
            (Some("Alice"), "Alice"),
            (Some(""), ""),
            (None, "Anonymous"),
        ] {
            let answer = tokio::spawn(dialog.clone().accept(text.map(str::to_owned)));
            let id = mock.expect_cmd("Page.handleJavaScriptDialog").await;
            let expected = json!({ "accept": true, "promptText": sent });
            assert_eq!(mock.last_sent()["params"], expected);
            mock.reply(id, json!({})).await;
            answer.await.unwrap().unwrap();
        }
        let answer = tokio::spawn(dialog.dismiss());
        let id = mock.expect_cmd("Page.handleJavaScriptDialog").await;
        assert_eq!(mock.last_sent()["params"], json!({ "accept": false }));
        mock.reply(id, json!({})).await;
        answer.await.unwrap().unwrap();
        conn.shutdown();
    }
}
