//! Transport-layer errors.

use std::sync::Arc;

use crate::dialogs::DialogInfo;

/// Failures below a CDP response being routed back to its caller: of the
/// connection, or ([`SessionDetached`](Self::SessionDetached)) of the
/// command's session alone, while the connection lives on.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransportError {
    /// The WebSocket closed without Chrome having sent a Close frame.
    #[error("websocket closed unexpectedly")]
    Disconnected,

    /// Tungstenite raised an error on the underlying WebSocket.
    #[error("websocket: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),

    /// JSON serialization or framing failed.
    #[error("framing: {0}")]
    Frame(#[from] serde_json::Error),

    /// The actor task has been told to shut down — pending calls drain with
    /// this variant so callers don't hang forever.
    #[error("connection shut down")]
    Shutdown,

    /// The session that the command was sent on is gone: Chrome detached it
    /// (its target closed, or it was detached), with the command in flight
    /// or before the command was sent. The connection, and its other
    /// sessions, live on. A command in flight at the detach is dropped by
    /// Chrome when the session's target closes, so the actor fails it at the
    /// detach instead of leaving it to its timeout; a command sent after the
    /// detach is answered by Chrome with "Session with given id not found",
    /// which maps here too.
    #[error("session detached by Chrome")]
    SessionDetached,

    /// The actor sent a reply but the oneshot receiver had already been
    /// dropped. Carries the originating command id for diagnostics.
    #[error("response channel dropped before reply (id={id})")]
    ResponseDropped {
        /// Command id whose reply landed without a receiver.
        id: u64,
    },

    /// An I/O error occurred (typically inside tungstenite).
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Result of a CDP call: either a transport-level failure, or a structured
/// JSON-RPC error returned by Chrome. Higher layers (the `zendriver` crate)
/// map `Rpc` into the typed `ZendriverError::Cdp` variant.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CallError {
    /// A failure below Chrome's answering (see [`TransportError`]): the
    /// connection is gone, or — [`TransportError::SessionDetached`] — only
    /// the command's session is.
    #[error("transport: {0}")]
    Transport(#[from] TransportError),
    /// Chrome answered the command with a structured JSON-RPC error. Carries
    /// the JSON-RPC `code`, `message`, and optional `data` payload.
    #[error("CDP RPC error [{0}] {1}")]
    Rpc(i32, String, Option<serde_json::Value>),

    /// The call did not complete within its budget. The budget covers the
    /// **whole** call, so this has two routes:
    ///
    /// - the command was written to the socket and Chrome never answered it;
    ///   or
    /// - the command never reached the socket at all, because the actor's
    ///   command channel stayed full for the entire budget.
    ///
    /// The variant does not distinguish them — a caller cannot tell from the
    /// error whether Chrome ever saw the command.
    ///
    /// Deliberately distinct from both siblings, because the three mean
    /// different things and warrant different responses:
    ///
    /// - [`CallError::Rpc`] — Chrome heard the command and **said no**. The
    ///   browser is healthy; the command was wrong. Retrying is pointless.
    /// - [`CallError::Transport`] — the **connection broke** (Chrome may be
    ///   gone; the handle is unusable), or — [`TransportError::SessionDetached`]
    ///   — the command's session is gone while the connection lives on.
    /// - `Timeout` — the connection has **not reported a failure**. Chrome is
    ///   wedged, the operation is slower than the budget allows, or the actor
    ///   is too backed up to take the command. Retrying (or raising the
    ///   budget) can be reasonable.
    ///
    /// Carries the method name because that is the diagnostic that makes a
    /// stuck call actionable: "the call did not complete" is not a bug report,
    /// "`Page.navigate` did not complete within 180s" is.
    #[error("CDP call `{method}` did not complete within {budget:?}")]
    Timeout {
        /// The CDP method that did not complete (e.g. `"Page.navigate"`).
        method: String,
        /// The budget that elapsed. It bounds the whole call, so it may have
        /// run out while the command was still queued, before Chrome saw it.
        budget: std::time::Duration,
    },

    /// A JavaScript dialog is open in the command's session, so Chrome
    /// wouldn't carry the command out until somebody answers the dialog
    /// ([`SessionHandle::answer_dialog`](crate::session::SessionHandle::answer_dialog)).
    ///
    /// The dialog was open already when the command was to be sent, and then
    /// it wasn't sent; or it opened while the command was under way, and then
    /// Chrome may still carry the command out once the dialog is closed.
    #[error("{0}")]
    DialogOpen(Arc<DialogInfo>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_disconnected_is_stable() {
        assert_eq!(
            TransportError::Disconnected.to_string(),
            "websocket closed unexpectedly"
        );
    }

    #[test]
    fn display_shutdown_is_stable() {
        assert_eq!(TransportError::Shutdown.to_string(), "connection shut down");
    }

    #[test]
    fn display_session_detached_is_stable() {
        assert_eq!(
            TransportError::SessionDetached.to_string(),
            "session detached by Chrome"
        );
    }

    #[test]
    fn display_response_dropped_includes_id() {
        let e = TransportError::ResponseDropped { id: 42 };
        assert_eq!(
            e.to_string(),
            "response channel dropped before reply (id=42)"
        );
    }

    /// The wording is load-bearing, not cosmetic: the budget wraps the enqueue
    /// as well as the reply, so a `Timeout` can be returned for a command
    /// Chrome never saw. "went unanswered" claimed the command reached the
    /// socket, which is only true on one of the two routes into this variant.
    #[test]
    fn display_call_timeout_names_the_method_and_budget_without_claiming_chrome_saw_it() {
        let e = CallError::Timeout {
            method: "Page.navigate".into(),
            budget: std::time::Duration::from_secs(180),
        };
        assert_eq!(
            e.to_string(),
            "CDP call `Page.navigate` did not complete within 180s"
        );
    }

    #[test]
    fn source_preserved_through_ws_wrap() {
        // Construct a tungstenite error and wrap it; check source chain works.
        let tung = tokio_tungstenite::tungstenite::Error::ConnectionClosed;
        let wrapped = TransportError::from(tung);
        // Display starts with "websocket: "
        assert!(wrapped.to_string().starts_with("websocket: "));
        // source() returns the inner
        assert!(std::error::Error::source(&wrapped).is_some());
    }
}
