//! ConnectionActor: tokio task owning the WebSocket. Routes commands and
//! responses by id, fans events out on a broadcast bus and onto the queues
//! of each session's subscribers, and dispatches `TargetObserver`s on
//! `Target.attachedToTarget`.

use std::any::Any;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::stream::FuturesUnordered;
use futures::{FutureExt, SinkExt, StreamExt, TryStreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, trace, warn};

use crate::connection::{Connection, ConnectionInner, GenerationEnd, decode_reply};
use crate::dialogs::{Answer, DialogInfo};
use crate::error::{CallError, TransportError};
use crate::frame::{AccountedRawEvent, CdpCommand, CdpInbound, CdpRpcError, RawEvent};
use crate::observer::{
    ObserverError, ObserverFailurePolicy, PausedSession, TargetInfo, TargetObserver, Unanswered,
    check_answer,
};
use crate::routes::{self, Routes, SessionEnd};
use crate::session::SessionHandle;

/// Outbound command sent from a `Connection` handle to the actor.
#[derive(Debug)]
pub(crate) struct OutboundCmd {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
    pub reply: oneshot::Sender<Result<Value, CdpRpcError>>,
}

/// Default broadcast bus capacity. Lagged subscribers drop frames.
pub(crate) const EVENT_BUS_CAPACITY: usize = 1024;

/// Depth of the command channel feeding the actor
/// ([`Connection`] handle → [`run_actor`]).
///
/// Named rather than written at each `mpsc::channel` site because the two
/// sites are far apart — the initial spawn and
/// [`Connection::reconnect`](crate::connection::Connection::reconnect) — and
/// tuning one without the other would silently give a reconnected connection a
/// different queue depth than it had on first connect. Also depended on by
/// [`Connection::call_raw_with_timeout`](crate::connection::Connection::call_raw_with_timeout)'s
/// rustdoc, which explains why the per-call budget has to cover the enqueue.
pub(crate) const CMD_CHANNEL_CAPACITY: usize = 64;

/// How many dispatched commands may pass between sweeps of the pending-reply
/// map.
///
/// A `call_raw` that hits its budget drops its reply receiver and walks away,
/// but the matching `oneshot::Sender` stays keyed in `pending` until Chrome
/// answers that id — which, for the wedged browser the budget exists to
/// escape, never happens. Left alone the map grows for the life of the
/// connection.
///
/// Sweeping every 256 dispatches bounds the debris at a few hundred small heap
/// entries — tens of kilobytes at the bound, since each `oneshot::Sender` is
/// one pointer wide but retains a heap cell sized for
/// `Result<Value, CdpRpcError>` — for one `HashMap::retain` per 256 commands.
/// Deliberately **not** a capacity cap on `pending`: refusing to enqueue
/// commands would shed real work on a busy connection, which is worse than a
/// slow leak.
///
/// The counter advances on dispatch rather than on a clock, so this bounds the
/// debris by command count, not by wall time: an idle connection holds whatever
/// it has accumulated until traffic resumes.
const PENDING_SWEEP_DISPATCH_INTERVAL: u64 = 256;

/// Drop every pending entry whose caller has gone away — its reply receiver
/// dropped, i.e. a `call_raw` that timed out or was cancelled. Returns how
/// many entries were removed.
///
/// Dropping the sender early is invisible to the caller (it is already gone);
/// a late reply for a swept id lands on the existing "response for unknown id"
/// branch, exactly as it already does when a caller drops mid-flight.
fn sweep_pending(pending: &mut HashMap<u64, PendingCall>) -> usize {
    let before = pending.len();
    pending.retain(|_id, call| !call.reply.is_closed());
    before - pending.len()
}

/// A command sent to Chrome and not yet answered.
struct PendingCall {
    /// The session the command was sent on; `None` for the root session.
    session_id: Option<String>,
    /// Where the answer goes.
    reply: oneshot::Sender<Result<Value, CdpRpcError>>,
}

/// Fail every pending command of the session `session_id`, which Chrome has
/// detached, with Chrome's own session-not-found code
/// ([`crate::connection::SESSION_NOT_FOUND_CODE`]): Chrome drops such a
/// command when the session's target closes. Returns how many commands
/// matched (each was sent the error, whether or not its caller still
/// waited).
fn fail_detached_session_pendings(
    pending: &mut HashMap<u64, PendingCall>,
    session_id: &str,
) -> usize {
    let detached: Vec<u64> = pending
        .iter()
        .filter(|(_id, call)| call.session_id.as_deref() == Some(session_id))
        .map(|(id, _call)| *id)
        .collect();
    for id in &detached {
        if let Some(call) = pending.remove(id) {
            let _ = call.reply.send(Err(CdpRpcError {
                code: crate::connection::SESSION_NOT_FOUND_CODE,
                message: "Session with given id not found.".into(),
                data: None,
            }));
        }
    }
    detached.len()
}

/// Accounted-bus plumbing for one actor run: the second, opt-in broadcast
/// sender plus this run's generation number. Bundled into a struct (rather
/// than two more [`run_actor`] parameters) to keep the function signature
/// under clippy's `too_many_arguments` threshold and to make the bus/
/// generation pairing explicit at each call site — mirrors the
/// [`crate::connection`]-side rationale for bundling wide handshake inputs
/// into a struct.
pub(crate) struct AccountedBus {
    /// Second broadcast bus behind
    /// [`Connection::subscribe_raw_accounted`](crate::connection::Connection::subscribe_raw_accounted).
    pub(crate) tx: broadcast::Sender<AccountedRawEvent>,
    /// This actor run's generation number, stamped onto every
    /// [`AccountedRawEvent`] it produces.
    pub(crate) generation: u64,
}

/// `Target.attachedToTarget` event payload (we only deserialize what we need).
#[derive(serde::Deserialize)]
struct TargetAttached {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "targetInfo")]
    target_info: TargetInfo,
    #[serde(default, rename = "waitingForDebugger")]
    waiting_for_debugger: bool,
}

impl TargetAttached {
    /// Whether the target is a new tab that a page has opened, paused before
    /// its first script.
    fn opened_by_a_page(&self) -> bool {
        let target = &self.target_info;
        self.waiting_for_debugger && target.kind == "page" && target.opener_id.is_some()
    }

    /// Whether the target is a tab that Chrome has paused before it has a
    /// page to run commands in: Chrome answers most commands to it only once
    /// it is released and its site has responded. Those are the tabs that
    /// can't reach their opener (seen with Chrome 157 and 159).
    fn answers_only_once_released(&self) -> bool {
        self.opened_by_a_page() && !self.target_info.can_access_opener
    }
}

/// `Target.detachedFromTarget` event payload.
#[derive(serde::Deserialize)]
struct TargetDetached {
    #[serde(rename = "sessionId")]
    session_id: String,
}

/// Whether a failed read or write on an actor's socket is expected, and so
/// not an error: the actor's `shutdown` was requested, or
/// [`Connection::expect_disconnect`] declared the death of this actor's
/// socket. `weak_inner` points to the actor's connection, and `generation`
/// is the actor's generation.
fn socket_death_expected(
    shutdown: &CancellationToken,
    weak_inner: &Weak<ConnectionInner>,
    generation: u64,
) -> bool {
    shutdown.is_cancelled()
        || weak_inner.upgrade().is_some_and(|inner| {
            let declared = inner
                .disconnect_expected_generation
                .load(std::sync::atomic::Ordering::Relaxed);
            declared == generation
        })
}

