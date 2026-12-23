//! `Connection` — the public handle to the transport actor.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{Stream, StreamExt};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_util::sync::CancellationToken;

use crate::actor::{
    AccountedBus, CMD_CHANNEL_CAPACITY, EVENT_BUS_CAPACITY, OutboundCmd, run_actor,
};
use crate::dialogs::{self, Needs};
use crate::error::{CallError, TransportError};
use crate::frame::{AccountedRawEvent, CdpRpcError, RawEvent};
use crate::observer::TargetObserver;
use crate::routes::{self, Routes};

/// Default ceiling on a single observer's `on_target_attached` future, applied
/// before the actor releases the debugger via
/// `Runtime.runIfWaitingForDebugger`. A slow observer doesn't hold up the
/// target indefinitely: once it runs out of time, the target's setup fails
/// (see [`TargetObserver`]), or, for an
/// [`ObserverFailurePolicy::BestEffort`] observer, the actor moves on to the
/// next one.
///
/// [`ObserverFailurePolicy::BestEffort`]: crate::ObserverFailurePolicy::BestEffort
pub const DEFAULT_OBSERVER_TIMEOUT: Duration = Duration::from_secs(5);

/// Default per-call budget for [`Connection::call_raw`] — the ceiling on one
/// whole CDP call, queueing included.
///
/// # Why this exists
///
/// Without it, `call_raw` awaited its reply oneshot bare, and the **only**
/// thing that could resolve a pending call early was the websocket dying. A
/// Chrome that accepted a command and never answered hung the caller forever
/// — no error, no retry, nothing in the log naming the stuck method. That is
/// not a hypothetical: it is what stalled `goto` on the windows-latest CI
/// runner for 83 minutes, and it is the same disease as the unbounded launch
/// handshake fixed in b5705aa9 — that fix just happened to bound only the
/// handshake.
///
/// # Why 180s
///
/// This is a **backstop against a wedged browser**, not a latency policy.
/// It has to be longer than two things:
///
/// - **Legitimately slow work.** A single CDP
///   round-trip against a local socket is sub-millisecond warm. The slow
///   cases are `Page.navigate` to a tarpit origin and a heavy
///   `Runtime.evaluate` with `awaitPromise`; both are far under 3 minutes in
///   practice, and Chrome's own network stack surfaces `net::ERR_*` for a
///   dead origin well inside that — so a legitimately slow navigation still
///   gets Chrome's real error rather than ours. A tighter blanket default
///   would convert working code into flaky failures, which is strictly worse
///   than the hang: a false timeout is a silent behavior change in every
///   consumer, while the hang at least only bites a wedged browser. The budget
///   also covers time spent waiting for room in the actor's command channel,
///   which does not change that: that queue is `CMD_CHANNEL_CAPACITY` deep
///   and drains at socket speed, so any queue-wait long enough to matter
///   against 3 minutes means the actor is already wedged on the call ahead.
/// - **The tighter, more specific guards.** `HANDSHAKE_TIMEOUT`
///   (30s) in the `zendriver` crate wraps the launch handshake's CDP calls,
///   and `BROWSER_CLOSE_TIMEOUT` (3s) wraps the quit. Both are far tighter,
///   so both still fire first and report their own typed errors; this default
///   only catches calls nobody else bounded. Locked by
///   `default_call_timeout_does_not_preempt_the_launch_handshake_guard`.
///
/// Callers needing something else use
/// [`Connection::call_raw_with_timeout`] (per-call) or
/// [`Connection::set_call_timeout`] (per-connection).
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(180);

/// Chrome's own JSON-RPC codes in the implementation-defined range (-32000
/// to -32099) are `-32000` (`SERVER_ERROR`) and `-32001`
/// (`SESSION_NOT_FOUND`), from crdtp's `DispatchCode`. The codes that the
/// actor stamps onto the pendings it answers itself are chosen apart from
/// those, so a code-only check tells each of them from anything Chrome sends.
///
/// Stamped onto drained pendings when the transport actor shuts down. Mapped
/// back to [`TransportError::Shutdown`] by [`Connection::call_raw`].
pub(crate) const SHUTDOWN_DRAIN_CODE: i32 = -32011;

/// Stamped onto drained pendings when the WebSocket dies *unexpectedly* — a
/// Chrome-sent Close frame, a read error, or the stream ending — as opposed
/// to a caller-requested [`Connection::shutdown`]. Mapped back to
/// [`TransportError::Disconnected`] by [`Connection::call_raw`], which the
/// `zendriver` crate in turn surfaces as `ZendriverError::Disconnected`.
/// Distinct from [`SHUTDOWN_DRAIN_CODE`] so a long-running caller can tell
/// "Chrome died / socket dropped" apart from "I closed it."
pub(crate) const DISCONNECTED_CODE: i32 = -32012;

/// Chrome's code for a command that names a session Chrome doesn't have
/// (crdtp `DispatchCode::SESSION_NOT_FOUND`, "Session with given id not
/// found."): what a command sent after its session's detach gets. The actor
/// stamps the same code onto a detached session's pending commands, which
/// Chrome drops when the session's target closes (`DevToolsSession::Dispose`
/// answers nothing). Both are mapped to [`TransportError::SessionDetached`]
/// by [`Connection::call_raw`].
pub(crate) const SESSION_NOT_FOUND_CODE: i32 = -32001;

/// Ceiling on a single [`Connection::redial`] — the TCP connect plus the
/// WebSocket upgrade handshake.
///
/// Reconnect was the last lifecycle path with no deadline. That is exactly the
/// shape the `zendriver` crate's `HANDSHAKE_TIMEOUT` was introduced to kill:
/// an unbounded post-endpoint phase that "hung `launch()` forever" when
/// Chrome's CDP responder accepted the socket and then went quiet. A reconnect
/// dials the same kind of endpoint under worse conditions — the browser has
/// already misbehaved once — so it gets the same 30s ceiling, deliberately
/// matched rather than independently chosen.
const REDIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Cheap-to-clone handle to the connection actor. All `Tab`s and `Element`s
/// hold one of these (via `Arc<...>`); the actor itself runs in a separate
/// tokio task.
#[derive(Clone, Debug)]
pub struct Connection {
    pub(crate) inner: Arc<ConnectionInner>,
}

pub(crate) struct ConnectionInner {
    /// Command channel into the *current* actor. Wrapped in a `Mutex` so
    /// [`Connection::reconnect`] can atomically swap it for the channel of a
    /// freshly-spawned actor without invalidating the `Arc<ConnectionInner>`
    /// every `Tab`/`SessionHandle` holds. Held only long enough to clone the
    /// sender; the `.send().await` happens after the guard is dropped.
    pub(crate) cmd_tx: Mutex<mpsc::Sender<OutboundCmd>>,
    /// Broadcast event bus. **Never** swapped on reconnect — existing
    /// subscribers stay attached across a reconnect because the same `Sender`
    /// keeps feeding them; the new actor is spawned with a clone of this very
    /// sender.
    pub(crate) event_tx: broadcast::Sender<RawEvent>,
    /// Second, opt-in broadcast bus behind [`Connection::subscribe_raw_accounted`].
    /// Like `event_tx`, **never** swapped on reconnect — the same `Sender`
    /// keeps feeding existing accounted subscribers across a reconnect, with
    /// [`AccountedRawEvent::Reconnected`] marking the transition.
    pub(crate) accounted_tx: broadcast::Sender<AccountedRawEvent>,
    /// Current connection generation, read by [`Connection::connection_generation`].
    /// Starts at 1; bumped by [`Connection::reconnect`] under
    /// [`generation_end`](Self::generation_end)'s lock, which is how an
    /// actor, ending its generation under that lock, tells that it was
    /// replaced. `Relaxed` suffices: the reads whose ordering matters hold
    /// that lock; the others are advisory.
    pub(crate) generation: AtomicU64,
    /// How the current generation ended, or `None` while its actor runs.
    ///
    /// The lock is held across each change of the connection's lifecycle,
    /// so that each is seen whole: an actor ending its generation (it
    /// records and announces the end), [`Connection::reconnect`] starting a
    /// new generation, [`Connection::shutdown`], and
    /// [`Connection::subscribe_raw_accounted`] starting a subscription (which
    /// replays a past end). It also tells a call that finds the actor gone
    /// why it is gone; see [`actor_gone_error`].
    pub(crate) generation_end: Mutex<Option<GenerationEnd>>,
    /// The subscribers of each session's events
    /// ([`SessionHandle::events`](crate::session::SessionHandle::events)),
    /// and the sessions Chrome has detached. Shared with the actor, which
    /// takes it when it starts (holding the `ConnectionInner` itself would
    /// keep the actor alive forever).
    pub(crate) routes: Arc<Mutex<Routes>>,
    /// Cancellation token of the *current* actor. Swapped on reconnect: the
    /// old actor is cancelled (its already-dead `pending` drains) and the new
    /// actor gets a fresh token. Each spawned actor owns its own clone, so
    /// swapping here only ever cancels the latest actor.
    pub(crate) shutdown: Mutex<CancellationToken>,
    pub(crate) observer_timeout: Duration,
    /// Default per-call budget, in milliseconds — covering the enqueue as well
    /// as the reply. See [`DEFAULT_CALL_TIMEOUT`].
    ///
    /// Atomic rather than plain so it can be retuned on a live `Connection`
    /// (which is shared behind an `Arc` by every `Tab`/`SessionHandle`)
    /// without another `spawn_actor_*` constructor overload or a re-spawn.
    /// `Relaxed` is right: this is an advisory backstop read once per call,
    /// with no ordering relationship to anything else.
    pub(crate) call_timeout_ms: AtomicU64,
    /// The [`generation`](Self::generation) of the actor whose socket's
    /// death is expected, so that the actor logs the death at debug instead
    /// of error; `0` (no generation) when none is. Set by
    /// [`Connection::expect_disconnect`]. Keyed by generation so that a
    /// declaration about one socket never applies to the socket of a later
    /// [`Connection::reconnect`]. `Relaxed` suffices: it decides only a log
    /// level.
    pub(crate) disconnect_expected_generation: AtomicU64,
    /// Total pending-reply entries reaped across every sweep this connection
    /// has run, summed over all actor generations. Monotonic; never reset by
    /// [`Connection::reconnect`].
    ///
    /// Exists because the sweep is otherwise unobservable — `pending` is a
    /// local inside [`crate::actor::run_actor`], so without this counter the
    /// whole leak fix could be deleted and no test would notice. A steadily
    /// climbing value in production means callers are abandoning calls (hitting
    /// their budget, or cancelled mid-flight) faster than Chrome answers them.
    /// `Relaxed` suffices: an advisory count with no ordering relationship to
    /// anything else, same rationale as `call_timeout_ms`.
    pub(crate) swept_total: AtomicU64,
    /// Observer chain, retained so [`Connection::reconnect`] can re-spawn the
    /// actor with the same observers (so stealth re-injection etc. re-fire on
    /// the new targets). Stored as the `Vec` directly — an empty `Vec` means no
    /// observers — so reconnect needs no extra plumbing from the caller.
    pub(crate) observers: Vec<Arc<dyn TargetObserver>>,
}

