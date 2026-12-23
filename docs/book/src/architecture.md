# Architecture

This chapter sketches the layered design that zendriver-rs sits on top
of. The goal is to give you enough mental model to debug surprises
("why did my evaluate fail mid-navigation?") and to reason about
performance ("is interception serializing my requests?").

## The big picture

```text
                            ┌─────────────────────────────────┐
                            │  Your code: Browser/Tab/Element │
                            │      query / actions / eval     │
                            └────────────────┬────────────────┘
                                             │
              ┌──────────────────────────────┼─────────────────────────────┐
              │                              │                             │
              ▼                              ▼                             ▼
   ┌────────────────────┐       ┌────────────────────────┐    ┌─────────────────────┐
   │  Stealth (boot JS) │       │  Element auto-refresh  │    │  Isolated-world eval│
   │  + protocol patch  │       │  + actionability gate  │    │  (sandbox per Tab)  │
   └─────────┬──────────┘       └───────────┬────────────┘    └──────────┬──────────┘
             │                              │                            │
             └──────────────────────────────┴────────────────────────────┘
                                            │
                                            ▼
                            ┌─────────────────────────────────┐
                            │   CDP Actor (one per browser)   │
                            │   – cmd/response routing        │
                            │   – event fan-out + observers   │
                            └────────────────┬────────────────┘
                                             │   JSON-RPC
                                             ▼
                            ┌─────────────────────────────────┐
                            │     Chrome (subprocess)         │
                            │     CDP over WebSocket          │
                            └─────────────────────────────────┘
```

Every public type above the actor is a cheap handle (`Arc` clone +
session-id) — the actor is the single source of truth for outbound
commands and inbound events.

## The CDP transport actor

`zendriver-transport` runs one Tokio task per WebSocket connection to
Chrome. All command sends go through a bounded `mpsc::Sender` (64
commands; a call's timeout covers its wait for room); every public
handle holds a `Connection` clone that wraps that sender. The actor
task:

1. Reads commands from the channel, attaches a monotonically-increasing
   `id`, and writes them to the socket.
2. Reads frames from the socket, decodes them into `CdpInbound` (either
   a response to a command or an event), and routes them.
3. For responses: looks up the pending call by its `id` and resolves
   its `oneshot::Sender`. Each pending call also records its session,
   so that when Chrome detaches a session, the actor fails that
   session's pending calls at once.
4. For events: puts each event on the queue of every subscriber of its
   session that asked for its method (`SessionHandle::events`). A
   subscriber gets those events in the order Chrome sent them, with no
   gaps, until its stream ends with a reason; one that has 4,096 events
   unread when another arrives gets `Overflowed` then, instead of that
   event. The subscribers share one copy of each event. The actor also
   fans every event out via a `tokio::sync::broadcast` for the raw,
   connection-wide subscribers, which can fall behind and miss events.
   Neither waits on a slow subscriber.
5. For `Target.attachedToTarget`: invokes each registered
   [`TargetObserver`] (stealth applies its overrides, and any JS
   bootstrap, here) **before**
   releasing the debugger pause, so observers run during the gap.

[`TargetObserver`]: https://docs.rs/zendriver/latest/zendriver/trait.TargetObserver.html

The actor model gives you exactly-one-reader/writer per socket without
explicit locking, while keeping the public surface cloneable (`Tab`,
`Element` are `Clone + Send + Sync`). All concurrency happens in
user-space Futures handed back from `connection.call(...)`.

A browser has one socket. Every target (a page, an out-of-process
iframe, a dedicated worker) is a session on it, named by the `sessionId`
in each frame, and frames without one belong to the browser itself.

## Observer pattern

Most CDP usage thinks of events as "fire and forget — subscribe if you
care". zendriver-rs has two layers:

- **Session subscribers** — everything that follows a tab's events (the
  frame registry, the request tracker behind `wait_for_idle`, the load
  and navigation waits, the `expect_*` helpers, the network monitor, the
  interceptor) subscribes with `SessionHandle::events`: its own queue of
  just the methods it asked for, of just its session, in the order Chrome
  sent them and without gaps, until one end says why it stopped (the
  session detached, the socket died, was shut down, or was replaced, or
  the queue overflowed). A subscription is made before the action whose
  events it awaits, so none can be missed. The connection-wide broadcast
  (`Connection::subscribe_raw`, `subscribe_raw_accounted`) stays for raw
  consumers that want every event, and can fall behind.
