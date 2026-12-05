//! Allow-list sanitizer for raw HTML that arrives inside a markdown document.
//!
//! Markdown is the only input language. Fenced code blocks (of any language,
//! `html` included) are text and are escaped by pulldown-cmark; the one place
//! untrusted markup can reach the page as markup is raw inline/block HTML in
//! a markdown body. That surface is closed to exactly five tags — `br`, `img`,
//! `hr`, `details`, `a` — with a fixed attribute allow-list per tag. Every
//! other tag is escaped and renders as literal text.
//!
//! The tokenizer is html5ever's, not a hand-rolled scanner: entity decoding,
//! attribute parsing, case folding and malformed-markup recovery are the exact
//! behaviours an attacker would probe, and the spec tokenizer already owns
//! them. Re-emitting from tokens (rather than filtering the input string) is
//! what makes the policy closed: unknown constructs cannot survive because
//! there is no code path that copies them through.

use std::cell::RefCell;

use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};

/// Sanitize one raw HTML fragment from the markdown event stream.
///
/// Output is safe to concatenate into the rendered document: allowed tags are
/// re-emitted in a canonical form, text and disallowed tags are HTML-escaped.
pub fn raw_html(input: &str) -> String {
    let sink = Sink { out: RefCell::new(String::with_capacity(input.len())) };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(input.into());
    let _ = tokenizer.feed(&queue);
    tokenizer.end();
    let out = tokenizer.sink.out.into_inner();
    // A fragment that is nothing but an unterminated tag (`<img src=x` with no
    // `>`) is dropped by the tokenizer at EOF. Never lose user text: fall back
    // to the escaped original when tokenizing produced nothing at all.
    if out.is_empty() && !input.trim().is_empty() {
        let mut escaped = String::with_capacity(input.len());
        escape_text_into(&mut escaped, input);
        return escaped;
    }
    out
}

/// Plain text of one raw HTML fragment: tags, attributes and comments are
/// dropped, character data (entities decoded) is kept. The document model's
/// text index uses this so it never contains markup.
pub fn raw_text(input: &str) -> String {
    struct TextSink {
        out: RefCell<String>,
    }
    impl TokenSink for TextSink {
        type Handle = ();
        fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
            match token {
                Token::CharacterTokens(text) => self.out.borrow_mut().push_str(&text),
                Token::NullCharacterToken => self.out.borrow_mut().push('\u{fffd}'),
                _ => {}
            }
            TokenSinkResult::Continue
        }
    }
    let sink = TextSink { out: RefCell::new(String::with_capacity(input.len())) };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(input.into());
    let _ = tokenizer.feed(&queue);
    tokenizer.end();
    tokenizer.sink.out.into_inner()
}

struct Sink {
    out: RefCell<String>,
}impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut out = self.out.borrow_mut();
        match token {
            Token::CharacterTokens(text) => escape_text_into(&mut out, &text),
            Token::NullCharacterToken => out.push('\u{fffd}'),
            Token::TagToken(tag) => emit_tag(&mut out, &tag),
            // Comments, doctypes, parse errors and EOF contribute nothing.
            Token::CommentToken(_)
            | Token::DoctypeToken(_)
            | Token::ParseError(_)
            | Token::EOFToken => {}
        }
        TokenSinkResult::Continue
    }
}

/// The closed tag allow-list. `summary` is deliberately absent: `details`
/// still opens and closes, and the summary text renders as escaped literal
/// text like any other raw tag.
fn allowed(name: &str) -> bool {
    matches!(name, "br" | "hr" | "img" | "a" | "details")
}

fn attr<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    tag.attrs
        .iter()
        .find(|a| a.name.local.as_ref() == name)
        .map(|a| a.value.as_ref())
}