// Hand-rolled `Debug` because `Vec<Arc<dyn TargetObserver>>` doesn't derive
// (trait objects are intentionally not `Debug`-bounded). Renders the observers
// field as `<N observers>` so the rest of the struct stays inspectable.
impl std::fmt::Debug for ConnectionInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionInner")
            .field("cmd_tx", &self.cmd_tx)
            .field("event_tx", &self.event_tx)
            .field("accounted_tx", &self.accounted_tx)
            .field("generation", &self.generation)
            .field("generation_end", &self.generation_end)
            .field("routes", &self.routes)
            .field("shutdown", &self.shutdown)
            .field("observer_timeout", &self.observer_timeout)
            .field("call_timeout_ms", &self.call_timeout_ms)
            .field(
                "disconnect_expected_generation",
                &self.disconnect_expected_generation,
            )
            .field("swept_total", &self.swept_total)
            .field(
                "observers",
                &format_args!("<{} observers>", self.observers.len()),
            )
            .finish()
    }
}

/// How a generation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GenerationEnd {
    /// Its WebSocket died.
    SocketDied,
    /// It was shut down before its actor saw its WebSocket die.
    ShutDown,
}

impl From<GenerationEnd> for crate::routes::SessionEnd {
    fn from(end: GenerationEnd) -> Self {
        match end {
            GenerationEnd::SocketDied => Self::Disconnected,
            GenerationEnd::ShutDown => Self::Shutdown,
        }
    }
}

impl GenerationEnd {
    /// The announcement, on the accounted bus, that generation `generation`
    /// ended this way.
    pub(crate) fn announcement(self, generation: u64) -> AccountedRawEvent {
        match self {
            Self::SocketDied => AccountedRawEvent::Disconnected { generation },
            Self::ShutDown => AccountedRawEvent::Shutdown { generation },
        }
    }
}

/// Run `call`, the whole of a call of the command `method`, for at most
/// `budget`.
///
/// The budget has to cover the queueing of the command as well as the wait
/// for the reply. Splitting them (the queueing awaited bare, the timeout
/// starting only afterwards) let a call blow far past its own budget while
/// waiting for room in the command channel.
async fn within(
    budget: Option<Duration>,
    method: &str,
    call: impl Future<Output = Result<Value, CallError>>,
) -> Result<Value, CallError> {
    let Some(budget) = budget else {
        return call.await;
    };
    // A `match` rather than `unwrap_or_else`: a closure returning
    // `Err(CallError)` trips `clippy::result_large_err`, and boxing
    // the error to satisfy it would change a public type.
    match tokio::time::timeout(budget, call).await {
        Ok(outcome) => outcome,
        Err(_elapsed) => Err(CallError::Timeout {
            method: method.to_owned(),
            budget,
        }),
    }
}

/// The outcome of a command that the actor answered with `reply`: the actor's
/// own sentinel codes (which Chrome never sends) and Chrome's
/// session-not-found code are transport errors, and every other error is a
/// [`CallError::Rpc`].
pub(crate) fn decode_reply(reply: Result<Value, CdpRpcError>) -> Result<Value, CallError> {
    reply.map_err(|error| match error.code {
        SHUTDOWN_DRAIN_CODE => CallError::Transport(TransportError::Shutdown),
        DISCONNECTED_CODE => CallError::Transport(TransportError::Disconnected),
        SESSION_NOT_FOUND_CODE => CallError::Transport(TransportError::SessionDetached),
        _ => CallError::Rpc(error.code, error.message, error.data),
    })
}

/// Which [`TransportError`] to report when the actor is no longer there — to
/// take a command, or to answer one it already took.
///
/// A closed command channel only says *that* the actor is gone, never why, and
/// defaulting that to `Shutdown` mislabels a dead browser as a deliberate
/// close. Consulting the end the actor recorded on its way out
/// ([`ConnectionInner::generation_end`]) keeps `Disconnected` reachable for
/// the whole time the connection is dead, not just for the calls that
/// happened to be in flight at the instant it died. The actor records the end
/// before it drops its command channel, so a caller that found the channel
/// closed finds the end recorded.
fn actor_gone_error(inner: &ConnectionInner) -> TransportError {
    let end = *inner
        .generation_end
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if end == Some(GenerationEnd::SocketDied) {
        TransportError::Disconnected
    } else {
        TransportError::Shutdown
    }
}

impl Connection {
    /// Send a CDP command and await its response.
    ///
    /// `method` is the dotted CDP method name (e.g. `"Page.navigate"`).
    /// `params` is the JSON value for the command's parameters.
    /// `session_id` routes the command to a particular target's session.
    ///
    /// Bounded by this connection's [`call_timeout`](Connection::call_timeout)
    /// ([`DEFAULT_CALL_TIMEOUT`] unless changed), which covers the **whole**
    /// call — queueing the command onto the actor as well as waiting for
    /// Chrome's reply — so neither a wedged Chrome nor a saturated command
    /// channel can hang the caller forever. Use
    /// [`Connection::call_raw_with_timeout`] to override the budget for one
    /// call.
    ///
    /// Returns [`CallError::Rpc`] when Chrome answered with a JSON-RPC error
    /// (preserving `code`, `message`, and `data`), [`CallError::Transport`]
    /// when the connection is gone or the command's session is
    /// ([`TransportError::SessionDetached`]), and [`CallError::Timeout`] when
    /// the call ran out its budget — whether or not Chrome ever saw it.
    ///
    /// While a JavaScript dialog is open in the session, Chrome doesn't
    /// answer a command that needs the page. Such a command fails with
    /// [`CallError::DialogOpen`], also when the dialog opens while it is
    /// under way — or, if somebody has claimed the dialog
    /// ([`SessionHandle::claim_next_dialog`](crate::session::SessionHandle::claim_next_dialog)),
    /// waits for their answer. But a mouse, key or touch event during which a
    /// dialog opens succeeds at once: Chrome has delivered it, and most
    /// likely it is what made the page open the dialog. So does the release
    /// of a button, key or finger while a dialog is open: it is sent, though
    /// Chrome gives the page only that of a finger, once the dialog is closed.
    /// A navigation goes on, because Chrome closes the dialog, unless it is a
    /// `beforeunload`.
    pub async fn call_raw(
        &self,
        method: impl Into<String>,
        params: Value,
        session_id: Option<String>,
    ) -> Result<Value, CallError> {
        self.call_raw_with_timeout(method, params, session_id, Some(self.call_timeout()))
            .await
    }

    /// This connection's default per-call budget. Covers the whole call —
    /// queueing the command onto the actor as well as waiting for Chrome's
    /// reply. See [`Connection::call_raw_with_timeout`].
    pub fn call_timeout(&self) -> Duration {
        Duration::from_millis(self.inner.call_timeout_ms.load(Ordering::Relaxed))
    }

    /// Retune the default per-call budget for **every** future call on this
    /// connection (and on every `Tab`/`SessionHandle` sharing it).
    ///
    /// The budget covers the whole call, not just the reply: a command still
    /// waiting for room in the actor's command channel is spending this
    /// budget. Lowering it aggressively for a latency-sensitive workload can
    /// therefore fail a call that Chrome never even saw.
    ///
    /// Prefer [`Connection::call_raw_with_timeout`] when only one call is
    /// unusual; reach for this when a whole workload is (a deliberately
    /// throttled proxy, say). Raising it is safe; lowering it below a real
    /// operation's latency turns success into [`CallError::Timeout`].
    pub fn set_call_timeout(&self, budget: Duration) {
        // Saturate rather than wrap: a `Duration` larger than u64 ms is
        // ~584M years and unambiguously means "effectively never".
        let ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        self.inner.call_timeout_ms.store(ms, Ordering::Relaxed);
    }

    /// [`Connection::call_raw`] with an explicit per-call budget.
    ///
    /// `budget` of `Some(d)` bounds the wait at `d`; `None` opts out entirely
    /// and restores the old unbounded behavior for a call the caller knows is
    /// genuinely long-lived. `None` is a loaded gun — an unbounded call
    /// resolves only if the socket dies — so it exists for deliberate,
    /// documented use, not convenience.
    ///
    /// The budget covers the **whole** call — queueing the command onto the
    /// actor *and* waiting for Chrome's reply. Queueing is not free: the
    /// actor's command channel is `CMD_CHANNEL_CAPACITY` deep and applies
    /// backpressure once a burst fills it, so a budget that started only at
    /// the reply would not bound what the caller actually experiences.
    /// A [`CallError::Timeout`] therefore does not imply Chrome saw the
    /// command. Queueing fails outright
    /// only when the actor is gone, which surfaces as
    /// [`TransportError::Disconnected`] (the socket died) or
    /// [`TransportError::Shutdown`] (a caller-requested
    /// [`shutdown`](Connection::shutdown)).
    pub async fn call_raw_with_timeout(
        &self,
        method: impl Into<String>,
        params: Value,
        session_id: Option<String>,
        budget: Option<Duration>,
    ) -> Result<Value, CallError> {
        let method = method.into();
        let dialogs = routes::lock(&self.inner.routes).dialogs.subscribe();
        let needs = Needs::of(&method, &params);
        let exchange = self.exchange(method.clone(), params, session_id.clone());
        let call = dialogs::guard(dialogs, &session_id, needs, exchange);
        within(budget, &method, call).await
    }

