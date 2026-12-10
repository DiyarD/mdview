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

/// What the last laid-out thing in an HTML block fragment was, which decides
/// whether its trailing separator survives the document-final trim.
#[cfg(feature = "native")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TailExit {
    /// Ordinary text or a final `<br>`: the block's separator is pending and
    /// the trim drops it.
    #[default]
    None,
    /// A replaced element (an image): its line box reaches the block's exit
    /// node even when it emitted no text (an empty alt).
    Replaced,
    /// A details summary: its list-item line reaches the exit node.
    Summary,
}

#[cfg(feature = "native")]
impl TailExit {
    pub fn keeps_exit(self) -> bool {
        !matches!(self, TailExit::None)
    }
}

/// What a browser copies from one sanitized HTML block.
///
/// The input is the fragment the page renders (the block wrapper is
/// `display:contents`, so its children are inline content of the article).
/// The copy is Blink's TextIterator text for it, measured against Chromium:
/// character data collapses like `white-space: normal`, `<br>` ends a line,
/// `<img>` contributes its alt text (a replaced box exists even without
/// one), `<hr>` is an empty block boundary and `<details>` is a block whose
/// user-agent summary reads "Details" and whose content is hidden unless
/// `open`. `<a>` is transparent.
#[cfg(feature = "native")]
#[derive(Debug, Default, Clone)]
pub struct HtmlBlockCopy {
    /// The text, with one `\n` per line break or block boundary.
    pub text: String,
    /// At least one line box was laid out: an image with no alt text still
    /// ends a line, so the block exit newline exists even with no text.
    pub laid_out: bool,
    /// The first laid-out thing is a block boundary or a line break (a
    /// `<details>`, `<hr>` or `<br>`): whitespace before the fragment is at a
    /// line start and collapses away.
    pub leading_block: bool,
    /// The last laid-out thing in the fragment (see [`TailExit`]).
    pub tail: TailExit,
}