/// Accept `dialog`, which [`Dialogs::apply`](crate::dialogs::Dialogs::apply)
/// returned for `session`.
async fn accept_dialog(session: SessionHandle, dialog: Arc<DialogInfo>) {
    let answer = Answer::to_accepted(session, &dialog);
    if let Err(e) = answer.send(json!({ "accept": true })).await {
        // Somebody else, such as the user of a headful Chrome, was faster;
        // or the tab is gone.
        debug!(error = %e, "couldn't accept a beforeunload dialog");
    }
}

/// Ends a generation in the connection's [`Routes`] when the actor of that
/// generation stops, however it stops: when it returns, panics, or its task
/// is dropped (as a runtime shutting down does).
struct RoutesEnder {
    /// `None` once ended, or if the actor runs without a connection.
    routes: Option<Arc<Mutex<Routes>>>,
    generation: u64,
}

impl RoutesEnder {
    /// End the generation now, for the reason `end`, unless it was already
    /// ended.
    fn end(&mut self, end: SessionEnd) {
        if let Some(routes) = self.routes.take() {
            routes::lock(&routes).end_generation(self.generation, end);
        }
    }
}

impl Drop for RoutesEnder {
    fn drop(&mut self) {
        self.end(SessionEnd::Shutdown);
    }
}

