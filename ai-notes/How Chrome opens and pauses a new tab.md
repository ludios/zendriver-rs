# How Chrome opens and pauses a new tab

Measured on 2026-12-23 with Chrome 159, headless, unless it says otherwise. The scripts are `cdp-link-tab-*.mjs`, `cdp-popup-info.mjs` and `modifier-click-leak.rs` in `../zd-agent-eval/` (outside git). The code that relies on this: `handle_target_attached` in `crates/zendriver-transport/src/actor.rs`, and `crates/zendriver/src/popup.rs`.

Three kinds of tab, by `Target.attachedToTarget` (always with `waitingForDebugger: true`):

- **The page can reach it** (`openerId`, `canAccessOpener: true`: `window.open`, `rel=opener`). Chrome answers every command while the tab is paused. The opener's `window.open()` doesn't return until `Runtime.runIfWaitingForDebugger`: the renderer waits in a nested message loop (`ClientMessageLoopAdapter::RunForPageWait` in `web_dev_tools_agent_impl.cc`), which neither a detach nor `Target.closeTarget` ends. So release such a tab always, also one that you close.
- **The page can't reach it** (`openerId`, `canAccessOpener: false`: a `target=_blank` link or form, `noopener`). Chrome answers most commands (`Page.enable`, `Network.enable`, `Emulation.*`, `Runtime.evaluate`) only after the release, once the site has responded; `Fetch.enable` and `Target.setAutoAttach` at once. Commands sent before the release still take effect before the page's first script, in about 1000 of 1000 runs: `DevToolsSession::AttachToAgent` sends the unanswered ones again to the new page's agent. A refused one doesn't keep the script from running.
- **From a Ctrl, Shift or middle click** (without `openerId`). It isn't really paused: its first request goes out before the attach event. See TODO.md, under "Stealth".

Other facts:

- The attach event comes before the reply to the input event that opened the tab: 180 of 180 clicks, 100 of 100 taps, 100 of 100 Enter presses. That is why `PopupExpectation::opened` doesn't wait. A `javascript:` link is the exception: Chrome runs its script in a later task, so the event comes some 5 ms after the reply.
- While a navigation of the main frame waits for the site's response, in any tab, Chrome doesn't answer the commands that the page's process handles (`Runtime.evaluate`, `DOM.*`, `Page.enable`): `RenderFrameDevToolsAgentHost` calls `SuspendSendingMessagesToAgent` until the navigation commits. The browser process still answers its own (`Page.navigate`, `Page.captureScreenshot`, `Target.*`). So reading `document.readyState` in a new tab can't mistake the blank document for the page, and `Tab::goto` mustn't wait for `Page.enable`.
- The page that opened the tab may go on to something of its own: `<a href="#" onclick="window.open(…)">` is the common case. Chrome sends `Page.frameStartedLoading` and `Page.frameStoppedLoading` for a fragment, for `pushState` and for a download too, but `Page.frameNavigated` only for a new document.
- An `alert` in the opener also freezes the new tab if the two share a renderer process.
- Once a page has opened two tabs, Chrome takes 1 s instead of 16 ms to answer each mouse move in it, so a click there takes about 10 s. See 5c in TODO.top.md.
- `window.open('')` followed by `w.location = url` is two loads: `about:blank` starts and stops loading first.
- A tab in which a download starts stops loading after 1 to 45 ms, and closes 10 to 25 ms after that. `<a download target=_blank>` doesn't open a tab.
- Prerendering stays off with flat sessions from the browser's session (`HasSessionsWithoutTabTargetSupport`), by Chromium's source.
