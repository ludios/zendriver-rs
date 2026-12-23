//! Waiting for the tab that a page opens. The entry point is
//! [`Tab::expect_popup`].
//!
//! Chrome announces a new tab with a `Target.attachedToTarget` on the
//! browser's session, whose `openerId` is the target id of the tab that
//! opened it. It sends that before its reply to the mouse event that made the
//! page open the tab (in 180 of 180 clicks, with Chrome 159), so an
//! expectation knows of the tab as soon as the click has returned.
//!
//! [`Tab::expect_popup`]: crate::Tab::expect_popup

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Weak;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::StreamExt;
use futures::task::noop_waker_ref;
use zendriver_transport::{SessionEnd, SessionEvents, SessionHandle, TransportError};

use crate::browser::BrowserInner;
use crate::error::{Result, wait_ended};
use crate::tab::{SETUP_ANSWER_BUDGET, Tab};
use crate::wait_limits::WaitLimits;

/// What a [`PopupExpectation`] knows of the new tab.
enum State {
    /// The page hasn't opened one. The stream has the browser session's
    /// attaches and detaches since the expectation was created.
    Waiting(SessionEvents),
    /// The page has opened one.
    Opened {
        target_id: String,
        /// Resolves with the tab: see [`set_up_tab`].
        tab: Pin<Box<dyn Future<Output = Result<Tab>> + Send>>,
    },
    /// The stream has ended, for this reason, so the expectation can't learn
    /// of a new tab.
    Ended(SessionEnd),
}

/// Wait for the tab of the page target `target_id`, which has just opened, and
/// for the end of its setup, for at most [`SETUP_ANSWER_BUDGET`] after the tab is
/// registered. `session_id` is the session that auto-attach opened on the
/// target, and `events` has the attaches and detaches after that.
///
/// # Errors
///
/// Those of `BrowserInner::wait_for_tab` and [`Tab::await_setup`].
async fn set_up_tab(
    browser: Weak<BrowserInner>,
    mut events: SessionEvents,
    target_id: String,
    session_id: Option<String>,
) -> Result<Tab> {
    let Some(browser) = browser.upgrade() else {
        return Err(TransportError::Shutdown.into());
    };
    let tab = browser
        .wait_for_tab(&mut events, &target_id, session_id)
        .await?;
    tab.await_setup(SETUP_ANSWER_BUDGET).await?;
    Ok(tab)
}

/// Awaitable handle returned by [`Tab::expect_popup`]: resolves with the new
/// [`Tab`], or with an error listed at [`Tab::expect_popup`].
///
/// It subscribes when it is created, so it doesn't matter how long after that
/// the first `.await` comes.
///
/// [`Tab::expect_popup`]: crate::Tab::expect_popup
#[must_use = "does nothing unless awaited or asked"]
pub struct PopupExpectation {
    /// The target id of the tab whose page is to open one.
    opener_id: String,
    /// That tab's session, whose end is the end of the tab.
    session: SessionHandle,
    browser: Weak<BrowserInner>,
    state: State,
    limits: WaitLimits,
}

impl PopupExpectation {
    /// Wait for the next tab that the page of `opener` opens.
    pub(crate) fn new(opener: &Tab) -> Self {
        let session = opener.session();
        let events = BrowserInner::tab_setup_events(session.connection());
        // Asked after the subscription, whose events would tell of a later
        // end.
        let state = session.end().map_or(State::Waiting(events), State::Ended);
        Self {
            opener_id: opener.target_id().to_owned(),
            session: session.clone(),
            browser: opener.inner.browser.clone(),
            state,
            limits: WaitLimits::new(session, None),
        }
    }

