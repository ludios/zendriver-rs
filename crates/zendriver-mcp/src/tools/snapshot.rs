//! Snapshot tools — `browser_html`, `browser_screenshot`.
//!
//! These are the two "see the page" tools for v0. The accessibility-tree
//! variant (`browser_snapshot`) was dropped — zendriver has no native AX
//! API and the lift to derive one wasn't worth the surface area. Trimmed
//! HTML covers the same "show me page structure" need; a screenshot covers
//! the "show me what it looks like" need.
//!
//! ## Image return shape
//!
//! `browser_screenshot` returns a raw [`rmcp::model::CallToolResult`]
//! rather than a typed wrapper. The inline `ContentBlock::image` block is the
//! affordance MCP clients use to surface images to the model — wrapping
//! the bytes in a JSON struct would force clients to do base64 decoding
//! themselves and lose the multimodal hook entirely. The optional
//! `structured_content` slot still carries `{ saved_path?, format,
//! byte_len }` so callers that only want metadata can ignore the image.
//!
//! ## Selector + frame_id mutual exclusion (`browser_html`)
//!
//! When both are supplied, we return an error. The Selector's own
//! `frame_id` field already covers cross-frame element lookups; the
//! tool-level `frame_id` is for *frame-document* HTML, not element HTML.
//! Allowing both would force a choice between "selector inside that
//! frame" (already expressible via `Selector { frame_id, css, .. }`) and
//! "full frame document HTML" — keeping them split avoids the ambiguity.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

use crate::errors::McpServerError;
use crate::selectors::Selector;
use crate::snapshot::html_trim;
use crate::state::SessionState;
use crate::tools::common::{current_tab, lookup_frame};
use crate::tools::find::resolve;

// ---------- browser_html --------------------------------------------------

/// Input for `browser_html`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HtmlInput {
    /// When set, returns `el.innerHTML` (or `el.outerHTML` if `outer`) for the
    /// matched element. Mutually exclusive with the tool-level `frame_id` —
    /// use the selector's own `frame_id` to scope the lookup to a sub-frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Selector>,
    /// With `selector`, return `outerHTML` (the element's own tag included)
    /// instead of `innerHTML`. Ignored without a selector. Default `false`.
    #[serde(default)]
    pub outer: bool,
    /// Trim the result: strip comments and `<script>` / `<style>` blocks +
    /// collapse whitespace. Default `true`. Pass `false` for byte-exact output.
    #[serde(default = "default_true")]
    pub trim: bool,
    /// The most characters of HTML to return. Default 40000. Longer HTML is
    /// cut there, and a note after the cut says how many characters are
    /// missing; with `trim: false` it is an error instead. This bounds only
    /// the reply: the whole HTML is still read from Chrome.
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    /// Return the *frame's* document HTML rather than the tab's main frame.
    /// Mutually exclusive with `selector`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
}

const fn default_true() -> bool {
    true
}

/// Claude Code doesn't show a model a tool's text of more than 50,000
/// characters or 25,000 tokens, but saves it to a file
/// (<https://code.claude.com/docs/en/mcp>). This stays below the first, with
/// room for the note after the cut, and for most markup below the second.
const fn default_max_chars() -> usize {
    40_000
}

/// Hold `html`, the trimmed or exact HTML that `input` asked for, to
/// `input.max_chars`. Trimmed HTML that is longer is cut, and ends with a note
/// that counts what is missing. Exact HTML that is longer is an error, because
/// a caller may parse it.
fn limit(mut html: String, input: &HtmlInput) -> Result<String, McpServerError> {
    let max_chars = input.max_chars;
    let Some((cut, _)) = html.char_indices().nth(max_chars) else {
        return Ok(html);
    };
    let total = html.chars().count();
    let advice = "Pass a larger `max_chars`, or a `selector` for one part (for a part of a frame, put the `frame_id` in the selector). For the text without the markup, use `browser_evaluate` with `document.body.innerText`, and the `frame_id` if you passed one.";
    if !input.trim {
        return Err(McpServerError::InvalidInput(format!(
            "The HTML has {total} characters, more than `max_chars` ({max_chars}), and `trim: false` returns it whole or not at all. {advice}"
        )));
    }
    html.truncate(cut);
    let omitted = total - max_chars;
    html.push_str(&format!(
        "\n\n[{omitted} of {total} characters left out here. {advice}]"
    ));
    Ok(html)
}