/// Runs the actor loop until `shutdown` is cancelled or the WS dies.
///
/// Generic over the WS sink + stream so tests can drive in-memory streams
/// instead of real WebSockets.
///
/// `observers` are invoked serially (in registration order) on each new
/// `Target.attachedToTarget`. The handler runs in a spawned task so the actor
/// loop stays responsive; `weak_inner` lets the handler reconstruct a
/// `Connection` (without forming a strong cycle) to talk back through this
/// same actor.
///
/// `accounted` bundles the second, opt-in broadcast bus behind
/// [`Connection::subscribe_raw_accounted`](crate::connection::Connection::subscribe_raw_accounted)
/// with this actor run's generation number, stamped onto every
/// [`AccountedRawEvent`] it produces. Mirroring onto `accounted.tx` — the
/// per-event clone of [`RawEvent`] and the send itself — is gated behind
/// `accounted.tx.receiver_count() > 0` so a connection with no accounted
/// subscribers pays nothing per event beyond the existing `event_tx`
/// broadcast.
pub(crate) async fn run_actor<S>(
    mut ws: S,
    mut cmd_rx: mpsc::Receiver<OutboundCmd>,
    event_tx: broadcast::Sender<RawEvent>,
    accounted: AccountedBus,
    shutdown: CancellationToken,
    observers: Vec<Arc<dyn TargetObserver>>,
    weak_inner: Weak<ConnectionInner>,
) where
    S: futures::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let mut pending: HashMap<u64, PendingCall> = HashMap::new();
    let mut next_id: u64 = 1;
    // The subscribers of each session's events. `None` if the connection is
    // gone already, or in a test that runs the actor without one.
    let routes: Option<Arc<Mutex<Routes>>> =
        weak_inner.upgrade().map(|inner| Arc::clone(&inner.routes));
    let mut routes_ender = RoutesEnder {
        routes: routes.clone(),
        generation: accounted.generation,
    };
    // Per-generation monotonic counter for `AccountedRawEvent::Event::sequence`.
    // Reset to 1 on every actor run (a fresh call to `run_actor`, i.e. every
    // reconnect); only advances when `accounted_tx` actually has a
    // subscriber, since it counts positions *on the accounted bus*.
    let mut next_accounted_sequence: u64 = 1;
    // Commands dispatched since the last `sweep_pending`. See
    // [`PENDING_SWEEP_DISPATCH_INTERVAL`].
    let mut dispatched_since_sweep: u64 = 0;

    // Sentinel stamped onto drained pendings when the loop exits. Defaults to
    // the clean-shutdown code; the unexpected-ws-death branches below flip it
    // to `DISCONNECTED_CODE` so callers awaiting a CDP call during a dropped
    // connection can distinguish "Chrome died / socket dropped" from a
    // caller-requested `shutdown()`.
    let mut drain_code = crate::connection::SHUTDOWN_DRAIN_CODE;

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                debug!("actor shutdown received; draining {} pending", pending.len());
                break;
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    debug!("cmd channel closed; shutting down");
                    break;
                };
                let id = next_id;
                next_id = next_id.wrapping_add(1);
                let frame = CdpCommand {
                    id,
                    method: &cmd.method,
                    params: cmd.params,
                    session_id: cmd.session_id.as_deref(),
                };
                match serde_json::to_string(&frame) {
                    Ok(s) => {
                        trace!(id, method = %cmd.method, "send");
                        if let Err(e) = ws.send(Message::text(s)).await {
                            if socket_death_expected(&shutdown, &weak_inner, accounted.generation) {
                                debug!("ws send failed, as expected: {e}");
                            } else {
                                error!("ws send failed: {e}");
                            }
                            // Same sentinel the remaining pendings get below:
                            // a failed write means the socket died, and this
                            // command is the one that hit the death first. A
                            // generic `-32000` here would surface as an
                            // ordinary `CallError::Rpc` — a code Chrome itself
                            // emits constantly — so the caller's
                            // `Disconnected` recovery would never fire for the
                            // very call that discovered the disconnect.
                            let _ = cmd.reply.send(Err(CdpRpcError {
                                code: crate::connection::DISCONNECTED_CODE,
                                message: format!("ws send failed: {e}"),
                                data: None,
                            }));
                            // A failed write means the socket died — treat the
                            // remaining pendings as an unexpected disconnect,
                            // consistent with the read-side death branches.
                            drain_code = crate::connection::DISCONNECTED_CODE;
                            break;
                        }
                        pending.insert(
                            id,
                            PendingCall {
                                session_id: cmd.session_id,
                                reply: cmd.reply,
                            },
                        );
                        dispatched_since_sweep += 1;
                        if dispatched_since_sweep >= PENDING_SWEEP_DISPATCH_INTERVAL {
                            dispatched_since_sweep = 0;
                            let swept = sweep_pending(&mut pending);
                            if swept > 0 {
                                debug!(
                                    swept,
                                    remaining = pending.len(),
                                    "swept pendings whose caller had gone away"
                                );
                                // Publish the count so the sweep is observable
                                // from outside this loop: `pending` is a local,
                                // and a `debug!` nothing reads is not a fact a
                                // test can assert on. The upgrade costs a
                                // refcount bump at most once per
                                // `PENDING_SWEEP_DISPATCH_INTERVAL` commands,
                                // and only when the sweep actually reaped
                                // something.
                                if let Some(inner) = weak_inner.upgrade() {
                                    inner.swept_total.fetch_add(
                                        swept as u64,
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = cmd.reply.send(Err(CdpRpcError {
                            code: -32700,
                            message: format!("serialize: {e}"),
                            data: None,
                        }));
                    }
                }
            }
            frame = ws.next() => {
                match frame {
                    None => {
                        debug!("ws stream ended");
                        // Stream vanished without a caller-requested shutdown:
                        // an unexpected disconnect, not a clean close.
                        drain_code = crate::connection::DISCONNECTED_CODE;
                        break;
                    }
                    Some(Err(e)) => {
                        // Expected after a requested shutdown, which the
                        // socket's death can race, and after
                        // `expect_disconnect`.
                        if socket_death_expected(&shutdown, &weak_inner, accounted.generation) {
                            debug!("ws read failed, as expected: {e}");
                        } else {
                            error!("ws read failed: {e}");
                        }
                        drain_code = crate::connection::DISCONNECTED_CODE;
                        break;
                    }
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<CdpInbound>(&text) {
                            Ok(CdpInbound::Response { id, result, error, .. }) => {
                                match pending.remove(&id) { Some(call) => {
                                    let res = match error {
                                        Some(e) => Err(e),
                                        None    => Ok(result.unwrap_or(Value::Null)),
                                    };
                                    let _ = call.reply.send(res);
                                } _ => {
                                    warn!(id, "response for unknown id (caller dropped?)");
                                }}
                            }
                            Ok(CdpInbound::Event { method, params, session_id }) => {
                                // A session attached through another one
                                // ends with it, without a detach of its own.
                                if method == "Target.attachedToTarget" {
                                    let child = params["sessionId"].as_str();
                                    if let (Some(routes), Some(parent), Some(child)) =
                                        (&routes, &session_id, child)
                                    {
                                        routes::lock(routes).attach(accounted.generation, parent, child);
                                    }
                                }
                                // Branch on target-lifecycle events before broadcasting.
                                if method == "Target.attachedToTarget" && !observers.is_empty() {
                                    match serde_json::from_value::<TargetAttached>(params.clone()) {
                                        Ok(ev) => {
                                            match weak_inner.upgrade() { Some(strong) => {
                                                let conn = Connection { inner: strong };
                                                let timeout_dur = conn.observer_timeout();
                                                let observers_clone = observers.clone();
                                                let generation = accounted.generation;
                                                tokio::spawn(async move {
                                                    handle_target_attached(
                                                        conn,
                                                        generation,
                                                        ev,
                                                        observers_clone,
                                                        timeout_dur,
                                                    )
                                                    .await;
                                                });
                                            } _ => {
                                                warn!(
                                                    "Target.attachedToTarget arrived but \
                                                     Connection has dropped; skipping observers"
                                                );
                                            }}
                                        }
                                        Err(e) => error!(
                                            "bad Target.attachedToTarget payload: {e}"
                                        ),
                                    }
                                } else if method == "Target.detachedFromTarget" {
                                    match serde_json::from_value::<TargetDetached>(params.clone()) {
                                        Ok(ev) => {
                                            // The session, and the sessions
                                            // attached through it: Chrome
                                            // reports the end of none of
                                            // those, so their streams,
                                            // pending commands and observers
                                            // learn of it here.
                                            let mut ended = vec![ev.session_id.clone()];
                                            if let Some(routes) = &routes {
                                                ended.extend(
                                                    routes::lock(routes)
                                                        .detach(accounted.generation, &ev.session_id),
                                                );
                                            }
                                            let mut failed = 0;
                                            for session_id in &ended {
                                                failed += fail_detached_session_pendings(
                                                    &mut pending,
                                                    session_id,
                                                );
                                            }
                                            if failed > 0 {
                                                debug!(
                                                    session_id = %ev.session_id,
                                                    failed,
                                                    "failed the pending commands of a detached session"
                                                );
                                            }
                                            if !observers.is_empty() {
                                                let timeout_dur = match weak_inner.upgrade()
                                                { Some(strong) => {
                                                    Connection { inner: strong }.observer_timeout()
                                                } _ => {
                                                    // Connection has dropped — pick a
                                                    // short default so the task can't
                                                    // hang forever.
                                                    Duration::from_secs(5)
                                                }};
                                                for (obs, sid) in observers
                                                    .iter()
                                                    .flat_map(|obs| ended.iter().map(move |sid| (obs, sid)))
                                                {
                                                    let obs = obs.clone();
                                                    let sid = sid.clone();
                                                    tokio::spawn(async move {
                                                        let told = obs.on_target_detached(&sid);
                                                        notify(obs.as_ref(), "on_target_detached", &sid, timeout_dur, told).await;
                                                    });
                                                }
                                            }
                                        }
                                        Err(e) => warn!("bad Target.detachedFromTarget payload: {e}"),
                                    }
                                }
                                let ev = RawEvent { method, params, session_id };
                                if let Some(routes) = &routes {
                                    let accept = routes::lock(routes).dispatch(accounted.generation, &ev);
                                    if let Some(dialog) = accept
                                        && let Some(inner) = weak_inner.upgrade()
                                    {
                                        let conn = Connection { inner };
                                        let session = match ev.session_id.clone() {
                                            Some(id) => SessionHandle::in_generation(conn, id, accounted.generation),
                                            None => SessionHandle::new_root(conn),
                                        };
                                        tokio::spawn(accept_dialog(session, dialog));
                                    }
                                }
                                // Gate the per-event clone + accounted-bus send
                                // behind an actual subscriber: cloning `ev`
                                // (method String + params Value — potentially
                                // large Network.* JSON) is wasted work when
                                // nobody is listening on the accounted bus.
                                if accounted.tx.receiver_count() > 0 {
                                    let sequence = next_accounted_sequence;
                                    next_accounted_sequence =
                                        next_accounted_sequence.wrapping_add(1);
                                    let _ = accounted.tx.send(AccountedRawEvent::Event {
                                        generation: accounted.generation,
                                        sequence,
                                        event: ev.clone(),
                                    });
                                }
                                // Ignore SendError: zero subscribers is fine.
                                let _ = event_tx.send(ev);
                            }
                            Err(e) => warn!("frame parse failed: {e} (text: {text})"),
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        debug!("ws close frame; disconnecting");
                        // Chrome closed the socket on us — treat as an
                        // unexpected disconnect so in-flight callers see
                        // `Disconnected` rather than the clean-shutdown code.
                        drain_code = crate::connection::DISCONNECTED_CODE;
                        break;
                    }
                    Some(Ok(_)) => { /* ignore binary, ping, pong, frame */ }
                }
            }
        }
    }

    // End this generation, unless a `reconnect()` replaced this actor: that
    // ended the generation already (with `Reconnected`), and the connection's
    // state belongs to the new actor now. Under `generation_end`'s lock,
    // which a reconnect switches generations under, so that this actor can't
    // announce its end after the `Reconnected` of a reconnect that replaced
    // it, and a subscription that starts after the announcement still learns
    // of it (see `Connection::subscribe_raw_accounted`). Recorded before
    // `cmd_rx` drops (when this function returns), so a call that finds the
    // command channel closed learns why (see `actor_gone_error`).
    let ended = if drain_code == crate::connection::DISCONNECTED_CODE {
        GenerationEnd::SocketDied
    } else {
        GenerationEnd::ShutDown
    };
    if let Some(inner) = weak_inner.upgrade() {
        let mut end = inner
            .generation_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.generation.load(std::sync::atomic::Ordering::Relaxed) == accounted.generation {
            *end = Some(ended);
            let _ = accounted.tx.send(ended.announcement(accounted.generation));
        }
        // Under the same lock, so that both announce the same end. (`Routes`
        // keeps its own generation, so this does nothing if a reconnect
        // replaced this actor.)
        routes_ender.end(ended.into());
    }
    // If the connection is gone.
    routes_ender.end(ended.into());

    // Drain pending into transport errors so callers don't hang. `drain_code`
    // is a reserved sentinel matched by `Connection::call_raw`: it surfaces
    // drained pendings as `TransportError::Shutdown` (clean shutdown) or
    // `TransportError::Disconnected` (unexpected ws death) rather than a
    // generic `Rpc` error.
    let message = match ended {
        GenerationEnd::SocketDied => "connection lost",
        GenerationEnd::ShutDown => "connection shut down",
    };
    for (_id, call) in pending.drain() {
        let _ = call.reply.send(Err(CdpRpcError {
            code: drain_code,
            message: message.into(),
            data: None,
        }));
    }
    debug!(drain_code, "actor exit");
}

