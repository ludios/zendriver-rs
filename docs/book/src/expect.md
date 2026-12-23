# Expect()

The `expect` Cargo feature ports Playwright's "pre-register then await"
pattern to zendriver-rs. Instead of polling for an event after triggering
it (which races against the response coming back faster than your
subscription registers), you register an expectation **before** the
action and await the returned `Future` afterwards. The subscriber is live
by the time `expect_*` returns, so the event cannot slip past.

`expect_navigation`, which waits for the next navigation of the page (armed
just before the click or key press that is to start it), follows the same
pattern but doesn't need the feature: see
[Waiting for navigation](./navigation.md). So does `expect_popup`, which
waits for the tab that a click opens: see
[Tabs that a page opens](./multi-tab.md#tabs-that-a-page-opens).

Enable it in `Cargo.toml`:

```toml
[dependencies]
zendriver = { version = "0.1", features = ["expect"] }
```

Five entry points on [`Tab`]:

| Method | CDP event | Returns |
|--------|-----------|---------|
| [`expect_request`] | `Network.requestWillBeSent` | [`RequestExpectation`] → [`MatchedRequest`] |
| [`expect_response`] | `Network.responseReceived` | [`ResponseExpectation`] → [`MatchedResponse`] |
| [`expect_dialog`] | `Page.javascriptDialogOpening` | [`DialogExpectation`] → [`Dialog`] |
| [`expect_download`] | `Page.downloadWillBegin` + progress | [`DownloadExpectation`] → [`MatchedDownload`] |
| [`expect_file_chooser`] | `Page.fileChooserOpened` | [`FileChooserExpectation`] → [`MatchedFileChooser`] |

[`Tab`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html
[`expect_request`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.expect_request
[`expect_response`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.expect_response
[`expect_dialog`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.expect_dialog
[`expect_download`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.expect_download
[`expect_file_chooser`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.expect_file_chooser
[`RequestExpectation`]: https://docs.rs/zendriver/latest/zendriver/struct.RequestExpectation.html
[`MatchedRequest`]: https://docs.rs/zendriver/latest/zendriver/struct.MatchedRequest.html
[`ResponseExpectation`]: https://docs.rs/zendriver/latest/zendriver/struct.ResponseExpectation.html
[`MatchedResponse`]: https://docs.rs/zendriver/latest/zendriver/struct.MatchedResponse.html
[`DialogExpectation`]: https://docs.rs/zendriver/latest/zendriver/struct.DialogExpectation.html
[`Dialog`]: https://docs.rs/zendriver/latest/zendriver/struct.Dialog.html
[`DownloadExpectation`]: https://docs.rs/zendriver/latest/zendriver/struct.DownloadExpectation.html
[`MatchedDownload`]: https://docs.rs/zendriver/latest/zendriver/struct.MatchedDownload.html
[`FileChooserExpectation`]: https://docs.rs/zendriver/latest/zendriver/struct.FileChooserExpectation.html
[`MatchedFileChooser`]: https://docs.rs/zendriver/latest/zendriver/struct.MatchedFileChooser.html

## The race-free pattern

Naive polling races the network:

```rust,ignore
// WRONG — the click can fire the request and Chrome can return the
// response before our subscriber registers. We then poll forever.
go.click().await?;
let resp = wait_for_response("*/login").await?;  // race!
```

The correct flow pre-registers, then triggers:

```rust,ignore
// RIGHT — the oneshot subscription is live by the time expect_response
// returns. The request cannot complete before we're listening.
let expectation = tab.expect_response("*/login");
go.click().await?;
let resp = expectation.await?;  // safe
```

`expect_response` is sync — it spawns the subscriber task internally and
returns the awaitable handle synchronously, so any event Chrome emits
between the spawn point and the trigger action is captured.

## URL matching

`expect_request` and `expect_response` take any value that implements
`Into<UrlMatcher>`:

- `&str` / `String` — substring match (URL contains the needle).
- [`regex::Regex`] — full regex via `is_match`.

```rust,ignore
use regex::Regex;

let exp1 = tab.expect_response("/api/users");  // substring
let exp2 = tab.expect_response(Regex::new(r"^https://.*\.example\.com/v\d+/").unwrap());
```

`expect_dialog`, `expect_download`, and `expect_file_chooser` take no
matcher — they fire on the first event of their kind. If you need to
filter further, inspect the matched event in your code after `.await?`.

[`regex::Regex`]: https://docs.rs/regex/latest/regex/struct.Regex.html

## Full example: login response

This example renders a tiny form via `data:` URL, registers a response
expectation against `*/login`, clicks submit, and asserts the URL +
status:

```rust,no_run
{{#include ../../../crates/zendriver/examples/expect_login_response.rs}}
```

Three things worth noting:

1. The expectation is constructed **before** the click. Reversing those
   two lines reintroduces the race.
2. The `.timeout(Duration::from_secs(10))` overrides the default 30 s
   outer timeout. Use a tighter budget when you expect a fast local
   response — saves you 30 s of waiting on a test that's quietly broken.
3. `expectation.await?` resolves on the first match. If you need to
   collect every matching request over a window, use a `Stream` (build
   one via repeated `expect_request` calls or fall back to the
   interception API's `subscribe`).

## Dialogs

A page that calls `alert()`, `confirm()` or `prompt()` stands still until
the dialog is answered. (Handling it doesn't take a cargo feature.) The click
that opens the dialog returns, and [`Tab::dialog`] then returns the dialog:

```rust,ignore
tab.find().css("#delete").one().await?.click().await?;

if let Some(dialog) = tab.dialog() {
    println!("{}: {}", dialog.dialog_type, dialog.message);
    dialog.accept(None).await?;
}
```

[`Dialog::accept`] presses OK: `accept(Some("text".into()))` enters the text in
a `prompt()` first, and `accept(None)` keeps the text that the page prefilled
the prompt with. [`Dialog::dismiss`] presses Cancel.

While a dialog is open that nobody expects, a call that needs the page, such as
`find`, `click` or `evaluate`, doesn't hang: it fails at once with
[`ZendriverError::DialogOpen`], which carries the dialog's type and message. So
does such a call that was already waiting for the page when the dialog opened,
for example `tab.evaluate_main("confirm('Sure?')")`; Chrome then carries it out
to its end once the dialog is answered. So answer the dialog, and look at the
page before you repeat a call that changes something. Or leave the page: `goto`
and `reload` still work, and Chrome dismisses the dialog.

The exception is the `beforeunload` dialog, "Leave site?". If nobody expects
it, zendriver accepts it, so that the navigation goes on.

With the `expect` feature, `expect_dialog` promises that you will answer the
next dialog, whatever its type. Until you do, the tab's other calls wait
instead of failing. A script that opens a dialog itself can then return its
value, provided that the dialog is answered while the script's call is
pending:

```rust,ignore
let expected = tab.expect_dialog();
let answer = async { expected.await?.accept(None).await };
let (sure, ()) =
    tokio::try_join!(tab.evaluate_main::<bool>("confirm('Sure?')"), answer)?;
```

Two limits, both of which can make a call wait for as long as its timeout
allows: a dialog also freezes the other tabs that share the page's renderer
process, such as a popup that the page opened, and zendriver doesn't notice
that a call on such a tab is waiting for a dialog elsewhere. And a dialog that
was open before zendriver attached to the tab isn't seen.

[`Tab::dialog`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.dialog
[`Dialog::accept`]: https://docs.rs/zendriver/latest/zendriver/struct.Dialog.html#method.accept
[`Dialog::dismiss`]: https://docs.rs/zendriver/latest/zendriver/struct.Dialog.html#method.dismiss
[`ZendriverError::DialogOpen`]: https://docs.rs/zendriver/latest/zendriver/enum.ZendriverError.html#variant.DialogOpen

## Downloads

A download outlives its tab in Chrome, so zendriver follows it at browser
scope: the `MatchedDownload` that `expect_download` resolves with stays
usable after its tab closes, and `wait` / `save_to` wait for the download
to end, however long it takes.

```rust,ignore
let dl = tab.expect_download().await?;

let link = tab.find().css("a[download]").one().await?;
link.click().await?;

let matched = dl.await?;

// Closing the tab doesn't stop the download.
tab.close().await?;

// Wait for completion, then copy the file to a stable path:
matched.save_to("/tmp/result.pdf").await?;
```

`expect_download` matches the tab's own `Page.downloadWillBegin`, which
Chrome sends to the tab whose frame (or same-process subframe) started
the download. A download in a tab that Chrome opened for it (a
`target=_blank` link to a file) isn't the opener's.

Where the file goes depends on the tab's browser context, since Chrome
keeps one download setting per context:

- If zendriver hasn't set where the context's downloads go, the first
  `expect_download` sends them, from then on, into zendriver's staging
  directory (one per browser), each named by Chrome's CDP `guid`. The
  directory is deleted once the `Browser` and every `MatchedDownload`
  from it are dropped, so call `save_to` to keep a file. On a Chrome you
  `connect`ed to, this takes the downloads of every tab in the context,
  including ones a person uses, until zendriver disconnects; use a
  `BrowserContext` to keep them apart.
- If `set_download_path` (on the tab or the browser) or
  `BrowserBuilder::downloads_dir` chose a directory, `expect_download`
  leaves the setting alone: the file goes there under Chrome's name, and
  the `MatchedDownload` finds it only on Chrome 138 or later, which
  reports where a completed file is.

`MatchedDownload::path()` doesn't wait: it is `None` until the transfer
completes. If zendriver may have missed how a download ended (it fell
behind the browser's events, or the browser's connection ended or was
replaced), the download's state is `DownloadProgressState::Unknown`, and
`wait` / `save_to` fail with `EventStreamIncomplete`.

## File pickers

[`Element::upload_files`](https://docs.rs/zendriver/latest/zendriver/struct.Element.html#method.upload_files)
dispatches `DOM.setFileInputFiles` straight at a direct
`<input type="file">`'s backend node — but it can't reach a button or
label that opens the picker *indirectly* (a JS handler that calls
`hiddenInput.click()`, or any custom upload widget). `expect_file_chooser`
covers that case: it intercepts `Page.fileChooserOpened` via
`Page.setInterceptFileChooserDialog`, so it answers the picker regardless
of what triggered it — a hidden input, a visible one, or a custom widget
that ultimately opens a native `<input type="file">` chooser.

```rust,ignore
let fc = tab.expect_file_chooser(&["/tmp/photo.jpg"]).await?;

let button = tab.find().css("#upload-btn").one().await?;
button.click().await?; // opens the picker via a hidden input

let matched = fc.await?;
println!("chooser mode: {:?}", matched.mode); // SelectSingle / SelectMultiple
```

Unlike the other four, `expect_file_chooser` is `async`: it must await
`Page.setInterceptFileChooserDialog { enabled: true }` reaching Chrome
before returning, or the trigger click could race Chrome into showing the
real OS dialog instead of firing the intercept event — the same reason
`expect_download` is `async` for its own `Browser.setDownloadBehavior`
setup call. It's also the only *active* expectation: matching doesn't
just hand back data, it dispatches `DOM.setFileInputFiles` with the paths
you passed to `expect_file_chooser(...)` and disables the intercept
before resolving — there's nothing left to drive on the returned
`MatchedFileChooser`.

If the expectation is dropped before a chooser opens (timeout, early
return, panic unwind), the intercept is disabled best-effort so a later
real file dialog isn't silently swallowed.

## Timeout semantics

All five expectations default to 30 s. Override per-call:

```rust,ignore
use std::time::Duration;

let exp = tab.expect_request("/api/")
    .timeout(Duration::from_secs(5));
```

On timeout the future resolves to
[`ZendriverError::Timeout`](https://docs.rs/zendriver/latest/zendriver/enum.ZendriverError.html#variant.Timeout).
The subscriber task is canceled before the error returns, so there's no
leaked listener.

If the connection to Chrome drops, reconnects, or is shut down, or the tab
closes, while an expectation is waiting, or the expectation falls so far
behind its events that their queue overflows (4,096 of them unread), the
future instead resolves to
[`ZendriverError::EventStreamIncomplete`](https://docs.rs/zendriver/latest/zendriver/enum.ZendriverError.html#variant.EventStreamIncomplete)
— distinct from `Timeout` because the awaited event may in fact have fired,
but the delivery gap means it can no longer be confirmed either way. Treat it
as "re-establish and re-wait" (unless you closed the tab or browser
yourself), not as "it didn't happen".

An expectation's queue holds only the awaited method's events of its own
tab, so traffic of other methods or other tabs never fills it.

## When to use which

- **`expect_response`** — confirm an API call returned (covers status +
  body). The most common one in tests.
- **`expect_request`** — assert *what* a page sent (headers, body,
  method). Useful for verifying CSRF tokens, auth bearer formats.
- **`expect_dialog`** — answer a dialog that you know is coming, above all
  one that your own `evaluate` opens, or cancel a `beforeunload`. For a
  dialog that may or may not come, `Tab::dialog` after the action is enough.
- **`expect_download`** — capture file downloads end-to-end; replaces
  the headless-Chrome "downloads vanish silently" footgun.
- **`expect_file_chooser`** — feed files into a button/label-triggered
  picker; reach for `Element::upload_files` instead when the target is a
  direct `<input type="file">` (no CDP intercept round-trip needed).

For continuous capture (every request matching a pattern, not just the
first), drop into [`Interception`](./interception.md)'s `subscribe()`
path instead.