/// Return the current page's HTML.
///
/// Resolution order:
/// 1. Both `selector` and `frame_id` set → an error.
/// 2. `selector` set → `el.innerHTML` of the matched element.
/// 3. `frame_id` set → that frame's `document.documentElement.outerHTML`.
/// 4. Neither set → the main frame's HTML.
///
/// The result is held to `max_chars`; see [`HtmlInput::max_chars`].
///
/// Returns a plain `String`; rmcp auto-wraps as a `text` content block.
pub async fn html(
    state: Arc<Mutex<SessionState>>,
    input: HtmlInput,
) -> Result<String, McpServerError> {
    if input.selector.is_some() && input.frame_id.is_some() {
        return Err(McpServerError::InvalidInput(
            "`selector` and `frame_id` are mutually exclusive — use the selector's own `frame_id` field to scope element lookup to a sub-frame."
                .into(),
        ));
    }
    let s = state.lock().await;
    let tab = current_tab(&s).await?;
    // Reading the HTML can wait for a new page to arrive.
    drop(s);

    let raw = if let Some(sel) = input.selector.as_ref() {
        let el = resolve(&tab, sel).await?;
        if input.outer {
            el.outer_html().await?
        } else {
            el.inner_html().await?
        }
    } else if let Some(fid) = input.frame_id.as_deref() {
        let frame = lookup_frame(&tab, fid).await?;
        frame.content().await?
    } else {
        let frame = tab.main_frame().await?;
        frame.content().await?
    };

    let html = if input.trim {
        html_trim::trim(&raw)
    } else {
        raw
    };
    limit(html, &input)
}

// ---------- browser_screenshot --------------------------------------------

/// Image format choice for `browser_screenshot`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ImgFormat {
    /// Lossless PNG (default). Chrome ignores `quality` here.
    Png,
    /// JPEG; pair with `quality` (1..=100) to control compression.
    Jpeg,
    /// WebP; smaller than JPEG at similar visual fidelity.
    Webp,
}

const fn default_format() -> ImgFormat {
    ImgFormat::Png
}

impl ImgFormat {
    /// Mime type for this format — fed into the `ContentBlock::image` block.
    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }
    /// Wire string used in structured-content output.
    fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }
}

/// Input for `browser_screenshot`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotInput {
    /// Output format. Default PNG.
    #[serde(default = "default_format")]
    pub format: ImgFormat,
    /// `true` → capture the full scrollable document (issues
    /// `Page.getLayoutMetrics` first to size the clip). Default `false`
    /// (viewport-sized).
    #[serde(default)]
    pub full_page: bool,
    /// When set, clip the screenshot to the element's bounding box (after
    /// resolving the selector). Mutually compatible with all formats;
    /// overrides `full_page`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Selector>,
    /// `true` → transparent background. PNG / WebP only (JPEG has no
    /// alpha channel; Chrome silently ignores the flag).
    #[serde(default)]
    pub omit_background: bool,
    /// JPEG compression quality (1..=100). Ignored on PNG / WebP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u8>,
    /// When set, also write the raw bytes to this path on the host running
    /// the MCP server. The inline image block is still returned regardless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_path: Option<String>,
}

