//! Native reading renderer (Phase 4), behind the `native` feature.
//!
//! The document model (`crate::doc`) is laid out with `parley` (pure-Rust text
//! shaping/line breaking), rasterized with `tiny-skia` into a CPU pixmap, and
//! presented through `softbuffer` on a plain `tao` window. No WebView2, no
//! JavaScript. This first slice covers the reading path: headings,
//! paragraphs, lists, quotes, code, rules, tables and footnotes; math and
//! diagrams draw a labelled placeholder until Phase 7, and images render as
//! their alt text until the media slice.

use std::num::NonZeroU32;

use parley::{
    Alignment, Cluster, ClusterSide, FontContext, FontFamily, FontStyle, FontWeight, Layout,
    LayoutContext, PositionedLayoutItem, StyleProperty,
};
use skrifa::{
    instance::{LocationRef, Size},
    outline::{DrawSettings, OutlinePen},
    FontRef, MetadataProvider,
};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform};

use crate::doc::{Block, Document, Heading, ImageInline, Inline, TableBlock};

/* ================================= theme ================================= */

#[derive(Clone, Copy)]
pub struct Theme {
    pub bg: [u8; 3],
    pub fg: [u8; 3],
    pub quote: [u8; 3],
    pub quote_bar: [u8; 3],
    pub border: [u8; 3],
    pub accent: [u8; 3],
    pub pre_bg: [u8; 3],
    pub tbl_alt: [u8; 3],
    pub tbl_head_line: [u8; 3],
}

impl Theme {
    pub fn light() -> Self {
        Self {
            bg: [250, 247, 241],
            fg: [44, 38, 32],
            quote: [119, 106, 82],
            quote_bar: [207, 192, 158],
            border: [226, 216, 195],
            accent: [47, 111, 106],
            pre_bg: [241, 235, 221],
            tbl_alt: [244, 239, 226],
            tbl_head_line: [201, 187, 156],
        }
    }

    pub fn dark() -> Self {
        Self {
            bg: [26, 21, 18],
            fg: [233, 225, 211],
            quote: [165, 151, 125],
            quote_bar: [77, 67, 50],
            border: [58, 50, 39],
            accent: [208, 164, 104],
            pre_bg: [35, 29, 22],
            tbl_alt: [32, 26, 20],
            tbl_head_line: [87, 73, 58],
        }
    }

    pub fn from_background(bg: (u8, u8, u8, u8)) -> Self {
        if bg.0 < 128 {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// `::selection{ background: var(--accent-soft) }`, with the stylesheet's
    /// exact value for each theme.
    pub fn selection_color(&self) -> [u8; 4] {
        let luma = (self.bg[0] as u32 * 299 + self.bg[1] as u32 * 587 + self.bg[2] as u32 * 114) / 1000;
        if luma < 128 {
            [200, 160, 106, 41] // dark: rgba(200,160,106,.16)
        } else {
            [226, 232, 218, 255] // light: #e2e8da
        }
    }
}

/* ============================== display list ============================= */

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Brush {
    pub color: [u8; 4],
}

// parley has a blanket `Brush` impl for Clone + PartialEq + Default + Debug.

pub struct PlacedText {
    pub x: f32,
    pub y: f32,
    pub layout: Layout<Brush>,
    /// Byte range of this run's source text in `LaidOut.text`.
    pub range: std::ops::Range<usize>,
    /// Painted inline extent (left, right) relative to `x`, computed once at
    /// layout time: hit testing must not re-walk every line per event.
    pub extent: (f32, f32),
}

pub struct PlacedRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub color: [u8; 4],
    pub radius: f32,
}

pub struct PlacedLine {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub width: f32,
    pub color: [u8; 4],
}

pub enum Placed {
    Text(PlacedText),
    Rect(PlacedRect),
    Line(PlacedLine),
    Image(PlacedImage),
    /// Text that is part of the copy index but paints no glyphs of its own:
    /// an image's alt text, exactly like `<img alt>` in a browser. It is
    /// hit-testable and its box is highlighted when selected.
    IndexOnly(PlacedIndex),
}

pub struct PlacedIndex {
    pub range: std::ops::Range<usize>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub struct PlacedImage {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub pixmap: Pixmap,
}

#[derive(Default)]
pub struct LaidOut {
    pub items: Vec<Placed>,
    pub height: f32,
    /// One entry per top-level block, in document order, as laid out.
    pub blocks: Vec<BlockBox>,
    /// The text of every placed run, in reading order, separated by newlines.
    /// One index for selection, copy, find and annotations.
    pub text: String,
}

/// A text selection in `LaidOut.text` byte offsets. `anchor` is where the
/// drag began, `focus` where it currently ends; the two may be in either order.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Selection {
    pub anchor: usize,
    pub focus: usize,
}

impl Selection {
    pub fn range(&self) -> std::ops::Range<usize> {
        self.anchor.min(self.focus)..self.anchor.max(self.focus)
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

/// Clamp a byte range to `text`, snapping to char boundaries so a stale
/// selection can never panic a slice.
fn clamp_range(text: &str, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let mut start = range.start.min(text.len());
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = range.end.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    start..end.max(start)
}

/// Vertical extent of one top-level block, mirroring the HTML renderer's
/// `<div class="md-block" data-blk="N">` wrappers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockBox {
    pub index: usize,
    pub y0: f32,
    pub y1: f32,
}

/// Painted vertical extent of one display-list item.
fn item_extent(item: &Placed) -> (f32, f32) {
    match item {
        Placed::Text(t) => (t.y, t.y + t.layout.height()),
        Placed::Rect(r) => (r.y, r.y + r.h),
        Placed::Line(l) => (
            l.y1.min(l.y2) - l.width / 2.0,
            l.y1.max(l.y2) + l.width / 2.0,
        ),
        Placed::Image(i) => (i.y, i.y + i.h),
        // Index-only items paint nothing; they must not stretch a block box.
        Placed::IndexOnly(_) => (f32::MAX, f32::MIN),
    }
}

/// The inline extent a layout actually paints. `Layout::width()` excludes
/// hanging whitespace and the line's alignment offset, so a right-aligned
/// (e.g. RTL) line can start far right of x = 0; hit-testing needs the real
/// extent.
fn layout_inline_extent(layout: &Layout<Brush>) -> (f32, f32) {
    let mut left = f32::MAX;
    let mut right = f32::MIN;
    for line in layout.lines() {
        let m = line.metrics();
        let start = m.offset + m.inline_min_coord;
        left = left.min(start);
        right = right.max(start + m.advance);
    }
    if left > right {
        (0.0, layout.width())
    } else {
        (left, right)
    }
}

/* ============================== font engine ============================== */

pub struct Engine {
    font_cx: FontContext,
    layout_cx: LayoutContext<Brush>,
    /// DPI factor of the current layout; set by `layout`.
    scale: f32,
}

// The app's own CSS stacks, verbatim: parley parses a CSS family list, so the
// native renderer picks the same faces Chromium does on each platform.
const SERIF: &str = "\"Iowan Old Style\",\"Palatino Linotype\",Palatino,Georgia,Cambria,\"Times New Roman\",serif";
const SANS: &str = "-apple-system,BlinkMacSystemFont,\"Segoe UI\",Helvetica,Arial,sans-serif";
const MONO: &str = "ui-monospace,SFMono-Regular,SF Mono,Menlo,Consolas,monospace";

fn color(c: [u8; 3]) -> Brush {
    Brush { color: [c[0], c[1], c[2], 255] }
}

fn rgba(c: [u8; 4]) -> Brush {
    Brush { color: c }
}

fn accent(theme: Theme) -> [u8; 4] {
    [theme.accent[0], theme.accent[1], theme.accent[2], 255]
}

impl Engine {
    pub fn new() -> Self {
        Self {
            font_cx: FontContext::new(),
            layout_cx: LayoutContext::new(),
            scale: 1.0,
        }
    }

    /// Lay the whole document out at `width` physical pixels for a display
    /// `scale` (DPI factor). Parley receives the scale, so style lengths stay
    /// logical while all coordinates come out in physical pixels.
    pub fn layout(
        &mut self,
        document: &Document,
        width: f32,
        scale: f32,
        base: Option<&str>,
        theme: &Theme,
    ) -> LaidOut {
        let scale = scale.max(1.0);
        self.scale = scale;
        let mut cursor = Cursor {
            engine: self,
            out: LaidOut::default(),
            width: width.max(160.0 * scale),
            y: 0.0,
            theme,
            indent: 0.0,
            scale,
            base,
            quote: 0,
            footnotes: footnote_numbers(document),
        };
        for (index, block) in document.blocks.iter().enumerate() {
            let start = cursor.y;
            let first_item = cursor.out.items.len();
            cursor.block(block, 0);
            // Painted extent, not the cursor advance: trailing margins are not
            // part of the block's box, which is what a browser reports too.
            let (mut top, mut bottom) = (f32::MAX, f32::MIN);
            for item in &cursor.out.items[first_item..] {
                let (a, b) = item_extent(item);
                top = top.min(a);
                bottom = bottom.max(b);
            }
            let (y0, y1) = if bottom > top { (top, bottom) } else { (start, cursor.y) };
            cursor.out.blocks.push(BlockBox { index, y0, y1 });
        }
        cursor.out.height = cursor.y;
        // Separators trail the last block too; a selection to the document
        // end must not carry them (measured: Chromium copies no trailing
        // newline). No run range covers them, so trimming is safe.
        let trimmed = cursor.out.text.trim_end_matches('\n').len();
        cursor.out.text.truncate(trimmed);
        cursor.out
    }

    fn text_layout(
        &mut self,
        text: &str,
        width: f32,
        base_size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
    ) -> Layout<Brush> {
        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, text, self.scale, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(family.into())));
        builder.push_default(StyleProperty::FontSize(base_size));
        builder.push_default(StyleProperty::LineHeight(
            parley::LineHeight::FontSizeRelative(line_height),
        ));
        builder.push_default(StyleProperty::Brush(brush));
        for style in styles {
            match style.style {
                InlineStyle::Strong => {
                    builder.push(StyleProperty::FontWeight(FontWeight::new(700.0)), style.range.clone())
                }
                InlineStyle::Emphasis => {
                    builder.push(StyleProperty::FontStyle(FontStyle::Italic), style.range.clone())
                }
                InlineStyle::Strike => {
                    builder.push(StyleProperty::Strikethrough(true), style.range.clone())
                }
                InlineStyle::Code => {
                    builder.push(
                        StyleProperty::FontFamily(FontFamily::Source(MONO.into())),
                        style.range.clone(),
                    );
                    builder.push(
                        StyleProperty::FontSize(base_size * 0.84),
                        style.range.clone(),
                    );
                }
                InlineStyle::Link => {
                    builder.push(StyleProperty::Underline(true), style.range.clone());
                    if let Some(c) = style.color {
                        builder.push(StyleProperty::Brush(rgba(c)), style.range.clone());
                    }
                }
                InlineStyle::Superscript => {
                    builder.push(StyleProperty::FontSize(base_size * 0.7), style.range.clone());
                    builder.push(
                        StyleProperty::VerticalAlign(parley::VerticalAlign::SUPER),
                        style.range.clone(),
                    );
                }
                InlineStyle::Subscript => {
                    builder.push(StyleProperty::FontSize(base_size * 0.7), style.range.clone());
                    builder.push(
                        StyleProperty::VerticalAlign(parley::VerticalAlign::SUB),
                        style.range.clone(),
                    );
                }
            }
        }
        let mut layout = builder.build(text);
        layout.set_alignment(Alignment::Start, Default::default());
        layout.break_all_lines(Some(width));
        layout
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

/* ============================== inline runs ============================== */

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum InlineStyle {
    Strong,
    Emphasis,
    Strike,
    Code,
    Link,
    Superscript,
    Subscript,
}

#[derive(Clone, Debug)]
pub struct StyleRun {
    pub range: std::ops::Range<usize>,
    pub style: InlineStyle,
    /// Explicit ink for this run (used for links, which take the accent).
    pub color: Option<[u8; 4]>,
}

impl StyleRun {
    fn new(range: std::ops::Range<usize>, style: InlineStyle) -> Self {
        Self { range, style, color: None }
    }
}

/// Flattened inline content: plain text plus the style ranges over it.
#[derive(Default, Debug)]
pub struct FlatInline {
    pub text: String,
    pub styles: Vec<StyleRun>,
    /// A space was just emitted; further collapsible spaces are dropped.
    pending_space: bool,
}

impl FlatInline {
    /// Append text with CSS `white-space: normal` collapsing (the app never
    /// sets `pre` on inline content): runs of spaces/tabs become one space,
    /// and spaces adjacent to a newline disappear. Chromium's plain-text
    /// copy applies the same rule, so this is also the copy parity rule.
    fn push(&mut self, text: &str, style: Option<InlineStyle>) {
        let start = self.text.len();
        for ch in text.chars() {
            match ch {
                '\n' => {
                    if self.pending_space {
                        self.text.pop();
                        self.pending_space = false;
                    }
                    self.text.push('\n');
                }
                ' ' | '\t' => {
                    let after_newline = self.text.ends_with('\n');
                    if !self.pending_space && !after_newline {
                        self.text.push(' ');
                        self.pending_space = true;
                    }
                }
                c => {
                    self.text.push(c);
                    self.pending_space = false;
                }
            }
        }
        if let Some(style) = style {
            if start < self.text.len() {
                self.styles.push(StyleRun::new(start..self.text.len(), style));
            }
        }
    }

