//! Tiny HTML trimmer behind `browser_html`'s `trim`.
//!
//! - Strips comments and `<script>...</script>` and `<style>...</style>`
//!   blocks (they bloat the reply without helping the LLM reason about page
//!   structure).
//! - Collapses runs of whitespace into single spaces and trims the result.
//!
//! Not a full HTML parser: it relies on the input being what Chrome
//! serialized, where tag names are lowercase and every script is closed. A
//! block that isn't closed takes the rest of the input with it.

/// Trim the rendered HTML for inclusion in an MCP tool response.
pub fn trim(html: &str) -> String {
    collapse_ws(&strip_blocks(html))
}

/// If `html` starts with a comment, a script or a style, the text that ends
/// it. A custom element such as `<script-loader>` isn't a script.
fn block_end(html: &str) -> Option<&'static str> {
    if html.starts_with("<!--") {
        return Some("-->");
    }
    for (open, close) in [("<script", "</script>"), ("<style", "</style>")] {
        if let Some(rest) = html.strip_prefix(open)
            && rest.starts_with([' ', '>'])
        {
            return Some(close);
        }
    }
    None
}

/// `html` without its comments, scripts and styles.
fn strip_blocks(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(close) = block_end(rest) {
            let end = rest.find(close).map_or(rest.len(), |i| i + close.len());
            rest = &rest[end..];
        } else {
            out.push('<');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Collapse runs of whitespace into single spaces and trim the result.
fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_scripts() {
        let html = "<p>hi</p><script>alert(1)</script><p>bye</p>";
        assert_eq!(trim(html), "<p>hi</p><p>bye</p>");
    }

    #[test]
    fn strips_styles() {
        let html = "<style>p{color:red}</style><p>hi</p>";
        assert_eq!(trim(html), "<p>hi</p>");
    }

    #[test]
    fn keeps_custom_elements_named_like_a_stripped_tag() {
        let html = "<script-loader>a</script-loader><style-guide>b</style-guide><p>c</p>";
        assert_eq!(trim(html), html);
        let html = "<script-loader><script async>x</script>a</script-loader>";
        assert_eq!(trim(html), "<script-loader>a</script-loader>");
    }

    /// A comment, a script and a style each end only where they end
    /// themselves, whatever tags their text mentions.
    #[test]
    fn keeps_what_follows_a_tag_named_in_a_comment_or_style() {
        let html = r#"<!-- a <script> goes here --><p>a</p><style>i::after { content: "<script>" }</style><p>b</p><script>"<!--"</script><p>c</p>"#;
        assert_eq!(trim(html), "<p>a</p><p>b</p><p>c</p>");
    }

    #[test]
    fn collapses_whitespace() {
        let html = "<p>hi\n\n  there</p>";
        assert_eq!(trim(html), "<p>hi there</p>");
    }

    #[test]
    fn unbalanced_script_drops_trailing() {
        let html = "<p>before</p><script>oops";
        assert_eq!(trim(html), "<p>before</p>");
    }
}