/// Capture a screenshot of the current tab.
///
/// Returns a [`CallToolResult`] carrying:
/// - One `ContentBlock::image` block with base64-encoded image bytes + mime.
/// - `structured_content: { format, byte_len, saved_path? }` for callers
///   that want metadata without decoding the image block.
pub async fn screenshot(
    state: Arc<Mutex<SessionState>>,
    input: ScreenshotInput,
) -> Result<CallToolResult, McpServerError> {
    let s = state.lock().await;
    let tab = current_tab(&s).await?;

    // Resolve the optional clip rect from the selector BEFORE constructing
    // the builder — the builder's lifetime is tied to `tab` and we want to
    // do the find / bbox lookup against the same tab handle without
    // re-borrowing.
    let clip_bbox = if let Some(sel) = input.selector.as_ref() {
        let el = resolve(&tab, sel).await?;
        let bbox = el
            .bounding_box()
            .await?
            .ok_or_else(|| {
                McpServerError::Failed(
                    "Selected element has no bounding box (likely `display: none` or detached), so the screenshot can't be clipped to it. Inspect it with `browser_element_state`."
                        .into(),
                )
            })?;
        Some(bbox)
    } else {
        None
    };

    let mut builder = tab.screenshot_builder();
    builder = match input.format {
        ImgFormat::Png => builder.png(),
        ImgFormat::Jpeg => builder.jpeg(),
        ImgFormat::Webp => builder.webp(),
    };
    builder = builder.full_page(input.full_page);
    builder = builder.omit_background(input.omit_background);
    if let Some(q) = input.quality {
        builder = builder.quality(q);
    }
    if let Some(bbox) = clip_bbox {
        builder = builder.clip(bbox);
    }

    let bytes = builder.bytes().await?;

    let byte_len = bytes.len();

    if let Some(p) = input.save_path.as_deref() {
        tokio::fs::write(p, &bytes).await.map_err(|e| {
            McpServerError::Failed(format!("Failed to write screenshot to `{p}`: {e}"))
        })?;
    }

    let encoded = BASE64.encode(&bytes);
    let image = ContentBlock::image(encoded, input.format.mime());

    let mut meta = serde_json::Map::new();
    meta.insert("format".into(), json!(input.format.as_str()));
    meta.insert("byte_len".into(), json!(byte_len));
    if let Some(p) = input.save_path.as_deref() {
        meta.insert("saved_path".into(), json!(p));
    }

    let mut result = CallToolResult::success(vec![image]);
    result.structured_content = Some(serde_json::Value::Object(meta));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> Arc<Mutex<SessionState>> {
        Arc::new(Mutex::new(SessionState::new()))
    }

    fn css_sel(s: &str) -> Selector {
        Selector {
            css: Some(s.into()),
            xpath: None,
            text: None,
            text_exact: None,
            text_regex: None,
            role: None,
            role_name: None,
            tag: None,
            attrs: vec![],
            text_case_insensitive: false,
            nth: None,
            visible_only: true,
            timeout_ms: 5000,
            frame_id: None,
        }
    }

    #[tokio::test]
    async fn html_with_no_browser_suggests_browser_open() {
        let err = html(
            fresh(),
            HtmlInput {
                selector: None,
                outer: false,
                trim: true,
                max_chars: default_max_chars(),
                frame_id: None,
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert!(matches!(err, McpServerError::BrowserNotOpen), "{err:?}");
    }

    #[tokio::test]
    async fn html_rejects_selector_and_frame_id_combo() {
        // Important: mutual-exclusion check must run BEFORE the
        // browser-not-open check, so the agent gets the configuration error
        // even when no browser is open.
        let err = html(
            fresh(),
            HtmlInput {
                selector: Some(css_sel("h1")),
                outer: false,
                trim: true,
                max_chars: default_max_chars(),
                frame_id: Some("frame-X".into()),
            },
        )
        .await
        .expect_err("selector+frame_id must error");
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn limit_counts_characters_and_keeps_what_fits() {
        let input = |max_chars| HtmlInput {
            selector: None,
            outer: false,
            trim: true,
            max_chars,
            frame_id: None,
        };
        assert_eq!(limit("éàü".into(), &input(3)).unwrap(), "éàü");
        let cut = limit("éàü".into(), &input(2)).unwrap();
        assert!(cut.starts_with("éà\n\n[1 of 3 characters"), "{cut}");
    }

    #[tokio::test]
    async fn screenshot_with_no_browser_suggests_browser_open() {
        let err = screenshot(
            fresh(),
            ScreenshotInput {
                format: ImgFormat::Png,
                full_page: false,
                selector: None,
                omit_background: false,
                quality: None,
                save_path: None,
            },
        )
        .await
        .expect_err("must error without an open browser");
        assert!(matches!(err, McpServerError::BrowserNotOpen), "{err:?}");
    }
}