    fn push_all(
        &mut self,
        inlines: &[Inline],
        inherited: Option<InlineStyle>,
        accent: [u8; 4],
        footnotes: &std::collections::HashMap<String, usize>,
    ) {
        // Iterative for the same reason as the model: inline nesting has no
        // depth limit and this runs on untrusted documents.
        enum Job<'a> {
            Inlines(&'a [Inline], Option<InlineStyle>),
            Inline(&'a Inline, Option<InlineStyle>),
            Text(&'a str, Option<InlineStyle>),
            Owned(String, Option<InlineStyle>),
            LinkEnd(usize, [u8; 4]),
        }
        let mut stack = vec![Job::Inlines(inlines, inherited)];
        while let Some(job) = stack.pop() {
            match job {
                Job::Inlines(list, style) => {
                    for inline in list.iter().rev() {
                        stack.push(Job::Inline(inline, style));
                    }
                }
                Job::Inline(inline, inherited) => match inline {
                    Inline::Text(t) => stack.push(Job::Text(t, inherited)),
                    Inline::Code(t) => stack.push(Job::Text(t, Some(InlineStyle::Code))),
                    Inline::InlineMath(t) => {
                        stack.push(Job::Owned(format!("${t}$"), None))
                    }
                    Inline::DisplayMath(t) => {
                        stack.push(Job::Owned(format!("$${t}$$"), None))
                    }
                    Inline::InlineHtml(html) | Inline::Html(html) => {
                        // An allowed <br> is a line break in copied text and
                        // on screen; every other tag contributes its text.
                        let trimmed = html.trim();
                        let lower = trimmed.to_ascii_lowercase();
                        if lower.starts_with("<br") && lower.ends_with('>') {
                            stack.push(Job::Text("\n", None));
                        } else {
                            stack.push(Job::Owned(crate::sanitize::raw_text(html), None));
                        }
                    }
                    // A soft break is the source newline inside a paragraph:
                    // it renders as a space. A hard break (<br>) is a real
                    // line break in both rendering and copied text.
                    Inline::SoftBreak => stack.push(Job::Text(" ", None)),
                    Inline::HardBreak => stack.push(Job::Text("\n", None)),
                    Inline::Rule => {}
                    Inline::FootnoteReference(name) => {
                        let number = footnotes.get(name).copied().unwrap_or(1);
                        stack.push(Job::Owned(number.to_string(), None))
                    }
                    // The checkbox is a painted input element in the HTML
                    // renderer; its text contribution is the space that
                    // follows it (measured from Chromium's copy).
                    Inline::TaskListMarker(_) => stack.push(Job::Text(" ", None)),
                    Inline::Emphasis(c) => {
                        stack.push(Job::Inlines(c, Some(InlineStyle::Emphasis)))
                    }
                    Inline::Strong(c) => stack.push(Job::Inlines(c, Some(InlineStyle::Strong))),
                    Inline::Strikethrough(c) => {
                        stack.push(Job::Inlines(c, Some(InlineStyle::Strike)))
                    }
                    Inline::Subscript(c) => {
                        stack.push(Job::Inlines(c, Some(InlineStyle::Subscript)))
                    }
                    Inline::Superscript(c) => {
                        stack.push(Job::Inlines(c, Some(InlineStyle::Superscript)))
                    }
                    Inline::Link(link) => {
                        stack.push(Job::LinkEnd(self.text.len(), accent));
                        stack.push(Job::Inlines(&link.content, inherited));
                    }
                    Inline::Image(image) => {
                        // Chromium copies an image as its alt text.
                        stack.push(Job::Inlines(&image.alt, None));
                    }
                },
                Job::Text(t, style) => self.push(t, style),
                Job::Owned(s, style) => self.push(&s, style),
                Job::LinkEnd(start, accent) => self.styles.push(StyleRun {
                    range: start..self.text.len(),
                    style: InlineStyle::Link,
                    color: Some(accent),
                }),
            }
        }
    }
}

impl FlatInline {
    pub fn from_inlines(
        inlines: &[Inline],
        accent: [u8; 4],
        footnotes: &std::collections::HashMap<String, usize>,
    ) -> Self {
        let mut flat = Self::default();
        flat.push_all(inlines, None, accent, footnotes);
        flat
    }
}

/// Footnote name -> number, numbered on first use in document order, exactly
/// like the HTML renderer (`sup` labels and references share the numbers).
fn footnote_numbers(document: &Document) -> std::collections::HashMap<String, usize> {
    // Iterative for the same reason as the document model: nesting has no
    // depth limit and this runs on untrusted documents.
    enum Job<'a> {
        Block(&'a Block),
        Inline(&'a Inline),
    }
    let mut map = std::collections::HashMap::new();
    let mut stack: Vec<Job> = document.blocks.iter().rev().map(Job::Block).collect();
    let number = |map: &mut std::collections::HashMap<String, usize>, name: &str| {
        let next = map.len() + 1;
        map.entry(name.to_string()).or_insert(next);
    };
    while let Some(job) = stack.pop() {
        match job {
            Job::Block(block) => match block {
                Block::FootnoteDefinition { name, children } => {
                    number(&mut map, name);
                    stack.extend(children.iter().rev().map(Job::Block));
                }
                Block::Heading(h) => stack.extend(h.inlines.iter().rev().map(Job::Inline)),
                Block::Paragraph(c) | Block::Inline(c) => {
                    stack.extend(c.iter().rev().map(Job::Inline))
                }
                Block::BlockQuote { children, .. } => {
                    stack.extend(children.iter().rev().map(Job::Block))
                }
                Block::List { items, .. } => stack.extend(items.iter().rev().map(Job::Block)),
                Block::ListItem(children) => stack.extend(children.iter().rev().map(Job::Block)),
                Block::Table(table) => {
                    // Rows in reverse, so the first cell pops first.
                    let cells: Vec<&Vec<Inline>> =
                        table.head.iter().chain(table.rows.iter().flatten()).collect();
                    for cell in cells.into_iter().rev() {
                        stack.extend(cell.iter().rev().map(Job::Inline));
                    }
                }
                _ => {}
            },
            Job::Inline(inline) => match inline {
                Inline::FootnoteReference(name) => number(&mut map, name),
                Inline::Emphasis(c)
                | Inline::Strong(c)
                | Inline::Strikethrough(c)
                | Inline::Subscript(c)
                | Inline::Superscript(c) => stack.extend(c.iter().rev().map(Job::Inline)),
                Inline::Link(link) => stack.extend(link.content.iter().rev().map(Job::Inline)),
                Inline::Image(image) => stack.extend(image.alt.iter().rev().map(Job::Inline)),
                _ => {}
            },
        }
    }
    map
}

/* ================================ layout ================================= */

struct Cursor<'a> {
    engine: &'a mut Engine,
    out: LaidOut,
    width: f32,
    y: f32,
    theme: &'a Theme,
    indent: f32,
    /// DPI factor: font sizes go through parley's scale, fixed spacings are
    /// multiplied here.
    scale: f32,
    /// Document base (directory or URL) for resolving relative media refs.
    base: Option<&'a str>,
    /// Blockquote nesting, for the inherited quote typography.
    quote: usize,
    /// Footnote name -> number, numbered on first use exactly like the HTML
    /// renderer so the copied text carries the same numbers.
    footnotes: std::collections::HashMap<String, usize>,
}

/// What a paragraph segment is: a text run, an image (own row) or a painted
/// checkbox.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Text,
    Image,
    Checkbox,
}

const BODY: f32 = 16.5;
const LINE: f32 = 1.68;
/// Containers recurse while laying out; past this depth the rest of the
/// subtree is rendered as flattened text at the current indent, so a 2 KB
/// paste of 10k nested quotes cannot overflow the stack.
const MAX_NEST: usize = 24;

impl<'a> Cursor<'a> {
    fn push(&mut self, item: Placed) {
        self.out.items.push(item);
    }

    fn text(
        &mut self,
        text: &str,
        x: f32,
        width: f32,
        size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
    ) -> f32 {
        self.text_block(text, x, width, size, family, brush, styles, line_height, false)
    }