/// Who the setup of a target failed for, if not for an observer.
const TRANSPORT: &str = "transport";

/// Why the setup of a target failed.
struct SetupFailure {
    /// The [`TargetObserver::name`] of the observer whose setup it was, or
    /// [`TRANSPORT`] for the release.
    observer: &'static str,
    error: ObserverError,
}

/// The failure of a target's setup that is due to `error`, which the release
/// of the target ended with.
fn failed_release(error: ObserverError) -> SetupFailure {
    SetupFailure {
        observer: TRANSPORT,
        error,
    }
}

/// Run `observers` one after another on the just-attached target of `ev`,
/// each for at most `observer_timeout`, until one fails: it returns an error,
/// panics, or runs out of time.
///
/// An observer with [`ObserverFailurePolicy::BestEffort`] that runs out of
/// time doesn't fail: it is skipped, and the later ones still run. This
/// matters because zendriver registers its tab-registrar observer last as a
/// ready barrier (see `assemble_observer_chain` in `zendriver::browser`): if
/// a `BestEffort` timeout skipped the observers after it, the registrar would
/// never run and the target would leak — live and released, but absent from
/// `BrowserInner::tabs`.
///
/// `unanswered` collects the commands whose answers the caller must await
/// after the release (see [`PausedSession::apply`]); `None` if Chrome answers
/// before it.
async fn run_observers(
    conn: &Connection,
    generation: u64,
    ev: &TargetAttached,
    unanswered: Option<&Mutex<Vec<Unanswered>>>,
    observers: &[Arc<dyn TargetObserver>],
    observer_timeout: Duration,
) -> Result<(), SetupFailure> {
    for obs in observers {
        let observer = obs.name();
        let paused = PausedSession {
            session_id: &ev.session_id,
            target_info: &ev.target_info,
            waiting_for_debugger: ev.waiting_for_debugger,
            conn,
            generation,
            observer,
            unanswered,
        };
        let run = AssertUnwindSafe(obs.on_target_attached(paused)).catch_unwind();
        let error = match tokio::time::timeout(observer_timeout, run).await {
            Ok(Ok(Ok(()))) => continue,
            Ok(Ok(Err(error))) => error,
            Ok(Err(panic)) => ObserverError::Panicked(panic_payload(&panic)),
            Err(_) => match obs.failure_policy() {
                ObserverFailurePolicy::Required => ObserverError::Timeout(observer_timeout),
                ObserverFailurePolicy::BestEffort => {
                    warn!(
                        observer,
                        session_id = %ev.session_id,
                        "observer timed out; skipping (best-effort) and continuing the chain"
                    );
                    continue;
                }
            },
        };
        return Err(SetupFailure { observer, error });
    }
    Ok(())
}

/// Await Chrome's answers to all the commands `unanswered` of a released
/// target, or the first refusal: Chrome may refuse one command at once, and
/// another only when the site has responded.
async fn await_answers(unanswered: Vec<Unanswered>) -> Result<(), SetupFailure> {
    let answers = unanswered.into_iter().map(|command| async move {
        let answer = match command.reply.await {
            Ok(reply) => decode_reply(reply),
            // The actor died.
            Err(_) => Err(CallError::Transport(TransportError::Shutdown)),
        };
        check_answer(command.method, answer, command.tolerates).map_err(|error| SetupFailure {
            observer: command.observer,
            error,
        })
    });
    // (`try_join_all` wouldn't do: it awaits more than 30 futures in order.)
    answers.collect::<FuturesUnordered<_>>().try_collect().await
}

/// Run `told`, the call of the method `hook` that tells `observer` something
/// about the session `session_id`, for at most `timeout`. The transport can't
/// do anything about a panic or a timeout, so it only logs them.
async fn notify(
    observer: &dyn TargetObserver,
    hook: &'static str,
    session_id: &str,
    timeout: Duration,
    told: impl Future<Output = ()>,
) {
    let observer = observer.name();
    match tokio::time::timeout(timeout, AssertUnwindSafe(told).catch_unwind()).await {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => {
            let panic = panic_payload(&panic);
            error!(observer, %session_id, %panic, "an observer panicked in {hook}");
        }
        Err(_) => {
            warn!(observer, %session_id, "an observer timed out in {hook}");
        }
    }
}

