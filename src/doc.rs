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

pub struct Document {
    pub blocks: Vec<Block>,
    pub spans: Vec<BlockSpan>,
    /// Plain text of the document, no markup.
    pub text: String,
}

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
        #[allow(dead_code)] // model fidelity: the HTML backend deliberately hides it
        kind: MetadataBlockKind,
        text: String,
    },
    Rule,
    DisplayMath(String),
}

pub struct Heading {
    pub level: HeadingLevel,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub attrs: Vec<(String, Option<String>)>,
    pub inlines: Vec<Inline>,
}

pub struct CodeBlock {
    /// Full fence info string (None for indented code).
    pub info: Option<String>,
    /// Text arrives in chunks; each chunk is highlighted independently to
    /// match the event-stream writer byte for byte.
    pub chunks: Vec<String>,
}

pub struct TableBlock {
    pub alignments: Vec<Alignment>,
    pub head: Vec<Vec<Inline>>,
    pub rows: Vec<Vec<Vec<Inline>>>,
}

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

pub struct LinkInline {
    pub dest: String,
    pub title: String,
    pub email: bool,
    pub content: Vec<Inline>,
}

pub struct ImageInline {
    pub dest: String,
    pub title: String,
    pub alt: Vec<Inline>,
}

impl Document {
    pub fn parse(md: &str) -> Document {
        Builder::new(md).run()
    }

