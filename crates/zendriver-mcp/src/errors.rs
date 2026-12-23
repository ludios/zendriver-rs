//! The error that every tool returns.
//!
//! A tool that fails, on a wrong argument included, answers with a result
//! whose `isError` is `true`, as the MCP specification asks, so that the
//! model reads what went wrong and can correct itself. rmcp makes that result
//! from a [`McpServerError`], because it implements [`IntoContents`]; the
//! text is the error's [`Display`](std::fmt::Display), which also names the
//! tool to call next where one can help. An [`rmcp::ErrorData`] would become
//! a JSON-RPC error instead, of which some clients show the model little.

use rmcp::model::{ContentBlock, IntoContents};
use zendriver::ZendriverError;

use crate::tools::dialogs::shorten;

/// MCP-server-layer error.
///
/// Carries either an MCP-specific failure or a wrapped zendriver lib error.
#[derive(Debug, thiserror::Error)]
pub enum McpServerError {
    /// `browser_open` has not been called yet (or `browser_close` already ran).
    #[error("Browser not open. Call `browser_open` first.")]
    BrowserNotOpen,

    /// `browser_open` was called while a Browser is already attached to this
    /// session.
    #[error("Browser already open. Call `browser_close` first.")]
    BrowserAlreadyOpen,

    /// `current_tab_id` is `None` or doesn't resolve to any live tab.
    #[error("No current tab. Open a tab via `browser_tab_new` or `browser_open`.")]
    NoCurrentTab,

    /// `browser_expect_await` / `_cancel` was passed an unknown id.
    #[error("Expectation `{0}` not found. Did you call `browser_expect_register` first?")]
    ExpectationNotFound(String),

    /// A `browser_intercept_*` tool was passed an id that names no entry
    /// (of the current tab's list, or added by `browser_intercept_add_rule`).
    #[error("Intercept rule `{0}` not found. Use `browser_intercept_list_rules` to read the ids.")]
    RuleNotFound(String),

    /// `browser_open` was called after a shutdown signal, which has closed
    /// (or will close) the session's browser.
    #[error("The server is shutting down, so it opens no browser.")]
    ShuttingDown,

    /// The arguments can't be used, alone or together. The text says why.
    #[error("{0}")]
    InvalidInput(String),

    /// Something else failed outside the library, a file access say. The
    /// text says what.
    #[error("{0}")]
    Failed(String),

    /// The library failed.
    #[error("{}", zendriver_text(.0))]
    Zendriver(#[from] ZendriverError),
}

impl IntoContents for McpServerError {
    fn into_contents(self) -> Vec<ContentBlock> {
        self.to_string().into_contents()
    }
}

/// What a tool says when the library failed with `err`: for some errors more
/// than the library's own text, so that the agent knows what to do next.
fn zendriver_text(err: &ZendriverError) -> String {
    match err {
        ZendriverError::ElementNotFound { selector } => {
            format!("No element matched `{selector}`. Try `browser_html` to inspect current page.")
        }
        ZendriverError::Timeout(d) => format!(
            "Operation timed out after {d:?}. Inspect with `browser_html`, or retry with a larger timeout if this tool takes one."
        ),
        ZendriverError::NotActionable(_, reason) => format!(
            "Element not actionable: {reason}. Inspect with `browser_html` or wait for the page to settle."
        ),
        ZendriverError::TabNotFound(id) => {
            format!("Tab `{id}` not found. Use `browser_tab_list` to enumerate live tabs.")
        }
        ZendriverError::FrameNotFound(id) => {
            format!("Frame `{id}` not found. Use `browser_frame_list` to enumerate frames.")
        }
        ZendriverError::Navigation(msg) => format!("Navigation failed: {msg}"),
        ZendriverError::JsException(msg) => {
            format!("JavaScript exception during evaluation: {msg}")
        }
        ZendriverError::ElementStale => {
            "The page removed the element before the tool was done with it. `browser_find` tells whether its selector still matches."
                .into()
        }
        ZendriverError::DialogOpen {
            dialog_type,
            message,
        } => format!(
            "The page stands still, because it shows a JavaScript {dialog_type} dialog: {:?}. Answer that with `browser_handle_dialog`. This call may already have had its effect, so check the page before you repeat it.",
            shorten(message)
        ),
        _ => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each of these errors names the tool that can help.
    #[test]
    fn the_text_names_the_tool_to_call_next() {
        let missing = ZendriverError::ElementNotFound {
            selector: "css(button.primary)".into(),
        };
        let dialog = ZendriverError::DialogOpen {
            dialog_type: zendriver::DialogType::Alert,
            message: "Saved".into(),
        };
        let cases: [(McpServerError, &str); 9] = [
            (McpServerError::BrowserNotOpen, "`browser_open`"),
            (McpServerError::BrowserAlreadyOpen, "`browser_close`"),
            (McpServerError::NoCurrentTab, "`browser_tab_new`"),
            (
                McpServerError::ExpectationNotFound("e1".into()),
                "`browser_expect_register`",
            ),
            (
                McpServerError::RuleNotFound("r1".into()),
                "`browser_intercept_list_rules`",
            ),
            (missing.into(), "`browser_html`"),
            (dialog.into(), "`browser_handle_dialog`"),
            (ZendriverError::ElementStale.into(), "`browser_find`"),
            (
                ZendriverError::TabNotFound("T9".into()).into(),
                "`browser_tab_list`",
            ),
        ];
        for (err, tool) in cases {
            assert!(err.to_string().contains(tool), "{err}");
        }
    }

    /// A tab that wasn't set up (on `browser_open`, the main tab, say) is
    /// reported with its cause, and without naming a tool: `browser_tab_list`
    /// can't help, as no tab was registered, and none at all is open when
    /// `browser_open` fails.
    #[test]
    fn tab_setup_names_its_cause_and_no_next_tool() {
        let err = McpServerError::from(ZendriverError::TabSetup {
            target_id: "T1".into(),
            reason: "Chrome detached the target first".into(),
        });
        let text = err.to_string();
        assert!(text.contains("Chrome detached the target first"), "{text}");
        assert!(!text.contains("browser_"), "{text}");
    }
}