/// Set up the just-attached target of `ev` with `observers`, release it, and
/// tell the observers how the setup ended
/// ([`TargetObserver::on_target_setup_ended`]). `generation` is that of the
/// socket that attached the target, and `observer_timeout` what each observer
/// may take.
///
/// If the setup fails, a tab that a page opened is closed, and any other
/// target is detached, which lets it run. A tab that Chrome answers only once
/// it is released ([`TargetAttached::answers_only_once_released`]) is released
/// before the answers to its setup commands can be awaited, so it may run for
/// a moment before it is closed.
///
/// ## Cancellation
///
/// `AssertUnwindSafe + catch_unwind` covers panics inside the observer
/// future, not cancellation of the outer task. In practice this function
/// runs inside a `tokio::spawn`'d task that has no `JoinHandle` retained
/// by the actor loop — the spawned task therefore cannot be cancelled by
/// the actor dropping. The task owns the [`Connection`] via the moved
/// `conn` field below, so the underlying transport stays alive at least
/// until the task completes naturally (or waits for a tab's site to
/// respond). The only way for in-flight CDP
/// calls to orphan is a runtime-wide shutdown, in which case the entire
/// process is tearing down and the calls are moot.
async fn handle_target_attached(
    conn: Connection,
    generation: u64,
    ev: TargetAttached,
    observers: Vec<Arc<dyn TargetObserver>>,
    observer_timeout: Duration,
) {
    const RELEASE: &str = "Runtime.runIfWaitingForDebugger";
    let session_id = ev.session_id.as_str();
    let on_session = || Some(session_id.to_owned());
    let connection = Arc::downgrade(&conn.inner);
    let late = ev.answers_only_once_released();
    // Chrome lets a target run that is detached. A tab that a page opened
    // would then run without its setup, and nobody would close it.
    let closes = ev.opened_by_a_page();
    let unanswered = Mutex::new(Vec::new());

    let mut setup = run_observers(
        &conn,
        generation,
        &ev,
        late.then_some(&unanswered),
        &observers,
        observer_timeout,
    )
    .await;
    let observed = setup.is_ok();
    if observed && !late {
        setup = match conn.call_raw(RELEASE, json!({}), on_session()).await {
            // A page that was running when it was attached may show a dialog
            // by now, or be busy. The release has nothing to do for it.
            Err(CallError::DialogOpen(_) | CallError::Timeout { .. }) => Ok(()),
            answer => check_answer(RELEASE.into(), answer, |_| false).map_err(failed_release),
        };
    } else if observed {
        let released = conn.enqueue(RELEASE.into(), json!({}), on_session()).await;
        // The site may take forever to respond, which mustn't keep the
        // connection alive.
        drop(conn);
        let mut unanswered = unanswered
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        setup = match released {
            Ok(reply) => {
                unanswered.push(Unanswered {
                    observer: TRANSPORT,
                    method: RELEASE.into(),
                    reply,
                    tolerates: |_| false,
                });
                await_answers(unanswered).await
            }
            Err(error) => Err(failed_release(error.into())),
        };
    }

    // The error alone doesn't tell: an observer may return one that is about
    // another session, or another connection.
    let session_ended = || {
        connection.upgrade().is_none_or(|inner| {
            let routes = routes::lock(&inner.routes);
            routes.end(Some(session_id), generation).is_some()
        })
    };
    let outcome = match &setup {
        Ok(()) => Ok(()),
        // An ordinary end, with nothing left to detach or close: the page
        // removed the iframe, say, or the tab was closed, or the connection
        // ended.
        Err(SetupFailure {
            error: ObserverError::Call(CallError::Transport(error)),
            ..
        }) if session_ended() => {
            debug!(%session_id, %error, "the target went away during its setup");
            return;
        }
        Err(SetupFailure { observer, error }) => {
            let then = if closes {
                "closing the tab"
            } else {
                "detaching"
            };
            error!(observer, %session_id, %error, "a target's setup failed; {then}");
            Err(error)
        }
    };
    for obs in &observers {
        let told = obs.on_target_setup_ended(session_id, outcome);
        let hook = "on_target_setup_ended";
        notify(obs.as_ref(), hook, session_id, observer_timeout, told).await;
    }
    // After a reconnect, the target has a new session, whose setup may be
    // fine.
    if outcome.is_err()
        && let Some(conn) = connection.upgrade().map(|inner| Connection { inner })
        && conn.connection_generation() == generation
    {
        let send = async |method: &str, params: Value, session: Option<String>| {
            if let Err(error) = conn.call_raw(method, params, session).await {
                debug!(%session_id, %error, "{method} failed after a failed setup");
            }
        };
        if closes {
            let params = json!({ "targetId": ev.target_info.target_id });
            // A page's `window.open` returns only once the new tab is
            // released, not when it is detached or closed, and the page stands
            // still until then. The release is sent right after the close, as
            // long as Chrome still knows the session.
            futures::join!(
                send("Target.closeTarget", params, None),
                send(RELEASE, json!({}), on_session()),
            );
        } else {
            let params = json!({ "sessionId": session_id });
            send("Target.detachFromTarget", params, None).await;
        }
    }
}