    /// [`Connection::call_raw`], but wait for the answer to an open dialog,
    /// even if nobody has claimed it.
    pub(crate) async fn call_through_dialogs(
        &self,
        method: String,
        params: Value,
        session_id: Option<String>,
    ) -> Result<Value, CallError> {
        let exchange = self.exchange(method.clone(), params, session_id);
        within(Some(self.call_timeout()), &method, exchange).await
    }

    /// Send the command `method` with `params` on the session `session_id`,
    /// and wait for Chrome's reply, however long it takes.
    async fn exchange(
        &self,
        method: String,
        params: Value,
        session_id: Option<String>,
    ) -> Result<Value, CallError> {
        // Only a reply or a dying websocket ends this wait, so a wedged
        // Chrome would block the caller forever: see `within`.
        match self.enqueue(method, params, session_id).await?.await {
            Ok(reply) => decode_reply(reply),
            // The command was accepted but the actor dropped our reply
            // sender without answering — it died between the two. Same
            // question as a failed enqueue, so same answer.
            Err(_) => Err(CallError::Transport(actor_gone_error(&self.inner))),
        }
    }

    /// Queue the command `method` with `params` on the session `session_id`
    /// (`None`: the browser's own). Returns once it is queued, with the
    /// receiver of Chrome's reply (see [`decode_reply`]), which closes without
    /// one if the actor dies. Commands queued one after another are sent in
    /// that order, unless a reconnect comes between them.
    pub(crate) async fn enqueue(
        &self,
        method: String,
        params: Value,
        session_id: Option<String>,
    ) -> Result<oneshot::Receiver<Result<Value, CdpRpcError>>, CallError> {
        // Clone the current sender out from under the lock, then release the
        // guard before the `.await` — `std::sync::Mutex` must not be held
        // across an await point, and a concurrent `reconnect()` swap is fine
        // because each `call_raw` captures a snapshot sender for its own send.
        let cmd_tx = {
            let guard = self
                .inner
                .cmd_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd {
                method,
                params,
                session_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| CallError::Transport(actor_gone_error(&self.inner)))?;
        Ok(reply_rx)
    }

    /// Subscribe to all events on this connection (no filtering).
    pub fn subscribe_raw(&self) -> impl Stream<Item = RawEvent> + Send + Unpin + use<> {
        Box::pin(
            BroadcastStream::new(self.inner.event_tx.subscribe()).filter_map(|res| async move {
                // Lagged frames are dropped.
                res.ok()
            }),
        )
    }

    /// Subscribe to events of a specific CDP method, deserialized into `T`.
    pub fn subscribe<T>(
        &self,
        method: &'static str,
    ) -> impl Stream<Item = T> + Send + Unpin + use<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        Box::pin(
            BroadcastStream::new(self.inner.event_tx.subscribe()).filter_map(
                move |res| async move {
                    let ev = res.ok()?;
                    if ev.method == method {
                        serde_json::from_value(ev.params).ok()
                    } else {
                        None
                    }
                },
            ),
        )
    }

    /// Subscribe to all events on this connection, annotated with
    /// generation, sequence, and explicit loss/reconnect/disconnect/shutdown
    /// signals.
    ///
    /// Unlike [`Connection::subscribe_raw`], which silently drops frames a
    /// lagging subscriber missed, this stream reports every gap explicitly
    /// via [`AccountedRawEvent::Lagged`], every [`Connection::reconnect`] via
    /// [`AccountedRawEvent::Reconnected`], the underlying WebSocket dying via
    /// [`AccountedRawEvent::Disconnected`], and a [`Connection::shutdown`]
    /// via [`AccountedRawEvent::Shutdown`] — so a capture/replay/monitor
    /// consumer is never silently misled about what it saw. If the current
    /// generation ended before this call, the stream starts with the
    /// `Disconnected` or `Shutdown` that ended it.
    ///
    /// Opt-in and additive: `subscribe_raw` is completely unaffected by
    /// whether this method is ever called. The actor gates the per-event
    /// clone and the send onto this bus behind this stream having at least
    /// one live subscriber, so a connection with no accounted subscribers
    /// pays nothing per event beyond what `subscribe_raw` already costs.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use futures::StreamExt;
    /// use zendriver_transport::{AccountedRawEvent, Connection};
    ///
    /// # async fn example(conn: Connection) {
    /// let mut events = conn.subscribe_raw_accounted();
    /// while let Some(ev) = events.next().await {
    ///     match ev {
    ///         AccountedRawEvent::Event { generation, sequence, event } => {
    ///             println!("gen {generation} seq {sequence}: {}", event.method);
    ///         }
    ///         AccountedRawEvent::Lagged { generation, missed } => {
    ///             eprintln!("gen {generation}: missed {missed} events");
    ///         }
    ///         AccountedRawEvent::Reconnected { previous, generation } => {
    ///             eprintln!("reconnected: gen {previous} -> {generation}");
    ///         }
    ///         AccountedRawEvent::Disconnected { generation } => {
    ///             eprintln!("gen {generation} disconnected");
    ///             break;
    ///         }
    ///         AccountedRawEvent::Shutdown { generation } => {
    ///             eprintln!("gen {generation} shut down");
    ///             break;
    ///         }
    ///     }
    /// }
    /// # }
    /// ```
    pub fn subscribe_raw_accounted(
        &self,
    ) -> impl Stream<Item = AccountedRawEvent> + Send + Unpin + use<> {
        // Subscribe under `generation_end`'s lock, so that an end announced
        // before this subscription is read here, and one announced after it
        // arrives on the bus: never both, and never neither.
        let (receiver, past_end) = {
            let end = self
                .inner
                .generation_end
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let generation = self.inner.generation.load(Ordering::Relaxed);
            let past_end = end.map(|end| end.announcement(generation));
            (self.inner.accounted_tx.subscribe(), past_end)
        };
        let inner = Arc::clone(&self.inner);
        let live = BroadcastStream::new(receiver).filter_map(move |res| {
            let ev = match res {
                Ok(ev) => ev,
                // Read fresh rather than a value captured at subscribe time,
                // so a `Lagged` detected after a `reconnect()` reports the
                // generation active *now*, not the one active when this
                // subscriber first subscribed.
                Err(BroadcastStreamRecvError::Lagged(missed)) => AccountedRawEvent::Lagged {
                    generation: inner.generation.load(Ordering::Relaxed),
                    missed,
                },
            };
            std::future::ready(Some(ev))
        });
        Box::pin(futures::stream::iter(past_end).chain(live))
    }