    /// How long to wait for the page to open a tab, instead of 30 s. Call it
    /// before the first `.await`: the clock starts at the first poll, not when
    /// the expectation is created. Once the page has opened a tab, its setup
    /// has a budget of its own.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let tab = browser.main_tab();
    /// let export = tab.find().css("#export").one().await?;
    /// // The page opens the report once its server has written it.
    /// let popup = tab.expect_popup().timeout(Duration::from_secs(120));
    /// export.click().await?;
    /// let report = popup.await?;
    /// # Ok(()) }
    /// ```
    pub fn timeout(mut self, dur: Duration) -> Self {
        self.limits.set_timeout(dur);
        self
    }

    /// The [`Tab::target_id`](crate::Tab::target_id) of the new tab if the
    /// page has opened one already. Doesn't wait.
    ///
    /// Chrome tells of a tab that a click opens before it answers the click.
    /// So once the click has returned, `None` means that it opened none, or
    /// that the page's script opens one later (from a timer, say, or when a
    /// request of its own has finished). The script of a `javascript:` link
    /// also runs only after the click.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn ex() -> zendriver::Result<()> {
    /// # let browser = zendriver::Browser::builder().launch().await?;
    /// # let mut tab = browser.main_tab();
    /// let link = tab.find().css("a").one().await?;
    /// let mut popup = tab.expect_popup();
    /// link.click().await?;
    /// if popup.opened().is_some() {
    ///     tab = popup.await?;
    /// }
    /// # Ok(()) }
    /// ```
    pub fn opened(&mut self) -> Option<&str> {
        // Takes the events that are there already.
        let _ = self.poll_opened(&mut Context::from_waker(noop_waker_ref()));
        match &self.state {
            State::Opened { target_id, .. } => Some(target_id),
            State::Waiting(_) | State::Ended(_) => None,
        }
    }

    /// Ready once the page has opened a tab, or can't any more.
    fn poll_opened(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while let State::Waiting(events) = &mut self.state {
            // Unconstrained, because a task that has used up its tokio budget
            // would be told `Pending` although an event is there.
            let next = std::pin::pin!(tokio::task::unconstrained(events.next()));
            let event = std::task::ready!(next.poll(cx));
            let event = match event {
                Some(Ok(event)) => event,
                Some(Err(end)) => {
                    self.state = State::Ended(end);
                    break;
                }
                None => {
                    self.state = State::Ended(SessionEnd::Shutdown);
                    break;
                }
            };
            let params = &event.params;
            let session_id = params["sessionId"].as_str();
            if event.method == "Target.detachedFromTarget" {
                if session_id == self.session.session_id() {
                    self.state = State::Ended(SessionEnd::Detached);
                }
                continue;
            }
            let target = &params["targetInfo"];
            if target["type"] != "page" || target["openerId"] != self.opener_id.as_str() {
                continue;
            }
            let Some(target_id) = target["targetId"].as_str() else {
                continue;
            };
            let target_id = target_id.to_owned();
            let session_id = session_id.map(str::to_owned);
            // The later events tell whether the new tab's session ends.
            let State::Waiting(events) =
                std::mem::replace(&mut self.state, State::Ended(SessionEnd::Shutdown))
            else {
                unreachable!("the state was Waiting above")
            };
            let tab = set_up_tab(self.browser.clone(), events, target_id.clone(), session_id);
            self.state = State::Opened {
                target_id,
                tab: Box::pin(tab),
            };
        }
        Poll::Ready(())
    }
}

impl fmt::Debug for PopupExpectation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PopupExpectation")
            .field("timeout", &self.limits.timeout())
            .finish_non_exhaustive()
    }
}

impl Future for PopupExpectation {
    type Output = Result<Tab>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let _ = this.poll_opened(cx);
        match &mut this.state {
            State::Waiting(_) => {
                // An open dialog holds the page up, so it can't open a tab.
                if let Poll::Ready(open) = this.limits.poll_dialog(cx) {
                    return Poll::Ready(Err(open));
                }
                this.limits.poll_timeout(cx).map(Err)
            }
            State::Opened { tab, .. } => tab.as_mut().poll(cx),
            State::Ended(end) => Poll::Ready(Err(wait_ended(*end, "a new tab"))),
        }
    }
}
