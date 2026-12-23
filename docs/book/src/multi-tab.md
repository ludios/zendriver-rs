# Multi-tab

Chrome opens with one tab. zendriver-rs treats every additional tab as a
first-class [`Tab`] handle — the same type as the main tab, with the
same query / input / evaluate surface. Tabs are tracked in a browser-wide
registry that you can iterate, look up, or close from any clone of the
[`Browser`].

[`Tab`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html
[`Browser`]: https://docs.rs/zendriver/latest/zendriver/struct.Browser.html

## Opening tabs

Two constructors:

```rust,no_run
# async fn ex() -> zendriver::Result<()> {
# let browser = zendriver::Browser::builder().launch().await?;
// Open about:blank and return as soon as the registrar sees the new tab.
let blank = browser.new_tab().await?;

// Open a URL — equivalent to new_tab().await? then goto(url).await?
let live = browser.new_tab_at("https://example.com").await?;
live.wait_for_load().await?;
# Ok(()) }
```

[`Browser::new_tab()`] and [`Browser::new_tab_at()`] both go through
`Target.createTarget` at browser scope (no `sessionId`). Each returns a
fully-initialised [`Tab`]:

1. Page/DOM/Runtime/Network CDP domains enabled.
2. Stealth bootstrap re-applied via the auto-attach observer chain.
3. Isolated-world ready for `evaluate()` calls.

Internally, `new_tab*` waits for the observer chain to set up the new
target's tab, and returns as soon as it has — typically within a few
milliseconds. If an observer fails on the target, or the page closes first,
you get
[`ZendriverError::TabSetup`] at once (or, in the rare case that the
browser's events overflowed their queue or the connection was reconnected
meanwhile, at the end of the budget), and the target is closed; you get
it too if the setup doesn't end within its budget, which is 5 s for each
observer in the chain, plus 5 s. `launch()` and `connect()` wait the same
way for the main tab.

[`Browser::new_tab()`]: https://docs.rs/zendriver/latest/zendriver/struct.Browser.html#method.new_tab
[`Browser::new_tab_at()`]: https://docs.rs/zendriver/latest/zendriver/struct.Browser.html#method.new_tab_at
[`ZendriverError::TabSetup`]: https://docs.rs/zendriver/latest/zendriver/enum.ZendriverError.html#variant.TabSetup

## Tabs that a page opens

A `target="_blank"` link, a form with that target, and `window.open` open a
tab. Get hold of it with [`Tab::expect_popup()`], created **before** the
click:

```rust,no_run
# async fn ex() -> zendriver::Result<()> {
# let browser = zendriver::Browser::builder().launch().await?;
# let tab = browser.main_tab();
let link = tab.find().css("a[target=_blank]").one().await?;
let popup = tab.expect_popup();
link.click().await?;
let new_tab = popup.await?;
new_tab.wait_for_load().await?;
assert_eq!(new_tab.opener_id(), Some(tab.target_id()));
# Ok(()) }
```

It gets the same setup as a tab that you open, before its page's first
script. If that setup fails, zendriver closes the tab, and the await (or, if
the tab was handed out by then, `wait_for_load()`) fails with
[`ZendriverError::TabSetup`]. As in a browser that a person uses, Chrome shows
the new tab in front of the old one; you can go on working in both.

If you don't know whether a click opens a tab, ask instead of waiting:
[`PopupExpectation::opened()`] says at once whether it has. Chrome tells of a
tab that a click opens before it answers the click. (A tab that opens later
takes a wait: if the page's script opens it after a request, say, or if the
link is a `javascript:` URL.)

[`Tab::opener_id()`] is the [`Tab::target_id()`] of the tab that opened a tab,
so you can also find such tabs in [`Browser::tabs()`]. A Ctrl, Shift or
middle click on a link opens a tab too, but Chrome doesn't say from which
page: `expect_popup` doesn't see it, and its `opener_id()` is `None`.

[`Tab::expect_popup()`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.expect_popup
[`Tab::opener_id()`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.opener_id
[`Tab::target_id()`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.target_id
[`PopupExpectation::opened()`]: https://docs.rs/zendriver/latest/zendriver/struct.PopupExpectation.html#method.opened

## Iterating tabs

```rust,no_run
# async fn ex() -> zendriver::Result<()> {
# let browser = zendriver::Browser::builder().launch().await?;
for tab in browser.tabs().await {
    println!("tab {}: {}", tab.target_id(), tab.url().await?);
}
# Ok(()) }
```

[`Browser::tabs()`] returns a snapshot `Vec<Tab>` covering every
currently-registered tab, including:

- The main tab (the one Chrome opened with).
- On a browser from `connect()`, the tabs that were open when it
  connected (except Chrome's own pages, such as `chrome://newtab/`).
- Tabs you opened via `new_tab*`.
- Tabs that a page opened, by a link, a form or `window.open(...)`.

Order is unspecified — the registry is a `HashMap` keyed by
`sessionId`. Tabs that close concurrently disappear from the snapshot on
the next call.

[`Browser::tab_count()`] is the cheap len-read on the same registry —
prefer it over `browser.tabs().await.len()` when you only need the
count.

[`Browser::tabs()`]: https://docs.rs/zendriver/latest/zendriver/struct.Browser.html#method.tabs
[`Browser::tab_count()`]: https://docs.rs/zendriver/latest/zendriver/struct.Browser.html#method.tab_count

## Activating a tab

```rust,no_run
# async fn ex() -> zendriver::Result<()> {
# let browser = zendriver::Browser::builder().launch().await?;
# let tab = browser.new_tab().await?;
tab.activate().await?;
# Ok(()) }
```

[`Tab::activate()`] sends `Target.activateTarget`, which is what
"clicking the tab in Chrome's tab strip" does. The activated tab
becomes the visible tab in headed mode and the receiver of keyboard
focus events.

[`Tab::activate()`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.activate

### Gotcha: inactive tabs don't receive input events

Chrome serializes physical input (mouse moves, key presses) through
whichever tab currently has OS focus. CDP `Input.dispatchMouseEvent`
and `Input.dispatchKeyEvent` calls **route through the page's render
process directly**, so they *do* reach inactive tabs — clicks, typing,
and the realistic Bezier-mouse path all work without activating first.

But **events that flow back through the OS layer** — e.g. fullscreen
requests, clipboard reads, focus-trap behaviors that read
`document.hasFocus()` — observe the OS-level active tab. If you hit a
"works in active tab, breaks in background tab" issue, the cause is
almost always `document.hasFocus()` returning `false` or a feature
gated on `document.visibilityState`. (Under a stealth profile, such as
the default `native`, zendriver's focus emulation keeps every tab
visible and focused, so those two differ between tabs only under
`StealthProfile::off()`.)

The fix is to activate the tab before the input sequence:

```rust,no_run
# async fn ex() -> zendriver::Result<()> {
# let browser = zendriver::Browser::builder().launch().await?;
# let tab = browser.new_tab_at("https://example.com").await?;
tab.activate().await?;
let btn = tab.find().css("button#go").one().await?;
btn.click().await?;
# Ok(()) }
```

You can leave any of the *other* tabs inactive, and their handles keep
working. But `activate` brings the tab to the front of its window, so
the tab that was in front there becomes a background tab. On Linux,
that tab's page then sees its viewport as its window (see the
[concurrency note](#concurrency-note)).

Role queries (`find().role(..)`) depend on rendering too: they ask
Chrome's accessibility tree, which answers only while the page renders,
and a background tab renders only under focus emulation. So under
`StealthProfile::off()`, a role query in a background tab fails after
10 s with `ZendriverError::CdpTimeout` for `Accessibility.queryAXTree`;
activate the tab before the query.

## Closing tabs

```rust,no_run
# async fn ex() -> zendriver::Result<()> {
# let browser = zendriver::Browser::builder().launch().await?;
# let tab = browser.new_tab().await?;
tab.close().await?;
# Ok(()) }
```

[`Tab::close()`] consumes the [`Tab`] handle. When it returns, the tab isn't in
[`Browser::tabs()`] any more, unless Chrome takes more than 2 s to close it.
A clone of the closed tab fails on its next call, with
`ZendriverError::Transport(TransportError::SessionDetached)`.

Closing every tab does **not** close the browser. To shut down the
whole subprocess, call [`Browser::close()`] (see [Quickstart](./quickstart.md)).

[`Tab::close()`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.close
[`Browser::close()`]: https://docs.rs/zendriver/latest/zendriver/struct.Browser.html#method.close

## End-to-end example

This example opens three tabs at distinct URLs, prints each tab's URL +
title, then closes the whole browser (which tears down every tab):

```rust,no_run
{{#include ../../../crates/zendriver/examples/multi_tab.rs}}
```

Run it with:

```text
cargo run --example multi_tab -p zendriver
```

Expected output (target IDs vary):

```text
tab_count = 3
  [0] target=B... url=data:text/html,... title="B"
  [1] target=C... url=data:text/html,... title="C"
  [2] target=A... url=https://example.com/ title="Example Domain"
```

## Concurrency note

[`Tab`] is `Clone + Send + Sync`. You can spawn one worker per page and
drive them in parallel. Open each worker's page with
[`Browser::new_window()`], so that each page is in front of a window of
its own. That matters on Linux, where Chrome gives a background tab's
page its viewport as its window (`screenY` grows by the height of the toolbars, and
`outerHeight` shrinks to `innerHeight`), which a page in front never
sees: see "Background tabs" at [`Browser::new_tab()`].

[`Browser::new_window()`]: https://docs.rs/zendriver/latest/zendriver/struct.Browser.html#method.new_window

```rust,no_run
# async fn ex() -> zendriver::Result<()> {
# let browser = zendriver::Browser::builder().launch().await?;
let urls = ["https://example.com", "https://example.org", "https://example.net"];
let mut handles = Vec::new();
for u in urls {
    let tab = browser.new_window().await?;
    handles.push(tokio::spawn(async move {
        tab.goto(u).await?;
        tab.wait_for_load().await?;
        let title = tab.title().await?;
        Ok::<_, zendriver::ZendriverError>(title)
    }));
}
for h in handles {
    println!("{}", h.await.unwrap()?);
}
# Ok(()) }
```

The transport actor serializes CDP frames across the WebSocket, so the
underlying CDP traffic is sequenced — but every `await` point yields,
letting other tab workers make progress. The aggregate throughput is
limited by CDP RTT rather than your spawn count.
