//! Typed document model (Phase 3).
//!
//! The renderer used to walk pulldown-cmark events straight into an HTML
//! string. This module keeps the structure instead: typed blocks and inlines,
//! each top-level block carrying its source line span, plus a flat plain-text
//! index. The HTML emitter is the first backend; byte parity with the old
//! event-stream writer is asserted over the fixture corpus in `main.rs`.
//!
//! The model is deliberately lossless with respect to the parser output: the
//! HTML backend can reproduce pulldown's writer byte for byte, while a future
//! native backend can consume the same blocks/inlines without parsing HTML.

use std::collections::HashMap;
use std::ops::Range;

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, LinkType, MetadataBlockKind,
    Options, Parser, Tag, TagEnd,
};
use pulldown_cmark_escape::{escape_href, escape_html, escape_html_body_text};

use crate::highlight;
use crate::sanitize;

/// Every markdown option the renderer understands. One definition so the
/// model, the span index and the HTML backend can never disagree.
pub fn md_options() -> Options {
    use pulldown_cmark::Options;
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_HEADING_ATTRIBUTES);
    opts.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    opts.insert(Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS);
    // Math is parsed here (so GFM emphasis can't mangle subscripts like
    // $s_{it}$) but NOT typeset here: it lands as
    // <span class="math math-inline|math-display">latex</span>, which the
    // page hands to KaTeX directly.
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_GFM);
    opts
}

