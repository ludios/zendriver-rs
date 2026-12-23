//! bs4-like combinable predicate matchers. A `PredicateSet` compiles to a
//! CSS selector (structural parts) + a JS post-filter function (regex/text),
//! and those to one page function. The text selectors (`text`, `text_exact`,
//! `text_regex`) are predicate sets with one text predicate.
//! Pure — no CDP; `tests/text_queries.rs` runs the page function in Chrome.

use serde_json::json;

use crate::query::actionability::VISIBLE_JS;

#[derive(Debug, Clone, Default)]
pub(crate) struct PredicateSet {
    pub(crate) tag: Option<String>,
    pub(crate) attrs: Vec<AttrPred>,
    pub(crate) texts: Vec<TextPred>,
}

/// The trailing `bool` on `Exact` / `Contains` / `StartsWith` / `EndsWith` is
/// `case_insensitive`: `true` adds the CSS `i` flag in `to_css_selector`.
/// `Has` (no value) and `Regex` (whose pattern can wrap itself in a `(?i:…)`
/// group instead) don't carry one.
#[derive(Debug, Clone)]
pub(crate) enum AttrPred {
    Exact(String, String, bool),
    Contains(String, String, bool),
    StartsWith(String, String, bool),
    EndsWith(String, String, bool),
    Has(String),
    Regex(String, String), // (name, pattern) — JS post-filter, not CSS
}

/// A condition on an element's text. What that is, says [`TEXT_JS`].
#[derive(Debug, Clone)]
pub(crate) enum TextPred {
    /// The text contains this string; ignoring case, if the `bool` is set.
    Contains(String, bool),
    /// The text is this string; ignoring case, if the `bool` is set. Both
    /// sides are folded by [`normalize_space`].
    Equals(String, bool),
    /// The text matches `new RegExp(pattern, flags)`.
    Matches { pattern: String, flags: String },
}

/// What a query with text predicates needs in the page: `candidates` are the
/// elements to choose from, in document order, and `passes(el)` says whether
/// one of them passes all predicates, asking `reads(el, test)` for the ones on
/// its text. Returns the innermost matches, in document order: an element
/// contains the text of its descendants, so its ancestors match along with it.
///
/// An invisible match (as [`VISIBLE_JS`] defines it) leaves its visible
/// ancestors in, if they still match without the text that is invisible.
/// Otherwise a button with an invisible tooltip of the same text would be
/// found by nobody who asks for visible elements only.
///
/// To make text queries enter shadow roots, collect the candidates from them
/// too, and have `parentElement` go on from a shadow root to its host.
const TEXT_JS: &str = r#"
    // Elements whose text no person reads. (`<noscript>` holds its markup as
    // text while scripts are enabled.)
    const NOT_PROSE = 'head, script, style, noscript';
    // Not `el.closest` and so on: a form's control of that name hides them.
    const { closest, matches, querySelector } = Element.prototype;
    // Elements that show their value.
    const VALUE_SHOWN = 'textarea, input:is([type=button], [type=reset], [type=submit])';
    // The ancestors of the matches found so far.
    const aboveVisible = new Set(), aboveInvisible = new Set();

    const tidy = text => text.replace(/[ \t\r\n]+/g, ' ').replace(/^ | $/g, '');
    const textNodes = el => {
        const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
        const nodes = [];
        while (walker.nextNode()) nodes.push(walker.currentNode);
        return nodes;
    };
    // The text in the DOM, rendered or not, but not that of the elements above.
    const domText = el => {
        if (closest.call(el, NOT_PROSE) || !querySelector.call(el, NOT_PROSE)) {
            return el.textContent;
        }
        return textNodes(el).filter(n => !closest.call(n.parentElement, NOT_PROSE))
            .map(n => n.data).join('');
    };
    // The text that a person reads in the element, or would read in one that
    // isn't rendered. (An SVG element has no `innerText`.)
    const textOf = el => {
        if (matches.call(el, VALUE_SHOWN)) {
            return el.value;
        }
        const shown = el.innerText ?? domText(el);
        if (shown ? shown !== el.textContent : !el.textContent || isVisible(el)) return shown;
        return domText(el);
    };
    // The texts of the visible descendants. (`innerText` has those of
    // transparent ones too.)
    const visibleTexts = el => textNodes(el).filter(node => {
        let box = node.parentElement;
        while (box !== el && getComputedStyle(box).display === 'contents') box = box.parentElement;
        return isVisible(box);
    }).map(n => n.data);
    // Whether `el`'s text passes `test`, either as a person reads it, or as the
    // page wrote it if CSS only changes its case (`text-transform`).
    const reads = (el, test) => {
        if (aboveInvisible.has(el) && isVisible(el)) {
            // They may be in one word, or in blocks of their own.
            const texts = visibleTexts(el);
            return test(tidy(texts.join(''))) || test(tidy(texts.join(' ')));
        }
        const text = textOf(el);
        const letters = s => s.replace(/\s+/g, '').toUpperCase();
        return test(text)
            || test(el.textContent) && letters(el.textContent) === letters(text);
    };

    const innermost = (candidates, passes) => {
        const found = [];
        // Backwards, so that descendants come before their ancestors.
        for (const el of [...candidates].reverse()) {
            if (aboveVisible.has(el) || !passes(el)) continue;
            const visible = isVisible(el);
            if (!visible && aboveInvisible.has(el)) continue;
            found.push(el);
            const above = visible ? aboveVisible : aboveInvisible;
            for (let up = el.parentElement; up && !above.has(up); up = up.parentElement) {
                above.add(up);
            }
        }
        return found.reverse();
    };