    /// The current connection generation.
    ///
    /// Starts at `1` for a freshly-spawned actor and increments by one on
    /// every [`Connection::reconnect`]. Paired with the `generation` field on
    /// every [`AccountedRawEvent`] so a
    /// [`Connection::subscribe_raw_accounted`] consumer can tell which live
    /// actor an event, lag, or disconnect came from.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn example(conn: zendriver_transport::Connection) {
    /// let generation = conn.connection_generation();
    /// assert!(generation >= 1);
    /// # }
    /// ```
    pub fn connection_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Relaxed)
    }

    /// Trigger graceful shutdown of the underlying actor. Subscribers of
    /// [`Connection::subscribe_raw_accounted`] then receive
    /// [`AccountedRawEvent::Shutdown`], unless the socket's death (announced
    /// as `Disconnected`) ended the current generation first, or a
    /// [`Connection::reconnect`] that came right after replaced the actor
    /// before it stopped (announced as `Reconnected`).
    pub fn shutdown(&self) {
        // Under `generation_end`'s lock, so that a concurrent reconnect
        // can't swap a new actor in after this cancels the old one.
        let _lifecycle = self
            .inner
            .generation_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
    }

    /// Declare that the other end is about to drop the current socket (e.g.
    /// Chrome is about to quit), so its death is logged at debug instead of
    /// error.
    ///
    /// Changes nothing else about the connection: it keeps working until the
    /// socket dies, and the death is then reported exactly as an undeclared
    /// one — calls in flight and later calls fail with
    /// [`TransportError::Disconnected`], and
    /// [`AccountedRawEvent::Disconnected`] is sent on the accounted bus. The
    /// declaration is about the current socket only: the socket of a later
    /// [`Connection::reconnect`] is not affected.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(conn: zendriver_transport::Connection) {
    /// conn.expect_disconnect();
    /// let _ = conn
    ///     .call_raw("Browser.close", serde_json::json!({}), None)
    ///     .await;
    /// # }
    /// ```
    pub fn expect_disconnect(&self) {
        let generation = self.inner.generation.load(Ordering::Relaxed);
        self.inner
            .disconnect_expected_generation
            .store(generation, Ordering::Relaxed);
    }

    /// Public accessor for advanced users who need to drive the underlying
    /// shutdown token directly.
    ///
    /// Note: after a [`Connection::reconnect`] the returned token reflects the
    /// actor live *at the time of this call* — a token captured before a
    /// reconnect cancels the old (already-dead) actor, not the new one.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.inner
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Re-establish the transport on a freshly-dialed WebSocket, **reusing this
    /// same `Connection` handle** (and therefore the same broadcast event bus,
    /// so raw event subscribers re-attach automatically).
    ///
    /// The old actor is cancelled and a new one is spawned on `ws` with the
    /// original observer chain (so `on_target_attached` re-fires — stealth
    /// re-injects on every new target) and a clone of the existing event bus.
    /// The command channel and shutdown token are swapped in place under their
    /// mutexes.
    ///
    /// This is the transport half of [`crate::Connection`]-level reconnection;
    /// the `zendriver` crate's `Browser::reconnect` wraps it with ws re-dial,
    /// `Target.setAutoAttach`, and tab-registry refresh.
    ///
    /// # Caveat
    ///
    /// CDP sessions do **not** survive across the underlying socket: any
    /// pre-existing `SessionHandle` / `Tab` keeps its old `sessionId`, which is
    /// now stale. Callers must re-acquire handles after a reconnect.
    pub fn reconnect<S>(&self, ws: S)
    where
        S: futures::Sink<
                tokio_tungstenite::tungstenite::Message,
                Error = tokio_tungstenite::tungstenite::Error,
            > + futures::Stream<
                Item = Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            > + Send
            + Unpin
            + 'static,
    {
        // The whole switch happens under `generation_end`'s lock, which an
        // actor ends its generation under, and `shutdown()` cancels under: no
        // other reconnect, shutdown, end, or new subscription can come
        // between its steps. So the previous actor either ended its
        // generation before this (its end comes before `Reconnected`), or it
        // finds its generation replaced and announces nothing — a reconnect
        // is announced solely via `Reconnected`.
        let mut end = self
            .inner
            .generation_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut shutdown = self
            .inner
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous_generation = self.inner.generation.fetch_add(1, Ordering::Relaxed);
        let new_generation = previous_generation + 1;

        // Cancel the previous actor — its `pending` (all stale by now) drains
        // and its loop exits — before announcing `Reconnected`, to keep
        // short the time in which it can still publish its events after that.
        shutdown.cancel();
        *end = None;

        // Announce the transition BEFORE spawning the new actor, so a
        // subscriber that exists now never observes an event tagged with the
        // new generation before `Reconnected`.
        routes::lock(&self.inner.routes).start_generation(new_generation);
        let _ = self
            .inner
            .accounted_tx
            .send(AccountedRawEvent::Reconnected {
                previous: previous_generation,
                generation: new_generation,
            });

        // Fresh command channel + shutdown token for the new actor; reuse the
        // SAME event buses so existing subscribers keep receiving.
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(CMD_CHANNEL_CAPACITY);
        let new_shutdown = CancellationToken::new();
        let weak_inner = Arc::downgrade(&self.inner);
        tokio::spawn(run_actor(
            ws,
            cmd_rx,
            self.inner.event_tx.clone(),
            AccountedBus {
                tx: self.inner.accounted_tx.clone(),
                generation: new_generation,
            },
            new_shutdown.clone(),
            self.inner.observers.clone(),
            weak_inner,
        ));

        // Swap the routing channel + shutdown token in place. In-flight
        // `call_raw`s already captured a snapshot sender.
        *self
            .inner
            .cmd_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cmd_tx;
        *shutdown = new_shutdown;
    }

    /// Dial `ws_url` afresh (re-applying the P-A A4 [`WebSocketConfig`] max-size
    /// cap) and reconnect this handle onto the new socket via
    /// [`Connection::reconnect`].
    ///
    /// Convenience wrapper for the production reconnect path so callers don't
    /// need to reach into `tokio_tungstenite` or re-derive the size config.
    /// Tests that drive an in-memory duplex stream call [`Connection::reconnect`]
    /// directly instead.
    ///
    /// Bounded at 30 seconds — matching the launch handshake's own guard — so
    /// a Chrome that accepts the TCP connection and then never finishes the
    /// WebSocket upgrade cannot hang the caller forever.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Ws`] when the dial fails (Chrome gone, refused
    /// connection, bad URL), and [`TransportError::Io`] with
    /// [`std::io::ErrorKind::TimedOut`] when the dial neither succeeds nor
    /// fails within that ceiling. The existing actor is left **untouched** on
    /// either failure — only a successful dial swaps the socket.
    ///
    /// [`WebSocketConfig`]: tokio_tungstenite::tungstenite::protocol::WebSocketConfig
    pub async fn redial(&self, ws_url: &str) -> Result<(), TransportError> {
        self.redial_with_timeout(ws_url, REDIAL_TIMEOUT).await
    }

    /// [`Connection::redial`] with a caller-chosen ceiling. Private: production
    /// callers get [`REDIAL_TIMEOUT`]; tests pass a short budget so the
    /// timeout path is assertable in milliseconds rather than 30 seconds.
    async fn redial_with_timeout(
        &self,
        ws_url: &str,
        budget: Duration,
    ) -> Result<(), TransportError> {
        use tokio_tungstenite::connect_async_with_config;
        // Dial FIRST; only swap the live actor if the new socket is up, so a
        // failed reconnect doesn't tear down a still-usable connection.
        let dial = connect_async_with_config(ws_url, Some(ws_config()), false);
        let (ws, _resp) = match tokio::time::timeout(budget, dial).await {
            Ok(dialled) => dialled?,
            Err(_elapsed) => {
                // Deliberately without `ws_url`. Chrome's DevTools URL carries
                // a per-browser UUID in its path that is a bearer capability
                // for the whole browser, and an error `Display` travels further
                // than a log line — it surfaces at any log level and lands in
                // whatever error tracker the consumer wired up. The caller
                // passed the URL in, so they already know it; the sibling
                // `TransportError::Ws` path does not echo it either.
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("redial did not complete within {budget:?}"),
                )));
            }
        };
        self.reconnect(ws);
        Ok(())
    }

    /// Per-connection observer timeout. Exposed for the actor's handler
    /// (and for tests that override the default).
    pub(crate) fn observer_timeout(&self) -> Duration {
        self.inner.observer_timeout
    }

    /// Give each later subscriber of
    /// [`SessionHandle::events`](crate::session::SessionHandle::events) a
    /// queue of `capacity` events instead of
    /// [`SESSION_QUEUE_CAPACITY`](crate::routes::SESSION_QUEUE_CAPACITY), so
    /// that a test can make one overflow.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn set_session_queue_capacity(&self, capacity: usize) {
        routes::lock(&self.inner.routes).set_capacity(capacity);
    }
}

/// Ceiling on a single WebSocket message/frame, in bytes (256 MiB). tungstenite
/// defaults to a 64 MiB message / 16 MiB frame cap, and exceeding it silently
/// drops the socket — large CDP payloads (full-page screenshots, big response
/// bodies, DOM dumps) routinely blow past that. Both upstream Python drivers
/// raise the cap to 256 MiB (`2**28`); we match them.
const WS_MAX_BYTES: usize = 256 << 20;

/// WebSocket transport config applied at connect time. Factored out of
/// [`connect_with_observers`] so the cap can be unit-tested without a live
/// socket. Only the message/frame size limits are overridden; everything else
/// keeps tungstenite's defaults.
fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(WS_MAX_BYTES))
        .max_frame_size(Some(WS_MAX_BYTES))
}

/// Connect to a Chrome DevTools WebSocket URL and spawn the actor with no
/// observers. Convenience wrapper for [`connect_with_observers`].
pub async fn connect(ws_url: &str) -> Result<Connection, TransportError> {
    connect_with_observers(ws_url, Vec::new()).await
}

/// Connect to a Chrome DevTools WebSocket URL and spawn the actor with the
/// provided `TargetObserver` chain. Observers fire on `Target.attachedToTarget`
/// (serially, in registration order) before the actor releases the debugger.
pub async fn connect_with_observers(
    ws_url: &str,
    observers: Vec<Arc<dyn TargetObserver>>,
) -> Result<Connection, TransportError> {
    use tokio_tungstenite::connect_async_with_config;
    let (ws, _resp) = connect_async_with_config(ws_url, Some(ws_config()), false).await?;
    Ok(spawn_actor_with_observers(ws, observers))
}

/// Spawn the actor on the given pre-connected WebSocket with no observers.
/// Mainly for tests and for `connect`; production code uses `connect`.
pub fn spawn_actor<S>(ws: S) -> Connection
where
    S: futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Send
        + Unpin
        + 'static,
{
    spawn_actor_with_observers(ws, Vec::new())
}

/// Spawn the actor on the given pre-connected WebSocket with `observers`.
pub fn spawn_actor_with_observers<S>(ws: S, observers: Vec<Arc<dyn TargetObserver>>) -> Connection
where
    S: futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Send
        + Unpin
        + 'static,
{
    spawn_actor_with_observers_and_timeout(ws, observers, DEFAULT_OBSERVER_TIMEOUT)
}

/// Spawn the actor with a custom `observer_timeout`. Exposed primarily for
/// tests that need to assert timeout behavior without waiting on the 5 s
/// default; production callers should prefer [`spawn_actor_with_observers`].
pub fn spawn_actor_with_observers_and_timeout<S>(
    ws: S,
    observers: Vec<Arc<dyn TargetObserver>>,
    observer_timeout: Duration,
) -> Connection
where
    S: futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Send
        + Unpin
        + 'static,
{
    spawn_actor_with_observers_timeout_and_capacity(
        ws,
        observers,
        observer_timeout,
        EVENT_BUS_CAPACITY,
    )
}