#[cfg(feature = "native")]
pub fn html_block_copy(input: &str) -> HtmlBlockCopy {
    struct CopySink {
        out: RefCell<HtmlBlockCopy>,
        /// Open/closed `<details>` nesting while content is shown.
        shown: RefCell<usize>,
        /// Nesting inside a closed `<details>`: its content is not rendered.
        hidden: RefCell<usize>,
        pending_space: RefCell<bool>,
        /// The last laid-out thing: 'b' br, 'i' img, 'd' details, 't' text.
        last: RefCell<char>,
        /// Nothing has laid out yet: the next block boundary is the fragment's
        /// first content (see `leading_block`).
        first: RefCell<bool>,
    }
    impl CopySink {
        fn boundary(&self) {
            let mut out = self.out.borrow_mut();
            if *self.first.borrow() {
                out.leading_block = true;
            }
            *self.pending_space.borrow_mut() = false;
            if !out.text.is_empty() && !out.text.ends_with('\n') {
                out.text.push('\n');
            }
        }
        fn push_text(&self, ch: char) {
            let mut out = self.out.borrow_mut();
            if ch.is_ascii_whitespace() {
                // A collapsible space disappears at a line start. A replaced
                // box is content on the line even when it copied nothing, so
                // whitespace after it is not at a line start.
                if (!out.text.is_empty() || *self.last.borrow() == 'i')
                    && !out.text.ends_with('\n')
                {
                    *self.pending_space.borrow_mut() = true;
                }
                return;
            }
            if *self.pending_space.borrow() {
                out.text.push(' ');
                *self.pending_space.borrow_mut() = false;
            }
            out.text.push(ch);
            out.laid_out = true;
            *self.first.borrow_mut() = false;
            *self.last.borrow_mut() = 't';
        }
        /// Append an attribute value verbatim: an attribute is not a text
        /// node, so its spaces neither collapse nor disappear at a line edge.
        fn push_verbatim(&self, text: &str) {
            let mut out = self.out.borrow_mut();
            out.text.push_str(text);
            *self.pending_space.borrow_mut() = false;
            if !text.is_empty() {
                out.laid_out = true;
                *self.first.borrow_mut() = false;
            }
        }
    }
    impl TokenSink for CopySink {
        type Handle = ();
        fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
            if let Token::TagToken(tag) = &token {
                let name = tag.name.as_ref();
                if matches!(name, "details") {
                    let mut hidden = self.hidden.borrow_mut();
                    if tag.kind == TagKind::StartTag {
                        if *hidden > 0 {
                            *hidden += 1;
                            return TokenSinkResult::Continue;
                        }
                        self.boundary();
                        {
                            let mut out = self.out.borrow_mut();
                            out.text.push_str("Details\n");
                            out.laid_out = true;
                        }
                        *self.first.borrow_mut() = false;
                        *self.last.borrow_mut() = 'd';
                        if tag.attrs.iter().any(|a| a.name.local.as_ref() == "open") {
                            *self.shown.borrow_mut() += 1;
                        } else {
                            *hidden = 1;
                        }
                    } else if *hidden > 0 {
                        *hidden -= 1;
                        let closed = *hidden == 0;
                        drop(hidden);
                        if closed {
                            self.boundary();
                        }
                    } else {
                        let shown = self.shown.borrow().saturating_sub(1);
                        *self.shown.borrow_mut() = shown;
                        self.boundary();
                    }
                    return TokenSinkResult::Continue;
                }
            }
            if *self.hidden.borrow() > 0 {
                return TokenSinkResult::Continue;
            }
            match token {
                Token::CharacterTokens(text) => {
                    for ch in text.chars() {
                        self.push_text(ch);
                    }
                }
                Token::NullCharacterToken => self.push_text('\u{fffd}'),
                Token::TagToken(tag) => match tag.name.as_ref() {
                    "br" if tag.kind == TagKind::StartTag => {
                        if *self.first.borrow() {
                            self.out.borrow_mut().leading_block = true;
                        }
                        *self.first.borrow_mut() = false;
                        let mut out = self.out.borrow_mut();
                        *self.pending_space.borrow_mut() = false;
                        out.text.push('\n');
                        out.laid_out = true;
                        *self.last.borrow_mut() = 'b';
                    }
                    "img" if tag.kind == TagKind::StartTag => {
                        // A replaced box interrupts whitespace collapsing:
                        // the space before it is real text, and whitespace
                        // after it starts a new run (measured: `<div>a
                        // <img>b</div>` keeps both spaces around an empty-alt
                        // image).
                        if *self.pending_space.borrow() {
                            self.out.borrow_mut().text.push(' ');
                            *self.pending_space.borrow_mut() = false;
                        }
                        // The alt attribute copies verbatim (spaces included)
                        // and the replaced box exists even without one.
                        self.push_verbatim(attr(&tag, "alt").unwrap_or(""));
                        *self.first.borrow_mut() = false;
                        self.out.borrow_mut().laid_out = true;
                        *self.last.borrow_mut() = 'i';
                    }
                    "hr" if tag.kind == TagKind::StartTag => self.boundary(),
                    _ => {}
                },
                Token::ParseError(_) | Token::EOFToken | Token::CommentToken(_) | Token::DoctypeToken(_) => {}
            }
            TokenSinkResult::Continue
        }
    }
    let sink = CopySink {
        out: RefCell::new(HtmlBlockCopy::default()),
        shown: RefCell::new(0),
        hidden: RefCell::new(0),
        pending_space: RefCell::new(false),
        last: RefCell::new(' '),
        first: RefCell::new(true),
    };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(input.into());
    let _ = tokenizer.feed(&queue);
    tokenizer.end();
    let sink = tokenizer.sink;
    let mut out = sink.out.into_inner();
    // A final <br> ends an empty line box that collapses, and ordinary text
    // ends with the block's pending separator; a replaced box or details
    // summary reaches the exit node and keeps it (measured: an image keeps
    // its trailing newline even with empty alt).
    out.tail = match *sink.last.borrow() {
        'i' => TailExit::Replaced,
        'd' => TailExit::Summary,
        _ => TailExit::None,
    };
    out
}

/// An inline `<img>` tag from the sanitized stream.
#[cfg(feature = "native")]
#[derive(Clone, Copy, Default)]
pub struct InlineImageSize {
    /// The width attribute in CSS px, when it is a plain number.
    pub width: Option<f32>,
    /// The width attribute as a percentage of the containing block.
    pub width_percent: Option<f32>,
    /// The height attribute in CSS px, when it is a plain number.
    pub height: Option<f32>,
}

#[cfg(feature = "native")]
pub struct InlineImage {
    pub src: String,
    pub alt: String,
    pub title: String,
    pub size: InlineImageSize,
}