    /// A paragraph-level run: its separator is a blank line, as Chromium
    /// copies block boundaries. `last` is true for a run followed by another
    /// block (headings, paragraphs).
    #[allow(clippy::too_many_arguments)]
    fn text_para(
        &mut self,
        text: &str,
        x: f32,
        width: f32,
        size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
    ) -> f32 {
        self.text_block(text, x, width, size, family, brush, styles, line_height, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn text_block(
        &mut self,
        text: &str,
        x: f32,
        width: f32,
        size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
        para: bool,
    ) -> f32 {
        if text.trim().is_empty() {
            return 0.0;
        }
        let layout =
            self.engine
                .text_layout(text, width, size, family, brush, styles, line_height);
        let height = layout.height();
        if para {
            self.text_item_para(x, self.y, layout, text);
        } else {
            self.text_item(x, self.y, layout, text);
        }
        height
    }

    /// Push a text run and register its source text in the layout index,
    /// followed by `suffix` (the copy separator).
    fn text_item_with(&mut self, x: f32, y: f32, layout: Layout<Brush>, source: &str, suffix: &str) {
        let start = self.out.text.len();
        self.out.text.push_str(source);
        self.out.text.push_str(suffix);
        let extent = layout_inline_extent(&layout);
        self.push(Placed::Text(PlacedText {
            x,
            y,
            layout,
            range: start..start + source.len(),
            extent,
        }));
    }

    /// A plain block run: the next block starts on a new line.
    fn text_item(&mut self, x: f32, y: f32, layout: Layout<Brush>, source: &str) {
        self.text_item_with(x, y, layout, source, "\n");
    }

    /// A paragraph run: Chromium copies a paragraph break as a blank line.
    fn text_item_para(&mut self, x: f32, y: f32, layout: Layout<Brush>, source: &str) {
        self.text_item_with(x, y, layout, source, "\n\n");
    }

    /// Paint a text run that is not part of the copy index (list markers):
    /// hit-testable, but never selected or copied -- exactly like a browser
    /// bullet.
    fn text_marker(&mut self, x: f32, y: f32, layout: Layout<Brush>) {
        let at = self.out.text.len();
        let extent = layout_inline_extent(&layout);
        self.push(Placed::Text(PlacedText { x, y, layout, range: at..at, extent }));
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: [u8; 4], radius: f32) {
        self.push(Placed::Rect(PlacedRect { x, y, w, h, color, radius }));
    }

    fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, color: [u8; 4]) {
        self.push(Placed::Line(PlacedLine { x1, y1, x2, y2, width, color }));
    }

    fn block(&mut self, block: &Block, depth: usize) {
        let theme = *self.theme;
        let s = self.scale;
        let left = self.indent;
        let width = (self.width - left).max(80.0 * s);
        if depth >= MAX_NEST {
            let text = crate::doc::text_of_blocks(std::slice::from_ref(block));
            let h = self.text(&text, left, width, BODY, SERIF, color(theme.fg), &[], LINE);
            self.y += h + 10.0 * s;
            return;
        }
        match block {
            Block::Heading(heading) => {
                let size = heading_size(heading.level);
                if !self.out.items.is_empty() {
                    // `>*:first-child { margin-top: 0 }` in the app stylesheet.
                    self.y += 1.6 * size * s;
                }
                self.heading(heading, left, width, depth);
                self.y += 0.7 * size * s;
            }
            // A <p> is a paragraph (blank line); tight-list content is not.
            Block::Paragraph(inlines) => self.paragraph(inlines, true),
            Block::Inline(inlines) => self.paragraph(inlines, false),
            Block::CodeBlock(code) => {
                let pad = 18.0 * s;
                let pad_x = 20.0 * s;
                let text = code.chunks.concat();
                let mut layouts = Vec::new();
                let mut total = 0.0f32;
                for line in text.lines() {
                    let layout = self.engine.text_layout(
                        line,
                        width - pad_x * 2.0,
                        13.86,
                        MONO,
                        color(theme.fg),
                        &[],
                        1.55,
                    );
                    total += layout.height();
                    layouts.push((line.to_string(), layout));
                }
                let h = total.max(18.2 * s) + pad * 2.0;
                self.rect(left, self.y, width, h, [theme.pre_bg[0], theme.pre_bg[1], theme.pre_bg[2], 255], 10.0 * s);
                let mut inner_y = self.y + pad;
                for (line, layout) in layouts {
                    let lh = layout.height();
                    self.text_item(left + pad_x, inner_y, layout, &line);
                    inner_y += lh;
                }
                self.y += h + 1.4 * BODY * s;
            }
            Block::BlockQuote { kind, children } => {
                // `blockquote{ padding-left:1.1em; border-left:2px }`
                let bar = 2.0 * s;
                let pad = 1.1 * BODY * s;
                let start = self.y;
                self.indent += bar + pad;
                self.quote += 1;
                for child in children {
                    self.block(child, depth + 1);
                }
                self.quote -= 1;
                self.indent -= bar + pad;
                let h = (self.y - start).max(1.0);
                self.rect(left, start, bar, h, [theme.quote_bar[0], theme.quote_bar[1], theme.quote_bar[2], 255], 0.0);
                let _ = kind;
                self.y += 6.0 * s;
            }
            Block::List { items, start } => {
                let mut number = start.unwrap_or(1);
                for item in items {
                    if let Block::ListItem(children) = item {
                        let marker = match start {
                            Some(_) => format!("{number}. "),
                            None => "• ".to_string(),
                        };
                        number += 1;
                        // Wide enough for the marker at this digit count, so a
                        // 3-digit ordered list never wraps its own number.
                        let marker_w = marker.chars().count() as f32 * 9.0 * s;
                        let marker_y = self.y;
                        let marker_layout = self.engine.text_layout(
                            &marker,
                            marker_w,
                            BODY,
                            SERIF,
                            color(self.theme.quote),
                            &[],
                            LINE,
                        );
                        // A browser bullet is not selectable and never copied.
                        self.text_marker(left, marker_y, marker_layout);
                        self.indent += marker_w;
                        for child in children {
                            self.block(child, depth + 1);
                        }
                        self.indent -= marker_w;
                        if self.y == marker_y {
                            self.y += BODY * LINE * s;
                        }
                    }
                }
                self.y += 4.0 * s;
            }
            Block::ListItem(children) => {
                for child in children {
                    self.block(child, depth + 1);
                }
            }
            Block::Table(table) => {
                self.table(table, left, width);
                self.y += 12.0 * s;
            }
            Block::FootnoteDefinition { name, children } => {
                let number = self.footnotes.get(name).copied().unwrap_or(1);
                let h = self.text(
                    &number.to_string(),
                    left,
                    width,
                    13.0,
                    SANS,
                    color(theme.quote),
                    &[],
                    1.4,
                );
                self.y += h;
                self.indent += 18.0 * s;
                for child in children {
                    self.block(child, depth + 1);
                }
                self.indent -= 18.0 * s;
                self.y += 6.0 * s;
            }
            Block::HtmlBlock(html) => {
                let text = crate::sanitize::raw_text(html);
                if !text.trim().is_empty() {
                    let h = self.text(&text, left, width, BODY, SERIF, color(theme.fg), &[], LINE);
                    self.y += h + 8.0 * s;
                }
            }
            Block::MetadataBlock { .. } => {}
            Block::Rule => {
                self.y += 12.0 * s;
                self.line(
                    left,
                    self.y,
                    left + width,
                    self.y,
                    s.max(1.0),
                    [theme.border[0], theme.border[1], theme.border[2], 255],
                );
                self.y += 14.0 * s;
            }
            Block::DisplayMath(text) => {
                let h = self.placeholder(&format!("math: {}", first_line(text)), left, width, 72.0 * s);
                self.y += h + 10.0 * s;
            }
        }
    }

    /// A paragraph or tight-list content: text runs with any image or task
    /// checkbox placed in the flow. The copy separator is attached to the
    /// paragraph's LAST run only, so a paragraph split around an image still
    /// copies as one line plus one break.
    fn paragraph(&mut self, inlines: &[Inline], para: bool) {
        let s = self.scale;
        // Segment starts: an image owns its row, a checkbox is a painted
        // decoration and the following run starts at the marker itself (its
        // text contribution is the space).
        let mut segments: Vec<(usize, Kind)> = vec![(0, Kind::Text)];
        for (i, inline) in inlines.iter().enumerate() {
            match inline {
                Inline::Image(_) => {
                    segments.push((i, Kind::Image));
                    segments.push((i + 1, Kind::Text));
                }
                Inline::TaskListMarker(_) => {
                    segments.push((i, Kind::Checkbox));
                }
                _ => {}
            }
        }
        segments.retain(|(i, _)| *i < inlines.len());
        for (k, (start, kind)) in segments.iter().enumerate() {
            let end = segments.get(k + 1).map_or(inlines.len(), |(i, _)| *i);
            let last = k + 1 == segments.len();
            match kind {
                Kind::Image => {
                    let Inline::Image(image) = &inlines[*start] else { continue };
                    let suffix = if last { if para { "\n\n" } else { "\n" } } else { "" };
                    self.image(image, s, suffix);
                }
                Kind::Checkbox => {
                    let done = matches!(inlines[*start], Inline::TaskListMarker(true));
                    // The checkbox is a painted decoration; the text after it
                    // starts at the shifted indent, which must not leak into
                    // later blocks.
                    let saved = self.indent;
                    self.checkbox(done);
                    // The marker stays in the run: its text contribution is
                    // the space after the checkbox.
                    self.text_run(&inlines[*start..end], para && last);
                    self.indent = saved;
                }
                Kind::Text => {
                    if start < &end {
                        self.text_run(&inlines[*start..end], para && last);
                    }
                }
            }
        }
    }

    /// A checkbox input: a rounded box, filled with the accent and ticked
    /// when done. Advances the indent past the box, like the input's width.
    fn checkbox(&mut self, done: bool) {
        let s = self.scale;
        let theme = *self.theme;
        let size = 13.0 * s;
        let y = self.y + (BODY * LINE * s - size) / 2.0;
        let border = [theme.quote_bar[0], theme.quote_bar[1], theme.quote_bar[2], 255];
        self.rect(self.indent, y, size, size, border, 3.0 * s);
        if done {
            let fill = [theme.accent[0], theme.accent[1], theme.accent[2], 255];
            self.rect(self.indent + s, y + s, size - 2.0 * s, size - 2.0 * s, fill, 2.0 * s);
            // The tick: two strokes inside the box.
            let (x0, x1, x2) = (
                self.indent + 3.0 * s,
                self.indent + 5.5 * s,
                self.indent + 10.0 * s,
            );
            let (y1, y2) = (y + size / 2.0, y + size - 4.0 * s);
            self.line(x0, y1, x1, y2, 1.6 * s, [255, 255, 255, 255]);
            self.line(x1, y2, x2, y + 4.0 * s, 1.6 * s, [255, 255, 255, 255]);
        }
        self.indent += size + 6.0 * s;
    }

    fn text_run(&mut self, inlines: &[Inline], para: bool) {
        let flat = FlatInline::from_inlines(inlines, accent(*self.theme), &self.footnotes);
        let mut styles = flat.styles;
        let (size, line) = if self.quote > 0 {
            // `.markdown-body blockquote{ font-style:italic; font-size:1.05em;
            // line-height:1.6 }`
            styles.insert(0, StyleRun::new(0..flat.text.len(), InlineStyle::Emphasis));
            (BODY * 1.05, 1.6)
        } else {
            (BODY, LINE)
        };
        let h = if para {
            self.text_para(
                &flat.text,
                self.indent,
                self.width - self.indent,
                size,
                SERIF,
                color(self.theme.fg),
                &styles,
                line,
            )
        } else {
            self.text(
                &flat.text,
                self.indent,
                self.width - self.indent,
                size,
                SERIF,
                color(self.theme.fg),
                &styles,
                line,
            )
        };
        // `p { margin: 0 0 1.05em }`
        self.y += h + 1.05 * BODY * self.scale;
    }

    /// Place one image, scaled to the column. Undecodable or remote images
    /// fall back to their alt text rather than vanishing; a placed image
    /// still indexes its alt text (as Chromium copies `<img alt>`), with
    /// `alt_suffix` as the copy separator.
    fn image(&mut self, image: &ImageInline, s: f32, alt_suffix: &str) {
        let alt = FlatInline::from_inlines(&image.alt, accent(*self.theme), &self.footnotes);
        let Some(pixmap) = load_image(&image.dest, self.base) else {
            if !alt.text.trim().is_empty() {
                let layout = self.engine.text_layout(
                    &alt.text,
                    self.width - self.indent,
                    13.0,
                    SANS,
                    color(self.theme.quote),
                    &alt.styles,
                    1.4,
                );
                let h = layout.height();
                self.text_item_with(self.indent, self.y, layout, &alt.text, alt_suffix);
                self.y += h + 6.0 * s;
            }
            return;
        };
        let max_w = (self.width - self.indent).max(40.0);
        // Image pixels are CSS pixels: at 2x DPI the same image is twice as
        // many physical pixels, exactly like the browser.
        let natural_w = pixmap.width() as f32 * s;
        let natural_h = pixmap.height() as f32 * s;
        let w = natural_w.min(max_w);
        let h = natural_h * w / natural_w.max(1.0);
        let pixmap = fit_image(pixmap, w, h);
        self.push(Placed::Image(PlacedImage {
            x: self.indent,
            y: self.y,
            w,
            h,
            pixmap,
        }));
        if !alt.text.is_empty() {
            let start = self.out.text.len();
            self.out.text.push_str(&alt.text);
            self.out.text.push_str(alt_suffix);
            self.push(Placed::IndexOnly(PlacedIndex {
                range: start..start + alt.text.len(),
                x: self.indent,
                y: self.y,
                w,
                h,
            }));
        }
        self.y += h + 1.05 * BODY * s;
    }

    fn heading(&mut self, heading: &Heading, left: f32, width: f32, _depth: usize) {
        let size = heading_size(heading.level);
        let flat = FlatInline::from_inlines(&heading.inlines, accent(*self.theme), &self.footnotes);
        let brush = if matches!(heading.level, pulldown_cmark::HeadingLevel::H6) {
            color(self.theme.quote)
        } else {
            color(self.theme.fg)
        };
        let mut styles = flat.styles.clone();
        styles.push(StyleRun::new(0..flat.text.len(), InlineStyle::Strong));
        let h = self.text(&flat.text, left, width, size, SERIF, brush, &styles, 1.22);
        self.y += h;
        // h1/h2 carry a hairline rule in the app's stylesheet.
        let pad = match heading.level {
            pulldown_cmark::HeadingLevel::H1 => 0.35,
            pulldown_cmark::HeadingLevel::H2 => 0.3,
            _ => return,
        };
        let s = self.scale;
        self.y += pad * size * s;
        let theme = *self.theme;
        self.line(
            left,
            self.y,
            left + width,
            self.y,
            s.max(1.0),
            [theme.border[0], theme.border[1], theme.border[2], 255],
        );
    }

    fn placeholder(&mut self, label: &str, left: f32, width: f32, height: f32) -> f32 {
        let theme = *self.theme;
        let s = self.scale;
        self.rect(
            left,
            self.y,
            width,
            height,
            [theme.pre_bg[0], theme.pre_bg[1], theme.pre_bg[2], 255],
            8.0 * s,
        );
        self.text(
            label,
            left + 12.0 * s,
            width - 24.0 * s,
            12.0,
            MONO,
            color(theme.quote),
            &[],
            1.4,
        );
        height
    }

    fn table(&mut self, table: &TableBlock, left: f32, width: f32) {
        let theme = *self.theme;
        let s = self.scale;
        let columns = table
            .head
            .len()
            .max(table.rows.iter().map(|r| r.len()).max().unwrap_or(0))
            .max(1);
        let pad = 16.0 * s;
        // Chromium lays tables out at max-content (they scroll sideways rather
        // than wrap). Mirror that: natural column widths, shrunk
        // proportionally only when the table cannot fit.
        let mut natural = vec![0.0f32; columns];
        for row in std::iter::once(&table.head).chain(table.rows.iter()) {
            for (i, cell) in row.iter().enumerate() {
                let flat = FlatInline::from_inlines(cell, accent(theme), &self.footnotes);
                let layout = self.engine.text_layout(
                    &flat.text,
                    1.0e6,
                    16.5 * 0.86,
                    SANS,
                    color(theme.fg),
                    &flat.styles,
                    1.68,
                );
                natural[i] = natural[i].max(layout.width() + pad * 2.0);
            }
        }
        let total: f32 = natural.iter().sum();
        let widths: Vec<f32> = if total <= width {
            natural
        } else {
            natural
                .iter()
                .map(|w| (w * width / total).max(40.0 * s))
                .collect()
        };
        self.table_row(&table.head, left, &widths, pad, true);
        self.line(
            left,
            self.y,
            left + width,
            self.y,
            s.max(1.0),
            [theme.tbl_head_line[0], theme.tbl_head_line[1], theme.tbl_head_line[2], 255],
        );
        for (i, row) in table.rows.iter().enumerate() {
            let h = self.table_row_height(row, &widths, pad);
            if i % 2 == 1 {
                self.rect(
                    left,
                    self.y,
                    width,
                    h,
                    [theme.tbl_alt[0], theme.tbl_alt[1], theme.tbl_alt[2], 255],
                    0.0,
                );
            }
            self.table_row(row, left, &widths, pad, false);
        }
        self.line(
            left,
            self.y,
            left + width,
            self.y,
            s.max(1.0),
            [theme.border[0], theme.border[1], theme.border[2], 255],
        );
    }

    fn table_row_height(&mut self, cells: &[Vec<Inline>], widths: &[f32], pad: f32) -> f32 {
        let theme = *self.theme;
        let s = self.scale;
        let mut h: f32 = 26.0 * s;
        for (i, cell) in cells.iter().enumerate() {
            let col_w = widths.get(i).copied().unwrap_or(widths[0]);
            let flat = FlatInline::from_inlines(cell, accent(theme), &self.footnotes);
            let layout = self.engine.text_layout(
                &flat.text,
                col_w - pad * 2.0,
                16.5 * 0.86,
                SANS,
                color(theme.fg),
                &flat.styles,
                1.68,
            );
            // `th,td{ padding:9px 16px }`
            h = h.max(layout.height() + 18.0 * s);
        }
        h
    }

    fn table_row(
        &mut self,
        cells: &[Vec<Inline>],
        left: f32,
        widths: &[f32],
        pad: f32,
        header: bool,
    ) -> f32 {
        let theme = *self.theme;
        let s = self.scale;
        let top = self.y;
        let mut row_h: f32 = 26.0 * s;
        let mut x = left;
        // Chromium copies a row's non-empty cells joined by tabs, and the row
        // itself ends with one newline.
        let non_empty: Vec<usize> = cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| {
                !FlatInline::from_inlines(cell, accent(theme), &self.footnotes)
                    .text
                    .is_empty()
            })
            .map(|(i, _)| i)
            .collect();
        let last = non_empty.last().copied();
        for (i, cell) in cells.iter().enumerate() {
            let col_w = widths.get(i).copied().unwrap_or(widths[0]);
            let flat = FlatInline::from_inlines(cell, accent(theme), &self.footnotes);
            let layout = self.engine.text_layout(
                &flat.text,
                col_w - pad * 2.0,
                // `thead th{ font-size:.8em }`
                if header { 16.5 * 0.86 * 0.8 } else { 16.5 * 0.86 },
                SANS,
                color(theme.fg),
                &flat.styles,
                1.68,
            );
            let h = layout.height();
            row_h = row_h.max(h + 18.0 * s);
            let y = top + 9.0 * s;
            if non_empty.contains(&i) {
                if non_empty.first().copied() != Some(i) {
                    // The tab between cells is a separator, not owned text.
                    self.out.text.push('\t');
                }
                let suffix = if Some(i) == last { "\n" } else { "" };
                self.text_item_with(x + pad, y, layout, &flat.text, suffix);
            } else {
                // An empty cell is still hit-testable, but copies nothing.
                self.text_item_with(x + pad, y, layout, "", "");
            }
            x += col_w;
        }
        self.line(
            left,
            top + row_h,
            left + widths.iter().take(cells.len()).sum::<f32>(),
            top + row_h,
            s.max(1.0),
            [theme.border[0], theme.border[1], theme.border[2], 255],
        );
        self.y += row_h;
        row_h
    }
}

/// Decode a local image reference. Remote images need the async fetch pipeline
/// (the WebView path's job today), so they fall back to alt text here. The
/// path is confined to granted open roots exactly like the WebView's media
/// server, so a document cannot pull arbitrary files off disk.
fn load_image(dest: &str, base: Option<&str>) -> Option<Pixmap> {
    let resolved = crate::resolve_media_ref(dest, base);
    let path = crate::decode_local_media_url(&resolved)?;
    if !crate::path_is_within_open_roots(&path) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut rgba = reader.decode().ok()?.to_rgba8();
    // tiny-skia stores premultiplied RGBA; the decoder gives straight alpha.
    for px in rgba.pixels_mut() {
        let a = px[3] as u32;
        if a != 255 {
            for k in 0..3 {
                px[k] = ((px[k] as u32 * a + 127) / 255) as u8;
            }
        }
    }
    let (w, h) = rgba.dimensions();
    Pixmap::from_vec(rgba.into_raw(), tiny_skia::IntSize::from_wh(w, h)?)
}

fn heading_size(level: pulldown_cmark::HeadingLevel) -> f32 {
    match level {
        pulldown_cmark::HeadingLevel::H1 => 33.0,
        pulldown_cmark::HeadingLevel::H2 => 24.75,
        pulldown_cmark::HeadingLevel::H3 => 20.13,
        pulldown_cmark::HeadingLevel::H4 => 16.5,
        pulldown_cmark::HeadingLevel::H5 => 14.52,
        pulldown_cmark::HeadingLevel::H6 => 14.03,
    }
}

/// Downscale a decoded image to its placed size. A 5000x5000 photo in a
/// 600px column must not keep 100 MB alive for the document's lifetime.
/// The data is premultiplied, which is also the correct space to filter in
/// (an average of premultiplied colours is the premultiplied average), so the
/// straight-alpha resize kernel is exactly what we want here.
fn fit_image(pixmap: Pixmap, target_w: f32, target_h: f32) -> Pixmap {
    let tw = target_w.round().max(1.0) as u32;
    let th = target_h.round().max(1.0) as u32;
    if pixmap.width() <= tw && pixmap.height() <= th {
        return pixmap;
    }
    let Some(buffer) = image::RgbaImage::from_raw(
        pixmap.width(),
        pixmap.height(),
        pixmap.data().to_vec(),
    ) else {
        return pixmap;
    };
    let resized = image::imageops::resize(&buffer, tw, th, image::imageops::FilterType::Triangle);
    match tiny_skia::IntSize::from_wh(tw, th)
        .and_then(|size| Pixmap::from_vec(resized.into_raw(), size))
    {
        Some(pixmap) => pixmap,
        None => Pixmap::new(1, 1).unwrap(),
    }
}

fn first_line(text: &str) -> String {    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 60 {
        line.chars().take(60).collect::<String>() + "…"
    } else {
        line.to_string()
    }
}

/* ================================ painting =============================== */

/// Rasterized glyph outlines, keyed by (font blob, face, size, glyph). A
/// document repeats a few hundred distinct glyphs millions of times, so
/// rebuilding each outline per occurrence is the difference between a
/// snappy page and a slideshow.
#[derive(Default)]
pub struct GlyphCache {
    /// Rasterized coverage masks, keyed by (font blob, face, size, glyph id,
    /// x phase, y phase). Rendering a mask is ~10x the cost of blitting it,
    /// and a document repeats a few hundred glyph shapes millions of times.
    masks: std::collections::HashMap<(usize, u32, u32, u32, u8, u8), Option<GlyphMask>>,
}

struct GlyphMask {
    pixmap: Pixmap,
    /// Offset of the mask's top-left from the glyph origin.
    left: i32,
    top: i32,
}

impl GlyphCache {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn masks_len(&self) -> usize {
        self.masks.len()
    }