/// Spawn the actor with a custom `observer_timeout` **and** a
/// caller-controlled accounted-bus capacity. `pub(crate)` — reached through
/// [`spawn_actor_with_observers_and_timeout`] (which fixes the capacity at
/// [`EVENT_BUS_CAPACITY`]) for production/general test code, and directly
/// by this crate's tests that force a deterministic
/// [`AccountedRawEvent::Lagged`] by overflowing a small accounted bus
/// without pushing thousands of frames through the real 1024-deep one.
pub(crate) fn spawn_actor_with_observers_timeout_and_capacity<S>(
    ws: S,
    observers: Vec<Arc<dyn TargetObserver>>,
    observer_timeout: Duration,
    accounted_capacity: usize,
) -> Connection
where
    S: futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Send
        + Unpin
        + 'static,
{
    let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(CMD_CHANNEL_CAPACITY);
    let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
    let (accounted_tx, _accounted_rx) = broadcast::channel::<AccountedRawEvent>(accounted_capacity);
    let shutdown = CancellationToken::new();
    let inner = Arc::new(ConnectionInner {
        cmd_tx: Mutex::new(cmd_tx),
        event_tx: event_tx.clone(),
        accounted_tx: accounted_tx.clone(),
        generation: AtomicU64::new(1),
        generation_end: Mutex::new(None),
        routes: Arc::new(Mutex::new(Routes::new())),
        shutdown: Mutex::new(shutdown.clone()),
        observer_timeout,
        call_timeout_ms: AtomicU64::new(DEFAULT_CALL_TIMEOUT.as_millis() as u64),
        disconnect_expected_generation: AtomicU64::new(0),
        swept_total: AtomicU64::new(0),
        // Retain the observer chain so `reconnect` can re-spawn the actor with
        // the same observers without the caller re-supplying them.
        observers: observers.clone(),
    });
    // Actor task uses a weak ref to ConnectionInner so it can reconstruct a
    // Connection for observer-handler tasks without forming a strong cycle
    // (the actor's lifetime would otherwise transitively own itself).
    let weak_inner = Arc::downgrade(&inner);
    tokio::spawn(run_actor(
        ws,
        cmd_rx,
        event_tx,
        AccountedBus {
            tx: accounted_tx,
            generation: 1,
        },
        shutdown,
        observers,
        weak_inner,
    ));
    Connection { inner }
}

/// Re-export the test `DriverStream` type at a shared visibility level so
/// both `actor::tests` and `connection::tests` can construct it. Also used
/// by the `testing` module when the `testing` feature is enabled, so
/// downstream crates can build a `MockConnection` against the same plumbing.
#[cfg(any(test, feature = "testing"))]
pub(crate) mod test_only {
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    pub struct DriverStream {
        pub tx: mpsc::Sender<Message>,
        pub rx: mpsc::Receiver<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    }