- **Synchronous observers** — `TargetObserver` runs on
  `Target.attachedToTarget` **before** the new target's debugger pause
  is released. Stealth depends on this: the auto-attach observer
  dispatches its overrides (and, under `spoofed()`,
  `Page.addScriptToEvaluateOnNewDocument`) while the page is still
  paused, so they land before any page script.
  No race; no need for the script to detect its own arrival timing.

The browser's auto-attach is filtered to `page` and `iframe` targets.
Service workers and shared workers are excluded on purpose: Chrome
will not terminate a worker while a debugger session is attached to it,
so attaching to every one of them leaked a renderer process per worker
on a long-lived browser.

That auto-attach reports top-level targets only. A cross-site iframe
runs in another renderer process than its page's (an out-of-process
iframe), as a target of its own, which Chrome reports only to the
session of its parent frame's target. So the first observer in the chain
turns on auto-attach on the session of every page, and of every
out-of-process iframe, while it is paused. Each new out-of-process
iframe is then paused before its first script too, and the same observer
chain runs on it: that is how the stealth setup, and what your own observers
set up, reaches the cross-site iframes of a page. A page's dedicated
workers and worklets attach the same way, only because Chrome wouldn't
start them otherwise; zendriver sets nothing up in them, keeps them from
your observers, and releases them. They end with their page.

The same observer chain re-applies stealth on every new tab — that's
why `Browser::new_tab()` gives you a fully stealth-patched tab without
extra code.

One kind of tab can't be set up before it runs: one that can't reach its
opener, as a `target="_blank"` link opens it (`window.opener` is null
there), or `window.open` with `noopener`. Chrome answers `Page.enable`,
the `Emulation` overrides and most other commands to such a tab only once
its site has responded, for which it must have been released. So an
observer sets a target up with `PausedSession::apply`, which awaits
Chrome's answer on every other target, and on such a tab returns as soon
as the command is on its way. Then zendriver releases the tab, and awaits
the answers. A command that sets the page up (a script for new documents, an
`Emulation` override) still takes effect before the page's first script. But
when Chrome refuses one, the page may have run without that setting, so
zendriver closes the tab. (On every other target, a refused command keeps the
page from running at all.) An observer that waits for the answer to such a
command there (`PausedSession::call`) runs into its timeout, which also
closes the tab (unless the observer's policy is `BestEffort`).

Pages that are open already when zendriver turns on auto-attach are the
exception to the pause: the main tab (zendriver waits for Chrome to open
its page first), and on `connect()`, every tab that's open (except
Chrome's own pages, which zendriver doesn't set up as tabs). Chrome
attaches each of them once, like any page, but without a pause, so the
document already open in it has run its scripts. `launch()` and
`connect()` return only once the observer chain has run on them, so what
an observer registers for new documents (a script added with
`Page.addScriptToEvaluateOnNewDocument`, say) is in place for every
document you load in them.

## Auto-refresh on stale handles

CDP returns a `RemoteObjectId` (per-context handle) for every queried
element. Those handles invalidate when the page re-renders or
navigates — Chrome will return `Cannot find object with given id` on the
next call, which Playwright papers over by re-resolving the locator on
every action.

zendriver-rs takes a different bet: cache the `RemoteObjectId` on the
`Element` for speed, but transparently re-run the original query and
retry the action when the handle goes stale. The trigger:

```text
                      Element::click()
                            │
                            ▼
            ┌─── Runtime.callFunctionOn ───┐
            │   on cached RemoteObjectId   │
            └──────────────┬───────────────┘
                           │
                  ┌────────┴────────┐
                  │ success? ──► return │
                  └────────┬────────┘
                           │ stale
                           ▼
              re-run cached query origin
                  (find().css("..."))
                           │
                           ▼
              new RemoteObjectId; retry once
                           │
                  ┌────────┴────────┐
                  │ success? ──► return │
                  └────────┬────────┘
                           │ stale again
                           ▼
                  Err(ZendriverError::ElementStale)
```

Handles returned from raw `evaluate()` calls (no underlying query) can't
be replayed and surface `ZendriverError::NotRefreshable` on stale. The
borrow checker tracks the query scope for you — there's no way to use
an element across browser teardown.

## Isolated-world evaluation

`tab.evaluate(...)` runs JS in a sandboxed isolated world per tab: a V8
context that shares the DOM with the main world but has its own global
scope. This means:

- The page can't detect your eval via `Function.prototype.toString`
  drift, `window`-global mutation, or scope-leak tells.