    /// Coverage mask for one glyph at quarter-pixel phases (qx, qy).
    fn mask(
        &mut self,
        font: &parley::FontData,
        size: f32,
        id: u32,
        qx: u8,
        qy: u8,
    ) -> Option<&GlyphMask> {
        let key = (
            font.data.as_ref().as_ptr() as usize,
            font.index,
            size.to_bits(),
            id,
            qx,
            qy,
        );
        self.masks.entry(key).or_insert_with(|| {
            let font_ref = FontRef::from_index(font.data.as_ref(), font.index).ok()?;
            let outline = font_ref.outline_glyphs().get(skrifa::GlyphId::new(id))?;
            let mut pen = TinyPen { builder: PathBuilder::new() };
            outline
                .draw(DrawSettings::unhinted(Size::new(size), LocationRef::default()), &mut pen)
                .ok()?;
            let path = pen.builder.finish()?;
            let (fx, fy) = (qx as f32 / 4.0, qy as f32 / 4.0);
            let b = path.bounds();
            let left = (b.left() + fx).floor() as i32;
            let top = (b.top() + fy).floor() as i32;
            let w = ((b.right() + fx).ceil() as i32 - left + 1).max(1) as u32;
            let h = ((b.bottom() + fy).ceil() as i32 - top + 1).max(1) as u32;
            // A pathological outline is skipped rather than allocating an
            // unbounded mask.
            if w > 512 || h > 512 {
                return None;
            }
            let mut pixmap = Pixmap::new(w, h)?;
            let mut paint = Paint::default();
            paint.set_color_rgba8(255, 255, 255, 255);
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::from_translate(fx - left as f32, fy - top as f32),
                None,
            );
            Some(GlyphMask { pixmap, left, top })
        });
        self.masks.get(&key)?.as_ref()
    }
}

/// Exact `x / 255` for x <= 255 * 255, rounded.
fn div255(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

/// Composite a white coverage mask in `color` over the opaque page.
fn blit_mask(out: &mut Pixmap, mask: &GlyphMask, x: i32, y: i32, color: [u8; 4]) {
    let mw = mask.pixmap.width() as i64;
    let mh = mask.pixmap.height() as i64;
    let dw = out.width() as i64;
    let dh = out.height() as i64;
    let src = mask.pixmap.data();
    let dst = out.data_mut();
    let (cr, cg, cb) = (color[0] as u32, color[1] as u32, color[2] as u32);
    for row in 0..mh {
        let py = y as i64 + row;
        if py < 0 || py >= dh {
            continue;
        }
        for col in 0..mw {
            let px = x as i64 + col;
            if px < 0 || px >= dw {
                continue;
            }
            let a = src[((row * mw + col) * 4 + 3) as usize] as u32;
            if a == 0 {
                continue;
            }
            let inv = 255 - a;
            let d = (py as usize * dw as usize + px as usize) * 4;
            dst[d] = (div255(cr * a) + div255(dst[d] as u32 * inv)) as u8;
            dst[d + 1] = (div255(cg * a) + div255(dst[d + 1] as u32 * inv)) as u8;
            dst[d + 2] = (div255(cb * a) + div255(dst[d + 2] as u32 * inv)) as u8;
            dst[d + 3] = 255;
        }
    }
}

/// What one `paint` call actually touched, for tests and the budget table.
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct PaintStats {
    pub items_visited: usize,
    pub glyphs_painted: usize,
}

/// `paint` without a selection; kept for tests that don't care about it.
#[cfg(test)]
pub fn paint(
    out: &mut Pixmap,
    laid: &LaidOut,
    theme: &Theme,
    scroll: f32,
    cache: &mut GlyphCache,
) -> PaintStats {
    paint_with_selection(out, laid, theme, scroll, cache, None)
}

/// `paint`, plus optional selection highlights painted behind the glyphs.
pub fn paint_with_selection(
    out: &mut Pixmap,
    laid: &LaidOut,
    theme: &Theme,
    scroll: f32,
    cache: &mut GlyphCache,
    selection: Option<&std::ops::Range<usize>>,
) -> PaintStats {
    let mut stats = PaintStats::default();
    out.fill(tiny_skia::Color::from_rgba8(
        theme.bg[0],
        theme.bg[1],
        theme.bg[2],
        255,
    ));
    // Only what the viewport can show: scrolling stays O(visible), not
    // O(document), so a 1 MB page keeps the same frame cost as a short one.
    let top = scroll - 64.0;
    let bottom = scroll + out.height() as f32 + 64.0;
    for item in &laid.items {
        match item {
            Placed::Rect(r) => {
                if r.y + r.h < top || r.y > bottom {
                    continue;
                }
                stats.items_visited += 1;
                let mut paint = Paint::default();
                paint.set_color_rgba8(r.color[0], r.color[1], r.color[2], r.color[3]);
                let rect =
                    tiny_skia::Rect::from_xywh(r.x, r.y - scroll, r.w.max(0.0), r.h.max(0.0));
                if let Some(rect) = rect {
                    if r.radius > 0.0 {
                        if let Some(path) = rounded_rect_path(rect, r.radius) {
                            out.fill_path(
                                &path,
                                &paint,
                                FillRule::Winding,
                                Transform::identity(),
                                None,
                            );
                        }
                    } else {
                        out.fill_rect(rect, &paint, Transform::identity(), None);
                    }
                }
            }
            Placed::Line(l) => {
                if l.y1 < top || l.y1 > bottom {
                    continue;
                }
                stats.items_visited += 1;
                let mut paint = Paint::default();
                paint.set_color_rgba8(l.color[0], l.color[1], l.color[2], l.color[3]);
                let (y1, y2) = (l.y1 - scroll, l.y2 - scroll);
                let dx = l.x2 - l.x1;
                let dy = y2 - y1;
                let len = (dx * dx + dy * dy).sqrt().max(0.01);
                let nx = -dy / len * l.width / 2.0;
                let ny = dx / len * l.width / 2.0;
                let mut pb = PathBuilder::new();
                pb.move_to(l.x1 + nx, y1 + ny);
                pb.line_to(l.x2 + nx, y2 + ny);
                pb.line_to(l.x2 - nx, y2 - ny);
                pb.line_to(l.x1 - nx, y1 - ny);
                pb.close();
                if let Some(path) = pb.finish() {
                    out.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
            Placed::Text(t) => {
                if t.y + t.layout.height() < top || t.y > bottom {
                    continue;
                }
                stats.items_visited += 1;
                if let Some(sel) = selection {
                    paint_selection(out, t, sel, scroll, theme);
                }
                stats.glyphs_painted += paint_text(out, t, scroll, cache);
            }
            Placed::Image(img) => {
                if img.y + img.h < top || img.y > bottom {
                    continue;
                }
                stats.items_visited += 1;
                let mut paint = tiny_skia::PixmapPaint::default();
                paint.quality = tiny_skia::FilterQuality::Bilinear;
                let sx = img.w / img.pixmap.width().max(1) as f32;
                let sy = img.h / img.pixmap.height().max(1) as f32;
                let transform = if (sx - 1.0).abs() < 0.001 && (sy - 1.0).abs() < 0.001 {
                    Transform::identity()
                } else {
                    Transform::from_scale(sx, sy)
                };
                out.draw_pixmap(
                    img.x as i32,
                    (img.y - scroll) as i32,
                    img.pixmap.as_ref(),
                    &paint,
                    transform,
                    None,
                );
            }
            // Index-only entries paint nothing on their own; a selection
            // over them is painted by `paint_selection_block`.
            Placed::IndexOnly(idx) => {
                if let Some(sel) = selection {
                    if idx.range.start < sel.end && idx.range.end > sel.start && idx.range.end > idx.range.start {
                        let color = theme.selection_color();
                        let mut paint = Paint::default();
                        paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
                        if let Some(rect) =
                            tiny_skia::Rect::from_xywh(idx.x, idx.y - scroll, idx.w.max(0.0), idx.h.max(0.0))
                        {
                            out.fill_rect(rect, &paint, Transform::identity(), None);
                        }
                    }
                }
            }
        }
    }
    stats
}

/// Paint the selected part of one text run behind its glyphs. Clusters are
/// graphemes in visual order; adjacent selected clusters merge into one
/// rectangle per line.
fn paint_selection(
    out: &mut Pixmap,
    text: &PlacedText,
    selection: &std::ops::Range<usize>,
    scroll: f32,
    theme: &Theme,
) {
    if selection.is_empty() || text.range.end < selection.start || selection.end < text.range.start {
        return;
    }
    let color = theme.selection_color();
    let mut paint = Paint::default();
    paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
    let viewport = out.height() as f32;
    for line in text.layout.lines() {
        let metrics = line.metrics();
        let top = text.y + metrics.content_block_min_coord - scroll;
        let height = metrics.content_block_max_coord - metrics.content_block_min_coord;
        if height <= 0.0 || top + height < 0.0 || top > viewport {
            continue;
        }
        let mut span: Option<(f32, f32)> = None;
        // Runs are laid left to right; the pen is the layout-space x of the
        // next cluster (shaped glyph x is only cluster-relative).
        let mut run_offset = line.metrics().offset + line.metrics().inline_min_coord;
        for run in line.runs() {
            let mut pen = run_offset;
            for cluster in run.visual_clusters() {
                let advance = cluster.advance();
                let (x0, x1) = (pen.min(pen + advance), pen.max(pen + advance));
                pen += advance;
                let range = cluster.text_range();
                let (start, end) = (text.range.start + range.start, text.range.start + range.end);
                if start < selection.end && end > selection.start && end > start {
                    match &mut span {
                        Some((_, e)) if (x0 - *e).abs() < 0.5 => *e = x1,
                        Some((s, e)) => {
                            fill_span(out, &paint, text.x + *s, text.x + *e, top, height);
                            *s = x0;
                            *e = x1;
                        }
                        None => span = Some((x0, x1)),
                    }
                } else if let Some((s, e)) = span.take() {
                    fill_span(out, &paint, text.x + s, text.x + e, top, height);
                }
            }
            run_offset += run.advance();
        }
        if let Some((s, e)) = span.take() {
            fill_span(out, &paint, text.x + s, text.x + e, top, height);
        }
    }
}

fn fill_span(out: &mut Pixmap, paint: &Paint, x0: f32, x1: f32, y: f32, h: f32) {
    if x1 <= x0 {
        return;
    }
    if let Some(rect) = tiny_skia::Rect::from_xywh(x0, y, x1 - x0, h) {
        out.fill_rect(rect, paint, Transform::identity(), None);
    }
}

/// Paint one text block, returning the glyphs actually drawn. Lines outside
/// the viewport are skipped before their items are walked, so one enormous
/// paragraph costs the viewport, not the paragraph.
fn paint_text(out: &mut Pixmap, text: &PlacedText, scroll: f32, cache: &mut GlyphCache) -> usize {
    let viewport = out.height() as f32;
    let mut painted = 0;
    for line in text.layout.lines() {
        let metrics = line.metrics();
        let line_top = text.y + metrics.baseline - metrics.line_height - scroll;
        let line_bottom = text.y + metrics.baseline + metrics.line_height - scroll;
        if line_bottom < 0.0 || line_top > viewport {
            continue;
        }
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(run) = item else {
                continue;
            };
            let color = run.style().brush.color;
            let font = run.run().font();
            let font_size = run.run().font_size();
            for glyph in run.positioned_glyphs() {
                let oy = text.y + glyph.y - scroll;
                let ox = text.x + glyph.x;
                // A glyph is at most one em tall; skip the off-screen ones so
                // painting cost tracks the viewport.
                if oy < -font_size * 2.0 || oy > viewport + font_size * 2.0 {
                    continue;
                }
                // Quarter-pixel subpixel positioning: the mask is cached per
                // phase, so repeated glyphs are a pure blit.
                let mut bx = ox.floor() as i32;
                let mut by = oy.floor() as i32;
                let mut qx = ((ox - bx as f32) * 4.0).round() as i32;
                let mut qy = ((oy - by as f32) * 4.0).round() as i32;
                if qx >= 4 {
                    qx = 0;
                    bx += 1;
                }
                if qy >= 4 {
                    qy = 0;
                    by += 1;
                }
                let Some(mask) = cache.mask(font, font_size, glyph.id, qx as u8, qy as u8) else {
                    continue;
                };
                blit_mask(out, mask, bx + mask.left, by + mask.top, color);
                painted += 1;
            }
        }
    }
    painted
}

struct TinyPen {
    builder: PathBuilder,
}

/// Rounded rectangle as a path (straight edges + quadratic corners); the
/// radius is clamped so it can never exceed half the shorter side.
fn rounded_rect_path(rect: tiny_skia::Rect, radius: f32) -> Option<tiny_skia::Path> {
    let r = radius.max(0.0).min(rect.width().min(rect.height()) / 2.0);
    if r <= 0.0 {
        return Some(PathBuilder::from_rect(rect));
    }
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width(), rect.height());
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

impl OutlinePen for TinyPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(x, -y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(x, -y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.builder.quad_to(cx0, -cy0, x, -y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.builder.cubic_to(cx0, -cy0, cx1, -cy1, x, -y);
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

/* ================================= window ================================ */

pub struct NativeView {
    pub document: Document,
    pub name: String,
    pub theme: Theme,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub scroll: f32,
    pub content_height: f32,
    /// Document base (directory or URL) for relative media refs.
    pub base: Option<String>,
    pub engine: Engine,
    /// Text selection in `LaidOut.text` byte offsets.
    pub selection: Option<Selection>,
    laid: Option<LaidOut>,
    cache: GlyphCache,
}

impl NativeView {
    pub fn new(text: &str, name: String, background: (u8, u8, u8, u8)) -> Self {
        Self {
            document: Document::parse(text),
            name,
            theme: Theme::from_background(background),
            width: 1100,
            height: 750,
            scale: 1.0,
            scroll: 0.0,
            content_height: 0.0,
            base: None,
            engine: Engine::new(),
            selection: None,
            laid: None,
            cache: GlyphCache::new(),
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let (width, height) = (width.max(1), height.max(1));
        if (self.width, self.height) != (width, height) {
            self.width = width;
            self.height = height;
            self.laid = None;
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        let scale = scale.max(1.0);
        if (self.scale - scale).abs() > f32::EPSILON {
            self.scale = scale;
            self.laid = None;
            self.cache = GlyphCache::new();
        }
    }

    pub fn set_document(&mut self, text: &str, name: String) {
        self.document = Document::parse(text);
        self.name = name;
        self.scroll = 0.0;
        self.selection = None;
        self.laid = None;
    }

    pub fn scroll_by(&mut self, delta: f32) {
        self.scroll = (self.scroll - delta).clamp(0.0, (self.content_height - self.height as f32).max(0.0));
    }

    /// The text offset (in `LaidOut.text`) nearest to a page-space point.
    /// Clicks in the margin between blocks snap to the closest text run, and
    /// a point inside a run snaps to the nearest grapheme edge.
    pub fn position_at(&mut self, x: f32, y: f32) -> Option<usize> {
        self.layout();
        let laid = self.laid.as_ref()?;
        let mut best: Option<(f32, f32)> = None;
        let mut winner: Option<&Placed> = None;
        for item in &laid.items {
            let (left, top, right, bottom) = match item {
                Placed::Text(t) => (
                    t.x + t.extent.0,
                    t.y,
                    t.x + t.extent.1,
                    t.y + t.layout.height(),
                ),
                Placed::IndexOnly(i) => (i.x, i.y, i.x + i.w, i.y + i.h),
                _ => continue,
            };
            let v = if y < top { top - y } else if y > bottom { y - bottom } else { 0.0 };
            let h = if x < left { left - x } else if x > right { x - right } else { 0.0 };
            if best.map_or(true, |b| (v, h) < b) {
                best = Some((v, h));
                winner = Some(item);
            }
        }
        match winner? {
            Placed::Text(t) => {
                // No upper clamp: `Cluster::from_point` already snaps past
                // the line end, and `Layout::width()` excludes the line's
                // alignment offset, so clamping to it breaks right-aligned
                // (e.g. RTL) lines.
                let lx = (x - t.x).max(0.0);
                let ly = (y - t.y).clamp(0.0, (t.layout.height() - 0.01).max(0.0));
                let Some((cluster, side)) = Cluster::from_point(&t.layout, lx, ly) else {
                    // An empty run (e.g. an empty table cell): the caret
                    // belongs at its boundary rather than nowhere.
                    return Some(t.range.start);
                };
                let range = cluster.text_range();
                // For RTL runs the visual side is the logical end, as in
                // parley's own cursor mapping.
                let leading = matches!(side, ClusterSide::Left) != cluster.is_rtl();
                let offset = if leading { range.start } else { range.end };
                Some(t.range.start + offset)
            }
            // An image's alt text: map x across the image proportionally,
            // snapped to a char boundary of the indexed alt text.
            Placed::IndexOnly(idx) => {
                let frac = if idx.w > 0.0 { ((x - idx.x) / idx.w).clamp(0.0, 1.0) } else { 0.0 };
                let alt = &laid.text[idx.range.clone()];
                let mut offset = ((alt.len() as f32) * frac) as usize;
                offset = offset.min(alt.len());
                while offset > 0 && !alt.is_char_boundary(offset) {
                    offset -= 1;
                }
                Some(idx.range.start + offset)
            }
            _ => None,
        }
    }

    /// Hit-test a physical cursor position, as the window reports it. The
    /// layout is built in physical units (parley receives the display scale),
    /// so only the scroll offset is applied - never the DPI scale again.
    pub fn position_at_cursor(&mut self, x: f64, y: f64) -> Option<usize> {
        self.position_at(x as f32, y as f32 + self.scroll)
    }

    pub fn set_selection(&mut self, anchor: usize, focus: usize) {
        self.selection = Some(Selection { anchor, focus });
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn select_all(&mut self) {
        self.layout();
        if let Some(laid) = &self.laid {
            let len = laid.text.len();
            self.selection = Some(Selection { anchor: 0, focus: len });
        }
    }

    pub fn selection_range(&self) -> Option<std::ops::Range<usize>> {
        let selection = self.selection?;
        (!selection.is_empty()).then(|| selection.range())
    }

    /// The selected text exactly as it appears in the document index.
    pub fn selection_text(&self) -> Option<String> {
        let laid = self.laid.as_ref()?;
        let range = clamp_range(&laid.text, self.selection?.range());
        (!range.is_empty()).then(|| laid.text[range].to_string())
    }

    fn layout(&mut self) {
        if self.laid.is_some() {
            return;
        }
        let s = self.scale;
        // `.page{ max-width:860px; padding:40px 36px 96px }` → 788px column.
        let column = (860.0 - 72.0) * s;
        let margin = ((self.width as f32 - column) / 2.0).max(24.0 * s);
        let mut engine = std::mem::replace(&mut self.engine, Engine::new());
        let laid = engine.layout(
            &self.document,
            self.width as f32 - margin * 2.0,
            self.scale,
            self.base.as_deref(),
            &self.theme,
        );
        self.engine = engine;
        self.content_height = laid.height + margin;
        // Shift every item by the reading margin.
        let mut laid = laid;
        for item in &mut laid.items {
            match item {
                Placed::Text(t) => t.x += margin,
                Placed::Rect(r) => r.x += margin,
                Placed::Image(i) => i.x += margin,
                Placed::IndexOnly(i) => i.x += margin,
                Placed::Line(l) => {
                    l.x1 += margin;
                    l.x2 += margin;
                }
            }
        }
        laid.height += margin;
        self.laid = Some(laid);
    }

    pub fn paint(&mut self, pixmap: &mut Pixmap) {
        self.layout();
        let scroll = self.scroll;
        let selection = self.selection_range();
        let laid = self.laid.as_ref().unwrap();
        paint_with_selection(
            pixmap,
            laid,
            &self.theme,
            scroll,
            &mut self.cache,
            selection.as_ref(),
        );
        // Scrollbar
        if self.content_height > self.height as f32 {
            let s = self.scale;
            let track_h = self.height as f32;
            let thumb_h = (track_h * track_h / self.content_height).max(32.0 * s);
            let thumb_y = (track_h - thumb_h) * self.scroll
                / (self.content_height - track_h).max(1.0);
            let mut paint = Paint::default();
            paint.set_color_rgba8(
                self.theme.quote_bar[0],
                self.theme.quote_bar[1],
                self.theme.quote_bar[2],
                200,
            );
            if let Some(rect) =
                tiny_skia::Rect::from_xywh(self.width as f32 - 8.0 * s, thumb_y, 4.0 * s, thumb_h)
            {
                pixmap.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
    }

    pub fn scroll_top(&mut self) {
        self.scroll = 0.0;
    }
}

pub fn run(
    initial_text: &str,
    name: String,
    base: String,
    background: (u8, u8, u8, u8),
) {
    let event_loop = EventLoop::new();
    let title = if name.is_empty() {
        "mdview — native".to_string()
    } else {
        format!("mdview — {name}")
    };
    let window = std::rc::Rc::new(
        WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(1100.0, 750.0))
            .with_min_inner_size(LogicalSize::new(480.0, 360.0))
            .with_background_color(background)
            .build(&event_loop)
            .expect("create native window"),
    );

    let context = softbuffer::Context::new(window.clone()).expect("softbuffer context");
    let mut surface = softbuffer::Surface::new(&context, window.clone()).expect("softbuffer surface");
    let mut view = NativeView::new(initial_text, name, background);
    if !base.is_empty() {
        // Same confinement as the WebView path: local media may only come
        // from folders the user opened.
        crate::grant_open_root(&base);
        view.base = Some(base);
    }
    view.set_scale(window.scale_factor() as f32);

    let mut cursor = (0.0f64, 0.0f64);
    let mut dragging = false;
    let mut modifiers = tao::keyboard::ModifiersState::empty();

    event_loop.run(move |event, _, control_flow| {
        let window = window.clone();
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,
                WindowEvent::Resized(size) => {
                    view.resize(size.width, size.height);
                    window.request_redraw();
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    view.set_scale(scale_factor as f32);
                    window.request_redraw();
                }
                WindowEvent::ModifiersChanged(state) => modifiers = state,
                WindowEvent::CursorMoved { position, .. } => {
                    cursor = (position.x, position.y);
                    if dragging {
                        // Cursor positions are physical pixels; the layout
                        // is physical too, so no DPI conversion.
                        if let Some(pos) = view.position_at_cursor(cursor.0, cursor.1) {
                            if let Some(sel) = &mut view.selection {
                                sel.focus = pos;
                            }
                            window.request_redraw();
                        }
                    }
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    use tao::event::{ElementState, MouseButton};
                    if button == MouseButton::Left {
                        match state {
                            ElementState::Pressed => {
                                if let Some(pos) = view.position_at_cursor(cursor.0, cursor.1) {
                                    let anchor = if modifiers.shift_key() {
                                        view.selection.map_or(pos, |sel| sel.anchor)
                                    } else {
                                        pos
                                    };
                                    view.set_selection(anchor, pos);
                                } else {
                                    view.clear_selection();
                                }
                                dragging = true;
                                window.request_redraw();
                            }
                            ElementState::Released => dragging = false,
                            _ => {}
                        }
                    }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    let dy = match delta {
                        tao::event::MouseScrollDelta::LineDelta(_, y) => y * 48.0 * view.scale,
                        tao::event::MouseScrollDelta::PixelDelta(p) => p.y as f32,
                        _ => 0.0,
                    };
                    view.scroll_by(dy);
                    window.request_redraw();
                }
                WindowEvent::KeyboardInput { event, .. } => {
                    use tao::event::ElementState;
                    use tao::keyboard::{Key, KeyCode};
                    if event.state == ElementState::Pressed {
                        // Ctrl on Windows/Linux, Cmd on macOS. Match the
                        // logical key: on AZERTY/Dvorak Ctrl+A is not the key
                        // labelled A physically.
                        if modifiers.control_key() || modifiers.super_key() {
                            match &event.logical_key {
                                Key::Character(c) if c.eq_ignore_ascii_case("a") => {
                                    view.select_all();
                                    window.request_redraw();
                                    return;
                                }
                                Key::Character(c) if c.eq_ignore_ascii_case("c") => {
                                    if let Some(text) = view.selection_text() {
                                        let _ = crate::copy_to_clipboard(&text);
                                    }
                                    return;
                                }
                                _ => {}
                            }
                        }
                        let step = 48.0 * view.scale;
                        let page = view.height as f32 * 0.9;
                        match event.physical_key {
                            KeyCode::ArrowDown => view.scroll_by(-step),
                            KeyCode::ArrowUp => view.scroll_by(step),
                            KeyCode::PageDown | KeyCode::Space => view.scroll_by(-page),
                            KeyCode::PageUp => view.scroll_by(page),
                            KeyCode::Home => view.scroll_top(),
                            KeyCode::End => view.scroll_by(-f32::MAX / 4.0),
                            KeyCode::Escape => {
                                // Escape clears a selection first, then exits.
                                if view.selection.is_some() {
                                    view.clear_selection();
                                } else {
                                    *control_flow = ControlFlow::Exit;
                                }
                            }
                            _ => return,
                        }
                        window.request_redraw();
                    }
                }
                WindowEvent::DroppedFile(path) => {
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        view.base = path
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned());
                        if let Some(base) = &view.base {
                            crate::grant_open_root(base);
                        }
                        view.set_document(&text, name.clone());
                        window.set_title(&format!("mdview — {name}"));
                        window.request_redraw();
                    }
                }
                _ => {}
            },
            Event::RedrawRequested(_) => {
                let size = window.inner_size();
                let (w, h) = (size.width.max(1), size.height.max(1));
                view.resize(w, h);
                let (Some(w_nz), Some(h_nz)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else {
                    return;
                };
                if surface.resize(w_nz, h_nz).is_err() {
                    return;
                }
                let Ok(mut buffer) = surface.buffer_mut() else {
                    return;
                };
                let mut pixmap = Pixmap::new(w, h).expect("pixmap");
                view.paint(&mut pixmap);
                let data = pixmap.data();
                for (dst, px) in buffer.iter_mut().zip(data.chunks_exact(4)) {
                    *dst = ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | px[2] as u32;
                }
                let _ = buffer.present();
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = "# Title\n\nA paragraph with **bold**, *italic*, `code` and [a link](x.md).\n\n- one\n- two\n  - nested\n\n> quoted text\n\n```rust\nfn main() { let x = 1; }\n```\n\n---\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nFootnote[^1].\n\n[^1]: the note\n\n$$\nx = 1\n$$\n";

    fn fixture_document() -> Document {
        Document::parse(FIXTURE)
    }

    fn laid(width: f32) -> LaidOut {
        Engine::new().layout(&fixture_document(), width, 1.0, None, &Theme::light())
    }

    #[test]
    #[ignore = "geometry fixture for tools/compare-native-geometry.js"]
    fn geometry_fixture() {
        let md = std::env::var("MDVIEW_FIXTURE_MD").expect("MDVIEW_FIXTURE_MD");
        let out = std::env::var("MDVIEW_FIXTURE_OUT").expect("MDVIEW_FIXTURE_OUT");
        let width: f32 = std::env::var("MDVIEW_FIXTURE_WIDTH")
            .ok()
            .and_then(|w| w.parse().ok())
            .unwrap_or(1100.0);
        let text = std::fs::read_to_string(&md).unwrap();
        let document = Document::parse(&text);
        let base = std::path::Path::new(&md)
            .parent()
            .map(|p| p.to_string_lossy().into_owned());
        if let Some(base) = &base {
            crate::grant_open_root(base);
        }
        let laid = Engine::new().layout(&document, width, 1.0, base.as_deref(), &Theme::light());
        let mut json = format!("{{\"width\":{width},\"height\":{},\"blocks\":[", laid.height);
        for (i, b) in laid.blocks.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"index\":{},\"y0\":{:.2},\"y1\":{:.2}}}",
                b.index, b.y0, b.y1
            ));
        }
        json.push_str("]}");
        std::fs::write(out, json).unwrap();
    }

    #[test]
    #[ignore = "copy fixture for tools/compare-copy-parity.js"]
    fn copy_fixture() {
        let (Ok(md), Ok(out)) = (
            std::env::var("MDVIEW_FIXTURE_MD"),
            std::env::var("MDVIEW_FIXTURE_OUT"),
        ) else {
            return;
        };
        let text = std::fs::read_to_string(&md).unwrap();
        let document = Document::parse(&text);
        let base = std::env::var("MDVIEW_FIXTURE_BASE").ok().or_else(|| {
            std::path::Path::new(&md)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
        });
        if let Some(base) = &base {
            crate::grant_open_root(base);
        }
        // The app's reading column; copy text must not depend on width.
        let laid = Engine::new().layout(&document, 788.0, 1.0, base.as_deref(), &Theme::light());
        // Exactly what Ctrl+A / Ctrl+C yields: the index minus the separator
        // after the last run.
        let mut text = laid.text.clone();
        if text.ends_with('\n') {
            text.pop();
        }
        std::fs::write(out, &text).unwrap();
    }

    #[test]
    fn block_geometry_is_ordered_and_complete() {
        let laid = laid(800.0);
        assert_eq!(laid.blocks.len(), fixture_document().blocks.len());
        for (i, b) in laid.blocks.iter().enumerate() {
            assert_eq!(b.index, i);
            assert!(b.y1 >= b.y0, "{b:?}");
            if i > 0 {
                assert!(b.y0 >= laid.blocks[i - 1].y0, "out of order at {i}");
            }
            assert!(b.y1 <= laid.height + 1.0, "{b:?} outside {}", laid.height);
        }
        assert!(
            laid.blocks.iter().any(|b| b.y1 > b.y0),
            "all blocks are empty"
        );
    }

    #[test]
    fn local_images_are_placed_and_missing_ones_fall_back_to_alt() {
        let dir = std::env::temp_dir().join(format!("mdview-native-img-{}", std::process::id()));
        let inner = dir.join("inner");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let mut png = Pixmap::new(400, 200).unwrap();
        png.fill(tiny_skia::Color::from_rgba8(200, 30, 30, 255));
        png.save_png(inner.join("pic.png")).unwrap();
        png.save_png(outside.join("secret.png")).unwrap();
        // Only the document's own folder is granted, exactly as `run` does.
        crate::grant_open_root(inner.to_str().unwrap());
        let document = Document::parse(
            "![alt text](pic.png)\n\n![missing](nope.png)\n\n![escape](../outside/secret.png)\n",
        );
        let theme = Theme::light();
        let laid = Engine::new().layout(
            &document,
            600.0,
            1.0,
            Some(inner.to_str().unwrap()),
            &theme,
        );
        let images: Vec<_> = laid
            .items
            .iter()
            .filter_map(|i| match i {
                Placed::Image(img) => Some(img),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 1, "only the in-root image is placed");
        assert_eq!((images[0].w, images[0].h), (400.0, 200.0));
        // Missing and out-of-root images still contribute their alt text.
        let text_items = laid
            .items
            .iter()
            .filter(|i| matches!(i, Placed::Text(_)))
            .count();
        assert_eq!(text_items, 2, "missing/escaping images must fall back to alt text");

        // Wider than the column: scaled down, aspect preserved, and the
        // retained pixmap is downscaled with it.
        let document = Document::parse("![wide](pic.png)\n");
        let laid = Engine::new().layout(&document, 100.0, 1.0, Some(inner.to_str().unwrap()), &theme);
        let image = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Image(img) => Some(img),
                _ => None,
            })
            .expect("image placed");
        assert!((image.w - 160.0).abs() < 1.0, "width {}", image.w);
        assert!((image.h - 80.0).abs() < 1.0, "height {}", image.h);
        assert_eq!(
            (image.pixmap.width(), image.pixmap.height()),
            (160, 80),
            "full-resolution image kept alive"
        );

        // At 2x DPI the same image is twice as many physical pixels.
        let mut png2 = Pixmap::new(20, 10).unwrap();
        png2.fill(tiny_skia::Color::from_rgba8(10, 120, 10, 255));
        png2.save_png(inner.join("small.png")).unwrap();
        let document = Document::parse("![small](small.png)\n");
        let one = Engine::new().layout(&document, 800.0, 1.0, Some(inner.to_str().unwrap()), &theme);
        let two = Engine::new().layout(&document, 1600.0, 2.0, Some(inner.to_str().unwrap()), &theme);
        let size = |laid: &LaidOut| {
            laid.items
                .iter()
                .find_map(|i| match i {
                    Placed::Image(img) => Some((img.w, img.h)),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(size(&one), (20.0, 10.0));
        assert_eq!(size(&two), (40.0, 20.0));

        // Painting an image puts its colour on the page.
        let mut pixmap = Pixmap::new(200, 100).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
        let data = pixmap.data();
        let has_red = data
            .chunks_exact(4)
            .any(|px| px[0] > 150 && px[1] < 80 && px[2] < 80);
        assert!(has_red, "image pixels not painted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn layout_scales_with_dpi() {
        // The same document at 2x DPI and double the pixel width must be
        // twice as tall: nothing should be laid out in a mix of units.
        let document = Document::parse(FIXTURE);
        let theme = Theme::light();
        let one = Engine::new().layout(&document, 800.0, 1.0, None, &theme);
        let two = Engine::new().layout(&document, 1600.0, 2.0, None, &theme);
        let ratio = two.height / one.height;
        assert!(
            (ratio - 2.0).abs() < 0.1,
            "2x DPI height ratio {ratio} ({} vs {})",
            two.height,
            one.height
        );
    }

    #[test]
    fn theme_follows_background() {
        let dark = Theme::from_background((26, 21, 18, 255));
        let light = Theme::from_background((250, 247, 241, 255));
        assert!(dark.fg[0] > dark.bg[0], "dark ink must be lighter than paper");
        assert!(light.fg[0] < light.bg[0], "light ink must be darker than paper");
        assert_eq!(Theme::from_background((26, 21, 18, 255)).bg, dark.bg);
        assert_eq!(Theme::from_background((250, 247, 241, 255)).bg, light.bg);
    }

    #[test]
    fn layout_places_every_block_kind() {
        let laid = laid(800.0);
        assert!(laid.height > 200.0, "height {}", laid.height);
        let texts = laid.items.iter().filter(|i| matches!(i, Placed::Text(_))).count();
        let rules = laid.items.iter().filter(|i| matches!(i, Placed::Line(_))).count();
        assert!(texts >= 8, "only {texts} text runs");
        assert!(rules >= 1, "the horizontal rule and table lines must be drawn");
        // Every placed item is inside the measured content box.
        for item in &laid.items {
            let (x, y) = match item {
                Placed::Text(t) => (t.x, t.y),
                Placed::Rect(r) => (r.x, r.y),
                Placed::Image(i) => (i.x, i.y),
                Placed::IndexOnly(i) => (i.x, i.y),
                Placed::Line(l) => (l.x1, l.y1),
            };
            assert!(x >= 0.0 && y >= -1.0 && y <= laid.height + 1.0, "item outside: {x},{y}");
        }
    }

    #[test]
    fn layout_is_stable_and_width_responsive() {
        let long = "word ".repeat(160);
        let document = Document::parse(&format!("# H\n\n{long}\n\n```rust\nfn main() {{}}\n```\n"));
        let narrow = Engine::new().layout(&document, 300.0, 1.0, None, &Theme::light());
        let wide = Engine::new().layout(&document, 900.0, 1.0, None, &Theme::light());
        assert!(
            narrow.height > wide.height,
            "narrow column should wrap more: {} vs {}",
            narrow.height,
            wide.height
        );
        let again = Engine::new().layout(&document, 900.0, 1.0, None, &Theme::light());
        assert_eq!(wide.items.len(), again.items.len());
        assert_eq!(wide.height, again.height);
    }

    #[test]
    fn paint_puts_ink_on_the_paper() {
        let laid = laid(800.0);
        let theme = Theme::light();
        let mut pixmap = Pixmap::new(800, 600).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
        let data = pixmap.data();
        let bg = [theme.bg[0], theme.bg[1], theme.bg[2]];
        let ink = data
            .chunks_exact(4)
            .filter(|px| [px[0], px[1], px[2]] != bg)
            .count();
        assert!(ink > 2000, "only {ink} non-background pixels");
        // Corners stay paper.
        let corner = &data[..4];
        assert_eq!([corner[0], corner[1], corner[2]], bg);
    }

    #[test]
    fn scrolling_changes_what_is_painted() {
        let mut document = String::new();
        for i in 0..200 {
            document.push_str(&format!("Paragraph {i} of a long document.\n\n"));
        }
        let mut view = NativeView::new(&document, "long".into(), (250, 247, 241, 255));
        view.resize(800, 400);
        let mut first = Pixmap::new(800, 400).unwrap();
        view.paint(&mut first);
        assert!(view.content_height > 400.0, "content {}", view.content_height);
        view.scroll_by(-600.0);
        assert!(view.scroll > 0.0);
        let mut second = Pixmap::new(800, 400).unwrap();
        view.paint(&mut second);
        assert_ne!(first.data(), second.data());
        // Scrolling past the end clamps.
        view.scroll_by(-1e9);
        assert!(view.scroll <= view.content_height - 400.0 + 0.5);
    }

    #[test]
    #[ignore = "manual visual probe: writes target/native-preview.png"]
    fn dump_fixture_png() {
        let md = std::fs::read_to_string("docs/demo/field-notes.md").unwrap_or_else(|_| FIXTURE.into());
        let document = Document::parse(&md);
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 860.0, 1.0, None, &theme);
        let h = (laid.height.ceil() as u32 + 40).min(6000);
        let mut pixmap = Pixmap::new(860, h).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
        std::fs::create_dir_all("target").unwrap();
        pixmap.save_png("target/native-preview.png").unwrap();
        let dark = Theme::dark();
        let laid = Engine::new().layout(&document, 860.0, 1.0, None, &dark);
        let mut pixmap = Pixmap::new(860, h).unwrap();
        paint(&mut pixmap, &laid, &dark, 0.0, &mut GlyphCache::new());
        pixmap.save_png("target/native-preview-dark.png").unwrap();

        // A small crop of the top of the page, for eyeballing spacing.
        let small = Document::parse("# Title\n\nA paragraph with **bold** text that wraps across a couple of lines when the column is narrow enough to force it.\n\n- one\n- two\n\n> quote\n\n```rust\nfn main() {}\n```\n\n---\n\n| a | b |\n|---|---|\n| 1 | 2 |\n");
        let laid = Engine::new().layout(&small, 520.0, 1.0, None, &theme);
        let mut pixmap = Pixmap::new(520, 520).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
        pixmap.save_png("target/native-preview-small.png").unwrap();
    }


    #[test]
    fn one_huge_paragraph_costs_the_viewport() {
        // A single 1 MB paragraph is one PlacedText: block culling cannot help,
        // so per-line culling inside paint_text is what keeps the cost fixed.
        let document = Document::parse(&"word ".repeat(200_000));
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 860.0, 1.0, None, &theme);
        let texts = laid.items.iter().filter(|i| matches!(i, Placed::Text(_))).count();
        assert_eq!(texts, 1, "fixture must be one paragraph");
        assert!(laid.height > 100_000.0, "height {}", laid.height);
        let mut viewport = Pixmap::new(860, 800).unwrap();
        let mut cache = GlyphCache::new();
        let t = std::time::Instant::now();
        let first = paint(&mut viewport, &laid, &theme, 0.0, &mut cache);
        let first_time = t.elapsed();
        let t = std::time::Instant::now();
        let stats = paint(&mut viewport, &laid, &theme, 0.0, &mut cache);
        let warm = t.elapsed();
        eprintln!(
            "1 MB paragraph: {} glyphs, {first_time:?} first, {warm:?} warm ({} warm glyphs)",
            first.glyphs_painted, stats.glyphs_painted
        );
        // The 60 fps budget, asserted where it is meaningful (release).
        let budget_ms = if cfg!(debug_assertions) { 50.0 } else { 16.7 };
        assert!(
            warm.as_secs_f32() * 1000.0 < budget_ms,
            "dense viewport took {warm:?}, over the {budget_ms} ms budget"
        );
        // ~200k glyphs exist; the viewport may only touch a few thousand.
        assert!(stats.glyphs_painted < 5_000, "{stats:?}");
        // And a viewport in the middle of the paragraph paints its own slice.
        let mut middle = Pixmap::new(860, 800).unwrap();
        let mid = laid.height / 2.0;
        let stats = paint(&mut middle, &laid, &theme, mid, &mut GlyphCache::new());
        assert!(stats.glyphs_painted > 0 && stats.glyphs_painted < 5_000, "{stats:?}");
    }

    #[test]
    fn painting_places_items_at_the_expected_pixels() {
        // Independent oracle: expected colours at known coordinates, not
        // another paint of the same code (which a consistent bug could fool).
        let theme = Theme::light();
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let blue = [0, 0, 255, 255];
        let rect = |y: f32, color: [u8; 4]| {
            Placed::Rect(PlacedRect { x: 0.0, y, w: 100.0, h: 20.0, color, radius: 0.0 })
        };
        let mut laid = LaidOut::default();
        laid.items.push(rect(0.0, red));
        laid.items.push(rect(100.0, green));
        laid.items.push(rect(400.0, blue));
        let mut cache = GlyphCache::new();
        let mut pixmap = Pixmap::new(120, 500).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut cache);
        let pixel = |pixmap: &Pixmap, x: usize, y: usize| {
            let d = pixmap.data();
            let i = (y * pixmap.width() as usize + x) * 4;
            [d[i], d[i + 1], d[i + 2]]
        };
        assert_eq!(pixel(&pixmap, 5, 10), [255, 0, 0]);
        assert_eq!(pixel(&pixmap, 5, 110), [0, 255, 0]);
        assert_eq!(pixel(&pixmap, 5, 410), [0, 0, 255]);
        assert_eq!(pixel(&pixmap, 5, 300), theme.bg);
        // Scrolling also moves the correct item to the correct row.
        let mut pixmap = Pixmap::new(120, 500).unwrap();
        paint(&mut pixmap, &laid, &theme, 100.0, &mut cache);
        assert_eq!(pixel(&pixmap, 5, 10), [0, 255, 0]);
        assert_eq!(pixel(&pixmap, 5, 310), [0, 0, 255]);
        assert_eq!(pixel(&pixmap, 5, 0), [0, 255, 0]);
        assert_eq!(pixel(&pixmap, 5, 25), theme.bg);
    }

    #[test]
    fn glyph_mask_cache_is_bounded_and_reused() {
        let document = Document::parse(&"word ".repeat(2_000));
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 600.0, 1.0, None, &theme);
        let mut cache = GlyphCache::new();
        let mut pixmap = Pixmap::new(600, 400).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut cache);
        let after_first = cache.masks_len();
        assert!(after_first > 0);
        paint(&mut pixmap, &laid, &theme, 0.0, &mut cache);
        assert_eq!(cache.masks_len(), after_first, "second paint added masks");
        // Phases are bounded: a different viewport reuses most masks.
        let mut other = Pixmap::new(600, 400).unwrap();
        paint(&mut other, &laid, &theme, 120.0, &mut cache);
        assert!(
            cache.masks_len() < after_first * 3 + 64,
            "mask cache grew unbounded: {} -> {}",
            after_first,
            cache.masks_len()
        );
    }

    #[test]
    fn mask_cache_distinguishes_glyphs() {
        // The mask key must include the glyph id: keying only by
        // (font, size, phase) made every glyph reuse the first mask, which
        // garbles text while every self-comparing paint test stays green.
        let document = Document::parse("IIW\n");
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 400.0, 1.0, None, &theme);
        let mut cache = GlyphCache::new();
        let mut masks = Vec::new();
        let mut ids = std::collections::BTreeSet::new();
        for item in &laid.items {
            let Placed::Text(t) = item else { continue };
            for line in t.layout.lines() {
                for item in line.items() {
                    let PositionedLayoutItem::GlyphRun(run) = item else { continue };
                    let font = run.run().font();
                    let size = run.run().font_size();
                    for glyph in run.positioned_glyphs() {
                        if !ids.insert(glyph.id) {
                            continue;
                        }
                        if let Some(mask) = cache.mask(font, size, glyph.id, 0, 0) {
                            masks.push(mask.pixmap.data().to_vec());
                        }
                    }
                }
            }
        }
        assert!(masks.len() >= 2, "expected I and W masks: {ids:?}");
        for i in 0..masks.len() {
            for j in 0..i {
                assert_ne!(masks[i], masks[j], "two different glyphs share a mask");
            }
        }
        assert_eq!(cache.masks_len(), ids.len(), "one entry per distinct glyph");
    }

    #[test]
    fn culling_margin_keeps_near_items() {
        // The 64 px margin is what keeps a block whose box ends just above the
        // viewport (descenders, glyph overhang) paintable. Pin the contract.
        let theme = Theme::light();
        let rect = |y: f32| {
            Placed::Rect(PlacedRect {
                x: 0.0,
                y,
                w: 10.0,
                h: 10.0,
                color: [0, 0, 0, 255],
                radius: 0.0,
            })
        };
        let mut laid = LaidOut::default();
        laid.items.push(rect(-30.0)); // just above: inside the margin
        laid.items.push(rect(-300.0)); // far above: culled
        laid.items.push(rect(50.0)); // visible
        laid.items.push(rect(500.0)); // far below: culled
        let mut pixmap = Pixmap::new(100, 100).unwrap();
        let stats = paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
        assert_eq!(stats.items_visited, 2, "margin contract changed");
    }

    #[test]
    fn culling_paints_exactly_the_visible_slice() {
        // Three independent oracles, so culling cannot be faked:
        //  - pixel equality with a taller paint's rows (catches over-aggressive
        //    culling; the tall pixmap is moderate because tiny-skia's edge
        //    clipping can differ by one AA bit at extreme destination heights),
        //  - painted-glyph counts (catches culling being disabled),
        //  - an offset deep inside a tall block (catches culling by top edge
        //    instead of vertical extent).
        let mut md = String::new();
        // One tall paragraph first, so a viewport can start deep inside a
        // block while the tall reference paint still covers it.
        md.push_str(&"word ".repeat(160));
        md.push('\n');
        while md.len() < 80_000 {
            md.push_str("## Heading\n\nA paragraph with **bold** and `code` and [link](x.md).\n\n");
            md.push_str("- item one\n- item two\n\n> quoted\n\n```rust\nfn f() { let x = 1; }\n```\n\n");
        }
        let document = Document::parse(&md);
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 860.0, 1.0, None, &theme);
        assert!(laid.height > 3_000.0, "fixture too short: {}", laid.height);
        let height = 600u32;
        let tall_h = 8_400u32;
        let mut cache = GlyphCache::new();
        let mut tall = Pixmap::new(860, tall_h).unwrap();
        let t = std::time::Instant::now();
        let tall_stats = paint(&mut tall, &laid, &theme, 0.0, &mut cache);
        let tall_time = t.elapsed();
        assert!(tall_stats.glyphs_painted > 400, "{tall_stats:?}");

        // A tall block whose top is more than the 64 px culling margin above
        // the viewport, but whose glyphs still reach into it.
        let deep = laid
            .items
            .iter()
            .find_map(|item| match item {
                Placed::Text(t) if t.layout.height() > 200.0 => Some(t.y.ceil() as u32 + 70),
                _ => None,
            })
            .expect("fixture has a tall text block");
        for offset in [0u32, 37, 300, deep] {
            assert!(
                offset + height <= tall_h,
                "offset {offset} is outside the tall reference paint"
            );
            let mut viewport = Pixmap::new(860, height).unwrap();
            let t = std::time::Instant::now();
            let stats = paint(&mut viewport, &laid, &theme, offset as f32, &mut cache);
            let elapsed = t.elapsed();
            eprintln!(
                "offset {offset}: {} of {} glyphs in {elapsed:?} (tall {tall_time:?})",
                stats.glyphs_painted, tall_stats.glyphs_painted
            );
            assert!(
                stats.items_visited * 10 < laid.items.len(),
                "offset {offset}: visited {} of {} items",
                stats.items_visited,
                laid.items.len()
            );
            assert!(
                stats.glyphs_painted * 3 < tall_stats.glyphs_painted,
                "offset {offset}: painted {} of {} glyphs",
                stats.glyphs_painted,
                tall_stats.glyphs_painted
            );
            let start = offset as usize * 860 * 4;
            let want = &tall.data()[start..start + height as usize * 860 * 4];
            // A shifted paint can differ in the last AA bits (f32 subtraction
            // changes the subpixel phase slightly), so tolerate small deltas
            // but nothing structural: a missing glyph or block is 255/many px.
            let mut max_delta = 0i32;
            let mut differing = 0usize;
            for (a, b) in viewport.data().chunks_exact(4).zip(want.chunks_exact(4)) {
                let delta = (0..3)
                    .map(|k| (a[k] as i32 - b[k] as i32).abs())
                    .max()
                    .unwrap();
                if delta > 0 {
                    differing += 1;
                    max_delta = max_delta.max(delta);
                }
            }
            assert!(
                max_delta <= 48,
                "offset {offset}: max channel delta {max_delta} (missing content?)"
            );
            assert!(
                differing * 200 < 860 * 600,
                "offset {offset}: {differing} pixels differ (>0.5%)"
            );
        }
    }

    #[test]
    fn rounded_rectangles_are_actually_rounded() {
        let theme = Theme::light();
        let mut laid = LaidOut::default();
        laid.items.push(Placed::Rect(PlacedRect {
            x: 10.0,
            y: 10.0,
            w: 100.0,
            h: 60.0,
            color: [0, 0, 0, 255],
            radius: 12.0,
        }));
        let mut pixmap = Pixmap::new(140, 90).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
        let pixel = |x: u32, y: u32| {
            let data = pixmap.data();
            let i = (y as usize * 140 + x as usize) * 4;
            [data[i], data[i + 1], data[i + 2]]
        };
        // Corner stays paper, the middle and edge midpoints are ink.
        assert_eq!(pixel(11, 11), theme.bg, "corner was filled");
        assert_eq!(pixel(60, 40), [0, 0, 0], "centre not filled");
        assert_eq!(pixel(60, 11), [0, 0, 0], "top edge midpoint not filled");
        assert_eq!(pixel(11, 40), [0, 0, 0], "left edge midpoint not filled");
    }

    #[test]
    fn superscript_and_subscript_shift_the_baseline() {
        let theme = Theme::light();
        // Built directly: the app's markdown options don't enable `~sub~`/
        // `^sup^`, but the model supports them and the renderer must too.
        let ys = |inlines: Vec<Inline>| {
            let document = Document {
                blocks: vec![Block::Paragraph(inlines)],
                spans: Vec::new(),
                text: String::new(),
            };
            let laid = Engine::new().layout(&document, 600.0, 1.0, None, &theme);
            let mut out = Vec::new();
            for item in &laid.items {
                if let Placed::Text(t) = item {
                    for line in t.layout.lines() {
                        for item in line.items() {
                            if let PositionedLayoutItem::GlyphRun(run) = item {
                                for glyph in run.positioned_glyphs() {
                                    out.push(glyph.y);
                                }
                            }
                        }
                    }
                }
            }
            out
        };
        let text = |s: &str| vec![Inline::Text(s.to_string())];
        let plain = ys(text("H2O"));
        let sub = ys(vec![
            Inline::Text("H".into()),
            Inline::Subscript(text("2")),
            Inline::Text("O".into()),
        ]);
        let sup = ys(vec![
            Inline::Text("x".into()),
            Inline::Superscript(text("2")),
        ]);
        let spread = |v: &[f32]| {
            let (min, max) = v.iter().fold((f32::MAX, f32::MIN), |(lo, hi), &x| (lo.min(x), hi.max(x)));
            max - min
        };
        assert!(spread(&plain) < 0.5, "plain text has one baseline: {plain:?}");
        assert!(spread(&sub) > 2.0, "subscript not lowered: {sub:?} vs plain {plain:?}");
        assert!(spread(&sup) > 2.0, "superscript not raised: {sup:?} vs plain {plain:?}");
    }

    #[test]
    fn resize_keeps_the_layout_when_nothing_changed() {
        // RedrawRequested reports the current size every frame; resize must
        // only invalidate the layout when the size actually changed.
        let mut view = NativeView::new("# Title\n\ntext\n", "t".into(), (250, 247, 241, 255));
        view.resize(800, 600);
        let mut first = Pixmap::new(800, 600).unwrap();
        view.paint(&mut first);
        assert!(view.laid.is_some());
        view.resize(800, 600);
        assert!(view.laid.is_some(), "same-size resize threw the layout away");
        view.resize(700, 600);
        assert!(view.laid.is_none(), "a real resize must relayout");
    }

    #[test]
    fn deep_nesting_stays_on_a_small_stack() {
        let handle = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                for md in [
                    "> ".repeat(10_000) + "x\n",
                    "- x\n  - y\n  - z\n".repeat(5_000),
                    "*a ".repeat(5_000) + "x" + &" b*".repeat(5_000),
                ] {
                    let document = Document::parse(&md);
                    let laid = Engine::new().layout(&document, 800.0, 1.0, None, &Theme::light());
                    assert!(laid.height > 0.0);
                }
            })
            .unwrap();
        handle.join().expect("deep layout overflowed the stack");
    }

    /* ---------------------------- selection ---------------------------- */

    #[test]
    fn every_text_run_owns_exactly_its_slice_of_the_index() {
        // The index is the single source of truth for selection, copy, find
        // and annotations: every indexed run owns a disjoint slice, in
        // reading order, and everything between slices is only a separator
        // (newline for a block break, tab between table cells). Paint-only
        // runs (list markers, empty table cells) own nothing and must never
        // copy.
        let check = |laid: &LaidOut| {
            let mut last = 0;
            let mut runs = 0;
            for item in &laid.items {
                let range = match item {
                    Placed::Text(t) => {
                        if t.range.is_empty() {
                            // Paint-only: an empty range can never be selected
                            // or copied, and it must not disturb the order.
                            assert!(
                                t.range.start >= last,
                                "paint-only run out of order: {:?} vs {last}",
                                t.range
                            );
                            continue;
                        }
                        assert_eq!(t.range.len(), t.layout.text_len(), "range {:?}", t.range);
                        t.range.clone()
                    }
                    Placed::IndexOnly(i) => i.range.clone(),
                    _ => continue,
                };
                runs += 1;
                assert!(range.start >= last, "runs overlap: {:?} after {last}", range);
                assert!(!range.is_empty(), "indexed run owns nothing");
                assert!(range.end <= laid.text.len());
                let gap = &laid.text[last..range.start];
                assert!(
                    gap.chars().all(|c| c == '\n' || c == '\t'),
                    "non-separator text between runs: {gap:?}"
                );
                last = range.end;
            }
            assert!(runs > 0, "nothing indexed");
            assert!(laid.text[last..].trim().is_empty(), "unowned text at the end");
        };
        let laid = laid(800.0);
        check(&laid);
        // Every block kind in the fixture is text somewhere in the index.
        for token in [
            "Title",
            "paragraph",
            "bold",
            "italic",
            "code",
            "one",
            "quoted text",
            "fn main()",
            "a",
            "b",
            "the note",
        ] {
            assert!(laid.text.contains(token), "missing {token:?} from the index");
        }
        // Multi-byte text: ranges stay on char boundaries and match the
        // layout's own byte length (no run may split a grapheme).
        let document = Document::parse("# Héllo 世界 🚀\n\n- 漢字 **粗体**\n");
        let laid = Engine::new().layout(&document, 800.0, 1.0, None, &Theme::light());
        check(&laid);
        for token in ["Héllo 世界 🚀", "漢字", "粗体"] {
            assert_eq!(laid.text.matches(token).count(), 1, "{token:?} not indexed once");
        }
    }

    #[test]
    fn hit_testing_round_trips_through_clusters() {
        let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        // Where parley puts the word "paragraph", the hit test must land
        // inside the same cluster.
        let (run_start, local) = {
            let laid = view.laid.as_ref().unwrap();
            laid.items
                .iter()
                .find_map(|item| match item {
                    Placed::Text(t) => laid
                        .text
                        .get(t.range.clone())?
                        .find("paragraph")
                        .map(|i| (t.range.start, i)),
                    _ => None,
                })
                .expect("paragraph is laid out as text")
        };
        let (x, y, cluster_range) = {
            let laid = view.laid.as_ref().unwrap();
            let t = laid
                .items
                .iter()
                .find_map(|i| match i {
                    Placed::Text(t) if t.range.start == run_start => Some(t),
                    _ => None,
                })
                .unwrap();
            let cluster = Cluster::from_byte_index(&t.layout, local).unwrap();
            let line = cluster.line();
            // Shaped glyph x is cluster-relative; from_point walks clusters
            // accumulating advances, so rebuild the same layout-space x.
            let mut x_in_layout = line.metrics().offset + line.metrics().inline_min_coord;
            for run in line.runs() {
                if run.text_range().contains(&local) {
                    for c in run.clusters() {
                        if c.text_range().contains(&local) {
                            break;
                        }
                        x_in_layout += c.advance();
                    }
                    x_in_layout += cluster.advance() / 2.0;
                    break;
                }
                x_in_layout += run.advance();
            }
            (
                t.x + x_in_layout,
                t.y + line.metrics().baseline,
                cluster.text_range(),
            )
        };
        let hit = view.position_at(x, y).expect("point inside text hits");
        assert!(
            (run_start + cluster_range.start..=run_start + cluster_range.end).contains(&hit),
            "hit {hit} outside cluster {cluster_range:?} at run {run_start}"
        );
    }

    #[test]
    fn hit_testing_snaps_to_the_nearest_run() {
        let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        // Left of the reading column: snaps to the start of the first run.
        assert_eq!(view.position_at(1.0, 10.0), Some(0));
        // Far below the document: snaps to the end of the last run, never
        // past the index.
        let len = view.laid.as_ref().unwrap().text.len();
        let hit = view.position_at(500.0, 1.0e6).unwrap();
        assert!(hit <= len, "{hit} > {len}");
    }

    #[test]
    fn hit_testing_walks_rtl_lines() {
        let mut view = NativeView::new("مرحبا שלום עולם مرحبا\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        // The RTL line is right-aligned; sample across its painted extent,
        // not [t.x, t.x + Layout::width()].
        let (left, right, y) = {
            let laid = view.laid.as_ref().unwrap();
            let t = laid
                .items
                .iter()
                .find_map(|i| match i {
                    Placed::Text(t) => Some(t),
                    _ => None,
                })
                .unwrap();
            let (l, r) = layout_inline_extent(&t.layout);
            (t.x + l, t.x + r, t.y + t.layout.height() / 2.0)
        };
        let mut hits = Vec::new();
        for i in 0..=8 {
            let x = left + (right - left) * i as f32 / 8.0;
            hits.push(view.position_at(x, y).expect("point on the RTL line hits"));
        }
        let unique: std::collections::BTreeSet<_> = hits.iter().collect();
        assert!(unique.len() >= 4, "RTL hit testing collapsed: {hits:?}");
        // Visual left is the logical end for RTL: offsets decrease left to
        // right.
        assert!(hits.first() > hits.last(), "RTL direction wrong: {hits:?}");
    }

    #[test]
    fn hit_testing_uses_physical_coordinates_at_hidpi() {
        let text = "The quick brown fox jumps over the lazy dog.\n";
        let mut view = NativeView::new(text, String::new(), (250, 247, 241, 255));
        view.resize(1600, 600);
        view.set_scale(2.0);
        view.layout();
        let (left, right, y, total) = {
            let laid = view.laid.as_ref().unwrap();
            let t = laid
                .items
                .iter()
                .find_map(|i| match i {
                    Placed::Text(t) => Some(t),
                    _ => None,
                })
                .unwrap();
            let (l, r) = layout_inline_extent(&t.layout);
            (t.x + l, t.x + r, t.y + t.layout.height() / 2.0, t.range.len())
        };
        // At 2x, 75% of the physical width must land near the end of the text.
        // Dividing the physical point by the DPI scale (the old bug) landed
        // near 37% instead.
        let hit = view.position_at_cursor((left + (right - left) * 0.75) as f64, y as f64).unwrap();
        assert!(
            hit as f32 > total as f32 * 0.6,
            "hit {hit} of {total}: the pointer was scaled twice"
        );
        // Monotonic left to right, and the full span covers the whole run.
        let mut last = 0;
        for i in 0..=8 {
            let x = left + (right - left) * i as f32 / 8.0;
            let h = view.position_at_cursor(x as f64, y as f64).unwrap();
            assert!(h >= last, "non-monotonic: {h} < {last}");
            last = h;
        }
        assert_eq!(last, total);
    }

    #[test]
    fn hit_testing_lands_in_an_empty_table_cell() {
        let mut view = NativeView::new("| | b |\n|---|---|\n| | d |\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let (x, y) = {
            let laid = view.laid.as_ref().unwrap();
            let t = laid
                .items
                .iter()
                .find_map(|i| match i {
                    Placed::Text(t) if t.layout.text_len() == 0 => Some(t),
                    _ => None,
                })
                .expect("the empty cell is laid out as an empty run");
            (t.x + 1.0, t.y + t.layout.height() / 2.0)
        };
        assert!(
            view.position_at(x, y).is_some(),
            "a click in an empty cell must place the caret"
        );
    }

    #[test]
    fn selection_text_is_the_exact_index_slice() {
        let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let start = text.find("paragraph").unwrap();
        let end = text.find("quoted text").unwrap() + "quoted text".len();
        // Reversed drag direction: anchor after focus.
        view.set_selection(end, start);
        let selected = view.selection_text().expect("non-empty selection");
        assert_eq!(selected, &text[start..end]);
        assert!(selected.contains('\n'), "a multi-block selection keeps line breaks");
        // An empty selection copies nothing.
        view.set_selection(start, start);
        assert_eq!(view.selection_text(), None);
        assert_eq!(view.selection_range(), None);
    }

    #[test]
    fn select_all_covers_the_whole_index() {
        let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.select_all();
        let text = view.laid.as_ref().unwrap().text.clone();
        assert_eq!(view.selection_text().unwrap(), text);
        view.clear_selection();
        assert_eq!(view.selection_text(), None);
    }

    #[test]
    fn selection_is_painted_behind_the_glyphs() {
        let document = Document::parse("hello world\n");
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 800.0, 1.0, None, &theme);
        let start = laid.text.find("world").unwrap();
        let range = start..start + "world".len();
        let mut plain = Pixmap::new(400, 120).unwrap();
        let mut selected = Pixmap::new(400, 120).unwrap();
        paint(&mut plain, &laid, &theme, 0.0, &mut GlyphCache::new());
        paint_with_selection(
            &mut selected,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            Some(&range),
        );
        let sel = theme.selection_color();
        let count = selected
            .data()
            .chunks_exact(4)
            .filter(|px| px[0] == sel[0] && px[1] == sel[1] && px[2] == sel[2])
            .count();
        assert!(count > 50, "selection highlight not painted ({count} px)");
        // Glyphs are drawn on top of the highlight: the ink survives.
        let ink = |p: &Pixmap| p.data().chunks_exact(4).filter(|px| px[0] < 150).count();
        assert!(ink(&plain) > 0);
        assert!(
            ink(&selected) >= ink(&plain),
            "selection covered the glyphs: {} < {}",
            ink(&selected),
            ink(&plain)
        );
        // Nothing outside the selected word is highlighted.
        let plain_px = plain.data();
        let selected_px = selected.data();
        for (i, (a, b)) in plain_px.chunks_exact(4).zip(selected_px.chunks_exact(4)).enumerate() {
            if a != b {
                let x = (i % 400) as f32;
                assert!(x > 30.0, "highlight leaks left of the word at x={x}");
            }
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn clipboard_copy_round_trips() {
        let text = "mdview clipboard ✓ test";
        let original = crate::clipboard_text().ok();
        crate::copy_to_clipboard(text).expect("copy to clipboard");
        assert_eq!(crate::clipboard_text().expect("read back"), text);
        if let Some(original) = original {
            let _ = crate::copy_to_clipboard(&original);
        }
    }
}