/// Best-effort extraction of a textual panic message from a `catch_unwind`
/// payload. The standard library only guarantees a `Box<dyn Any + Send>`; we
/// downcast to `&str` and `String` (the two cases the macros produce) and
/// fall back to a placeholder for everything else.
fn panic_payload(payload: &Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<unknown panic payload>".to_string()
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::connection::{
        spawn_actor_with_observers, spawn_actor_with_observers_and_timeout,
        test_only::{duplex_pair, duplex_pair_with_capacity},
    };
    use crate::observer::{ObserverError, ObserverFailurePolicy, PausedSession, TargetObserver};
    use serde_json::json;
    use std::sync::Mutex;
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn cmd_id_assigned_starting_at_one_and_serialized_correctly() {
        let (ws, _test_tx, mut test_rx) = duplex_pair();
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        let (reply_tx, _reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method: "Page.navigate".into(),
                params: json!({ "url": "https://example.com" }),
                session_id: None,
                reply: reply_tx,
            })
            .await
            .unwrap();

        let sent = test_rx.recv().await.expect("driver sent something");
        let text = match sent {
            Message::Text(t) => t,
            other => panic!("unexpected frame: {other:?}"),
        };
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["id"], 1);
        assert_eq!(v["method"], "Page.navigate");
        assert_eq!(v["params"]["url"], "https://example.com");
        assert!(v.get("sessionId").is_none());

        shutdown.cancel();
        actor_handle.await.unwrap();
    }

    #[tokio::test]
    async fn response_routes_to_correct_oneshot() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method: "Page.navigate".into(),
                params: json!({ "url": "https://x.test" }),
                session_id: None,
                reply: reply_tx,
            })
            .await
            .unwrap();

        let sent = test_rx.recv().await.unwrap();
        let id = serde_json::from_str::<Value>(match &sent {
            Message::Text(t) => t,
            _ => panic!("expected text frame"),
        })
        .unwrap()["id"]
            .as_u64()
            .unwrap();

        // Simulate Chrome reply.
        test_tx
            .send(Ok(Message::text(
                json!({ "id": id, "result": { "frameId": "F1" } }).to_string(),
            )))
            .await
            .unwrap();

        let res = reply_rx.await.unwrap().unwrap();
        assert_eq!(res["frameId"], "F1");

        shutdown.cancel();
        actor_handle.await.unwrap();
    }

    #[tokio::test]
    async fn response_error_propagates_to_caller() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method: "Foo.bar".into(),
                params: json!({}),
                session_id: None,
                reply: reply_tx,
            })
            .await
            .unwrap();

        let sent = test_rx.recv().await.unwrap();
        let id = serde_json::from_str::<Value>(match &sent {
            Message::Text(t) => t,
            _ => panic!("expected text frame"),
        })
        .unwrap()["id"]
            .as_u64()
            .unwrap();
        test_tx
            .send(Ok(Message::text(
                json!({ "id": id, "error": { "code": -32601, "message": "Method not found" } })
                    .to_string(),
            )))
            .await
            .unwrap();

        let res = reply_rx.await.unwrap();
        let err = res.unwrap_err();
        assert_eq!(err.code, -32601);
        assert_eq!(err.message, "Method not found");

        shutdown.cancel();
        actor_handle.await.unwrap();
    }

    #[tokio::test]
    async fn event_fanned_out_to_multiple_subscribers() {
        let (ws, test_tx, _test_rx) = duplex_pair();
        let (_cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let mut sub_a = event_tx.subscribe();
        let mut sub_b = event_tx.subscribe();
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        test_tx
            .send(Ok(Message::text(
                json!({ "method": "Page.frameStoppedLoading", "params": { "frameId": "F1" } })
                    .to_string(),
            )))
            .await
            .unwrap();

        let a = sub_a.recv().await.unwrap();
        let b = sub_b.recv().await.unwrap();
        assert_eq!(a.method, "Page.frameStoppedLoading");
        assert_eq!(b.method, "Page.frameStoppedLoading");

        shutdown.cancel();
        actor_handle.await.unwrap();
    }

    #[tokio::test]
    async fn lagged_subscriber_recovers_with_lagged_error() {
        // Small bus to force the subscriber to lag.
        let (ws, test_tx, _test_rx) = duplex_pair();
        let (_cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(2);
        let mut sub = event_tx.subscribe();
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        // Push 5 events while sub doesn't consume.
        for i in 0..5 {
            test_tx
                .send(Ok(Message::text(
                    json!({ "method": "Test.evt", "params": { "i": i } }).to_string(),
                )))
                .await
                .unwrap();
        }

        // Give the actor a tick to drain.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // First recv should be Lagged.
        let first = sub.recv().await;
        assert!(matches!(
            first,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
        ));

        shutdown.cancel();
        actor_handle.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_drains_pending_with_shutdown_error() {
        let (ws, _test_tx, _test_rx) = duplex_pair();
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method: "Page.navigate".into(),
                params: json!({ "url": "https://x.test" }),
                session_id: None,
                reply: reply_tx,
            })
            .await
            .unwrap();

        // Give actor time to register the pending entry before cancelling.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        shutdown.cancel();

        let res = reply_rx.await.unwrap();
        let err = res.unwrap_err();
        assert_eq!(err.code, crate::connection::SHUTDOWN_DRAIN_CODE);
        assert!(err.message.contains("shut down"));

        actor_handle.await.unwrap();
    }

    /// `Target.detachedFromTarget` fails the pending commands of the detached
    /// session, and only those: another session's and the root session's
    /// stay pending (and drain at the shutdown as usual).
    #[tokio::test]
    async fn target_detached_fails_the_pendings_of_that_session_only() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        let mut replies = Vec::new();
        for session_id in [Some("S1"), Some("S2"), None] {
            let (reply_tx, reply_rx) = oneshot::channel();
            cmd_tx
                .send(OutboundCmd {
                    method: "Page.navigate".into(),
                    params: json!({}),
                    session_id: session_id.map(str::to_string),
                    reply: reply_tx,
                })
                .await
                .unwrap();
            replies.push(reply_rx);
        }
        // Each command on the socket means its pending entry exists.
        for _ in 0..3 {
            test_rx
                .recv()
                .await
                .expect("the command must reach the socket");
        }

        test_tx
            .send(Ok(Message::text(
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "S1", "targetId": "T1" },
                })
                .to_string(),
            )))
            .await
            .unwrap();

        let mut on_s1 = replies.remove(0);
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), &mut on_s1)
            .await
            .expect("S1's command must fail at the detach")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code, crate::connection::SESSION_NOT_FOUND_CODE);
        for other in &mut replies {
            assert!(
                other.try_recv().is_err(),
                "S2's and the root session's commands must stay pending"
            );
        }

        shutdown.cancel();
        for other in replies {
            let err = other.await.unwrap().unwrap_err();
            assert_eq!(err.code, crate::connection::SHUTDOWN_DRAIN_CODE);
        }
        actor_handle.await.unwrap();
    }

    #[tokio::test]
    async fn unexpected_ws_close_frame_drains_pending_with_disconnected_code() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method: "Page.navigate".into(),
                params: json!({ "url": "https://x.test" }),
                session_id: None,
                reply: reply_tx,
            })
            .await
            .unwrap();
        // Drain the outbound so the pending entry is registered.
        let _ = test_rx.recv().await.unwrap();

        // Chrome sends an unsolicited Close frame — the connection dropped, this
        // is NOT a caller-requested shutdown.
        test_tx.send(Ok(Message::Close(None))).await.unwrap();

        let res = reply_rx.await.unwrap();
        let err = res.unwrap_err();
        assert_eq!(
            err.code,
            crate::connection::DISCONNECTED_CODE,
            "an unexpected close must use the disconnected sentinel, not the shutdown one"
        );
        assert_ne!(err.code, crate::connection::SHUTDOWN_DRAIN_CODE);

        shutdown.cancel();
        actor_handle.await.unwrap();
    }

    #[tokio::test]
    async fn ws_stream_end_drains_pending_with_disconnected_code() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(8);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let shutdown = CancellationToken::new();
        let actor_handle = tokio::spawn(run_actor(
            ws,
            cmd_rx,
            event_tx,
            AccountedBus {
                tx: broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY).0,
                generation: 1,
            },
            shutdown.clone(),
            Vec::new(),
            Weak::new(),
        ));

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method: "Page.navigate".into(),
                params: json!({ "url": "https://x.test" }),
                session_id: None,
                reply: reply_tx,
            })
            .await
            .unwrap();
        let _ = test_rx.recv().await.unwrap();

        // Drop the server side so the stream returns `None` (socket vanished).
        drop(test_tx);

        let res = reply_rx.await.unwrap();
        let err = res.unwrap_err();
        assert_eq!(err.code, crate::connection::DISCONNECTED_CODE);

        shutdown.cancel();
        actor_handle.await.unwrap();
    }

    // ---------- Pending-map sweep ----------

    #[test]
    fn sweep_pending_drops_abandoned_callers_and_keeps_live_ones() {
        let mut pending: HashMap<u64, PendingCall> = HashMap::new();

        // A caller still waiting on its reply.
        let (live_tx, _live_rx) = oneshot::channel();
        pending.insert(
            1,
            PendingCall {
                session_id: None,
                reply: live_tx,
            },
        );
        // Two callers that hit their budget and walked away — their reply
        // receivers are gone, but the senders would otherwise sit here until
        // Chrome answered ids it may never answer.
        for id in [2u64, 3] {
            let (abandoned_tx, abandoned_rx) = oneshot::channel();
            drop(abandoned_rx);
            pending.insert(
                id,
                PendingCall {
                    session_id: None,
                    reply: abandoned_tx,
                },
            );
        }

        assert_eq!(sweep_pending(&mut pending), 2);
        assert_eq!(pending.len(), 1);
        assert!(
            pending.contains_key(&1),
            "a caller still waiting must never be swept"
        );
    }

    /// The sweep has two halves and this test pins both.
    ///
    /// It must **run**: abandoned callers that cross the dispatch boundary get
    /// reaped, observed through `ConnectionInner::swept_total` because
    /// `pending` is a local inside [`run_actor`] and nothing else about the
    /// sweep reaches the outside world. Without that assertion the entire leak
    /// fix could be deleted from the actor loop with the suite still green —
    /// which was the case until this test grew the counter check.
    ///
    /// And it must **reap only the abandoned**: a call still waiting has to
    /// survive crossing the boundary and still get routed when Chrome finally
    /// answers.
    ///
    /// Driven through the real `spawn_actor_with_observers` rather than a bare
    /// [`run_actor`] with a `Weak::new()`, so the actor has a live
    /// `ConnectionInner` to publish into; commands go in through the
    /// connection's own `cmd_tx` so abandoned replies can be staged directly.
    #[tokio::test]
    async fn the_sweep_reaps_abandoned_pendings_and_spares_live_ones() {
        const ABANDONED: u64 = PENDING_SWEEP_DISPATCH_INTERVAL * 2;

        // +8 for the live command and headroom: the driver's sink is
        // `try_send`-based and nothing drains it here, so every dispatched
        // frame has to fit or the write kills the actor.
        let (ws, test_tx, _test_rx) = duplex_pair_with_capacity(ABANDONED as usize + 8);
        let conn = spawn_actor_with_observers(ws, Vec::new());
        let cmd_tx = conn
            .inner
            .cmd_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        // The one caller that stays alive. First command dispatched, so id 1.
        let (live_reply_tx, live_reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method: "Page.navigate".into(),
                params: json!({ "url": "https://x.test" }),
                session_id: None,
                reply: live_reply_tx,
            })
            .await
            .unwrap();

        // Enough abandoned callers to cross the sweep interval twice over.
        // Dropping the receiver first is what a `call_raw` that hit its budget
        // leaves behind.
        for _ in 0..ABANDONED {
            let (abandoned_tx, abandoned_rx) = oneshot::channel();
            drop(abandoned_rx);
            cmd_tx
                .send(OutboundCmd {
                    method: "Abandoned.call".into(),
                    params: json!({}),
                    session_id: None,
                    reply: abandoned_tx,
                })
                .await
                .unwrap();
        }

        // The actor's select is `biased` with `cmd_rx` ahead of the socket
        // read, so every one of those commands (and therefore both sweeps) is
        // processed before this reply is routed. Awaiting the reply below is
        // therefore also the barrier that makes `swept_total` readable without
        // sleeping.
        test_tx
            .send(Ok(Message::text(
                json!({ "id": 1, "result": { "frameId": "F1" } }).to_string(),
            )))
            .await
            .unwrap();

        let res = tokio::time::timeout(Duration::from_secs(5), live_reply_rx)
            .await
            .expect("a live pending must still be routable after a sweep")
            .unwrap()
            .unwrap();
        assert_eq!(res["frameId"], "F1");

        // Both sweeps have run by now. The first reaps the abandoned entries
        // dispatched before it, the second the rest, so the total lands just
        // under `ABANDONED` — assert the conservative lower bound rather than
        // an exact figure that would pin the boundary arithmetic.
        let swept = conn
            .inner
            .swept_total
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            swept >= PENDING_SWEEP_DISPATCH_INTERVAL,
            "the actor must actually sweep abandoned pendings; swept {swept} of {ABANDONED} \
             abandoned callers across {} dispatches",
            ABANDONED + 1
        );

        conn.shutdown();
    }

    // ---------- Observer-dispatch tests (Task 11) ----------

    /// Observer behavior matrix used by the dispatch tests.
    enum ObserverBehavior {
        Ok,
        Err,
        Panic,
        Sleep(Duration),
    }

    /// Test observer that records the session id of every `on_target_attached`
    /// invocation (under its `name`) and then executes the configured behavior.
    struct RecordingObserver {
        name: &'static str,
        calls: Arc<Mutex<Vec<(&'static str, String)>>>,
        behavior: ObserverBehavior,
        policy: ObserverFailurePolicy,
    }

    #[async_trait::async_trait]
    impl TargetObserver for RecordingObserver {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn on_target_attached(
            &self,
            session: PausedSession<'_>,
        ) -> Result<(), ObserverError> {
            self.calls
                .lock()
                .unwrap()
                .push((self.name, session.session_id.to_string()));
            match &self.behavior {
                ObserverBehavior::Ok => Ok(()),
                ObserverBehavior::Err => Err(ObserverError::Other("boom".into())),
                ObserverBehavior::Panic => panic!("observer panic"),
                ObserverBehavior::Sleep(d) => {
                    tokio::time::sleep(*d).await;
                    Ok(())
                }
            }
        }

        fn failure_policy(&self) -> ObserverFailurePolicy {
            self.policy
        }
    }

    /// Read the next text frame from the driver-side and parse it as JSON.
    async fn next_frame(rx: &mut mpsc::Receiver<Message>) -> Value {
        let msg = rx.recv().await.expect("driver closed");
        let text = match msg {
            Message::Text(t) => t,
            other => panic!("expected text frame, got {other:?}"),
        };
        serde_json::from_str(&text).expect("invalid frame json")
    }

    /// Emit a `Target.attachedToTarget` event with the given session id.
    async fn emit_attached(
        test_tx: &mpsc::Sender<Result<Message, tokio_tungstenite::tungstenite::Error>>,
        session_id: &str,
    ) {
        let frame = json!({
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": session_id,
                "targetInfo": {
                    "targetId": "T1",
                    "type": "page",
                    "url": "about:blank",
                    "attached": true,
                },
                "waitingForDebugger": true,
            },
        });
        test_tx
            .send(Ok(Message::text(frame.to_string())))
            .await
            .unwrap();
    }

    /// One refusal ends the wait for the answers, however many others are
    /// missing.
    #[tokio::test]
    async fn a_refusal_ends_the_wait_for_many_answers() {
        let mut waiting_for = Vec::new();
        let mut unanswered = Vec::new();
        for i in 0..100 {
            let (answer, reply) = oneshot::channel();
            waiting_for.push(answer);
            unanswered.push(Unanswered {
                observer: "test",
                method: format!("Command.{i}"),
                reply,
                tolerates: |_| false,
            });
        }
        let refusal = CdpRpcError {
            code: -32602,
            message: "not like this".into(),
            data: None,
        };
        waiting_for.pop().unwrap().send(Err(refusal)).unwrap();
        let answers = tokio::time::timeout(Duration::from_secs(1), await_answers(unanswered));
        let failure = answers.await.expect("waited for the others").unwrap_err();
        assert!(
            failure.error.to_string().contains("Command.99"),
            "{}",
            failure.error
        );
    }

    #[tokio::test]
    async fn observer_fires_with_correct_session_id() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let obs: Arc<dyn TargetObserver> = Arc::new(RecordingObserver {
            name: "rec",
            calls: calls.clone(),
            behavior: ObserverBehavior::Ok,
            policy: ObserverFailurePolicy::Required,
        });
        let conn = spawn_actor_with_observers(ws, vec![obs]);

        emit_attached(&test_tx, "S-42").await;

        // The handler should release the debugger after the observer succeeds.
        let frame = next_frame(&mut test_rx).await;
        assert_eq!(frame["method"], "Runtime.runIfWaitingForDebugger");
        assert_eq!(frame["sessionId"], "S-42");

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded, vec![("rec", "S-42".to_string())]);

        conn.shutdown();
    }

    #[tokio::test]
    async fn observer_err_triggers_detach_from_target() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let obs: Arc<dyn TargetObserver> = Arc::new(RecordingObserver {
            name: "bad",
            calls: calls.clone(),
            behavior: ObserverBehavior::Err,
            policy: ObserverFailurePolicy::Required,
        });
        let conn = spawn_actor_with_observers(ws, vec![obs]);

        emit_attached(&test_tx, "S-err").await;

        let frame = next_frame(&mut test_rx).await;
        assert_eq!(frame["method"], "Target.detachFromTarget");
        assert_eq!(frame["params"]["sessionId"], "S-err");
        // Detach is sent without a session-scoped envelope (browser-level call).
        assert!(frame.get("sessionId").is_none());

        conn.shutdown();
    }

    #[tokio::test]
    async fn observer_panic_triggers_detach_and_actor_keeps_running() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let obs: Arc<dyn TargetObserver> = Arc::new(RecordingObserver {
            name: "kaboom",
            calls: calls.clone(),
            behavior: ObserverBehavior::Panic,
            policy: ObserverFailurePolicy::Required,
        });
        let conn = spawn_actor_with_observers(ws, vec![obs]);

        emit_attached(&test_tx, "S-panic").await;

        // Observer panic -> detach is sent.
        let detach = next_frame(&mut test_rx).await;
        assert_eq!(detach["method"], "Target.detachFromTarget");
        assert_eq!(detach["params"]["sessionId"], "S-panic");

        // Now prove the actor is still alive by routing a regular call.
        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({ "url": "https://x.test" }), None)
                    .await
            }
        });

        let nav = next_frame(&mut test_rx).await;
        assert_eq!(nav["method"], "Page.navigate");
        let id = nav["id"].as_u64().unwrap();
        test_tx
            .send(Ok(Message::text(
                json!({ "id": id, "result": { "frameId": "F1" } }).to_string(),
            )))
            .await
            .unwrap();

        let res = call.await.unwrap().unwrap();
        assert_eq!(res["frameId"], "F1");

        conn.shutdown();
    }

    /// Default (`Required`) policy: a timeout must fail closed, exactly like
    /// an `Err` or a panic — detach, and never hand the target out via
    /// `Runtime.runIfWaitingForDebugger`. This replaces the old fail-open
    /// `observer_timeout_releases_debugger_anyway` test — that behavior is
    /// now `BestEffort`-only, covered by
    /// `best_effort_observer_timeout_releases_debugger_anyway` below.
    #[tokio::test]
    async fn required_observer_timeout_detaches_target() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let obs: Arc<dyn TargetObserver> = Arc::new(RecordingObserver {
            name: "slow-required",
            calls: calls.clone(),
            behavior: ObserverBehavior::Sleep(Duration::from_secs(10)),
            policy: ObserverFailurePolicy::Required,
        });
        let conn =
            spawn_actor_with_observers_and_timeout(ws, vec![obs], Duration::from_millis(100));

        emit_attached(&test_tx, "S-slow-required").await;

        // Within ~200ms the timeout must fire and, for a Required observer,
        // detach the target instead of releasing it.
        let frame = tokio::time::timeout(Duration::from_millis(500), next_frame(&mut test_rx))
            .await
            .expect("timeout waiting for Target.detachFromTarget");
        assert_eq!(frame["method"], "Target.detachFromTarget");
        assert_eq!(frame["params"]["sessionId"], "S-slow-required");
        assert!(frame.get("sessionId").is_none());

        // The target must never be handed out: no runIfWaitingForDebugger
        // frame should follow the detach.
        let no_release =
            tokio::time::timeout(Duration::from_millis(300), next_frame(&mut test_rx)).await;
        assert!(
            no_release.is_err(),
            "Required observer timeout must not release the debugger after detaching"
        );

        conn.shutdown();
    }

    /// `BestEffort` policy: keeps today's original fail-open timeout
    /// behavior — log and release the debugger anyway so Chrome doesn't
    /// stay paused indefinitely on a non-critical observer.
    #[tokio::test]
    async fn best_effort_observer_timeout_releases_debugger_anyway() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let obs: Arc<dyn TargetObserver> = Arc::new(RecordingObserver {
            name: "slow-best-effort",
            calls: calls.clone(),
            behavior: ObserverBehavior::Sleep(Duration::from_secs(10)),
            policy: ObserverFailurePolicy::BestEffort,
        });
        let conn =
            spawn_actor_with_observers_and_timeout(ws, vec![obs], Duration::from_millis(100));

        emit_attached(&test_tx, "S-slow-best-effort").await;

        // Within ~200ms the timeout must fire and the debugger must be released
        // anyway so Chrome doesn't stay paused indefinitely.
        let frame = tokio::time::timeout(Duration::from_millis(500), next_frame(&mut test_rx))
            .await
            .expect("timeout waiting for runIfWaitingForDebugger");
        assert_eq!(frame["method"], "Runtime.runIfWaitingForDebugger");
        assert_eq!(frame["sessionId"], "S-slow-best-effort");

        conn.shutdown();
    }

    /// A `BestEffort` observer that times out must not abandon the rest of
    /// the chain: the observer(s) registered after it must still run. This
    /// is what keeps a registrar-last chain (zendriver's `TabRegistrar`)
    /// from being skipped when an earlier, non-critical observer hangs —
    /// see the `handle_target_attached` doc comment above.
    #[tokio::test]
    async fn best_effort_observer_timeout_does_not_abandon_later_observers() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let slow: Arc<dyn TargetObserver> = Arc::new(RecordingObserver {
            name: "slow-best-effort",
            calls: calls.clone(),
            behavior: ObserverBehavior::Sleep(Duration::from_secs(10)),
            policy: ObserverFailurePolicy::BestEffort,
        });
        let after: Arc<dyn TargetObserver> = Arc::new(RecordingObserver {
            name: "after",
            calls: calls.clone(),
            behavior: ObserverBehavior::Ok,
            policy: ObserverFailurePolicy::Required,
        });
        let conn = spawn_actor_with_observers_and_timeout(
            ws,
            vec![slow, after],
            Duration::from_millis(100),
        );

        emit_attached(&test_tx, "S-chain-continues").await;

        // The chain must still reach the end and release the debugger, which
        // only happens once every observer (including the one after the
        // timed-out `BestEffort` observer) has run.
        let frame = tokio::time::timeout(Duration::from_millis(500), next_frame(&mut test_rx))
            .await
            .expect("timeout waiting for runIfWaitingForDebugger");
        assert_eq!(frame["method"], "Runtime.runIfWaitingForDebugger");
        assert_eq!(frame["sessionId"], "S-chain-continues");

        // Prove the second observer actually ran (not just that a release
        // frame appeared for some other reason).
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                ("slow-best-effort", "S-chain-continues".to_string()),
                ("after", "S-chain-continues".to_string()),
            ]
        );

        conn.shutdown();
    }

    #[tokio::test]
    async fn multiple_observers_fire_in_registration_order() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let make = |name: &'static str| -> Arc<dyn TargetObserver> {
            Arc::new(RecordingObserver {
                name,
                calls: calls.clone(),
                behavior: ObserverBehavior::Ok,
                policy: ObserverFailurePolicy::Required,
            })
        };
        let conn =
            spawn_actor_with_observers(ws, vec![make("first"), make("second"), make("third")]);

        emit_attached(&test_tx, "S-multi").await;

        // Wait for the debugger-release to land so we know all observers
        // completed before we read `calls`.
        let frame = next_frame(&mut test_rx).await;
        assert_eq!(frame["method"], "Runtime.runIfWaitingForDebugger");

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                ("first", "S-multi".to_string()),
                ("second", "S-multi".to_string()),
                ("third", "S-multi".to_string()),
            ]
        );

        conn.shutdown();
    }

    /// A death declared with `expect_disconnect` is expected only of the
    /// socket that was current at the declaration, not of the socket that a
    /// later reconnect brings.
    #[tokio::test]
    async fn a_declared_death_is_expected_only_of_the_socket_it_was_about() {
        let (ws, _inbound, _outbound) = duplex_pair();
        let conn = crate::connection::spawn_actor(ws);
        let weak_inner = Arc::downgrade(&conn.inner);
        let not_shut_down = CancellationToken::new();
        assert!(!socket_death_expected(&not_shut_down, &weak_inner, 1));

        conn.expect_disconnect();
        assert!(socket_death_expected(&not_shut_down, &weak_inner, 1));

        let (ws, _inbound, _outbound) = duplex_pair();
        conn.reconnect(ws);
        assert_eq!(conn.connection_generation(), 2);
        assert!(!socket_death_expected(&not_shut_down, &weak_inner, 2));

        conn.shutdown();
    }
}