    impl futures::Sink<Message> for DriverStream {
        type Error = tokio_tungstenite::tungstenite::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.tx
                .try_send(item)
                .map_err(|_| tokio_tungstenite::tungstenite::Error::ConnectionClosed)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl futures::Stream for DriverStream {
        type Item = Result<Message, tokio_tungstenite::tungstenite::Error>;

        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    /// Build a paired (driver-side, test-side) Sink/Stream of tungstenite
    /// `Message`s using mpsc channels. Driver writes go to the returned
    /// receiver; test writes go in through the returned sender.
    ///
    /// Lives here, next to [`DriverStream`], because every test module in the
    /// crate needs it — `actor`, `connection` and `session` each had their own
    /// copy, and the capacity-aware variant below only ever reached one of
    /// them.
    #[cfg(test)]
    pub fn duplex_pair() -> (
        DriverStream,
        mpsc::Sender<Result<Message, tokio_tungstenite::tungstenite::Error>>,
        mpsc::Receiver<Message>,
    ) {
        duplex_pair_with_capacity(32)
    }

    /// [`duplex_pair`] with a caller-chosen outbound capacity. The driver's
    /// sink is `try_send`-based, so a test that dispatches a large burst
    /// without draining needs room for all of it — otherwise the write fails
    /// and kills the actor, which is a different test than the one intended.
    #[cfg(test)]
    pub fn duplex_pair_with_capacity(
        outbound_capacity: usize,
    ) -> (
        DriverStream,
        mpsc::Sender<Result<Message, tokio_tungstenite::tungstenite::Error>>,
        mpsc::Receiver<Message>,
    ) {
        let (driver_tx_out, test_rx) = mpsc::channel::<Message>(outbound_capacity);
        let (test_tx_in, driver_rx_in) =
            mpsc::channel::<Result<Message, tokio_tungstenite::tungstenite::Error>>(32);

        // Driver-side: sink writes to driver_tx_out; stream reads from driver_rx_in.
        let driver = DriverStream {
            tx: driver_tx_out,
            rx: driver_rx_in,
        };
        (driver, test_tx_in, test_rx)
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::connection::test_only::duplex_pair;
    use serde_json::json;
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn call_raw_round_trips_through_actor() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let conn = spawn_actor(ws);

        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({ "url": "https://x.test" }), None)
                    .await
            }
        });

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
                json!({ "id": id, "result": { "frameId": "F1" } }).to_string(),
            )))
            .await
            .unwrap();

        let res = call.await.unwrap().unwrap();
        assert_eq!(res["frameId"], "F1");

        conn.shutdown();
    }

    /// A connection with exactly one `call_raw` already on the wire and
    /// awaiting its reply — so the actor is provably up before a test kills
    /// it. Shared by the five drain tests below, which all need this same
    /// setup and then differ only in how the connection dies and what they
    /// assert afterwards.
    struct InFlightCall {
        conn: Connection,
        /// Inbound sender. Dropping it ends the stream with no caller-requested
        /// shutdown — an unexpected disconnect.
        inbound: mpsc::Sender<Result<Message, tokio_tungstenite::tungstenite::Error>>,
        /// Outbound receiver, retained only to keep the driver's sink alive.
        /// Dropping it would make the *next* write fail, which is a different
        /// test (`failed_socket_write_reports_disconnected_to_its_own_caller`).
        _outbound: mpsc::Receiver<Message>,
        /// The in-flight call.
        call: tokio::task::JoinHandle<Result<Value, CallError>>,
    }

    async fn connection_with_one_call_in_flight() -> InFlightCall {
        let (ws, inbound, mut outbound) = duplex_pair();
        let conn = spawn_actor(ws);

        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({ "url": "https://x.test" }), None)
                    .await
            }
        });

        // Wait for the command to reach the socket, so the pending entry
        // exists before the caller kills anything.
        let _sent = tokio::time::timeout(Duration::from_secs(5), outbound.recv())
            .await
            .expect("the in-flight command must reach the socket")
            .expect("the driver must forward it");

        InFlightCall {
            conn,
            inbound,
            _outbound: outbound,
            call,
        }
    }

    /// The narrow half of the contract: a call already in flight when the
    /// socket dies drains as `Disconnected`. Kept separate from
    /// `calls_made_after_the_socket_dies_still_report_disconnected` (which
    /// starts the same way) so a regression in the drain localises here
    /// instead of failing both with the same output.
    #[tokio::test]
    async fn call_raw_maps_unexpected_disconnect_to_disconnected_error() {
        let f = connection_with_one_call_in_flight().await;

        // Sever the socket without a caller-requested shutdown.
        drop(f.inbound);

        let res = f.call.await.unwrap();
        assert!(
            matches!(res, Err(CallError::Transport(TransportError::Disconnected))),
            "unexpected disconnect must map to TransportError::Disconnected, got {res:?}"
        );

        f.conn.shutdown();
    }

    /// The `Shutdown` twin of the test above.
    #[tokio::test]
    async fn call_raw_maps_clean_shutdown_to_shutdown_error() {
        let f = connection_with_one_call_in_flight().await;

        // Caller-requested shutdown — must stay `Shutdown`, never `Disconnected`.
        f.conn.shutdown();

        let res = f.call.await.unwrap();
        assert!(
            matches!(res, Err(CallError::Transport(TransportError::Shutdown))),
            "clean shutdown must map to TransportError::Shutdown, got {res:?}"
        );
    }

    /// A call of a session that Chrome detaches while the call is in flight
    /// fails at the detach, as `SessionDetached`; a call of another session
    /// is unaffected.
    #[tokio::test]
    async fn call_raw_fails_a_detached_sessions_call_as_session_detached() {
        let (ws, inbound, mut outbound) = duplex_pair();
        let conn = spawn_actor(ws);
        let call_on_s1 = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({}), Some("S1".into()))
                    .await
            }
        });
        let mut call_on_s2 = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({}), Some("S2".into()))
                    .await
            }
        });
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), outbound.recv())
                .await
                .expect("the in-flight command must reach the socket")
                .expect("the driver must forward it");
        }

        inbound
            .send(Ok(Message::text(
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "S1", "targetId": "T1" },
                })
                .to_string(),
            )))
            .await
            .unwrap();

        let res = tokio::time::timeout(Duration::from_secs(5), call_on_s1)
            .await
            .expect("the detached session's call must fail at the detach")
            .unwrap();
        assert!(
            matches!(
                res,
                Err(CallError::Transport(TransportError::SessionDetached))
            ),
            "a detached session's call must map to TransportError::SessionDetached, got {res:?}"
        );
        let still_pending = tokio::time::timeout(Duration::from_millis(200), &mut call_on_s2).await;
        assert!(
            still_pending.is_err(),
            "another session's call must stay pending"
        );

        conn.shutdown();
    }

    /// Chrome's own answer to a command of a session it doesn't have (one
    /// sent after the detach) maps to `SessionDetached` as well.
    #[tokio::test]
    async fn call_raw_maps_chromes_session_not_found_to_session_detached() {
        let (ws, inbound, mut outbound) = duplex_pair();
        let conn = spawn_actor(ws);
        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({}), Some("S1".into()))
                    .await
            }
        });
        let sent = tokio::time::timeout(Duration::from_secs(5), outbound.recv())
            .await
            .expect("the command must reach the socket")
            .expect("the driver must forward it");
        let Message::Text(text) = sent else {
            panic!("expected a text frame, got {sent:?}");
        };
        let id = serde_json::from_str::<serde_json::Value>(&text).unwrap()["id"].clone();

        inbound
            .send(Ok(Message::text(
                json!({
                    "id": id,
                    "error": { "code": -32001, "message": "Session with given id not found." },
                })
                .to_string(),
            )))
            .await
            .unwrap();

        let res = call.await.unwrap();
        assert!(
            matches!(
                res,
                Err(CallError::Transport(TransportError::SessionDetached))
            ),
            "Chrome's session-not-found must map to TransportError::SessionDetached, got {res:?}"
        );
        conn.shutdown();
    }

    /// `expect_disconnect` changes only how a socket's death is logged: a
    /// call in flight when the socket dies still drains as `Disconnected`.
    /// The socket dies by the read error a quitting Chrome causes.
    #[tokio::test]
    async fn an_expected_disconnect_still_drains_as_disconnected() {
        use tokio_tungstenite::tungstenite::error::{Error, ProtocolError};

        let f = connection_with_one_call_in_flight().await;

        f.conn.expect_disconnect();
        let reset = Error::Protocol(ProtocolError::ResetWithoutClosingHandshake);
        f.inbound.send(Err(reset)).await.unwrap();

        let res = f.call.await.unwrap();
        assert!(
            matches!(res, Err(CallError::Transport(TransportError::Disconnected))),
            "an expected disconnect must still map to TransportError::Disconnected, got {res:?}"
        );

        f.conn.shutdown();
    }

    /// A failed socket write means the socket died, and the caller whose
    /// command hit that failure must be told so. It used to get a bare
    /// `-32000` — a code Chrome itself emits constantly — so the one call that
    /// actually discovered the disconnect was the one call that could not
    /// match a `Disconnected` recovery arm, while every *other* pending
    /// command in the same branch was correctly drained as `Disconnected`.
    #[tokio::test]
    async fn failed_socket_write_reports_disconnected_to_its_own_caller() {
        let (ws, _test_tx, test_rx) = duplex_pair();
        // Drop the read end of the driver's sink so the very next write fails.
        // `_test_tx` stays alive, so the inbound stream is still pending — the
        // write failure is the only thing that can end this actor.
        drop(test_rx);
        let conn = spawn_actor(ws);

        let res = tokio::time::timeout(
            Duration::from_secs(5),
            conn.call_raw("Page.navigate", json!({ "url": "https://x.test" }), None),
        )
        .await
        .expect("must not hang");

        assert!(
            matches!(res, Err(CallError::Transport(TransportError::Disconnected))),
            "a failed socket write must surface as Disconnected, got {res:?}"
        );
    }

    /// `Browser::reconnect`'s own rustdoc tells callers to key recovery off
    /// `Disconnected`. Before the actor recorded how it ended, that variant
    /// was reachable only by a call already in flight at the instant the
    /// socket died: every call afterwards found a closed command channel —
    /// which says nothing about *why* it closed — and reported `Shutdown`, so
    /// the documented recipe never fired.
    #[tokio::test]
    async fn calls_made_after_the_socket_dies_still_report_disconnected() {
        let f = connection_with_one_call_in_flight().await;
        let conn = f.conn;
        drop(f.inbound);

        let drained = f.call.await.unwrap();
        assert!(
            matches!(
                drained,
                Err(CallError::Transport(TransportError::Disconnected))
            ),
            "the in-flight call must drain as Disconnected, got {drained:?}"
        );

        // The actual regression: calls made *after* the actor is gone. Three
        // of them, because the first may still be buffered into the dying
        // command channel while later ones fail the send outright — both
        // routes must report the same thing.
        for attempt in 1..=3 {
            let res = tokio::time::timeout(
                Duration::from_secs(5),
                conn.call_raw("Page.navigate", json!({}), None),
            )
            .await
            .expect("must not hang");
            assert!(
                matches!(res, Err(CallError::Transport(TransportError::Disconnected))),
                "post-death call #{attempt} must report Disconnected, not Shutdown; got {res:?}"
            );
        }
    }

    /// A caller-requested shutdown must stay `Shutdown` even though the actor
    /// records how it ended — the whole point is telling the two deaths apart.
    #[tokio::test]
    async fn calls_made_after_a_clean_shutdown_still_report_shutdown() {
        let f = connection_with_one_call_in_flight().await;
        let conn = f.conn;
        conn.shutdown();

        let drained = f.call.await.unwrap();
        assert!(matches!(
            drained,
            Err(CallError::Transport(TransportError::Shutdown))
        ));

        for attempt in 1..=3 {
            let res = tokio::time::timeout(
                Duration::from_secs(5),
                conn.call_raw("Page.navigate", json!({}), None),
            )
            .await
            .expect("must not hang");
            assert!(
                matches!(res, Err(CallError::Transport(TransportError::Shutdown))),
                "post-shutdown call #{attempt} must stay Shutdown, got {res:?}"
            );
        }
    }

    /// A `Connection` whose command channel has capacity `capacity` and **no
    /// actor draining it**, so the enqueue side can be filled deterministically.
    /// The receiver is handed back rather than dropped: dropping it would make
    /// `send` fail fast instead of applying the backpressure under test.
    fn stalled_connection(capacity: usize) -> (Connection, mpsc::Receiver<OutboundCmd>) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<OutboundCmd>(capacity);
        let (event_tx, _event_rx) = broadcast::channel::<RawEvent>(EVENT_BUS_CAPACITY);
        let (accounted_tx, _accounted_rx) =
            broadcast::channel::<AccountedRawEvent>(EVENT_BUS_CAPACITY);
        let inner = Arc::new(ConnectionInner {
            cmd_tx: Mutex::new(cmd_tx),
            event_tx,
            accounted_tx,
            generation: AtomicU64::new(1),
            generation_end: Mutex::new(None),
            routes: Arc::new(Mutex::new(Routes::new())),
            shutdown: Mutex::new(CancellationToken::new()),
            observer_timeout: DEFAULT_OBSERVER_TIMEOUT,
            call_timeout_ms: AtomicU64::new(DEFAULT_CALL_TIMEOUT.as_millis() as u64),
            disconnect_expected_generation: AtomicU64::new(0),
            swept_total: AtomicU64::new(0),
            observers: Vec::new(),
        });
        (Connection { inner }, cmd_rx)
    }

    /// The budget must bound the **whole** call. It used to start only after
    /// `cmd_tx.send().await` returned, so a call whose enqueue waited on a full
    /// command channel sailed straight past its own budget with nothing to
    /// stop it — `Some(100ms)` could block indefinitely.
    #[tokio::test]
    async fn call_budget_bounds_the_enqueue_not_just_the_reply() {
        let (conn, _cmd_rx) = stalled_connection(1);

        // Occupy the single slot, so the call under test must wait for room.
        let (filler_reply, _filler_rx) = oneshot::channel();
        conn.inner
            .cmd_tx
            .lock()
            .unwrap()
            .try_send(OutboundCmd {
                method: "Filler.command".into(),
                params: json!({}),
                session_id: None,
                reply: filler_reply,
            })
            .expect("the first slot is free");

        let started = tokio::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            conn.call_raw_with_timeout(
                "Page.navigate",
                json!({}),
                None,
                Some(Duration::from_millis(100)),
            ),
        )
        .await
        .expect("a blocked enqueue must still hit the budget rather than hang");

        match res {
            Err(CallError::Timeout { method, budget }) => {
                assert_eq!(method, "Page.navigate", "must name the stuck method");
                assert_eq!(budget, Duration::from_millis(100));
            }
            other => panic!("expected CallError::Timeout, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the budget must fire on time; took {:?}",
            started.elapsed()
        );
    }

    /// Reconnect used to be the one lifecycle path with no deadline. A server
    /// that completes the TCP connect and then never answers the upgrade
    /// request is exactly the unbounded post-endpoint phase the launch-side
    /// `HANDSHAKE_TIMEOUT` was introduced to kill.
    #[tokio::test]
    async fn redial_times_out_instead_of_hanging_forever() {
        let (ws, _test_tx, _test_rx) = duplex_pair();
        let conn = spawn_actor(ws);

        // Accepts the connection, then says nothing — ever.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let silent_server = tokio::spawn(async move {
            // `accepted` is never read, and that is the point: it holds every
            // accepted socket open. Dropping one closes the connection, so the
            // client would get a fast `ConnectionReset` instead of the silence
            // this test needs — and the failure would point at the timeout
            // logic rather than at this server.
            let mut accepted = Vec::new();
            while let Ok((sock, _peer)) = listener.accept().await {
                accepted.push(sock);
            }
        });

        // Shaped like a real DevTools endpoint: the path UUID is a bearer
        // capability for the whole browser.
        let ws_url = format!("ws://{addr}/devtools/browser/6f1c0e42-secret-capability");
        let started = tokio::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            conn.redial_with_timeout(&ws_url, Duration::from_millis(150)),
        )
        .await
        .expect("redial must not hang");

        match res {
            Err(TransportError::Io(io)) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut);
                // Errors travel further than logs: an error `Display` surfaces
                // at any log level and propagates into the consumer's error
                // tracker, so the capability URL must not ride along. The
                // caller passed it in and already knows it.
                let msg = io.to_string();
                assert!(
                    !msg.contains("secret-capability") && !msg.contains(&ws_url),
                    "the redial timeout error must not leak the DevTools URL; got {msg:?}"
                );
            }
            other => panic!("expected a TimedOut io error, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the redial ceiling must fire on time; took {:?}",
            started.elapsed()
        );
        assert_eq!(
            conn.connection_generation(),
            1,
            "a failed redial must leave the live actor untouched"
        );

        silent_server.abort();
        conn.shutdown();
    }

    /// The redial ceiling deliberately mirrors the launch handshake's own
    /// guard in the `zendriver` crate: same failure shape, same bound.
    #[test]
    fn redial_timeout_matches_the_launch_handshake_guard() {
        const LAUNCH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
        assert_eq!(REDIAL_TIMEOUT, LAUNCH_HANDSHAKE_TIMEOUT);
    }

    #[tokio::test]
    async fn reconnect_routes_calls_through_new_socket() {
        let (ws_a, _tx_a, _rx_a) = duplex_pair();
        let conn = spawn_actor(ws_a);

        // Swap onto a fresh socket.
        let (ws_b, tx_b, mut rx_b) = duplex_pair();
        conn.reconnect(ws_b);

        // A new call must travel over socket B and resolve from B's reply.
        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({ "url": "https://x.test" }), None)
                    .await
            }
        });
        let sent = rx_b.recv().await.expect("call routed to new socket");
        let id = serde_json::from_str::<Value>(match &sent {
            Message::Text(t) => t,
            _ => panic!("expected text frame"),
        })
        .unwrap()["id"]
            .as_u64()
            .unwrap();
        tx_b.send(Ok(Message::text(
            json!({ "id": id, "result": { "frameId": "F-new" } }).to_string(),
        )))
        .await
        .unwrap();
        let res = call.await.unwrap().unwrap();
        assert_eq!(res["frameId"], "F-new");

        conn.shutdown();
    }

    /// The core regression lock. Before this, `call_raw` awaited the reply
    /// oneshot bare: a Chrome that accepted a command and never answered hung
    /// the caller **forever**, resolving only if the socket happened to die.
    /// That is what stalled `goto` on the windows-latest runner.
    #[tokio::test]
    async fn call_raw_times_out_when_the_reply_never_arrives() {
        let (ws, _test_tx, mut test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        conn.set_call_timeout(Duration::from_millis(100));

        let started = tokio::time::Instant::now();
        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw("Page.navigate", json!({ "url": "https://x.test" }), None)
                    .await
            }
        });

        // The command lands; we deliberately never reply and never drop the
        // socket, so nothing but the timeout can resolve this call.
        let _ = test_rx.recv().await.unwrap();

        let res = call.await.unwrap();
        match res {
            Err(CallError::Timeout { method, budget }) => {
                assert_eq!(method, "Page.navigate", "must name the stuck method");
                assert_eq!(budget, Duration::from_millis(100));
            }
            other => panic!("expected CallError::Timeout, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout must fire on budget, not hang; took {:?}",
            started.elapsed()
        );

        conn.shutdown();
    }

    /// A caller that knows its call is legitimately slow (or legitimately
    /// must not be bounded) can say so per-call without retuning the whole
    /// connection.
    #[tokio::test]
    async fn call_raw_with_timeout_honours_the_per_call_override() {
        let (ws, _test_tx, mut test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        // Connection default stays generous; the per-call override is what
        // must win, proving the override is actually consulted.
        assert_eq!(conn.call_timeout(), DEFAULT_CALL_TIMEOUT);

        let started = tokio::time::Instant::now();
        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw_with_timeout(
                    "Runtime.evaluate",
                    json!({ "expression": "1" }),
                    None,
                    Some(Duration::from_millis(50)),
                )
                .await
            }
        });
        let _ = test_rx.recv().await.unwrap();

        let res = call.await.unwrap();
        assert!(
            matches!(res, Err(CallError::Timeout { ref method, budget })
                if method == "Runtime.evaluate" && budget == Duration::from_millis(50)),
            "per-call override must win over the connection default, got {res:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "override must fire on its own budget, not the 180s default"
        );

        conn.shutdown();
    }

    /// `None` is the explicit opt-out for a genuinely unbounded call. Proven
    /// by the fact that the call is still pending long after a 50ms-style
    /// budget would have fired, and then still completes normally.
    #[tokio::test]
    async fn call_raw_with_timeout_none_is_unbounded() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        conn.set_call_timeout(Duration::from_millis(50));

        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw_with_timeout("Page.navigate", json!({}), None, None)
                    .await
            }
        });
        let sent = test_rx.recv().await.unwrap();
        let id = serde_json::from_str::<Value>(match &sent {
            Message::Text(t) => t,
            _ => panic!("expected text frame"),
        })
        .unwrap()["id"]
            .as_u64()
            .unwrap();

        // Far past the connection default; an opted-out call must still be
        // alive rather than already timed out.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!call.is_finished(), "None budget must not time out");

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

    /// A reply that arrives inside the budget must be completely unaffected —
    /// the timeout is a backstop, not a latency policy.
    #[tokio::test]
    async fn call_raw_reply_within_budget_is_unaffected() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        conn.set_call_timeout(Duration::from_secs(30));

        let call = tokio::spawn({
            let c = conn.clone();
            async move { c.call_raw("Page.navigate", json!({}), None).await }
        });
        let sent = test_rx.recv().await.unwrap();
        let id = serde_json::from_str::<Value>(match &sent {
            Message::Text(t) => t,
            _ => panic!("expected text frame"),
        })
        .unwrap()["id"]
            .as_u64()
            .unwrap();

        // Slow, but well inside budget.
        tokio::time::sleep(Duration::from_millis(150)).await;
        test_tx
            .send(Ok(Message::text(
                json!({ "id": id, "result": { "frameId": "OK" } }).to_string(),
            )))
            .await
            .unwrap();

        let res = call.await.unwrap().expect("in-budget reply must succeed");
        assert_eq!(res["frameId"], "OK");

        conn.shutdown();
    }

    /// A timeout must be distinguishable from "Chrome said no" (`Rpc`) and
    /// "the connection, or the session, is gone" (`Transport`). Callers key
    /// retry/diagnosis off exactly this distinction.
    #[tokio::test]
    async fn call_raw_timeout_is_distinct_from_rpc_and_transport() {
        let (ws, test_tx, mut test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        conn.set_call_timeout(Duration::from_millis(100));

        // A real RPC refusal must NOT be reported as a timeout.
        let call = tokio::spawn({
            let c = conn.clone();
            async move { c.call_raw("Bogus.method", json!({}), None).await }
        });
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
                json!({ "id": id, "error": { "code": -32601, "message": "not found" } })
                    .to_string(),
            )))
            .await
            .unwrap();
        let res = call.await.unwrap();
        assert!(
            matches!(res, Err(CallError::Rpc(-32601, _, _))),
            "an answered-but-refused call must stay Rpc, got {res:?}"
        );

        conn.shutdown();
    }

    /// `HANDSHAKE_TIMEOUT` (30s, in the `zendriver` crate) wraps the launch
    /// handshake's CDP calls. The transport default must sit strictly *under*
    /// it in generosity terms — i.e. be larger — so the tighter, more specific
    /// launch guard is always the one that reports. If this inverted, a slow
    /// handshake would surface as a generic per-call timeout instead of
    /// `BrowserError::HandshakeTimeout`, and the launch child-kill branch
    /// keyed to it would not run.
    #[test]
    fn default_call_timeout_does_not_preempt_the_launch_handshake_guard() {
        const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
        assert!(
            DEFAULT_CALL_TIMEOUT > HANDSHAKE_TIMEOUT,
            "the launch handshake's own 30s guard must fire first; a transport \
             default below it would preempt HandshakeTimeout"
        );
    }

    #[tokio::test]
    async fn reconnect_then_set_auto_attach_routes_over_new_socket() {
        // Mirrors what `Browser::reconnect` does after re-dialing: re-arm
        // `Target.setAutoAttach` over the swapped socket. Proves the re-arm
        // call lands on the NEW actor.
        let (ws_a, _tx_a, _rx_a) = duplex_pair();
        let conn = spawn_actor(ws_a);

        let (ws_b, tx_b, mut rx_b) = duplex_pair();
        conn.reconnect(ws_b);

        let call = tokio::spawn({
            let c = conn.clone();
            async move {
                c.call_raw(
                    "Target.setAutoAttach",
                    json!({ "autoAttach": true, "flatten": true }),
                    None,
                )
                .await
            }
        });
        let sent = rx_b
            .recv()
            .await
            .expect("setAutoAttach routed to new socket");
        let v: Value = serde_json::from_str(match &sent {
            Message::Text(t) => t,
            _ => panic!("expected text frame"),
        })
        .unwrap();
        assert_eq!(v["method"], "Target.setAutoAttach");
        assert_eq!(v["params"]["flatten"], true);
        let id = v["id"].as_u64().unwrap();
        tx_b.send(Ok(Message::text(
            json!({ "id": id, "result": {} }).to_string(),
        )))
        .await
        .unwrap();
        call.await.unwrap().unwrap();

        conn.shutdown();
    }

    #[tokio::test]
    async fn reconnect_preserves_event_subscribers() {
        let (ws_a, _tx_a, _rx_a) = duplex_pair();
        let conn = spawn_actor(ws_a);

        // Subscribe BEFORE the reconnect — the same broadcast bus must keep
        // feeding this subscriber after the socket swap.
        let mut sub = conn.subscribe_raw();

        let (ws_b, tx_b, _rx_b) = duplex_pair();
        conn.reconnect(ws_b);

        // Emit an event on the NEW socket; the pre-existing subscriber sees it.
        tx_b.send(Ok(Message::text(
            json!({ "method": "Page.loadEventFired", "params": {} }).to_string(),
        )))
        .await
        .unwrap();

        let ev = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
            .await
            .expect("subscriber received an event after reconnect")
            .expect("stream not closed");
        assert_eq!(ev.method, "Page.loadEventFired");

        conn.shutdown();
    }

    #[test]
    fn ws_config_uses_256mib_cap() {
        assert_eq!(WS_MAX_BYTES, 256 << 20);
        let cfg = ws_config();
        assert_eq!(cfg.max_message_size, Some(WS_MAX_BYTES));
        assert_eq!(cfg.max_frame_size, Some(WS_MAX_BYTES));
    }

    // ---------- `subscribe_raw_accounted` / `AccountedRawEvent` (Task 1) ----------

    /// Like [`spawn_actor`] but with a caller-controlled accounted-bus
    /// capacity, so lag tests can force a broadcast overflow deterministically
    /// without pushing thousands of frames through the real
    /// [`EVENT_BUS_CAPACITY`] (1024). Thin wrapper over
    /// [`spawn_actor_with_observers_timeout_and_capacity`].
    fn spawn_actor_with_accounted_capacity<S>(ws: S, accounted_capacity: usize) -> Connection
    where
        S: futures::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
            + futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Send
            + Unpin
            + 'static,
    {
        spawn_actor_with_observers_timeout_and_capacity(
            ws,
            Vec::new(),
            DEFAULT_OBSERVER_TIMEOUT,
            accounted_capacity,
        )
    }

    #[tokio::test]
    async fn subscribe_raw_accounted_assigns_monotonic_sequence_starting_at_one() {
        let (ws, test_tx, _test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        let mut sub = conn.subscribe_raw_accounted();

        for i in 0..3u64 {
            test_tx
                .send(Ok(Message::text(
                    json!({ "method": "Test.evt", "params": { "i": i } }).to_string(),
                )))
                .await
                .unwrap();
        }

        for expected_seq in 1..=3u64 {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
                .await
                .expect("accounted event arrived")
                .expect("stream not closed");
            match ev {
                AccountedRawEvent::Event {
                    generation,
                    sequence,
                    event,
                } => {
                    assert_eq!(generation, 1);
                    assert_eq!(sequence, expected_seq);
                    assert_eq!(event.method, "Test.evt");
                }
                other => panic!("expected Event, got {other:?}"),
            }
        }

        conn.shutdown();
    }

    #[tokio::test]
    async fn subscribe_raw_accounted_reports_lagged_with_correct_missed_count_and_resumes_monotonically()
     {
        // Capacity 2: pushing 5 events with the subscriber never polling
        // forces exactly 3 missed (5 sent - 2 retained).
        let (ws, test_tx, _test_rx) = duplex_pair();
        let conn = spawn_actor_with_accounted_capacity(ws, 2);
        let mut sub = conn.subscribe_raw_accounted();

        for i in 0..5u64 {
            test_tx
                .send(Ok(Message::text(
                    json!({ "method": "Test.evt", "params": { "i": i } }).to_string(),
                )))
                .await
                .unwrap();
        }
        // Give the actor time to drain all 5 frames onto the accounted bus
        // before this subscriber ever polls it.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let first = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
            .await
            .expect("lagged notification arrived")
            .expect("stream not closed");
        match first {
            AccountedRawEvent::Lagged { generation, missed } => {
                assert_eq!(generation, 1);
                assert_eq!(missed, 3, "5 sent - capacity 2 retained = 3 missed");
            }
            other => panic!("expected Lagged, got {other:?}"),
        }

        // Sequence must resume monotonically from where the loss left off
        // (4, 5) rather than resetting — the actor's counter keeps
        // incrementing for every event mirrored, independent of any one
        // subscriber's lag.
        for expected_seq in [4u64, 5u64] {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
                .await
                .expect("event arrived")
                .expect("stream not closed");
            match ev {
                AccountedRawEvent::Event {
                    generation,
                    sequence,
                    ..
                } => {
                    assert_eq!(generation, 1);
                    assert_eq!(sequence, expected_seq);
                }
                other => panic!("expected Event, got {other:?}"),
            }
        }

        conn.shutdown();
    }

    /// The next accounted event on `sub`, failing the test after a second.
    async fn next_accounted(
        sub: &mut (impl Stream<Item = AccountedRawEvent> + Unpin),
    ) -> AccountedRawEvent {
        tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
            .await
            .expect("an accounted event arrived")
            .expect("the stream is open")
    }

    #[tokio::test]
    async fn shutdown_ends_the_generation_with_a_shutdown_event() {
        let (ws, _inbound, _outbound) = duplex_pair();
        let conn = spawn_actor(ws);
        let mut sub = conn.subscribe_raw_accounted();

        conn.shutdown();
        let ev = next_accounted(&mut sub).await;
        assert!(
            matches!(ev, AccountedRawEvent::Shutdown { generation: 1 }),
            "{ev:?}"
        );

        // A subscription that starts after the end still learns of it.
        let mut late = conn.subscribe_raw_accounted();
        let first = next_accounted(&mut late).await;
        assert!(
            matches!(first, AccountedRawEvent::Shutdown { generation: 1 }),
            "{first:?}"
        );
    }

    /// A subscription that starts after the socket died starts with the
    /// `Disconnected`, and one that starts after a reconnect revived the
    /// connection doesn't.
    #[tokio::test]
    async fn a_late_subscription_starts_with_the_end_until_a_reconnect() {
        let (ws, inbound, _outbound) = duplex_pair();
        let conn = spawn_actor(ws);
        let mut early = conn.subscribe_raw_accounted();
        drop(inbound);
        let ended = next_accounted(&mut early).await;
        assert!(
            matches!(ended, AccountedRawEvent::Disconnected { generation: 1 }),
            "{ended:?}"
        );

        let mut late = conn.subscribe_raw_accounted();
        let first = next_accounted(&mut late).await;
        assert!(
            matches!(first, AccountedRawEvent::Disconnected { generation: 1 }),
            "{first:?}"
        );

        let (ws, inbound, _outbound) = duplex_pair();
        conn.reconnect(ws);
        let mut after_reconnect = conn.subscribe_raw_accounted();
        inbound
            .send(Ok(Message::text(
                json!({ "method": "Test.evt", "params": {} }).to_string(),
            )))
            .await
            .unwrap();
        let first = next_accounted(&mut after_reconnect).await;
        assert!(
            matches!(first, AccountedRawEvent::Event { generation: 2, .. }),
            "{first:?}"
        );

        conn.shutdown();
    }

    /// The actor that a reconnect replaced announces nothing more: the
    /// subscriber sees `Reconnected`, then only the new generation's end.
    #[tokio::test]
    async fn a_replaced_actor_announces_nothing() {
        let (ws, _inbound, _outbound) = duplex_pair();
        let conn = spawn_actor(ws);
        let mut sub = conn.subscribe_raw_accounted();

        let (ws, _inbound, _outbound) = duplex_pair();
        conn.reconnect(ws);
        // Give the replaced actor the time to exit, and to announce
        // anything it (wrongly) would.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        conn.shutdown();

        let first = next_accounted(&mut sub).await;
        assert!(
            matches!(
                first,
                AccountedRawEvent::Reconnected {
                    previous: 1,
                    generation: 2
                }
            ),
            "{first:?}"
        );
        let second = next_accounted(&mut sub).await;
        assert!(
            matches!(second, AccountedRawEvent::Shutdown { generation: 2 }),
            "{second:?}"
        );
    }

    #[tokio::test]
    async fn reconnect_emits_reconnected_with_bumped_generation_and_resets_sequence() {
        let (ws_a, _tx_a, _rx_a) = duplex_pair();
        let conn = spawn_actor(ws_a);
        assert_eq!(conn.connection_generation(), 1);

        // Subscribe BEFORE the reconnect, same as `reconnect_preserves_event_subscribers`.
        let mut sub = conn.subscribe_raw_accounted();

        let (ws_b, tx_b, _rx_b) = duplex_pair();
        conn.reconnect(ws_b);

        let first = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
            .await
            .expect("reconnected notification arrived")
            .expect("stream not closed");
        match first {
            AccountedRawEvent::Reconnected {
                previous,
                generation,
            } => {
                assert_eq!(previous, 1);
                assert_eq!(generation, 2);
            }
            other => panic!("expected Reconnected, got {other:?}"),
        }
        assert_eq!(conn.connection_generation(), 2);

        // An event on the NEW socket must carry the bumped generation and a
        // sequence freshly reset to 1 — a new actor run, fresh counter.
        tx_b.send(Ok(Message::text(
            json!({ "method": "Page.loadEventFired", "params": {} }).to_string(),
        )))
        .await
        .unwrap();

        let second = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
            .await
            .expect("event arrived")
            .expect("stream not closed");
        match second {
            AccountedRawEvent::Event {
                generation,
                sequence,
                event,
            } => {
                assert_eq!(generation, 2);
                assert_eq!(sequence, 1);
                assert_eq!(event.method, "Page.loadEventFired");
            }
            other => panic!("expected Event, got {other:?}"),
        }

        conn.shutdown();
    }

    #[tokio::test]
    async fn ws_death_emits_exactly_one_disconnected() {
        let (ws, test_tx, _test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        let mut sub = conn.subscribe_raw_accounted();

        // Drop the server side so the stream returns `None` (socket vanished) —
        // the same trigger `ws_stream_end_drains_pending_with_disconnected_code`
        // uses in actor.rs.
        drop(test_tx);

        let first = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
            .await
            .expect("disconnected notification arrived")
            .expect("stream not closed");
        match first {
            AccountedRawEvent::Disconnected { generation } => assert_eq!(generation, 1),
            other => panic!("expected Disconnected, got {other:?}"),
        }

        // Exactly one: nothing else should follow within a short window.
        let extra = tokio::time::timeout(std::time::Duration::from_millis(200), sub.next()).await;
        assert!(
            extra.is_err(),
            "expected no further accounted events after the single Disconnected, got {extra:?}"
        );

        conn.shutdown();
    }

    #[tokio::test]
    async fn raw_subscriber_unaffected_when_no_accounted_subscriber_exists() {
        // No `subscribe_raw_accounted()` call anywhere in this test — the
        // accounted bus has zero subscribers for its whole lifetime, which
        // must gate off the per-event clone + accounted-bus send without
        // disturbing `subscribe_raw` in any way.
        let (ws, test_tx, _test_rx) = duplex_pair();
        let conn = spawn_actor(ws);
        let mut raw_sub = conn.subscribe_raw();

        test_tx
            .send(Ok(Message::text(
                json!({ "method": "Page.loadEventFired", "params": {} }).to_string(),
            )))
            .await
            .unwrap();

        let ev = tokio::time::timeout(std::time::Duration::from_secs(1), raw_sub.next())
            .await
            .expect("raw subscriber received the event")
            .expect("stream not closed");
        assert_eq!(ev.method, "Page.loadEventFired");

        conn.shutdown();
    }
}
