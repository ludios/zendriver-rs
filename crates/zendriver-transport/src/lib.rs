//! Internal CDP transport for `zendriver`: WebSocket I/O, command/response
//! routing, event delivery.
//!
//! > [!WARNING]
//! > This crate has **no independent SemVer contract** — its surface may
//! > rearrange in any minor release. Depend on the [`zendriver`] crate's
//! > re-exports instead; see [`SEMVER.md`] for the policy.
//!
//! For a high-level walkthrough of the actor/observer model see the
//! [Architecture chapter](https://turtiesocks.github.io/zendriver-rs/architecture.html)
//! of the [zendriver-rs user guide](https://turtiesocks.github.io/zendriver-rs/).
//!
//! # What lives here
//!
//! - [`Connection`] — cheap, clonable handle to the actor task. All `Tab`s
//!   and `Element`s hold one.
//! - [`SessionHandle`] — a connection scoped to a particular CDP `sessionId`.
//!   Its [`events`](session::SessionHandle::events) stream delivers the
//!   session's events in order and without gaps ([`SessionEvents`]), until
//!   one [`SessionEnd`] says why it stopped.
//! - [`DialogInfo`] — a JavaScript dialog that is open in a session. Commands
//!   that need the page fail with it ([`CallError::DialogOpen`]) unless
//!   somebody holds a [`DialogClaim`] on it; see [`dialogs`].
//! - [`CdpCommand`] / [`CdpInbound`] / [`CdpRpcError`] / [`RawEvent`] — wire
//!   types.
//! - [`AccountedRawEvent`] — opt-in loss-accounted alternative to
//!   `RawEvent`, delivered by
//!   [`Connection::subscribe_raw_accounted`](connection::Connection::subscribe_raw_accounted);
//!   reports lag, reconnects, disconnects, and shutdowns explicitly instead
//!   of silently dropping frames.
//! - [`TargetObserver`] — observer trait fired on `Target.attachedToTarget`
//!   before the debugger is released; used by `zendriver-stealth` to install
//!   patches on new pages.
//! - [`CallError`] / [`TransportError`] — error types surfaced via
//!   `zendriver`'s `ZendriverError::Transport` / `Cdp` variants.
//!
//! [`zendriver`]: https://docs.rs/zendriver
//! [`SEMVER.md`]: https://github.com/TurtIeSocks/zendriver-rs/blob/main/SEMVER.md#internal-crates

#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod actor;
pub mod connection;
pub mod dialogs;
pub mod error;
pub mod frame;
pub mod observer;
pub mod routes;
pub mod session;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use connection::{
    Connection, DEFAULT_CALL_TIMEOUT, DEFAULT_OBSERVER_TIMEOUT, connect, connect_with_observers,
    spawn_actor, spawn_actor_with_observers,
};
pub use dialogs::{DialogClaim, DialogInfo, DialogType};
pub use error::{CallError, TransportError};
pub use frame::{AccountedRawEvent, CdpCommand, CdpInbound, CdpRpcError, RawEvent};
pub use observer::{
    ObserverError, ObserverFailurePolicy, PausedSession, TargetInfo, TargetObserver,
};
pub use routes::{SESSION_QUEUE_CAPACITY, SessionEnd, SessionEvents};
pub use session::SessionHandle;