fn emit_tag(out: &mut String, tag: &Tag) {
    let name = tag.name.as_ref();
    if !allowed(name) {
        // Literal text: the user sees exactly the markup they typed.
        let literal = literal_tag(tag);
        escape_text_into(out, &literal);
        return;
    }
    match tag.kind {
        TagKind::StartTag => match name {
            "br" => out.push_str("<br>"),
            "hr" => out.push_str("<hr>"),
            "img" => {
                out.push_str("<img");
                emit_url_attr(out, tag, "src", UrlUse::Image);
                emit_text_attr(out, tag, "alt", 1000);
                emit_text_attr(out, tag, "title", 1000);
                // Rendered size only: digits and an optional trailing `%`.
                for dim in ["width", "height"] {
                    if let Some(v) = attr(tag, dim) {
                        let ok = !v.is_empty()
                            && v.len() <= 8
                            && v.trim_end_matches('%').chars().all(|c| c.is_ascii_digit())
                            && v.chars().filter(|&c| c == '%').count() <= 1;
                        if ok {
                            out.push(' ');
                            out.push_str(dim);
                            out.push_str("=\"");
                            out.push_str(v);
                            out.push('"');
                        }
                    }
                }
                out.push('>');
            }
            "a" => {
                out.push_str("<a");
                emit_url_attr(out, tag, "href", UrlUse::Link);
                emit_text_attr(out, tag, "title", 1000);
                out.push('>');
            }
            "details" => {
                out.push_str("<details");
                // Boolean presence only; `open="whatever"` is normalised.
                if tag.attrs.iter().any(|a| a.name.local.as_ref() == "open") {
                    out.push_str(" open");
                }
                out.push('>');
            }
            _ => unreachable!("allowed() and emit_tag() disagree"),
        },
        TagKind::EndTag => match name {
            "a" => out.push_str("</a>"),
            "details" => out.push_str("</details>"),
            // Void elements have no end tag; a stray `</br>` is dropped.
            _ => {}
        },
    }
}

fn emit_url_attr(out: &mut String, tag: &Tag, name: &str, use_: UrlUse) {
    let Some(value) = attr(tag, name) else { return };
    if !url_is_safe(value, use_) {
        return;
    }
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    escape_attr_into(out, value);
    out.push('"');
}

fn emit_text_attr(out: &mut String, tag: &Tag, name: &str, max_chars: usize) {
    let Some(value) = attr(tag, name) else { return };
    let clipped: String = value.chars().take(max_chars).collect();
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    escape_attr_into(out, &clipped);
    out.push('"');
}

/// Reconstruct a disallowed tag as text (it is escaped by the caller).
fn literal_tag(tag: &Tag) -> String {
    let mut s = String::with_capacity(32);
    s.push('<');
    if tag.kind == TagKind::EndTag {
        s.push('/');
    }
    s.push_str(tag.name.as_ref());
    for a in &tag.attrs {
        s.push(' ');
        s.push_str(a.name.local.as_ref());
        s.push_str("=\"");
        s.push_str(a.value.as_ref());
        s.push('"');
    }
    if tag.self_closing {
        s.push('/');
    }
    s.push('>');
    s
}

#[derive(Clone, Copy, PartialEq)]
pub enum UrlUse {
    /// `href` on an anchor: never a script or data URL.
    Link,
    /// `src` on an image: `data:image/*` and `file:` are allowed (an `<img>`
    /// cannot execute them), script schemes are not.
    Image,
}

/// Whether a URL value is safe for the given attribute. The check is applied
/// after entity decoding (html5ever) and after tabs/newlines are removed, so
/// `java&#x73;cript:` and `java\tscript:` are both rejected.
pub fn url_is_safe(raw: &str, use_: UrlUse) -> bool {
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r' | '\0'))
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c.is_ascii_control() || c == ' ');
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("livescript:")
        || lower.starts_with("mocha:")
    {
        return false;
    }
    if lower.starts_with("data:") {
        return use_ == UrlUse::Image && lower.starts_with("data:image/");
    }
    if lower.starts_with("file:") {
        return use_ == UrlUse::Image;
    }
    true
}

fn escape_text_into(out: &mut String, text: &str) {
    // Quotes are escaped in text as well: the renderer's later URL-rewrite
    // pass finds attributes by scanning for `src="`/`href="`, and escaped
    // literal markup must never look like an attribute to it. `&quot;`/`&#39;`
    // render identically to the raw characters.
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
}

