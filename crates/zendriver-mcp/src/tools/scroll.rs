//! Page-scroll tool — `browser_scroll`.
//!
//! Wraps [`zendriver::Tab::scroll_with`]. The lib's [`ScrollOptions`] follows
//! the inverted CDP gesture convention (a *negative* `yDistance` scrolls the
//! page down); this tool exposes intuitive screen axes (`+dy` = down, `+dx` =
//! right) and negates both before dispatch, so the wire API reads naturally.
//! Its `x` / `y` are [`ScrollOptions::at`].

use std::sync::Arc;

use rmcp::ErrorData;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zendriver::ScrollOptions;

use crate::errors::{McpServerError, map_error};
use crate::state::SessionState;
use crate::tools::common::{current_tab, page_snapshot};

/// Input for `browser_scroll`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageScrollInput {
    /// Horizontal scroll distance in CSS pixels. Positive scrolls the view
    /// right; negative scrolls left. Default `0`.
    #[serde(default)]
    pub dx: f64,
    /// Vertical scroll distance in CSS pixels. Positive scrolls the view
    /// **down** the page; negative scrolls up. Default `0`.
    #[serde(default)]
    pub dy: f64,
    /// Optional gesture speed in pixels/second. Omitted → Chrome's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<i64>,
    /// X of the viewport point, in CSS pixels, where the gesture is made;
    /// give it together with `y`. The point decides what is scrolled, as for
    /// a mouse wheel there: the innermost element under it that can still
    /// scroll that way, or else the page. Both omitted → the point
    /// `(100, 100)`. Chrome refuses a point outside the viewport, which an
    /// element's bbox center may be when the bbox is partly out of view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    /// Y of the viewport point, in CSS pixels, where the gesture is made;
    /// give it together with `x`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    /// When `true`, include the trimmed page HTML in the response.
    #[serde(default)]
    pub return_snapshot: bool,
}

/// Output of `browser_scroll`: the page scroll offset after the gesture. A
/// gesture that scrolled an element rather than the page leaves it unchanged.
#[derive(Debug, Serialize, JsonSchema)]
pub struct PageScrollOutput {
    /// `window.scrollX` after the gesture.
    pub scroll_x: f64,
    /// `window.scrollY` after the gesture.
    pub scroll_y: f64,
    /// Trimmed rendered HTML, populated only when `return_snapshot: true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

/// Scroll by a signed pixel distance (intuitive axes: `+dy` = down, `+dx` =
/// right), with the gesture at the input's point, then report the page's
/// resulting scroll offset.
///
/// Returns an invalid-params error if only one of `x` and `y` is given.
pub async fn scroll(
    state: Arc<Mutex<SessionState>>,
    input: PageScrollInput,
) -> Result<PageScrollOutput, ErrorData> {
    let at = match (input.x, input.y) {
        (Some(x), Some(y)) => Some((x, y)),
        (None, None) => None,
        _ => {
            return Err(ErrorData::invalid_params(
                "`x` and `y` must be given together".to_string(),
                None,
            ));
        }
    };
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    tab.scroll_with(ScrollOptions {
        dx: -input.dx,
        dy: -input.dy,
        speed: input.speed,
        at,
    })
    .await
    .map_err(|e| map_error(McpServerError::from(e)))?;
    let (scroll_x, scroll_y): (f64, f64) = tab
        .evaluate_main("[window.scrollX, window.scrollY]")
        .await
        .map_err(|e| map_error(McpServerError::from(e)))?;
    let snapshot = if input.return_snapshot {
        Some(page_snapshot(&tab).await?)
    } else {
        None
    };
    Ok(PageScrollOutput {
        scroll_x,
        scroll_y,
        snapshot,
    })
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scroll_with_no_browser_errors() {
        let state = Arc::new(Mutex::new(SessionState::new()));
        let err = scroll(
            state,
            PageScrollInput {
                dx: 0.0,
                dy: 500.0,
                speed: None,
                x: None,
                y: None,
                return_snapshot: false,
            },
        )
        .await
        .expect_err("expected BrowserNotOpen");
        assert!(err.message.contains("Browser not open"));
    }

    /// The pairing is checked before the browser is needed, so an agent
    /// learns of its mistake even without one.
    #[tokio::test]
    async fn scroll_with_only_one_coordinate_errors() {
        for (x, y) in [(Some(10.0), None), (None, Some(10.0))] {
            let state = Arc::new(Mutex::new(SessionState::new()));
            let err = scroll(
                state,
                PageScrollInput {
                    dx: 0.0,
                    dy: 500.0,
                    speed: None,
                    x,
                    y,
                    return_snapshot: false,
                },
            )
            .await
            .expect_err("expected an invalid-params error");
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(err.message.contains("given together"), "{}", err.message);
        }
    }
}