"#;

/// XPath `normalize-space()` semantics: collapse every run of XML
/// whitespace (space, tab, CR, LF) to a single space, then strip a
/// leading/trailing one.
///
/// Applied to the *needle* at compile time and mirrored on the page-side text
/// by `tidy` in [`TEXT_JS`], so both operands of a [`TextPred::Equals`] are
/// folded by the same rule. `tidy` strips at most one space from each edge,
/// not `trim()`, which would also remove `&nbsp;` (U+00A0) and the other
/// Unicode spaces that this rule leaves alone.
pub(crate) fn normalize_space(s: &str) -> String {
    s.split([' ', '\t', '\r', '\n'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quote a value as a JSON string (`"v"`) — safe for both CSS attribute
/// values and JS string literals (the selector is later JSON-embedded into
/// the JS source, double-escaping correctly).
fn q(v: &str) -> String {
    json!(v).to_string()
}

/// CSS case-insensitivity flag suffix — `" i"` inside the bracket right
/// before `]` when `ci` is set, empty string (byte-identical to the
/// pre-case-insensitive output) otherwise. Valid for `=`/`*=`/`^=`/`$=`
/// attribute selectors (not `[name]` presence, which has no value to flag).
fn ci_flag(ci: bool) -> &'static str {
    if ci { " i" } else { "" }
}

impl PredicateSet {
    pub(crate) fn is_empty(&self) -> bool {
        self.tag.is_none() && self.attrs.is_empty() && self.texts.is_empty()
    }

    /// Structural predicates → a CSS selector. `attr_regex` + text predicates
    /// are post-filters and are NOT emitted here. Empty set → `"*"`.
    ///
    /// Attribute *values* are JSON-quoted via [`q`] so a quote/backslash
    /// can't break the `[name="value"]` literal. Attribute *names* are
    /// caller-supplied identifiers and are emitted verbatim — a malformed
    /// name yields a malformed selector, which surfaces as a JS
    /// `SyntaxError` from `querySelectorAll` (a `JsException`), never an
    /// escape out of the JS string (the whole selector is JSON-embedded
    /// before evaluation by the resolver).
    pub(crate) fn to_css_selector(&self) -> String {
        let mut s = self.tag.clone().unwrap_or_default();
        for a in &self.attrs {
            match a {
                AttrPred::Exact(n, v, ci) => {
                    s.push_str(&format!("[{n}={}{}]", q(v), ci_flag(*ci)));
                }
                AttrPred::Contains(n, v, ci) => {
                    s.push_str(&format!("[{n}*={}{}]", q(v), ci_flag(*ci)));
                }
                AttrPred::StartsWith(n, v, ci) => {
                    s.push_str(&format!("[{n}^={}{}]", q(v), ci_flag(*ci)));
                }
                AttrPred::EndsWith(n, v, ci) => {
                    s.push_str(&format!("[{n}$={}{}]", q(v), ci_flag(*ci)));
                }
                AttrPred::Has(n) => s.push_str(&format!("[{n}]")),
                AttrPred::Regex(..) => {}
            }
        }
        if self.tag.is_none() && self.attrs.is_empty() && !self.texts.is_empty() {
            // The elements whose text no person reads (see [`TEXT_JS`]) count
            // only for a caller who asks for them, with `.tag("script")` say.
            s.push_str("*:not(head, head *, script, style, noscript)");
        }
        if s.is_empty() { "*".to_string() } else { s }
    }

    /// Post-filter predicates (`attr_regex` + all text predicates) → a JS
    /// expression whose value is the function to pass to `Array.filter`, or
    /// `None` when there are no post-filters.
    ///
    /// The function returns whether its one argument, an element, passes
    /// every post-filter. It reads the text through [`TEXT_JS`]. Each regex
    /// predicate's `RegExp` is built once, when the expression is evaluated:
    /// before any candidate is tested, so an invalid pattern throws its
    /// `SyntaxError` even when no candidate would reach that predicate.
    ///
    /// Only [`TextPred::Equals`] normalizes whitespace (see
    /// [`normalize_space`]), since a substring or regex needle may
    /// legitimately carry its own.
    pub(crate) fn to_js_filter(&self) -> Option<String> {
        // `new RegExp` for `r0`, `r1`, … in order.
        let mut regexes: Vec<String> = Vec::new();
        let mut checks: Vec<String> = Vec::new();
        for a in &self.attrs {
            if let AttrPred::Regex(n, p) = a {
                let i = regexes.len();
                checks.push(format!("r{i}.test(el.getAttribute({})||\"\")", q(n)));
                regexes.push(format!("r{i}=new RegExp({})", q(p)));
            }
        }
        for t in &self.texts {
            let test = match t {
                TextPred::Contains(s, false) => format!("t.includes({})", q(s)),
                TextPred::Contains(s, true) => {
                    format!("t.toLowerCase().includes({})", q(&s.to_lowercase()))
                }
                TextPred::Equals(s, false) => format!("tidy(t)==={}", q(&normalize_space(s))),
                TextPred::Equals(s, true) => {
                    let folded = normalize_space(&s.to_lowercase());
                    format!("tidy(t).toLowerCase()==={}", q(&folded))
                }
                TextPred::Matches { pattern, flags } => {
                    // A `g` or `y` flag makes `test` start at, and then move,
                    // the `lastIndex`.
                    let i = regexes.len();
                    regexes.push(format!("r{i}=new RegExp({},{})", q(pattern), q(flags)));
                    format!("(r{i}.lastIndex=0,r{i}.test(t))")
                }
            };
            checks.push(format!("reads(el,t=>{test})"));
        }
        if checks.is_empty() {
            return None;
        }
        let function = format!("el=>{}", checks.join("&&"));
        if regexes.is_empty() {
            return Some(function);
        }
        Some(format!(
            "(()=>{{const {};return {function};}})()",
            regexes.join(",")
        ))
    }

    /// The whole query → a JS expression for the array of the descendants of
    /// `root` that pass every predicate, in document order. If there are text
    /// predicates, these are only the innermost ones (see [`TEXT_JS`]).
    ///
    /// `root` is the JS expression for the document or element to search.
    /// `best_len`, which only a query with text predicates can have, sorts the
    /// elements by how close the length of their text is to it.
    pub(crate) fn to_js_query(&self, root: &str, best_len: Option<usize>) -> String {
        let candidates = format!("{root}.querySelectorAll({})", q(&self.to_css_selector()));
        let Some(filter) = self.to_js_filter() else {
            return format!("Array.from({candidates})");
        };
        if self.texts.is_empty() {
            return format!("Array.from({candidates}).filter({filter})");
        }
        let mut sort = String::new();
        if let Some(n) = best_len {
            let distance = |el| format!("Math.abs(textOf({el}).length-{n})");
            sort = format!(".sort((a,b)=>{}-{})", distance("a"), distance("b"));
        }
        format!(
            "(()=>{{const isVisible={VISIBLE_JS};{TEXT_JS}return innermost({candidates},{filter}){sort};}})()"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_set_compiles_to_star() {
        assert_eq!(PredicateSet::default().to_css_selector(), "*");
    }

    #[test]
    fn tag_and_attrs_compile_to_css() {
        let p = PredicateSet {
            tag: Some("div".into()),
            attrs: vec![
                AttrPred::Exact("data-role".into(), "card".into(), false),
                AttrPred::Contains("class".into(), "active".into(), false),
                AttrPred::StartsWith("id".into(), "item-".into(), false),
                AttrPred::EndsWith("data-x".into(), "-end".into(), false),
                AttrPred::Has("data-ready".into()),
            ],
            texts: vec![],
        };
        assert_eq!(
            p.to_css_selector(),
            r#"div[data-role="card"][class*="active"][id^="item-"][data-x$="-end"][data-ready]"#
        );
    }

    #[test]
    fn attr_regex_is_not_in_css() {
        let p = PredicateSet {
            tag: Some("a".into()),
            attrs: vec![AttrPred::Regex("href".into(), r"\d+".into())],
            texts: vec![],
        };
        assert_eq!(p.to_css_selector(), "a");
    }

    #[test]
    fn empty_filter_is_true() {
        assert_eq!(PredicateSet::default().to_js_filter(), None);
    }

    /// Only `Equals` folds whitespace, and each `RegExp` is built once, before
    /// the per-element function. (`tests/text_queries.rs` runs the filters.)
    #[test]
    fn post_filters_compile_to_one_js_function() {
        let p = PredicateSet {
            tag: None,
            attrs: vec![AttrPred::Regex("href".into(), r"\d+".into())],
            texts: vec![
                TextPred::Contains("Buy  Now".into(), false),
                TextPred::Contains("Buy  Now".into(), true),
                TextPred::Equals(" Hello \n World ".into(), false),
                TextPred::Equals(" Hello \n World ".into(), true),
                TextPred::Matches {
                    pattern: r"^\$".into(),
                    flags: "g".into(),
                },
            ],
        };
        let checks = [
            r#"r0.test(el.getAttribute("href")||"")"#,
            r#"reads(el,t=>t.includes("Buy  Now"))"#,
            r#"reads(el,t=>t.toLowerCase().includes("buy  now"))"#,
            r#"reads(el,t=>tidy(t)==="Hello World")"#,
            r#"reads(el,t=>tidy(t).toLowerCase()==="hello world")"#,
            "reads(el,t=>(r1.lastIndex=0,r1.test(t)))",
        ];
        assert_eq!(
            p.to_js_filter().expect("has post-filters"),
            format!(
                r#"(()=>{{const r0=new RegExp("\\d+"),r1=new RegExp("^\\$","g");return el=>{};}})()"#,
                checks.join("&&")
            )
        );
    }

    /// Scripts and the like count only when the caller names the element.
    #[test]
    fn a_text_predicate_alone_leaves_out_scripts() {
        let mut p = PredicateSet {
            texts: vec![TextPred::Contains("x".into(), false)],
            ..Default::default()
        };
        assert!(p.to_css_selector().starts_with("*:not("));
        p.tag = Some("script".into());
        assert_eq!(p.to_css_selector(), "script");
    }

    // --- case-insensitive predicate matchers (Phase 3, item 1) ------------

    #[test]
    fn attr_i_variants_emit_css_case_insensitivity_flag() {
        let p = PredicateSet {
            tag: Some("div".into()),
            attrs: vec![
                AttrPred::Exact("class".into(), "Foo".into(), true),
                AttrPred::Contains("class".into(), "Foo".into(), true),
                AttrPred::StartsWith("class".into(), "Foo".into(), true),
                AttrPred::EndsWith("class".into(), "Foo".into(), true),
            ],
            texts: vec![],
        };
        let css = p.to_css_selector();
        assert!(css.contains(r#"[class="Foo" i]"#), "{css}");
        assert!(css.contains(r#"[class*="Foo" i]"#), "{css}");
        assert!(css.contains(r#"[class^="Foo" i]"#), "{css}");
        assert!(css.contains(r#"[class$="Foo" i]"#), "{css}");
    }

    #[test]
    fn non_ci_attr_variants_stay_byte_identical() {
        // Regression: the `false` (non-`_i`) arm must emit exactly what it
        // did before the case-insensitive flag was added — no trailing
        // " i" and no other formatting drift.
        let p = PredicateSet {
            tag: Some("div".into()),
            attrs: vec![
                AttrPred::Exact("data-role".into(), "card".into(), false),
                AttrPred::Contains("class".into(), "active".into(), false),
                AttrPred::StartsWith("id".into(), "item-".into(), false),
                AttrPred::EndsWith("data-x".into(), "-end".into(), false),
                AttrPred::Has("data-ready".into()),
            ],
            texts: vec![],
        };
        assert_eq!(
            p.to_css_selector(),
            r#"div[data-role="card"][class*="active"][id^="item-"][data-x$="-end"][data-ready]"#
        );
    }

    // --- normalize-space ---------------------------------------------------

    #[test]
    fn normalize_space_collapses_interior_runs_and_strips_edges() {
        assert_eq!(normalize_space("  Hello \t\n  world  "), "Hello world");
        assert_eq!(normalize_space("Hello world"), "Hello world");
        assert_eq!(normalize_space("   "), "");
        assert_eq!(normalize_space(""), "");
    }

    #[test]
    fn normalize_space_leaves_nbsp_alone_like_xpath() {
        // XPath `normalize-space()` only folds space/tab/CR/LF.
        assert_eq!(normalize_space("a\u{a0}\u{a0}b"), "a\u{a0}\u{a0}b");
    }

    #[test]
    fn normalize_space_keeps_nbsp_and_bom_at_the_edges() {
        // `tidy` in `TEXT_JS` does the same, so it can't use `trim()`.
        assert_eq!(normalize_space("\u{a0}OK"), "\u{a0}OK");
        assert_eq!(normalize_space("OK\u{a0}"), "OK\u{a0}");
        assert_eq!(normalize_space("\u{feff}a"), "\u{feff}a");
        // A real XML-whitespace edge still goes, including when it sits
        // outside the preserved character.
        assert_eq!(normalize_space("  \u{a0}OK  "), "\u{a0}OK");
    }
}