- Your JS can't see page globals (`window.appConfig`, jQuery, etc).

For the main-world escape hatch, use `evaluate_main(...)`. It dispatches
the same `Runtime.evaluate` but targets the page's default context.
On an iframe, `Frame::evaluate_main` targets the iframe's own main world,
which zendriver finds without `Runtime.enable` (a well-known automation
tell): `DOM.resolveNode` with no context id wraps the iframe's document in
that world, and V8 writes the world's context id into the returned
object's id.

Element queries (`find()` / `find_all()`) and everything done to the
elements they return run in the isolated world too, that of the frame
the element is in: the reads, the actionability checks, `focus`, the
value setter. (`scroll_into_view` runs no JavaScript at all: it is
Chrome's `DOM.scrollIntoViewIfNeeded`.) So
a page that wraps `querySelectorAll`, `getBoundingClientRect`,
`dispatchEvent` and the like neither sees these calls nor can falsify
their answers; DOM changes and the events they fire still reach the
page. `element.evaluate(...)` runs there too, and
`element.evaluate_main(...)` runs in the main world of the element's
frame, where page globals and what page scripts put on the element are
visible. One action can also reach the main world: `focus` (and so the
typing that starts with it) calls a custom element's own `focus()` there
when the native one leaves the element unfocused, as it does for a
component that implements focusing in page JavaScript.

Each frame has its own isolated world, and `tab.evaluate(...)` uses the
main frame's. Every call asks Chrome for the world's context in the
frame's current document (`Page.createIsolatedWorld`, which returns the
existing context when there is one), rather than reusing a context id
from an earlier call. A navigation can move the page into another
renderer process (under site isolation, a cross-site navigation does),
and a new renderer process numbers its contexts from 1 again, so an old
id can name a context of the new page, such as an iframe's.

## Why these choices

- **CDP-direct (no WebDriver shim).** WebDriver's JSON wire serializes
  every command to disk-style protocol overhead — milliseconds per call
  on localhost, plus needing a separate `chromedriver` process. CDP is
  millisecond-roundtrip over a single socket and exposes the full
  protocol surface (interception, fetch, target tree, etc).
  Anti-detection also requires protocol-level control:
  `chromedriver` injects its own automation tells that we'd then have
  to scrub back out.
- **One actor task per socket.** Easier reasoning than a connection pool;
  no command-ordering ambiguity within a socket. The actor does no parsing past JSON-RPC
  framing, so it's not a CPU bottleneck even under interception load.
- **Tokio runtime.** Browser automation is I/O-heavy (every action
  costs at least one round-trip to Chrome); pinning ourselves to Tokio
  gives us the mature `tokio::time`, `tokio::sync`, `tokio::select`
  surface plus the ecosystem (`reqwest`, etc).
- **Auto-refresh by default.** Two-thirds of "flaky test" reports we
  triaged during P3 development were stale-handle races. Making it
  silent + a single retry covers >95% of cases without inviting the
  Playwright-style "every action re-finds, eating round-trips" cost.

## Crate split

| Crate | Purpose | Public? |
|-------|---------|---------|
| `zendriver` | High-level Browser/Tab/Element + traits | yes |
| `zendriver-transport` | Actor + WebSocket + observers | yes, but [SEMVER] looser |
| `zendriver-stealth` | Fingerprint composition + bootstrap JS | yes |
| `zendriver-interception` | Per-session `Fetch.*` multiplexer + rule + stream API | yes, gated `interception` |
| `zendriver-cloudflare` | Turnstile bypass | yes, gated `cloudflare` |
| `zendriver-fetcher` | Chrome-for-Testing downloader | yes, gated `fetcher` |

[SEMVER]: https://github.com/TurtIeSocks/zendriver-rs/blob/main/SEMVER.md

The split lets you take a dep on only what you need (the
`zendriver-transport` crate is the heaviest; the optional sub-crates
each pull a small additional surface). It also lets future runtime
backends (e.g. embedding in WASM or smol) replace `zendriver-transport`
without touching the high-level types — the actor's public API is the
seam.

## See also

- [`zendriver-transport` rustdoc] — wire types, observer trait, the
  `MockConnection` test harness.
- [Stealth](./stealth.md) — what the bootstrap JS actually patches.
- [Interception](./interception.md) — how each tab's `Fetch.*`
  multiplexer sits on top of the same transport.

[`zendriver-transport` rustdoc]: https://docs.rs/zendriver-transport