/// One top-level markdown block, in line coordinates. Byte offsets are
/// deliberately not exposed: the page is UTF-16 and we refuse to let JS do
/// byte math. `start_line` inclusive, `end_line` exclusive.
#[derive(serde::Serialize, Debug, Clone, PartialEq)]
pub struct BlockSpan {
    pub index: usize,
    pub kind: &'static str,
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub blocks: Vec<Block>,
    pub spans: Vec<BlockSpan>,
    /// Plain text of the document, no markup.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Heading(Box<Heading>),
    Paragraph(Vec<Inline>),
    /// Bare inline content at block level (tight list items), written without
    /// a `<p>` wrapper exactly as pulldown's writer does.
    Inline(Vec<Inline>),
    CodeBlock(Box<CodeBlock>),
    BlockQuote {
        kind: Option<BlockQuoteKind>,
        children: Vec<Block>,
    },
    List {
        /// None = unordered, Some(n) = ordered starting at n.
        start: Option<u64>,
        items: Vec<Block>,
    },
    ListItem(Vec<Block>),
    Table(Box<TableBlock>),
    FootnoteDefinition {
        name: String,
        children: Vec<Block>,
    },
    HtmlBlock(String),
    MetadataBlock {
        kind: MetadataBlockKind,
        text: String,
    },
    Rule,
    DisplayMath(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Heading {
    pub level: HeadingLevel,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub attrs: Vec<(String, Option<String>)>,
    pub inlines: Vec<Inline>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodeBlock {
    /// Full fence info string (None for indented code).
    pub info: Option<String>,
    /// Text arrives in chunks; each chunk is highlighted independently to
    /// match the event-stream writer byte for byte.
    pub chunks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableBlock {
    pub alignments: Vec<Alignment>,
    pub head: Vec<Vec<Inline>>,
    pub rows: Vec<Vec<Vec<Inline>>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inline {
    Text(String),
    Code(String),
    InlineMath(String),
    DisplayMath(String),
    /// Raw `Event::Html` (block-level raw HTML inside inline content).
    Html(String),
    /// Raw `Event::InlineHtml`; distinct from `Html` because image alt text
    /// flattens it while ignoring `Html`.
    InlineHtml(String),
    SoftBreak,
    HardBreak,
    Rule,
    FootnoteReference(String),
    TaskListMarker(bool),
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Strikethrough(Vec<Inline>),
    Subscript(Vec<Inline>),
    Superscript(Vec<Inline>),
    Link(Box<LinkInline>),
    Image(Box<ImageInline>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LinkInline {
    pub dest: String,
    pub title: String,
    pub email: bool,
    pub content: Vec<Inline>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImageInline {
    pub dest: String,
    pub title: String,
    pub alt: Vec<Inline>,
}

impl Document {
    pub fn parse(md: &str) -> Document {
        let opts = md_options();
        let table = line_table(md);
        let mut builder = Builder {
            iter: Parser::new_ext(md, opts).into_offset_iter(),
            peeked: None,
            lines: md.split('\n').collect(),
        };
        let mut blocks = Vec::new();
        let mut spans = Vec::new();
        while builder.peek().is_some() {
            let (start, end, kind) = {
                let (ev, range) = builder.peek().unwrap();
                (range.start, range.end, top_block_kind(ev))
            };
            let block = builder.parse_block();
            let Some(block) = block else { continue };
            if let Some(kind) = kind {
                let start_line = line_of(&table, start);
                let end_line = builder.trim_end(start_line, line_of(&table, end.saturating_sub(1).max(start)) + 1);
                spans.push(BlockSpan { index: spans.len(), kind, start_line, end_line });
            }
            blocks.push(block);
        }
        let mut text = String::new();
        for block in &blocks {
            block_text(block, &mut text);
            text.push('\n');
        }
        Document { blocks, spans, text }
    }

    /// Render the model to the app's HTML fragment (without the base-URL and
    /// table post-passes, which stay in `main.rs`). Consumes the model so each
    /// block's memory is released as the output grows instead of peaking at
    /// tree + full output.
    pub fn to_html(self) -> String {
        let Document { blocks, spans, text } = self;
        drop(spans);
        drop(text);
        let mut out = String::new();
        for (index, block) in blocks.into_iter().enumerate() {
            out.push_str("<div class=\"md-block\" data-blk=\"");
            out.push_str(&index.to_string());
            out.push_str("\">");
            let mut writer = HtmlWriter::new(&mut out);
            writer.block(&block);
            out.push_str("</div>\n");
        }
        out
    }
}

/* ============================== span helpers ============================== */

fn line_table(md: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in md.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn line_of(table: &[usize], byte: usize) -> usize {
    match table.binary_search(&byte) {
        Ok(n) => n,
        Err(n) => n - 1, // table[0] == 0 <= byte, so n >= 1
    }
}

fn top_block_kind(ev: &Event<'_>) -> Option<&'static str> {
    Some(match ev {
        Event::Start(Tag::Heading { .. }) => "heading",
        Event::Start(Tag::Paragraph) => "paragraph",
        Event::Start(Tag::CodeBlock(..)) => "code",
        Event::Start(Tag::BlockQuote(..)) => "quote",
        Event::Start(Tag::List(..)) => "list",
        Event::Start(Tag::Table(..)) => "table",
        Event::Start(Tag::FootnoteDefinition(..)) => "footnote",
        Event::Start(Tag::HtmlBlock) => "html",
        Event::Start(Tag::MetadataBlock(..)) => "frontmatter",
        Event::Start(Tag::DefinitionList) => "deflist",
        Event::Rule => "rule",
        Event::DisplayMath(_) => "math",
        _ => return None,
    })
}

/* ================================ builder ================================ */

struct Builder<'a> {
    iter: pulldown_cmark::OffsetIter<'a>,
    peeked: Option<(Event<'a>, Range<usize>)>,
    lines: Vec<&'a str>,
}

impl<'a> Builder<'a> {
    fn peek(&mut self) -> Option<&(Event<'a>, Range<usize>)> {
        if self.peeked.is_none() {
            self.peeked = self.iter.next();
        }
        self.peeked.as_ref()
    }

    fn next(&mut self) -> Option<(Event<'a>, Range<usize>)> {
        self.peeked.take().or_else(|| self.iter.next())
    }

    fn trim_end(&self, start_line: usize, mut end_line: usize) -> usize {
        while end_line > start_line && self.lines[end_line - 1].trim().is_empty() {
            end_line -= 1;
        }
        end_line
    }

    fn parse_block(&mut self) -> Option<Block> {
        let (ev, _range) = self.next()?;
        Some(match ev {
            Event::Start(Tag::Paragraph) => {
                let inlines = self.parse_inlines(TagEnd::Paragraph);
                Block::Paragraph(inlines)
            }
            Event::Start(Tag::Heading { level, id, classes, attrs }) => {
                let inlines = self.parse_inlines(TagEnd::Heading(level));
                Block::Heading(Box::new(Heading {
                    level,
                    id: id.map(|s| s.into_string()),
                    classes: classes.into_iter().map(|s| s.into_string()).collect(),
                    attrs: attrs
                        .into_iter()
                        .map(|(k, v)| (k.into_string(), v.map(|v| v.into_string())))
                        .collect(),
                    inlines,
                }))
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let info = match kind {
                    CodeBlockKind::Fenced(info) => Some(info.into_string()),
                    CodeBlockKind::Indented => None,
                };
                let mut chunks = Vec::new();
                while let Some((ev, _)) = self.next() {
                    match ev {
                        Event::Text(t) => chunks.push(t.into_string()),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                Block::CodeBlock(Box::new(CodeBlock { info, chunks }))
            }
            Event::Start(Tag::BlockQuote(kind)) => Block::BlockQuote {
                kind,
                children: self.parse_blocks(TagEnd::BlockQuote(kind)),
            },
            Event::Start(Tag::List(start)) => {
                let mut items = Vec::new();
                while let Some((ev, _)) = self.next() {
                    match ev {
                        Event::Start(Tag::Item) => {
                            items.push(Block::ListItem(self.parse_blocks(TagEnd::Item)));
                        }
                        Event::End(TagEnd::List(_)) => break,
                        _ => {}
                    }
                }
                Block::List { start, items }
            }
            Event::Start(Tag::Table(alignments)) => self.parse_table(alignments),
            Event::Start(Tag::FootnoteDefinition(name)) => Block::FootnoteDefinition {
                name: name.into_string(),
                children: self.parse_blocks(TagEnd::FootnoteDefinition),
            },
            Event::Start(Tag::HtmlBlock) => {
                let mut html = String::new();
                while let Some((ev, _)) = self.next() {
                    match ev {
                        Event::Html(h) | Event::InlineHtml(h) => {
                            html.push_str(&sanitize::raw_html(&h))
                        }
                        Event::Text(t) => {
                            let mut s = String::new();
                            escape_html_body_text(&mut s, &t).ok();
                            html.push_str(&s);
                        }
                        Event::End(TagEnd::HtmlBlock) => break,
                        _ => {}
                    }
                }
                Block::HtmlBlock(html)
            }
            Event::Start(Tag::MetadataBlock(kind)) => {
                let mut text = String::new();
                while let Some((ev, _)) = self.next() {
                    match ev {
                        Event::Text(t) => text.push_str(&t),
                        Event::End(TagEnd::MetadataBlock(_)) => break,
                        _ => {}
                    }
                }
                Block::MetadataBlock { kind, text }
            }
            Event::Rule => Block::Rule,
            Event::DisplayMath(t) => Block::DisplayMath(t.into_string()),
            // Tags our option set cannot produce; keep the stream balanced.
            Event::Start(_) => self.skip_to_end(),
            _ => return self.parse_block(),
        })
    }

    fn skip_to_end(&mut self) -> Block {
        let mut depth = 1;
        while let Some((ev, _)) = self.next() {
            match ev {
                Event::Start(_) => depth += 1,
                Event::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        Block::Paragraph(Vec::new())
    }

    fn parse_blocks(&mut self, end: TagEnd) -> Vec<Block> {
        let mut out = Vec::new();
        while let Some((ev, _)) = self.peek().cloned() {
            match &ev {
                Event::End(t) => {
                    self.next();
                    if std::mem::discriminant(t) == std::mem::discriminant(&end) {
                        break;
                    }
                }
                _ if is_inline_event(&ev) => {
                    let inlines = self.parse_inlines_until(Stop::Block);
                    if !inlines.is_empty() {
                        out.push(Block::Inline(inlines));
                    }
                }
                _ => match self.parse_block() {
                    Some(b) => out.push(b),
                    None => break,
                },
            }
        }
        out
    }

    fn parse_table(&mut self, alignments: Vec<Alignment>) -> Block {
        let mut head = Vec::new();
        let mut rows = Vec::new();
        while let Some((ev, _)) = self.next() {
            match ev {
                Event::Start(Tag::TableHead) => head = self.parse_table_row(),
                Event::Start(Tag::TableRow) => rows.push(self.parse_table_row()),
                Event::End(TagEnd::Table) => break,
                _ => {}
            }
        }
        Block::Table(Box::new(TableBlock { alignments, head, rows }))
    }

    fn parse_table_row(&mut self) -> Vec<Vec<Inline>> {
        let mut cells = Vec::new();
        while let Some((ev, _)) = self.next() {
            match ev {
                Event::Start(Tag::TableCell) => cells.push(self.parse_inlines(TagEnd::TableCell)),
                Event::End(TagEnd::TableRow) | Event::End(TagEnd::TableHead) => break,
                _ => {}
            }
        }
        cells
    }

    fn parse_inlines(&mut self, end: TagEnd) -> Vec<Inline> {
        self.parse_inlines_until(Stop::End(end))
    }

    fn parse_inlines_until(&mut self, stop: Stop) -> Vec<Inline> {
        let mut out = Vec::new();
        while let Some((ev, _)) = self.peek().cloned() {
            match &ev {
                Event::End(t) => match &stop {
                    Stop::End(end)
                        if std::mem::discriminant(t) == std::mem::discriminant(end) =>
                    {
                        self.next();
                        break;
                    }
                    // A block boundary ends a bare inline run; the block
                    // parser consumes the End itself.
                    Stop::Block => break,
                    _ => {
                        self.next();
                    }
                },
                Event::Start(tag) if matches!(stop, Stop::Block) && is_block_tag(tag) => break,
                _ => {
                    self.next();
                    self.inline_event(ev, &mut out);
                }
            }
        }
        out
    }

    fn inline_event(&mut self, ev: Event<'a>, out: &mut Vec<Inline>) {
        match ev {
            Event::Text(t) => match out.last_mut() {
                // Adjacent text events are one run; merging keeps the tree
                // small without changing the emitted bytes.
                Some(Inline::Text(prev)) => prev.push_str(&t),
                _ => out.push(Inline::Text(t.into_string())),
            },
            Event::Code(t) => out.push(Inline::Code(t.into_string())),
            Event::InlineMath(t) => out.push(Inline::InlineMath(t.into_string())),
            Event::DisplayMath(t) => out.push(Inline::DisplayMath(t.into_string())),
            Event::Html(h) => out.push(Inline::Html(sanitize::raw_html(&h))),
            Event::InlineHtml(h) => out.push(Inline::InlineHtml(sanitize::raw_html(&h))),
            Event::SoftBreak => out.push(Inline::SoftBreak),
            Event::HardBreak => out.push(Inline::HardBreak),
            Event::Rule => out.push(Inline::Rule),
            Event::FootnoteReference(name) => {
                out.push(Inline::FootnoteReference(name.into_string()))
            }
            Event::TaskListMarker(done) => out.push(Inline::TaskListMarker(done)),
            Event::Start(Tag::Emphasis) => {
                out.push(Inline::Emphasis(self.parse_inlines(TagEnd::Emphasis)))
            }
            Event::Start(Tag::Strong) => {
                out.push(Inline::Strong(self.parse_inlines(TagEnd::Strong)))
            }
            Event::Start(Tag::Strikethrough) => {
                out.push(Inline::Strikethrough(self.parse_inlines(TagEnd::Strikethrough)))
            }
            Event::Start(Tag::Subscript) => {
                out.push(Inline::Subscript(self.parse_inlines(TagEnd::Subscript)))
            }
            Event::Start(Tag::Superscript) => {
                out.push(Inline::Superscript(self.parse_inlines(TagEnd::Superscript)))
            }
            Event::Start(Tag::Link { link_type, dest_url, title, .. }) => {
                let content = self.parse_inlines(TagEnd::Link);
                out.push(Inline::Link(Box::new(LinkInline {
                    dest: dest_url.into_string(),
                    title: title.into_string(),
                    email: matches!(link_type, LinkType::Email),
                    content,
                })));
            }
            Event::Start(Tag::Image { dest_url, title, .. }) => {
                let alt = self.parse_inlines(TagEnd::Image);
                out.push(Inline::Image(Box::new(ImageInline {
                    dest: dest_url.into_string(),
                    title: title.into_string(),
                    alt,
                })));
            }
            // Tags that cannot appear inline in our option set.
            Event::Start(_) => {
                let _ = self.skip_to_end();
            }
            _ => {}
        }
    }
}

enum Stop {
    End(TagEnd),
    Block,
}

fn is_block_tag(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::CodeBlock(..)
            | Tag::BlockQuote(..)
            | Tag::List(..)
            | Tag::Item
            | Tag::Table(..)
            | Tag::TableHead
            | Tag::TableRow
            | Tag::TableCell
            | Tag::FootnoteDefinition(..)
            | Tag::HtmlBlock
            | Tag::MetadataBlock(..)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
    )
}

fn is_inline_event(ev: &Event<'_>) -> bool {
    match ev {
        Event::Text(_)
        | Event::Code(_)
        | Event::InlineMath(_)
        | Event::DisplayMath(_)
        | Event::Html(_)
        | Event::InlineHtml(_)
        | Event::SoftBreak
        | Event::HardBreak
        | Event::FootnoteReference(_)
        | Event::TaskListMarker(_) => true,
        Event::Start(tag) => matches!(
            tag,
            Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Subscript
                | Tag::Superscript
                | Tag::Link { .. }
                | Tag::Image { .. }
        ),
        _ => false,
    }
}

/* ================================ text index ============================= */

fn block_text(block: &Block, out: &mut String) {
    match block {
        Block::Heading(h) => inlines_text(&h.inlines, out),
        Block::Paragraph(inlines) | Block::Inline(inlines) => inlines_text(inlines, out),
        Block::CodeBlock(c) => {
            for chunk in &c.chunks {
                out.push_str(chunk);
            }
        }
        Block::BlockQuote { children, .. }
        | Block::FootnoteDefinition { children, .. }
        | Block::ListItem(children) => {
            for child in children {
                block_text(child, out);
                out.push('\n');
            }
        }
        Block::List { items, .. } => {
            for item in items {
                block_text(item, out);
            }
        }
        Block::Table(t) => {
            for cell in &t.head {
                inlines_text(cell, out);
                out.push('\t');
            }
            out.push('\n');
            for row in &t.rows {
                for cell in row {
                    inlines_text(cell, out);
                    out.push('\t');
                }
                out.push('\n');
            }
        }
        Block::HtmlBlock(html) => out.push_str(html),
        Block::MetadataBlock { text, .. } => out.push_str(text),
        Block::DisplayMath(text) => out.push_str(text),
        Block::Rule => {}
    }
}

fn inlines_text(inlines: &[Inline], out: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text(t) | Inline::Code(t) | Inline::InlineMath(t) | Inline::DisplayMath(t) => {
                out.push_str(t)
            }
            Inline::Html(_) | Inline::InlineHtml(_) => {}
            Inline::SoftBreak => out.push('\n'),
            Inline::HardBreak => out.push('\n'),
            Inline::Rule => {}
            Inline::FootnoteReference(_) | Inline::TaskListMarker(_) => {}
            Inline::Emphasis(c)
            | Inline::Strong(c)
            | Inline::Strikethrough(c)
            | Inline::Subscript(c)
            | Inline::Superscript(c) => inlines_text(c, out),
            Inline::Link(l) => inlines_text(&l.content, out),
            Inline::Image(i) => inlines_text(&i.alt, out),
        }
    }
}

/* ================================ HTML backend =========================== */

#[derive(Clone, Copy, PartialEq)]
enum TableState {
    Head,
    Body,
}

struct HtmlWriter<'a> {
    out: &'a mut String,
    end_newline: bool,
    table_state: TableState,
    table_alignments: Vec<Alignment>,
    table_cell_index: usize,
    numbers: HashMap<String, usize>,
}

impl<'a> HtmlWriter<'a> {
    fn new(out: &'a mut String) -> Self {
        Self {
            out,
            end_newline: true,
            table_state: TableState::Head,
            table_alignments: Vec::new(),
            table_cell_index: 0,
            numbers: HashMap::new(),
        }
    }

    fn write(&mut self, s: &str) {
        self.out.push_str(s);
        if !s.is_empty() {
            self.end_newline = s.ends_with('\n');
        }
    }

    fn write_newline(&mut self) {
        self.end_newline = true;
        self.out.push('\n');
    }

    fn block(&mut self, block: &Block) {
        match block {
            Block::Heading(h) => {
                let Heading { level, id, classes, attrs, inlines } = &**h;
                if self.end_newline {
                    self.write("<");
                } else {
                    self.write("\n<");
                }
                let level = heading_name(*level);
                self.write(level);
                if let Some(id) = id {
                    self.write(" id=\"");
                    escape_html(&mut *self.out, id).ok();
                    self.write("\"");
                }
                let mut classes = classes.iter();
                if let Some(class) = classes.next() {
                    self.write(" class=\"");
                    escape_html(&mut *self.out, class).ok();
                    for class in classes {
                        self.write(" ");
                        escape_html(&mut *self.out, class).ok();
                    }
                    self.write("\"");
                }
                for (attr, value) in attrs {
                    self.write(" ");
                    escape_html(&mut *self.out, attr).ok();
                    if let Some(val) = value {
                        self.write("=\"");
                        escape_html(&mut *self.out, val).ok();
                        self.write("\"");
                    } else {
                        self.write("=\"\"");
                    }
                }
                self.write(">");
                self.inlines(inlines);
                self.write("</");
                self.write(level);
                self.write(">\n");
            }
            Block::Paragraph(inlines) => {
                if self.end_newline {
                    self.write("<p>");
                } else {
                    self.write("\n<p>");
                }
                self.inlines(inlines);
                self.write("</p>\n");
            }
            Block::Inline(inlines) => self.inlines(inlines),
            Block::CodeBlock(c) => {
                let CodeBlock { info, chunks } = &**c;
                if !self.end_newline {
                    self.write_newline();
                }
                let lang = info.as_deref().map(|i| i.split(' ').next().unwrap_or(""));
                match lang {
                    None | Some("") => self.write("<pre><code>"),
                    Some(lang) => {
                        self.write("<pre><code class=\"language-");
                        escape_html(&mut *self.out, lang).ok();
                        self.write("\">");
                    }
                }
                let highlight_lang = info
                    .as_deref()
                    .and_then(|i| i.split_whitespace().next())
                    .map(|s| s.to_ascii_lowercase());
                for chunk in chunks {
                    let highlighted = highlight_lang
                        .as_deref()
                        .map(|lang| highlight::highlight(chunk, lang));
                    match highlighted {
                        Some(highlight::Highlighted::Html(html)) => {
                            let ends_newline = html.ends_with('\n');
                            self.out.push_str(&html);
                            self.end_newline = ends_newline;
                        }
                        _ => {
                            escape_html_body_text(&mut *self.out, chunk).ok();
                            self.end_newline = chunk.ends_with('\n');
                        }
                    }
                }
                self.write("</code></pre>\n");
            }
            Block::BlockQuote { kind, children } => {
                let class_str = match kind {
                    None => "",
                    Some(kind) => match kind {
                        BlockQuoteKind::Note => " class=\"markdown-alert-note\"",
                        BlockQuoteKind::Tip => " class=\"markdown-alert-tip\"",
                        BlockQuoteKind::Important => " class=\"markdown-alert-important\"",
                        BlockQuoteKind::Warning => " class=\"markdown-alert-warning\"",
                        BlockQuoteKind::Caution => " class=\"markdown-alert-caution\"",
                    },
                };
                if self.end_newline {
                    self.write(&format!("<blockquote{}>\n", class_str));
                } else {
                    self.write(&format!("\n<blockquote{}>\n", class_str));
                }
                for child in children {
                    self.block(child);
                }
                self.write("</blockquote>\n");
            }
            Block::List { start, items } => {
                match start {
                    Some(1) => {
                        if self.end_newline {
                            self.write("<ol>\n");
                        } else {
                            self.write("\n<ol>\n");
                        }
                    }
                    Some(start) => {
                        if self.end_newline {
                            self.write("<ol start=\"");
                        } else {
                            self.write("\n<ol start=\"");
                        }
                        self.write(&start.to_string());
                        self.write("\">\n");
                    }
                    None => {
                        if self.end_newline {
                            self.write("<ul>\n");
                        } else {
                            self.write("\n<ul>\n");
                        }
                    }
                }
                for item in items {
                    self.block(item);
                }
                match start {
                    Some(_) => self.write("</ol>\n"),
                    None => self.write("</ul>\n"),
                }
            }
            Block::ListItem(children) => {
                if self.end_newline {
                    self.write("<li>");
                } else {
                    self.write("\n<li>");
                }
                for child in children {
                    self.block(child);
                }
                self.write("</li>\n");
            }
            Block::Table(t) => {
                let TableBlock { alignments, head, rows } = &**t;
                self.table_alignments = alignments.clone();
                self.table_state = TableState::Head;
                self.table_cell_index = 0;
                self.write("<table>");
                self.write("<thead><tr>");
                for cell in head {
                    self.table_cell();
                    self.inlines(cell);
                    self.write("</th>");
                    self.table_cell_index += 1;
                }
                self.write("</tr></thead><tbody>\n");
                self.table_state = TableState::Body;
                for row in rows {
                    self.table_cell_index = 0;
                    self.write("<tr>");
                    for cell in row {
                        self.table_cell();
                        self.inlines(cell);
                        self.write("</td>");
                        self.table_cell_index += 1;
                    }
                    self.write("</tr>\n");
                }
                self.write("</tbody></table>\n");
            }
            Block::FootnoteDefinition { name, children } => {
                if self.end_newline {
                    self.write("<div class=\"footnote-definition\" id=\"");
                } else {
                    self.write("\n<div class=\"footnote-definition\" id=\"");
                }
                escape_html(&mut *self.out, name).ok();
                self.write("\"><sup class=\"footnote-definition-label\">");
                let number = self.number(name);
                self.write(&number.to_string());
                self.write("</sup>");
                for child in children {
                    self.block(child);
                }
                self.write("</div>\n");
            }
            Block::HtmlBlock(html) => self.write(html),
            Block::MetadataBlock { .. } => {}
            Block::Rule => {
                if self.end_newline {
                    self.write("<hr />\n");
                } else {
                    self.write("\n<hr />\n");
                }
            }
            Block::DisplayMath(text) => {
                self.write(r#"<span class="math math-display">"#);
                escape_html(&mut *self.out, text).ok();
                self.write("</span>");
            }
        }
    }

    fn table_cell(&mut self) {
        match self.table_state {
            TableState::Head => self.write("<th"),
            TableState::Body => self.write("<td"),
        }
        match self.table_alignments.get(self.table_cell_index) {
            Some(Alignment::Left) => self.write(" style=\"text-align: left\">"),
            Some(Alignment::Center) => self.write(" style=\"text-align: center\">"),
            Some(Alignment::Right) => self.write(" style=\"text-align: right\">"),
            _ => self.write(">"),
        }
    }

    fn number(&mut self, name: &str) -> usize {
        let len = self.numbers.len() + 1;
        *self.numbers.entry(name.to_string()).or_insert(len)
    }

    fn inlines(&mut self, inlines: &[Inline]) {
        for inline in inlines {
            match inline {
                Inline::Text(text) => {
                    escape_html_body_text(&mut *self.out, text).ok();
                    self.end_newline = text.ends_with('\n');
                }
                Inline::Code(text) => {
                    self.write("<code>");
                    escape_html_body_text(&mut *self.out, text).ok();
                    self.write("</code>");
                }
                Inline::InlineMath(text) => {
                    self.write(r#"<span class="math math-inline">"#);
                    escape_html(&mut *self.out, text).ok();
                    self.write("</span>");
                }
                Inline::DisplayMath(text) => {
                    self.write(r#"<span class="math math-display">"#);
                    escape_html(&mut *self.out, text).ok();
                    self.write("</span>");
                }
                Inline::Html(html) | Inline::InlineHtml(html) => self.write(html),
                Inline::SoftBreak => self.write_newline(),
                Inline::HardBreak => self.write("<br />\n"),
                Inline::Rule => {
                    if self.end_newline {
                        self.write("<hr />\n");
                    } else {
                        self.write("\n<hr />\n");
                    }
                }
                Inline::FootnoteReference(name) => {
                    self.write("<sup class=\"footnote-reference\"><a href=\"#");
                    escape_html(&mut *self.out, name).ok();
                    self.write("\">");
                    let number = self.number(name);
                    self.write(&number.to_string());
                    self.write("</a></sup>");
                }
                Inline::TaskListMarker(true) => {
                    self.write("<input disabled=\"\" type=\"checkbox\" checked=\"\"/>\n")
                }
                Inline::TaskListMarker(false) => {
                    self.write("<input disabled=\"\" type=\"checkbox\"/>\n")
                }
                Inline::Emphasis(children) => {
                    self.write("<em>");
                    self.inlines(children);
                    self.write("</em>");
                }
                Inline::Strong(children) => {
                    self.write("<strong>");
                    self.inlines(children);
                    self.write("</strong>");
                }
                Inline::Strikethrough(children) => {
                    self.write("<del>");
                    self.inlines(children);
                    self.write("</del>");
                }
                Inline::Subscript(children) => {
                    self.write("<sub>");
                    self.inlines(children);
                    self.write("</sub>");
                }
                Inline::Superscript(children) => {
                    self.write("<sup>");
                    self.inlines(children);
                    self.write("</sup>");
                }
                Inline::Link(l) => {
                    let LinkInline { dest, title, email, content } = &**l;
                    if *email {
                        self.write("<a href=\"mailto:");
                    } else {
                        self.write("<a href=\"");
                    }
                    escape_href(&mut *self.out, dest).ok();
                    if !title.is_empty() {
                        self.write("\" title=\"");
                        escape_html(&mut *self.out, title).ok();
                    }
                    self.write("\">");
                    self.inlines(content);
                    self.write("</a>");
                }
                Inline::Image(i) => {
                    let ImageInline { dest, title, alt } = &**i;
                    self.write("<img src=\"");
                    escape_href(&mut *self.out, dest).ok();
                    self.write("\" alt=\"");
                    self.raw_text(alt);
                    if !title.is_empty() {
                        self.write("\" title=\"");
                        escape_html(&mut *self.out, title).ok();
                    }
                    self.write("\" />");
                }
            }
        }
    }

    /// Image alt text: pulldown's `raw_text`, i.e. the text content of the
    /// subtree with markup flattened.
    fn raw_text(&mut self, inlines: &[Inline]) {
        for inline in inlines {
            match inline {
                Inline::Text(t) | Inline::Code(t) | Inline::InlineHtml(t) => {
                    escape_html(&mut *self.out, t).ok();
                    self.end_newline = t.ends_with('\n');
                }
                Inline::Html(_) => {}
                Inline::InlineMath(t) => {
                    self.write("$");
                    escape_html(&mut *self.out, t).ok();
                    self.write("$");
                }
                Inline::DisplayMath(t) => {
                    self.write("$$");
                    escape_html(&mut *self.out, t).ok();
                    self.write("$$");
                }
                Inline::SoftBreak | Inline::HardBreak | Inline::Rule => self.write(" "),
                Inline::FootnoteReference(name) => {
                    let number = self.number(name);
                    self.write(&format!("[{}]", number));
                }
                Inline::TaskListMarker(true) => self.write("[x]"),
                Inline::TaskListMarker(false) => self.write("[ ]"),
                Inline::Emphasis(c)
                | Inline::Strong(c)
                | Inline::Strikethrough(c)
                | Inline::Subscript(c)
                | Inline::Superscript(c) => self.raw_text(c),
                Inline::Link(l) => self.raw_text(&l.content),
                Inline::Image(i) => self.raw_text(&i.alt),
            }
        }
    }
}

fn heading_name(level: HeadingLevel) -> &'static str {
    match level {
        HeadingLevel::H1 => "h1",
        HeadingLevel::H2 => "h2",
        HeadingLevel::H3 => "h3",
        HeadingLevel::H4 => "h4",
        HeadingLevel::H5 => "h5",
        HeadingLevel::H6 => "h6",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_index_flattens_markup() {
        let document = Document::parse(
            "# Title\n\nHello **bold** `code` [link](x.md) and ![alt](i.png).\n\n```rust\nfn f() {}\n```\n",
        );
        for want in ["Title", "Hello bold code link and alt.", "fn f() {}"] {
            assert!(document.text.contains(want), "missing {want:?} in {:?}", document.text);
        }
        for unwanted in ["**", "<h1>", "](", "```"] {
            assert!(!document.text.contains(unwanted), "{unwanted:?} leaked into the text index");
        }
    }

    #[test]
    fn spans_cover_every_top_level_block() {
        let document = Document::parse(
            "# a\n\npara\n\n- x\n- y\n\n> q\n\n```rust\ncode\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        );
        assert_eq!(document.spans.len(), document.blocks.len());
        assert_eq!(
            document.spans.iter().map(|s| s.kind).collect::<Vec<_>>(),
            ["heading", "paragraph", "list", "quote", "code", "table"]
        );
        for (index, span) in document.spans.iter().enumerate() {
            assert_eq!(span.index, index);
            assert!(span.start_line < span.end_line, "{span:?}");
        }
    }
}