/// The attributes of an inline `<img>` tag, if `input` is one. The input is
/// already sanitized, so the URL and attributes are filtered.
#[cfg(feature = "native")]
pub fn inline_image(input: &str) -> Option<InlineImage> {
    struct ImgSink {
        out: RefCell<Option<InlineImage>>,
    }
    impl TokenSink for ImgSink {
        type Handle = ();
        fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
            if let Token::TagToken(tag) = token {
                if tag.kind == TagKind::StartTag && tag.name.as_ref() == "img" {
                    // Attribute dimensions: a plain number is CSS px, a
                    // number with `%` a percentage of the containing block.
                    let num = |v: &str| -> Option<f32> {
                        (!v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
                            .then(|| v.parse::<f32>().ok())
                            .flatten()
                    };
                    let width = attr(&tag, "width");
                    let size = InlineImageSize {
                        width: width.filter(|v| !v.ends_with('%')).and_then(num),
                        width_percent: width.and_then(|v| v.strip_suffix('%')).and_then(num),
                        height: attr(&tag, "height").and_then(num),
                    };
                    *self.out.borrow_mut() = Some(InlineImage {
                        src: attr(&tag, "src").unwrap_or("").to_string(),
                        alt: attr(&tag, "alt").unwrap_or("").to_string(),
                        title: attr(&tag, "title").unwrap_or("").to_string(),
                        size,
                    });
                }
            }
            TokenSinkResult::Continue
        }
    }
    let sink = ImgSink { out: RefCell::new(None) };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(input.into());
    let _ = tokenizer.feed(&queue);
    tokenizer.end();
    tokenizer.sink.out.into_inner()
}

/// The copy contribution of one raw inline tag from the sanitized stream.
#[cfg(feature = "native")]
pub enum InlineTagCopy {
    /// `<br>`: a line break in copied text and on screen.
    LineBreak,
    /// `<img>`: its alt attribute, copied verbatim (an attribute is not a
    /// text node, so its spaces neither collapse nor trim).
    AltText(String),
    /// `<hr>`: a block boundary with a painted rule.
    Rule,
    /// `<details>`: a block with a generated summary and hidden content
    /// unless it carries `open`.
    DetailsStart { open: bool },
    DetailsEnd,
    /// Any other tag: it contributes through its content, which the caller
    /// sees as sibling inlines (`<a>`).
    Nothing,
}

/// Classify one raw inline tag for the copy index.
#[cfg(feature = "native")]
pub fn inline_tag_copy(input: &str) -> InlineTagCopy {
    struct TagSink {
        out: RefCell<InlineTagCopy>,
    }
    impl TokenSink for TagSink {
        type Handle = ();
        fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
            if let Token::TagToken(tag) = token {
                match tag.kind {
                    TagKind::StartTag => match tag.name.as_ref() {
                        "br" => *self.out.borrow_mut() = InlineTagCopy::LineBreak,
                        "img" => {
                            *self.out.borrow_mut() =
                                InlineTagCopy::AltText(attr(&tag, "alt").unwrap_or("").to_string())
                        }
                        "hr" => *self.out.borrow_mut() = InlineTagCopy::Rule,
                        "details" => {
                            *self.out.borrow_mut() = InlineTagCopy::DetailsStart {
                                open: tag.attrs.iter().any(|a| a.name.local.as_ref() == "open"),
                            }
                        }
                        _ => {}
                    },
                    TagKind::EndTag if tag.name.as_ref() == "details" => {
                        *self.out.borrow_mut() = InlineTagCopy::DetailsEnd;
                    }
                    _ => {}
                }
            }
            TokenSinkResult::Continue
        }
    }
    let sink = TagSink { out: RefCell::new(InlineTagCopy::Nothing) };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(input.into());
    let _ = tokenizer.feed(&queue);
    tokenizer.end();
    tokenizer.sink.out.into_inner()
}

struct Sink {
    out: RefCell<String>,
}
impl TokenSink for Sink {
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

    #[cfg(feature = "native")]
    #[test]
    fn inline_image_reads_width_and_height_attributes() {
        let size = |html: &str| inline_image(html).unwrap().size;
        let px = size(r#"<img src="a.png" width="200" height="60">"#);
        assert_eq!((px.width, px.width_percent, px.height), (Some(200.0), None, Some(60.0)));
        let pct = size(r#"<img src="a.png" width="50%">"#);
        assert_eq!((pct.width, pct.width_percent, pct.height), (None, Some(50.0), None));
        let h = size(r#"<img src="a.png" height="100">"#);
        assert_eq!((h.width, h.width_percent, h.height), (None, None, Some(100.0)));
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
