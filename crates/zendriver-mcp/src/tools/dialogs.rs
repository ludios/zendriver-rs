//! JavaScript dialogs — `browser_handle_dialog`, and [`OpenDialog`], with
//! which the results of other tools report a dialog.
//!
//! While a dialog is open, the page stands still: the library fails a call
//! that needs the page with [`zendriver::ZendriverError::DialogOpen`], whose
//! text names `browser_handle_dialog`
//! (see [`McpServerError`](crate::errors::McpServerError)). A tool that
//! succeeds although a dialog is open, such as the click that opened it,
//! reports the dialog in its result.

use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zendriver::ZendriverError;

use crate::errors::McpServerError;
use crate::state::SessionState;
use crate::tools::common::current_tab;

/// The most characters of a text of the page's that a dialog is reported
/// with.
const MAX_TEXT_CHARS: usize = 2_000;

/// How long [`handle`] waits for the page to go on after its answer.
const PAGE_GOES_ON_WITHIN: Duration = Duration::from_secs(2);

/// `text`, cut to [`MAX_TEXT_CHARS`].
pub(crate) fn shorten(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}… (cut)", &text[..end]),
        None => text.to_owned(),
    }
}

/// A JavaScript dialog that is open on a tab.
#[derive(Debug, Serialize, JsonSchema, PartialEq, Eq)]
pub struct OpenDialog {
    /// `alert`, `confirm`, `prompt` or `beforeunload` ("Leave site?").
    pub dialog_type: String,
    /// The text that the page shows in the dialog; cut if it is very long.
    pub message: String,
    /// The text that a `prompt` is prefilled with, if there is any; cut if it
    /// is very long.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_prompt: Option<String>,
}

impl OpenDialog {
    /// The dialog that is open on `tab`, if there is one.
    pub(crate) fn on(tab: &zendriver::Tab) -> Option<Self> {
        tab.dialog().as_ref().map(Self::from)
    }
}

impl From<&zendriver::Dialog> for OpenDialog {
    fn from(dialog: &zendriver::Dialog) -> Self {
        Self {
            dialog_type: dialog.dialog_type.to_string(),
            message: shorten(&dialog.message),
            default_prompt: dialog.default_prompt.as_deref().map(shorten),
        }
    }
}

/// The outcome `waited` of a wait for the page, for a tool whose result
/// reports an open dialog ([`OpenDialog::on`]): a dialog that ended the wait
/// isn't a failure then.
pub(crate) fn unless_dialog(waited: Result<(), ZendriverError>) -> Result<(), ZendriverError> {
    match waited {
        Err(ZendriverError::DialogOpen { .. }) => Ok(()),
        _ => waited,
    }
}

/// Input for `browser_handle_dialog`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HandleDialogInput {
    /// `true` presses OK, `false` presses Cancel. An `alert` closes either
    /// way.
    pub accept: bool,
    /// The text to enter in a `prompt` before pressing OK. Without it, the
    /// prompt keeps the text that it is prefilled with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
}

/// Output of `browser_handle_dialog`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HandleDialogOutput {
    /// The dialog that was answered.
    pub handled: OpenDialog,
    /// The dialog that the page opened next, if it did so within about 2
    /// seconds. It needs an answer too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<OpenDialog>,
}

/// Answer the dialog that is open on the current tab.
pub async fn handle(
    state: Arc<Mutex<SessionState>>,
    input: HandleDialogInput,
) -> Result<HandleDialogOutput, McpServerError> {
    let tab = current_tab(&*state.lock().await).await?;
    let dialog = tab.dialog().ok_or_else(|| {
        McpServerError::Failed(
            "The current tab doesn't show a JavaScript dialog that needs an answer.".into(),
        )
    })?;
    let handled = OpenDialog::from(&dialog);
    if input.accept {
        dialog.accept(input.prompt_text).await?;
    } else {
        dialog.dismiss().await?;
    }
    // The page's script runs on now, and may open another dialog. The page
    // answers this once the script has ended; and if a dialog opens instead,
    // this fails. Either way, `OpenDialog::on` is up to date then.
    let _ = tokio::time::timeout(PAGE_GOES_ON_WITHIN, tab.evaluate::<i32>("1")).await;
    Ok(HandleDialogOutput {
        handled,
        dialog: OpenDialog::on(&tab),
    })
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn handle_without_browser_errors() {
        let state = Arc::new(Mutex::new(SessionState::new()));
        let input = HandleDialogInput {
            accept: true,
            prompt_text: None,
        };
        let err = handle(state, input).await.unwrap_err();
        assert!(matches!(err, McpServerError::BrowserNotOpen), "{err:?}");
    }

    /// A long text is cut at a character, not within one.
    #[test]
    fn shorten_cuts_only_long_texts() {
        let fits = "é".repeat(MAX_TEXT_CHARS);
        assert_eq!(shorten(&fits), fits);
        assert_eq!(shorten(&format!("{fits}é")), format!("{fits}… (cut)"));
    }
}