    /// Render the model to the app's HTML fragment (without the base-URL and
    /// table post-passes, which stay in `main.rs`). Consumes the model so each
    /// block's memory is released as the output grows instead of peaking at
    /// tree + full output.
    pub fn to_html(mut self) -> String {
        std::mem::take(&mut self.spans);
        std::mem::take(&mut self.text);
        let mut blocks = std::mem::take(&mut self.blocks);
        // Pop in document order, then free each block iteratively: dropping a
        // deeply nested block normally would recurse.
        blocks.reverse();
        let mut out = String::new();
        let mut drained = Vec::new();
        let mut index = 0;
        // One writer for the whole document: footnote numbering is
        // document-wide (a per-block writer would restart at 1 and label two
        // different footnotes "1").
        let mut writer = HtmlWriter::new(&mut out);
        while let Some(block) = blocks.pop() {
            writer.write("<div class=\"md-block\" data-blk=\"");
            writer.write(&index.to_string());
            writer.write("\">");
            // The old code wrote the wrapper directly into the string and then
            // created a fresh writer, so the block itself starts from a clean
            // state; reset after the wrapper to keep that exact output.
            writer.begin_block();
            writer.block(&block);
            writer.write("</div>\n");
            let mut one = vec![block];
            drain_model(&mut one, &mut drained);
            index += 1;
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

fn tag_kind(tag: &Tag<'_>) -> Option<&'static str> {
    Some(match tag {
        Tag::Heading { .. } => "heading",
        Tag::Paragraph => "paragraph",
        Tag::CodeBlock(..) => "code",
        Tag::BlockQuote(..) => "quote",
        Tag::List(..) => "list",
        Tag::Table(..) => "table",
        Tag::FootnoteDefinition(..) => "footnote",
        Tag::HtmlBlock => "html",
        Tag::MetadataBlock(..) => "frontmatter",
        Tag::DefinitionList => "deflist",
        _ => return None,
    })
}

/// Fast path for the editor's block index: the same top-level span contract as
/// the model, without building blocks, inlines or the text index. Equality with
/// `Document::parse(md).spans` is pinned by a test.
pub fn spans_only(md: &str) -> Vec<BlockSpan> {
    use pulldown_cmark::{Event, Parser};
    let opts = md_options();
    let table = line_table(md);
    let lines: Vec<&str> = md.split('\n').collect();
    let trim_end = |start_line: usize, mut end_line: usize| -> usize {
        while end_line > start_line && lines[end_line - 1].trim().is_empty() {
            end_line -= 1;
        }
        end_line
    };
    let make = |range: &Range<usize>, kind: &'static str, index: usize| -> BlockSpan {
        let start_line = line_of(&table, range.start);
        let end_line = trim_end(
            start_line,
            line_of(&table, range.end.saturating_sub(1).max(range.start)) + 1,
        );
        BlockSpan {
            index,
            kind,
            start_line,
            end_line,
        }
    };
    let mut spans: Vec<BlockSpan> = Vec::new();
    let mut depth: i32 = 0;
    let mut open: Vec<Option<&'static str>> = Vec::new();
    for (ev, range) in Parser::new_ext(md, opts).into_offset_iter() {
        match ev {
            Event::Start(ref tag) => {
                if depth == 0 {
                    open.push(tag_kind(tag));
                } else {
                    open.push(None);
                }
                depth += 1;
            }
            Event::End(_) => {
                depth -= 1;
                if let Some(Some(kind)) = open.pop() {
                    if depth == 0 {
                        let index = spans.len();
                        spans.push(make(&range, kind, index));
                    }
                }
            }
            Event::Rule => {
                if depth == 0 {
                    let index = spans.len();
                    spans.push(make(&range, "rule", index));
                }
            }
            Event::DisplayMath(_) => {
                if depth == 0 {
                    let index = spans.len();
                    spans.push(make(&range, "math", index));
                }
            }
            _ => {}
        }
    }
    spans
}

/* ================================ builder ================================ */

struct Builder<'a> {
    iter: pulldown_cmark::OffsetIter<'a>,
    lines: Vec<&'a str>,
    table: Vec<usize>,
    frames: Vec<Frame>,
    blocks: Vec<Block>,
    spans: Vec<BlockSpan>,
}

/// One open container during the iterative build. Recursion is replaced by
/// this explicit stack so a 2 KB paste of 10,000 nested quotes cannot exhaust
/// the thread stack (the old event writer was iterative; the model must be too).
enum Frame {
    Blocks {
        out: Vec<Block>,
        /// Bare inline content of a tight list item, flushed as Block::Inline.
        pending: Vec<Inline>,
        build: BlockBuild,
        span: Option<(usize, &'static str)>,
    },
    Inlines {
        out: Vec<Inline>,
        end: TagEnd,
        wrap: Wrap,
        span: Option<(usize, &'static str)>,
    },
    List {
        start: Option<u64>,
        items: Vec<Block>,
        span: Option<(usize, &'static str)>,
    },
    Table {
        alignments: Vec<Alignment>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
        span: Option<(usize, &'static str)>,
    },
    TableRow {
        cells: Vec<Vec<Inline>>,
        head: bool,
    },
    Code {
        info: Option<String>,
        chunks: Vec<String>,
        span: Option<(usize, &'static str)>,
    },
    Html {
        html: String,
        span: Option<(usize, &'static str)>,
    },
    Metadata {
        kind: MetadataBlockKind,
        text: String,
        span: Option<(usize, &'static str)>,
    },
    Skip {
        depth: usize,
    },
}

enum BlockBuild {
    Quote(Option<BlockQuoteKind>),
    Footnote(String),
    Item,
}

enum Wrap {
    None,
    Heading(Heading),
    Emphasis,
    Strong,
    Strikethrough,
    Subscript,
    Superscript,
    Link {
        dest: String,
        title: String,
        email: bool,
    },
    Image {
        dest: String,
        title: String,
    },
}

impl<'a> Builder<'a> {
    fn new(md: &'a str) -> Self {
        Self {
            iter: Parser::new_ext(md, md_options()).into_offset_iter(),
            lines: md.split('\n').collect(),
            table: line_table(md),
            frames: Vec::new(),
            blocks: Vec::new(),
            spans: Vec::new(),
        }
    }

    fn run(mut self) -> Document {
        while let Some((ev, range)) = self.iter.next() {
            self.event(ev, range);
        }
        while !self.frames.is_empty() {
            self.pop(Range { start: 0, end: 0 });
        }
        let text = document_text(&self.blocks);
        Document {
            blocks: self.blocks,
            spans: self.spans,
            text,
        }
    }

    fn event(&mut self, ev: Event<'a>, range: Range<usize>) {
        match ev {
            Event::Start(tag) => self.start(tag, range),
            Event::End(_) => self.pop(range),
            Event::Text(t) => match self.frames.last_mut() {
                Some(Frame::Code { chunks, .. }) => chunks.push(t.into_string()),
                Some(Frame::Html { html, .. }) => {
                    escape_html_body_text(html, &t).ok();
                }
                Some(Frame::Metadata { text, .. }) => text.push_str(&t),
                Some(Frame::Skip { .. }) => {}
                _ => self.push_inline(Inline::Text(t.into_string())),
            },
            Event::Code(t) => self.push_inline(Inline::Code(t.into_string())),
            Event::InlineMath(t) => self.push_inline(Inline::InlineMath(t.into_string())),
            Event::DisplayMath(t) => {
                if self.in_inline_context() {
                    self.push_inline(Inline::DisplayMath(t.into_string()));
                } else {
                    self.push_leaf_block(Block::DisplayMath(t.into_string()), range, "math");
                }
            }
            Event::Html(h) => match self.frames.last_mut() {
                Some(Frame::Html { html, .. }) => html.push_str(&sanitize::raw_html(&h)),
                _ => self.push_inline(Inline::Html(sanitize::raw_html(&h))),
            },
            Event::InlineHtml(h) => match self.frames.last_mut() {
                Some(Frame::Html { html, .. }) => html.push_str(&sanitize::raw_html(&h)),
                _ => self.push_inline(Inline::InlineHtml(sanitize::raw_html(&h))),
            },
            Event::SoftBreak => self.push_inline(Inline::SoftBreak),
            Event::HardBreak => self.push_inline(Inline::HardBreak),
            Event::Rule => {
                if self.in_inline_context() {
                    self.push_inline(Inline::Rule);
                } else if self.frames.is_empty() {
                    self.push_leaf_block(Block::Rule, range, "rule");
                } else {
                    self.push_block(Block::Rule);
                }
            }
            Event::FootnoteReference(name) => {
                self.push_inline(Inline::FootnoteReference(name.into_string()))
            }
            Event::TaskListMarker(done) => self.push_inline(Inline::TaskListMarker(done)),
        }
    }

    fn start(&mut self, tag: Tag<'a>, range: Range<usize>) {
        if let Some(Frame::Skip { depth }) = self.frames.last_mut() {
            *depth += 1;
            return;
        }
        let top_level = self.frames.is_empty();
        let span = |kind: &'static str| {
            if top_level {
                Some((range.start, kind))
            } else {
                None
            }
        };
        match tag {
            Tag::Paragraph => self.push_inlines(TagEnd::Paragraph, Wrap::None, span("paragraph")),
            Tag::Heading {
                level,
                id,
                classes,
                attrs,
            } => {
                let heading = Heading {
                    level,
                    id: id.map(|s| s.into_string()),
                    classes: classes.into_iter().map(|s| s.into_string()).collect(),
                    attrs: attrs
                        .into_iter()
                        .map(|(k, v)| (k.into_string(), v.map(|v| v.into_string())))
                        .collect(),
                    inlines: Vec::new(),
                };
                self.push_inlines(TagEnd::Heading(level), Wrap::Heading(heading), span("heading"));
            }
            Tag::BlockQuote(kind) => self.push_blocks(BlockBuild::Quote(kind), span("quote")),
            Tag::Item => self.push_blocks(BlockBuild::Item, None),
            Tag::FootnoteDefinition(name) => self
                .push_blocks(BlockBuild::Footnote(name.into_string()), span("footnote")),
            Tag::List(start) => self.frames.push(Frame::List {
                start,
                items: Vec::new(),
                span: span("list"),
            }),
            Tag::Table(alignments) => self.frames.push(Frame::Table {
                alignments,
                head: Vec::new(),
                rows: Vec::new(),
                span: span("table"),
            }),
            Tag::TableHead => self.frames.push(Frame::TableRow {
                cells: Vec::new(),
                head: true,
            }),
            Tag::TableRow => self.frames.push(Frame::TableRow {
                cells: Vec::new(),
                head: false,
            }),
            Tag::TableCell => self.push_inlines(TagEnd::TableCell, Wrap::None, None),
            Tag::CodeBlock(kind) => {
                let info = match kind {
                    CodeBlockKind::Fenced(info) => Some(info.into_string()),
                    CodeBlockKind::Indented => None,
                };
                self.frames.push(Frame::Code {
                    info,
                    chunks: Vec::new(),
                    span: span("code"),
                });
            }
            Tag::HtmlBlock => self.frames.push(Frame::Html {
                html: String::new(),
                span: span("html"),
            }),
            Tag::MetadataBlock(kind) => self.frames.push(Frame::Metadata {
                kind,
                text: String::new(),
                span: span("frontmatter"),
            }),
            Tag::Emphasis => self.push_inlines(TagEnd::Emphasis, Wrap::Emphasis, None),
            Tag::Strong => self.push_inlines(TagEnd::Strong, Wrap::Strong, None),
            Tag::Strikethrough => {
                self.push_inlines(TagEnd::Strikethrough, Wrap::Strikethrough, None)
            }
            Tag::Subscript => self.push_inlines(TagEnd::Subscript, Wrap::Subscript, None),
            Tag::Superscript => self.push_inlines(TagEnd::Superscript, Wrap::Superscript, None),
            Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            } => self.push_inlines(
                TagEnd::Link,
                Wrap::Link {
                    dest: dest_url.into_string(),
                    title: title.into_string(),
                    email: matches!(link_type, LinkType::Email),
                },
                None,
            ),
            Tag::Image {
                dest_url, title, ..
            } => self.push_inlines(
                TagEnd::Image,
                Wrap::Image {
                    dest: dest_url.into_string(),
                    title: title.into_string(),
                },
                None,
            ),
            _ => self.frames.push(Frame::Skip { depth: 0 }),
        }
    }

    fn push_blocks(&mut self, build: BlockBuild, span: Option<(usize, &'static str)>) {
        self.frames.push(Frame::Blocks {
            out: Vec::new(),
            pending: Vec::new(),
            build,
            span,
        });
    }

    fn push_inlines(
        &mut self,
        end: TagEnd,
        wrap: Wrap,
        span: Option<(usize, &'static str)>,
    ) {
        self.frames.push(Frame::Inlines {
            out: Vec::new(),
            end,
            wrap,
            span,
        });
    }

    fn in_inline_context(&self) -> bool {
        matches!(self.frames.last(), Some(Frame::Inlines { .. }))
    }

    /// Pop the innermost frame, folding it into its parent. The event stream is
    /// balanced, so any End closes the current frame.
    fn pop(&mut self, range: Range<usize>) {
        let Some(frame) = self.frames.pop() else {
            return;
        };
        match frame {
            Frame::Skip { depth } => {
                if depth > 0 {
                    self.frames.push(Frame::Skip { depth: depth - 1 });
                }
            }
            Frame::Inlines {
                out,
                end,
                wrap,
                span,
            } => match end {
                TagEnd::Paragraph => {
                    self.push_block(Block::Paragraph(out));
                    self.record(span, range.end);
                }
                TagEnd::Heading(_) => {
                    if let Wrap::Heading(mut heading) = wrap {
                        heading.inlines = out;
                        self.push_block(Block::Heading(Box::new(heading)));
                    }
                    self.record(span, range.end);
                }
                TagEnd::TableCell => {
                    if let Some(Frame::TableRow { cells, .. }) = self.frames.last_mut() {
                        cells.push(out);
                    }
                }
                TagEnd::Emphasis => self.push_inline(Inline::Emphasis(out)),
                TagEnd::Strong => self.push_inline(Inline::Strong(out)),
                TagEnd::Strikethrough => self.push_inline(Inline::Strikethrough(out)),
                TagEnd::Subscript => self.push_inline(Inline::Subscript(out)),
                TagEnd::Superscript => self.push_inline(Inline::Superscript(out)),
                TagEnd::Link => {
                    if let Wrap::Link {
                        dest,
                        title,
                        email,
                    } = wrap
                    {
                        self.push_inline(Inline::Link(Box::new(LinkInline {
                            dest,
                            title,
                            email,
                            content: out,
                        })));
                    }
                }
                TagEnd::Image => {
                    if let Wrap::Image { dest, title } = wrap {
                        self.push_inline(Inline::Image(Box::new(ImageInline {
                            dest,
                            title,
                            alt: out,
                        })));
                    }
                }
                _ => {}
            },
            Frame::Blocks {
                mut out,
                pending,
                build,
                span,
            } => {
                if !pending.is_empty() {
                    out.push(Block::Inline(pending));
                }
                match build {
                    BlockBuild::Quote(kind) => {
                        self.push_block(Block::BlockQuote { kind, children: out })
                    }
                    BlockBuild::Footnote(name) => self
                        .push_block(Block::FootnoteDefinition { name, children: out }),
                    BlockBuild::Item => self.push_block(Block::ListItem(out)),
                }
                self.record(span, range.end);
            }
            Frame::List { start, items, span } => {
                self.push_block(Block::List { start, items });
                self.record(span, range.end);
            }
            Frame::Table {
                alignments,
                head,
                rows,
                span,
            } => {
                self.push_block(Block::Table(Box::new(TableBlock {
                    alignments,
                    head,
                    rows,
                })));
                self.record(span, range.end);
            }
            Frame::TableRow { cells, head } => {
                if let Some(Frame::Table { head: table_head, rows, .. }) = self.frames.last_mut() {
                    if head {
                        *table_head = cells;
                    } else {
                        rows.push(cells);
                    }
                }
            }
            Frame::Code { info, chunks, span } => {
                self.push_block(Block::CodeBlock(Box::new(CodeBlock { info, chunks })));
                self.record(span, range.end);
            }
            Frame::Html { html, span } => {
                self.push_block(Block::HtmlBlock(html));
                self.record(span, range.end);
            }
            Frame::Metadata { kind, text, span } => {
                self.push_block(Block::MetadataBlock { kind, text });
                self.record(span, range.end);
            }
        }
    }

    fn push_block(&mut self, block: Block) {
        match self.frames.last_mut() {
            None => self.blocks.push(block),
            Some(Frame::Blocks { out, pending, .. }) => {
                if !pending.is_empty() {
                    out.push(Block::Inline(std::mem::take(pending)));
                }
                out.push(block);
            }
            Some(Frame::List { items, .. }) => items.push(block),
            _ => {}
        }
    }

    fn push_inline(&mut self, inline: Inline) {
        let dest = match self.frames.last_mut() {
            Some(Frame::Inlines { out, .. }) => out,
            Some(Frame::Blocks { pending, .. }) => pending,
            _ => return,
        };
        if let Inline::Text(text) = inline {
            if let Some(Inline::Text(prev)) = dest.last_mut() {
                prev.push_str(&text);
            } else {
                dest.push(Inline::Text(text));
            }
        } else {
            dest.push(inline);
        }
    }

    fn push_leaf_block(&mut self, block: Block, range: Range<usize>, kind: &'static str) {
        self.push_block(block);
        if self.frames.is_empty() {
            self.record(Some((range.start, kind)), range.end);
        }
    }

    fn record(&mut self, span: Option<(usize, &'static str)>, end: usize) {
        let Some((start, kind)) = span else {
            return;
        };
        let start_line = line_of(&self.table, start);
        let end_line = self.trim_end(
            start_line,
            line_of(&self.table, end.saturating_sub(1).max(start)) + 1,
        );
        self.spans.push(BlockSpan {
            index: self.spans.len(),
            kind,
            start_line,
            end_line,
        });
    }

    fn trim_end(&self, start_line: usize, mut end_line: usize) -> usize {
        while end_line > start_line && self.lines[end_line - 1].trim().is_empty() {
            end_line -= 1;
        }
        end_line
    }
}

/* ================================ text index ============================= */

/// Plain text of the document, walked iteratively for the same reason as the
/// builder: the model can be nested arbitrarily deep.
fn document_text(blocks: &[Block]) -> String {
    enum Task<'a> {
        Block(&'a Block),
        Inline(&'a Inline),
        Inlines(&'a [Inline]),
        Str(&'static str),
        Newline,
    }
    let mut out = String::new();
    let mut stack: Vec<Task<'_>> = Vec::new();
    for block in blocks.iter().rev() {
        stack.push(Task::Newline);
        stack.push(Task::Block(block));
    }
    while let Some(task) = stack.pop() {
        match task {
            Task::Block(block) => match block {
                Block::Heading(h) => stack.push(Task::Inlines(&h.inlines)),
                Block::Paragraph(inlines) | Block::Inline(inlines) => {
                    stack.push(Task::Inlines(inlines))
                }
                Block::CodeBlock(code) => {
                    for chunk in &code.chunks {
                        out.push_str(chunk);
                    }
                }
                Block::BlockQuote { children, .. }
                | Block::FootnoteDefinition { children, .. }
                | Block::ListItem(children) => {
                    for child in children.iter().rev() {
                        stack.push(Task::Newline);
                        stack.push(Task::Block(child));
                    }
                }
                Block::List { items, .. } => {
                    for item in items.iter().rev() {
                        stack.push(Task::Block(item));
                    }
                }
                Block::Table(table) => {
                    for row in table.rows.iter().rev() {
                        stack.push(Task::Newline);
                        for cell in row.iter().rev() {
                            stack.push(Task::Str("\t"));
                            stack.push(Task::Inlines(cell));
                        }
                    }
                    stack.push(Task::Newline);
                    for cell in table.head.iter().rev() {
                        stack.push(Task::Str("\t"));
                        stack.push(Task::Inlines(cell));
                    }
                }
                Block::HtmlBlock(html) => out.push_str(&sanitize::raw_text(html)),
                Block::MetadataBlock { text, .. } => out.push_str(text),
                Block::DisplayMath(text) => out.push_str(text),
                Block::Rule => {}
            },
            Task::Inlines(inlines) => {
                for inline in inlines.iter().rev() {
                    stack.push(Task::Inline(inline));
                }
            }
            Task::Inline(inline) => match inline {
                Inline::Text(t)
                | Inline::Code(t)
                | Inline::InlineMath(t)
                | Inline::DisplayMath(t) => out.push_str(t),
                Inline::Html(html) | Inline::InlineHtml(html) => {
                    out.push_str(&sanitize::raw_text(html))
                }
                Inline::SoftBreak | Inline::HardBreak => out.push('\n'),
                Inline::Rule
                | Inline::FootnoteReference(_)
                | Inline::TaskListMarker(_) => {}
                Inline::Emphasis(children)
                | Inline::Strong(children)
                | Inline::Strikethrough(children)
                | Inline::Subscript(children)
                | Inline::Superscript(children) => stack.push(Task::Inlines(children)),
                Inline::Link(link) => stack.push(Task::Inlines(&link.content)),
                Inline::Image(image) => stack.push(Task::Inlines(&image.alt)),
            },
            Task::Str(text) => out.push_str(text),
            Task::Newline => out.push('\n'),
        }
    }
    out
}

/// Drop a nested model without recursing: Rust's derived drop would walk the
/// tree on the stack and abort on deep documents.
fn drain_model(blocks: &mut Vec<Block>, inlines: &mut Vec<Inline>) {
    while let Some(block) = blocks.pop() {
        match block {
            Block::BlockQuote { children, .. }
            | Block::FootnoteDefinition { children, .. }
            | Block::ListItem(children) => blocks.extend(children),
            Block::List { items, .. } => blocks.extend(items),
            Block::Heading(heading) => inlines.extend(heading.inlines),
            Block::Paragraph(content) | Block::Inline(content) => inlines.extend(content),
            Block::Table(table) => {
                for cell in table.head {
                    inlines.extend(cell);
                }
                for row in table.rows {
                    for cell in row {
                        inlines.extend(cell);
                    }
                }
            }
            _ => {}
        }
        while let Some(inline) = inlines.pop() {
            match inline {
                Inline::Emphasis(children)
                | Inline::Strong(children)
                | Inline::Strikethrough(children)
                | Inline::Subscript(children)
                | Inline::Superscript(children) => inlines.extend(children),
                Inline::Link(link) => inlines.extend(link.content),
                Inline::Image(image) => inlines.extend(image.alt),
                _ => {}
            }
        }
    }
}

/// The plain text of an image's alt content, exactly as the HTML renderer
/// puts it in the `alt` attribute (the `RawText` task above): math keeps its
/// delimiters, breaks become spaces, footnote references their number, and a
/// nested image contributes its own alt. This is what a browser copies for
/// an `<img>`. Only the native renderer needs it: the HTML renderer writes
/// the attribute directly.
#[cfg(feature = "native")]
pub fn alt_text(inlines: &[Inline], mut footnote: impl FnMut(&str) -> usize) -> String {
    enum Job<'a> {
        List(&'a [Inline]),
        One(&'a Inline),
    }
    let mut out = String::new();
    let mut stack: Vec<Job> = vec![Job::List(inlines)];
    while let Some(job) = stack.pop() {
        match job {
            Job::List(list) => stack.extend(list.iter().rev().map(Job::One)),
            Job::One(inline) => match inline {
                Inline::Text(t) | Inline::Code(t) | Inline::InlineHtml(t) => out.push_str(t),
                Inline::Html(_) => {}
                Inline::InlineMath(t) => {
                    out.push('$');
                    out.push_str(t);
                    out.push('$');
                }
                Inline::DisplayMath(t) => {
                    out.push_str("$$");
                    out.push_str(t);
                    out.push_str("$$");
                }
                Inline::SoftBreak | Inline::HardBreak | Inline::Rule => out.push(' '),
                Inline::FootnoteReference(name) => {
                    out.push_str(&format!("[{}]", footnote(name)));
                }
                Inline::TaskListMarker(true) => out.push_str("[x]"),
                Inline::TaskListMarker(false) => out.push_str("[ ]"),
                Inline::Emphasis(children)
                | Inline::Strong(children)
                | Inline::Strikethrough(children)
                | Inline::Subscript(children)
                | Inline::Superscript(children) => stack.push(Job::List(children)),
                Inline::Link(link) => stack.push(Job::List(&link.content)),
                Inline::Image(image) => stack.push(Job::List(&image.alt)),
            },
        }
    }
    out
}

impl Drop for Document {
    fn drop(&mut self) {
        let mut blocks = std::mem::take(&mut self.blocks);
        let mut inlines = Vec::new();
        drain_model(&mut blocks, &mut inlines);
    }
}

/// Plain text of a block sequence (no markup), for the native renderer's
/// flattening fallback and any other content-only consumer.
#[cfg(feature = "native")]
pub fn text_of_blocks(blocks: &[Block]) -> String {
    document_text(blocks)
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

/// One unit of emission. The stack of tasks replaces recursion so deeply
/// nested documents cannot overflow the thread stack.
enum Task<'d> {
    Block(&'d Block),
    Inline(&'d Inline),
    InlineList(&'d [Inline]),
    BlockList(&'d [Block]),
    Literal(&'static str),
    Owned(String),
    CellStart(bool),
    CellEnd(bool),
    RowStart,
    RowEnd,
    TableHeadEnd,
    FootnoteDefStart(&'d str),
    FootnoteRef(&'d str),
    LinkOpen(&'d LinkInline),
    Image(&'d ImageInline),
    RawTextList(&'d [Inline]),
    RawText(&'d Inline),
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

    /// Reset the state that belongs to one top-level block, keeping the
    /// document-wide footnote numbers.
    fn begin_block(&mut self) {
        self.end_newline = true;
        self.table_state = TableState::Head;
        self.table_alignments.clear();
        self.table_cell_index = 0;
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
        self.emit(Task::Block(block));
    }

    fn emit<'d>(&mut self, first: Task<'d>) {
        let mut stack = vec![first];
        while let Some(task) = stack.pop() {
            match task {
                Task::Block(block) => self.block_task(block, &mut stack),
                Task::Inline(inline) => self.inline_task(inline, &mut stack),
                Task::InlineList(list) => {
                    for inline in list.iter().rev() {
                        stack.push(Task::Inline(inline));
                    }
                }
                Task::BlockList(list) => {
                    for block in list.iter().rev() {
                        stack.push(Task::Block(block));
                    }
                }
                Task::Literal(text) => self.write(text),
                Task::Owned(text) => self.write(&text),
                Task::CellStart(head) => {
                    self.write(if head { "<th" } else { "<td" });
                    match self.table_alignments.get(self.table_cell_index) {
                        Some(Alignment::Left) => self.write(" style=\"text-align: left\">"),
                        Some(Alignment::Center) => self.write(" style=\"text-align: center\">"),
                        Some(Alignment::Right) => self.write(" style=\"text-align: right\">"),
                        _ => self.write(">"),
                    }
                }
                Task::CellEnd(head) => {
                    self.write(if head { "</th>" } else { "</td>" });
                    self.table_cell_index += 1;
                }
                Task::RowStart => {
                    self.table_cell_index = 0;
                    self.write("<tr>");
                }
                Task::RowEnd => self.write("</tr>\n"),
                Task::TableHeadEnd => {
                    self.write("</tr></thead><tbody>\n");
                    self.table_state = TableState::Body;
                }
                Task::FootnoteDefStart(name) => {
                    self.write("<div class=\"footnote-definition\" id=\"");
                    escape_html(&mut *self.out, name).ok();
                    self.write("\"><sup class=\"footnote-definition-label\">");
                    let number = self.number(name);
                    self.write(&number.to_string());
                    self.write("</sup>");
                }
                Task::FootnoteRef(name) => {
                    self.write("<sup class=\"footnote-reference\"><a href=\"#");
                    escape_html(&mut *self.out, name).ok();
                    self.write("\">");
                    let number = self.number(name);
                    self.write(&number.to_string());
                    self.write("</a></sup>");
                }
                Task::LinkOpen(link) => {
                    if link.email {
                        self.write("<a href=\"mailto:");
                    } else {
                        self.write("<a href=\"");
                    }
                    escape_href(&mut *self.out, &link.dest).ok();
                    if !link.title.is_empty() {
                        self.write("\" title=\"");
                        escape_html(&mut *self.out, &link.title).ok();
                    }
                    self.write("\">");
                }
                Task::Image(image) => {
                    self.write("<img src=\"");
                    escape_href(&mut *self.out, &image.dest).ok();
                    self.write("\" alt=\"");
                    let suffix = if image.title.is_empty() {
                        "\" />".to_string()
                    } else {
                        let mut escaped = String::new();
                        escape_html(&mut escaped, &image.title).ok();
                        format!("\" title=\"{}\" />", escaped)
                    };
                    stack.push(Task::Owned(suffix));
                    stack.push(Task::RawTextList(&image.alt));
                }
                Task::RawTextList(list) => {
                    for inline in list.iter().rev() {
                        stack.push(Task::RawText(inline));
                    }
                }
                Task::RawText(inline) => match inline {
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
                    Inline::Emphasis(children)
                    | Inline::Strong(children)
                    | Inline::Strikethrough(children)
                    | Inline::Subscript(children)
                    | Inline::Superscript(children) => stack.push(Task::RawTextList(children)),
                    Inline::Link(link) => stack.push(Task::RawTextList(&link.content)),
                    Inline::Image(image) => stack.push(Task::RawTextList(&image.alt)),
                },
            }
        }
    }

    fn block_task<'d>(&mut self, block: &'d Block, stack: &mut Vec<Task<'d>>) {
        match block {
            Block::Heading(heading) => {
                if self.end_newline {
                    self.write("<");
                } else {
                    self.write("\n<");
                }
                let level = heading_name(heading.level);
                self.write(level);
                if let Some(id) = &heading.id {
                    self.write(" id=\"");
                    escape_html(&mut *self.out, id).ok();
                    self.write("\"");
                }
                let mut classes = heading.classes.iter();
                if let Some(class) = classes.next() {
                    self.write(" class=\"");
                    escape_html(&mut *self.out, class).ok();
                    for class in classes {
                        self.write(" ");
                        escape_html(&mut *self.out, class).ok();
                    }
                    self.write("\"");
                }
                for (attr, value) in &heading.attrs {
                    self.write(" ");
                    escape_html(&mut *self.out, attr).ok();
                    match value {
                        Some(value) => {
                            self.write("=\"");
                            escape_html(&mut *self.out, value).ok();
                            self.write("\"");
                        }
                        None => self.write("=\"\""),
                    }
                }
                self.write(">");
                stack.push(Task::Owned(format!("</{}>\n", level)));
                stack.push(Task::InlineList(&heading.inlines));
            }
            Block::Paragraph(inlines) => {
                if self.end_newline {
                    self.write("<p>");
                } else {
                    self.write("\n<p>");
                }
                stack.push(Task::Literal("</p>\n"));
                stack.push(Task::InlineList(inlines));
            }
            Block::Inline(inlines) => stack.push(Task::InlineList(inlines)),
            Block::CodeBlock(code) => {
                if !self.end_newline {
                    self.write_newline();
                }
                let lang = code.info.as_deref().map(|i| i.split(' ').next().unwrap_or(""));
                match lang {
                    None | Some("") => self.write("<pre><code>"),
                    Some(lang) => {
                        self.write("<pre><code class=\"language-");
                        escape_html(&mut *self.out, lang).ok();
                        self.write("\">");
                    }
                }
                let highlight_lang = code
                    .info
                    .as_deref()
                    .and_then(|i| i.split_whitespace().next())
                    .map(|s| s.to_ascii_lowercase());
                for chunk in &code.chunks {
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
                stack.push(Task::Literal("</blockquote>\n"));
                stack.push(Task::BlockList(children));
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
                stack.push(Task::Literal(match start {
                    Some(_) => "</ol>\n",
                    None => "</ul>\n",
                }));
                stack.push(Task::BlockList(items));
            }
            Block::ListItem(children) => {
                if self.end_newline {
                    self.write("<li>");
                } else {
                    self.write("\n<li>");
                }
                stack.push(Task::Literal("</li>\n"));
                stack.push(Task::BlockList(children));
            }
            Block::Table(table) => {
                self.table_alignments = table.alignments.clone();
                self.table_state = TableState::Head;
                self.table_cell_index = 0;
                self.write("<table>");
                self.write("<thead><tr>");
                stack.push(Task::Literal("</tbody></table>\n"));
                for row in table.rows.iter().rev() {
                    stack.push(Task::RowEnd);
                    for cell in row.iter().rev() {
                        stack.push(Task::CellEnd(false));
                        stack.push(Task::InlineList(cell));
                        stack.push(Task::CellStart(false));
                    }
                    stack.push(Task::RowStart);
                }
                stack.push(Task::TableHeadEnd);
                for cell in table.head.iter().rev() {
                    stack.push(Task::CellEnd(true));
                    stack.push(Task::InlineList(cell));
                    stack.push(Task::CellStart(true));
                }
            }
            Block::FootnoteDefinition { name, children } => {
                stack.push(Task::Literal("</div>\n"));
                stack.push(Task::BlockList(children));
                stack.push(Task::FootnoteDefStart(name));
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

    fn inline_task<'d>(&mut self, inline: &'d Inline, stack: &mut Vec<Task<'d>>) {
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
            Inline::FootnoteReference(name) => stack.push(Task::FootnoteRef(name)),
            Inline::TaskListMarker(true) => {
                self.write("<input disabled=\"\" type=\"checkbox\" checked=\"\"/>\n")
            }
            Inline::TaskListMarker(false) => {
                self.write("<input disabled=\"\" type=\"checkbox\"/>\n")
            }
            Inline::Emphasis(children) => {
                self.write("<em>");
                stack.push(Task::Literal("</em>"));
                stack.push(Task::InlineList(children));
            }
            Inline::Strong(children) => {
                self.write("<strong>");
                stack.push(Task::Literal("</strong>"));
                stack.push(Task::InlineList(children));
            }
            Inline::Strikethrough(children) => {
                self.write("<del>");
                stack.push(Task::Literal("</del>"));
                stack.push(Task::InlineList(children));
            }
            Inline::Subscript(children) => {
                self.write("<sub>");
                stack.push(Task::Literal("</sub>"));
                stack.push(Task::InlineList(children));
            }
            Inline::Superscript(children) => {
                self.write("<sup>");
                stack.push(Task::Literal("</sup>"));
                stack.push(Task::InlineList(children));
            }
            Inline::Link(link) => {
                stack.push(Task::Literal("</a>"));
                stack.push(Task::InlineList(&link.content));
                stack.push(Task::LinkOpen(link));
            }
            Inline::Image(image) => stack.push(Task::Image(image)),
        }
    }

    fn number(&mut self, name: &str) -> usize {
        let len = self.numbers.len() + 1;
        *self.numbers.entry(name.to_string()).or_insert(len)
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
    fn text_index_strips_html_markup() {
        let document = Document::parse(
            "<details><summary>s</summary>body</details>\n\npara <br> tail <a href=\"https://x\">link</a>\n",
        );
        for want in ["body", "para", "tail", "link"] {
            assert!(document.text.contains(want), "missing {want:?} in {:?}", document.text);
        }
        for unwanted in ["<details>", "<br>", "href=", "https://x"] {
            assert!(
                !document.text.contains(unwanted),
                "{unwanted:?} leaked into {:?}",
                document.text
            );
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