fn escape_attr_into(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_tags_survive_canonicalised() {
        assert_eq!(raw_html("<br>"), "<br>");
        assert_eq!(raw_html("<BR/>"), "<br>");
        assert_eq!(raw_html("<hr>"), "<hr>");
        assert_eq!(raw_html("<details open><p>x</p></details>"), "<details open>&lt;p&gt;x&lt;/p&gt;</details>");
        assert_eq!(raw_html(r#"<a href="https://e.x/a?b=1&amp;c=2" title="t">go</a>"#), r#"<a href="https://e.x/a?b=1&amp;c=2" title="t">go</a>"#);
        assert_eq!(
            raw_html(r#"<img src="./a.png" alt="pic" width="40" height="30%">"#),
            r#"<img src="./a.png" alt="pic" width="40" height="30%">"#
        );
    }

    #[test]
    fn event_handlers_never_survive() {
        let out = raw_html(r#"<img src=x onerror="window.__pwn=1" onload="x()">"#);
        assert!(!out.contains("onerror"), "{out}");
        assert!(!out.contains("onload"), "{out}");
        assert_eq!(out, "<img src=\"x\">");

        let out = raw_html(r#"<br onclick="x()" style="background:url(x)">"#);
        assert_eq!(out, "<br>", "{out}");
    }

    #[test]
    fn scriptable_urls_are_rejected_after_entity_decoding() {
        for href in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "java&#x73;cript:alert(1)",
            "java\tscript:alert(1)",
            "&#106;avascript:alert(1)",
            "vbscript:msgbox(1)",
            "data:text/html,<script>alert(1)</script>",
        ] {
            let out = raw_html(&format!("<a href=\"{href}\">x</a>"));
            assert_eq!(out, "<a>x</a>", "href survived: {href} -> {out}");
        }
        // Images cannot execute data: or file: URLs, links must not carry them.
        assert!(raw_html(r#"<img src="data:image/png;base64,AA">"#).contains("data:image/png"));
        assert_eq!(raw_html(r#"<img src="data:text/html,x">"#), "<img>");
        assert_eq!(raw_html(r#"<a href="data:image/png;base64,AA">x</a>"#), "<a>x</a>");
    }

    #[test]
    fn disallowed_tags_become_literal_text() {
        assert_eq!(
            raw_html(r#"<script>window.__pwn=2</script>"#),
            "&lt;script&gt;window.__pwn=2&lt;/script&gt;"
        );
        assert_eq!(
            raw_html(r#"<iframe srcdoc="&lt;script&gt;x&lt;/script&gt;"></iframe>"#),
            r#"&lt;iframe srcdoc=&quot;&lt;script&gt;x&lt;/script&gt;&quot;&gt;&lt;/iframe&gt;"#
        );
        assert_eq!(
            raw_html(r#"<div class="x">raw</div>"#),
            r#"&lt;div class=&quot;x&quot;&gt;raw&lt;/div&gt;"#
        );
        // A raw `<video>` is not markdown and not in the allow-list: literal text.
        assert_eq!(
            raw_html(r#"<video src="a.mp4"></video>"#),
            r#"&lt;video src=&quot;a.mp4&quot;&gt;&lt;/video&gt;"#
        );
    }

    #[test]
    fn text_is_escaped_and_nul_is_replaced() {
        assert_eq!(raw_html("a & b < c > d"), "a &amp; b &lt; c &gt; d");
        assert_eq!(raw_html("a\u{0}b"), "a\u{fffd}b");
    }

    #[test]
    fn unterminated_tag_is_not_silently_deleted() {
        assert_eq!(raw_html("<img src=x"), "&lt;img src=x");
    }

    #[test]
    fn url_policy_is_explicit() {
        assert!(url_is_safe("https://x/a", UrlUse::Link));
        assert!(url_is_safe("/rel", UrlUse::Link));
        assert!(url_is_safe("#frag", UrlUse::Link));
        assert!(url_is_safe("mailto:a@b", UrlUse::Link));
        assert!(!url_is_safe("javascript:x", UrlUse::Link));
        assert!(!url_is_safe("file:///C:/x", UrlUse::Link));
        assert!(url_is_safe("file:///C:/x.png", UrlUse::Image));
        assert!(!url_is_safe("data:text/html,x", UrlUse::Image));
        assert!(url_is_safe("data:image/svg+xml,<svg/>", UrlUse::Image));
    }
}
