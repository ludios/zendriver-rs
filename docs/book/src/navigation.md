# Waiting for navigation

Three waits cover the ways a tab gets to a page. Which one to use depends
on who starts the navigation.

| The navigation is started by | Wait with |
|---|---|
| zendriver: `goto`, `back`, `forward`, `reload`, `new_tab_at` | [`wait_for_load`], right after the call |
| the page: a click, a key press, a script | [`expect_navigation`], created **before** the action |
| anything, when you know the destination | [`wait_for_url`], called before or after the action |

## `wait_for_load`

`goto` arms a load tracker before it sends `Page.navigate`, so the next
`wait_for_load` waits for that navigation, or for one that began after it.
With no navigation armed, it waits only for the current document to finish
loading. A navigation that a click or an Enter starts leaves the old
document in place until the new one commits, so `wait_for_load` right after
the click may return at once, on the old page.

## `expect_navigation`

Create the expectation before the action, and await it after. It
subscribes to the main frame's events when it is created, so the navigation
cannot slip past, however fast it is:

```rust,ignore
let input = tab.find().css("input[name=q]").one().await?;
input.type_text("zendriver").await?;
let navigation = tab.expect_navigation();
input.press(Key::Special(SpecialKey::Enter)).await?;
let reached = navigation.await?;
println!("the results are at {}", reached.url);
```

It resolves after the next navigation of the main frame has committed and,
if that navigation brought a new document, after that document has loaded.
A navigation that stays in the document (a fragment change, or
`history.pushState`) resolves it at once. The [`Navigation`] it resolves
with carries the URL reached, and `same_document`, which tells the two
cases apart. Any navigation counts, even one to the same URL, such as a
form that posts back to its own page, and even one the action didn't
cause: arm it right before the action. A navigation that fails, so that
Chrome shows its error page, is an error, as a failed `goto` is.

## `wait_for_url`

Wait until the tab is at a URL matching a pattern, and the page there has
loaded. A `&str` matches every URL that contains it; a `regex::Regex`
matches by regex, so anchor one for an exact URL:

```rust,ignore
tab.find().css("#login").one().await?.click().await?;
// Through the identity provider and back; a human may be typing.
let home = tab
    .wait_for_url(Regex::new(r"^https://app\.example\.com/$")?)
    .timeout(Duration::from_secs(300))
    .await?;
```

Being at a URL is a state, so this one is safe to call after the action, as
long as the tab stays at the destination (a matching page that the tab
leaves again before the call is missed). If the tab is already there, the
wait ends as soon as that page has loaded (at once, if it has). Pages at
other URLs on the way, such as a login's bounce through another site, don't
end it. A navigation to a matching URL that fails, so that Chrome shows its
error page, is an error. Mind a pattern that the page you start from also
matches: the wait ends there at once.

The wait asks the page itself where it is (`location.href`) and whether it
has loaded (`document.readyState`), rather than Chrome's `Target` domain,
which reports a navigation's URL while it is still pending.

## Timeouts and ends

Both waits give up after 30 s unless `.timeout(duration)` says otherwise;
the clock starts at the first `.await`. A wait gets the main frame's events
in order and without gaps. Closing the tab, Chrome exiting, or a
`Browser::reconnect` that moves the tab's connection to a new socket ends a
wait with a `Navigation` error. If a wait's events pile up unread until its
queue overflows (4,096 of them), `expect_navigation` fails with
`EventStreamIncomplete`, since the navigation may have happened unseen;
`wait_for_url` asks the page where it is and keeps waiting, and then
reports `same_document` as `false`. A JavaScript dialog that nobody expects
holds the page up, so a wait fails with `DialogOpen` when one opens; answer
it ([Dialogs](./expect.md#dialogs)) and wait again (for that, await the
`expect_navigation` handle by `&mut` reference).

## In the MCP server

`browser_wait_for_url` is `wait_for_url` with `url_substr` or `url_regex`,
and `timeout_ms`. `browser_click` and `browser_press` take
`wait_for_navigation: true` (and `navigation_timeout_ms`), which arms
`expect_navigation` before the action, so the reply comes once the page
that the next navigation led to has loaded; a `pushState` or fragment
change ends that wait at once, on the same page. If the page opens a tab
instead, the reply comes once that tab has loaded, and the result's
`opened_tab` describes the tab. (If this tab goes to another page as well, the
wait is for that page.) A JavaScript dialog ends the wait too: the result's `dialog`
describes the dialog, or `opened_tab.dialog` if the new tab shows it, to which
you switch first with `browser_tab_switch`. If the answer that you give it
with `browser_handle_dialog` lets the navigation go on, `browser_wait_for_url`
waits for the rest.

[`wait_for_load`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.wait_for_load
[`expect_navigation`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.expect_navigation
[`wait_for_url`]: https://docs.rs/zendriver/latest/zendriver/struct.Tab.html#method.wait_for_url
[`Navigation`]: https://docs.rs/zendriver/latest/zendriver/struct.Navigation.html
