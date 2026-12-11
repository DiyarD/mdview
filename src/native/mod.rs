//! Native reading renderer (Phase 4), behind the `native` feature.
//!
//! The document model (`crate::doc`) is laid out with `parley` (pure-Rust text
//! shaping/line breaking), rasterized with `tiny-skia` into a CPU pixmap, and
//! presented through `softbuffer` on a plain `tao` window. No WebView2, no
//! JavaScript. The reading path covers headings, paragraphs, lists, quotes,
//! code, rules, tables and footnotes; math is typeset by RaTeX and diagrams
//! by Merman (Phase 7, `media`), and images render inline.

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
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
#[cfg(target_os = "windows")]
use tao::platform::windows::WindowExtWindows;
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform};

use crate::doc::{
    alt_text, Block, CodeBlock, Document, Heading, ImageInline, Inline, LinkInline, TableBlock,
};

/// Phase 6: pagination for printing, and the PDF backend that follows.
pub mod print;

/// Headless driver for the native window's behaviour checks (tests only).
#[cfg(test)]
mod driver;

/// Phase 7: math and diagrams (RaTeX, Merman, resvg).
pub mod media;

/* ================================= theme ================================= */

#[derive(Clone, Copy)]
pub struct Theme {
    pub bg: [u8; 3],
    pub fg: [u8; 3],
    pub quote: [u8; 3],
    pub quote_bar: [u8; 3],
    pub border: [u8; 3],
    pub accent: [u8; 3],
    /// `--accent-soft`: the selection colour, kept per theme so it can never
    /// disagree with the palette it belongs to.
    pub accent_soft: [u8; 4],
    pub pre_bg: [u8; 3],
    pub tbl_alt: [u8; 3],
    pub tbl_head_line: [u8; 3],
    /// `.tw` frame background (`--card`).
    pub card: [u8; 3],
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
            accent_soft: [226, 232, 218, 255], // #e2e8da
            pre_bg: [241, 235, 221],
            tbl_alt: [244, 239, 226],
            tbl_head_line: [201, 187, 156],
            card: [255, 253, 248],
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
            accent_soft: [200, 160, 106, 41], // rgba(200,160,106,.16)
            pre_bg: [35, 29, 22],
            tbl_alt: [32, 26, 20],
            tbl_head_line: [87, 73, 58],
            card: [36, 30, 23],
        }
    }

    /// Whether a colour is a dark "paper", by WCAG relative luminance.
    ///
    /// A channel threshold is not a brightness measure: pure green
    /// (0,255,0) has red 0 but is one of the brightest colours there is.
    /// The cutoff is the black/white contrast crossover: contrast with
    /// black is (L+0.05)/0.05 and with white 1.05/(L+0.05), equal at
    /// L = sqrt(0.05*1.05) - 0.05 ≈ 0.179. Below it, black ink reads
    /// better; above it, white ink does.
    pub fn is_dark(rgb: [u8; 3]) -> bool {
        relative_luminance(rgb) <= 0.179
    }

    pub fn from_background(bg: (u8, u8, u8, u8)) -> Self {
        if Self::is_dark([bg.0, bg.1, bg.2]) {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// `::selection{ background: var(--accent-soft) }`, with the stylesheet's
    /// exact value for each theme.
    pub fn selection_color(&self) -> [u8; 4] {
        self.accent_soft
    }

    /// Non-current find matches: the accent at low alpha, so the text stays
    /// readable through the highlight.
    pub fn find_match_color(&self) -> [u8; 4] {
        [self.accent[0], self.accent[1], self.accent[2], 56]
    }

    /// The current find match: stronger than the rest, still behind the ink.
    pub fn find_current_color(&self) -> [u8; 4] {
        [self.accent[0], self.accent[1], self.accent[2], 120]
    }
}

/// WCAG relative luminance of an sRGB colour, in [0, 1].
fn relative_luminance(c: [u8; 3]) -> f32 {
    fn linear(v: u8) -> f32 {
        let v = v as f32 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2])
}

/* ============================== display list ============================= */

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Brush {
    pub color: [u8; 4],
}

// parley has a blanket `Brush` impl for Clone + PartialEq + Default + Debug.

/// One inline math span laid out as an atomic inline box: the layout draws a
/// single U+FFFC object character where the copy index keeps the TeX source.
pub struct InlineMathBox {
    /// Byte range of the U+FFFC object character in the layout text.
    pub layout: std::ops::Range<usize>,
    /// Byte range of the TeX source in the copy index.
    pub index: std::ops::Range<usize>,
    /// Parley's inline-box id, matched against `PositionedInlineBox::id`.
    pub id: u64,
    /// The rendered formula.
    pub media: media::MediaSvg,
    /// Physical box size and baseline offset, in layout units.
    pub width: f32,
    pub height: f32,
    pub baseline: f32,
}

pub struct PlacedText {
    pub x: f32,
    pub y: f32,
    pub layout: Layout<Brush>,
    /// Byte range of this run's source text in `LaidOut.text`.
    pub range: std::ops::Range<usize>,
    /// Painted inline extent (left, right) relative to `x`, computed once at
    /// layout time: hit testing must not re-walk every line per event.
    pub extent: (f32, f32),
    /// Space above the glyph box that still belongs to the run's box (a
    /// formula's display margins, kept inside its overflow block), so the
    /// block extent includes it.
    pub pad_top: f32,
    /// The same below the glyph box.
    pub pad_bottom: f32,
    /// Length of this run's own separator (the newlines it owns in the index
    /// after its text), so a triple click takes exactly them.
    pub suffix_len: usize,
    /// Text the run paints that is deliberately not in the index (a list
    /// marker). PDF text needs the characters for its ToUnicode map; the
    /// indexed range is empty, so the layout's own text is carried here.
    pub paint_text: Option<String>,
    /// Inline math boxes in this run, in text order. The layout's text has
    /// one U+FFFC for each where the index has the TeX source.
    pub math: Vec<InlineMathBox>,
}

impl PlacedText {
    /// Map a byte offset in the layout text to the copy index. A position
    /// inside an inline box snaps to its nearer edge: the box is one object
    /// character in the layout and the whole formula in the index.
    pub fn index_at(&self, at: usize) -> usize {
        let mut shift = 0isize;
        for m in &self.math {
            if at <= m.layout.start {
                break;
            }
            if at < m.layout.end {
                let before = at - m.layout.start;
                let after = m.layout.end - at;
                return if before <= after { m.index.start } else { m.index.end };
            }
            shift += m.index.len() as isize - m.layout.len() as isize;
        }
        (at as isize + shift) as usize
    }

    /// Map a layout range to the copy index, keeping a box whole: a range
    /// that starts inside an inline box takes the box's start and one that
    /// ends inside takes its end, exactly like selecting an atomic inline
    /// selects the entire object.
    pub fn index_range(&self, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
        let start = self.index_edge(range.start, false);
        let end = self.index_edge(range.end, true);
        start..end.max(start)
    }

    /// One edge of [`Self::index_range`]: `end` picks the far side of an
    /// inline box, otherwise the near side.
    fn index_edge(&self, at: usize, end: bool) -> usize {
        let mut shift = 0isize;
        for m in &self.math {
            if at <= m.layout.start {
                break;
            }
            if at < m.layout.end {
                return if end { m.index.end } else { m.index.start };
            }
            shift += m.index.len() as isize - m.layout.len() as isize;
        }
        (at as isize + shift) as usize
    }

    /// The inverse of [`Self::index_at`]: an index offset as a layout offset.
    /// Any position inside an inline box's source maps to its object
    /// character.
    pub fn layout_at(&self, at: usize) -> usize {
        let mut shift = 0isize;
        for m in &self.math {
            if at <= m.index.start {
                break;
            }
            if at < m.index.end {
                return m.layout.start;
            }
            shift += m.layout.len() as isize - m.index.len() as isize;
        }
        (at as isize + shift) as usize
    }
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

/// What an image item holds. Math and diagrams keep their SVG text and are
/// rasterized on demand (`media::cached_raster`): a window re-lays out on
/// every resize, and only visible media should pay for pixels.
pub enum ImageData {
    Pixels(Pixmap),
    Svg(String),
}

pub struct PlacedImage {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Space the image's line box keeps above it (leading), like `descent`
    /// keeps below: a display equation's 1em margins belong to its box.
    pub pad_top: f32,
    /// Space the baseline's descent keeps below the image in its line box.
    pub descent: f32,
    pub data: ImageData,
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
    /// The kept text ends at a protected tail (a replaced element's line or a
    /// details summary): Blink's range end reaches the page-chrome ancestors
    /// after it, so their block exits are copied too. Ordinary text, code and
    /// table row terminators end before them (measured against the copy
    /// oracle).
    pub ends_at_exit: bool,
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

/// UAX #29 segment starts of `text` (sorted byte offsets), the table word
/// lookups binary search. 4 bytes a segment, not per char.
fn segment_starts(text: &str) -> Vec<u32> {
    use unicode_segmentation::UnicodeSegmentation;
    text.split_word_bound_indices()
        .map(|(i, _)| i as u32)
        .collect()
}

/// The word around `offset` in `text`, by UAX #29 word boundaries - the
/// standard the WebView's own selection follows. Like Chromium's double
/// click, a word absorbs the spaces after it and a click in whitespace takes
/// the whitespace run. CJK text segments per ideograph (no dictionary), which
/// is UAX #29's default.
#[cfg(test)]
pub fn word_at(text: &str, offset: usize) -> (usize, usize) {
    word_at_in(&segment_starts(text), text, offset)
}

/// `word_at` over a precomputed table of segment starts, so repeated calls
/// during a drag cost a binary search instead of a full re-segmentation of the
/// document.
pub fn word_at_in(starts: &[u32], text: &str, offset: usize) -> (usize, usize) {
    if starts.is_empty() {
        return (0, 0);
    }
    let offset = offset.min(text.len());
    let i = match starts.binary_search(&(offset as u32)) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    let start = starts[i] as usize;
    let mut start = start;
    let mut end = starts.get(i + 1).map_or(text.len(), |&s| s as usize);
    let segment = &text[start..end];
    if !segment.is_empty() && segment.chars().all(|c| c == '\n') {
        // A line break is one UAX #29 segment at a time, so a paragraph
        // break is "\n\n": Chromium's word selection takes the whole run.
        while start > 0 && text[..start].ends_with('\n') {
            start -= 1;
        }
        while end < text.len() && text[end..].starts_with('\n') {
            end += 1;
        }
    } else if !segment.chars().all(char::is_whitespace) {
        // Chromium's double click keeps the spaces that follow a word.
        while end < text.len() {
            let c = text[end..].chars().next().unwrap();
            if c.is_whitespace() && c != '\n' && c != '\r' {
                end += c.len_utf8();
            } else {
                break;
            }
        }
    }
    (start, end)
}

/// End of `start..end` without trailing whitespace.
fn trimmed_end(text: &str, start: usize, end: usize) -> usize {
    start + text[start..end].trim_end().len()
}

/// The end a word drag should use: trailing spaces join only when the drag
/// has actually reached them (Chromium keeps "alpha " when dragging into its
/// space, but only "alpha beta" when dragging into "beta").
fn word_end(text: &str, start: usize, end: usize, at: usize) -> usize {
    let trimmed = trimmed_end(text, start, end);
    if at < trimmed {
        trimmed
    } else {
        end
    }
}

/// The whole-word range between the word under `anchor` and the word under
/// `focus`: the selection a drag makes after a double click. Measured against
/// Chromium: the anchor word's trailing spaces join when the drag stays in
/// them (and a whitespace anchor keeps its full extent), and the focus word
/// only joins with its trailing space when the drag reaches it.
pub fn word_range_near_in(
    starts: &[u32],
    text: &str,
    anchor: usize,
    focus: usize,
) -> std::ops::Range<usize> {
    let (anchor_start, anchor_end) = word_at_in(starts, text, anchor);
    let anchor_end = word_end(text, anchor_start, anchor_end, anchor);
    let (focus_start, focus_end) = word_at_in(starts, text, focus);
    let focus_end = word_end(text, focus_start, focus_end, focus);
    if focus >= anchor_end {
        anchor_start..focus_end
    } else if focus <= anchor_start {
        focus_start..anchor_end
    } else {
        anchor_start..anchor_end
    }
}

#[cfg(test)]
pub fn word_range_near(text: &str, anchor: usize, focus: usize) -> std::ops::Range<usize> {
    word_range_near_in(&segment_starts(text), text, anchor, focus)
}

/// Platform double-click interval and per-side slop in physical pixels, from
/// the same system settings the WebView follows (Windows defaults are 500 ms
/// and a 4x4 px rectangle).
fn double_click_limits() -> (std::time::Duration, f64) {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXDOUBLECLK, SM_CYDOUBLECLK,
        };
        let ms = unsafe { GetDoubleClickTime() };
        let slop = unsafe { GetSystemMetrics(SM_CXDOUBLECLK).max(GetSystemMetrics(SM_CYDOUBLECLK)) };
        // GetSystemMetrics is already scaled for the process DPI awareness:
        // multiplying by the window scale would double-scale at >100%.
        return (std::time::Duration::from_millis(ms as u64), slop as f64);
    }
    #[cfg(not(target_os = "windows"))]
    {
        (std::time::Duration::from_millis(500), 4.0)
    }
}

/// Whether a press at (x, y) completes a double click.
fn is_double_click(
    prev: Option<(std::time::Instant, f64, f64)>,
    now: std::time::Instant,
    x: f64,
    y: f64,
    limits: (std::time::Duration, f64),
) -> bool {
    let Some((then, px, py)) = prev else {
        return false;
    };
    let (interval, slop) = limits;
    // A clock that jumps backwards is a miss, not a panic.
    now.checked_duration_since(then).is_some_and(|d| d < interval)
        && (x - px).abs() <= slop
        && (y - py).abs() <= slop
}

/// Vertical extent of one top-level block, mirroring the HTML renderer's
/// `<div class="md-block" data-blk="N">` wrappers.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockBox {
    pub index: usize,
    pub y0: f32,
    pub y1: f32,
}

/// Painted vertical extent of one display-list item.
fn item_extent(item: &Placed) -> (f32, f32) {
    match item {
        Placed::Text(t) => (t.y - t.pad_top, t.y + t.layout.height() + t.pad_bottom),
        Placed::Rect(r) => (r.y, r.y + r.h),
        Placed::Line(l) => (
            l.y1.min(l.y2) - l.width / 2.0,
            l.y1.max(l.y2) + l.width / 2.0,
        ),
        Placed::Image(i) => (i.y - i.pad_top, i.y + i.h + i.descent),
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

/// A layout's height with every line box at least `strut` tall, as CSS does:
/// a line containing only a small inline (code, sup) is still as tall as the
/// block's font and line-height.
fn strut_height(layout: &Layout<Brush>, strut: f32) -> f32 {
    layout.lines().map(|l| l.metrics().line_height.max(strut)).sum()
}

/// The part of a line box below the baseline (descent + half-leading). An
/// inline image sits on the baseline, so the line is that much taller than
/// the image.
fn baseline_descent(layout: &Layout<Brush>) -> f32 {
    layout
        .lines()
        .next()
        .map(|l| {
            let m = l.metrics();
            (m.block_max_coord - m.baseline).max(0.0)
        })
        .unwrap_or(0.0)
}

/// The browser's strut for a font at `size` with `line_height`: font ascent
/// and descent plus half-leading, the half-leading truncated like Blink lays
/// out line boxes. The font metrics are the ones the platform's browser uses:
/// OS/2 typographic metrics when the font asks for them, the Windows metrics
/// on Windows (measured: canvas `fontBoundingBoxAscent` of Palatino Linotype
/// at 16.5px is 17/5), hhea elsewhere.
fn browser_strut(font: &parley::FontData, size: f32, line_height: f32) -> Option<(f32, f32)> {
    use skrifa::raw::TableProvider as _;
    let f = FontRef::from_index(font.data.as_ref(), font.index).ok()?;
    let upem = f.head().ok()?.units_per_em() as f32;
    let scale = size / upem;
    let os2 = f.os2().ok();
    let hhea = f.hhea().ok();
    let typo = os2
        .as_ref()
        .is_some_and(|o| o.fs_selection().contains(skrifa::raw::tables::os2::SelectionFlags::USE_TYPO_METRICS));
    let (a, d) = match (os2, hhea) {
        (Some(o), _) if typo => {
            (o.s_typo_ascender() as f32, -(o.s_typo_descender() as f32))
        }
        (Some(o), _) if cfg!(windows) => (o.us_win_ascent() as f32, o.us_win_descent() as f32),
        (_, Some(h)) => (h.ascender().to_i16() as f32, -(h.descender().to_i16() as f32)),
        _ => return None,
    };
    Some(strut_split(
        (a * scale).round(),
        (d * scale).round(),
        line_height,
    ))
}

/// Split a line box of `line_height` into ascent and descent around the
/// baseline, given the font's ascent and descent. Blink truncates the
/// half-leading toward negative infinity: a line shorter than the font's
/// content box pulls the baseline up.
fn strut_split(ascent: f32, descent: f32, line_height: f32) -> (f32, f32) {
    let half = ((line_height - ascent - descent) / 2.0).floor();
    (ascent + half, line_height - ascent - half)
}

/* ============================== font engine ============================== */

pub struct Engine {
    font_cx: FontContext,
    layout_cx: LayoutContext<Brush>,
    /// DPI factor of the current layout; set by `layout`.
    scale: f32,
    /// Ratio between screen layout units and the drawn size of a print job:
    /// 1 normally, `PRINT_FONT_PX / BODY` when laying out for the PDF. The
    /// drawing is shrunk by it to fit the 11pt print stylesheet, so absolute
    /// CSS lengths (which are physical) are enlarged by its inverse.
    print_scale: f32,
    /// Round shaped metrics to whole layout pixels. True for the screen;
    /// print turns it off so a line box splits its leading exactly as CSS
    /// says (half above, half below) instead of flooring the ascent.
    quantize: bool,
}

// The app's own CSS stacks, verbatim: parley parses a CSS family list, so the
// native renderer picks the same faces Chromium does on each platform.
const SERIF: &str = "\"Iowan Old Style\",\"Palatino Linotype\",Palatino,Georgia,Cambria,\"Times New Roman\",serif";
const SANS: &str = "-apple-system,BlinkMacSystemFont,\"Segoe UI\",Helvetica,Arial,sans-serif";
const MONO: &str = "ui-monospace,SFMono-Regular,SF Mono,Menlo,Consolas,monospace";

fn color(c: [u8; 3]) -> Brush {
    Brush { color: [c[0], c[1], c[2], 255] }
}

/// A font context with script fallback extended. fontique's bundled data
/// maps each script to a single font on Windows (Han to a Japanese UI font,
/// nothing at all for Common), which leaves characters that font lacks -
/// simplified-only Han (这), symbol codepoints (⑀) - as .notdef. The system's
/// other text fonts are appended after the existing pick: it stays first (a
/// Japanese document keeps its face) and only uncovered characters move down
/// the list. Families the system lacks are skipped. Where the reference
/// browser picks a different face than fontique's data, that face is put
/// first instead (see the `preferred` stacks below).
fn font_context() -> FontContext {
    use parley::fontique::{FallbackKey, Script};
    let mut cx = FontContext::new();
    // Broadly-covering text fonts, appended as a last resort: symbol and
    // emoji faces carry codepoints (⑀) that no text face has.
    const SYMBOLS: &[&str] = &[
        "Segoe UI Symbol",
        "Segoe UI Emoji",
        "Apple Symbols",
        "Apple Color Emoji",
        "Noto Sans Symbols",
        "Noto Sans Symbols 2",
        "Noto Color Emoji",
        "DejaVu Sans",
    ];
    let stacks: &[(&[u8; 4], &[&str])] = &[
        (
            b"Hani",
            &[
                "Microsoft YaHei UI",
                "Microsoft YaHei",
                "PingFang SC",
                "Hiragino Sans GB",
                "Noto Sans CJK SC",
                "Source Han Sans SC",
                "SimSun",
                "Malgun Gothic",
                "Apple SD Gothic Neo",
            ],
        ),
        // Characters without a script of their own inherit the surrounding
        // one, so a symbol in running text is queried under that text's
        // script (Latin in prose) - the tail belongs on both.
        (b"Latn", SYMBOLS),
        (b"Zyyy", SYMBOLS),
    ];
    for (script, names) in stacks {
        let key = FallbackKey::new(Script::from_bytes(**script), None);
        let mut families: Vec<_> = cx.collection.fallback_families(key).collect();
        for name in *names {
            if let Some(id) = cx.collection.family_id(name) {
                if !families.contains(&id) {
                    families.push(id);
                }
            }
        }
        cx.collection.set_fallbacks(key, families.into_iter());
    }
    // Scripts where the reference (Chromium) picks a different face than
    // fontique's data: the WebView's choice goes FIRST, since a line break
    // depends on the advances. Chromium on Windows draws Thai in Tahoma;
    // fontique picks Leelawadee UI, whose narrower advances fit a Thai
    // paragraph on one line where the WebView wraps it.
    let preferred: &[(&[u8; 4], &[&str])] = &[(
        b"Thai",
        &["Tahoma", "Leelawadee UI", "Thonburi", "Noto Sans Thai"],
    )];
    for (script, names) in preferred {
        let key = FallbackKey::new(Script::from_bytes(**script), None);
        let mut families: Vec<_> = Vec::new();
        for name in *names {
            if let Some(id) = cx.collection.family_id(name) {
                if !families.contains(&id) {
                    families.push(id);
                }
            }
        }
        for id in cx.collection.fallback_families(key) {
            if !families.contains(&id) {
                families.push(id);
            }
        }
        cx.collection.set_fallbacks(key, families.into_iter());
    }
    cx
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
            font_cx: font_context(),
            layout_cx: LayoutContext::new(),
            scale: 1.0,
            print_scale: 1.0,
            quantize: true,
        }
    }

    /// The DPI factor for text laid out outside a document layout (the tab
    /// strip paints its own chrome through a bare engine).
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale.max(1.0);
    }

    /// Lay out for a print job drawn at `print_scale`: absolute CSS lengths
    /// are enlarged by its inverse (see [`Engine::print_scale`]) and metrics
    /// stop being quantized, since the sheet is not a pixel grid.
    pub fn set_print_scale(&mut self, print_scale: f32) {
        self.print_scale = print_scale;
        self.quantize = false;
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
        let abs = scale / self.print_scale;
        let mut cursor = Cursor {
            engine: self,
            out: LaidOut::default(),
            width: width.max(160.0 * scale),
            y: 0.0,
            theme,
            indent: 0.0,
            scale,
            abs,
            base,
            quote: 0,
            footnotes: footnote_numbers(document),
            pending: 0.0,
            first: true,
            next_box_id: 0,
            at_line_start: true,
            verbatim_end: 0,
            line_break_pending: false,
            protected_end: 0,
            text_seen: false,
            last_leaf_start: 0,
            tail_end: 0,
            line_used: 0.0,
            run_x: None,
            line_top: 0.0,
            box_seen: false,
            replaced_tail: false,
            line_ascent: 0.0,
            line_descent: 0.0,
            run_first_line: 0.0,
            run_lines: 0,
            next_html_inline: false,
        };
        // The last leaf start reached inside each top-level block, recorded
        // when that block finishes: the final trim anchors on the last
        // significant block's own leaves, not on blocks after it that emit
        // nothing.
        let mut leaf_at_block_end = Vec::with_capacity(document.blocks.len());
        let mut tail_at_block_end = Vec::with_capacity(document.blocks.len());
        for (index, block) in document.blocks.iter().enumerate() {
            let first_item = cursor.out.items.len();
            cursor.tail_end = 0;
            cursor.next_html_inline = match (block, document.blocks.get(index + 1)) {
                (Block::HtmlBlock(_), Some(Block::HtmlBlock(next))) => {
                    let next = crate::sanitize::html_block_copy(next);
                    next.laid_out && !next.leading_block
                }
                _ => false,
            };
            let start = cursor.block(block, 0);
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
            leaf_at_block_end.push(cursor.last_leaf_start);
            tail_at_block_end.push(cursor.tail_end);
        }
        // The trailing margin is dropped: last-child has margin-bottom 0.
        cursor.out.height = cursor.y;
        // Blink never emits the last block's exit newline: exactly one
        // trailing newline is dropped. The index's own separators are all
        // trimmed; a newline owned by a run (a hard break, a code block's
        // final line, math annotation text) is kept except that last one.
        // A newline emitted inside a table row is different: Chromium exits
        // the row and cell blocks before its end-of-range guard, so the
        // clipboard keeps it (measured after a table, and after an empty
        // display formula in a cell - see `protected_end`).
        let mut keep = cursor.out.text.trim_end_matches('\n').len();
        let base = keep;
        for item in &cursor.out.items {
            match item {
                Placed::Text(t) if !t.range.is_empty() => keep = keep.max(t.range.end),
                Placed::IndexOnly(i) => keep = keep.max(i.range.end),
                _ => {}
            }
        }
        if cursor.out.text[..keep].ends_with('\n') {
            keep -= 1;
        }
        keep = keep.max(cursor.protected_end);
        // A separator stays only when a later block still reaches its exit
        // node: scan back past blocks that emit nothing (a void hr, an empty
        // display formula or whitespace-only styled text) to the first that
        // does. Measured: `hello\n\n- \n\n---\n` keeps `hello\n\n`, while
        // `hello\n\n---\n` copies `hello`.
        let significant = document
            .blocks
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, block)| exit_decision(block).map(|decides| (i, decides)));
        let mut tail_keep = 0;
        if let Some((i, decides)) = significant {
            if decides {
                keep = keep.max(leaf_at_block_end[i]);
            }
            keep = keep.max(tail_at_block_end[i]);
            tail_keep = tail_at_block_end[i];
        }
        let keep = keep.min(cursor.out.text.len());
        cursor.out.ends_at_exit = keep > base && keep == tail_keep;
        cursor.out.text.truncate(keep);
        // A run whose trailing separator was trimmed must not point past the
        // index: selection, hit testing and the PDF text map all slice it.
        // Clamp the end first, then the start, so a range can never invert.
        for item in &mut cursor.out.items {
            if let Placed::Text(t) = item {
                let end = t.range.end.min(keep);
                let start = t.range.start.min(end);
                if end != t.range.end {
                    t.range = start..end;
                    t.suffix_len = 0;
                }
            }
        }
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
        self.text_layout_at(
            text,
            width,
            base_size,
            family,
            brush,
            styles,
            line_height,
            Alignment::Start,
        )
    }

    /// `text_layout` with an explicit line alignment (table cells inherit
    /// their column's `text-align`).
    #[allow(clippy::too_many_arguments)]
    fn text_layout_at(
        &mut self,
        text: &str,
        width: f32,
        base_size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
        align: Alignment,
    ) -> Layout<Brush> {
        self.text_layout_full(
            text,
            width,
            base_size,
            family,
            brush,
            styles,
            line_height,
            align,
            // The app's CSS sets no `direction`: every block's base direction
            // is LTR, so an Arabic-only paragraph is an RTL run in an LTR
            // paragraph (left-aligned), exactly as in the WebView. `Auto`
            // would flip the whole paragraph to RTL and right-align it.
            parley::BaseDirection::Ltr,
        )
    }

    /// `text_layout_at` with an explicit paragraph base direction (table cells
    /// inherit `direction: ltr` from the app's CSS, so their base is LTR even
    /// for Arabic-only text).
    #[allow(clippy::too_many_arguments)]
    fn text_layout_full(
        &mut self,
        text: &str,
        width: f32,
        base_size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
        align: Alignment,
        base: parley::BaseDirection,
    ) -> Layout<Brush> {
        self.text_layout_boxes(
            text, width, 0.0, base_size, family, brush, styles, line_height, align, base, &[],
        )
    }

    /// `text_layout_full` with atomic inline boxes: each box sits on a U+FFFC
    /// object character of `text` (inline math; see [`FlatInline::layout_math`]).
    #[allow(clippy::too_many_arguments)]
    fn text_layout_boxes(
        &mut self,
        text: &str,
        width: f32,
        first_indent: f32,
        base_size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
        align: Alignment,
        base: parley::BaseDirection,
        boxes: &[InlineMathBox],
    ) -> Layout<Brush> {
        let mut builder = self
            .layout_cx
            .ranged_builder(&mut self.font_cx, text, self.scale, self.quantize);
        builder.set_base_direction(base);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(family.into())));
        builder.push_default(StyleProperty::FontSize(base_size));
        builder.push_default(StyleProperty::LineHeight(
            parley::LineHeight::FontSizeRelative(line_height),
        ));
        builder.push_default(StyleProperty::Brush(brush));
        // `.markdown-body{ word-wrap:break-word }`: an unbreakable token (a
        // long URL or identifier) breaks rather than overflowing the column.
        builder.push_default(StyleProperty::OverflowWrap(parley::OverflowWrap::BreakWord));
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
                    // sup,sub { font-size: smaller }: the UA style is 0.83em, not a guess.
                    builder.push(StyleProperty::FontSize(base_size * 0.83), style.range.clone());
                    builder.push(
                        StyleProperty::VerticalAlign(parley::VerticalAlign::SUPER),
                        style.range.clone(),
                    );
                }
                InlineStyle::Subscript => {
                    // sup,sub { font-size: smaller }: the UA style is 0.83em, not a guess.
                    builder.push(StyleProperty::FontSize(base_size * 0.83), style.range.clone());
                    builder.push(
                        StyleProperty::VerticalAlign(parley::VerticalAlign::SUB),
                        style.range.clone(),
                    );
                }
                InlineStyle::TableHeader => {
                    // `thead th{ font-weight:600; letter-spacing:.07em }`
                    builder.push(
                        StyleProperty::FontWeight(FontWeight::new(600.0)),
                        style.range.clone(),
                    );
                    builder.push(
                        StyleProperty::LetterSpacing(0.07 * base_size),
                        style.range.clone(),
                    );
                }
            }
        }
        for b in boxes {
            // The box is an inline-block, exactly like KaTeX's `.base`: it
            // reserves the formula's full extent with its baseline on the
            // line's, so a formula taller than the line's strut grows the
            // line (a short one leaves it at the strut).
            builder.push_inline_box(parley::InlineBox {
                id: b.id,
                index: b.layout.start,
                width: b.width,
                height: b.height,
                baseline: Some(b.baseline),
                vertical_align: parley::VerticalAlign::BASELINE,
            });
        }
        let mut layout = builder.build(text);
        layout.set_alignment(align, Default::default());
        if first_indent != 0.0 {
            // A run continuing a line after an inline box starts at the box's
            // right edge, but only its first line is narrowed: wrapped lines
            // use the full column again.
            layout.set_text_indent(first_indent, parley::IndentOptions::default());
        }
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
    /// `thead th`: weight 600 and `.07em` letter-spacing (frontend CSS).
    TableHeader,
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

/// One piece of a flattened run split at display-math boxes.
enum FlatPiece {
    Text(FlatInline),
    Math(MathSpan),
}

/// One math span in a flattened inline run: its byte range in the layout text
/// and the TeX math style KaTeX would give it.
#[derive(Clone, Debug)]
pub struct MathSpan {
    pub range: std::ops::Range<usize>,
    pub style: ratex_types::MathStyle,
    /// The formula sits inside emphasis. Its TeX source is pushed with no
    /// style of its own, so a failed formula reads this to inherit the
    /// surrounding italic (KaTeX's bare `.katex-error` is in the em).
    pub emphasis: bool,
    /// The formula sits inside strong text (the bare error is bold there).
    pub strong: bool,
}

/// Flattened inline content: plain text plus the style ranges over it.
#[derive(Clone, Default, Debug)]
pub struct FlatInline {
    pub text: String,
    pub styles: Vec<StyleRun>,
    /// Inline/display math in `text`: the copy index keeps the TeX source,
    /// the layout turns each into an atomic inline box.
    pub math: Vec<MathSpan>,
    /// A space was just emitted; further collapsible spaces are dropped.
    pending_space: bool,
    /// Byte ranges copied verbatim (image alt text): Chromium copies an
    /// alt attribute as-is, so its spaces neither collapse nor trim at a
    /// block boundary.
    verbatim: Vec<std::ops::Range<usize>>,
    /// A replaced box (an inline image) is the first / last thing in the
    /// text: a collapsible space next to it is not a line edge, even when
    /// the image has no alt text and emits no character.
    box_first: bool,
    box_last: bool,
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
                    // A pending space before a newline collapses; never pop
                    // anything else (a display formula sets `pending_space`
                    // without appending a space).
                    if self.pending_space && self.text.ends_with(' ') {
                        self.text.pop();
                    }
                    self.pending_space = false;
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
        if !text.is_empty() {
            // Text follows the box: the box no longer ends the line.
            self.box_last = false;
        }
        if let Some(style) = style {
            if start < self.text.len() {
                self.styles.push(StyleRun::new(start..self.text.len(), style));
            }
        }
    }

    /// Append copy text verbatim (an image's alt attribute): no whitespace
    /// collapsing at all, and the following collapsible space does not merge
    /// with it (the attribute is not a text node).
    fn push_verbatim(&mut self, text: &str) {
        let start = self.text.len();
        if start == 0 {
            self.box_first = true;
        }
        self.text.push_str(text);
        if start < self.text.len() {
            self.verbatim.push(start..self.text.len());
        }
        self.box_last = true;
        self.pending_space = false;
    }

    /// Mark the whole text as verbatim copy content (an image's alt
    /// attribute): its spaces are never collapsed or trimmed.
    fn mark_verbatim(&mut self) {
        if !self.text.is_empty() {
            self.verbatim = vec![0..self.text.len()];
        }
        self.pending_space = false;
    }

    /// Append another flattened run after this one, shifting its ranges.
    fn append(&mut self, mut other: FlatInline) {
        let shift = self.text.len();
        let moved = |r: &mut std::ops::Range<usize>| {
            *r = r.start + shift..r.end + shift;
        };
        other.styles.iter_mut().for_each(|r| moved(&mut r.range));
        other.math.iter_mut().for_each(|m| moved(&mut m.range));
        other.verbatim.iter_mut().for_each(moved);
        self.box_first = (shift == 0 && other.box_first) || self.box_first;
        self.box_last = other.box_last;
        self.pending_space = other.pending_space;
        self.styles.extend(other.styles);
        self.math.extend(other.math);
        self.verbatim.extend(other.verbatim);
        self.text.push_str(&other.text);
    }

    /// Whether byte `at` is part of a verbatim range.
    fn verbatim_at(&self, at: usize) -> bool {
        self.verbatim.iter().any(|r| r.start <= at && at < r.end)
    }

    /// How many leading spaces a start trim removes: collapsible ones only.
    fn leading_trim(&self) -> usize {
        let mut n = 0;
        while self.text[n..].starts_with(' ') && !self.verbatim_at(n) {
            n += 1;
        }
        n
    }

    /// A copy trimmed of collapsible spaces at the edges: a display formula is
    /// a block boundary, and the space hugging it collapses away (Chromium's
    /// copy and the rendered line both drop it). Verbatim alt text is never
    /// trimmed. Offsets are remapped.
    fn trimmed(&self, start: bool, end: bool) -> FlatInline {
        let mut text = self.text.clone();
        let mut shift = 0;
        if start {
            shift = self.leading_trim();
            text.drain(..shift);
        }
        if end {
            while text.ends_with(' ') && !self.verbatim_at(shift + text.len() - 1) {
                text.pop();
            }
        }
        let len = text.len();
        let clamp = |r: &std::ops::Range<usize>| {
            r.start.saturating_sub(shift).min(len)..r.end.saturating_sub(shift).min(len)
        };
        let styles = self
            .styles
            .iter()
            .filter_map(|r| {
                let range = clamp(&r.range);
                (range.start < range.end).then_some(StyleRun {
                    range,
                    style: r.style,
                    color: r.color,
                })
            })
            .collect();
        // A math box is a whole object character, never part of a trimmed
        // space: only boxes fully inside the kept range survive.
        let math = self
            .math
            .iter()
            .filter(|m| m.range.start >= shift && m.range.end <= shift + len)
            .map(|m| MathSpan {
                range: m.range.start - shift..m.range.end - shift,
                style: m.style,
                emphasis: m.emphasis,
                strong: m.strong,
            })
            .collect();
        let verbatim = remap_ranges(&self.verbatim, shift, len);
        FlatInline {
            text,
            styles,
            math,
            verbatim,
            pending_space: false,
            box_first: self.box_first && shift == 0,
            box_last: self.box_last && end,
        }
    }

    /// A copy of `range` of this run: text, clipped/remapped styles and the
    /// math boxes fully inside it (a box is a whole object character, so a
    /// slice boundary never splits one).
    fn slice(&self, range: std::ops::Range<usize>) -> FlatInline {
        let text = self.text[range.clone()].to_string();
        let shift = range.start;
        let len = text.len();
        let clamp = |r: &std::ops::Range<usize>| {
            r.start.saturating_sub(shift).min(len)..r.end.saturating_sub(shift).min(len)
        };
        let styles = self
            .styles
            .iter()
            .filter_map(|r| {
                let range = clamp(&r.range);
                (range.start < range.end).then_some(StyleRun {
                    range,
                    style: r.style,
                    color: r.color,
                })
            })
            .collect();
        let math = self
            .math
            .iter()
            .filter(|m| m.range.start >= range.start && m.range.end <= range.end)
            .map(|m| MathSpan {
                range: m.range.start - shift..m.range.end - shift,
                style: m.style,
                emphasis: m.emphasis,
                strong: m.strong,
            })
            .collect();
        let verbatim = remap_ranges(&self.verbatim, shift, len);
        FlatInline {
            text,
            styles,
            math,
            verbatim,
            pending_space: false,
            box_first: self.box_first && shift == 0,
            box_last: self.box_last,
        }
    }

    /// Split at display-math boxes: `.math-display{display:block}` makes each
    /// formula its own block wherever it sits in the inline tree (even inside
    /// emphasis or a link), so the surrounding text is laid out separately.
    /// Text pieces carry their range in `self.text`.
    fn split_display_math(&self) -> Vec<FlatPiece> {
        let mut out = Vec::new();
        let mut at = 0;
        for m in &self.math {
            if m.style != ratex_types::MathStyle::Display {
                continue;
            }
            if at < m.range.start {
                out.push(FlatPiece::Text(self.slice(at..m.range.start)));
            }
            out.push(FlatPiece::Math(m.clone()));
            at = m.range.end;
        }
        if at < self.text.len() {
            out.push(FlatPiece::Text(self.slice(at..self.text.len())));
        }
        out
    }

    fn push_all(
        &mut self,
        inlines: &[Inline],
        inherited: Option<InlineStyle>,
        accent: [u8; 4],
        footnotes: &std::collections::HashMap<String, usize>,
    ) {
        // The styles an inline inherits, accumulated: the innermost one
        // styles the text, but a failed formula's bare error keeps every
        // enclosing em/strong (nested `<em><strong>` is both italic and
        // bold in the page).
        #[derive(Clone, Copy, Default)]
        struct Ctx {
            style: Option<InlineStyle>,
            strong: bool,
            emphasis: bool,
        }
        let inherited = Ctx { style: inherited, ..Ctx::default() };
        // Iterative for the same reason as the model: inline nesting has no
        // depth limit and this runs on untrusted documents.
        enum Job<'a> {
            Inlines(&'a [Inline], Ctx),
            Inline(&'a Inline, Ctx),
            Text(&'a str, Option<InlineStyle>),
            Owned(String, Option<InlineStyle>),
            /// Math: pushed like text, then remembered as a layout box span
            /// with its TeX math style (`$...$` is text style, `$$...$$`
            /// display style wherever KaTeX renders it) and the styles it
            /// inherits (a failed formula's bare error is italic in an em).
            Math(String, ratex_types::MathStyle, Ctx),
            LinkEnd(usize, [u8; 4]),
            /// Copy text pushed verbatim (an image's alt attribute).
            Verbatim(String),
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
                    Inline::Text(t) => stack.push(Job::Text(t, inherited.style)),
                    Inline::Code(t) => stack.push(Job::Text(t, Some(InlineStyle::Code))),
                    // The math span's document text is its TeX source
                    // (without the delimiters), whitespace folded like
                    // Chromium's copy serializer.
                    Inline::InlineMath(t) => {
                        stack.push(Job::Math(
                            math_copy_text(t),
                            ratex_types::MathStyle::Text,
                            inherited,
                        ))
                    }
                    Inline::DisplayMath(t) => {
                        stack.push(Job::Math(
                            math_copy_text(t),
                            ratex_types::MathStyle::Display,
                            inherited,
                        ))
                    }
                    Inline::InlineHtml(html) | Inline::Html(html) => {
                        // One raw tag: an allowed <br> is a line break in
                        // copied text and on screen, an <img> copies its alt
                        // attribute, and every other tag contributes through
                        // its content (sibling inlines).
                        match crate::sanitize::inline_tag_copy(html) {
                            crate::sanitize::InlineTagCopy::LineBreak => {
                                stack.push(Job::Text("\n", None))
                            }
                            crate::sanitize::InlineTagCopy::AltText(alt) => {
                                stack.push(Job::Verbatim(alt))
                            }
                            crate::sanitize::InlineTagCopy::Nothing => stack.push(Job::Owned(
                                collapse_ws(&crate::sanitize::raw_text(html)),
                                None,
                            )),
                            crate::sanitize::InlineTagCopy::Rule
                            | crate::sanitize::InlineTagCopy::DetailsStart { .. }
                            | crate::sanitize::InlineTagCopy::DetailsEnd => {}
                        }
                    }
                    // A soft break is the source newline inside a paragraph:
                    // it renders as a space. A hard break (<br>) is a real
                    // line break in both rendering and copied text.
                    Inline::SoftBreak => stack.push(Job::Text(" ", None)),
                    Inline::HardBreak => stack.push(Job::Text("\n", None)),
                    Inline::Rule => {}
                    Inline::FootnoteReference(name) => {
                        let number = footnote_number(footnotes, name);
                        // `<sup class="footnote-reference">`: the raised box
                        // grows the line, exactly like the HTML renderer.
                        stack.push(Job::Owned(number.to_string(), Some(InlineStyle::Superscript)))
                    }
                    // The checkbox is a painted input element in the HTML
                    // renderer; its text contribution is the space that
                    // follows it (measured from Chromium's copy).
                    Inline::TaskListMarker(_) => stack.push(Job::Text(" ", None)),
                    Inline::Emphasis(c) => stack.push(Job::Inlines(
                        c,
                        Ctx { style: Some(InlineStyle::Emphasis), emphasis: true, ..inherited },
                    )),
                    Inline::Strong(c) => stack.push(Job::Inlines(
                        c,
                        Ctx { style: Some(InlineStyle::Strong), strong: true, ..inherited },
                    )),
                    Inline::Strikethrough(c) => stack.push(Job::Inlines(
                        c,
                        Ctx { style: Some(InlineStyle::Strike), ..inherited },
                    )),
                    Inline::Subscript(c) => stack.push(Job::Inlines(
                        c,
                        Ctx { style: Some(InlineStyle::Subscript), ..inherited },
                    )),
                    Inline::Superscript(c) => stack.push(Job::Inlines(
                        c,
                        Ctx { style: Some(InlineStyle::Superscript), ..inherited },
                    )),
                    Inline::Link(link) => {
                        stack.push(Job::LinkEnd(self.text.len(), accent));
                        stack.push(Job::Inlines(&link.content, inherited));
                    }
                    Inline::Image(image) => {
                        // Chromium copies an image as its alt attribute,
                        // verbatim: it is not a text node, so its spaces
                        // neither collapse against what precedes it nor trim
                        // at block boundaries. The serialized attribute is
                        // the same text the HTML renderer writes.
                        stack.push(Job::Verbatim(alt_text(&image.alt, |name| {
                            footnote_number(footnotes, name)
                        })));
                    }
                },
                Job::Text(t, style) => self.push(t, style),
                Job::Owned(s, style) => self.push(&s, style),
                Job::Math(tex, style, inherited) => {
                    // A display formula is a block boundary: whitespace
                    // hugging it collapses away, as in Chromium's copy and on
                    // screen, so the index keeps no space around the block.
                    let display = style == ratex_types::MathStyle::Display;
                    let emphasis = inherited.emphasis;
                    let strong = inherited.strong;
                    if display && self.text.ends_with(' ') {
                        self.text.pop();
                    }
                    let start = self.text.len();
                    self.push(&tex, None);
                    if self.text.len() > start {
                        // A formula that cannot render keeps its TeX source as
                        // plain text: it inherits the surrounding em/strong
                        // (the page's bare `.katex-error` does). A rendered one
                        // becomes an object character that inherits the same
                        // style harmlessly.
                        if inherited.emphasis {
                            self.styles
                                .push(StyleRun::new(start..self.text.len(), InlineStyle::Emphasis));
                        }
                        if inherited.strong {
                            self.styles
                                .push(StyleRun::new(start..self.text.len(), InlineStyle::Strong));
                        }
                        self.math.push(MathSpan {
                            range: start..self.text.len(),
                            style,
                            emphasis,
                            strong,
                        });
                    } else if display {
                        // An empty display formula still breaks the line: keep
                        // a zero-length span so the block splitter sees it.
                        self.math.push(MathSpan { range: start..start, style, emphasis, strong });
                    }
                    if display {
                        // The next collapsible space belongs to the block
                        // boundary (see `push`'s newline handling, which
                        // never pops a non-space).
                        self.pending_space = true;
                    }
                }
                Job::LinkEnd(start, accent) => self.styles.push(StyleRun {
                    range: start..self.text.len(),
                    style: InlineStyle::Link,
                    color: Some(accent),
                }),
                Job::Verbatim(text) => self.push_verbatim(&text),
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

    /// The text to lay out plus the inline boxes to place in it: every math
    /// span becomes one U+FFFC object character, rendered at `size` in
    /// `color`. A formula the engine cannot render stays as its TeX source -
    /// the text the copy index carries - so nothing disappears from the page.
    /// `first_id` keeps box ids unique across a document's text runs.
    fn layout_math(
        &self,
        size: f32,
        color: [u8; 3],
        scale: f32,
        first_id: u64,
    ) -> (String, Vec<InlineMathBox>) {
        self.layout_math_from(&self.text, size, color, scale, first_id)
    }

    /// [`Self::layout_math`] over `base`, an offset-compatible variant of
    /// `self.text` (a table header's uppercase display text: same byte
    /// offsets, so the math ranges still apply).
    fn layout_math_from(
        &self,
        base: &str,
        size: f32,
        color: [u8; 3],
        scale: f32,
        first_id: u64,
    ) -> (String, Vec<InlineMathBox>) {
        let mut out = String::with_capacity(base.len());
        let mut boxes = Vec::new();
        let mut last = 0;
        for (k, span) in self.math.iter().enumerate() {
            let range = &span.range;
            // The span's own TeX style: KaTeX sets `$...$` in text style and
            // `$$...$$` in display style wherever it renders them.
            let Some(media) = media::math_media(
                &self.text[range.clone()],
                1.21 * size,
                color,
                span.style,
            ) else {
                continue;
            };
            out.push_str(&base[last..range.start]);
            let start = out.len();
            out.push('\u{fffc}');
            let width = media.size.0 * scale;
            // The inline box is the formula's own extent. KaTeX's `.base` is a
            // line box too, but in running text the line's strut already
            // exceeds it (corpus pin #9 records the heading case, where it
            // does not).
            let height = media.size.1 * scale;
            boxes.push(InlineMathBox {
                layout: start..start + '\u{fffc}'.len_utf8(),
                index: range.clone(),
                id: first_id + k as u64,
                baseline: media.baseline * scale,
                width,
                height,
                media,
            });
            last = range.end;
        }
        out.push_str(&base[last..]);
        (out, boxes)
    }
}

/// Move style ranges from the copy index onto the layout text, whose offsets
/// differ wherever an inline box replaced its TeX source. A range edge inside
/// a box snaps to the box's matching edge, so the object character inherits
/// the style of the text it replaced.
fn map_styles(styles: &[StyleRun], math: &[InlineMathBox]) -> Vec<StyleRun> {
    let map = |at: usize, end: bool| -> usize {
        let mut shift = 0isize;
        for m in math {
            if at <= m.index.start {
                break;
            }
            if at < m.index.end {
                return if end { m.layout.end } else { m.layout.start };
            }
            shift += m.layout.len() as isize - m.index.len() as isize;
        }
        (at as isize + shift) as usize
    };
    styles
        .iter()
        .map(|s| StyleRun {
            range: map(s.range.start, false)..map(s.range.end, true),
            ..s.clone()
        })
        .collect()
}

/// Shift style ranges past text trimmed from the start of a run and clamp
/// them to the kept length: a style run keeps its own text after a trim, so
/// its range must move with the text - otherwise the first character of a
/// link after a display formula loses its accent.
fn remap_styles(styles: &[StyleRun], lead: usize, len: usize) -> Vec<StyleRun> {
    styles
        .iter()
        .filter_map(|r| {
            let range = r.range.start.saturating_sub(lead).min(len)
                ..r.range.end.saturating_sub(lead).min(len);
            (range.start < range.end).then_some(StyleRun {
                range,
                style: r.style,
                color: r.color,
            })
        })
        .collect()
}

/// Trim a run's copy text at the given edges and shift its style ranges to
/// match: a style run keeps its own text, so removing leading spaces moves
/// every range left by the same amount (see `remap_styles`). Verbatim alt
/// text is never trimmed.
fn trim_run(
    flat: &FlatInline,
    styles: &[StyleRun],
    start: bool,
    end: bool,
) -> (FlatInline, Vec<StyleRun>) {
    let lead = if start { flat.leading_trim() } else { 0 };
    let trimmed = flat.trimmed(start, end);
    let styles = remap_styles(styles, lead, trimmed.text.len());
    (trimmed, styles)
}

/// Shift a range list into a window that dropped `shift` bytes and keeps
/// `len`: used to carry verbatim runs through slices and trims.
fn remap_ranges(
    ranges: &[std::ops::Range<usize>],
    shift: usize,
    len: usize,
) -> Vec<std::ops::Range<usize>> {
    ranges
        .iter()
        .filter_map(|r| {
            let range = r.start.saturating_sub(shift).min(len)..r.end.saturating_sub(shift).min(len);
            (range.start < range.end).then_some(range)
        })
        .collect()
}

/// The number for a footnote name. `footnote_numbers` numbers every name the
/// renderer can see, so the fallback is defensive; it takes the next free
/// number rather than 1, which would collide with a real footnote's label.
fn footnote_number(
    footnotes: &std::collections::HashMap<String, usize>,
    name: &str,
) -> usize {
    footnotes.get(name).copied().unwrap_or(footnotes.len() + 1)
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
    /// Absolute-length factor: `scale` normally, `scale / print_scale` for a
    /// print layout, where a CSS px must stay a physical 1/96 inch.
    abs: f32,
    /// Document base (directory or URL) for resolving relative media refs.
    base: Option<&'a str>,
    /// Blockquote nesting, for the inherited quote typography.
    quote: usize,
    /// Footnote name -> number, numbered on first use exactly like the HTML
    /// renderer so the copied text carries the same numbers.
    footnotes: std::collections::HashMap<String, usize>,
    /// Bottom margin of the last block, not yet applied. CSS collapses
    /// adjacent vertical margins: the gap is max(previous bottom, next top),
    /// never their sum. Discarded at the document end, which is exactly
    /// `.markdown-body>*:last-child{ margin-bottom:0 }`.
    pending: f32,
    /// True until the first top-level block, for
    /// `.markdown-body>*:first-child{ margin-top:0 }`.
    first: bool,
    /// Next parley inline-box id; box ids only need to be unique per layout.
    next_box_id: u64,
    /// Copy-index whitespace state: the index is at a line start (document
    /// start, after a block separator, or right after a display formula - a
    /// block of its own), so a collapsible space there disappears.
    at_line_start: bool,
    /// Index length right after the last verbatim push (image alt text):
    /// its trailing spaces are attribute text, never trimmed at a block
    /// boundary.
    verbatim_end: usize,
    /// A block ended and the line break after it is not written yet: it is
    /// materialized before the next content, and a cell separator at that
    /// point is dropped (the break replaces it).
    line_break_pending: bool,
    /// Index length up to the last newline that Chromium cannot trim: a
    /// newline emitted inside a table row (a block formula's line break or
    /// the row terminator) is produced by nodes the TextIterator exits before
    /// its end-of-range guard, so the clipboard keeps it even though it ends
    /// the document. The document-end trim in `layout` keeps this prefix.
    protected_end: usize,
    /// A real text node has been copied. Chromium's ExitNode only emits the
    /// newline after a block when its `last_text_node_` is set
    /// (text_iterator.cc), and an image's alt text is emitted as the element,
    /// not as a text node: a document that starts with image-only paragraphs
    /// gets one newline between blocks instead of a paragraph blank line
    /// until some actual text appears.
    text_seen: bool,
    /// Index length when the last block (in reading order) started: the trim
    /// only suppresses a pending exit the last block actually emitted.
    last_leaf_start: usize,
    /// Index length after a block whose trailing newline a copy keeps even at
    /// the document end (an HTML block ending in a replaced element or a
    /// details summary). Zero when the block has no such tail.
    tail_end: usize,
    /// Inline advance used on the current text line by the last laid-out run,
    /// relative to `indent`: a raw `<img>` after text is placed at its end.
    line_used: f32,
    /// Start x for the next text run when it continues a line after an
    /// inline replaced box; `None` starts at `indent`.
    run_x: Option<f32>,
    /// Top y of the last line laid out: a run continuing a line after an
    /// inline box starts here, not below the whole previous run.
    line_top: f32,
    /// A replaced box (image, checkbox) has been emitted. Blink's text state
    /// counts it as emitted even when it contributes no character (an image
    /// with empty alt), which decides later block separators and whether a
    /// leading <br> copies.
    box_seen: bool,
    /// The last thing emitted was a replaced box: a collapsible space before
    /// it is not at a line edge, so a following boundary keeps it.
    replaced_tail: bool,
    /// Ascent and descent of the last laid-out text line: a replaced box sits
    /// on its baseline, so a taller image grows the line box.
    line_ascent: f32,
    line_descent: f32,
    /// Height of the first line of the last text run: a run continuing after
    /// an inline box shares that line, so only its later lines add height.
    run_first_line: f32,
    /// Line count of the last text run: a one-line run shares the whole line
    /// with an inline box, so the line's ascent is the max of both.
    run_lines: usize,
    /// The next block is an HTML fragment that opens with inline content:
    /// the whitespace between two `display:contents` wrappers copies as one
    /// space, not a block newline.
    next_html_inline: bool,
}

/// What a paragraph segment is: a text run, an image (own row) or a painted
/// checkbox.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Text,
    Image,
    Checkbox,
    /// A display formula inside a paragraph: `.math-display{display:block}`
    /// gives it its own line, centred, even mid-sentence.
    Math,
}

/// One piece of a laid-out table cell.
enum CellPiece {
    /// A text line.
    Text {
        layout: Layout<Brush>,
        /// The copy text, trimmed exactly like the layout.
        text: String,
        /// The painted text (a header cell is uppercased).
        display: String,
        /// Verbatim ranges in `text` (image alt text).
        verbatim: Vec<std::ops::Range<usize>>,
        math: Vec<InlineMathBox>,
        /// Paint offset within the piece (a failed formula's top margin).
        dy: f32,
        /// This line is a block formula's error text: it starts a new line
        /// and leaves a pending break after it, like a rendered formula.
        block: bool,
        height: f32,
    },
    /// A display formula block (`.katex-display`), with its 1em margins.
    Math {
        /// The rendered formula; `None` for an empty one.
        media: Option<media::MediaSvg>,
        /// The TeX source copied in its place; empty for an empty formula.
        tex: String,
        height: f32,
    },
}

/// A cell as a vertical stack: `.katex-display{display:block}` breaks the
/// cell's text into lines around each display formula.
struct CellContent {
    pieces: Vec<CellPiece>,
    width: f32,
    height: f32,
}

const BODY: f32 = 16.5;
const LINE: f32 = 1.68;

/// `blockquote{font-size:1.05em}` compounds: the font size at quote depth
/// `depth` (0 is the body).
fn quote_font(depth: usize) -> f32 {
    BODY * 1.05f32.powi(depth as i32)
}
/// `.page{ max-width:860px; margin:0 auto; padding:40px 36px 96px }`.
const PAGE_MAX_WIDTH: f32 = 860.0;
const PAGE_PAD_X: f32 = 36.0;
const PAGE_PAD_TOP: f32 = 40.0;
const PAGE_PAD_BOTTOM: f32 = 96.0;
/// One wheel notch / arrow key: 48 logical px per line of scroll.
const SCROLL_STEP: f32 = 48.0;

/// Edge band (logical px) where a drag scrolls the view.
const DRAG_EDGE: f64 = 24.0;

/// Scroll for a selection drag at `y` in a window `height` tall: zero away
/// from the edges, growing as the pointer passes the `edge` band. Positive
/// scrolls the content down (the pointer is above the window).
fn drag_scroll_delta(y: f64, height: f64, edge: f64) -> f32 {
    if y < edge {
        (edge - y) as f32
    } else if y > height - edge {
        -((y - (height - edge)) as f32)
    } else {
        0.0
    }
}
/// Containers recurse while laying out; past this depth the rest of the
/// subtree is rendered as flattened text at the current indent, so a 2 KB
/// paste of 10k nested quotes cannot overflow the stack.
const MAX_NEST: usize = 24;

/// `text-transform: uppercase`, applied only where every char keeps its UTF-8
/// byte length: the display string then has exactly the index's offsets, so
/// cluster ranges still map 1:1 onto the document text and copying yields the
/// original casing. Chars whose uppercase is multi-char (ß -> SS) or a
/// different byte length (ı -> I, 2 bytes to 1) keep their original form.
fn uppercase_exact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let mut up = c.to_uppercase();
        let first = up.next().unwrap();
        if up.next().is_none() && first.len_utf8() == c.len_utf8() {
            out.push(first);
        } else {
            out.push(c);
        }
    }
    out
}

/// The display text and styles of one table cell: header cells are uppercased
/// and carry `thead th`'s weight and letter-spacing under any inline markup.
fn cell_display(flat: &FlatInline, header: bool) -> (String, Vec<StyleRun>) {
    if !header {
        return (flat.text.clone(), flat.styles.clone());
    }
    let text = uppercase_exact(&flat.text);
    let mut styles = Vec::with_capacity(flat.styles.len() + 1);
    styles.push(StyleRun {
        range: 0..text.len(),
        style: InlineStyle::TableHeader,
        color: None,
    });
    styles.extend(flat.styles.iter().cloned());
    (text, styles)
}

/// One annotation's stored anchor: the quoted text, its surrounding context
/// and where it used to be. The same shape the WebView stores, so both
/// renderers resolve an annotation to the same range. Resolved against the
/// current index whenever the layout changes.
#[derive(Clone, Debug, PartialEq)]
pub struct AnnotationAnchor {
    pub exact: String,
    pub prefix: String,
    pub suffix: String,
    pub start: usize,
    pub end: usize,
}

/// An annotation resolved to the current text, ready to paint.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintedAnnotation {
    /// The store row it came from, when it was loaded from the store.
    pub id: Option<i64>,
    pub range: std::ops::Range<usize>,
    pub color: [u8; 4],
}

/// One annotation the view keeps: its stored anchor, colour, and - when it
/// came from the store - the row id used to delete it.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedAnnotation {
    pub id: Option<i64>,
    pub anchor: AnnotationAnchor,
    pub color: [u8; 4],
    /// The store's colour name, which the palette applies, and its note.
    pub color_name: String,
    pub note: String,
}

/// The annotation store keeps JS string positions: UTF-16 code units, not
/// bytes (db.rs documents `start`/`end` as JS offsets). The byte offset of
/// the char boundary at or before unit `units`, and whether it is exactly
/// that boundary (a mid-char offset cannot name a range).
fn utf16_to_byte(text: &str, units: usize) -> (usize, bool) {
    let mut u = 0;
    for (i, c) in text.char_indices() {
        if u >= units {
            return (i, u == units);
        }
        u += c.len_utf16();
    }
    (text.len(), u == units)
}

fn common_prefix_utf16(a: &str, b: &str) -> usize {
    a.encode_utf16()
        .zip(b.encode_utf16())
        .take_while(|(x, y)| x == y)
        .count()
}

fn common_suffix_utf16(a: &str, b: &str) -> usize {
    // Unit by unit from the end: two different astral chars can still share
    // their low surrogate, and the WebView counts that half-match.
    let mut n = 0;
    let mut a = a.chars().rev();
    let mut b = b.chars().rev();
    loop {
        let (Some(x), Some(y)) = (a.next(), b.next()) else { return n };
        let mut xu = [0u16; 2];
        let mut yu = [0u16; 2];
        let xn = x.encode_utf16(&mut xu).len();
        let yn = y.encode_utf16(&mut yu).len();
        let mut k = 1;
        while k <= xn.min(yn) {
            if xu[xn - k] != yu[yn - k] {
                return n;
            }
            n += 1;
            k += 1;
        }
        if xn != yn {
            return n;
        }
    }
}

/// ECMAScript's `trim()` set: White_Space without NEL, plus the BOM that JS
/// strips but Rust's `is_whitespace` does not. (The U+001C-1F separators are
/// kept by JS and are not White_Space in Rust either.)
fn js_space(c: char) -> bool {
    match c {
        '\u{85}' => false,
        '\u{feff}' => true,
        _ => c.is_whitespace(),
    }
}

/// Byte index of the char boundary at or before `units` UTF-16 units before
/// `at`. A window cut mid-char (the JS would keep a lone surrogate, which can
/// never equal real text) widens to the whole char.
fn byte_before(text: &str, at: usize, units: usize) -> usize {
    let mut u = 0;
    let mut i = at;
    while i > 0 && u < units {
        let c = text[..i].chars().next_back().unwrap();
        u += c.len_utf16();
        i -= c.len_utf8();
    }
    i
}

/// Byte index after at most `units` UTF-16 units from `at`.
fn byte_after(text: &str, at: usize, units: usize) -> usize {
    let mut u = 0;
    let mut i = at;
    while i < text.len() && u < units {
        let c = text[i..].chars().next().unwrap();
        u += c.len_utf16();
        i += c.len_utf8();
    }
    i
}

/// Resolve a stored anchor against `text`, exactly as the WebView's
/// `resolveAnchor` does: the stored offsets win when the quote is still
/// there; a unique quote is found anywhere; a duplicated one is decided by
/// its context (common prefix/suffix, a strictly better candidate with at
/// least 8 context units wins) and refused on a tie.
///
/// Everything is compared in the store's own units - UTF-16 code units - so
/// multibyte and astral text resolve to the same occurrence the WebView picks.
/// Offsets are `usize` here where JS coerces them with `| 0` (ToInt32); the
/// store caps them at the document size (4 MiB, db.rs), far below 2^31, so a
/// stored anchor cannot see the difference - only a caller passing offsets of
/// 2^32 or more directly could.
pub fn resolve_anchor(text: &str, a: &AnnotationAnchor) -> Option<std::ops::Range<usize>> {
    if a.exact.trim_matches(js_space).is_empty() {
        return None;
    }
    let exact = a.exact.as_str();
    let (start, start_ok) = utf16_to_byte(text, a.start);
    let (end, end_ok) = utf16_to_byte(text, a.end);
    if a.start < a.end && start_ok && end_ok && text.get(start..end) == Some(exact) {
        return Some(start..end);
    }
    // Overlapping occurrences, like the WebView's `indexOf(exact, i + 1)`
    // loop: `match_indices` would yield disjoint ones and change the
    // unique/duplicate decision.
    let mut candidates = Vec::new();
    let mut from = 0;
    while let Some(i) = text[from..].find(exact) {
        let at = from + i;
        candidates.push(at);
        from = at + text[at..].chars().next().map_or(1, |c| c.len_utf8());
    }
    match candidates.len() {
        0 => None,
        1 => Some(candidates[0]..candidates[0] + exact.len()),
        _ => {
            // Context can only disambiguate a duplicated quote; a tie refuses.
            let pre_len = a.prefix.encode_utf16().count();
            let suf_len = a.suffix.encode_utf16().count();
            let mut best: Option<(usize, usize, usize, usize)> = None;
            let (mut best_score, mut second) = (0usize, 0usize);
            for &c in &candidates {
                let pre_start = byte_before(text, c, pre_len);
                let after = c + exact.len();
                let suf_end = byte_after(text, after, suf_len);
                let p = common_suffix_utf16(&text[pre_start..c], &a.prefix);
                let s = common_prefix_utf16(&text[after..suf_end], &a.suffix);
                let score = p * 2 + s * 2;
                if best.is_none() || score > best_score {
                    second = best_score;
                    best_score = score;
                    best = Some((score, p, s, c));
                } else if score > second {
                    second = score;
                }
            }
            let (score, p, s, c) = best?;
            (second < score && p + s >= 8).then(|| c..c + exact.len())
        }
    }
}

/// A markdown table column's CSS `text-align` as a parley line alignment.
///
/// CSS is physical: `text-align: right` puts the line at the right edge even
/// when the cell text is RTL. Parley's `Start`/`End` follow the paragraph
/// direction, so they are wrong here - the app's cells are `direction: ltr`
/// and the alignment is Left/Center/Right.
fn table_alignment(a: Option<&pulldown_cmark::Alignment>) -> Alignment {
    match a {
        Some(pulldown_cmark::Alignment::Center) => Alignment::Center,
        Some(pulldown_cmark::Alignment::Right) => Alignment::Right,
        _ => Alignment::Left,
    }
}

/// A block-level raw element in a paragraph's inline flow.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Rule,
    DetailsStart { open: bool },
    DetailsEnd,
}

/// Classify one inline as a block-level raw element: `<hr>`, `<details>` and
/// markdown's own inline rule. Everything else is ordinary inline content.
fn inline_mark(inline: &Inline) -> Option<Mark> {
    match inline {
        Inline::Rule => Some(Mark::Rule),
        Inline::InlineHtml(html) | Inline::Html(html) => {
            match crate::sanitize::inline_tag_copy(html) {
                crate::sanitize::InlineTagCopy::Rule => Some(Mark::Rule),
                crate::sanitize::InlineTagCopy::DetailsStart { open } => {
                    Some(Mark::DetailsStart { open })
                }
                crate::sanitize::InlineTagCopy::DetailsEnd => Some(Mark::DetailsEnd),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The children of an inline container that the hoisting walks through.
fn container_children(inline: &Inline) -> Option<&[Inline]> {
    match inline {
        Inline::Emphasis(c)
        | Inline::Strong(c)
        | Inline::Strikethrough(c)
        | Inline::Subscript(c)
        | Inline::Superscript(c) => Some(c),
        Inline::Link(link) => Some(&link.content),
        _ => None,
    }
}

/// Rebuild a container around a run of its hoisted children.
fn rebuild_container(source: &Inline, content: Vec<Inline>) -> Inline {
    match source {
        Inline::Emphasis(_) => Inline::Emphasis(content),
        Inline::Strong(_) => Inline::Strong(content),
        Inline::Strikethrough(_) => Inline::Strikethrough(content),
        Inline::Subscript(_) => Inline::Subscript(content),
        Inline::Superscript(_) => Inline::Superscript(content),
        Inline::Link(link) => Inline::Link(Box::new(LinkInline {
            dest: link.dest.clone(),
            title: link.title.clone(),
            email: link.email,
            content,
        })),
        _ => unreachable!("not a container"),
    }
}

/// Clone an inline tree iteratively: inline nesting has no depth limit and
/// the derived `Clone` would recurse on a hostile document. Containers and an
/// image's alt text are rebuilt level by level on an explicit stack.
fn clone_inline(inline: &Inline) -> Inline {
    enum Work<'a> {
        Visit(&'a Inline),
        List(&'a [Inline]),
        Finish(&'a Inline),
        FinishImage(&'a ImageInline),
    }
    let mut frames: Vec<Vec<Inline>> = vec![Vec::new()];
    let mut work = vec![Work::Visit(inline)];
    while let Some(job) = work.pop() {
        match job {
            Work::Visit(i) => {
                if let Some(children) = container_children(i) {
                    work.push(Work::Finish(i));
                    work.push(Work::List(children));
                } else if let Inline::Image(image) = i {
                    work.push(Work::FinishImage(image));
                    work.push(Work::List(&image.alt));
                } else {
                    // Leaves: strings and scalars, no nested inline lists.
                    // Cloned variant by variant so `Inline` never needs a
                    // derived (recursive) Clone.
                    let leaf = match i {
                        Inline::Text(t) => Inline::Text(t.clone()),
                        Inline::Code(t) => Inline::Code(t.clone()),
                        Inline::InlineMath(t) => Inline::InlineMath(t.clone()),
                        Inline::DisplayMath(t) => Inline::DisplayMath(t.clone()),
                        Inline::Html(t) => Inline::Html(t.clone()),
                        Inline::InlineHtml(t) => Inline::InlineHtml(t.clone()),
                        Inline::SoftBreak => Inline::SoftBreak,
                        Inline::HardBreak => Inline::HardBreak,
                        Inline::Rule => Inline::Rule,
                        Inline::FootnoteReference(t) => Inline::FootnoteReference(t.clone()),
                        Inline::TaskListMarker(done) => Inline::TaskListMarker(*done),
                        Inline::Emphasis(_)
                        | Inline::Strong(_)
                        | Inline::Strikethrough(_)
                        | Inline::Subscript(_)
                        | Inline::Superscript(_)
                        | Inline::Link(_)
                        | Inline::Image(_) => unreachable!("containers are handled above"),
                    };
                    frames.last_mut().unwrap().push(leaf);
                }
            }
            Work::List(list) => {
                frames.push(Vec::new());
                for item in list.iter().rev() {
                    work.push(Work::Visit(item));
                }
            }
            Work::Finish(container) => {
                let run = frames.pop().expect("container frame");
                frames.last_mut().unwrap().push(rebuild_container(container, run));
            }
            Work::FinishImage(image) => {
                let alt = frames.pop().expect("alt frame");
                frames.last_mut().unwrap().push(Inline::Image(Box::new(ImageInline {
                    dest: image.dest.clone(),
                    title: image.title.clone(),
                    alt,
                })));
            }
        }
    }
    frames.pop().and_then(|mut f| f.pop()).expect("one root inline")
}

/// Inline flow content owned by the hoisting walk, dropped iteratively: a
/// hostile document can nest inlines without limit, and the derived drop glue
/// would recurse on the rebuilt containers.
struct Hoisted(Vec<Inline>);

impl std::ops::Deref for Hoisted {
    type Target = [Inline];
    fn deref(&self) -> &[Inline] {
        &self.0
    }
}

impl Drop for Hoisted {
    fn drop(&mut self) {
        let mut stack = std::mem::take(&mut self.0);
        while let Some(inline) = stack.pop() {
            match inline {
                Inline::Emphasis(c)
                | Inline::Strong(c)
                | Inline::Strikethrough(c)
                | Inline::Subscript(c)
                | Inline::Superscript(c) => stack.extend(c),
                Inline::Link(link) => stack.extend(link.content),
                Inline::Image(image) => stack.extend(image.alt),
                _ => {}
            }
        }
    }
}

/// Lift block-level raw elements out of a paragraph's inline tree and drop
/// the content of a closed `<details>`, producing the flat item sequence the
/// browser's parser leaves behind: the paragraph closes at the block, so the
/// block is a sibling of the paragraph's text, and a container (`em`,
/// `strong`, a link) is reopened on the far side by the parser's formatting
/// element reconstruction. Iterative: inline nesting has no depth limit and
/// this runs on untrusted documents.
fn hoist_inline_blocks(inlines: &[Inline]) -> Hoisted {
    /// Work in document order on an explicit stack.
    enum Work<'a> {
        /// Walk a list; `fresh` opens a frame for a container's children.
        List(&'a [Inline], bool),
        /// A container's children are done: split the frame at block markers
        /// and reopen the container around each run.
        Finish(&'a Inline),
    }
    let mut frames: Vec<Vec<Inline>> = vec![Vec::new()];
    let mut work = vec![Work::List(inlines, false)];
    // `<details>` nesting: shown frames and the count of closed ones that
    // currently hide content.
    let mut stack: Vec<(bool, bool)> = Vec::new(); // (shown, hidden_here)
    let mut hidden = 0usize;
    while let Some(job) = work.pop() {
        match job {
            Work::List(list, fresh) => {
                if fresh {
                    frames.push(Vec::new());
                }
                let mut i = 0usize;
                while i < list.len() {
                    let inline = &list[i];
                    if let Some(mark) = inline_mark(inline) {
                        match mark {
                            Mark::DetailsStart { open } => {
                                let shown = hidden == 0;
                                let hidden_here = shown && !open;
                                if hidden_here {
                                    hidden += 1;
                                }
                                stack.push((shown, hidden_here));
                                if shown {
                                    frames.last_mut().unwrap().push(clone_inline(inline));
                                }
                            }
                            Mark::DetailsEnd => {
                                if let Some((shown, hidden_here)) = stack.pop() {
                                    if hidden_here {
                                        hidden -= 1;
                                    }
                                    if shown {
                                        frames.last_mut().unwrap().push(clone_inline(inline));
                                    }
                                }
                            }
                            Mark::Rule => {
                                if hidden == 0 {
                                    frames.last_mut().unwrap().push(clone_inline(inline));
                                }
                            }
                        }
                        i += 1;
                        continue;
                    }
                    if let Some(children) = container_children(inline) {
                        // children, then finish, then the rest of this list.
                        work.push(Work::List(&list[i + 1..], false));
                        work.push(Work::Finish(inline));
                        work.push(Work::List(children, true));
                        break;
                    }
                    if hidden == 0 {
                        frames.last_mut().unwrap().push(clone_inline(inline));
                    }
                    i += 1;
                }
            }
            Work::Finish(container) => {
                let inner = frames.pop().expect("container frame");
                // Consume the frame: runs are moved into the reopened
                // container, never cloned (a clone of a deep subtree
                // recurses).
                let mut run = Vec::new();
                for item in inner {
                    if inline_mark(&item).is_some() {
                        if !run.is_empty() {
                            frames
                                .last_mut()
                                .unwrap()
                                .push(rebuild_container(container, std::mem::take(&mut run)));
                        }
                        frames.last_mut().unwrap().push(item);
                    } else {
                        run.push(item);
                    }
                }
                if !run.is_empty() {
                    frames.last_mut().unwrap().push(rebuild_container(container, run));
                }
            }
        }
    }
    frames.pop().map(Hoisted).expect("root frame")
}

impl<'a> Cursor<'a> {
    fn push(&mut self, item: Placed) {
        self.out.items.push(item);
    }

    /// Move every display-list item placed since `from` down by `dy`: a text
    /// run that shares a line with an inline box is laid out from the line top
    /// and then shifted onto the box's taller line.
    fn shift_items(&mut self, from: usize, dy: f32) {
        if dy == 0.0 {
            return;
        }
        for item in &mut self.out.items[from..] {
            match item {
                Placed::Text(t) => t.y += dy,
                Placed::Rect(r) => r.y += dy,
                Placed::Line(l) => {
                    l.y1 += dy;
                    l.y2 += dy;
                }
                Placed::Image(i) => i.y += dy,
                Placed::IndexOnly(i) => i.y += dy,
            }
        }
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

    /// The width `text-wrap:balance` picks for a heading: the narrowest width
    /// that keeps the line count the available width gives, so the lines come
    /// out even. Like Chromium, only for blocks of at most six lines. Break
    /// positions are discrete, so any width inside the threshold interval
    /// gives the same lines; the caller draws at the returned width. The probe
    /// lays the heading out exactly as the draw will (inline math included:
    /// its media comes from the media cache).
    #[allow(clippy::too_many_arguments)]
    fn balanced_width(
        &mut self,
        flat: &FlatInline,
        width: f32,
        size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
    ) -> f32 {
        let count = |this: &mut Self, w| {
            let (text, math) =
                flat.layout_math(size, [brush.color[0], brush.color[1], brush.color[2]], this.scale, 0);
            if text.trim().is_empty() {
                return 0;
            }
            let styles = map_styles(styles, &math);
            this.engine
                .text_layout_boxes(
                    &text,
                    w,
                    0.0,
                    size,
                    family,
                    brush,
                    &styles,
                    line_height,
                    Alignment::Start,
                    parley::BaseDirection::Ltr,
                    &math,
                )
                .lines()
                .count()
        };
        let lines = count(self, width);
        if lines <= 1 || lines > 6 {
            return width;
        }
        let (mut lo, mut hi) = (1.0f32, width);
        for _ in 0..24 {
            let mid = (lo + hi) / 2.0;
            if count(self, mid) <= lines {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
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
        // The line box is never shorter than the block's strut.
        let height = strut_height(&layout, size * line_height);
        if para {
            self.text_item_para(x, self.y, layout, text);
        } else {
            self.text_item(x, self.y, layout, text);
        }
        height
    }

    /// Lay out document text. The app's CSS sets no `direction`, so every
    /// block's base direction is LTR: an Arabic-only paragraph is an RTL run
    /// inside an LTR paragraph (left-aligned), exactly as in the WebView.
    /// `Auto` would flip the whole paragraph to RTL and right-align it; only
    /// the find bar (a text field that follows its content) uses `Auto`.
    #[allow(clippy::too_many_arguments)]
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
        self.engine.text_layout_full(
            text,
            width,
            base_size,
            family,
            brush,
            styles,
            line_height,
            Alignment::Start,
            parley::BaseDirection::Ltr,
        )
    }

    /// One flattened inline run with its math as atomic inline boxes: the
    /// layout carries a U+FFFC object where the copy index keeps the TeX
    /// source. `suffix` is the run's copy separator.
    #[allow(clippy::too_many_arguments)]
    fn text_flat(
        &mut self,
        flat: &FlatInline,
        x: f32,
        width: f32,
        size: f32,
        family: &str,
        brush: Brush,
        styles: &[StyleRun],
        line_height: f32,
        suffix: &str,
        trim: (bool, bool),
    ) -> f32 {
        // A run that starts a line (block start, or right after a display
        // formula, which is a block of its own) drops its leading collapsible
        // space; one that ends a line drops its trailing one: Chromium's copy
        // never keeps a collapsible space at either edge. A replaced box is
        // not a line edge: the space beside an image (even one with no alt
        // text) is copied.
        // A run continuing a line after an inline box starts where the box
        // ended. Only its first line is narrowed; wrapped lines use the full
        // column, so this is a first-line indent rather than a width cut.
        let offset = self.run_x.take().map_or(0.0, |rx| (rx - self.indent).max(0.0));
        let x = if offset > 0.0 { self.indent } else { x };
        // A replaced element leaves Blink's text state on the element itself,
        // not on a newline: the run after it is not at a line start.
        let start_trim = trim.0 || (self.at_line_start && !flat.box_first && !self.replaced_tail);
        // A paragraph whose own text already ends with a line break (a
        // trailing <br>) gets the paragraph's extra newline only: Blink emits
        // the paragraph break once after an existing newline.
        let suffix = if suffix == "\n\n" && flat.text.ends_with('\n') { "\n" } else { suffix };
        let end_trim = trim.1 || (suffix.starts_with('\n') && !flat.box_last);
        let owned_flat;
        let owned_styles;
        let (flat, styles): (&FlatInline, &[StyleRun]) = if start_trim || end_trim {
            (owned_flat, owned_styles) = trim_run(flat, styles, start_trim, end_trim);
            (&owned_flat, &owned_styles)
        } else {
            (flat, styles)
        };
        let first_id = self.next_box_id;
        self.next_box_id += flat.math.len() as u64;
        let (text, math) = flat.layout_math(
            size,
            [brush.color[0], brush.color[1], brush.color[2]],
            self.scale,
            first_id,
        );
        if text.trim().is_empty() {
            // Nothing paints, but whitespace still copies: a collapsible
            // space between inline content (Chromium copies "a b" between
            // two images; at a line start it was already trimmed above), and
            // the line breaks a <br>-only run leaves in the index.
            if flat.text.contains('\n') {
                self.index_push(&flat.text);
                if flat.text.ends_with('\n') {
                    // Blink's end guard stops before the last break of a run:
                    // k trailing brs copy k-1 newlines, and the paragraph's
                    // own exit is pending after them.
                    self.tail_end = self.out.text.len() - 1;
                } else {
                    self.tail_end = self.out.text.len();
                    self.index_push(suffix);
                }
            } else if flat.text == " " {
                self.index_push(" ");
            }
            if flat.box_last {
                // An empty run that ends on a replaced box still leaves
                // Blink's text state on the element.
                self.box_seen = true;
                self.replaced_tail = true;
            }
            self.run_first_line = 0.0;
            self.run_lines = 0;
            return 0.0;
        }
        let styles = map_styles(styles, &math);
        // CSS gives a trailing <br> no line box of its own, while parley gives
        // a trailing newline an empty line: lay out all but the last one. The
        // copy index keeps the full source (Blink copies n-1 of n breaks).
        let layout_text = text.strip_suffix('\n').unwrap_or(&text);
        let layout = self.engine.text_layout_boxes(
            layout_text,
            width,
            offset,
            size,
            family,
            brush,
            &styles,
            line_height,
            Alignment::Start,
            parley::BaseDirection::Ltr,
            &math,
        );
        // The line box is never shorter than the block's strut.
        let height = strut_height(&layout, size * line_height);
        let strut = size * line_height;
        self.run_first_line = layout
            .lines()
            .next()
            .map_or(0.0, |l| l.metrics().line_height.max(strut));
        self.run_lines = layout.lines().count();
        let last = layout.lines().last();
        if let Some(l) = last {
            let m = l.metrics();
            self.line_ascent = (m.baseline - m.block_min_coord).max(0.0);
            self.line_descent = (m.block_max_coord - m.baseline).max(0.0);
        }
        let advance = last.map_or(0.0, |l| l.metrics().advance);
        let lead = if offset > 0.0 { offset } else { (x - self.indent).max(0.0) };
        // A wrapped run's last line starts at the column edge, without the
        // first-line indent.
        self.line_used = if layout.lines().count() > 1 { advance } else { lead + advance };
        self.line_top = self.y + height - last.map_or(0.0, |l| l.metrics().line_height);
        // A leading <br> paints its empty line but copies nothing: Blink's
        // text state has not emitted a character yet, so the break is not in
        // the index (measured: `<br>text` copies `text`). Only the copy
        // source shifts; the layout keeps the line.
        let mut math = math;
        let mut verbatim = flat.verbatim.clone();
        let source = if !self.has_emitted() && flat.text.starts_with('\n') {
            for m in &mut math {
                m.index = m.index.start.saturating_sub(1)..m.index.end.saturating_sub(1);
            }
            verbatim = remap_ranges(&verbatim, 1, flat.text.len() - 1);
            &flat.text[1..]
        } else {
            &flat.text[..]
        };
        self.text_item_math(x, self.y, layout, source, suffix, &verbatim, math);
        if flat.box_last {
            // The run ends on a replaced box: Blink's text state sits on the
            // element, not on the separator, so a following block boundary
            // still emits its newline.
            self.replaced_tail = true;
        }
        height
    }

    /// Push a text run and register its source text in the layout index,
    /// followed by `suffix` (the copy separator).
    fn text_item_with(&mut self, x: f32, y: f32, layout: Layout<Brush>, source: &str, suffix: &str) {
        self.text_item_math(x, y, layout, source, suffix, &[], Vec::new());
    }

    /// Append to the copy index and track its whitespace state: after a line
    /// break a collapsible space disappears, so the state says whether the
    /// index is at a line start.
    fn index_push(&mut self, text: &str) {
        self.out.text.push_str(text);
        if !text.is_empty() {
            self.at_line_start = text.ends_with('\n');
            self.replaced_tail = false;
        }
    }

    /// Whether the copy index has emitted anything: text or a replaced box.
    /// Blink's text state counts an image even when its alt text is empty.
    fn has_emitted(&self) -> bool {
        !self.out.text.is_empty() || self.box_seen
    }

    /// [`Self::text_item_with`] for a run whose layout text is not its index
    /// text: inline math draws a U+FFFC object where the index has the TeX
    /// source, and `math` carries the mapping between the two. `verbatim`
    /// are the source ranges copied as-is (image alt text).
    #[allow(clippy::too_many_arguments)]
    fn text_item_math(
        &mut self,
        x: f32,
        y: f32,
        layout: Layout<Brush>,
        source: &str,
        suffix: &str,
        verbatim: &[std::ops::Range<usize>],
        math: Vec<InlineMathBox>,
    ) {
        let start = self.out.text.len();
        self.index_push(source);
        // Alt text is not a text node to Chromium: only real text lifts the
        // ExitNode gate (see `text_seen`).
        if !source.is_empty()
            && !verbatim.iter().any(|r| r.start == 0 && r.end == source.len())
        {
            self.text_seen = true;
        }
        // The index state remembers a verbatim tail: its spaces must not be
        // trimmed by a following block boundary.
        if verbatim.iter().any(|r| r.end == source.len()) {
            self.verbatim_end = self.out.text.len();
        }
        self.index_push(suffix);
        let extent = layout_inline_extent(&layout);
        self.push(Placed::Text(PlacedText {
            x,
            y,
            layout,
            range: start..start + source.len(),
            extent,
            pad_top: 0.0,
            pad_bottom: 0.0,
            suffix_len: suffix.len(),
            paint_text: None,
            math,
        }));
    }

    /// A plain block run: the next block starts on a new line.
    fn text_item(&mut self, x: f32, y: f32, layout: Layout<Brush>, source: &str) {
        self.text_item_with(x, y, layout, source, "\n");
    }

    /// A text run whose block margins belong to its box (a failed formula's
    /// `.katex-display` margins live inside the overflow span, so the block
    /// extent includes them even though they paint nothing).
    fn text_item_margined(
        &mut self,
        x: f32,
        y: f32,
        layout: Layout<Brush>,
        source: &str,
        suffix: &str,
        pad: f32,
    ) {
        self.text_item_with(x, y, layout, source, suffix);
        if let Some(Placed::Text(t)) = self.out.items.last_mut() {
            t.pad_top = pad;
            t.pad_bottom = pad;
        }
    }

    /// A paragraph run: Chromium copies a paragraph break as a blank line.
    fn text_item_para(&mut self, x: f32, y: f32, layout: Layout<Brush>, source: &str) {
        self.text_item_with(x, y, layout, source, "\n\n");
    }

    /// Paint a text run that is not part of the copy index (list markers):
    /// hit-testable, but never selected or copied -- exactly like a browser
    /// bullet. `text` is what the layout painted, for consumers that need the
    /// characters (the PDF's ToUnicode map).
    fn text_marker(&mut self, x: f32, y: f32, layout: Layout<Brush>, text: &str) {
        let at = self.out.text.len();
        let extent = layout_inline_extent(&layout);
        self.push(Placed::Text(PlacedText {
            x,
            y,
            layout,
            range: at..at,
            extent,
            pad_top: 0.0,
            pad_bottom: 0.0,
            suffix_len: 0,
            paint_text: Some(text.to_string()),
            math: Vec::new(),
        }));
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: [u8; 4], radius: f32) {
        self.push(Placed::Rect(PlacedRect { x, y, w, h, color, radius }));
    }

    fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, color: [u8; 4]) {
        self.push(Placed::Line(PlacedLine { x1, y1, x2, y2, width, color }));
    }

    /// Every block's CSS margin, read from frontend/index.html: `(top,
    /// bottom)` in physical pixels. The em base is the block's own computed
    /// font size, exactly as CSS resolves it; collapsing between siblings is
    /// `Cursor::pending`'s job.
    fn css_margins(&self, block: &Block) -> (f32, f32) {
        let s = self.scale;
        let body = quote_font(self.quote) * s;
        match block {
            // h1..h6{ margin:1.6em 0 .7em } at the heading's compounded size.
            Block::Heading(h) => {
                let size = heading_size(h.level) * 1.05f32.powi(self.quote as i32) * s;
                (1.6 * size, 0.7 * size)
            }
            // p{ margin:0 0 1.05em }; blockquote p{ margin:0 0 .6em }.
            Block::Paragraph(_) => (
                0.0,
                if self.quote > 0 { 0.6 * self.quote_size() * s } else { 1.05 * body },
            ),
            // Tight-list content is written without a <p>: no margin.
            Block::Inline(_) => (0.0, 0.0),
            // pre{ margin:0 0 1.4em } -- but a mermaid fence is replaced by a
            // plain <div class="mermaid">, which has no margin at all. The em
            // is the pre's own, at `font-size:84%`.
            Block::CodeBlock(code) => {
                if is_mermaid(code) {
                    (0.0, 0.0)
                } else {
                    (0.0, 1.4 * quote_font(self.quote) * 0.84 * s)
                }
            }
            // blockquote{ margin:0 0 1.4em } at its own compounded font size
            // (the element's em, one level deeper than the content seen now).
            Block::BlockQuote { .. } => (0.0, 1.4 * quote_font(self.quote + 1) * s),
            // ul,ol{ margin:0 0 1.05em }
            Block::List { .. } => (0.0, 1.05 * body),
            // li+li{ margin-top:.3em } is applied between items by the List arm.
            Block::ListItem(_) => (0.0, 0.0),
            // .tw{ margin:0 auto 1.4em }
            Block::Table(_) => (0.0, 1.4 * body),
            // No rule: a footnote definition is a plain div.
            Block::FootnoteDefinition { .. } => (0.0, 0.0),
            Block::HtmlBlock(_) | Block::MetadataBlock { .. } => (0.0, 0.0),
            // hr{ margin:2.6em auto }
            Block::Rule => (2.6 * body, 2.6 * body),
            // .math-display is a block span with no margin.
            Block::DisplayMath(_) => (0.0, 0.0),
        }
    }

    /// Lay one block out at the cursor, returning the y where its border box
    /// started (after margin resolution). The margin below the block stays in
    /// `pending` until the next block collapses it.
    fn block(&mut self, block: &Block, depth: usize) -> f32 {
        // The last block to start is the last leaf in reading order: if it
        // contributes no text at all, Blink has no pending exit to suppress
        // and the final trim must keep every earlier separator.
        self.last_leaf_start = self.out.text.len();
        let theme = *self.theme;
        let s = self.scale;
        // Absolute CSS lengths (px padding, borders, radii): physical on
        // paper, so they don't shrink with the print font scale.
        let abs = self.abs;
        let left = self.indent;
        let width = (self.width - left).max(80.0 * s);
        let (mut mt, mb) = self.css_margins(block);
        if depth == 0 && self.first {
            // `.markdown-body>*:first-child{ margin-top:0 }`
            mt = 0.0;
            self.first = false;
        }
        // Adjacent margins collapse: the gap is the larger one, not the sum.
        self.y += self.pending.max(mt);
        self.pending = 0.0;
        let start = self.y;
        if depth >= MAX_NEST {
            let text = crate::doc::text_of_blocks(std::slice::from_ref(block));
            let h = self.text(&text, left, width, quote_font(self.quote), SERIF, color(theme.fg), &[], LINE);
            self.y += h;
            self.pending = 10.0 * s;
            return start;
        }
        // A mermaid fence is a diagram, not code: draw it when Merman can,
        // and otherwise fall through to the highlighted code block.
        if let Block::CodeBlock(code) = block {
            if is_mermaid(code) && self.diagram(code) {
                self.pending = self.pending.max(mb);
                return start;
            }
        }
        match block {
            Block::Heading(heading) => {
                self.heading(heading, left, width, depth);
            }
            // A <p> is a paragraph (blank line); tight-list content is not.
            Block::Paragraph(inlines) => self.paragraph(inlines, true),
            Block::Inline(inlines) => self.paragraph(inlines, false),
            Block::CodeBlock(code) => {
                let pad = 18.0 * abs;
                let pad_x = 20.0 * abs;
                let text = code.chunks.concat();
                // An empty pre has an empty text node, but its block exit
                // newline is still emitted when content follows (the
                // clipboard starts with it); at the document end the trim
                // removes it again.
                if text.is_empty() {
                    self.index_push("\n");
                }
                let mut layouts = Vec::new();
                let mut total = 0.0f32;
                // `split_inclusive` keeps each line's own newline in the copy
                // source: the pre's text node contains them verbatim, so they
                // are run content, not block separators (the last one is the
                // pending exit Blink drops at the document end).
                for line in text.split_inclusive('\n') {
                    let bare = line.trim_end_matches('\n');
                    let layout = self.text_layout(
                        bare,
                        width - (pad_x + abs) * 2.0,
                        quote_font(self.quote) * 0.84,
                        MONO,
                        color(theme.fg),
                        &[],
                        1.55,
                    );
                    total += layout.height();
                    layouts.push((line.to_string(), layout));
                }
                // `pre{ border:1px solid var(--border); padding:18px 20px }`
                let h = total.max(18.2 * s) + pad * 2.0 + 2.0 * abs;
                self.rect(left, self.y, width, h, [theme.border[0], theme.border[1], theme.border[2], 255], 10.0 * abs);
                self.rect(left + abs, self.y + abs, width - 2.0 * abs, h - 2.0 * abs, [theme.pre_bg[0], theme.pre_bg[1], theme.pre_bg[2], 255], 9.0 * abs);
                let mut inner_y = self.y + pad + abs;
                for (line, layout) in layouts {
                    let lh = layout.height();
                    // The line's own newline is its copy separator; only a
                    // final line without one needs the block's.
                    let suffix = if line.ends_with('\n') { "" } else { "\n" };
                    self.text_item_with(left + abs + pad_x, inner_y, layout, &line, suffix);
                    inner_y += lh;
                }
                self.y += h;
            }
            // Alert kinds (Note/Tip/...) carry markdown-alert-* classes, but
            // the app stylesheet has no rule for them, so they render exactly
            // like a plain quote today. `blockquote_kind_is_not_styled_yet`
            // pins that; styling them means styling both renderers.
            Block::BlockQuote { children, .. } => {
                // `blockquote{ margin:0 0 1.4em; padding:.2em 0 .2em 1.1em;
                // font-size:1.05em; border-left:2px }` - every em resolves
                // against the quote's own font, one level deeper than now.
                let quote = quote_font(self.quote + 1);
                let bar = 2.0 * abs;
                let pad_top = 0.2 * quote * s;
                let pad_bottom = 0.2 * quote * s;
                let pad_left = 1.1 * quote * s;
                self.y += pad_top;
                self.indent += bar + pad_left;
                self.quote += 1;
                for child in children {
                    self.block(child, depth + 1);
                }
                self.quote -= 1;
                self.indent -= bar + pad_left;
                // Padding stops the last child's margin collapsing out.
                self.y += self.pending;
                self.pending = 0.0;
                self.y += pad_bottom;
                let h = (self.y - start).max(1.0);
                self.rect(left, start, bar, h, [theme.quote_bar[0], theme.quote_bar[1], theme.quote_bar[2], 255], 0.0);
            }
            Block::List { items, start } => {
                let mut number = start.unwrap_or(1);
                for (i, item) in items.iter().enumerate() {
                    let Block::ListItem(children) = item else { continue };
                    if i > 0 {
                        // `li+li{ margin-top:.3em }`, collapsed with whatever
                        // margin the previous item ended with.
                        self.y += self.pending.max(0.3 * quote_font(self.quote) * s);
                        self.pending = 0.0;
                    }
                    let marker = match start {
                        Some(_) => format!("{number}. "),
                        None => "• ".to_string(),
                    };
                    number += 1;
                    // The marker is laid out first and its real advance is
                    // the marker box: a guess like 9px per character is
                    // wrong for every font ("• " is ~10px, not 18px).
                    let marker_layout = self.text_layout(
                        &marker,
                        f32::MAX,
                        quote_font(self.quote),
                        SERIF,
                        color(self.theme.quote),
                        &[],
                        LINE,
                    );
                    let marker_w = marker_layout.width();
                    // `ul,ol{ padding-left:1.7em }` with the marker outside:
                    // right-aligned against the content edge.
                    let text_x = left + 1.7 * quote_font(self.quote) * s;
                    // A browser bullet is not selectable and never copied.
                    self.text_marker(text_x - marker_w, self.y, marker_layout, &marker);
                    self.indent = text_x;
                    // The item's own content starts here: an empty final item
                    // leaves the pending index exactly at this point, and the
                    // final trim must then keep every earlier separator.
                    self.last_leaf_start = self.out.text.len();
                    let before = self.out.items.len();
                    for child in children {
                        self.block(child, depth + 1);
                    }
                    self.indent = left;
                    // An item that painted nothing (empty, an empty
                    // paragraph, a zero-height block) still occupies one
                    // marker line. Counting items detects that; comparing the
                    // cursor y does not, because a child can advance y without
                    // painting anything.
                    if self.out.items.len() == before {
                        self.y += quote_font(self.quote) * LINE * s;
                    }
                }
            }
            Block::ListItem(children) => {
                for child in children {
                    self.block(child, depth + 1);
                }
            }
            Block::Table(table) => {
                self.table(table, left, width);
            }
            Block::FootnoteDefinition { name, children } => {
                let number = footnote_number(&self.footnotes, name);
                // The label is a `<sup>` in a body-context line box: the
                // line is the body's line height, only the glyphs are raised
                // and smaller, exactly like the HTML renderer's
                // `<sup class="footnote-definition-label">`.
                let label = number.to_string();
                let styles = [StyleRun::new(0..label.len(), InlineStyle::Superscript)];
                let h = self.text(&label, left, width, quote_font(self.quote), SANS, color(theme.quote), &styles, LINE);
                self.y += h;
                self.indent += 18.0 * s;
                for child in children {
                    self.block(child, depth + 1);
                }
                self.indent -= 18.0 * s;
            }
            Block::HtmlBlock(html) => {
                // The block wrapper is `display:contents`: the fragment is
                // inline content and the block never exits with a newline of
                // its own, so the separator a following block emits on entry
                // is attributed to this block instead.
                let copy = crate::sanitize::html_block_copy(html);
                let exit = if copy.laid_out && !copy.text.ends_with('\n') {
                    if self.next_html_inline {
                        // The next wrapper is display:contents too: the source
                        // whitespace between them is one collapsed space.
                        " "
                    } else {
                        "\n"
                    }
                } else {
                    ""
                };
                let size = quote_font(self.quote);
                let lines: Vec<&str> = copy.text.split('\n').collect();
                // Blink's text state emits nothing before its first character:
                // a fragment that starts with a line break copies from the
                // first visible content (measured: `<br>\ntext` copies
                // `text`). The line still paints.
                let mut leading_break = !self.has_emitted() && copy.text.starts_with('\n');
                for (i, line) in lines.iter().enumerate() {
                    let last = i + 1 == lines.len();
                    let suffix = if last { exit } else { "\n" };
                    if line.is_empty() {
                        if leading_break {
                            leading_break = false;
                        } else {
                            self.index_push(suffix);
                        }
                        if !last {
                            // An empty line between two breaks is a line box.
                            self.y += size * LINE;
                        }
                        continue;
                    }
                    leading_break = false;
                    let layout =
                        self.text_layout(line, width, size, SERIF, color(theme.fg), &[], LINE);
                    let h = strut_height(&layout, size * LINE);
                    self.text_item_with(left, self.y, layout, line, suffix);
                    self.y += h;
                }
                // Only a top-level fragment reaches the page-chrome exits
                // after it: a replaced tail nested in a list, quote, cell or
                // footnote definition ends before its container's exit
                // (measured). A details summary is a list-item line of its
                // own and keeps its exit at any depth.
                if copy.tail.keeps_exit()
                    && (depth == 0 || copy.tail == crate::sanitize::TailExit::Summary)
                {
                    self.tail_end = self.out.text.len();
                }
            }
            Block::MetadataBlock { .. } => {}
            Block::Rule => {
                // `hr{ height:1px; margin:2.6em auto }` - the margins are in
                // the table; the rule itself is a 1px-tall box.
                self.line(
                    left,
                    self.y,
                    left + width,
                    self.y,
                    abs.max(1.0),
                    [theme.border[0], theme.border[1], theme.border[2], 255],
                );
                self.y += abs;
            }
            Block::DisplayMath(text) => {
                // `.katex-display{ margin:1em 0; text-align:center }` sits
                // inside the `overflow-x:auto` math span: its margins are
                // part of the block and never collapse out of it.
                let margin = quote_font(self.quote) * s;
                self.display_math(
                    text,
                    "\n",
                    margin,
                    1.21 * quote_font(self.quote),
                    if self.quote > 0 { 1.6 } else { LINE },
                    false,
                    self.quote > 0,
                );
            }
        }
        // Collapse this block's bottom margin with anything its children left.
        self.pending = self.pending.max(mb);
        start
    }

    /// A paragraph or tight-list content: text runs with any image or task
    /// checkbox placed in the flow. The copy separator is attached to the
    /// paragraph's LAST run only, so a paragraph split around an image still
    /// copies as one line plus one break.
    fn paragraph(&mut self, inlines: &[Inline], para: bool) {
        let s = self.scale;
        // A paragraph that is nothing but display math is the display block
        // KaTeX renders as a centred line: one media block, with KaTeX's
        // `margin:1em 0` kept inside it (the span is an overflow BFC, so the
        // margins never collapse out).
        if let Some(text) = sole_display_math(inlines) {
            let margin = quote_font(self.quote) * s;
            self.display_math(
                text,
                if para { "\n\n" } else { "\n" },
                margin,
                1.21 * quote_font(self.quote),
                if self.quote > 0 { 1.6 } else { LINE },
                false,
                self.quote > 0,
            );
            return;
        }
        // The browser closes the paragraph at a block-level raw element and
        // drops the content of a closed <details>: what reaches the layout is
        // a flat sequence of text spans and block markers.
        let hoisted = hoist_inline_blocks(inlines);
        let inlines = &hoisted[..];
        let mut block_seen = false;
        let mut details: Vec<bool> = Vec::new();
        let mut start = 0usize;
        for i in 0..=inlines.len() {
            let mark = inlines.get(i).and_then(inline_mark);
            if i < inlines.len() && mark.is_none() {
                continue;
            }
            if start < i {
                let last = i == inlines.len();
                self.paragraph_span(&inlines[start..i], para && last && !block_seen, !last);
            }
            let Some(mark) = mark else { break };
            match mark {
                Mark::Rule => {
                    self.inline_block_boundary(&mut block_seen, para);
                    self.inline_rule(quote_font(self.quote) * self.scale);
                }
                Mark::DetailsStart { open } => {
                    self.inline_block_boundary(&mut block_seen, para);
                    self.details_summary(
                        quote_font(self.quote),
                        if self.quote > 0 { 1.6 } else { LINE },
                        color(self.theme.fg),
                    );
                    details.push(open);
                }
                Mark::DetailsEnd => {
                    if details.pop().unwrap_or(false) {
                        self.details_exit();
                    }
                }
            }
            start = i + 1;
        }
    }

    /// One text span of a paragraph, between block boundaries. `para` is
    /// whether its final separator is the paragraph's own (a blank line);
    /// `before_block` is whether a block boundary follows and emits the
    /// separator itself.
    fn paragraph_span(&mut self, inlines: &[Inline], para: bool, before_block: bool) {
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
                // A raw <img> is a replaced box exactly like a markdown image.
                Inline::InlineHtml(html) if crate::sanitize::inline_image(html).is_some() => {
                    segments.push((i, Kind::Image));
                    segments.push((i + 1, Kind::Text));
                }
                Inline::TaskListMarker(_) => {
                    segments.push((i, Kind::Checkbox));
                }
                Inline::DisplayMath(_) => {
                    segments.push((i, Kind::Math));
                    segments.push((i + 1, Kind::Text));
                }
                _ => {}
            }
        }
        segments.retain(|(i, _)| *i < inlines.len());
        // The raw-image flow: a replaced box sits ON the text line (Chromium
        // keeps the text after it on the same line when it fits), so the run
        // after it starts at the box's right edge instead of a new line.
        let mut on_line = false;
        for (k, (start, kind)) in segments.iter().enumerate() {
            let end = segments.get(k + 1).map_or(inlines.len(), |(i, _)| *i);
            let last = k + 1 == segments.len();
            // A display formula is a block boundary: the space hugging it
            // collapses away (see `FlatInline::trimmed`).
            let trim = (
                k > 0 && matches!(segments[k - 1].1, Kind::Math),
                segments.get(k + 1).is_some_and(|(_, kind)| matches!(kind, Kind::Math)),
            );
            // Inline content after this segment keeps the line going.
            let continues = segments
                .get(k + 1)
                .is_some_and(|(_, kind)| matches!(kind, Kind::Image | Kind::Checkbox));
            match kind {
                Kind::Image => {
                    let suffix = if last {
                        if before_block {
                            ""
                        } else if para && self.text_seen {
                            "\n\n"
                        } else {
                            "\n"
                        }
                    } else {
                        ""
                    };
                    match &inlines[*start] {
                        Inline::Image(image) => {
                            self.image(image, Default::default(), None, suffix);
                            on_line = false;
                            self.line_used = 0.0;
                        }
                        // The sanitized tag's attributes were already
                        // filtered: the same alt-text copy and bitmap paint
                        // as a markdown image, but the box stays on the text
                        // line and the text after it continues from its right
                        // edge.
                        Inline::InlineHtml(html) => {
                            if let Some(img) = crate::sanitize::inline_image(html) {
                                let image = ImageInline {
                                    dest: img.src,
                                    title: img.title,
                                    alt: if img.alt.is_empty() {
                                        Vec::new()
                                    } else {
                                        vec![Inline::Text(img.alt)]
                                    },
                                };
                                // The box sits on the current text line: its
                                // top is the last line's, not the next one's.
                                let x = self.indent + if on_line { self.line_used } else { 0.0 };
                                if on_line {
                                    self.y = self.line_top;
                                } else {
                                    // The box starts a line at the cursor.
                                    self.line_top = self.y;
                                    self.line_ascent = 0.0;
                                    self.line_descent = 0.0;
                                }
                                self.image(&image, img.size, Some(x), suffix);
                                // The line is as tall as the tallest ascent
                                // (strut or image) plus the strut descent,
                                // whether the box continued a line or began
                                // one.
                                self.y = self.line_top + self.line_ascent + self.line_descent;
                                on_line = true;
                            }
                        }
                        _ => {}
                    }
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
                    self.text_run(&inlines[*start..end], para && last, continues, trim, before_block && last);
                    self.indent = saved;
                }
                Kind::Math => {
                    let Inline::DisplayMath(text) = &inlines[*start] else { continue };
                    let margin = quote_font(self.quote) * s;
                    let suffix = if last { if para { "\n\n" } else { "\n" } } else { "\n" };
                    self.display_math(
                        text,
                        suffix,
                        margin,
                        1.21 * quote_font(self.quote),
                        if self.quote > 0 { 1.6 } else { LINE },
                        false,
                        self.quote > 0,
                    );
                    on_line = false;
                    self.line_used = 0.0;
                }
                Kind::Text => {
                    if start < &end {
                        if on_line {
                            // Continue after an inline box on the same line:
                            // the run's first line shares the box's line, so
                            // only its later lines add height below it, and
                            // the whole run moves down by the box overhang.
                            let saved_y = self.y;
                            let top = self.line_top;
                            let ascent_so_far = self.line_ascent;
                            let descent_so_far = self.line_descent;
                            self.y = top;
                            self.run_x = Some(self.indent + self.line_used);
                            let first_item = self.out.items.len();
                            let first = self.text_run(
                                &inlines[*start..end],
                                para && last,
                                continues,
                                trim,
                                before_block && last,
                            );
                            if first > 0.0 {
                                if self.run_lines <= 1 {
                                    // One line: it is the line the box sits
                                    // on, so the line keeps the taller of the
                                    // two ascents.
                                    self.line_ascent = self.line_ascent.max(ascent_so_far);
                                    self.line_descent = self.line_descent.max(descent_so_far);
                                }
                                let delta = (saved_y - top - first).max(0.0);
                                self.shift_items(first_item, delta);
                                self.y += delta;
                                if self.run_lines > 1 {
                                    // The last line is no longer the shared
                                    // one: its top moved with the run.
                                    self.line_top += delta;
                                }
                            } else {
                                self.y = saved_y.max(self.y);
                            }
                        } else {
                            self.text_run(&inlines[*start..end], para && last, continues, trim, before_block && last);
                        }
                        on_line = true;
                    }
                }
            }
        }
    }

    /// A checkbox input: a rounded box, filled with the accent and ticked
    /// when done. Advances the indent past the box, like the input's width.
    fn checkbox(&mut self, done: bool) {
        let abs = self.abs;
        let theme = *self.theme;
        let size = 13.0 * abs;
        let y = self.y + (quote_font(self.quote) * LINE * self.scale - size) / 2.0;
        let border = [theme.quote_bar[0], theme.quote_bar[1], theme.quote_bar[2], 255];
        self.rect(self.indent, y, size, size, border, 3.0 * abs);
        if done {
            let fill = [theme.accent[0], theme.accent[1], theme.accent[2], 255];
            self.rect(self.indent + abs, y + abs, size - 2.0 * abs, size - 2.0 * abs, fill, 2.0 * abs);
            // The tick: two strokes inside the box.
            let (x0, x1, x2) = (
                self.indent + 3.0 * abs,
                self.indent + 5.5 * abs,
                self.indent + 10.0 * abs,
            );
            let (y1, y2) = (y + size / 2.0, y + size - 4.0 * abs);
            self.line(x0, y1, x1, y2, 1.6 * abs, [255, 255, 255, 255]);
            self.line(x1, y2, x2, y + 4.0 * abs, 1.6 * abs, [255, 255, 255, 255]);
        }
        self.indent += size + 6.0 * abs;
        // The checkbox is content on the line: the space after it is not at
        // a line start.
        self.at_line_start = false;
        self.box_seen = true;
        self.replaced_tail = true;
    }

    /// The quote's own font size at the CURRENT depth: `blockquote{
    /// font-size:1.05em}` compounds per nesting level, so content inside a
    /// quote at depth `d` is set at `quote_font(d)`.
    fn quote_size(&self) -> f32 {
        quote_font(self.quote)
    }

    /// `para` is whether this run ends its paragraph; `continues` is whether
    /// inline content (an image or checkbox) follows on the same line, so the
    /// run's trailing space is not a line edge.
    fn text_run(
        &mut self,
        inlines: &[Inline],
        para: bool,
        continues: bool,
        trim: (bool, bool),
        before_block: bool,
    ) -> f32 {
        let flat = FlatInline::from_inlines(inlines, accent(*self.theme), &self.footnotes);
        let (size, line) = if self.quote > 0 {
            // `.markdown-body blockquote{ font-style:italic; font-size:1.05em;
            // line-height:1.6 }`
            (self.quote_size(), 1.6)
        } else {
            (BODY, LINE)
        };
        // A display formula is its own block even when it is nested inside
        // emphasis or a link: split it out of the flattened run.
        let pieces = flat.split_display_math();
        let count = pieces.len();
        // Height of the run's first text line: callers that continue a line
        // after an inline box need it to know how much of the line is shared.
        let mut first_line = 0.0f32;
        for (k, piece) in pieces.iter().enumerate() {
            let last = k + 1 == count;
            // The run's last separator: a line break unless inline content
            // follows (an image continues the same line in the copy), and a
            // display formula is always a block.
            let suffix = if !last {
                "\n"
            } else if before_block {
                // A block boundary follows: it emits the separator itself.
                ""
            } else if continues {
                ""
            } else if para {
                "\n\n"
            } else {
                "\n"
            };
            match piece {
                FlatPiece::Math(m) => {
                    let tex = &flat.text[m.range.clone()];
                    let margin = quote_font(self.quote) * self.scale;
                    self.display_math(
                        tex,
                        suffix,
                        margin,
                        1.21 * quote_font(self.quote),
                        if self.quote > 0 { 1.6 } else { LINE },
                        m.strong,
                        self.quote > 0 || m.emphasis,
                    );
                }
                FlatPiece::Text(piece) => {
                    let mut styles = piece.styles.clone();
                    if self.quote > 0 {
                        styles.insert(
                            0,
                            StyleRun::new(0..piece.text.len(), InlineStyle::Emphasis),
                        );
                    }
                    // The space hugging a display formula collapses away, and
                    // so does one at the run's own block edge; `text_flat`
                    // also drops one at a line start.
                    let trim = (
                        (k > 0 && matches!(pieces[k - 1], FlatPiece::Math(_)))
                            || (k == 0 && trim.0),
                        (k + 1 < count && matches!(pieces[k + 1], FlatPiece::Math(_)))
                            || (last && trim.1),
                    );
                    let h = self.text_flat(
                        piece,
                        self.indent,
                        self.width - self.indent,
                        size,
                        SERIF,
                        color(self.theme.fg),
                        &styles,
                        line,
                        suffix,
                        trim,
                    );
                    if first_line == 0.0 {
                        first_line = self.run_first_line;
                    }
                    self.y += h;
                }
            }
        }
        // The paragraph margin belongs to the block (see `css_margins`), not
        // to each run: a paragraph split around an image still gets one.
        first_line
    }

    /// The newline a block-level raw element emits at a paragraph boundary.
    /// The first one closes the paragraph: Blink emits the paragraph's exit
    /// newline (only after a real text node has been copied) plus the extra
    /// newline it appends after a `P` element. Later blocks just get their
    /// leading newline, which Blink suppresses right after another newline.
    fn inline_block_boundary(&mut self, seen: &mut bool, para: bool) {
        // A replaced element's run ends on the element, not on a newline:
        // Blink's last character is not '\n', so the boundary emits its
        // newline even right after an image's separator.
        let at_break = self.out.text.ends_with('\n') && !self.replaced_tail;
        if !*seen && para && self.text_seen {
            if !at_break {
                self.inline_pop_space();
                self.index_push("\n");
            }
            self.index_push("\n");
        } else if self.has_emitted() && !at_break {
            self.inline_pop_space();
            self.index_push("\n");
        }
        // The boundary's newlines are the last leaf in reading order: a
        // container that ends here keeps them (measured: `- x<hr>` copies
        // "x\n" while `x<hr>` in a top-level paragraph copies "x").
        self.last_leaf_start = self.out.text.len();
        *seen = true;
    }

    /// Drop one trailing collapsible space: a boundary newline collapses it.
    /// Verbatim copy text (an image's alt attribute) is not a text node and
    /// keeps its spaces, and neither does a space that precedes a replaced
    /// box: the box is content after it, not a line edge.
    fn inline_pop_space(&mut self) {
        if self.out.text.ends_with(' ')
            && self.verbatim_end < self.out.text.len()
            && !self.replaced_tail
        {
            self.out.text.pop();
        }
    }

    /// An `<hr>` in a paragraph: the app's `hr{ height:1px; margin:2.6em auto }`
    /// as a block between the split paragraphs. `em` is the font size the
    /// margins resolve against (the block's own, scaled). Its bottom margin is
    /// pending for the next block, exactly like a block-level rule.
    fn inline_rule(&mut self, em: f32) {
        self.y += self.pending.max(2.6 * em);
        self.pending = 0.0;
        let abs = self.abs;
        let theme = *self.theme;
        let left = self.indent;
        let width = (self.width - left).max(80.0 * self.scale);
        self.line(
            left,
            self.y,
            left + width,
            self.y,
            abs.max(1.0),
            [theme.border[0], theme.border[1], theme.border[2], 255],
        );
        self.y += abs;
        self.pending = 2.6 * em;
    }

    /// The user-agent summary of a `<details>` block: a list-item line with
    /// the generated "Details" label. Its exit newline reaches the details'
    /// exit node, so a document-final summary keeps it.
    fn details_summary(&mut self, size: f32, line: f32, brush: Brush) {
        let h = self.text_block(
            "Details",
            self.indent,
            (self.width - self.indent).max(80.0 * self.scale),
            size,
            SERIF,
            brush,
            &[],
            line,
            false,
        );
        self.y += h;
        self.tail_end = self.out.text.len();
    }

    /// Close a shown `<details>`: the block's exit newline. At the document
    /// end Blink's range stops before it, so it is not protected like the
    /// summary's.
    fn details_exit(&mut self) {
        if !self.out.text.is_empty() && !self.out.text.ends_with('\n') {
            self.inline_pop_space();
            self.index_push("\n");
        }
    }

    /// Place one image, scaled to the column. Undecodable or remote images
    /// fall back to their alt text rather than vanishing; a placed image
    /// still indexes its alt text (as Chromium copies `<img alt>`), with
    /// `alt_suffix` as the copy separator. `explicit_w` is a width attribute
    /// (CSS px) from raw HTML, which sizes the box exactly like the page.
    /// `x` is the inline position of a raw `<img>`: the box stays on that
    /// text line (wrapping to the next one when it does not fit) and the
    /// function returns its right edge; `None` is a markdown image, which
    /// owns its row and advances the cursor past it.
    fn image(
        &mut self,
        image: &ImageInline,
        size: crate::sanitize::InlineImageSize,
        x: Option<f32>,
        alt_suffix: &str,
    ) -> f32 {
        // Chromium copies an <img> as its alt attribute, verbatim.
        let alt = alt_text(&image.alt, |name| footnote_number(&self.footnotes, name));
        // The image is content on the line whether or not it loads and
        // whatever its alt text is: a following collapsible space is not at
        // a line start.
        self.at_line_start = false;
        let inline = x.is_some();
        let mut x = x.unwrap_or(self.indent);
        let Some(pixmap) = load_image(&image.dest, self.base) else {
            if alt.trim().is_empty() {
                // Nothing paints, but the alt and the separator still copy.
                if !alt.is_empty() {
                    self.index_push(&alt);
                    self.verbatim_end = self.out.text.len();
                }
                self.index_push(alt_suffix);
                self.box_seen = true;
                self.replaced_tail = true;
                return x;
            }
            let mut flat = FlatInline { text: alt.clone(), ..Default::default() };
            // A broken image still copies its alt attribute as-is.
            flat.mark_verbatim();
            // Chromium paints a broken <img> as its alt text in the
            // paragraph's own font and line box (measured: 16.5 px serif,
            // line-height 27.72, the body color at 1x).
            let (size, line) = if self.quote > 0 {
                (self.quote_size(), 1.6)
            } else {
                (BODY, LINE)
            };
            let h = self.text_flat(
                &flat,
                x,
                self.width - x,
                size,
                SERIF,
                color(self.theme.fg),
                &[],
                line,
                alt_suffix,
                (false, false),
            );
            self.y += h;
            self.box_seen = true;
            self.replaced_tail = true;
            return x;
        };
        let max_w = (self.width - self.indent).max(40.0);
        // Image pixels are CSS pixels - a physical unit - so they follow the
        // absolute-length factor: twice as many device pixels at 2x DPI on
        // screen, and unchanged in physical size under the print font scale.
        let abs = self.abs;
        let natural_w = pixmap.width() as f32 * abs;
        let natural_h = pixmap.height() as f32 * abs;
        // Attributes are CSS lengths: px is physical, a percentage is of the
        // containing block's width. A height fixes the box even when the
        // width is auto (the aspect ratio gives the other dimension), and
        // `max-width:100%` clamps only the width.
        let attr_w = size
            .width
            .map(|w| w * abs)
            .or_else(|| size.width_percent.map(|p| max_w * p / 100.0));
        let attr_h = size.height.map(|h| h * abs);
        let (w, h) = match (attr_w, attr_h) {
            (Some(w), Some(h)) => (w.min(max_w), h),
            (Some(w), None) => {
                let w = w.min(max_w);
                (w, natural_h * w / natural_w.max(1.0))
            }
            (None, Some(h)) => {
                ((natural_w * h / natural_h.max(1.0)).min(max_w), h)
            }
            (None, None) => {
                let w = natural_w.min(max_w);
                (w, natural_h * w / natural_w.max(1.0))
            }
        };
        let theme = *self.theme;
        let probe =
            self.engine
                .text_layout("x", 1000.0, quote_font(self.quote), SERIF, color(theme.fg), &[], LINE);
        // The strut of the line this box sits on: the browser's font metrics
        // plus half-leading, not parley's typo-based split (they differ by a
        // couple of pixels on Windows and the line box must match the page).
        let strut = probe
            .lines()
            .next()
            .and_then(|l| l.runs().next())
            .and_then(|run| {
                // `blockquote{ line-height:1.6 }`; body text uses LINE.
                let line = if self.quote > 0 { 1.6 } else { LINE };
                browser_strut(run.font(), run.font_size(), quote_font(self.quote) * line)
            })
            .unwrap_or((self.line_ascent, self.line_descent));
        // The space below the box in its line box is the strut's descent: a
        // line holding only an image is exactly image + descent (measured:
        // 46.89 px for an 80 px-wide test pattern, not the text descent).
        let descent = strut.1;
        let wrapped = inline && x + w > self.indent + max_w;
        if wrapped {
            // No room left on the line: the box wraps below everything
            // already on it, not one strut under the line's top.
            self.y = self.line_top + self.line_ascent + self.line_descent;
            x = self.indent;
            self.line_top = self.y;
            self.line_used = 0.0;
            self.line_ascent = 0.0;
            self.line_descent = 0.0;
        }
        if inline {
            // The box sits on the baseline; when it is taller than the
            // strut's ascent, the line grows downward from the same top.
            self.y = self.line_top + (strut.0 - h).max(0.0);
        }
        let pixmap = fit_image(pixmap, w, h);
        self.push(Placed::Image(PlacedImage {
            x,
            y: self.y,
            w,
            h,
            pad_top: 0.0,
            descent,
            data: ImageData::Pixels(pixmap),
        }));
        // The alt attribute is copied verbatim (see `push_verbatim`).
        self.at_line_start = false;
        if !alt.is_empty() {
            let start = self.out.text.len();
            self.index_push(&alt);
            // Chromium copies an alt attribute verbatim.
            self.verbatim_end = self.out.text.len();
            self.push(Placed::IndexOnly(PlacedIndex {
                range: start..start + alt.len(),
                x,
                y: self.y,
                w,
                h,
            }));
        }
        // The separator belongs to the flow: an empty alt copies nothing for
        // the image but still ends its line.
        self.index_push(alt_suffix);
        if !inline {
            self.y += h + descent;
        } else {
            self.line_used = (x - self.indent) + w;
            // The line box is the tallest ascent (strut or any image on the
            // line) plus the strut's descent.
            self.line_ascent = if wrapped {
                strut.0.max(h)
            } else {
                self.line_ascent.max(strut.0).max(h)
            };
            self.line_descent = strut.1;
        }
        self.box_seen = true;
        self.replaced_tail = true;
        x + w
    }

    fn heading(&mut self, heading: &Heading, left: f32, width: f32, _depth: usize) {
        // `h1..h6{ font-size: ... }` is em-relative: inside a quote it is
        // resolved against the quote's compounded font.
        let size = heading_size(heading.level) * 1.05f32.powi(self.quote as i32);
        let brush = if matches!(heading.level, pulldown_cmark::HeadingLevel::H6) {
            color(self.theme.quote)
        } else {
            color(self.theme.fg)
        };
        // A block-level raw element inside a heading splits it like it splits
        // a paragraph, with no P element to add its extra newline.
        let hoisted = hoist_inline_blocks(&heading.inlines);
        let inlines = &hoisted[..];
        let mut block_seen = false;
        let mut details: Vec<bool> = Vec::new();
        let mut start = 0usize;
        for i in 0..=inlines.len() {
            let mark = inlines.get(i).and_then(inline_mark);
            if i < inlines.len() && mark.is_none() {
                continue;
            }
            if start < i {
                let last = i == inlines.len();
                self.heading_span(&inlines[start..i], left, width, size, brush, !last);
            }
            let Some(mark) = mark else { break };
            match mark {
                Mark::Rule => {
                    self.inline_block_boundary(&mut block_seen, false);
                    self.inline_rule(size * self.scale);
                }
                Mark::DetailsStart { open } => {
                    self.inline_block_boundary(&mut block_seen, false);
                    self.details_summary(size, 1.22, brush);
                    details.push(open);
                }
                Mark::DetailsEnd => {
                    if details.pop().unwrap_or(false) {
                        self.details_exit();
                    }
                }
            }
            start = i + 1;
        }
        // h1/h2 carry a hairline rule in the app's stylesheet.
        let pad = match heading.level {
            pulldown_cmark::HeadingLevel::H1 => 0.35,
            pulldown_cmark::HeadingLevel::H2 => 0.3,
            _ => return,
        };
        self.y += pad * size * self.scale;
        let theme = *self.theme;
        self.line(
            left,
            self.y,
            left + width,
            self.y,
            self.abs.max(1.0),
            [theme.border[0], theme.border[1], theme.border[2], 255],
        );
        // The hairline is the heading's border-bottom: part of its box.
        self.y += self.abs;
    }

    /// One text span of a heading, between block boundaries.
    fn heading_span(
        &mut self,
        inlines: &[Inline],
        left: f32,
        width: f32,
        size: f32,
        brush: Brush,
        before_block: bool,
    ) {
        // `.math-display{display:block}` is a block inside a heading too, so
        // a display formula splits the heading into text runs around it,
        // exactly as in a paragraph - even when it is nested inside emphasis
        // or a link. `.katex-display{margin:1em 0}` resolves at the heading's
        // own font size; the formula itself is 1.21em of it.
        let s = self.scale;
        let flat =
            FlatInline::from_inlines(inlines, accent(*self.theme), &self.footnotes);
        let pieces = flat.split_display_math();
        let count = pieces.len();
        for (j, piece) in pieces.iter().enumerate() {
            match piece {
                FlatPiece::Math(m) => {
                    let tex = &flat.text[m.range.clone()];
                    let margin = size * s;
                    self.display_math(tex, "\n", margin, 1.21 * size, 1.22, true, m.emphasis);
                }
                FlatPiece::Text(piece) => {
                    let mut styles = piece.styles.clone();
                    styles.push(StyleRun::new(0..piece.text.len(), InlineStyle::Strong));
                    // The space hugging a display formula collapses away.
                    let trim = (
                        j > 0 && matches!(pieces[j - 1], FlatPiece::Math(_)),
                        j + 1 < count && matches!(pieces[j + 1], FlatPiece::Math(_)),
                    );
                    // `text-wrap:balance` on headings.
                    let width =
                        self.balanced_width(piece, width, size, SERIF, brush, &styles, 1.22);
                    let h = self.text_flat(
                        piece,
                        left,
                        width,
                        size,
                        SERIF,
                        brush,
                        &styles,
                        1.22,
                        // Every piece ends a line: the text before a display
                        // formula is a line of its own, exactly as in
                        // Chromium's copy; a block boundary emits its own.
                        if before_block && j + 1 == count { "" } else { "\n" },
                        trim,
                    );
                    self.y += h;
                }
            }
        }
        if flat.box_last {
            // An empty image run lays out no piece, but the replaced box still
            // leaves Blink's text state on the element: a following block
            // boundary emits its newline.
            self.box_seen = true;
            self.replaced_tail = true;
        }
    }

    /// A rendered media block (math or diagram): an image with its source in
    /// the copy index. The document text of a formula or diagram is its
    /// TeX/Mermaid source, so the index keeps it even though the paint is a
    /// picture. `margin` is leading kept inside the block box on both sides
    /// (KaTeX's `margin:1em 0` lives inside the overflow box of the math
    /// span, so it belongs to the block, not to the flow between blocks).
    /// Centred blocks follow `text-align:center`. Returns false when the
    /// media could not be rendered.
    /// A math block with KaTeX's line-box floor: `.base` is a line box that is
    /// never shorter than its `line-height` (1.2em of the formula's font
    /// size), even when the formula's glyphs are shorter. The extra height is
    /// split evenly above and below the glyphs, as a line box centers its
    /// leading.
    #[allow(clippy::too_many_arguments)]
    fn math_block(
        &mut self,
        media: &media::MediaSvg,
        source: &str,
        suffix: &str,
        center: bool,
        margin: f32,
        font_size: f32,
    ) -> bool {
        self.media_block_min(media, source, suffix, center, margin, 1.2 * font_size * self.scale)
    }

    /// A display formula block: KaTeX's `.katex-display` with its 1em
    /// margins. An empty formula has no line box at all, so its two margins
    /// collapse into one and nothing is painted - but it is still a block
    /// boundary in the copy index. A formula RaTeX
    /// cannot render leaves a placeholder box: its TeX source stays in the
    /// copy index (a browser still copies the source text), while the
    /// placeholder's label is paint-only.
    /// `line`, `strong` and `italic` are the surrounding text's context: a
    /// failed formula is ordinary text (KaTeX's error span inherits them).
    #[allow(clippy::too_many_arguments)]
    fn display_math(
        &mut self,
        tex: &str,
        suffix: &str,
        margin: f32,
        font_size: f32,
        line: f32,
        strong: bool,
        italic: bool,
    ) {
        // A display formula is a block: it starts on its own line in the copy
        // index even when the preceding content left no line break (an
        // image's alt text), and a collapsible space hugging it collapses
        // away. Verbatim alt text is not collapsible: Chromium copies its
        // spaces, so only an ordinary trailing space is popped.
        if tex.trim().is_empty() {
            // An empty formula has no line box, but it is still a block: the
            // line break before it is emitted when the text does not already
            // end a line, and inside a paragraph its exit contributes the
            // paragraph's extra newline (a <p> whose last character is a
            // newline emits one more; measured: `hello\n\n$$\n$$\n\nworld`
            // copies "hello\n\n\nworld"). A heading has no such extra break.
            let para_break = suffix == "\n\n";
            if !self.out.text.is_empty() && (!self.out.text.ends_with('\n') || para_break) {
                self.index_push("\n");
            }
            self.y += margin;
            self.at_line_start = true;
            return;
        }
        if self.out.text.ends_with(' ') && self.out.text.len() != self.verbatim_end {
            self.out.text.pop();
        }
        if !self.out.text.is_empty() && !self.out.text.ends_with('\n') {
            self.index_push("\n");
        }
        let rendered =
            media::math_media(tex, font_size, self.theme.fg, ratex_types::MathStyle::Display)
                .is_some_and(|m| {
                    self.math_block(&m, &math_copy_text(tex), suffix, true, margin, font_size)
                });
        if !rendered {
            let source = math_copy_text(tex);
            if media::math_error_is_undefined(tex) {
                // KaTeX does not throw for an unknown command: it renders
                // the source in red inside the normal `.katex` box - 1.21em
                // KaTeX_Main on a 1.2 line box, centred, between
                // `.katex-display`'s 1em margins (measured at h1: 39.93 px
                // text, 47.92 px line, 33 px margins). `.katex` is nowrap:
                // a long source stays on one line and overflows the column
                // (the app scrolls it). `font_size` is 1.21em of the
                // inherited size.
                let column = (self.width - self.indent).max(1.0);
                let layout = self.engine.text_layout_boxes(
                    &source,
                    1.0e6,
                    0.0,
                    font_size,
                    SERIF,
                    color([204, 0, 0]),
                    &[],
                    1.2,
                    Alignment::Start,
                    parley::BaseDirection::Ltr,
                    &[],
                );
                let w = layout.width();
                let x = self.indent + ((column - w) / 2.0).max(0.0);
                let h = layout.height();
                let y = self.y + margin;
                self.text_item_margined(x, y, layout, &source, suffix, margin);
                self.y = y + h + margin;
            } else {
                // A thrown parse error is the page's bare `.katex-error`
                // span at the INHERITED font and line box: no wrapper, no
                // 1.21em, no margins, wrapping normally (measured at 1x:
                // 16.5 px serif, line-height 27.72; at h1 33 px/40.26 with
                // the heading's 600 weight). `font_size` is 1.21em of the
                // inherited size.
                let flat = FlatInline { text: source, ..Default::default() };
                let mut styles = Vec::new();
                if strong {
                    styles.push(StyleRun::new(0..flat.text.len(), InlineStyle::Strong));
                }
                if italic {
                    styles.push(StyleRun::new(0..flat.text.len(), InlineStyle::Emphasis));
                }
                let h = self.text_flat(
                    &flat,
                    self.indent,
                    self.width - self.indent,
                    font_size / 1.21,
                    SERIF,
                    color([204, 0, 0]),
                    &styles,
                    line,
                    suffix,
                    (false, false),
                );
                self.y += h;
            }
        }
        // What follows a formula starts on a new line.
        self.at_line_start = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn media_block_min(
        &mut self,
        media: &media::MediaSvg,
        source: &str,
        suffix: &str,
        center: bool,
        margin: f32,
        min_h: f32,
    ) -> bool {
        let s = self.scale;
        let column = (self.width - self.indent).max(1.0);
        let (natural_w, natural_h) = media.size;
        // Physical size, like every other item: cap the logical width to the
        // column, keep the aspect ratio, then scale for the display DPI. A
        // formula wider than the column is scaled down: the WebView keeps it
        // at natural size and scrolls it inside `overflow-x:auto`, while the
        // native view has no horizontal scrolling (a delta recorded in
        // refactor.md).
        let logical = natural_w.max(1.0).min(column / s);
        let factor = logical / natural_w.max(1.0);
        let w = logical * s;
        let glyph_h = natural_h * factor * s;
        // The line box is never shorter than `min_h` (KaTeX's 1.2em
        // `line-height`); the glyphs keep their own size and are centred in
        // it. The block box is the line box plus its margins.
        let line_h = glyph_h.max(min_h);
        let extra = line_h - glyph_h;
        let x = if center {
            self.indent + ((column - w) / 2.0).max(0.0)
        } else {
            self.indent
        };
        let y = self.y + margin + extra / 2.0;
        self.push(Placed::Image(PlacedImage {
            x,
            y,
            w,
            h: glyph_h,
            pad_top: margin + extra / 2.0,
            descent: margin + extra / 2.0,
            data: ImageData::Svg(media.svg.clone()),
        }));
        if !source.is_empty() {
            let start = self.out.text.len();
            self.out.text.push_str(source);
            self.out.text.push_str(suffix);
            // Trailing newlines are separators, not owned text (the index
            // trims trailing separators; runs never include their suffix).
            let owned = source.trim_end_matches('\n').len();
            if owned > 0 {
                self.push(Placed::IndexOnly(PlacedIndex {
                    range: start..start + owned,
                    x,
                    y,
                    w,
                    h: glyph_h,
                }));
            }
        }
        self.y += margin + line_h + margin;
        true
    }

    /// A mermaid fence drawn as a diagram. The paint is Merman's SVG; the
    /// copy index is exactly the code block's (one run per line, each owning
    /// its newline), because Chromium copies the Mermaid source. Returns
    /// false when it cannot render, leaving the caller the code block.
    fn diagram(&mut self, code: &CodeBlock) -> bool {
        let source = code.chunks.concat();
        let Some(media) = media::diagram_media(&source) else {
            return false;
        };
        let s = self.scale;
        let column = (self.width - self.indent).max(1.0);
        let (natural_w, natural_h) = media.size;
        let logical = natural_w.max(1.0).min(column / s);
        let factor = logical / natural_w.max(1.0);
        let w = logical * s;
        let h = natural_h * factor * s;
        // The SVG is inline in its div: the line box keeps the strut's
        // descent below it, exactly like an <img> on a baseline.
        let probe = self.text_layout(
            "x",
            1000.0,
            quote_font(self.quote),
            SERIF,
            color(self.theme.fg),
            &[],
            LINE,
        );
        let descent = baseline_descent(&probe);
        let x = self.indent;
        self.push(Placed::Image(PlacedImage {
            x,
            y: self.y,
            w,
            h,
            pad_top: 0.0,
            descent,
            data: ImageData::Svg(media.svg),
        }));
        let mut indexed = String::new();
        for line in source.lines() {
            indexed.push_str(line);
            indexed.push('\n');
        }
        if !indexed.is_empty() {
            let start = self.out.text.len();
            self.out.text.push_str(&indexed);
            // The final newline is a separator, not owned text (the index
            // trims trailing separators; runs never include their suffix).
            let owned = indexed.trim_end_matches('\n').len();
            self.push(Placed::IndexOnly(PlacedIndex {
                range: start..start + owned,
                x,
                y: self.y,
                w,
                h,
            }));
        }
        self.y += h + descent;
        true
    }

    fn table(&mut self, table: &TableBlock, left: f32, width: f32) {
        let theme = *self.theme;
        let abs = self.abs;
        let columns = table
            .head
            .len()
            .max(table.rows.iter().map(|r| r.len()).max().unwrap_or(0))
            .max(1);
        let pad = 16.0 * abs;
        // `table{ font-size:.86em }`: the em is the inherited (compounded
        // quote) font.
        let body_size = quote_font(self.quote) * 0.86;
        // `thead th{ font-size:.8em }`
        let head_size = body_size * 0.8;
        // `td,th{ max-width:36ch }` with `*{box-sizing:border-box}`: ch is the
        // advance of "0" in the cell's font (derived, never a hardcoded
        // pixel width) and the cap covers the 16px side padding too, so the
        // text itself gets 36ch - 2*pad.
        let ch_body = self.text_layout("0", 1.0e6, body_size, SANS, color(theme.fg), &[], 1.0).width();
        let ch_head = self.text_layout("0", 1.0e6, head_size, SANS, color(theme.fg), &[], 1.0).width();
        let cap_body = (36.0 * ch_body - pad * 2.0).max(0.0);
        let cap_head = (36.0 * ch_head - pad * 2.0).max(0.0);
        // Cell text is measured at its max-content width (so a column keeps
        // its natural share) but never wider than the 36ch cap: measuring at
        // 1e6 would force one unwrapped line per cell and the shrink
        // fallback below would then distort every column instead of wrapping.
        let mut natural = vec![0.0f32; columns];
        // Max-content text width per column (no padding), so a cell is never
        // wrapped narrower than its own max-content: the column sum is
        // rounded in f32 and subtracting the padding back can leave a cell a
        // few ulps short of a width it exactly fits.
        let mut natural_text = vec![0.0f32; columns];
        for (i, cell) in table.head.iter().enumerate() {
            let w = self.table_cell_width(cell, head_size, cap_head, true);
            natural_text[i] = natural_text[i].max(w);
            natural[i] = natural[i].max(w + pad * 2.0);
        }
        for row in &table.rows {
            for (i, cell) in row.iter().enumerate() {
                let w = self.table_cell_width(cell, body_size, cap_body, false);
                natural_text[i] = natural_text[i].max(w);
                natural[i] = natural[i].max(w + pad * 2.0);
            }
        }
        let total: f32 = natural.iter().sum();
        let shrunk = total > width;
        let widths: Vec<f32> = if !shrunk {
            natural
        } else {
            natural
                .iter()
                .map(|w| (w * width / total).max(40.0 * abs))
                .collect()
        };
        // The width each cell wraps at: the column's text room, except that
        // an unshrunk column is never narrower than the max-content it was
        // measured from.
        let wrap: Vec<f32> = widths
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let avail = w - pad * 2.0;
                if shrunk {
                    avail
                } else {
                    avail.max(natural_text[i])
                }
            })
            .collect();
        let table_w: f32 = widths.iter().sum();
        // `.tw{ width:max-content; max-width:100%; margin:0 auto; border:1px;
        // border-radius:10px; background:var(--card) }`
        let x = left + ((width - table_w) / 2.0).max(0.0);
        let head_h = self.table_row_height(&table.head, &wrap, &table.alignments, true);
        let body_hs: Vec<f32> = table
            .rows
            .iter()
            .map(|r| self.table_row_height(r, &wrap, &table.alignments, false))
            .collect();
        // Every row carries a 1px bottom border except the table's last row.
        let row_count = body_hs.len() + 1;
        let borders = (row_count - 1) as f32 * abs;
        let inner: f32 = head_h + body_hs.iter().sum::<f32>() + borders;
        let border_color = [theme.border[0], theme.border[1], theme.border[2], 255];
        let card = [theme.card[0], theme.card[1], theme.card[2], 255];
        self.rect(x, self.y, table_w, inner + 2.0 * abs, border_color, 10.0 * abs);
        self.rect(x + abs, self.y + abs, table_w - 2.0 * abs, inner, card, 9.0 * abs);
        self.y += abs;
        self.table_row(&table.head, x, &widths, &wrap, &table.alignments, pad, true);
        self.line(
            x,
            self.y,
            x + table_w,
            self.y,
            abs.max(1.0),
            [theme.tbl_head_line[0], theme.tbl_head_line[1], theme.tbl_head_line[2], 255],
        );
        self.y += abs;
        for (i, row) in table.rows.iter().enumerate() {
            let h = body_hs[i];
            if i % 2 == 1 {
                self.rect(
                    x,
                    self.y,
                    table_w,
                    h,
                    [theme.tbl_alt[0], theme.tbl_alt[1], theme.tbl_alt[2], 255],
                    0.0,
                );
            }
            self.table_row(row, x, &widths, &wrap, &table.alignments, pad, false);
            if i + 1 < table.rows.len() {
                self.line(x, self.y, x + table_w, self.y, abs.max(1.0), border_color);
                self.y += abs;
            }
        }
        self.y += abs;
    }

    /// One table cell's layout: the display text (header cells uppercased),
    /// its styles, and the math boxes that turn each math span into an atomic
    /// inline. `width` is the available column width.
    #[allow(clippy::too_many_arguments)]
    fn cell_layout(
        &mut self,
        flat: &FlatInline,
        header: bool,
        width: f32,
        size: f32,
        brush: Brush,
        align: Alignment,
    ) -> (Layout<Brush>, String, Vec<InlineMathBox>) {
        let (display, styles) = cell_display(flat, header);
        let first_id = self.next_box_id;
        self.next_box_id += flat.math.len() as u64;
        let (text, math) = flat.layout_math_from(
            &display,
            size,
            [brush.color[0], brush.color[1], brush.color[2]],
            self.scale,
            first_id,
        );
        let styles = map_styles(&styles, &math);
        // The cell inherits the document line-height (1.6 inside a quote).
        let line = if self.quote > 0 { 1.6 } else { LINE };
        let layout = self.engine.text_layout_boxes(
            &text,
            width,
            0.0,
            size,
            SANS,
            brush,
            &styles,
            line,
            align,
            // The cell inherits `direction: ltr`, so an Arabic-only cell
            // is an RTL run in an LTR paragraph, exactly as in the WebView.
            parley::BaseDirection::Ltr,
            &math,
        );
        (layout, text, math)
    }

    /// Flatten one table cell for layout and copy, resolving block-level raw
    /// HTML the way the browser's cell content resolves it: a cell has no `P`
    /// element, so `<hr>` and a `<details>` boundary are single line breaks, a
    /// details summary is its generated label, and closed content is dropped.
    /// The flag is whether the cell opens with a details boundary: the row's
    /// tab separator is a text node before the cell, so Blink emits that
    /// boundary's newline even though the cell itself has copied nothing.
    fn cell_flat(&self, cell: &[Inline]) -> (FlatInline, bool) {
        let hoisted = hoist_inline_blocks(cell);
        let mut out = FlatInline::default();
        let mut emitted = false;
        let mut leading_details = false;
        let mut details: Vec<bool> = Vec::new();
        for item in hoisted.iter() {
            match inline_mark(item) {
                None => {
                    let part = FlatInline::from_inlines(
                        std::slice::from_ref(item),
                        accent(*self.theme),
                        &self.footnotes,
                    );
                    // A line start after a block boundary drops the leading
                    // collapsible space, exactly like the cell's first line.
                    let part = if out.text.ends_with('\n') {
                        part.trimmed(true, false)
                    } else {
                        part
                    };
                    if !part.text.is_empty() || part.box_last {
                        emitted = true;
                    }
                    out.append(part);
                }
                Some(Mark::Rule) => {
                    if emitted {
                        out.push("\n", None);
                    }
                    emitted = true;
                }
                Some(Mark::DetailsStart { open }) => {
                    if emitted {
                        out.push("\n", None);
                    } else {
                        leading_details = true;
                    }
                    out.push("Details\n", None);
                    emitted = true;
                    details.push(open);
                }
                Some(Mark::DetailsEnd) => {
                    if details.pop().unwrap_or(false) && !out.text.ends_with('\n') {
                        out.push("\n", None);
                    }
                }
            }
        }
        (out, leading_details)
    }

    /// One cell's max-content text width, capped like
    /// `td,th{ max-width:36ch }`.
    fn table_cell_width(&mut self, cell: &[Inline], size: f32, cap: f32, header: bool) -> f32 {
        let theme = *self.theme;
        let (flat, _) = self.cell_flat(cell);
        let content = self.cell_content(
            &flat,
            header,
            1.0e6,
            size,
            color(theme.fg),
            Alignment::Start,
        );
        content.width.min(cap)
    }

    /// Lay out one table cell as a vertical stack: text lines and display
    /// formula blocks. A tab separator acts as a line start for collapsing
    /// (Chromium drops a collapsible space after it), so the stack always
    /// starts at one.
    fn cell_content(
        &mut self,
        flat: &FlatInline,
        header: bool,
        avail: f32,
        size: f32,
        brush: Brush,
        align: Alignment,
    ) -> CellContent {
        let s = self.scale;
        let line = if self.quote > 0 { 1.6 } else { LINE };
        let rgb = [brush.color[0], brush.color[1], brush.color[2]];
        let margin = size * s;
        let min_h = 1.2 * 1.21 * size * s;
        let mut pieces = Vec::new();
        let mut width: f32 = 0.0;
        let mut height: f32 = 0.0;
        let mut at_line_start = true;
        let split = flat.split_display_math();
        for (k, piece) in split.iter().enumerate() {
            match piece {
                FlatPiece::Text(part) => {
                    let mut part: FlatInline = (*part).clone();
                    // A display span at the slice edge has no text: the
                    // splitter already handled it.
                    part.math.retain(|m| m.style != ratex_types::MathStyle::Display);
                    if part.text.trim().is_empty() {
                        continue;
                    }
                    // A text line drops the collapsible spaces at its edges:
                    // the space hugging a display formula is a line edge.
                    let next_math = matches!(split.get(k + 1), Some(FlatPiece::Math(_)));
                    let trimmed;
                    let part = if at_line_start || next_math {
                        trimmed = part.trimmed(at_line_start, next_math);
                        &trimmed
                    } else {
                        &part
                    };
                    at_line_start = false;
                    let (layout, display, math) =
                        self.cell_layout(part, header, avail, size, brush, align);
                    let h = strut_height(&layout, size * line);
                    width = width.max(layout.width());
                    height += h;
                    pieces.push(CellPiece::Text {
                        layout,
                        text: part.text.clone(),
                        display,
                        verbatim: part.verbatim.clone(),
                        math,
                        dy: 0.0,
                        block: false,
                        height: h,
                    });
                }
                FlatPiece::Math(span) => {
                    let tex = &flat.text[span.range.clone()];
                    // The formula is a block in the cell too: what follows
                    // starts a new line, and an empty one has no line box at
                    // all - its two margins collapse into one.
                    at_line_start = true;
                    if tex.trim().is_empty() {
                        height += margin;
                        pieces.push(CellPiece::Math {
                            media: None,
                            tex: String::new(),
                            height: margin,
                        });
                        continue;
                    }
                    match media::math_media(tex, 1.21 * size, rgb, span.style) {
                        Some(m) => {
                            let glyph = m.size.1 * s;
                            let h = margin + glyph.max(min_h) + margin;
                            width = width.max(m.size.0 * s);
                            height += h;
                            pieces.push(CellPiece::Math {
                                media: Some(m),
                                tex: tex.to_string(),
                                height: h,
                            });
                        }
                        // Unrenderable. An unknown control sequence is not
                        // thrown by KaTeX: it is red 1.21em KaTeX_Main text
                        // on a 1.2 line box between the display's 1em
                        // margins. Every other error is the page's bare
                        // `.katex-error` at the cell's own font and line
                        // box, wrapping normally.
                        None if media::math_error_is_undefined(tex) => {
                            // `.katex` is nowrap: the source stays on one
                            // line even when it overflows the cell.
                            let layout = self.engine.text_layout_boxes(
                                tex,
                                1.0e6,
                                0.0,
                                1.21 * size,
                                SERIF,
                                color([204, 0, 0]),
                                &[],
                                1.2,
                                Alignment::Start,
                                parley::BaseDirection::Ltr,
                                &[],
                            );
                            let line_h = strut_height(&layout, 1.2 * 1.21 * size * s);
                            let h = margin + line_h + margin;
                            width = width.max(layout.width());
                            height += h;
                            pieces.push(CellPiece::Text {
                                layout,
                                text: tex.to_string(),
                                display: tex.to_string(),
                                verbatim: Vec::new(),
                                math: Vec::new(),
                                dy: margin,
                                block: true,
                                height: h,
                            });
                        }
                        None => {
                            // The bare error inherits the cell's font: the
                            // header's uppercase, weight and letter spacing
                            // included (th{ text-transform:uppercase;
                            // font-weight:600 }).
                            let display = if header { tex.to_uppercase() } else { tex.to_string() };
                            let styles = if header {
                                // `th{font-weight:600;letter-spacing:.07em}`:
                                // the bare error inherits the header style,
                                // not a generic strong.
                                vec![StyleRun::new(0..display.len(), InlineStyle::TableHeader)]
                            } else {
                                Vec::new()
                            };
                            let layout = self.engine.text_layout(
                                &display,
                                avail,
                                size,
                                SANS,
                                color([204, 0, 0]),
                                &styles,
                                line,
                            );
                            let h = strut_height(&layout, size * line * s);
                            width = width.max(layout.width());
                            height += h;
                            pieces.push(CellPiece::Text {
                                layout,
                                text: display.clone(),
                                display,
                                verbatim: Vec::new(),
                                math: Vec::new(),
                                dy: 0.0,
                                block: true,
                                height: h,
                            });
                        }
                    }
                }
            }
        }
        CellContent { pieces, width, height }
    }

    fn table_row_height(
        &mut self,
        cells: &[Vec<Inline>],
        wrap: &[f32],
        aligns: &[pulldown_cmark::Alignment],
        header: bool,
    ) -> f32 {
        let theme = *self.theme;
        let s = self.scale;
        let size = quote_font(self.quote) * 0.86 * if header { 0.8 } else { 1.0 };
        let mut h: f32 = 26.0 * s;
        for (i, cell) in cells.iter().enumerate() {
            let avail = wrap.get(i).copied().unwrap_or(wrap[0]);
            let (flat, _) = self.cell_flat(cell);
            let content = self.cell_content(
                &flat,
                header,
                avail,
                size,
                color(theme.fg),
                table_alignment(aligns.get(i)),
            );
            // `th,td{ padding:9px 16px }`; the stack keeps the cell font's
            // strut even when the only inline is smaller (e.g. code).
            h = h.max(content.height + 18.0 * self.abs);
        }
        h
    }

    fn table_row(
        &mut self,
        cells: &[Vec<Inline>],
        left: f32,
        widths: &[f32],
        wrap: &[f32],
        aligns: &[pulldown_cmark::Alignment],
        pad: f32,
        header: bool,
    ) -> f32 {
        let theme = *self.theme;
        let s = self.scale;
        let top = self.y;
        let mut row_h: f32 = 26.0 * s;
        let mut x = left;
        for (i, cell) in cells.iter().enumerate() {
            let col_w = widths.get(i).copied().unwrap_or(widths[0]);
            let avail = wrap.get(i).copied().unwrap_or(wrap[0]);
            let (flat, leading_details) = self.cell_flat(cell);
            let size = quote_font(self.quote) * 0.86 * if header { 0.8 } else { 1.0 };
            // `thead th{ color:var(--quote) }`
            let brush = if header { color(theme.quote) } else { color(theme.fg) };
            let align = table_alignment(aligns.get(i));
            let content = self.cell_content(&flat, header, avail, size, brush, align);
            row_h = row_h.max(content.height + 18.0 * self.abs);
            let cell_x = x + self.abs + pad;
            let mut y = top + 9.0 * self.abs;
            // Cells are joined by a tab separator - unless a block formula
            // ended the previous cell, whose line break replaces the tab.
            let tabbed = i > 0 && !self.line_break_pending && !self.out.text.ends_with('\n');
            if tabbed {
                self.index_push("\t");
            }
            if tabbed && leading_details {
                // The tab is a text node before the cell, so the details
                // boundary emits its newline after it (measured).
                self.index_push("\n");
            }
            if content.pieces.is_empty() {
                // An empty cell is still hit-testable, but copies nothing.
                let (layout, _, _) = self.cell_layout(&flat, header, avail, size, brush, align);
                self.text_item_with(cell_x, y, layout, "", "");
            }
            for piece in content.pieces {
                match piece {
                    // The index keeps the original text: the header's
                    // uppercase is offset-preserving, so cluster ranges
                    // still map 1:1 and copy yields the source casing; the
                    // painted text is the uppercase the layout drew, which
                    // the PDF uses for its glyph mapping.
                    CellPiece::Text { layout, text, display, verbatim, math, dy, block, height } => {
                        if block {
                            // A failed formula is still a block: the space
                            // hugging it is a line edge, it starts on a new
                            // line, and its break after waits for content.
                            if self.out.text.ends_with(' ')
                                && self.out.text.len() != self.verbatim_end
                            {
                                self.out.text.pop();
                            }
                            self.line_break_pending = false;
                            if !self.out.text.is_empty() && !self.out.text.ends_with('\n') {
                                self.index_push("\n");
                                self.protected_end = self.out.text.len();
                            }
                        } else if self.line_break_pending {
                            // A block formula before this line left a break.
                            // The row terminator may already have ended the
                            // line: never double it.
                            self.line_break_pending = false;
                            if !self.out.text.is_empty() && !self.out.text.ends_with('\n') {
                                self.index_push("\n");
                                self.protected_end = self.out.text.len();
                            }
                        }
                        let differs = display != text;
                        self.text_item_math(cell_x, y + dy, layout, &text, "", &verbatim, math);
                        if differs {
                            if let Some(Placed::Text(t)) = self.out.items.last_mut() {
                                t.paint_text = Some(display);
                            }
                        }
                        if block {
                            self.line_break_pending = true;
                            self.at_line_start = true;
                        }
                        y += height;
                    }
                    CellPiece::Math { media, tex, height } => {
                        // Block boundary: the space hugging the formula is a
                        // line edge (verbatim alt text is not), and the break
                        // after it waits for content.
                        if self.out.text.ends_with(' ')
                            && self.out.text.len() != self.verbatim_end
                        {
                            self.out.text.pop();
                        }
                        if let Some(m) = &media {
                            self.line_break_pending = false;
                            if !self.out.text.is_empty() && !self.out.text.ends_with('\n') {
                                self.index_push("\n");
                                self.protected_end = self.out.text.len();
                            }
                            let saved = (self.indent, self.width, self.y);
                            self.indent = cell_x;
                            self.width = cell_x + avail;
                            self.y = y;
                            self.media_block_min(
                                m,
                                &math_copy_text(&tex),
                                "",
                                true,
                                size * s,
                                1.2 * 1.21 * size * s,
                            );
                            self.indent = saved.0;
                            self.width = saved.1;
                            self.y = saved.2;
                        } else if !self.out.text.is_empty() && !self.out.text.ends_with('\n') {
                            // An empty display formula has no line box, but it
                            // is still a block: Chromium enters its
                            // .math-display span and emits the line break
                            // before it, and that break is kept by the
                            // clipboard (end-of-range exits the row first).
                            self.index_push("\n");
                            self.protected_end = self.out.text.len();
                        }
                        self.line_break_pending = true;
                        self.at_line_start = true;
                        y += height;
                    }
                }
            }
            if flat.box_last {
                // The cell ends on a replaced box: the row's exit is emitted
                // even when the copied text already ends with a newline.
                self.replaced_tail = true;
            }
            x += col_w;
        }
        // The row terminator belongs to the row, not the cell: a triple click
        // on a cell copies the cell text only. It also materializes the last
        // cell's pending block break. A cell ending on a replaced box leaves
        // Blink's text state on the element (not on a newline), so the row
        // exit is emitted even after a text ending in '\n'.
        self.line_break_pending = false;
        if self.replaced_tail
            || (!self.out.text.is_empty() && !self.out.text.ends_with('\n'))
        {
            self.index_push("\n");
        }
        self.protected_end = self.out.text.len();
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
    let resized = tiny_skia::IntSize::from_wh(tw, th)
        .and_then(|size| Pixmap::from_vec(resized.into_raw(), size));
    resized_or_original(pixmap, resized)
}

/// A resize result, or the original image when the resized buffer cannot be
/// represented. Painting a 1x1 pixel instead would silently erase the
/// picture; the original is the lossless fallback.
fn resized_or_original(original: Pixmap, resized: Option<Pixmap>) -> Pixmap {
    resized.unwrap_or(original)
}

/// The text of a paragraph whose only content is one display math span
/// (whitespace text aside) -- the shape pulldown gives a `$$...$$` block.
/// CSS `white-space: normal` for text that bypasses the markdown flattener
/// (raw HTML): runs of whitespace collapse to one space, and leading and
/// trailing whitespace disappears. A newline there is a space, not a break.
fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending = !out.is_empty();
        } else {
            if pending {
                out.push(' ');
                pending = false;
            }
            out.push(ch);
        }
    }
    out
}

fn sole_display_math(inlines: &[Inline]) -> Option<&str> {
    let mut found = None;
    for inline in inlines {
        match inline {
            Inline::Text(t) if t.trim().is_empty() => {}
            Inline::DisplayMath(t) if found.is_none() => found = Some(t.as_str()),
            _ => return None,
        }
    }
    found
}

/// The TeX source of a math span as the document index carries it: trimmed,
/// with every whitespace run folded to one space. That is exactly what
/// Chromium's text serializer copies from the un-enhanced math span (the
/// enhanced page copies KaTeX's glyph fragments instead), so the native
/// index -- which copies the source once -- stays comparable to the WebView
/// document text.
fn math_copy_text(tex: &str) -> String {
    tex.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A fenced block whose info string asks for Mermaid. The WebView matches
/// `code.language-mermaid, code[class*="language-mermaid"]`: the class is
/// `language-` plus the info string's first word, and class selectors are
/// case-sensitive -- so `Mermaid` stays a code block, exactly as here.
fn is_mermaid(code: &CodeBlock) -> bool {
    code.info.as_deref().is_some_and(|info| {
        info.split_whitespace()
            .next()
            .is_some_and(|word| word.starts_with("mermaid"))
    })
}

/// Whether any inline in the tree paints something: a non-space character, a
/// formula with source, a replaced element (an image, even with empty alt), a
/// footnote mark, or a hard break. Iterative: inline nesting has no depth
/// limit and this runs on untrusted documents.
fn inlines_produce_content(inlines: &[Inline]) -> bool {
    let mut stack: Vec<&Inline> = inlines.iter().collect();
    while let Some(inline) = stack.pop() {
        match inline {
            Inline::Text(t) if !t.trim().is_empty() => return true,
            Inline::Code(_) | Inline::Image(_) | Inline::FootnoteReference(_)
            | Inline::TaskListMarker(_) | Inline::HardBreak => return true,
            Inline::InlineMath(t) | Inline::DisplayMath(t) if !t.trim().is_empty() => return true,
            Inline::Html(h) | Inline::InlineHtml(h) => {
                // A <br> lays out a line box even though it leaves no text.
                if matches!(
                    crate::sanitize::inline_tag_copy(h),
                    crate::sanitize::InlineTagCopy::LineBreak
                ) || !crate::sanitize::raw_text(h).trim().is_empty()
                {
                    return true;
                }
            }
            Inline::Link(link) => stack.extend(link.content.iter()),
            Inline::Emphasis(c)
            | Inline::Strong(c)
            | Inline::Strikethrough(c)
            | Inline::Subscript(c)
            | Inline::Superscript(c) => stack.extend(c.iter()),
            _ => {}
        }
    }
    false
}

/// Whether the tree contains an image: a replaced element reaches its exit
/// node even with empty alt text. Iterative for the same reason.
fn inlines_contain_image(inlines: &[Inline]) -> bool {
    let mut stack: Vec<&Inline> = inlines.iter().collect();
    while let Some(inline) = stack.pop() {
        match inline {
            Inline::Image(_) => return true,
            Inline::Link(link) => stack.extend(link.content.iter()),
            Inline::Emphasis(c)
            | Inline::Strong(c)
            | Inline::Strikethrough(c)
            | Inline::Subscript(c)
            | Inline::Superscript(c) => stack.extend(c.iter()),
            _ => {}
        }
    }
    false
}

/// Whether a block still emits an exit newline, which makes the previous
/// block's separator non-pending. `None` means the block emits nothing at all
/// (a void hr, an empty paragraph or display formula, whitespace-only styled
/// text): the scan continues to the block before it.
fn exit_decision(block: &Block) -> Option<bool> {
    match block {
        Block::Rule => None,
        Block::MetadataBlock { .. } => None,
        Block::HtmlBlock(html) => {
            // The fragment decides: a comment or whitespace-only text leaves
            // no line box and emits nothing, while text, an image or a
            // details summary reaches an exit (the final-trim rule of the
            // layout keeps a protected tail separately).
            crate::sanitize::html_block_copy(html).laid_out.then_some(false)
        }
        Block::DisplayMath(tex) => (!tex.trim().is_empty()).then_some(false),
        Block::Paragraph(inlines) | Block::Inline(inlines) => {
            inlines_produce_content(inlines).then(|| inlines_contain_image(inlines))
        }
        // Containers, pre and headings reach their exit node even when empty
        // (measured: an empty final list item, quote, heading or pre keeps
        // the previous separator).
        Block::List { .. }
        | Block::BlockQuote { .. }
        | Block::Heading(_)
        | Block::CodeBlock(_)
        | Block::Table(_) => Some(true),
        _ => Some(false),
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

/// A visible outline for media that could not be rasterized (allocation
/// failure): a silent hole would make a failure look like empty space.
fn paint_media_placeholder(out: &mut Pixmap, img: &PlacedImage, scroll: f32, theme: &Theme) {
    let Some(rect) =
        tiny_skia::Rect::from_xywh(img.x, img.y - scroll, img.w.max(1.0), img.h.max(1.0))
    else {
        return;
    };
    let mut pb = PathBuilder::new();
    pb.push_rect(rect);
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
    out.stroke_path(
        &path,
        &paint,
        &tiny_skia::Stroke::default(),
        Transform::identity(),
        None,
    );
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
    paint_highlights(out, laid, theme, scroll, cache, None, &[], None, &[])
}

/// `paint`, plus optional selection and find highlights painted behind the
/// glyphs.
#[cfg(test)]
pub fn paint_with_selection(
    out: &mut Pixmap,
    laid: &LaidOut,
    theme: &Theme,
    scroll: f32,
    cache: &mut GlyphCache,
    selection: Option<&std::ops::Range<usize>>,
) -> PaintStats {
    paint_highlights(out, laid, theme, scroll, cache, selection, &[], None, &[])
}

/// The full paint: document, then highlights (every find match, the current
/// one, then the selection on top), all behind the glyphs.
pub fn paint_highlights(
    out: &mut Pixmap,
    laid: &LaidOut,
    theme: &Theme,
    scroll: f32,
    cache: &mut GlyphCache,
    selection: Option<&std::ops::Range<usize>>,
    matches: &[std::ops::Range<usize>],
    current: Option<&std::ops::Range<usize>>,
    annotations: &[PaintedAnnotation],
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
                // Annotations sit at the bottom, under find matches and the
                // selection; each paints its own colour.
                for a in annotations {
                    if a.range.start < t.range.end && a.range.end > t.range.start {
                        paint_matches(out, t, std::slice::from_ref(&a.range), scroll, a.color);
                    }
                }
                // Matches first (weak), then the current match (strong), then
                // the selection on top - the browser's stacking.
                if !matches.is_empty() {
                    let first = matches.partition_point(|m| m.end <= t.range.start);
                    let last = first + matches[first..].partition_point(|m| m.start < t.range.end);
                    paint_matches(out, t, &matches[first..last], scroll, theme.find_match_color());
                }
                if let Some(cur) = current {
                    let cur = std::slice::from_ref(cur);
                    paint_matches(out, t, cur, scroll, theme.find_current_color());
                }
                if let Some(sel) = selection {
                    let sel = std::slice::from_ref(sel);
                    paint_matches(out, t, sel, scroll, theme.selection_color());
                }
                stats.glyphs_painted += paint_text(out, t, scroll, cache, None);
            }
            Placed::Image(img) => {
                if img.y + img.h < top || img.y > bottom {
                    continue;
                }
                stats.items_visited += 1;
                // SVGs are rasterized here, at their laid-out size and only
                // when actually visible: layout runs on every resize, pixels
                // are only worth paying for what is on screen.
                let resolved;
                let pixmap = match &img.data {
                    ImageData::Pixels(p) => p,
                    ImageData::Svg(svg) => {
                        let (pw, ph) =
                            (img.w.round().max(1.0) as u32, img.h.round().max(1.0) as u32);
                        let Some(p) = media::cached_raster(svg, pw, ph) else {
                            paint_media_placeholder(out, img, scroll, theme);
                            continue;
                        };
                        resolved = p;
                        resolved.as_ref()
                    }
                };
                draw_pixmap_scaled(out, img.x, img.y - scroll, img.w, img.h, pixmap);
            }
            // Index-only entries paint nothing on their own; a selection or
            // find match over them is painted as the whole box, the strongest
            // layer winning: selection, then current match, then any match.
            Placed::IndexOnly(idx) => {
                if idx.y + idx.h < top || idx.y > bottom {
                    continue;
                }
                stats.items_visited += 1;
                let overlaps = |r: &std::ops::Range<usize>| {
                    !r.is_empty() && idx.range.start < r.end && r.start < idx.range.end
                };
                // Sorted matches: binary search, like the text path, so the
                // cost never grows with the match count.
                let k = matches.partition_point(|m| m.end <= idx.range.start);
                let color = selection
                    .filter(|r| overlaps(r))
                    .map(|_| theme.selection_color())
                    .or(current
                        .filter(|r| overlaps(r))
                        .map(|_| theme.find_current_color()))
                    .or_else(|| {
                        matches
                            .get(k)
                            .filter(|m| !m.is_empty() && m.start < idx.range.end)
                            .map(|_| theme.find_match_color())
                    })
                    // Annotations are the weakest layer, as in the text path.
                    .or_else(|| {
                        annotations
                            .iter()
                            .find(|a| overlaps(&a.range))
                            .map(|a| a.color)
                    });
                if let Some(color) = color {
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
    stats
}

/// Paint every part of one text run inside any of `ranges` behind its glyphs.
/// Clusters are graphemes in visual order; adjacent highlighted clusters
/// merge into one rectangle per line. One walk per line no matter how many
/// ranges there are: the work is O(clusters · log ranges + lines), never
/// O(ranges · clusters), so 10k find matches cost about the same as one.
fn paint_matches(
    out: &mut Pixmap,
    text: &PlacedText,
    ranges: &[std::ops::Range<usize>],
    scroll: f32,
    color: [u8; 4],
) {
    let first = ranges.partition_point(|r| r.end <= text.range.start);
    if first == ranges.len() || ranges[first].start >= text.range.end {
        return;
    }
    let ranges = &ranges[first..];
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
        let mut span: Option<(f32, f32, std::ops::Range<usize>)> = None;
        // Runs are laid left to right; the pen is the layout-space x of the
        // next cluster (shaped glyph x is only cluster-relative).
        let mut run_offset = line.metrics().offset + line.metrics().inline_min_coord;
        for run in line.runs() {
            let mut pen = run_offset;
            for cluster in run.visual_clusters() {
                let advance = cluster.advance();
                let (x0, x1) = (pen.min(pen + advance), pen.max(pen + advance));
                pen += advance;
                let cluster_range = cluster.text_range();
                let mapped = text.index_range(cluster_range);
                let (start, end) = (text.range.start + mapped.start, text.range.start + mapped.end);
                // Sorted, disjoint ranges: a binary search per cluster keeps
                // the walk independent of how many ranges there are.
                let k = ranges.partition_point(|r| r.end <= start);
                let hit = end > start && ranges.get(k).is_some_and(|r| !r.is_empty() && r.start < end);
                if hit {
                    if let Some((s, e)) = merge_span(&mut span, x0, x1, start..end) {
                        fill_span(out, &paint, text.x + s, text.x + e, top, height);
                    }
                } else if let Some((s, e, _)) = span.take() {
                    fill_span(out, &paint, text.x + s, text.x + e, top, height);
                }
            }
            run_offset += run.advance();
        }
        if let Some((s, e, _)) = span.take() {
            fill_span(out, &paint, text.x + s, text.x + e, top, height);
        }
    }
}

/// Extend the open selection span with one selected cluster. A cluster
/// joins only when it is contiguous in the text index - visual order can run
/// backwards inside an RTL run - never merely because its pixels are within
/// some tuned gap. Returns the span that was completed, if any.
fn merge_span(
    span: &mut Option<(f32, f32, std::ops::Range<usize>)>,
    x0: f32,
    x1: f32,
    range: std::ops::Range<usize>,
) -> Option<(f32, f32)> {
    match span {
        Some((l, r, logical)) if range.start == logical.end || range.end == logical.start => {
            *l = l.min(x0);
            *r = r.max(x1);
            logical.start = logical.start.min(range.start);
            logical.end = logical.end.max(range.end);
            None
        }
        Some((l, r, logical)) => {
            let done = (*l, *r);
            *l = x0;
            *r = x1;
            *logical = range;
            Some(done)
        }
        None => {
            *span = Some((x0, x1, range));
            None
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

/// Where the find query line and its caret go inside the query area
/// `[area.0, area.1]`: `offset` is the line's alignment offset, `width` its
/// advance, `caret` the layout x of the logical end and `last_run` the layout
/// span of the run holding the last logical char. A short query hugs its
/// natural side (left for LTR, right for RTL); an overflowing one is anchored
/// so the caret stays visible and, when it fits, the last run is fully shown
/// too. Returns `(text_x, caret_x)`.
fn find_bar_anchor(
    offset: f32,
    width: f32,
    caret: f32,
    last_run: (f32, f32),
    area: (f32, f32),
    rtl: bool,
) -> (f32, f32) {
    let room = area.1 - area.0;
    let text_x = if width <= room {
        if rtl {
            area.1 - width - offset
        } else {
            area.0 - offset
        }
    } else {
        let run = last_run.1 - last_run.0;
        // The run continues away from the caret: LTR runs extend left of
        // it, RTL runs right of it. With the caret at the run's right edge
        // the run is LTR, at its left edge RTL.
        let by_run_dir = if (caret - last_run.1).abs() <= (caret - last_run.0).abs() {
            area.1 - caret
        } else {
            area.0 - caret
        };
        if rtl {
            // Caret at the left edge; keep the run's start visible if it fits.
            let by_caret = area.0 - caret;
            if run <= room {
                (area.0 - last_run.0).max(by_caret)
            } else {
                by_run_dir
            }
        } else {
            // Caret at the right edge; keep the run's end visible if it fits.
            let by_caret = area.1 - caret;
            if run <= room {
                (area.1 - last_run.1).min(by_caret)
            } else {
                by_run_dir
            }
        }
    };
    (text_x, text_x + caret)
}

/// Layout x of the caret at the logical end of a line, and the layout span of
/// the run holding the last logical char. The caret sits at that run's
/// trailing edge - the right edge of an LTR run, the left edge of an RTL one,
/// where logical order runs right to left.
fn line_caret(line: &parley::layout::Line<'_, Brush>) -> (f32, (f32, f32)) {
    let mut pen = line.metrics().offset + line.metrics().inline_min_coord;
    let mut last_end = 0;
    let mut caret = pen;
    let mut last_span = (pen, pen);
    for run in line.runs() {
        let span = (pen, pen + run.advance());
        if run.text_range().end >= last_end {
            last_end = run.text_range().end;
            caret = if run.is_rtl() { span.0 } else { span.1 };
            last_span = span;
        }
        pen = span.1;
    }
    (caret, last_span)
}

/// Paint one text block, returning the glyphs actually drawn. Lines outside
/// the viewport are skipped before their items are walked, so one enormous
/// paragraph costs the viewport, not the paragraph. `clip` limits painting to
/// an x-range (the find bar shows the tail of a long query).
fn paint_text(
    out: &mut Pixmap,
    text: &PlacedText,
    scroll: f32,
    cache: &mut GlyphCache,
    clip: Option<(f32, f32)>,
) -> usize {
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
            match item {
                PositionedLayoutItem::GlyphRun(run) => {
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
                        if let Some((lo, hi)) = clip {
                            if ox < lo || ox > hi {
                                continue;
                            }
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
                        let Some(mask) = cache.mask(font, font_size, glyph.id, qx as u8, qy as u8)
                        else {
                            continue;
                        };
                        blit_mask(out, mask, bx + mask.left, by + mask.top, color);
                        painted += 1;
                    }
                }
                // Inline math: an atomic box whose pixels are the formula's
                // SVG. The box is an inline-block (b.y is its top), so the
                // media draws exactly at the box's position and size.
                PositionedLayoutItem::InlineBox(b) => {
                    let Some(m) = text.math.iter().find(|m| m.id == b.id) else {
                        continue;
                    };
                    let ox = text.x + b.x;
                    let oy = text.y + b.y - scroll;
                    if oy + b.height < 0.0 || oy > viewport {
                        continue;
                    }
                    if let Some((lo, hi)) = clip {
                        if ox + b.width < lo || ox > hi {
                            continue;
                        }
                    }
                    let (pw, ph) = (
                        b.width.round().max(1.0) as u32,
                        b.height.round().max(1.0) as u32,
                    );
                    let Some(pixmap) = media::cached_raster(&m.media.svg, pw, ph) else {
                        continue;
                    };
                    draw_pixmap_scaled(out, ox, oy, b.width, b.height, &pixmap);
                    painted += 1;
                }
            }
        }
    }
    painted
}

/// Blit `pixmap` at `(x, y)` scaled to `(w, h)`, bilinear like an image.
fn draw_pixmap_scaled(out: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, pixmap: &Pixmap) {
    let mut paint = tiny_skia::PixmapPaint::default();
    paint.quality = tiny_skia::FilterQuality::Bilinear;
    let sx = w / pixmap.width().max(1) as f32;
    let sy = h / pixmap.height().max(1) as f32;
    let transform = if (sx - 1.0).abs() < 0.001 && (sy - 1.0).abs() < 0.001 {
        Transform::identity()
    } else {
        Transform::from_scale(sx, sy)
    };
    // floor, like the glyph positions: `as i32` truncates towards zero, so a
    // scrolled item would jump a pixel between -0.9 and -0.1.
    out.draw_pixmap(
        x.floor() as i32,
        y.floor() as i32,
        pixmap.as_ref(),
        &paint,
        transform,
        None,
    );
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
    /// Trailing newlines Blink's iterator emits when it exits the page-chrome
    /// ancestors after the document. The app lays the contents pill out for
    /// two or more headings, and the range ends outside `.markdown-body`, so
    /// two ancestor blocks exit after the last document node. Print has no
    /// pill and passes none.
    pub toc_exits: usize,
    pub name: String,
    /// The markdown source this view was laid out from (kept for saving).
    pub text: String,
    /// Where it came from: a file path or URL (empty for a paste).
    pub source: String,
    /// The saved-document row, once saved or opened from the store.
    pub saved_id: Option<i64>,
    pub theme: Theme,
    /// Reading preferences, persisted like the page's prefs.json: font zoom
    /// (text only, 0.6-2.2), reading width (620-1180 logical px) and theme.
    pub font_scale: f32,
    pub read_width: f32,
    pub dark: bool,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub scroll: f32,
    pub content_height: f32,
    /// Window chrome above the document (the tab strip): layout starts below
    /// it, and the find bar and scrollbar stay clear of it.
    pub top_inset: f32,
    /// Document base (directory or URL) for relative media refs.
    pub base: Option<String>,
    pub engine: Engine,
    /// Text selection in `LaidOut.text` byte offsets.
    pub selection: Option<Selection>,
    /// Last I/O error (a dropped file that could not be read, a failed
    /// clipboard copy). The window has no status bar, so the event loop logs
    /// it; tests read it here. `None` means the last action succeeded.
    pub last_error: Option<String>,
    /// Find bar state; `None` when closed.
    pub find: Option<Find>,
    laid: Option<LaidOut>,
    /// Bumped whenever `laid` is rebuilt; find matches and the word segment
    /// table remember the generation they were computed for.
    laid_gen: u64,
    /// UAX #29 segment starts for `laid.text`, built on the first word
    /// operation and dropped when the layout changes: a drag re-segments
    /// nothing, it binary searches (4 bytes a segment, not per char).
    words: Option<(u64, Vec<u32>)>,
    /// Grapheme starts for `laid.text`, same lifetime as `words`: caret
    /// stepping is a binary search, not a re-segmentation.
    graphemes: Option<(u64, Vec<u32>)>,
    /// Annotation anchors to resolve, and the ranges they resolve to for the
    /// current layout (re-resolved whenever the text is laid out again).
    anchors: Vec<LoadedAnnotation>,
    pub annotations: Vec<PaintedAnnotation>,
    annotation_gen: u64,
    /// The empty tab's home screen (welcome text, saved-document search).
    pub home: Home,
    /// The open annotation palette, if any.
    pub annotation_editor: Option<AnnotationEditor>,
    /// The "Highlight" button under a selection, the count badge, and
    /// whether the annotations panel is open (hit rects from the last paint).
    pub propose_rect: Option<tiny_skia::Rect>,
    pub badge_rect: Option<tiny_skia::Rect>,
    pub annotation_panel: bool,
    pub panel_hits: Vec<(tiny_skia::Rect, usize)>,
    /// The contents pill's heading list and hit rects.
    pub toc: Toc,
    /// The modal Cancel / Discard / Apply prompt, if open.
    pub confirm: Option<Confirm>,
    /// The similarity offer for this tab, if the open text matches a saved row.
    pub similar: Option<SimilarOffer>,
    /// The user dismissed this tab's offer: never offer it again for it.
    pub similar_dismissed: bool,
    /// The remembered Escape choice ("apply" or "discard"), from prefs.
    pub esc_action: Option<String>,
    /// Prefs changed and need writing (the loop persists them).
    pub prefs_dirty: bool,
    /// Edit mode (Ctrl+E) and the open block cell, if any.
    pub edit_mode: bool,
    pub cell: Option<EditCell>,
    /// The whole-document source editor, when open (Ctrl+Shift+E).
    pub source_view: Option<SourceView>,
    /// Source patches for document-level undo/redo of committed edits.
    undo: Vec<Patch>,
    redo: Vec<Patch>,
    /// The vertical shift the open cell currently applies to the layout
    /// (items after the edited block moved down by the cell's extra height).
    cell_shift: f32,
    /// The layout generation the shift was applied to.
    cell_shift_gen: u64,
    cache: GlyphCache,
}

/// Find state: one query over the text index, every match, and which one is
/// current. Matches are byte ranges into `LaidOut.text`, exactly like a
/// selection, so painting and scrolling reuse the same machinery.
#[derive(Default, Clone, PartialEq, Debug)]
pub struct Find {
    pub query: String,
    pub matches: Vec<std::ops::Range<usize>>,
    pub current: usize,
    /// The layout generation the matches belong to: after a document or
    /// window-size change they are recomputed before anything is painted.
    gen: u64,
}

/// One row of the home screen's saved-document list.
#[derive(Clone, Debug)]
pub struct HomeRow {
    pub id: i64,
    pub title: String,
    /// Relative time ("3m ago"), the page's `relTime`.
    pub meta: String,
    pub snippet: String,
    /// Painted hit rects from the last paint (the row and its delete ×).
    pub rect: Option<tiny_skia::Rect>,
    pub delete_rect: Option<tiny_skia::Rect>,
    /// When the delete box was first clicked: a second click within three
    /// seconds deletes (the page's "Delete?" confirmation).
    pub armed_at: Option<std::time::Instant>,
}

/// One editable block cell (the page's editor cell): the top-level block
/// being edited and its source draft with the caret.
#[derive(Clone, Debug)]
pub struct EditCell {
    /// The top-level span being edited (see `Document::spans`).
    pub span: usize,
    pub draft: String,
    /// Caret position in chars.
    pub caret: usize,
    /// A virtual "new paragraph" cell: the draft is inserted after `span`.
    pub is_insert: bool,
    /// Ctrl+A selected everything: the next edit replaces the draft.
    pub select_all: bool,
    /// The draft differs from the block's source (or is a non-blank insert).
    /// The cell's own undo/redo history: (draft, caret) snapshots.
    history: Vec<(String, usize)>,
    future: Vec<(String, usize)>,
}

/// One document-level edit, the undo/redo unit: a splice of `removed` for
/// `inserted` at a byte offset. Both directions apply the same shape, so
/// there is no asymmetry to get wrong.
#[derive(Clone, Debug, PartialEq)]
pub struct Patch {
    pub offset: usize,
    pub removed: String,
    pub inserted: String,
}

/// The whole-document source editor (Ctrl+Shift+E): the shared text-editing
/// state (its `span`/`is_insert` fields are unused) and its own scroll, so
/// the document keeps its scroll position underneath.
pub struct SourceView {
    pub cell: EditCell,
    pub scroll: f32,
}

/// Where the contents pill is docked.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TocPos {
    Left,
    #[default]
    Center,
    Right,
}

impl TocPos {
    pub fn name(self) -> &'static str {
        match self {
            TocPos::Left => "left",
            TocPos::Center => "center",
            TocPos::Right => "right",
        }
    }
}

/// One row of the contents pill: a heading's label and the top-level block
/// it lives in (the jump target).
#[derive(Clone, Debug)]
pub struct TocItem {
    pub label: String,
    /// Heading level 1-6.
    pub level: usize,
    /// Indentation in level steps (the page's nesting, flattened for a lone
    /// top-level heading).
    pub indent: usize,
    pub span: usize,
}

/// The contents pill (the page's `#toc`): heading list, active row, docking
/// and open state, plus the hit rects of the last paint.
#[derive(Default)]
pub struct Toc {
    pub items: Vec<TocItem>,
    pub active: usize,
    pub open: bool,
    pub pos: TocPos,
    pub pill_rect: Option<tiny_skia::Rect>,
    pub row_hits: Vec<(tiny_skia::Rect, usize)>,
    pub dock_left: Option<tiny_skia::Rect>,
    pub dock_right: Option<tiny_skia::Rect>,
}

/// What a click on the contents pill hit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TocHit {
    None,
    /// The pill: the menu opened or closed.
    Toggled,
    /// A menu row: the document scrolled to that heading.
    Jump(usize),
    /// A dock arrow: the pill moved.
    DockChanged,
}

/// A saved document that matches the open text: the page's similarity offer.
/// It is never a silent swap - opening the saved row is an explicit click.
pub struct SimilarOffer {
    pub id: i64,
    pub title: String,
    pub exact: bool,
    pub updated_at: i64,
    pub open_rect: Option<tiny_skia::Rect>,
    pub dismiss_rect: Option<tiny_skia::Rect>,
}

impl SimilarOffer {
    /// The banner sentence, exactly the page's `textContent`.
    pub fn message(&self) -> String {
        let title = if self.title.is_empty() {
            "a saved document"
        } else {
            self.title.as_str()
        };
        format!(
            "{} {title} (saved {}).",
            if self.exact { "This is identical to" } else { "This looks like" },
            rel_time(self.updated_at)
        )
    }
}

/// What a click on the similarity banner hit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SimilarHit {
    None,
    Open,
    Dismiss,
}

/// What a confirmation is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConfirmKind {
    /// Closing tab `i` with an uncommitted edit.
    CloseTab(usize),
    /// Closing the window with an uncommitted edit.
    Exit,
    /// Escape with an uncommitted edit: how should Escape behave?
    Escape,
}

/// A modal Cancel / Discard / Apply prompt over the document (the page's
/// `#confirmSave`).
pub struct Confirm {
    pub kind: ConfirmKind,
    pub title: String,
    pub desc: String,
    pub cancel: String,
    pub discard: String,
    pub apply: String,
    /// The focused button: 0 cancel, 1 discard, 2 apply.
    pub focus: usize,
    /// Button hit rects from the last paint.
    pub hits: Vec<(tiny_skia::Rect, usize)>,
}

/// The numeric heading level (1-6).
fn heading_level(level: pulldown_cmark::HeadingLevel) -> usize {
    use pulldown_cmark::HeadingLevel;
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// A heading's plain text: the TOC label, whitespace-normalized.
fn heading_label(h: &Heading) -> String {
    let mut out = String::new();
    for inline in &h.inlines {
        match inline {
            Inline::Text(t)
            | Inline::Code(t)
            | Inline::InlineMath(t)
            | Inline::DisplayMath(t) => out.push_str(t),
            Inline::SoftBreak | Inline::HardBreak => out.push(' '),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Recursively collect `blocks`' headings into `out`, attributing each to
/// top-level span `span`.
fn collect_headings(blocks: &[Block], span: usize, out: &mut Vec<TocItem>) {
    for block in blocks {
        match block {
            Block::Heading(h) => out.push(TocItem {
                level: heading_level(h.level),
                label: heading_label(h),
                indent: 0,
                span,
            }),
            Block::BlockQuote { children, .. } => collect_headings(children, span, out),
            Block::List { items, .. } => collect_headings(items, span, out),
            Block::ListItem(children) => collect_headings(children, span, out),
            _ => {}
        }
    }
}

/// The page's pill label cap: `max` chars, ellipsized, trailing space
/// trimmed (the full heading stays in the menu row).
fn cap_label(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max - 1).collect();
    let trimmed = t.trim_end().to_string();
    t = trimmed;
    t.push('…');
    t
}

impl NativeView {
    /// Rebuild the contents list from the document's headings.
    fn rebuild_toc(&mut self) {
        let mut items = Vec::new();
        for (span, block) in self.document.blocks.iter().enumerate() {
            collect_headings(std::slice::from_ref(block), span, &mut items);
        }
        // The page nests rows relative to the shallowest heading; a lone
        // outermost heading is the document title and does not push its
        // siblings right.
        let min = items.iter().map(|i| i.level).min().unwrap_or(1);
        let min_count = items.iter().filter(|i| i.level == min).count();
        let flat_top = items.first().is_some_and(|i| i.level == min) && min_count == 1;
        for it in &mut items {
            it.indent = it.level.saturating_sub(min + usize::from(flat_top));
        }
        self.toc.items = items;
        self.toc.active = 0;
        self.toc.open = false;
    }

    /// The pill is shown for two or more headings in a scrollable document
    /// (the page's rule: a short document never earns it).
    pub fn toc_visible(&self) -> bool {
        self.toc.items.len() >= 2 && self.content_height > self.height as f32 + 40.0
    }

    /// The active heading: the last one at or above the reading line.
    fn toc_active_index(&self) -> usize {
        let anchor = self.scroll + 110.0 * self.scale;
        let Some(laid) = &self.laid else { return 0 };
        let mut active = 0;
        for (i, item) in self.toc.items.iter().enumerate() {
            let y = laid
                .blocks
                .iter()
                .find(|b| b.index == item.span)
                .map(|b| b.y0)
                .unwrap_or(0.0);
            if y <= anchor {
                active = i;
            }
        }
        active
    }

    /// Scroll the document so heading `i` sits at the top of the reading area.
    pub fn toc_go(&mut self, i: usize) {
        let Some(span) = self.toc.items.get(i).map(|it| it.span) else { return };
        self.layout();
        let y = self
            .laid
            .as_ref()
            .and_then(|l| l.blocks.iter().find(|b| b.index == span))
            .map(|b| b.y0)
            .unwrap_or(0.0);
        self.toc.open = false;
        self.toc.active = i;
        let max = (self.content_height - self.height as f32).max(0.0);
        self.scroll = (y - self.top_inset).clamp(0.0, max);
    }

    /// A click at (x, y) on the contents pill and its menu. Rects come from
    /// the last paint.
    pub fn toc_click(&mut self, x: f32, y: f32) -> TocHit {
        let inside = |r: Option<tiny_skia::Rect>| {
            r.is_some_and(|r| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
        };
        if inside(self.toc.dock_left) {
            self.toc.pos = match self.toc.pos {
                TocPos::Right => TocPos::Center,
                _ => TocPos::Left,
            };
            self.toc.open = false;
            return TocHit::DockChanged;
        }
        if inside(self.toc.dock_right) {
            self.toc.pos = match self.toc.pos {
                TocPos::Left => TocPos::Center,
                _ => TocPos::Right,
            };
            self.toc.open = false;
            return TocHit::DockChanged;
        }
        if self.toc.open {
            let row = self
                .toc
                .row_hits
                .iter()
                .find(|(r, _)| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
                .map(|(_, i)| *i);
            if let Some(i) = row {
                self.toc_go(i);
                return TocHit::Jump(i);
            }
        }
        if inside(self.toc.pill_rect) {
            self.toc.open = !self.toc.open;
            return TocHit::Toggled;
        }
        // A click anywhere else closes an open menu.
        if self.toc.open {
            self.toc.open = false;
        }
        TocHit::None
    }

    /// The contents pill: the progress ring, the active heading's label and,
    /// when open, the heading menu and docking arrows. Fills the hit rects.
    fn paint_toc(&mut self, out: &mut Pixmap) {
        self.toc.pill_rect = None;
        self.toc.row_hits.clear();
        self.toc.dock_left = None;
        self.toc.dock_right = None;
        if !self.toc_visible() {
            return;
        }
        let s = self.scale;
        let theme = self.theme;
        let (w, h) = (self.width as f32, self.height as f32);
        self.toc.active = self.toc_active_index();
        let label = self
            .toc
            .items
            .get(self.toc.active)
            .map(|i| cap_label(&i.label, 48))
            .unwrap_or_default();
        let small = BODY * 0.72 * s;
        let fg = color(theme.fg);
        let quote = color(theme.quote);
        let label_w = self.engine.text_layout(&label, 1.0e6, small, SANS, fg, &[], 1.4).width();
        let ring = 17.0 * s;
        let pill_h = 30.0 * s;
        let pill_w = 7.0 * s + ring + 8.0 * s + label_w + 14.0 * s;
        let pill_y = h - 16.0 * s - pill_h;
        let pill_x = match self.toc.pos {
            TocPos::Center => (w - pill_w) / 2.0,
            TocPos::Left => 16.0 * s,
            TocPos::Right => w - pill_w - 16.0 * s,
        };
        let Some(pill) = tiny_skia::Rect::from_xywh(pill_x, pill_y, pill_w, pill_h) else { return };
        if let Some(path) = rounded_rect_path(pill, pill_h / 2.0) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 235);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        // The progress ring: a track circle and an accent arc.
        let (cx, cy) = (pill_x + 7.0 * s + ring / 2.0, pill_y + pill_h / 2.0);
        let radius = ring / 2.0 - 1.5 * s;
        let circle = |r: f32| {
            let mut pb = PathBuilder::new();
            let n = 48;
            for k in 0..=n {
                let a = k as f32 / n as f32 * std::f32::consts::TAU;
                let (x, y) = (cx + r * a.cos(), cy + r * a.sin());
                if k == 0 { pb.move_to(x, y); } else { pb.line_to(x, y); }
            }
            pb.finish()
        };
        let track = Paint::default();
        {
            let mut p = track.clone();
            p.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            if let Some(path) = circle(radius) {
                let stroke = tiny_skia::Stroke { width: 2.0 * s, ..Default::default() };
                out.stroke_path(&path, &p, &stroke, Transform::identity(), None);
            }
        }
        let max = (self.content_height - h).max(1.0);
        let progress = (self.scroll / max).clamp(0.0, 1.0);
        if progress > 0.01 {
            let mut pb = PathBuilder::new();
            let n = ((progress * 96.0).ceil() as usize).max(2);
            for k in 0..=n {
                let a = -std::f32::consts::FRAC_PI_2
                    + progress * std::f32::consts::TAU * (k as f32 / n as f32);
                let (x, y) = (cx + radius * a.cos(), cy + radius * a.sin());
                if k == 0 { pb.move_to(x, y); } else { pb.line_to(x, y); }
            }
            if let Some(path) = pb.finish() {
                let mut p = Paint::default();
                let a = accent(theme);
                p.set_color_rgba8(a[0], a[1], a[2], 255);
                let stroke = tiny_skia::Stroke {
                    width: 2.0 * s,
                    line_cap: tiny_skia::LineCap::Round,
                    ..Default::default()
                };
                out.stroke_path(&path, &p, &stroke, Transform::identity(), None);
            }
        }
        let _ = self.paint_line(
            out,
            &label,
            small,
            SANS,
            fg,
            pill_x + 7.0 * s + ring + 8.0 * s,
            pill_y + (pill_h - small * 1.4) / 2.0,
            label_w + 2.0,
        );
        self.toc.pill_rect = Some(pill);
        if !self.toc.open {
            return;
        }
        // The menu: one row per heading, above the pill.
        let row_h = 24.0 * s;
        let row_pad = 10.0 * s;
        let max_rows = (((pill_y - self.top_inset) / row_h) as usize).saturating_sub(2).max(1);
        let rows = self.toc.items.len().min(max_rows);
        let mut menu_w = 160.0 * s;
        for it in self.toc.items.iter().take(rows) {
            let tw = self.engine.text_layout(&it.label, 1.0e6, small, SANS, fg, &[], 1.4).width();
            menu_w = menu_w.max(row_pad * 2.0 + 5.0 * s + 9.0 * s + it.indent as f32 * 14.0 * s + tw);
        }
        menu_w = menu_w.min((w - 32.0 * s).max(120.0));
        let menu_h = rows as f32 * row_h + 8.0 * s;
        let menu_x = match self.toc.pos {
            TocPos::Center => (w - menu_w) / 2.0,
            TocPos::Left => 16.0 * s,
            TocPos::Right => w - menu_w - 16.0 * s,
        };
        let menu_y = pill_y - 8.0 * s - menu_h;
        let Some(menu) = tiny_skia::Rect::from_xywh(menu_x, menu_y, menu_w, menu_h) else { return };
        if let Some(path) = rounded_rect_path(menu, 8.0 * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        for i in 0..rows {
            let Some(row) =
                tiny_skia::Rect::from_xywh(menu_x + 4.0 * s, menu_y + 4.0 * s + i as f32 * row_h, menu_w - 8.0 * s, row_h)
            else {
                continue;
            };
            if i == self.toc.active {
                if let Some(path) = rounded_rect_path(row, 5.0 * s) {
                    let mut fill = Paint::default();
                    let a = accent(theme);
                    fill.set_color_rgba8(a[0], a[1], a[2], 38);
                    out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                }
            }
            let dot = 5.0 * s;
            let dot_x = menu_x + row_pad + self.toc.items[i].indent as f32 * 14.0 * s;
            if let Some(d) = tiny_skia::Rect::from_xywh(dot_x, row.y() + row_h / 2.0 - dot / 2.0, dot, dot) {
                let mut p = Paint::default();
                if i == self.toc.active {
                    let a = accent(theme);
                    p.set_color_rgba8(a[0], a[1], a[2], 255);
                } else {
                    p.set_color_rgba8(theme.quote_bar[0], theme.quote_bar[1], theme.quote_bar[2], 255);
                }
                out.fill_rect(d, &p, Transform::identity(), None);
            }
            let _ = self.paint_line(
                out,
                &self.toc.items[i].label.clone(),
                small,
                SANS,
                if i == self.toc.active { fg } else { quote },
                dot_x + dot + 9.0 * s,
                row.y() + (row_h - small * 1.4) / 2.0,
                menu_w - (dot_x + dot + 9.0 * s - menu_x) - row_pad,
            );
            self.toc.row_hits.push((row, i));
        }
        // Docking arrows beside the pill: both at center, otherwise only the
        // one leading back (the page hides the arrow of the side it is on).
        let dock = 20.0 * s;
        let dy = pill_y + (pill_h - dock) / 2.0;
        let mut arrows: Vec<(f32, &str, bool)> = Vec::new();
        if self.toc.pos != TocPos::Left {
            arrows.push((pill_x - dock - 6.0 * s, "◀", false));
        }
        if self.toc.pos != TocPos::Right {
            arrows.push((pill_x + pill_w + 6.0 * s, "▶", true));
        }
        for (ax, glyph, right) in arrows {
            let Some(r) = tiny_skia::Rect::from_xywh(ax, dy, dock, dock) else { continue };
            if let Some(path) = rounded_rect_path(r, 4.0 * s) {
                let mut fill = Paint::default();
                fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
                out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                let mut stroke = Paint::default();
                stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
                let line = tiny_skia::Stroke { width: s, ..Default::default() };
                out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
            }
            let gw = self.engine.text_layout(glyph, 1.0e6, small, SANS, quote, &[], 1.4).width();
            let _ = self.paint_line(
                out,
                glyph,
                small,
                SANS,
                quote,
                ax + (dock - gw) / 2.0,
                dy + (dock - small * 1.4) / 2.0,
                dock,
            );
            if right {
                self.toc.dock_right = Some(r);
            } else {
                self.toc.dock_left = Some(r);
            }
        }
    }
}

impl NativeView {
    /// Whether the open editor surface has text not in the document yet.
    pub fn has_uncommitted(&self) -> bool {
        if let Some(c) = &self.cell {
            return if c.is_insert {
                !c.draft.trim().is_empty()
            } else {
                self.span_range(c.span).is_some_and(|r| self.text[r] != c.draft)
            };
        }
        if let Some(sv) = &self.source_view {
            return sv.cell.draft != self.text;
        }
        false
    }

    /// Drop the open editor's draft without touching the document.
    pub fn discard_edit(&mut self) {
        self.revert_cell_shift();
        self.cell = None;
        self.source_view = None;
    }

    /// Commit whichever editor surface is open (cell or source view).
    fn commit_edit(&mut self) -> bool {
        if self.cell.is_some() {
            self.commit_cell(CellReason::Apply)
        } else {
            self.apply_source_view()
        }
    }

    /// Escape with an editor open: commit when clean, else the remembered
    /// choice, else ask once.
    fn escape_edit(&mut self) -> KeyAction {
        if !self.has_uncommitted() {
            return if self.commit_edit() {
                KeyAction::Save
            } else {
                KeyAction::Redraw
            };
        }
        match self.esc_action.as_deref() {
            Some("apply") => {
                return if self.commit_edit() {
                    KeyAction::Save
                } else {
                    KeyAction::Redraw
                };
            }
            Some("discard") => {
                self.discard_edit();
                return KeyAction::Redraw;
            }
            _ => {}
        }
        self.open_confirm(ConfirmKind::Escape);
        KeyAction::Redraw
    }

    /// Open the modal prompt for `kind` (one at a time).
    fn open_confirm(&mut self, kind: ConfirmKind) {
        if self.confirm.is_some() {
            return;
        }
        let (title, desc, cancel, discard, apply) = match kind {
            ConfirmKind::CloseTab(_) | ConfirmKind::Exit => (
                "Unsaved editing?",
                "You left text mid-edit. It isn’t in the document yet — save it, or discard it and close.",
                "Cancel",
                "Discard",
                "Save & close",
            ),
            ConfirmKind::Escape => (
                "How should Esc behave?",
                "You have unsaved changes in the editor. This choice is remembered.",
                "Cancel",
                "Discard changes",
                "Keep & apply",
            ),
        };
        self.confirm = Some(Confirm {
            kind,
            title: title.to_string(),
            desc: desc.to_string(),
            cancel: cancel.to_string(),
            discard: discard.to_string(),
            apply: apply.to_string(),
            focus: 0,
            hits: Vec::new(),
        });
    }

    /// The prompt: a scrim, a card with its title and description, and three
    /// buttons (the focused one accented). Fills the button hit rects.
    fn paint_confirm(&mut self, out: &mut Pixmap) {
        let Some((title, desc, cancel, discard, apply, focus)) = self
            .confirm
            .as_ref()
            .map(|c| {
                (
                    c.title.clone(),
                    c.desc.clone(),
                    c.cancel.clone(),
                    c.discard.clone(),
                    c.apply.clone(),
                    c.focus,
                )
            })
        else {
            return;
        };
        let s = self.scale;
        let theme = self.theme;
        let (w, h) = (self.width as f32, self.height as f32);
        let mut scrim = Paint::default();
        scrim.set_color_rgba8(0, 0, 0, 96);
        if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, w, h) {
            out.fill_rect(rect, &scrim, Transform::identity(), None);
        }
        let pad = 18.0 * s;
        let card_w = (440.0 * s).min(w - 32.0 * s);
        let title_size = BODY * 1.05 * s;
        let desc_size = BODY * 0.8 * s;
        let btn_size = BODY * 0.78 * s;
        let fg = color(theme.fg);
        let quote = color(theme.quote);
        let title_h = self
            .engine
            .text_layout(&title, card_w - 2.0 * pad, title_size, SANS, fg, &[], 1.4)
            .height();
        let desc_h = self
            .engine
            .text_layout(&desc, card_w - 2.0 * pad, desc_size, SANS, quote, &[], 1.4)
            .height();
        let btn_h = 28.0 * s;
        let labels = [cancel, discard, apply];
        let mut btn_ws = [0f32; 3];
        for k in 0..3 {
            let tw = self
                .engine
                .text_layout(&labels[k], 1.0e6, btn_size, SANS, fg, &[], 1.4)
                .width();
            btn_ws[k] = tw + 22.0 * s;
        }
        let gap = 8.0 * s;
        let btns_w: f32 = btn_ws.iter().sum::<f32>() + 2.0 * gap;
        let card_h = pad + title_h + 8.0 * s + desc_h + 16.0 * s + btn_h + pad;
        let card_x = (w - card_w) / 2.0;
        let card_y = ((h - card_h) / 2.0).max(self.top_inset + 8.0 * s);
        let Some(card) = tiny_skia::Rect::from_xywh(card_x, card_y, card_w, card_h) else {
            return;
        };
        if let Some(path) = rounded_rect_path(card, 10.0 * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        let _ = self.paint_line(
            out,
            &title,
            title_size,
            SANS,
            fg,
            card_x + pad,
            card_y + pad,
            card_w - 2.0 * pad,
        );
        let desc_y = card_y + pad + title_h + 8.0 * s;
        let _ = self.paint_line(
            out,
            &desc,
            desc_size,
            SANS,
            quote,
            card_x + pad,
            desc_y,
            card_w - 2.0 * pad,
        );
        let btn_y = card_y + card_h - pad - btn_h;
        let mut bx = card_x + card_w - pad - btns_w;
        let mut hits = Vec::new();
        for k in 0..3 {
            let bw = btn_ws[k];
            if let Some(rect) = tiny_skia::Rect::from_xywh(bx, btn_y, bw, btn_h) {
                if let Some(path) = rounded_rect_path(rect, 6.0 * s) {
                    let mut fill = Paint::default();
                    if k == focus {
                        let a = accent(theme);
                        fill.set_color_rgba8(a[0], a[1], a[2], 40);
                    } else {
                        fill.set_color_rgba8(theme.bg[0], theme.bg[1], theme.bg[2], 255);
                    }
                    out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                    let mut stroke = Paint::default();
                    let edge: [u8; 4] = if k == focus {
                        accent(theme)
                    } else {
                        [theme.border[0], theme.border[1], theme.border[2], 255]
                    };
                    stroke.set_color_rgba8(edge[0], edge[1], edge[2], 255);
                    let line = tiny_skia::Stroke { width: s, ..Default::default() };
                    out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
                }
                let tw = self
                    .engine
                    .text_layout(&labels[k], 1.0e6, btn_size, SANS, fg, &[], 1.4)
                    .width();
                let _ = self.paint_line(
                    out,
                    &labels[k],
                    btn_size,
                    SANS,
                    fg,
                    bx + (bw - tw) / 2.0,
                    btn_y + (btn_h - btn_size * 1.4) / 2.0,
                    bw,
                );
                hits.push((rect, k));
            }
            bx += bw + gap;
        }
        if let Some(c) = &mut self.confirm {
            c.hits = hits;
        }
    }
}

impl NativeView {
    /// Check the open text against the saved-document store. A match from the
    /// same file/URL is the same document (adopt its row id silently); a
    /// match from anywhere else is only an offer.
    pub fn check_similar(&mut self, store: &crate::db::Store) {
        if self.similar_dismissed || self.saved_id.is_some() || self.text.is_empty() {
            return;
        }
        let Ok(Some(m)) = store.find_similar(&self.text, &self.source) else {
            return;
        };
        if !m.source_ref.is_empty() && m.source_ref == self.source {
            self.adopt_saved(store, m.id);
            return;
        }
        self.similar = Some(SimilarOffer {
            id: m.id,
            title: m.title,
            exact: m.exact,
            updated_at: m.updated_at,
            open_rect: None,
            dismiss_rect: None,
        });
        // The banner reserves space above the document: re-lay out.
        self.laid = None;
    }

    /// Keep the new document: hide the offer for this tab.
    pub fn similar_dismiss(&mut self) {
        self.similar = None;
        self.similar_dismissed = true;
        self.laid = None;
    }

    /// Open the offered saved document in place of this tab's text.
    pub fn similar_open(&mut self, store: &crate::db::Store) -> bool {
        let Some(offer) = self.similar.take() else { return false };
        let Ok(Some(doc)) = store.open_document(offer.id) else { return false };
        self.set_document(&doc.text, doc.title.clone());
        self.base = if doc.base.is_empty() { None } else { Some(doc.base.clone()) };
        self.source = doc.source_ref.clone();
        self.similar_dismissed = true;
        self.adopt_saved(store, doc.id);
        true
    }

    /// A click on the similarity banner at (x, y), by the last paint's rects.
    pub fn similar_click(&mut self, x: f32, y: f32) -> SimilarHit {
        let inside = |r: Option<tiny_skia::Rect>| {
            r.is_some_and(|r| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
        };
        let Some(offer) = &self.similar else { return SimilarHit::None };
        if inside(offer.open_rect) {
            SimilarHit::Open
        } else if inside(offer.dismiss_rect) {
            SimilarHit::Dismiss
        } else {
            SimilarHit::None
        }
    }

    /// The vertical space the similarity banner reserves above the document
    /// (layout adds it to the top inset).
    fn banner_height(&self) -> f32 {
        if self.similar.is_some() {
            64.0 * self.scale
        } else {
            0.0
        }
    }

    /// The similarity banner at the top of the page: the sentence and the
    /// Open saved / Dismiss buttons. Fills their hit rects.
    fn paint_similar(&mut self, out: &mut Pixmap) {
        let Some(message) = self.similar.as_ref().map(|o| o.message()) else { return };
        let s = self.scale;
        let theme = self.theme;
        let (col_x, col_w) = self.page_column();
        let y = self.top_inset + 8.0 * s;
        let h = 48.0 * s;
        let Some(card) = tiny_skia::Rect::from_xywh(col_x, y, col_w, h) else { return };
        if let Some(path) = rounded_rect_path(card, 8.0 * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        let small = BODY * 0.78 * s;
        let fg = color(theme.fg);
        let quote = color(theme.quote);
        let btn_h = 26.0 * s;
        let btn_y = y + (h - btn_h) / 2.0;
        let open = "Open saved";
        let dismiss = "Dismiss";
        let ow = self.engine.text_layout(open, 1.0e6, small, SANS, fg, &[], 1.4).width() + 18.0 * s;
        let dw = self.engine.text_layout(dismiss, 1.0e6, small, SANS, fg, &[], 1.4).width() + 18.0 * s;
        let gap = 8.0 * s;
        let ox = col_x + col_w - 12.0 * s - ow;
        let dx = ox - gap - dw;
        let open_rect = tiny_skia::Rect::from_xywh(ox, btn_y, ow, btn_h);
        let dismiss_rect = tiny_skia::Rect::from_xywh(dx, btn_y, dw, btn_h);
        // Buttons: Open saved is primary, Dismiss plain.
        for (rect, label, primary) in [
            (open_rect, open, true),
            (dismiss_rect, dismiss, false),
        ] {
            let Some(rect) = rect else { continue };
            if let Some(path) = rounded_rect_path(rect, 5.0 * s) {
                let mut fill = Paint::default();
                if primary {
                    let a = accent(theme);
                    fill.set_color_rgba8(a[0], a[1], a[2], 255);
                } else {
                    fill.set_color_rgba8(theme.bg[0], theme.bg[1], theme.bg[2], 255);
                }
                out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                if !primary {
                    let mut stroke = Paint::default();
                    stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
                    let line = tiny_skia::Stroke { width: s, ..Default::default() };
                    out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
                }
            }
            let tw = self.engine.text_layout(label, 1.0e6, small, SANS, fg, &[], 1.4).width();
            let ink = if primary { color(self.theme.card) } else { fg };
            let _ = self.paint_line(
                out,
                label,
                small,
                SANS,
                ink,
                rect.x() + (rect.width() - tw) / 2.0,
                rect.y() + (rect.height() - small * 1.4) / 2.0,
                rect.width(),
            );
        }
        let _ = self.paint_line(
            out,
            &message,
            small,
            SANS,
            quote,
            col_x + 14.0 * s,
            y + (h - small * 1.4) / 2.0,
            (dx - (col_x + 14.0 * s) - 8.0 * s).max(20.0),
        );
        if let Some(o) = &mut self.similar {
            o.open_rect = open_rect;
            o.dismiss_rect = dismiss_rect;
        }
    }
}

impl Tabs {
    /// Ctrl+W / the tab close box: close now, or ask first when mid-edit.
    pub fn request_close_tab(&mut self, i: usize) -> KeyAction {
        if i == self.active() && self.has_uncommitted() {
            self.open_confirm(ConfirmKind::CloseTab(i));
        } else {
            self.close(i);
        }
        KeyAction::Redraw
    }

    /// A window-close request: exit now, or ask first when mid-edit.
    pub fn request_exit(&mut self) -> KeyAction {
        if self.has_uncommitted() {
            self.open_confirm(ConfirmKind::Exit);
            KeyAction::Redraw
        } else {
            KeyAction::Exit
        }
    }

    /// One key for the open confirmation: Tab/arrows move the focus, Enter
    /// activates it, Escape cancels.
    pub fn confirm_key(
        &mut self,
        physical: tao::keyboard::KeyCode,
        modifiers: tao::keyboard::ModifiersState,
    ) -> KeyAction {
        use tao::keyboard::KeyCode;
        let shift = modifiers.shift_key();
        match physical {
            KeyCode::Tab => self.confirm_focus(if shift { 2 } else { 1 }),
            KeyCode::ArrowLeft => self.confirm_focus(2),
            KeyCode::ArrowRight => self.confirm_focus(1),
            KeyCode::Escape => {
                self.confirm = None;
                KeyAction::Redraw
            }
            KeyCode::Enter => {
                let focus = self.confirm.as_ref().map(|c| c.focus).unwrap_or(0);
                self.confirm_choose(focus)
            }
            _ => KeyAction::Redraw,
        }
    }

    fn confirm_focus(&mut self, step: usize) -> KeyAction {
        if let Some(c) = &mut self.confirm {
            c.focus = (c.focus + step) % 3;
        }
        KeyAction::Redraw
    }

    /// A click on the prompt: a button activates, the scrim swallows.
    pub fn confirm_click(&mut self, x: f32, y: f32) -> KeyAction {
        let hit = self.confirm.as_ref().and_then(|c| {
            c.hits
                .iter()
                .find(|(r, _)| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
                .map(|(_, i)| *i)
        });
        match hit {
            Some(i) => self.confirm_choose(i),
            None => KeyAction::Redraw,
        }
    }

    /// Run the chosen button: 0 cancel, 1 discard, 2 apply.
    pub fn confirm_choose(&mut self, choice: usize) -> KeyAction {
        let Some(c) = self.confirm.take() else { return KeyAction::Redraw };
        if choice == 0 {
            return KeyAction::Redraw;
        }
        let apply = choice == 2;
        match c.kind {
            ConfirmKind::CloseTab(i) => {
                if apply && self.has_uncommitted() {
                    self.commit_edit();
                    return KeyAction::SaveAndCloseTab(i);
                }
                if !apply {
                    self.discard_edit();
                }
                self.close(i);
                KeyAction::Redraw
            }
            ConfirmKind::Exit => {
                if apply && self.has_uncommitted() {
                    self.commit_edit();
                    return KeyAction::SaveAndExit;
                }
                if !apply {
                    self.discard_edit();
                }
                KeyAction::Exit
            }
            ConfirmKind::Escape => {
                self.esc_action = Some(if apply { "apply" } else { "discard" }.to_string());
                self.prefs_dirty = true;
                if apply {
                    return if self.commit_edit() {
                        KeyAction::Save
                    } else {
                        KeyAction::Redraw
                    };
                }
                self.discard_edit();
                KeyAction::Redraw
            }
        }
    }
}

/// Why a cell is being committed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CellReason {
    /// Ctrl+Enter: apply and close.
    Apply,
    /// Shift+Enter: apply and open the next block.
    Next,
    /// Alt+Enter: apply and open a new-paragraph cell below.
    Insert,
    /// Ctrl+S: apply but keep the cell open.
    Stay,
}

/// Cell geometry, logical px: the bar above the source text and the padding
/// around it.
const CELL_BAR: f32 = 24.0;
const CELL_PAD: f32 = 8.0;
/// Cell source font size, logical px (the page's editor theme: 13px).
const CELL_FONT: f32 = 13.0;
/// Document-level undo cap (the page's `DOC_UNDO_MAX`).
const DOC_UNDO_MAX: usize = 200;
/// The cell's own undo history cap.
const CELL_UNDO_MAX: usize = 200;

/// Line start byte offsets of `text` (the page's `mdLineStarts`).
fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// The document's line separator: CRLF if present, CR-only if that is all
/// there is, else LF. An edit never silently rewrites a document's endings.
fn line_sep(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else if text.contains('\r') {
        "\r"
    } else {
        "\n"
    }
}

impl NativeView {
    /// Byte offset of char `chars` in `s` (the end for an over-long index).
    fn byte_of_char(s: &str, chars: usize) -> usize {
        s.char_indices().nth(chars).map_or(s.len(), |(i, _)| i)
    }

    /// The source range of top-level span `span` (line span -> byte range).
    pub fn span_range(&self, span: usize) -> Option<std::ops::Range<usize>> {
        let sp = self.document.spans.get(span)?;
        let starts = line_starts(&self.text);
        let start = *starts.get(sp.start_line)?;
        let end = starts.get(sp.end_line).copied().unwrap_or(self.text.len());
        (start <= end && end <= self.text.len()).then_some(start..end)
    }

    /// Turn edit mode on or off. Turning it on closes the annotation palette
    /// (one interaction mode at a time); turning it off commits the open cell.
    pub fn set_edit_mode(&mut self, on: bool) {
        if on {
            self.annotation_editor = None;
            self.edit_mode = true;
        } else {
            self.commit_cell(CellReason::Apply);
            self.edit_mode = false;
        }
    }

    /// Open span `span`'s source in a cell. False outside edit mode, with a
    /// cell already open, or for a span with no source range.
    pub fn open_cell(&mut self, span: usize) -> bool {
        if !self.edit_mode || self.cell.is_some() {
            return false;
        }
        let Some(range) = self.span_range(span) else { return false };
        self.cell = Some(EditCell {
            span,
            draft: self.text[range].to_string(),
            caret: 0,
            is_insert: false,
            select_all: false,
            history: Vec::new(),
            future: Vec::new(),
        });
        self.refresh_cell_shift();
        true
    }

    /// Open a virtual "new paragraph" cell after span `after` (at EOF when
    /// that span does not exist).
    pub fn open_insert_cell(&mut self, after: usize) -> bool {
        if !self.edit_mode || self.cell.is_some() {
            return false;
        }
        self.cell = Some(EditCell {
            span: after,
            draft: String::new(),
            caret: 0,
            is_insert: true,
            select_all: false,
            history: Vec::new(),
            future: Vec::new(),
        });
        self.refresh_cell_shift();
        true
    }

    /// Where the insert cell splices: the end of span `after`'s source.
    fn insert_at(&self, after: usize) -> usize {
        self.span_range(after).map_or(self.text.len(), |r| r.end)
    }

    /// The open text-editing surface: the block cell or the source view.
    fn edit_target(&mut self) -> Option<&mut EditCell> {
        if self.cell.is_some() {
            return self.cell.as_mut();
        }
        self.source_view.as_mut().map(|s| &mut s.cell)
    }

    /// After an edit: the block cell re-measures its layout space, the
    /// source view keeps its caret in sight.
    fn after_edit(&mut self) {
        if self.cell.is_some() {
            self.refresh_cell_shift();
        } else if self.source_view.is_some() {
            self.reveal_source_caret();
        }
    }

    /// A caret move only scrolls the source view (the cell's height is
    /// unchanged by it).
    fn after_caret_move(&mut self) {
        if self.source_view.is_some() {
            self.reveal_source_caret();
        }
    }

    /// Keep the editor's undo history: one snapshot per edit.
    fn cell_push_history(&mut self) {
        let Some(c) = self.edit_target() else { return };
        c.history.push((c.draft.clone(), c.caret));
        if c.history.len() > CELL_UNDO_MAX {
            c.history.remove(0);
        }
        c.future.clear();
    }

    /// Insert `text` at the caret (replacing a select-all first).
    pub fn cell_insert(&mut self, text: &str) {
        if self.edit_target().is_none() {
            return;
        }
        self.cell_push_history();
        {
            let c = self.edit_target().unwrap();
            if c.select_all {
                c.draft.clear();
                c.caret = 0;
                c.select_all = false;
            }
            let at = Self::byte_of_char(&c.draft, c.caret);
            c.draft.insert_str(at, text);
            c.caret += text.chars().count();
        }
        self.after_edit();
    }

    fn cell_backspace(&mut self) {
        let Some(c) = self.edit_target() else { return };
        if !c.select_all && c.caret == 0 {
            return;
        }
        self.cell_push_history();
        {
            let c = self.edit_target().unwrap();
            if c.select_all {
                c.draft.clear();
                c.caret = 0;
                c.select_all = false;
            } else {
                let start = Self::byte_of_char(&c.draft, c.caret - 1);
                let end = Self::byte_of_char(&c.draft, c.caret);
                c.draft.replace_range(start..end, "");
                c.caret -= 1;
            }
        }
        self.after_edit();
    }

    fn cell_delete(&mut self) {
        let Some(c) = self.edit_target() else { return };
        if c.select_all {
            self.cell_backspace();
            return;
        }
        let len = c.draft.chars().count();
        if c.caret >= len {
            return;
        }
        self.cell_push_history();
        {
            let c = self.edit_target().unwrap();
            let start = Self::byte_of_char(&c.draft, c.caret);
            let end = Self::byte_of_char(&c.draft, c.caret + 1);
            c.draft.replace_range(start..end, "");
        }
        self.after_edit();
    }

    fn cell_caret(&mut self, delta: i32) {
        let Some(c) = self.edit_target() else { return };
        let len = c.draft.chars().count();
        let next = (c.caret as i32 + delta).clamp(0, len as i32) as usize;
        c.caret = next;
        c.select_all = false;
        self.after_caret_move();
    }

    /// Up/down: move to the same column on the previous/next logical line.
    fn cell_line(&mut self, dir: i32) {
        let Some(c) = self.edit_target() else { return };
        let chars: Vec<char> = c.draft.chars().collect();
        let caret = c.caret.min(chars.len());
        let line_start = chars[..caret]
            .iter()
            .rposition(|&ch| ch == '\n')
            .map_or(0, |i| i + 1);
        let col = caret - line_start;
        let target = if dir < 0 {
            if line_start == 0 {
                0
            } else {
                let prev_start = chars[..line_start - 1]
                    .iter()
                    .rposition(|&ch| ch == '\n')
                    .map_or(0, |i| i + 1);
                prev_start + col.min(line_start - 1 - prev_start)
            }
        } else {
            let Some(nl) = chars[caret..].iter().position(|&ch| ch == '\n') else {
                return;
            };
            let next_start = caret + nl + 1;
            let next_end = chars[next_start..]
                .iter()
                .position(|&ch| ch == '\n')
                .map_or(chars.len(), |i| next_start + i);
            next_start + col.min(next_end - next_start)
        };
        let c = self.edit_target().unwrap();
        c.caret = target;
        c.select_all = false;
        self.after_caret_move();
    }

    /// Home/end: the logical line's bounds (Ctrl: the whole draft's).
    fn cell_home_end(&mut self, end: bool, whole: bool) {
        let Some(c) = self.edit_target() else { return };
        let chars: Vec<char> = c.draft.chars().collect();
        let caret = c.caret.min(chars.len());
        let target = if whole {
            if end { chars.len() } else { 0 }
        } else if end {
            // The logical line's end, before a CRLF's CR (the page's editor
            // treats CRLF as one line break).
            let line_end = chars[caret..]
                .iter()
                .position(|&ch| ch == '\n')
                .map_or(chars.len(), |i| caret + i);
            if line_end > caret && chars[line_end - 1] == '\r' {
                line_end - 1
            } else {
                line_end
            }
        } else {
            chars[..caret]
                .iter()
                .rposition(|&ch| ch == '\n')
                .map_or(0, |i| i + 1)
        };
        let c = self.edit_target().unwrap();
        c.caret = target;
        c.select_all = false;
        self.after_caret_move();
    }

    fn cell_undo(&mut self) {
        let Some(c) = self.edit_target() else { return };
        let Some((draft, caret)) = c.history.pop() else { return };
        c.future.push((c.draft.clone(), c.caret));
        c.draft = draft;
        c.caret = caret;
        c.select_all = false;
        self.after_edit();
    }

    fn cell_redo(&mut self) {
        let Some(c) = self.edit_target() else { return };
        let Some((draft, caret)) = c.future.pop() else { return };
        c.history.push((c.draft.clone(), c.caret));
        c.draft = draft;
        c.caret = caret;
        c.select_all = false;
        self.after_edit();
    }

    /* ------------------------- source view ------------------------- */

    /// Open the whole-document source editor (Ctrl+Shift+E). It works from
    /// reading view too; edit mode and the annotation palette close.
    pub fn open_source_view(&mut self) -> bool {
        if self.source_view.is_some() || self.home_active() {
            return false;
        }
        self.commit_cell(CellReason::Apply);
        self.edit_mode = false;
        self.annotation_editor = None;
        self.find = None;
        self.source_view = Some(SourceView {
            cell: EditCell {
                span: 0,
                draft: self.text.clone(),
                caret: 0,
                is_insert: false,
                select_all: false,
                history: Vec::new(),
                future: Vec::new(),
            },
            scroll: 0.0,
        });
        true
    }

    /// Apply the source view's draft as one whole-document patch and close
    /// it. Returns whether the document changed.
    pub fn apply_source_view(&mut self) -> bool {
        let Some(sv) = self.source_view.take() else { return false };
        let src = sv.cell.draft;
        if src == self.text {
            return false;
        }
        self.push_patch(Patch {
            offset: 0,
            removed: self.text.clone(),
            inserted: src.clone(),
        });
        self.replace_source(&src);
        true
    }

    /// Ctrl+S in the source view: apply the draft but keep editing (the same
    /// "stay" rule the block cell has).
    pub fn save_source_view(&mut self) -> bool {
        if self.source_view.is_none() {
            return false;
        }
        if let Some(sv) = &self.source_view {
            let src = sv.cell.draft.clone();
            if src != self.text {
                self.push_patch(Patch {
                    offset: 0,
                    removed: self.text.clone(),
                    inserted: src.clone(),
                });
                self.replace_source(&src);
            }
        }
        true
    }

    /// Scroll the source view by about a page (clamped to its content).
    fn source_scroll(&mut self, dir: i32) {
        let page = self.height as f32 * 0.9;
        let (_, lh) = self.cell_metrics();
        let lines = self.source_visual_lines().len().max(1) as f32;
        let max = (lines * lh - (self.height as f32 - self.top_inset)).max(0.0);
        if let Some(sv) = &mut self.source_view {
            sv.scroll = (sv.scroll + dir as f32 * page).clamp(0.0, max);
        }
    }

    /// Keep the source view's caret in sight (called after every edit).
    fn reveal_source_caret(&mut self) {
        let Some(caret) = self.source_view.as_ref().map(|s| s.cell.caret) else { return };
        let (_, lh) = self.cell_metrics();
        let lines = self.source_visual_lines();
        let mut i = lines.len().saturating_sub(1);
        for (n, (range, _)) in lines.iter().enumerate() {
            if caret >= range.start && caret <= range.end {
                i = n;
                break;
            }
        }
        let y = i as f32 * lh;
        let view_h = (self.height as f32 - self.top_inset - CELL_BAR * self.scale - 2.0 * CELL_PAD * self.scale)
            .max(lh);
        let Some(sv) = &mut self.source_view else { return };
        if y < sv.scroll {
            sv.scroll = y;
        } else if y + lh > sv.scroll + view_h {
            sv.scroll = y + lh - view_h;
        }
    }

    /// Click in the source view: place the caret.
    pub fn source_click(&mut self, x: f32, y: f32) {
        if self.source_view.is_none() {
            return;
        }
        let (size, lh) = self.cell_metrics();
        let lines = self.source_visual_lines();
        let s = self.scale;
        let text_x = (CELL_PAD + 8.0) * s;
        let sv_scroll = self.source_view.as_ref().map(|s| s.scroll).unwrap_or(0.0);
        let text_top = self.top_inset + CELL_BAR * s + CELL_PAD * s - sv_scroll;
        let Some(caret) =
            self.caret_from_point(&lines, text_x, text_top, lh, size, x, y)
        else {
            return;
        };
        if let Some(sv) = &mut self.source_view {
            sv.cell.caret = caret;
            sv.cell.select_all = false;
        }
        self.reveal_source_caret();
    }

    /// One key for the open source view. Ctrl+Shift+E is the single owner of
    /// the toggle (plain Ctrl+E does nothing underneath it).
    fn source_key(
        &mut self,
        key: &tao::keyboard::Key<'_>,
        physical: tao::keyboard::KeyCode,
        modifiers: tao::keyboard::ModifiersState,
    ) -> KeyAction {
        use tao::keyboard::{Key, KeyCode};
        let ctrl = (modifiers.control_key() || modifiers.super_key()) && !modifiers.alt_key();
        if ctrl {
            match key {
                Key::Enter => {
                    return if self.apply_source_view() {
                        KeyAction::Save
                    } else {
                        KeyAction::Redraw
                    };
                }
                Key::Character(c) if c.eq_ignore_ascii_case("e") => {
                    if modifiers.shift_key() {
                        return if self.apply_source_view() {
                            KeyAction::Save
                        } else {
                            KeyAction::Redraw
                        };
                    }
                    return KeyAction::Redraw;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("s") => {
                    self.save_source_view();
                    return KeyAction::Save;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("a") => {
                    if let Some(sv) = &mut self.source_view {
                        sv.cell.select_all = true;
                    }
                    return KeyAction::Redraw;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("v") => return KeyAction::Paste,
                Key::Character(c) if c.eq_ignore_ascii_case("z") && !modifiers.shift_key() => {
                    self.cell_undo();
                    return KeyAction::Redraw;
                }
                Key::Character(c)
                    if c.eq_ignore_ascii_case("y")
                        || (modifiers.shift_key() && c.eq_ignore_ascii_case("z")) =>
                {
                    self.cell_redo();
                    return KeyAction::Redraw;
                }
                _ => return KeyAction::Ignored,
            }
        }
        match physical {
            KeyCode::Escape => return self.escape_edit(),
            KeyCode::Backspace => self.cell_backspace(),
            KeyCode::Delete => self.cell_delete(),
            KeyCode::ArrowLeft => self.cell_caret(-1),
            KeyCode::ArrowRight => self.cell_caret(1),
            KeyCode::ArrowUp => self.cell_line(-1),
            KeyCode::ArrowDown => self.cell_line(1),
            KeyCode::Home => self.cell_home_end(false, ctrl),
            KeyCode::End => self.cell_home_end(true, ctrl),
            KeyCode::Enter => self.cell_insert("\n"),
            KeyCode::Tab => self.cell_insert("    "),
            KeyCode::PageUp => self.source_scroll(-1),
            KeyCode::PageDown => self.source_scroll(1),
            _ => {
                if let Key::Character(c) = key {
                    self.cell_insert(c);
                }
            }
        }
        KeyAction::Redraw
    }

    /// The whole-document source editor: a card under the tab strip with a
    /// bar and the wrapped source, scrolled to the caret.
    fn paint_source_view(&mut self, out: &mut Pixmap) {
        if self.source_view.is_none() {
            return;
        }
        let s = self.scale;
        let theme = self.theme;
        let (w, h) = (self.width as f32, self.height as f32);
        let top = self.top_inset;
        let mut fill = Paint::default();
        fill.set_color_rgba8(theme.bg[0], theme.bg[1], theme.bg[2], 255);
        if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, top, w, h - top) {
            out.fill_rect(rect, &fill, Transform::identity(), None);
        }
        let bar_h = CELL_BAR * s;
        let mut rule = Paint::default();
        rule.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
        if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, top, w, s) {
            out.fill_rect(rect, &rule, Transform::identity(), None);
        }
        let fg = color(theme.fg);
        let quote = color(theme.quote);
        let small = BODY * 0.65 * s;
        let name = self.name.clone();
        let label = format!("Editing {name} as raw markdown");
        let _ = self.paint_line(out, &label, small, SANS, fg, 16.0 * s, top + 6.0 * s, w - 32.0 * s);
        let hint = "Ctrl+Enter or Ctrl+Shift+E to apply";
        let hint_w = self.engine.text_layout(hint, 1.0e6, small, SANS, quote, &[], 1.4).width();
        if hint_w + 32.0 * s < w {
            let _ = self.paint_line(
                out,
                hint,
                small,
                SANS,
                quote,
                w - hint_w - 16.0 * s,
                top + 6.0 * s,
                hint_w + 2.0,
            );
        }
        let (size, lh) = self.cell_metrics();
        let lines = self.source_visual_lines();
        let text_x = (CELL_PAD + 8.0) * s;
        let text_top = top + bar_h + CELL_PAD * s;
        let sv_scroll = self.source_view.as_ref().map(|sv| sv.scroll).unwrap_or(0.0);
        for (i, (_, text)) in lines.iter().enumerate() {
            let y = text_top + i as f32 * lh - sv_scroll;
            if y + lh < top + bar_h || y > h {
                continue;
            }
            let _ = self.paint_line(out, text, size, MONO, fg, text_x, y, w - 2.0 * text_x);
        }
        let caret = self.source_view.as_ref().map(|sv| sv.cell.caret).unwrap_or(0);
        if let Some((x, y)) = self.caret_point(
            caret,
            &lines,
            text_x,
            text_top - sv_scroll,
            lh,
            size,
            w - text_x,
        ) {
            if let Some(rect) = tiny_skia::Rect::from_xywh(x, y, 1.5 * s, lh) {
                let mut paint = Paint::default();
                let accent = accent(theme);
                paint.set_color_rgba8(accent[0], accent[1], accent[2], 255);
                out.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
    }

    /// One patch step: push it (capped) and drop the redo branch.
    fn push_patch(&mut self, p: Patch) {        self.undo.push(p);
        if self.undo.len() > DOC_UNDO_MAX {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Undo the last committed edit. Refuses (like the page) when the
    /// document drifted since the patch: never guess.
    pub fn doc_undo(&mut self) -> bool {
        let Some(p) = self.undo.pop() else { return false };
        if self.text.get(p.offset..p.offset + p.inserted.len()) != Some(p.inserted.as_str()) {
            self.undo.push(p);
            return false;
        }
        let text = format!(
            "{}{}{}",
            &self.text[..p.offset],
            p.removed,
            &self.text[p.offset + p.inserted.len()..]
        );
        self.redo.push(p);
        self.revert_cell_shift();
        self.cell = None;
        self.replace_source(&text);
        true
    }

    /// Redo the last undone edit, refusing on drift.
    pub fn doc_redo(&mut self) -> bool {
        let Some(p) = self.redo.pop() else { return false };
        if self.text.get(p.offset..p.offset + p.removed.len()) != Some(p.removed.as_str()) {
            self.redo.push(p);
            return false;
        }
        let text = format!(
            "{}{}{}",
            &self.text[..p.offset],
            p.inserted,
            &self.text[p.offset + p.removed.len()..]
        );
        self.undo.push(p);
        self.revert_cell_shift();
        self.cell = None;
        self.replace_source(&text);
        true
    }

    /// Commit the open cell: splice its draft into the source (recording one
    /// undo patch), then close it - reopening the next block or an insert cell
    /// for Shift+Enter / Alt+Enter. Returns whether the document changed.
    pub fn commit_cell(&mut self, reason: CellReason) -> bool {
        let Some(cell) = self.cell.clone() else { return false };
        let sep = line_sep(&self.text);
        let mut changed = false;
        let keep = if cell.is_insert { !cell.draft.trim().is_empty() } else { true };
        if keep {
            let patch = if cell.is_insert {
                let at = self.insert_at(cell.span);
                let body = cell.draft.trim_matches(['\r', '\n']);
                let before = &self.text[..at];
                let lead: String = if before.is_empty()
                    || before.ends_with(&format!("{sep}{sep}"))
                {
                    String::new()
                } else if before.ends_with(sep) {
                    // One separator already ends the line: the paragraph
                    // follows it directly.
                    sep.to_string()
                } else {
                    // A new paragraph at EOF must start its own paragraph:
                    // a single separator after a block without a trailing
                    // newline is a soft break.
                    format!("{sep}{sep}")
                };
                Patch {
                    offset: at,
                    removed: String::new(),
                    inserted: format!("{lead}{body}{sep}"),
                }
            } else {
                match self.span_range(cell.span) {
                    Some(range) => Patch {
                        offset: range.start,
                        removed: self.text[range].to_string(),
                        inserted: cell.draft.clone(),
                    },
                    None => Patch {
                        offset: 0,
                        removed: String::new(),
                        inserted: String::new(),
                    },
                }
            };
            changed = patch.removed != patch.inserted;
            if changed {
                self.revert_cell_shift();
                let text = format!(
                    "{}{}{}",
                    &self.text[..patch.offset],
                    patch.inserted,
                    &self.text[patch.offset + patch.removed.len()..]
                );
                self.push_patch(patch);
                self.replace_source(&text);
                if reason == CellReason::Stay {
                    // It is a real block now: a second Ctrl+S must edit it,
                    // not duplicate it. The caret survives.
                    let caret = cell.caret;
                    self.cell = None;
                    if self.open_cell(cell.span) {
                        if let Some(c) = &mut self.cell {
                            c.caret = caret.min(c.draft.chars().count());
                        }
                    }
                    return true;
                }
            }
        }
        self.revert_cell_shift();
        if reason == CellReason::Stay {
            // Ctrl+S never closes the editor: an unchanged save keeps it.
            return changed;
        }
        self.cell = None;
        match reason {
            CellReason::Next => {
                self.open_cell(cell.span + 1);
            }
            CellReason::Insert => {
                self.open_insert_cell(cell.span);
            }
            _ => {}
        }
        changed
    }

    /// One key for the open cell. Returns Ignored only for chords the window
    /// shortcuts should still see (Ctrl+E is handled before the cell).
    fn cell_key(
        &mut self,
        key: &tao::keyboard::Key<'_>,
        physical: tao::keyboard::KeyCode,
        modifiers: tao::keyboard::ModifiersState,
    ) -> KeyAction {
        use tao::keyboard::{Key, KeyCode};
        let ctrl = (modifiers.control_key() || modifiers.super_key()) && !modifiers.alt_key();
        if modifiers.shift_key() && matches!(key, Key::Enter) {
            return if self.commit_cell(CellReason::Next) { KeyAction::Save } else { KeyAction::Redraw };
        }
        if modifiers.alt_key() && matches!(key, Key::Enter) {
            return if self.commit_cell(CellReason::Insert) { KeyAction::Save } else { KeyAction::Redraw };
        }
        if ctrl && matches!(key, Key::Enter) {
            return if self.commit_cell(CellReason::Apply) { KeyAction::Save } else { KeyAction::Redraw };
        }
        if ctrl {
            match key {
                Key::Character(c) if c.eq_ignore_ascii_case("a") => {
                    if let Some(cell) = &mut self.cell {
                        cell.select_all = true;
                    }
                    return KeyAction::Redraw;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("v") => return KeyAction::Paste,
                Key::Character(c) if c.eq_ignore_ascii_case("s") => {
                    // Save what is on screen; the editor never closes.
                    self.commit_cell(CellReason::Stay);
                    return KeyAction::Save;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("z") && !modifiers.shift_key() => {
                    self.cell_undo();
                    return KeyAction::Redraw;
                }
                Key::Character(c)
                    if c.eq_ignore_ascii_case("y")
                        || (modifiers.shift_key() && c.eq_ignore_ascii_case("z")) =>
                {
                    self.cell_redo();
                    return KeyAction::Redraw;
                }
                _ => return KeyAction::Ignored,
            }
        }
        match physical {
            KeyCode::Escape => return self.escape_edit(),
            KeyCode::Backspace => self.cell_backspace(),
            KeyCode::Delete => self.cell_delete(),
            KeyCode::ArrowLeft => self.cell_caret(-1),
            KeyCode::ArrowRight => self.cell_caret(1),
            KeyCode::ArrowUp => self.cell_line(-1),
            KeyCode::ArrowDown => self.cell_line(1),
            KeyCode::Home => self.cell_home_end(false, ctrl),
            KeyCode::End => self.cell_home_end(true, ctrl),
            KeyCode::Enter => self.cell_insert("\n"),
            KeyCode::Tab => self.cell_insert("    "),
            _ => {
                if let Key::Character(c) = key {
                    self.cell_insert(c);
                }
            }
        }
        KeyAction::Redraw
    }

    /* ------------------------- cell geometry ------------------------- */

    /// (font size, line height) of the cell source text, physical px.
    fn cell_metrics(&mut self) -> (f32, f32) {
        let size = CELL_FONT * self.text_scale();
        let brush = color(self.theme.fg);
        let h = self.engine.text_layout("M", 1.0e6, size, MONO, brush, &[], 1.4).height();
        (size, h.max(size))
    }

    /// The page column's left edge and width (mirrors `layout`).
    fn page_column(&self) -> (f32, f32) {
        let s = self.scale;
        let page = (self.read_width * s).min(self.width as f32);
        let pad_x = PAGE_PAD_X * s;
        let center = ((self.width as f32 - page) / 2.0).max(0.0);
        (center + pad_x, (page - pad_x * 2.0).max(80.0 * s))
    }

    /// The scale text is laid out at: the DPI scale times the font zoom. Box
    /// metrics (page padding, margins) stay at the DPI scale, because the
    /// page's zoom multiplies font sizes only.
    fn text_scale(&self) -> f32 {
        self.scale * self.font_scale
    }

    /// Apply a prefs.json object (the page's keys): theme, fontScale,
    /// readWidth. Out-of-range values are ignored, like the page. Returns
    /// whether anything was applied.
    pub fn apply_prefs_json(&mut self, json: &str) -> bool {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
            return false;
        };
        let mut touched = false;
        match v.get("theme").and_then(|t| t.as_str()) {
            Some("dark") => {
                self.dark = true;
                touched = true;
            }
            Some("light") => {
                self.dark = false;
                touched = true;
            }
            _ => {}
        }
        if let Some(n) = v.get("fontScale").and_then(|n| n.as_f64()) {
            if (0.6..=2.2).contains(&n) {
                self.font_scale = n as f32;
                touched = true;
            }
        }
        if let Some(n) = v.get("readWidth").and_then(|n| n.as_f64()) {
            if (620.0..=1180.0).contains(&n) {
                self.read_width = n as f32;
                touched = true;
            }
        }
        if let Some(p) = v.get("tocPos").and_then(|t| t.as_str()) {
            let pos = match p {
                "left" => Some(TocPos::Left),
                "right" => Some(TocPos::Right),
                "center" => Some(TocPos::Center),
                _ => None,
            };
            if let Some(pos) = pos {
                self.toc.pos = pos;
                touched = true;
            }
        }
        if let Some(ea) = v.get("escAction").and_then(|x| x.as_str()) {
            if ea == "apply" || ea == "discard" {
                self.esc_action = Some(ea.to_string());
            }
        }
        if touched {
            self.apply_display();
        }
        touched
    }

    /// The display settings as a prefs.json object (the keys this UI owns).
    pub fn prefs_json(&self) -> String {
        let mut v = serde_json::json!({
            "theme": if self.dark { "dark" } else { "light" },
            "fontScale": self.font_scale,
            "readWidth": self.read_width,
            "tocPos": self.toc.pos.name(),
        });
        if let Some(ea) = &self.esc_action {
            v["escAction"] = serde_json::json!(ea);
        }
        v.to_string()
    }

    /// Set the font zoom, clamped to the page's range and rounded to tenths.
    pub fn set_font_scale(&mut self, v: f32) -> bool {
        let v = (v.clamp(0.6, 2.2) * 10.0).round() / 10.0;
        if (v - self.font_scale).abs() < 1.0e-4 {
            return false;
        }
        self.font_scale = v;
        self.apply_display();
        true
    }

    /// Set the reading width, clamped to the page's range.
    pub fn set_read_width(&mut self, v: f32) -> bool {
        let v = v.clamp(620.0, 1180.0);
        if (v - self.read_width).abs() < 1.0e-4 {
            return false;
        }
        self.read_width = v;
        self.apply_display();
        true
    }

    pub fn zoom_by(&mut self, delta: f32) -> bool {
        self.set_font_scale(self.font_scale + delta)
    }

    pub fn width_by(&mut self, delta: f32) -> bool {
        self.set_read_width(self.read_width + delta)
    }

    pub fn toggle_theme(&mut self) {
        self.dark = !self.dark;
        self.apply_display();
    }

    /// Rebuild everything that depends on the display settings.
    fn apply_display(&mut self) {
        self.theme = if self.dark { Theme::dark() } else { Theme::light() };
        self.laid = None;
        // An open cell lives in the laid-out document: re-measure its space
        // against the new layout.
        if self.cell.is_some() {
            self.refresh_cell_shift();
        }
    }

    fn cell_text_width(&self) -> f32 {
        (self.page_column().1 - 2.0 * CELL_PAD * self.scale).max(40.0)
    }

    /// The wrapped visual lines of `draft`: char range in the draft and the
    /// segment text, one entry per painted line.
    fn visual_lines_of(
        &mut self,
        draft: &str,
        wrap: f32,
        size: f32,
    ) -> Vec<(std::ops::Range<usize>, String)> {
        let brush = color(self.theme.fg);
        let mut out = Vec::new();
        let mut base = 0usize;
        for line in draft.split('\n') {
            // A CRLF's CR belongs to the line break, not the text: it is not
            // painted (and the caret clamps to the line end).
            let clean = line.strip_suffix('\r').unwrap_or(line);
            let layout = self.engine.text_layout(clean, wrap, size, MONO, brush, &[], 1.4);
            let mut any = false;
            for l in layout.lines() {
                let r = l.text_range();
                let start = base + clean[..r.start].chars().count();
                let end = base + clean[..r.end].chars().count();
                out.push((start..end, clean[r.start..r.end].to_string()));
                any = true;
            }
            if !any {
                out.push((base..base, String::new()));
            }
            base += line.chars().count() + 1;
        }
        out
    }

    /// The cell draft's visual lines.
    fn cell_visual_lines(&mut self) -> Vec<(std::ops::Range<usize>, String)> {
        let wrap = self.cell_text_width();
        let size = CELL_FONT * self.scale;
        let Some(draft) = self.cell.as_ref().map(|c| c.draft.clone()) else {
            return Vec::new();
        };
        self.visual_lines_of(&draft, wrap, size)
    }

    /// The source view's wrap width: the window minus its padding.
    fn source_text_width(&self) -> f32 {
        (self.width as f32 - 2.0 * (CELL_PAD + 8.0) * self.scale).max(120.0)
    }

    /// The source view draft's visual lines.
    fn source_visual_lines(&mut self) -> Vec<(std::ops::Range<usize>, String)> {
        let wrap = self.source_text_width();
        let size = CELL_FONT * self.scale;
        let Some(draft) = self.source_view.as_ref().map(|s| s.cell.draft.clone()) else {
            return Vec::new();
        };
        self.visual_lines_of(&draft, wrap, size)
    }

    fn cell_height(&mut self) -> f32 {
        let s = self.scale;
        let lines = self.cell_visual_lines().len().max(1);
        let (_, lh) = self.cell_metrics();
        CELL_BAR * s + CELL_PAD * s + lines as f32 * lh + CELL_PAD * s
    }

    /// The cell's top edge and the height of the block it covers (content y).
    fn cell_anchor(&self, cell: &EditCell) -> Option<(f32, f32)> {
        let laid = self.laid.as_ref()?;
        let block = laid.blocks.iter().find(|b| b.index == cell.span)?;
        if cell.is_insert {
            Some((block.y1 + 4.0 * self.scale, 0.0))
        } else {
            Some((block.y0, block.y1 - block.y0))
        }
    }

    /// The card's height and the height of the block it covers: the source
    /// editor's height, never less than the block (the rendered block must be
    /// fully hidden while its cell is open).
    fn cell_card_height(&mut self, cell: &EditCell) -> Option<(f32, f32)> {
        let h = self.cell_height();
        let (_, block_h) = self.cell_anchor(cell)?;
        Some((h.max(block_h), block_h))
    }

    /// The cell card in content coordinates (before scrolling).
    fn cell_rect(&mut self) -> Option<tiny_skia::Rect> {
        let cell = self.cell.clone()?;
        let (h, _) = self.cell_card_height(&cell)?;
        let (x, w) = self.page_column();
        let (y, _) = self.cell_anchor(&cell)?;
        tiny_skia::Rect::from_xywh(x, y, w, h)
    }

    /// Translate every layout item and block after `after_block` down by
    /// `delta`. Attribution is by block membership (the last block starting at
    /// or above an item), never a raw y cut: boundary items cannot leak.
    fn shift_layout(&mut self, after_block: usize, delta: f32) {
        if delta.abs() < 0.01 {
            return;
        }
        let Some(laid) = &mut self.laid else { return };
        let starts: Vec<f32> = laid.blocks.iter().map(|b| b.y0).collect();
        let block_of = |y: f32| -> Option<usize> {
            let k = starts.partition_point(|&y0| y0 <= y + 0.01);
            (k > 0).then_some(k - 1)
        };
        for item in &mut laid.items {
            match item {
                Placed::Text(t) if block_of(t.y).is_some_and(|b| b > after_block) => t.y += delta,
                Placed::Rect(r) if block_of(r.y).is_some_and(|b| b > after_block) => r.y += delta,
                Placed::Image(i) if block_of(i.y).is_some_and(|b| b > after_block) => i.y += delta,
                Placed::IndexOnly(i) if block_of(i.y).is_some_and(|b| b > after_block) => {
                    i.y += delta;
                }
                Placed::Line(l) if block_of(l.y1).is_some_and(|b| b > after_block) => {
                    l.y1 += delta;
                    l.y2 += delta;
                }
                _ => {}
            }
        }
        for b in &mut laid.blocks {
            if b.index > after_block {
                b.y0 += delta;
                b.y1 += delta;
            }
        }
        laid.height += delta;
        self.content_height = (self.content_height + delta).max(0.0);
    }

    /// Undo the shift the open cell applied (only if the layout it was
    /// applied to is still the cached one).
    fn revert_cell_shift(&mut self) {
        if self.cell_shift != 0.0 && self.laid_gen == self.cell_shift_gen {
            if let Some(span) = self.cell.as_ref().map(|c| c.span) {
                self.shift_layout(span, -self.cell_shift);
            }
        }
        self.cell_shift = 0.0;
    }

    /// Recompute the vertical space the open cell occupies: undo the last
    /// shift, measure the cell, apply the difference. The layout is only
    /// translated, so closing the cell restores it exactly.
    fn refresh_cell_shift(&mut self) {
        self.revert_cell_shift();
        self.layout();
        let Some(cell) = self.cell.clone() else { return };
        let Some((h, block_h)) = self.cell_card_height(&cell) else { return };
        let delta = h - block_h;
        self.shift_layout(cell.span, delta);
        self.cell_shift = delta;
        self.cell_shift_gen = self.laid_gen;
        // The cell can grow past the window: keep it in view.
        if let Some(card) = self.cell_rect() {
            let window = self.height as f32;
            let max = (self.content_height - window).max(0.0);
            if card.bottom() > self.scroll + window {
                self.scroll = (card.bottom() - window + 8.0 * self.scale).clamp(0.0, max);
            } else if card.top() < self.scroll {
                self.scroll = card.top().clamp(0.0, max);
            }
        }
    }

    /// The top-level block at content y (the nearest block in a margin).
    pub fn block_at(&self, y: f32) -> Option<usize> {
        let laid = self.laid.as_ref()?;
        if let Some(b) = laid.blocks.iter().find(|b| y >= b.y0 && y < b.y1) {
            return Some(b.index);
        }
        laid.blocks
            .iter()
            .min_by(|a, b| {
                let da = (y - (a.y0 + a.y1) / 2.0).abs();
                let db = (y - (b.y0 + b.y1) / 2.0).abs();
                da.total_cmp(&db)
            })
            .map(|b| b.index)
    }

    /// A click in edit mode: place the cell caret, or commit the cell and
    /// open the clicked block. False when there is no block to open.
    pub fn edit_click(&mut self, x: f32, y: f32) -> bool {
        if !self.edit_mode || self.home_active() {
            return false;
        }
        let content_y = y + self.scroll;
        if self.cell.is_some() {
            if let Some(rect) = self.cell_rect() {
                let inside = x >= rect.left()
                    && x <= rect.right()
                    && content_y >= rect.top()
                    && content_y <= rect.bottom();
                if inside {
                    self.cell_place_caret(x, content_y);
                    return true;
                }
            }
            self.commit_cell(CellReason::Apply);
        }
        match self.block_at(content_y) {
            Some(span) => self.open_cell(span),
            None => false,
        }
    }

    /// The nearest char offset to (x, y) within wrapped `lines`, whose first
    /// painted line starts at `text_top` and whose text starts at `text_x`.
    fn caret_from_point(
        &mut self,
        lines: &[(std::ops::Range<usize>, String)],
        text_x: f32,
        text_top: f32,
        lh: f32,
        size: f32,
        x: f32,
        y: f32,
    ) -> Option<usize> {
        if lines.is_empty() {
            return None;
        }
        let i = (((y - text_top) / lh).floor().max(0.0) as usize).min(lines.len() - 1);
        let (range, text) = lines[i].clone();
        let target = x - text_x;
        let brush = color(self.theme.fg);
        let mut width = |n: usize| {
            let prefix = &text[..Self::byte_of_char(&text, n)];
            self.engine.text_layout(prefix, 1.0e6, size, MONO, brush, &[], 1.4).width()
        };
        // Monotone prefix widths: binary search the last boundary at or
        // before the click, then pick the nearer of it and the next.
        let total = text.chars().count();
        let (mut lo, mut hi) = (0usize, total);
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            if width(mid) <= target {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let best = if lo < total && (width(lo + 1) - target).abs() < (width(lo) - target).abs() {
            lo + 1
        } else {
            lo
        };
        Some(range.start + best)
    }

    /// The caret's (x, y) in paint coordinates for wrapped `lines`.
    fn caret_point(
        &mut self,
        caret: usize,
        lines: &[(std::ops::Range<usize>, String)],
        text_x: f32,
        text_top: f32,
        lh: f32,
        size: f32,
        right: f32,
    ) -> Option<(f32, f32)> {
        if lines.is_empty() {
            return None;
        }
        let mut i = lines.len() - 1;
        for (n, (range, _)) in lines.iter().enumerate() {
            if caret >= range.start && caret <= range.end {
                i = n;
                break;
            }
        }
        let (range, text) = &lines[i];
        let local = caret.saturating_sub(range.start).min(text.chars().count());
        let prefix = &text[..Self::byte_of_char(text, local)];
        let brush = color(self.theme.fg);
        let w = self.engine.text_layout(prefix, 1.0e6, size, MONO, brush, &[], 1.4).width();
        let x = (text_x + w).min(right - 2.0 * self.scale);
        Some((x, text_top + i as f32 * lh))
    }

    /// Put the cell caret at the nearest character boundary to (x, y).
    fn cell_place_caret(&mut self, x: f32, y: f32) {
        let Some(rect) = self.cell_rect() else { return };
        let (col_x, _) = self.page_column();
        let pad = CELL_PAD * self.scale;
        let size = CELL_FONT * self.scale;
        let (_, lh) = self.cell_metrics();
        let lines = self.cell_visual_lines();
        let text_top = rect.top() + CELL_BAR * self.scale + pad;
        let Some(caret) =
            self.caret_from_point(&lines, col_x + pad, text_top, lh, size, x, y)
        else {
            return;
        };
        if let Some(c) = &mut self.cell {
            c.caret = caret;
            c.select_all = false;
        }
    }

    /// The cell caret's (x, y) in paint coordinates.
    fn cell_caret_point(
        &mut self,
        lines: &[(std::ops::Range<usize>, String)],
        card: tiny_skia::Rect,
    ) -> Option<(f32, f32)> {
        let caret = self.cell.as_ref()?.caret;
        let s = self.scale;
        let (size, lh) = self.cell_metrics();
        self.caret_point(
            caret,
            lines,
            card.x() + CELL_PAD * s,
            card.y() + CELL_BAR * s + CELL_PAD * s,
            lh,
            size,
            card.right(),
        )
    }

    /// The block cell: bar, source text (wrapped) and caret, painted over
    /// the block it edits (the block stays laid out underneath, covered).
    fn paint_cell(&mut self, out: &mut Pixmap) {
        let Some(card_content) = self.cell_rect() else { return };
        let scroll = self.scroll;
        let Some(card) = tiny_skia::Rect::from_xywh(
            card_content.x(),
            card_content.y() - scroll,
            card_content.width(),
            card_content.height(),
        ) else {
            return;
        };
        let s = self.scale;
        let theme = self.theme;
        let lines = self.cell_visual_lines();
        let (_, lh) = self.cell_metrics();
        // The card.
        if let Some(path) = rounded_rect_path(card, 6.0 * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        // The bar: the block kind and the key hints.
        if let Some(bar) = tiny_skia::Rect::from_xywh(card.x(), card.y(), card.width(), CELL_BAR * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.bg[0], theme.bg[1], theme.bg[2], 255);
            out.fill_rect(bar, &fill, Transform::identity(), None);
        }
        let fg = color(theme.fg);
        let quote = color(theme.quote);
        let small = BODY * 0.65 * s;
        let cell = self.cell.clone();
        let Some(cell) = cell else { return };
        let label = if cell.is_insert {
            "new paragraph".to_string()
        } else {
            let kind = self.document.spans.get(cell.span).map(|sp| sp.kind).unwrap_or("block");
            format!("{kind} · editing source")
        };
        let _ = self.paint_line(
            out,
            &label,
            small,
            SANS,
            fg,
            card.x() + 8.0 * s,
            card.y() + 5.0 * s,
            card.width() - 16.0 * s,
        );
        let hint = if cell.is_insert {
            "Shift+Enter create · Ctrl+Enter apply & close"
        } else {
            "Shift+Enter next · Alt+Enter insert · Ctrl+Enter apply"
        };
        let hint_w = self.engine.text_layout(hint, 1.0e6, small, SANS, quote, &[], 1.4).width();
        if hint_w + 16.0 * s < card.width() {
            let _ = self.paint_line(
                out,
                hint,
                small,
                SANS,
                quote,
                card.x() + card.width() - hint_w - 8.0 * s,
                card.y() + 5.0 * s,
                hint_w + 2.0,
            );
        }
        // The source text, one wrapped line at a time.
        let text_x = card.x() + CELL_PAD * s;
        let text_top = card.y() + CELL_BAR * s + CELL_PAD * s;
        let size = CELL_FONT * s;
        for (i, (_, text)) in lines.iter().enumerate() {
            let _ = self.paint_line(
                out,
                text,
                size,
                MONO,
                fg,
                text_x,
                text_top + i as f32 * lh,
                card.width() - 2.0 * CELL_PAD * s,
            );
        }
        // A select-all band behind the text, then the caret.
        if cell.select_all {
            if let Some(sel) = tiny_skia::Rect::from_xywh(
                text_x,
                text_top,
                card.width() - 2.0 * CELL_PAD * s,
                lines.len() as f32 * lh,
            ) {
                let mut paint = Paint::default();
                let c = theme.selection_color();
                paint.set_color_rgba8(c[0], c[1], c[2], c[3]);
                out.fill_rect(sel, &paint, Transform::identity(), None);
            }
        }
        if let Some((x, y)) = self.cell_caret_point(&lines, card) {
            if let Some(caret) = tiny_skia::Rect::from_xywh(x, y, 1.5 * s, lh) {
                let mut paint = Paint::default();
                let accent = accent(theme);
                paint.set_color_rgba8(accent[0], accent[1], accent[2], 255);
                out.fill_rect(caret, &paint, Transform::identity(), None);
            }
        }
    }
}

/// The empty tab's home screen: the welcome text, saved-document search and
/// its results (the page's `.empty` panel). Rows load from the store; the
/// painting fills the hit rects the click handler reads.
#[derive(Default)]
pub struct Home {
    pub query: String,
    /// Caret in the query, in chars.
    pub caret: usize,
    /// The search field has keyboard focus.
    pub focused: bool,
    pub rows: Vec<HomeRow>,
    /// The last load's error, if the store failed.
    pub error: Option<String>,
    pub search_rect: Option<tiny_skia::Rect>,
    pub browse_rect: Option<tiny_skia::Rect>,
}

impl Home {
    /// Load the rows for the current query: the most recent documents when it
    /// is empty, search hits otherwise (the page's limits: 8 and 20).
    pub fn load(&mut self, store: &crate::db::Store) -> Result<(), String> {
        let query = self.query.trim().to_string();
        let row = |id, title: String, meta, snippet| HomeRow {
            id,
            title: if title.is_empty() { "untitled".to_string() } else { title },
            meta,
            snippet,
            rect: None,
            delete_rect: None,
            armed_at: None,
        };
        let loaded = if query.is_empty() {
            store.recent(8).map(|docs| {
                docs.into_iter()
                    .map(|d| row(d.id, d.title, rel_time(d.updated_at), d.preview))
                    .collect()
            })
        } else {
            store.search(&query, 20).map(|hits| {
                hits.into_iter()
                    .map(|h| row(h.id, h.title, rel_time(h.updated_at), h.snippet))
                    .collect()
            })
        };
        match loaded {
            Ok(rows) => {
                self.rows = rows;
                self.error = None;
                Ok(())
            }
            Err(e) => {
                let e = e.to_string();
                self.rows.clear();
                self.error = Some(e.clone());
                Err(e)
            }
        }
    }

    /// Apply an editing key to the query. Returns whether the query changed
    /// (the caller then reloads the list).
    fn edit(&mut self, key: &tao::keyboard::Key<'_>, ctrl: bool) -> bool {
        field_edit(&mut self.query, &mut self.caret, key, ctrl)
    }

    /// Whether row `i`'s delete box is armed (clicked less than 3 s ago).
    pub fn armed(&self, i: usize) -> bool {
        self.rows.get(i).is_some_and(|r| {
            r.armed_at
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
        })
    }

    /// Disarm every row's delete box (the page disarms on any other click).
    pub fn disarm(&mut self) {
        for row in &mut self.rows {
            row.armed_at = None;
        }
    }

    /// The page's two-step delete: a first click arms the box ("Delete?"), a
    /// second click within three seconds deletes. Returns whether to delete.
    pub fn arm_or_delete(&mut self, i: usize) -> bool {
        let delete = self.armed(i);
        self.disarm();
        if !delete {
            if let Some(row) = self.rows.get_mut(i) {
                row.armed_at = Some(std::time::Instant::now());
            }
        }
        delete
    }
}

/// The page's `relTime`: coarse relative time from a unix timestamp.
fn rel_time(secs: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let s = (now - secs).max(0);
    if s < 60 {
        return "just now".into();
    }
    let m = s / 60;
    if m < 60 {
        return format!("{m}m ago");
    }
    let h = m / 60;
    if h < 24 {
        return format!("{h}h ago");
    }
    let d = h / 24;
    if d < 30 {
        return format!("{d}d ago");
    }
    let mo = d / 30;
    if mo < 12 {
        return format!("{mo}mo ago");
    }
    format!("{}y ago", mo / 12)
}

/// What a click on the annotation palette does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnnAction {
    Color(&'static str),
    Note,
    Delete,
}

/// The page's annotation palette: the store row being edited, its note draft
/// and the delete arm, anchored at the click that opened it.
pub struct AnnotationEditor {
    pub id: i64,
    pub color: &'static str,
    /// The note field is expanded and owns typing.
    pub note_focused: bool,
    pub draft: String,
    pub caret: usize,
    /// The delete icon was clicked once.
    pub armed: bool,
    /// Anchor: the document click that opened the palette, in physical px.
    pub x: f32,
    pub y: f32,
    /// Painted hit rects from the last paint.
    pub hits: Vec<(tiny_skia::Rect, AnnAction)>,
}

/// What a click on the annotation chrome hit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnnChromeHit {
    /// The "Highlight" button under the selection.
    Propose,
    /// The count badge (the panel toggles).
    Badge,
    /// A panel row: the annotation at this painted index was selected.
    Row(usize),
    None,
}

/// The palette's colour names, in the page's order.
pub const ANNOTATION_COLORS: &[&str] = &["yellow", "green", "blue", "pink", "purple"];

/// Upper bound on highlighted matches: a one-letter query in a huge document
/// must not allocate a range per character occurrence forever.
const MAX_FIND_MATCHES: usize = 10_000;

/// Longest query the bar displays, in chars: far more than any bar width can
/// show at 14 px, so the trim is invisible - but it keeps bar painting O(1) in
/// the query length instead of reshaping the whole query every frame.
const MAX_BAR_QUERY_CHARS: usize = 512;

/* ------------------------------ case folding ------------------------------ */

/// One character's full case fold: at most 3 chars (Unicode's longest
/// CaseFolding.txt mapping, e.g. U+FB03 -> "ffi").
#[derive(Clone, Copy)]
struct Fold {
    buf: [char; 3],
    len: u8,
}

impl Fold {
    fn new() -> Self {
        Self { buf: ['\0'; 3], len: 0 }
    }

    fn push(&mut self, c: char) {
        self.buf[self.len as usize] = c;
        self.len += 1;
    }
}

impl IntoIterator for Fold {
    type Item = char;
    type IntoIter = std::iter::Take<std::array::IntoIter<char, 3>>;

    fn into_iter(self) -> Self::IntoIter {
        self.buf.into_iter().take(self.len as usize)
    }
}

/// Code points whose full case fold differs from `to_lowercase` (the C and
/// F entries of CaseFolding.txt), sorted by code point. Lowercase alone is not
/// case folding: ß folds to "ss", final sigma to sigma, ligatures to their
/// letters. Generated from the Unicode Character Database (Python 3.11,
/// Unicode 15) - every other code point folds as its lowercase.
const FULL_FOLD: &[(char, &[char])] = &[
    ('\u{b5}', &['\u{3bc}']),
    ('\u{df}', &['\u{73}', '\u{73}']),
    ('\u{149}', &['\u{2bc}', '\u{6e}']),
    ('\u{17f}', &['\u{73}']),
    ('\u{1f0}', &['\u{6a}', '\u{30c}']),
    ('\u{345}', &['\u{3b9}']),
    ('\u{390}', &['\u{3b9}', '\u{308}', '\u{301}']),
    ('\u{3b0}', &['\u{3c5}', '\u{308}', '\u{301}']),
    ('\u{3c2}', &['\u{3c3}']),
    ('\u{3d0}', &['\u{3b2}']),
    ('\u{3d1}', &['\u{3b8}']),
    ('\u{3d5}', &['\u{3c6}']),
    ('\u{3d6}', &['\u{3c0}']),
    ('\u{3f0}', &['\u{3ba}']),
    ('\u{3f1}', &['\u{3c1}']),
    ('\u{3f5}', &['\u{3b5}']),
    ('\u{587}', &['\u{565}', '\u{582}']),
    ('\u{13a0}', &['\u{13a0}']),
    ('\u{13a1}', &['\u{13a1}']),
    ('\u{13a2}', &['\u{13a2}']),
    ('\u{13a3}', &['\u{13a3}']),
    ('\u{13a4}', &['\u{13a4}']),
    ('\u{13a5}', &['\u{13a5}']),
    ('\u{13a6}', &['\u{13a6}']),
    ('\u{13a7}', &['\u{13a7}']),
    ('\u{13a8}', &['\u{13a8}']),
    ('\u{13a9}', &['\u{13a9}']),
    ('\u{13aa}', &['\u{13aa}']),
    ('\u{13ab}', &['\u{13ab}']),
    ('\u{13ac}', &['\u{13ac}']),
    ('\u{13ad}', &['\u{13ad}']),
    ('\u{13ae}', &['\u{13ae}']),
    ('\u{13af}', &['\u{13af}']),
    ('\u{13b0}', &['\u{13b0}']),
    ('\u{13b1}', &['\u{13b1}']),
    ('\u{13b2}', &['\u{13b2}']),
    ('\u{13b3}', &['\u{13b3}']),
    ('\u{13b4}', &['\u{13b4}']),
    ('\u{13b5}', &['\u{13b5}']),
    ('\u{13b6}', &['\u{13b6}']),
    ('\u{13b7}', &['\u{13b7}']),
    ('\u{13b8}', &['\u{13b8}']),
    ('\u{13b9}', &['\u{13b9}']),
    ('\u{13ba}', &['\u{13ba}']),
    ('\u{13bb}', &['\u{13bb}']),
    ('\u{13bc}', &['\u{13bc}']),
    ('\u{13bd}', &['\u{13bd}']),
    ('\u{13be}', &['\u{13be}']),
    ('\u{13bf}', &['\u{13bf}']),
    ('\u{13c0}', &['\u{13c0}']),
    ('\u{13c1}', &['\u{13c1}']),
    ('\u{13c2}', &['\u{13c2}']),
    ('\u{13c3}', &['\u{13c3}']),
    ('\u{13c4}', &['\u{13c4}']),
    ('\u{13c5}', &['\u{13c5}']),
    ('\u{13c6}', &['\u{13c6}']),
    ('\u{13c7}', &['\u{13c7}']),
    ('\u{13c8}', &['\u{13c8}']),
    ('\u{13c9}', &['\u{13c9}']),
    ('\u{13ca}', &['\u{13ca}']),
    ('\u{13cb}', &['\u{13cb}']),
    ('\u{13cc}', &['\u{13cc}']),
    ('\u{13cd}', &['\u{13cd}']),
    ('\u{13ce}', &['\u{13ce}']),
    ('\u{13cf}', &['\u{13cf}']),
    ('\u{13d0}', &['\u{13d0}']),
    ('\u{13d1}', &['\u{13d1}']),
    ('\u{13d2}', &['\u{13d2}']),
    ('\u{13d3}', &['\u{13d3}']),
    ('\u{13d4}', &['\u{13d4}']),
    ('\u{13d5}', &['\u{13d5}']),
    ('\u{13d6}', &['\u{13d6}']),
    ('\u{13d7}', &['\u{13d7}']),
    ('\u{13d8}', &['\u{13d8}']),
    ('\u{13d9}', &['\u{13d9}']),
    ('\u{13da}', &['\u{13da}']),
    ('\u{13db}', &['\u{13db}']),
    ('\u{13dc}', &['\u{13dc}']),
    ('\u{13dd}', &['\u{13dd}']),
    ('\u{13de}', &['\u{13de}']),
    ('\u{13df}', &['\u{13df}']),
    ('\u{13e0}', &['\u{13e0}']),
    ('\u{13e1}', &['\u{13e1}']),
    ('\u{13e2}', &['\u{13e2}']),
    ('\u{13e3}', &['\u{13e3}']),
    ('\u{13e4}', &['\u{13e4}']),
    ('\u{13e5}', &['\u{13e5}']),
    ('\u{13e6}', &['\u{13e6}']),
    ('\u{13e7}', &['\u{13e7}']),
    ('\u{13e8}', &['\u{13e8}']),
    ('\u{13e9}', &['\u{13e9}']),
    ('\u{13ea}', &['\u{13ea}']),
    ('\u{13eb}', &['\u{13eb}']),
    ('\u{13ec}', &['\u{13ec}']),
    ('\u{13ed}', &['\u{13ed}']),
    ('\u{13ee}', &['\u{13ee}']),
    ('\u{13ef}', &['\u{13ef}']),
    ('\u{13f0}', &['\u{13f0}']),
    ('\u{13f1}', &['\u{13f1}']),
    ('\u{13f2}', &['\u{13f2}']),
    ('\u{13f3}', &['\u{13f3}']),
    ('\u{13f4}', &['\u{13f4}']),
    ('\u{13f5}', &['\u{13f5}']),
    ('\u{13f8}', &['\u{13f0}']),
    ('\u{13f9}', &['\u{13f1}']),
    ('\u{13fa}', &['\u{13f2}']),
    ('\u{13fb}', &['\u{13f3}']),
    ('\u{13fc}', &['\u{13f4}']),
    ('\u{13fd}', &['\u{13f5}']),
    ('\u{1c80}', &['\u{432}']),
    ('\u{1c81}', &['\u{434}']),
    ('\u{1c82}', &['\u{43e}']),
    ('\u{1c83}', &['\u{441}']),
    ('\u{1c84}', &['\u{442}']),
    ('\u{1c85}', &['\u{442}']),
    ('\u{1c86}', &['\u{44a}']),
    ('\u{1c87}', &['\u{463}']),
    ('\u{1c88}', &['\u{a64b}']),
    ('\u{1e96}', &['\u{68}', '\u{331}']),
    ('\u{1e97}', &['\u{74}', '\u{308}']),
    ('\u{1e98}', &['\u{77}', '\u{30a}']),
    ('\u{1e99}', &['\u{79}', '\u{30a}']),
    ('\u{1e9a}', &['\u{61}', '\u{2be}']),
    ('\u{1e9b}', &['\u{1e61}']),
    ('\u{1e9e}', &['\u{73}', '\u{73}']),
    ('\u{1f50}', &['\u{3c5}', '\u{313}']),
    ('\u{1f52}', &['\u{3c5}', '\u{313}', '\u{300}']),
    ('\u{1f54}', &['\u{3c5}', '\u{313}', '\u{301}']),
    ('\u{1f56}', &['\u{3c5}', '\u{313}', '\u{342}']),
    ('\u{1f80}', &['\u{1f00}', '\u{3b9}']),
    ('\u{1f81}', &['\u{1f01}', '\u{3b9}']),
    ('\u{1f82}', &['\u{1f02}', '\u{3b9}']),
    ('\u{1f83}', &['\u{1f03}', '\u{3b9}']),
    ('\u{1f84}', &['\u{1f04}', '\u{3b9}']),
    ('\u{1f85}', &['\u{1f05}', '\u{3b9}']),
    ('\u{1f86}', &['\u{1f06}', '\u{3b9}']),
    ('\u{1f87}', &['\u{1f07}', '\u{3b9}']),
    ('\u{1f88}', &['\u{1f00}', '\u{3b9}']),
    ('\u{1f89}', &['\u{1f01}', '\u{3b9}']),
    ('\u{1f8a}', &['\u{1f02}', '\u{3b9}']),
    ('\u{1f8b}', &['\u{1f03}', '\u{3b9}']),
    ('\u{1f8c}', &['\u{1f04}', '\u{3b9}']),
    ('\u{1f8d}', &['\u{1f05}', '\u{3b9}']),
    ('\u{1f8e}', &['\u{1f06}', '\u{3b9}']),
    ('\u{1f8f}', &['\u{1f07}', '\u{3b9}']),
    ('\u{1f90}', &['\u{1f20}', '\u{3b9}']),
    ('\u{1f91}', &['\u{1f21}', '\u{3b9}']),
    ('\u{1f92}', &['\u{1f22}', '\u{3b9}']),
    ('\u{1f93}', &['\u{1f23}', '\u{3b9}']),
    ('\u{1f94}', &['\u{1f24}', '\u{3b9}']),
    ('\u{1f95}', &['\u{1f25}', '\u{3b9}']),
    ('\u{1f96}', &['\u{1f26}', '\u{3b9}']),
    ('\u{1f97}', &['\u{1f27}', '\u{3b9}']),
    ('\u{1f98}', &['\u{1f20}', '\u{3b9}']),
    ('\u{1f99}', &['\u{1f21}', '\u{3b9}']),
    ('\u{1f9a}', &['\u{1f22}', '\u{3b9}']),
    ('\u{1f9b}', &['\u{1f23}', '\u{3b9}']),
    ('\u{1f9c}', &['\u{1f24}', '\u{3b9}']),
    ('\u{1f9d}', &['\u{1f25}', '\u{3b9}']),
    ('\u{1f9e}', &['\u{1f26}', '\u{3b9}']),
    ('\u{1f9f}', &['\u{1f27}', '\u{3b9}']),
    ('\u{1fa0}', &['\u{1f60}', '\u{3b9}']),
    ('\u{1fa1}', &['\u{1f61}', '\u{3b9}']),
    ('\u{1fa2}', &['\u{1f62}', '\u{3b9}']),
    ('\u{1fa3}', &['\u{1f63}', '\u{3b9}']),
    ('\u{1fa4}', &['\u{1f64}', '\u{3b9}']),
    ('\u{1fa5}', &['\u{1f65}', '\u{3b9}']),
    ('\u{1fa6}', &['\u{1f66}', '\u{3b9}']),
    ('\u{1fa7}', &['\u{1f67}', '\u{3b9}']),
    ('\u{1fa8}', &['\u{1f60}', '\u{3b9}']),
    ('\u{1fa9}', &['\u{1f61}', '\u{3b9}']),
    ('\u{1faa}', &['\u{1f62}', '\u{3b9}']),
    ('\u{1fab}', &['\u{1f63}', '\u{3b9}']),
    ('\u{1fac}', &['\u{1f64}', '\u{3b9}']),
    ('\u{1fad}', &['\u{1f65}', '\u{3b9}']),
    ('\u{1fae}', &['\u{1f66}', '\u{3b9}']),
    ('\u{1faf}', &['\u{1f67}', '\u{3b9}']),
    ('\u{1fb2}', &['\u{1f70}', '\u{3b9}']),
    ('\u{1fb3}', &['\u{3b1}', '\u{3b9}']),
    ('\u{1fb4}', &['\u{3ac}', '\u{3b9}']),
    ('\u{1fb6}', &['\u{3b1}', '\u{342}']),
    ('\u{1fb7}', &['\u{3b1}', '\u{342}', '\u{3b9}']),
    ('\u{1fbc}', &['\u{3b1}', '\u{3b9}']),
    ('\u{1fbe}', &['\u{3b9}']),
    ('\u{1fc2}', &['\u{1f74}', '\u{3b9}']),
    ('\u{1fc3}', &['\u{3b7}', '\u{3b9}']),
    ('\u{1fc4}', &['\u{3ae}', '\u{3b9}']),
    ('\u{1fc6}', &['\u{3b7}', '\u{342}']),
    ('\u{1fc7}', &['\u{3b7}', '\u{342}', '\u{3b9}']),
    ('\u{1fcc}', &['\u{3b7}', '\u{3b9}']),
    ('\u{1fd2}', &['\u{3b9}', '\u{308}', '\u{300}']),
    ('\u{1fd3}', &['\u{3b9}', '\u{308}', '\u{301}']),
    ('\u{1fd6}', &['\u{3b9}', '\u{342}']),
    ('\u{1fd7}', &['\u{3b9}', '\u{308}', '\u{342}']),
    ('\u{1fe2}', &['\u{3c5}', '\u{308}', '\u{300}']),
    ('\u{1fe3}', &['\u{3c5}', '\u{308}', '\u{301}']),
    ('\u{1fe4}', &['\u{3c1}', '\u{313}']),
    ('\u{1fe6}', &['\u{3c5}', '\u{342}']),
    ('\u{1fe7}', &['\u{3c5}', '\u{308}', '\u{342}']),
    ('\u{1ff2}', &['\u{1f7c}', '\u{3b9}']),
    ('\u{1ff3}', &['\u{3c9}', '\u{3b9}']),
    ('\u{1ff4}', &['\u{3ce}', '\u{3b9}']),
    ('\u{1ff6}', &['\u{3c9}', '\u{342}']),
    ('\u{1ff7}', &['\u{3c9}', '\u{342}', '\u{3b9}']),
    ('\u{1ffc}', &['\u{3c9}', '\u{3b9}']),
    ('\u{ab70}', &['\u{13a0}']),
    ('\u{ab71}', &['\u{13a1}']),
    ('\u{ab72}', &['\u{13a2}']),
    ('\u{ab73}', &['\u{13a3}']),
    ('\u{ab74}', &['\u{13a4}']),
    ('\u{ab75}', &['\u{13a5}']),
    ('\u{ab76}', &['\u{13a6}']),
    ('\u{ab77}', &['\u{13a7}']),
    ('\u{ab78}', &['\u{13a8}']),
    ('\u{ab79}', &['\u{13a9}']),
    ('\u{ab7a}', &['\u{13aa}']),
    ('\u{ab7b}', &['\u{13ab}']),
    ('\u{ab7c}', &['\u{13ac}']),
    ('\u{ab7d}', &['\u{13ad}']),
    ('\u{ab7e}', &['\u{13ae}']),
    ('\u{ab7f}', &['\u{13af}']),
    ('\u{ab80}', &['\u{13b0}']),
    ('\u{ab81}', &['\u{13b1}']),
    ('\u{ab82}', &['\u{13b2}']),
    ('\u{ab83}', &['\u{13b3}']),
    ('\u{ab84}', &['\u{13b4}']),
    ('\u{ab85}', &['\u{13b5}']),
    ('\u{ab86}', &['\u{13b6}']),
    ('\u{ab87}', &['\u{13b7}']),
    ('\u{ab88}', &['\u{13b8}']),
    ('\u{ab89}', &['\u{13b9}']),
    ('\u{ab8a}', &['\u{13ba}']),
    ('\u{ab8b}', &['\u{13bb}']),
    ('\u{ab8c}', &['\u{13bc}']),
    ('\u{ab8d}', &['\u{13bd}']),
    ('\u{ab8e}', &['\u{13be}']),
    ('\u{ab8f}', &['\u{13bf}']),
    ('\u{ab90}', &['\u{13c0}']),
    ('\u{ab91}', &['\u{13c1}']),
    ('\u{ab92}', &['\u{13c2}']),
    ('\u{ab93}', &['\u{13c3}']),
    ('\u{ab94}', &['\u{13c4}']),
    ('\u{ab95}', &['\u{13c5}']),
    ('\u{ab96}', &['\u{13c6}']),
    ('\u{ab97}', &['\u{13c7}']),
    ('\u{ab98}', &['\u{13c8}']),
    ('\u{ab99}', &['\u{13c9}']),
    ('\u{ab9a}', &['\u{13ca}']),
    ('\u{ab9b}', &['\u{13cb}']),
    ('\u{ab9c}', &['\u{13cc}']),
    ('\u{ab9d}', &['\u{13cd}']),
    ('\u{ab9e}', &['\u{13ce}']),
    ('\u{ab9f}', &['\u{13cf}']),
    ('\u{aba0}', &['\u{13d0}']),
    ('\u{aba1}', &['\u{13d1}']),
    ('\u{aba2}', &['\u{13d2}']),
    ('\u{aba3}', &['\u{13d3}']),
    ('\u{aba4}', &['\u{13d4}']),
    ('\u{aba5}', &['\u{13d5}']),
    ('\u{aba6}', &['\u{13d6}']),
    ('\u{aba7}', &['\u{13d7}']),
    ('\u{aba8}', &['\u{13d8}']),
    ('\u{aba9}', &['\u{13d9}']),
    ('\u{abaa}', &['\u{13da}']),
    ('\u{abab}', &['\u{13db}']),
    ('\u{abac}', &['\u{13dc}']),
    ('\u{abad}', &['\u{13dd}']),
    ('\u{abae}', &['\u{13de}']),
    ('\u{abaf}', &['\u{13df}']),
    ('\u{abb0}', &['\u{13e0}']),
    ('\u{abb1}', &['\u{13e1}']),
    ('\u{abb2}', &['\u{13e2}']),
    ('\u{abb3}', &['\u{13e3}']),
    ('\u{abb4}', &['\u{13e4}']),
    ('\u{abb5}', &['\u{13e5}']),
    ('\u{abb6}', &['\u{13e6}']),
    ('\u{abb7}', &['\u{13e7}']),
    ('\u{abb8}', &['\u{13e8}']),
    ('\u{abb9}', &['\u{13e9}']),
    ('\u{abba}', &['\u{13ea}']),
    ('\u{abbb}', &['\u{13eb}']),
    ('\u{abbc}', &['\u{13ec}']),
    ('\u{abbd}', &['\u{13ed}']),
    ('\u{abbe}', &['\u{13ee}']),
    ('\u{abbf}', &['\u{13ef}']),
    ('\u{fb00}', &['\u{66}', '\u{66}']),
    ('\u{fb01}', &['\u{66}', '\u{69}']),
    ('\u{fb02}', &['\u{66}', '\u{6c}']),
    ('\u{fb03}', &['\u{66}', '\u{66}', '\u{69}']),
    ('\u{fb04}', &['\u{66}', '\u{66}', '\u{6c}']),
    ('\u{fb05}', &['\u{73}', '\u{74}']),
    ('\u{fb06}', &['\u{73}', '\u{74}']),
    ('\u{fb13}', &['\u{574}', '\u{576}']),
    ('\u{fb14}', &['\u{574}', '\u{565}']),
    ('\u{fb15}', &['\u{574}', '\u{56b}']),
    ('\u{fb16}', &['\u{57e}', '\u{576}']),
    ('\u{fb17}', &['\u{574}', '\u{56d}']),
];

/// Full Unicode case folding (CaseFolding.txt C+F): the relation Unicode
/// defines for caseless matching.
fn fold(c: char) -> Fold {
    let mut f = Fold::new();
    match FULL_FOLD.binary_search_by_key(&c, |&(k, _)| k) {
        Ok(i) => {
            for &ch in FULL_FOLD[i].1 {
                f.push(ch);
            }
        }
        Err(_) => {
            for ch in c.to_lowercase() {
                f.push(ch);
            }
        }
    }
    f
}

/// One folded char of a haystack, with the original character it came from.
struct FoldedChar {
    folded: char,
    start: usize,
    end: usize,
    first: bool,
    last: bool,
}

/// Streams a haystack as folded chars, remembering each one's original char.
struct Folded<'a> {
    chars: std::str::CharIndices<'a>,
    pending: Fold,
    at: usize,
    start: usize,
    end: usize,
}

impl<'a> Folded<'a> {
    fn new(text: &'a str) -> Self {
        Self { chars: text.char_indices(), pending: Fold::new(), at: 0, start: 0, end: 0 }
    }
}

impl Iterator for Folded<'_> {
    type Item = FoldedChar;

    fn next(&mut self) -> Option<FoldedChar> {
        loop {
            if self.at < self.pending.len as usize {
                let k = self.at;
                self.at += 1;
                return Some(FoldedChar {
                    folded: self.pending.buf[k],
                    start: self.start,
                    end: self.end,
                    first: k == 0,
                    last: k + 1 == self.pending.len as usize,
                });
            }
            let (i, c) = self.chars.next()?;
            self.start = i;
            self.end = i + c.len_utf8();
            self.pending = fold(c);
            self.at = 0;
        }
    }
}

/// All non-overlapping occurrences of `needle` in `haystack`, caselessly
/// matched by Unicode case folding and reported as byte ranges into
/// `haystack`.
///
/// Knuth-Morris-Pratt over the folded chars: the scan is O(haystack + needle)
/// with no backtracking, so a long repetitive document and query cannot go
/// quadratic. A match is only reported when it covers whole original
/// characters (searching "i" does not match "İ", whose fold is "i" + combining
/// dot; "i̇" does), so ranges are never empty and always slice cleanly. A ring
/// of the last `needle` folded chars maps a match back to the original char
/// spans it came from.
pub fn find_all(haystack: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
    let pattern: Vec<char> = needle.chars().flat_map(fold).collect();
    let m = pattern.len();
    if m == 0 {
        return Vec::new();
    }
    // Longest proper prefix-suffix per position: where a mismatch resumes.
    let mut pi = vec![0usize; m];
    for i in 1..m {
        let mut k = pi[i - 1];
        while k > 0 && pattern[i] != pattern[k] {
            k = pi[k - 1];
        }
        if pattern[i] == pattern[k] {
            k += 1;
        }
        pi[i] = k;
    }
    let mut start = vec![0usize; m];
    let mut end = vec![0usize; m];
    // 1 = first folded char of its original char, 2 = last.
    let mut bounds = vec![0u8; m];
    let mut seen = 0usize;
    let mut matched = 0usize;
    let mut out = Vec::new();
    for fc in Folded::new(haystack) {
        while matched > 0 && pattern[matched] != fc.folded {
            matched = pi[matched - 1];
        }
        if pattern[matched] == fc.folded {
            matched += 1;
        }
        let slot = seen % m;
        start[slot] = fc.start;
        end[slot] = fc.end;
        bounds[slot] = fc.first as u8 | (fc.last as u8) << 1;
        seen += 1;
        if matched == m {
            let first = seen - m;
            if bounds[first % m] & 1 != 0 && bounds[(seen - 1) % m] & 2 != 0 {
                out.push(start[first % m]..end[(seen - 1) % m]);
                if out.len() >= MAX_FIND_MATCHES {
                    break;
                }
                // Greedy non-overlap, like a browser's find.
                matched = 0;
            } else {
                // The match ends inside a char: keep scanning within it.
                matched = pi[m - 1];
            }
        }
    }
    out
}
/// Number of headings in document order, at any nesting depth. The page's
/// contents pill is built from every `h1..h6` in the rendered body.
fn heading_count(blocks: &[Block]) -> usize {
    let mut stack: Vec<&Block> = blocks.iter().collect();
    let mut count = 0;
    while let Some(block) = stack.pop() {
        match block {
            Block::Heading(_) => count += 1,
            Block::BlockQuote { children, .. } => stack.extend(children.iter()),
            Block::List { items, .. } => stack.extend(items.iter()),
            Block::ListItem(children) => stack.extend(children.iter()),
            Block::FootnoteDefinition { children, .. } => stack.extend(children.iter()),
            _ => {}
        }
    }
    count
}

impl NativeView {
    pub fn new(text: &str, name: String, background: (u8, u8, u8, u8)) -> Self {
        let document = Document::parse(text);
        let mut view = Self {
            toc_exits: if heading_count(&document.blocks) >= 2 { 2 } else { 0 },
            document,
            name,
            text: text.to_string(),
            source: String::new(),
            saved_id: None,
            theme: Theme::from_background(background),
            font_scale: 1.0,
            read_width: PAGE_MAX_WIDTH,
            dark: Theme::is_dark([background.0, background.1, background.2]),
            width: 1100,
            height: 750,
            scale: 1.0,
            scroll: 0.0,
            content_height: 0.0,
            top_inset: 0.0,
            base: None,
            engine: Engine::new(),
            selection: None,
            last_error: None,
            find: None,
            laid: None,
            laid_gen: 0,
            words: None,
            graphemes: None,
            anchors: Vec::new(),
            annotations: Vec::new(),
            annotation_gen: 0,
            home: Home::default(),
            annotation_editor: None,
            propose_rect: None,
            badge_rect: None,
            annotation_panel: false,
            panel_hits: Vec::new(),
            toc: Toc::default(),
            confirm: None,
            similar: None,
            similar_dismissed: false,
            esc_action: None,
            prefs_dirty: false,
            edit_mode: false,
            cell: None,
            source_view: None,
            undo: Vec::new(),
            redo: Vec::new(),
            cell_shift: 0.0,
            cell_shift_gen: 0,
            cache: GlyphCache::new(),
        };
        view.rebuild_toc();
        view
    }

    /// Open a dropped file. The document is replaced only when the file was
    /// read: a failed drop leaves the current document untouched and records
    /// the error instead of silently pretending it opened.
    pub fn open_path(&mut self, path: &std::path::Path) -> Result<(), String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                let err = format!("{}: {e}", path.display());
                self.last_error = Some(err.clone());
                return Err(err);
            }
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.base = path.parent().map(|p| p.to_string_lossy().into_owned());
        if let Some(base) = &self.base {
            crate::grant_open_root(base);
        }
        self.set_document(&text, name);
        self.source = path.to_string_lossy().into_owned();
        self.last_error = None;
        Ok(())
    }

    /// The store's source identity for this view, mirroring the page's
    /// `sourceInfo`: a URL source is "url", a file or folder "file", and a
    /// bare paste "paste" with no reference.
    pub fn source_info(&self) -> (&'static str, &str) {
        let is_url = |s: &str| {
            let s = s.to_ascii_lowercase();
            s.starts_with("http://") || s.starts_with("https://") || s.starts_with("file:///")
        };
        let source = self.source.trim();
        if !source.is_empty() {
            return (if is_url(source) { "url" } else { "file" }, source);
        }
        let base = self.base.as_deref().unwrap_or("").trim();
        if is_url(base) {
            return ("url", base);
        }
        if !base.is_empty() {
            return ("file", base);
        }
        ("paste", "")
    }

    /// Save this document to the store (Ctrl+S): the row id is remembered so
    /// later saves and renames hit the same row, and the sanitized title the
    /// store returns becomes the tab name.
    pub fn save(&mut self, store: &crate::db::Store) -> Result<(), String> {
        let (kind, reference) = self.source_info();
        let base = self.base.clone().unwrap_or_default();
        let saved = store
            .save(self.saved_id, &self.name, &self.text, &base, kind, reference)
            .map_err(|e| e.to_string())?;
        self.saved_id = Some(saved.id);
        if !saved.title.is_empty() {
            self.name = saved.title;
        }
        Ok(())
    }

    /// Rename the document from the tab input: the tab takes the trimmed,
    /// length-capped name, and a saved row is renamed with it.
    pub fn rename(
        &mut self,
        store: Option<&crate::db::Store>,
        name: &str,
    ) -> Result<(), String> {
        let name = name.trim();
        if !name.is_empty() {
            self.name = name.chars().take(48).collect();
        }
        if let (Some(id), Some(store)) = (self.saved_id, store) {
            store.rename(id, &self.name).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Copy the selection, keeping a clipboard error instead of dropping it
    /// (`None`: there was nothing selected). The caller logs the error.
    pub fn copy_selection(&mut self) -> Option<Result<(), String>> {
        self.copy_selection_with(crate::copy_to_clipboard)
    }

    /// `copy_selection` with the clipboard operation injected, so the error
    /// path is testable without owning the real clipboard.
    fn copy_selection_with(
        &mut self,
        copy: impl Fn(&str) -> Result<(), String>,
    ) -> Option<Result<(), String>> {
        let text = self.selection_text()?;
        let result = copy(&text);
        self.last_error = result.as_ref().err().cloned();
        Some(result)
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
        self.source.clear();
        self.saved_id = None;
        self.name = name;
        self.scroll = 0.0;
        // A new document gets a fresh similarity check.
        self.similar = None;
        self.similar_dismissed = false;
        self.replace_source(text);
    }

    /// Re-parse the markdown source and invalidate everything derived from
    /// the old text, keeping the tab's identity (name, origin, saved row).
    fn replace_source(&mut self, text: &str) {
        self.text = text.to_string();
        self.document = Document::parse(text);
        self.toc_exits = if heading_count(&self.document.blocks) >= 2 { 2 } else { 0 };
        self.selection = None;
        self.laid = None;
        // The find query survives a document change, but its matches point
        // into the old text: drop them now and let the next paint recompute
        // them against the new document (the generation makes them stale).
        if let Some(find) = &mut self.find {
            find.matches.clear();
            find.current = 0;
            find.gen = 0;
        }
        // The resolved annotation ranges point into the old text too; the
        // anchors re-resolve on the next paint.
        self.annotations.clear();
        self.annotation_gen = 0;
        // The contents list is derived from the document.
        self.rebuild_toc();
    }

    /// Replace the annotations: each anchor resolves against the current text
    /// now, and again whenever the layout changes (the anchor model is what
    /// survives edits, the resolved range is not).
    #[allow(dead_code)] // The native annotation UI wires these to the store next.
    pub fn set_annotations(&mut self, anchors: &[LoadedAnnotation]) {
        self.anchors = anchors.to_vec();
        self.reanchor();
    }

    /// The resolved annotation ranges for the current text.
    #[allow(dead_code)] // See `set_annotations`.
    pub fn annotations(&self) -> &[PaintedAnnotation] {
        &self.annotations
    }

    /// The anchor for the current selection, shaped like the WebView's: the
    /// exact text, up to 64 UTF-16 units of context each side and the selected
    /// offsets in UTF-16 units (the store's units).
    pub fn anchor_selection(&mut self) -> Option<AnnotationAnchor> {
        self.layout();
        let laid = self.laid.as_ref()?;
        let range = clamp_range(&laid.text, self.selection?.range());
        if range.is_empty() {
            return None;
        }
        let text = &laid.text;
        // 64 UTF-16 units of context, like the WebView's ANN_CONTEXT. The
        // window is whole chars: a char straddling the limit is included
        // (the JS would keep a lone surrogate, which can never match).
        let mut before = range.start;
        let mut units = 0;
        for (i, c) in text[..range.start].char_indices().rev() {
            units += c.len_utf16();
            before = i;
            if units >= 64 {
                break;
            }
        }
        let mut after = range.end;
        let mut units = 0;
        for (i, c) in text[range.end..].char_indices() {
            units += c.len_utf16();
            after = range.end + i + c.len_utf8();
            if units >= 64 {
                break;
            }
        }
        Some(AnnotationAnchor {
            exact: text[range.clone()].to_string(),
            prefix: text[before..range.start].to_string(),
            suffix: text[range.end..after].to_string(),
            start: text[..range.start].encode_utf16().count(),
            end: text[..range.end].encode_utf16().count(),
        })
    }

    /// Store ids of the annotations overlapping the selection.
    pub fn annotation_ids_in_selection(&self) -> Vec<i64> {
        let Some(sel) = self.selection_range() else {
            return Vec::new();
        };
        self.annotations
            .iter()
            .filter(|a| a.range.start < sel.end && a.range.end > sel.start)
            .filter_map(|a| a.id)
            .collect()
    }

    /// Open the annotation palette for the stored annotation under (x, y):
    /// the innermost (smallest) one containing the position wins, as in the
    /// page. Returns whether one opened.
    pub fn open_annotation_at(&mut self, x: f32, y: f32) -> bool {
        let Some(pos) = self.position_at_cursor(x as f64, y as f64) else { return false };
        let Some(painted) = self
            .annotations
            .iter()
            .filter(|a| a.range.contains(&pos))
            .min_by_key(|a| a.range.end - a.range.start)
        else {
            return false;
        };
        let Some(id) = painted.id else { return false };
        let Some(loaded) = self.anchors.iter().find(|a| a.id == Some(id)) else {
            return false;
        };
        let color = ANNOTATION_COLORS
            .iter()
            .copied()
            .find(|c| *c == loaded.color_name)
            .unwrap_or("yellow");
        let draft = loaded.note.clone();
        let caret = draft.chars().count();
        self.annotation_editor = Some(AnnotationEditor {
            id,
            color,
            // The page shows the note area when the highlight has one.
            note_focused: !draft.is_empty(),
            draft,
            caret,
            armed: false,
            x,
            y,
            hits: Vec::new(),
        });
        true
    }

    /// A click release in the document (not a drag): opens the palette on a
    /// highlight, or dismisses it on plain text. Returns whether to redraw.
    pub fn release_click(&mut self, x: f32, y: f32) -> bool {
        if self.edit_mode {
            return false;
        }
        if self.open_annotation_at(x, y) {
            return true;
        }
        if self.annotation_editor.is_some() {
            // A click away dismisses the palette, as the page does.
            self.annotation_editor = None;
            return true;
        }
        false
    }

    /// The palette's keys: the note field (when expanded) edits its draft and
    /// Escape closes it; otherwise Escape dismisses the palette. Returns
    /// `AnnotationSave` when the draft changed and the store needs the write.
    fn annotation_editor_key(
        &mut self,
        key: &tao::keyboard::Key<'_>,
        modifiers: tao::keyboard::ModifiersState,
    ) -> KeyAction {
        use tao::keyboard::Key;
        if self.annotation_editor.is_none() {
            return KeyAction::Ignored;
        }
        let ctrl = modifiers.control_key() || modifiers.super_key();
        if matches!(key, Key::Escape) {
            self.annotation_editor = None;
            return KeyAction::Redraw;
        }
        let editor = self.annotation_editor.as_mut().expect("checked above");
        if !editor.note_focused {
            return KeyAction::Ignored;
        }
        if matches!(key, Key::Enter) {
            editor.note_focused = false;
            return KeyAction::AnnotationSave;
        }
        if field_edit(&mut editor.draft, &mut editor.caret, key, ctrl) {
            KeyAction::AnnotationSave
        } else {
            KeyAction::Redraw
        }
    }

    /// The palette hit at (x, y), if any (rects from the last paint).
    pub fn annotation_palette_hit(&self, x: f32, y: f32) -> Option<AnnAction> {
        let editor = self.annotation_editor.as_ref()?;
        editor
            .hits
            .iter()
            .find(|(r, _)| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
            .map(|(_, a)| *a)
    }

    /// A click on the annotation chrome at (x, y): the propose button, the
    /// count badge (toggles the panel) or a panel row (selects and reveals the
    /// annotation). Rects come from the last paint.
    pub fn annotation_chrome_click(&mut self, x: f32, y: f32) -> AnnChromeHit {
        let inside = |r: Option<tiny_skia::Rect>| {
            r.is_some_and(|r| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
        };
        if inside(self.propose_rect) {
            return AnnChromeHit::Propose;
        }
        if inside(self.badge_rect) {
            self.annotation_panel = !self.annotation_panel;
            return AnnChromeHit::Badge;
        }
        if self.annotation_panel {
            let row = self
                .panel_hits
                .iter()
                .find(|(r, _)| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
                .map(|(_, i)| *i);
            if let Some(i) = row {
                if let Some(a) = self.annotations.get(i) {
                    let range = a.range.clone();
                    self.set_selection(range.start, range.end);
                    self.reveal_offset(range.start);
                }
                return AnnChromeHit::Row(i);
            }
        }
        AnnChromeHit::None
    }

    /// Scroll so a text offset is visible, a third of the way down (the
    /// same placement find uses for its current match).
    pub fn reveal_offset(&mut self, offset: usize) {
        let Some((_, y, _)) = self.point_at_offset(offset) else { return };
        let window = self.height as f32;
        let target = y - window / 3.0;
        let max = (self.content_height - window).max(0.0);
        self.scroll = target.clamp(0.0, max);
    }

    /// Resolve every stored anchor against the current text.
    fn reanchor(&mut self) {
        self.layout();
        let Some(laid) = &self.laid else { return };
        self.annotations = self
            .anchors
            .iter()
            .filter_map(|a| {
                resolve_anchor(&laid.text, &a.anchor)
                    .map(|range| PaintedAnnotation { id: a.id, range, color: a.color })
            })
            .collect();
        self.annotation_gen = self.laid_gen;
    }

    /// Set the window chrome's height above the document; a change
    /// invalidates the layout.
    pub fn set_top_inset(&mut self, inset: f32) {
        if (self.top_inset - inset).abs() > 0.01 {
            self.top_inset = inset;
            self.laid = None;
        }
    }

    pub fn scroll_by(&mut self, delta: f32) {
        self.scroll = (self.scroll - delta).clamp(0.0, (self.content_height - self.height as f32).max(0.0));
    }

    /// Jump to the document end, using the real content height clamp.
    pub fn scroll_bottom(&mut self) {
        self.layout();
        self.scroll = (self.content_height - self.height as f32).max(0.0);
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
                // A paint-only run (a list marker, an empty table cell) has
                // an empty index range but a non-empty layout. Its clusters
                // describe glyphs that own no text, so adding a cluster
                // offset would place the caret inside the item that follows
                // (or past the end of the index): the caret belongs at the
                // run's boundary.
                if t.range.is_empty() {
                    // A marker at the document end sits on the separator the
                    // index trims, so its recorded start can be past the end;
                    // a caret never is.
                    return Some(t.range.start.min(laid.text.len()));
                }
                // No upper clamp: `Cluster::from_point` already snaps past
                // the line end, and `Layout::width()` excludes the line's
                // alignment offset, so clamping to it breaks right-aligned
                // (e.g. RTL) lines.
                let lx = (x - t.x).max(0.0);
                let ly = (y - t.y).clamp(0.0, (t.layout.height() - 0.01).max(0.0));
                let Some((cluster, side)) = Cluster::from_point(&t.layout, lx, ly) else {
                    return Some(t.range.start);
                };
                let range = cluster.text_range();
                // For RTL runs the visual side is the logical end, as in
                // parley's own cursor mapping.
                let leading = matches!(side, ClusterSide::Left) != cluster.is_rtl();
                let offset = if leading { range.start } else { range.end };
                Some(t.range.start + t.index_at(offset))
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

    /// The painted point of a text offset (x, line top, line height): the run
    /// containing it, its line, and the cluster's pen position. Anchors the
    /// annotation palette and drives clicks in behaviour checks.
    pub fn point_at_offset(&mut self, offset: usize) -> Option<(f32, f32, f32)> {
        self.layout();
        let laid = self.laid.as_ref()?;
        for item in &laid.items {
            let Placed::Text(t) = item else { continue };
            if offset < t.range.start || offset > t.range.end {
                continue;
            }
            let local = offset - t.range.start;
            let mut y = t.y;
            for line in t.layout.lines() {
                let metrics = line.metrics();
                let (start, end) = (line.text_range().start, line.text_range().end);
                if local >= start && local <= end {
                    let mut pen = metrics.offset + metrics.inline_min_coord;
                    for run in line.runs() {
                        for cluster in run.visual_clusters() {
                            let range = cluster.text_range();
                            if range.contains(&local) || range.start >= local {
                                // The leading edge of an LTR cluster, the
                                // trailing edge of an RTL one.
                                let x = if cluster.is_rtl() {
                                    pen + cluster.advance()
                                } else {
                                    pen
                                };
                                return Some((t.x + x, y, metrics.line_height));
                            }
                            pen += cluster.advance();
                        }
                    }
                    return Some((t.x + pen, y, metrics.line_height));
                }
                y += metrics.line_height;
            }
        }
        None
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

    /// Build the segment table if the layout changed; a drag then only
    /// binary searches it.
    fn ensure_words(&mut self) {
        self.layout();
        let gen = self.laid_gen;
        if self.words.as_ref().is_some_and(|(g, _)| *g == gen) {
            return;
        }
        let starts = self
            .laid
            .as_ref()
            .map(|l| segment_starts(&l.text))
            .unwrap_or_default();
        self.words = Some((gen, starts));
    }

    /// The word around `offset`, from the cached segment table of the
    /// current layout.
    fn word_at_cached(&mut self, offset: usize) -> (usize, usize) {
        self.ensure_words();
        let starts = &self.words.as_ref().unwrap().1;
        let text = &self.laid.as_ref().unwrap().text;
        word_at_in(starts, text, offset)
    }

    /* ------------------------------- caret ------------------------------- */

    /// Build the grapheme table if the layout changed.
    fn ensure_graphemes(&mut self) {
        self.layout();
        let gen = self.laid_gen;
        if self.graphemes.as_ref().is_some_and(|(g, _)| *g == gen) {
            return;
        }
        let starts = self
            .laid
            .as_ref()
            .map(|l| {
                use unicode_segmentation::UnicodeSegmentation;
                l.text.grapheme_indices(true).map(|(i, _)| i as u32).collect()
            })
            .unwrap_or_default();
        self.graphemes = Some((gen, starts));
    }

    /// Move the caret to `to`: keeping the anchor when extending (Shift),
    /// collapsing otherwise.
    fn set_caret(&mut self, to: usize, extend: bool) {
        self.layout();
        let len = self.laid.as_ref().map_or(0, |l| l.text.len());
        let to = to.min(len);
        self.selection = Some(match (self.selection, extend) {
            (Some(sel), true) => Selection { anchor: sel.anchor, focus: to },
            _ => Selection { anchor: to, focus: to },
        });
    }

    /// Left/right (`dir` -1/1) by one grapheme, in logical order. Without
    /// Shift a selection collapses to the edge the move goes from.
    pub fn caret_step(&mut self, dir: i32, extend: bool) {
        let Some(sel) = self.selection else { return };
        self.ensure_graphemes();
        let starts = &self.graphemes.as_ref().unwrap().1;
        let from = if !extend && !sel.is_empty() {
            if dir < 0 {
                sel.range().start
            } else {
                sel.range().end
            }
        } else {
            sel.focus
        };
        let i = starts.partition_point(|&s| (s as usize) < from);
        let len = self.laid.as_ref().unwrap().text.len();
        let to = if dir < 0 {
            if i == 0 { 0 } else { starts[i - 1] as usize }
        } else {
            starts.get(i + 1).map_or(len, |&s| s as usize)
        };
        self.set_caret(to, extend);
    }

    /// Home/end of the logical line (the index's `\n` boundaries), or of the
    /// whole document with `document`.
    pub fn caret_home_end(&mut self, end: bool, extend: bool, document: bool) {
        let Some(sel) = self.selection else { return };
        self.layout();
        let text = &self.laid.as_ref().unwrap().text;
        let to = if document {
            if end { text.len() } else { 0 }
        } else {
            let at = sel.focus.min(text.len());
            if end {
                text[at..].find('\n').map_or(text.len(), |i| at + i)
            } else {
                text[..at].rfind('\n').map_or(0, |i| i + 1)
            }
        };
        self.set_caret(to, extend);
    }

    /// Every visual line of the document in page order as (top, height),
    /// plus the caret's line index and x within it. Walks runs, lines and
    /// clusters exactly like the painter, so Up/Down can move to the
    /// neighbouring line by index and hit-test only inside it.
    fn caret_lines(&mut self, at: usize) -> Option<(usize, f32, Vec<(f32, f32)>)> {
        self.layout();
        let laid = self.laid.as_ref()?;
        let at = at.min(laid.text.len());
        let mut lines: Vec<(f32, f32)> = Vec::new();
        let mut caret: Option<(usize, f32)> = None;
        for item in &laid.items {
            match item {
                Placed::Text(t) => {
                    for line in t.layout.lines() {
                        let metrics = line.metrics();
                        let top = t.y + metrics.block_min_coord;
                        let index = lines.len();
                        lines.push((top, metrics.line_height));
                        let r = t.index_range(line.text_range());
                        if caret.is_none() && t.range.start + r.start <= at && at <= t.range.start + r.end {
                            let mut run_offset = metrics.offset + metrics.inline_min_coord;
                            for run in line.runs() {
                                let mut pen = run_offset;
                                for cluster in run.visual_clusters() {
                                    let cr = t.index_range(cluster.text_range());
                                    if t.range.start + cr.start <= at && at <= t.range.start + cr.end {
                                        caret = Some((index, t.x + pen));
                                        break;
                                    }
                                    pen += cluster.advance();
                                }
                                run_offset += run.advance();
                            }
                            // Past every cluster (the line end): the line edge.
                            if caret.is_none() {
                                caret = Some((index, t.x + run_offset));
                            }
                        }
                    }
                }
                Placed::IndexOnly(i) => {
                    let index = lines.len();
                    lines.push((i.y, i.h.max(1.0)));
                    if caret.is_none() && i.range.start <= at && at <= i.range.end {
                        caret = Some((index, i.x));
                    }
                }
                _ => {}
            }
        }
        let (index, x) = caret?;
        Some((index, x, lines))
    }

    /// Up/down (`dir` -1/1) by one visual line at the caret's x. Past the
    /// document it clamps to its ends.
    pub fn caret_line(&mut self, dir: i32, extend: bool) {
        let Some(sel) = self.selection else { return };
        let Some((index, x, lines)) = self.caret_lines(sel.focus) else { return };
        let len = self.laid.as_ref().map_or(0, |l| l.text.len());
        let target = if dir > 0 { index + 1 } else { index.wrapping_sub(1) };
        let Some(&(top, height)) = lines.get(target) else {
            self.set_caret(if dir > 0 { len } else { 0 }, extend);
            return;
        };
        let to = self
            .position_at(x, top + height / 2.0)
            .unwrap_or(if dir > 0 { len } else { 0 });
        self.set_caret(to, extend);
    }

    /// Double click: select the word around `offset`.
    pub fn select_word_at(&mut self, offset: usize) {
        let (start, end) = self.word_at_cached(offset);
        self.selection = Some(Selection { anchor: start, focus: end });
    }

    /// Drag after a double click: extend the selection by whole words from
    /// the double-clicked word (`anchor`, its start) to the word under
    /// `focus`. The selection keeps its direction, so a following
    /// Shift+click extends from the end the drag went toward.
    pub fn extend_selection_by_word(&mut self, anchor: usize, focus: usize) {
        // The cached table, so a drag is a binary search, not a re-segment.
        self.ensure_words();
        let starts = &self.words.as_ref().unwrap().1;
        let text = &self.laid.as_ref().unwrap().text;
        let range = word_range_near_in(starts, text, anchor, focus);
        // Keep the drag direction: Shift+click afterwards extends from the
        // end the drag went toward.
        self.selection = Some(if focus >= anchor {
            Selection { anchor: range.start, focus: range.end }
        } else {
            Selection { anchor: range.end, focus: range.start }
        });
    }

    /// Triple click: select the text run under `offset` plus the separator it
    /// owns. Chromium's triple click selects the paragraph, list item, pre
    /// line, quote paragraph or table cell - one run each - and its copy
    /// carries those breaks.
    pub fn select_run_at(&mut self, offset: usize) {
        self.layout();
        let Some(laid) = &self.laid else { return };
        let len = laid.text.len();
        let offset = offset.min(len);
        let runs = || {
            laid.items.iter().filter_map(|item| match item {
                Placed::Text(t) => Some((t.range.clone(), t.suffix_len)),
                Placed::IndexOnly(i) => Some((i.range.clone(), 0)),
                _ => None,
            })
        };
        // The run containing offset, else the one ending there (a click just
        // past a line still selects it, as in Chromium), else the next one.
        let picked = runs()
            .find(|(r, _)| r.contains(&offset))
            .or_else(|| runs().filter(|(r, _)| r.end <= offset).last())
            .or_else(|| runs().find(|(r, _)| r.start >= offset));
        let Some((range, suffix)) = picked else { return };
        let start = range.start.min(len);
        let end = (range.end + suffix).min(len).max(start);
        self.selection = Some(Selection { anchor: start, focus: end });
    }

    pub fn selection_range(&self) -> Option<std::ops::Range<usize>> {
        let selection = self.selection?;
        (!selection.is_empty()).then(|| selection.range())
    }

    /// The selected text exactly as it appears in the document index.
    pub fn selection_text(&self) -> Option<String> {
        let laid = self.laid.as_ref()?;
        let range = clamp_range(&laid.text, self.selection?.range());
        if range.is_empty() {
            return None;
        }
        let mut text = laid.text[range.clone()].to_string();
        if laid.ends_at_exit && range.end == laid.text.len() {
            // The range end reaches a protected tail (a replaced element or
            // details summary exit), so Blink exits the page-chrome ancestors
            // after it (only with the contents pill laid out, which this view
            // models in `toc_exits`). Ordinary text ends before the range end
            // and gains nothing.
            text.push_str(&"\n".repeat(self.toc_exits));
        }
        Some(text)
    }

    /* ------------------------------- find ------------------------------- */

    pub fn find_is_open(&self) -> bool {
        self.find.is_some()
    }

    /// Ctrl+F: open the find bar on the current selection, if any, else
    /// empty. An already-open bar keeps its query. The document is laid out
    /// first: a selection made before a resize must still seed the query.
    pub fn open_find(&mut self) {
        self.layout();
        if self.find.is_some() {
            return;
        }
        // The exact index slice, newlines included: the query is matched
        // against that same index, so a multi-line selection can match.
        let query = self.selection_text().unwrap_or_default();
        self.find = Some(Find { query, ..Find::default() });
        self.refresh_find();
    }

    pub fn close_find(&mut self) {
        self.find = None;
    }

    /// Recompute matches for the current query, keep the current match in
    /// bounds, and reveal it: like a browser, typing jumps to the first match
    /// while every match stays highlighted. Empty query means no matches.
    fn refresh_find(&mut self) {
        self.layout();
        {
            let Some(laid) = &self.laid else { return };
            let Some(find) = &mut self.find else { return };
            find.matches = find_all(&laid.text, &find.query);
            find.gen = self.laid_gen;
            if find.matches.is_empty() {
                find.current = 0;
            } else {
                find.current = find.current.min(find.matches.len() - 1);
            }
        }
        self.reveal_current_match();
    }

    /// Type into the find query.
    pub fn find_type(&mut self, ch: char) {
        if let Some(find) = &mut self.find {
            find.query.push(ch);
            find.current = 0;
        }
        self.refresh_find();
    }

    pub fn find_backspace(&mut self) {
        if let Some(find) = &mut self.find {
            find.query.pop();
            find.current = 0;
        }
        self.refresh_find();
    }

    /// Keys while the find bar is open. Returns true when the key was
    /// consumed, so the caller does not also scroll or exit on it.
    fn find_key(&mut self, key: &tao::keyboard::Key<'_>, shift: bool) -> bool {
        use tao::keyboard::Key;
        match key {
            Key::Escape => self.close_find(),
            Key::Backspace => self.find_backspace(),
            Key::Enter if shift => self.find_previous(),
            Key::Enter => self.find_next(),
            Key::Character(text) => {
                for ch in text.chars() {
                    self.find_type(ch);
                }
            }
            _ => return false,
        }
        true
    }

    /// Move to the next match (wrapping) and scroll it into view.
    pub fn find_next(&mut self) {
        if let Some(find) = &mut self.find {
            if !find.matches.is_empty() {
                find.current = (find.current + 1) % find.matches.len();
            }
        }
        self.reveal_current_match();
    }

    /// Move to the previous match (wrapping) and scroll it into view.
    pub fn find_previous(&mut self) {
        if let Some(find) = &mut self.find {
            if !find.matches.is_empty() {
                find.current = (find.current + find.matches.len() - 1) % find.matches.len();
            }
        }
        self.reveal_current_match();
    }

    /// Scroll so the current match sits a third of the way down the window.
    fn reveal_current_match(&mut self) {
        self.layout();
        let (Some(find), Some(laid)) = (&self.find, &self.laid) else { return };
        let Some(range) = find.matches.get(find.current) else { return };
        // The match's own line: a paragraph is one text run spanning many
        // lines, so the run top would not reveal a match deep inside it. A
        // match starting in a separator falls through to the next run.
        let line_top = |t: &PlacedText, at: usize| {
            let local = t.layout_at(at.saturating_sub(t.range.start));
            t.layout
                .lines()
                .find(|line| line.text_range().contains(&local))
                .map(|line| t.y + line.metrics().content_block_min_coord)
                .unwrap_or(t.y)
        };
        let y = laid
            .items
            .iter()
            .find_map(|item| match item {
                Placed::Text(t) if t.range.contains(&range.start) => Some(line_top(t, range.start)),
                // A match in image alt text: reveal the image's box.
                Placed::IndexOnly(i) if i.range.contains(&range.start) => Some(i.y),
                _ => None,
            })
            .or_else(|| {
                laid.items.iter().find_map(|item| match item {
                    Placed::Text(t) if t.range.start >= range.start => Some(line_top(t, t.range.start)),
                    _ => None,
                })
            })
            .unwrap_or(0.0);
        let window = self.height as f32;
        let target = y - window / 3.0;
        let max = (self.content_height - window).max(0.0);
        self.scroll = target.clamp(0.0, max);
    }

    fn layout(&mut self) {
        if self.laid.is_some() {
            return;
        }
        let s = self.scale;
        // `.page{ max-width:860px; margin:0 auto; padding:40px 36px 96px }`:
        // the auto margins centre the page horizontally, the padding is
        // inside it and is NOT a centring offset. At 1100px the text column
        // starts at 120 (centring) + 36 (padding) = 156px, but the top of the
        // content is 40px, not 156.
        let page = (self.read_width * s).min(self.width as f32);
        let pad_x = PAGE_PAD_X * s;
        let pad_top = PAGE_PAD_TOP * s + self.top_inset + self.banner_height();
        let pad_bottom = PAGE_PAD_BOTTOM * s;
        let center = ((self.width as f32 - page) / 2.0).max(0.0);
        let column = (page - pad_x * 2.0).max(80.0 * s);
        let mut engine = std::mem::replace(&mut self.engine, Engine::new());
        let laid = engine.layout(
            &self.document,
            column,
            s * self.font_scale,
            self.base.as_deref(),
            &self.theme,
        );
        self.engine = engine;
        // Offset the content by the page's padding: pad_x horizontally,
        // pad_top vertically.
        let mut laid = laid;
        let offset_x = center + pad_x;
        for item in &mut laid.items {
            match item {
                Placed::Text(t) => {
                    t.x += offset_x;
                    t.y += pad_top;
                }
                Placed::Rect(r) => {
                    r.x += offset_x;
                    r.y += pad_top;
                }
                Placed::Image(i) => {
                    i.x += offset_x;
                    i.y += pad_top;
                }
                Placed::IndexOnly(i) => {
                    i.x += offset_x;
                    i.y += pad_top;
                }
                Placed::Line(l) => {
                    l.x1 += offset_x;
                    l.x2 += offset_x;
                    l.y1 += pad_top;
                    l.y2 += pad_top;
                }
            }
        }
        for b in &mut laid.blocks {
            b.y0 += pad_top;
            b.y1 += pad_top;
        }
        laid.height += pad_top;
        // Content height is the page box: top padding, content, bottom
        // padding. Computed once, after every offset.
        self.content_height = laid.height + pad_bottom;
        self.laid = Some(laid);
        self.laid_gen += 1;
        // The segment table belongs to the old text.
        self.words = None;
        self.graphemes = None;
    }

    /// The tab is the home screen: an empty document.
    pub fn home_active(&self) -> bool {
        self.document.blocks.is_empty()
    }

    pub fn paint(&mut self, pixmap: &mut Pixmap) {
        // The source view covers the document entirely.
        if self.source_view.is_some() {
            self.paint_source_view(pixmap);
            self.paint_confirm(pixmap);
            return;
        }
        if self.home_active() {
            self.paint_home(pixmap);
            self.paint_scrollbar(pixmap);
            self.paint_find_bar(pixmap);
            self.paint_confirm(pixmap);
            return;
        }
        self.layout();
        // A document or size change rebuilt the layout: recompute find
        // matches against the new text before painting any old range.
        if self.find.as_ref().is_some_and(|f| f.gen != self.laid_gen) {
            self.refresh_find();
        }
        // The same for annotations: their anchors, not their ranges, survive.
        if !self.anchors.is_empty() && self.annotation_gen != self.laid_gen {
            self.reanchor();
        }
        let scroll = self.scroll;
        let selection = self.selection_range();
        let matches = self.find.as_ref().map_or(&[][..], |f| f.matches.as_slice());
        let current = self.find.as_ref().and_then(|f| f.matches.get(f.current));
        paint_highlights(
            pixmap,
            self.laid.as_ref().unwrap(),
            &self.theme,
            scroll,
            &mut self.cache,
            selection.as_ref(),
            matches,
            current,
            &self.annotations,
        );
        self.paint_note_markers(pixmap);
        self.paint_scrollbar(pixmap);
        self.paint_cell(pixmap);
        self.paint_similar(pixmap);
        self.paint_annotation_chrome(pixmap);
        self.paint_annotation_editor(pixmap);
        self.paint_toc(pixmap);
        self.paint_find_bar(pixmap);
        self.paint_confirm(pixmap);
    }

    /// The page's `.ann-note-marker`: a small circle with a note glyph at
    /// the end of each highlight that carries a note.
    fn paint_note_markers(&mut self, out: &mut Pixmap) {
        let s = self.scale;
        let scroll = self.scroll;
        let noted: Vec<usize> = self
            .annotations
            .iter()
            .filter_map(|a| {
                let id = a.id?;
                let anchor = self.anchors.iter().find(|x| x.id == Some(id))?;
                (!anchor.note.is_empty()).then_some(a.range.end)
            })
            .collect();
        if noted.is_empty() {
            return;
        }
        let theme = self.theme;
        let r = 8.5 * s;
        for end in noted {
            let Some((x, y, h)) = self.point_at_offset(end) else { continue };
            let (cx, cy) = (x + r, y + h - r - scroll);
            if cy + r < 0.0 || cy - r > self.height as f32 {
                continue;
            }
            let mut pb = PathBuilder::new();
            let n = 24;
            for k in 0..=n {
                let a = k as f32 / n as f32 * std::f32::consts::TAU;
                let (px, py) = (cx + r * a.cos(), cy + r * a.sin());
                if k == 0 {
                    pb.move_to(px, py);
                } else {
                    pb.line_to(px, py);
                }
            }
            if let Some(path) = pb.finish() {
                let mut fill = Paint::default();
                fill.set_color_rgba8(theme.quote[0], theme.quote[1], theme.quote[2], 87);
                out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            }
            let mut ink = Paint::default();
            ink.set_color_rgba8(theme.fg[0], theme.fg[1], theme.fg[2], 255);
            for k in 0..3 {
                let width = if k == 2 { 5.0 } else { 9.0 } * s;
                if let Some(line) =
                    tiny_skia::Rect::from_xywh(cx - 4.5 * s, cy - 2.5 * s + k as f32 * 2.5 * s, width, s)
                {
                    out.fill_rect(line, &ink, Transform::identity(), None);
                }
            }
        }
    }

    /// The scrollbar: a thumb for the current scroll offset, drawn whenever
    /// the content exceeds the window (documents and the home screen alike).
    fn paint_scrollbar(&self, pixmap: &mut Pixmap) {
        if self.content_height <= self.height as f32 {
            return;
        }
        let s = self.scale;
        let track_h = (self.height as f32 - self.top_inset).max(1.0);
        let thumb_h = (track_h * track_h / self.content_height).max(32.0 * s);
        let thumb_y = self.top_inset
            + (track_h - thumb_h) * self.scroll / (self.content_height - track_h).max(1.0);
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

    /// The annotation palette: colour swatches, a note button, a delete icon,
    /// and the note field when expanded. Drawn over the document; fills the
    /// hit rects the click handler reads.
    fn paint_annotation_editor(&mut self, out: &mut Pixmap) {
        let Some(editor) = &self.annotation_editor else { return };
        let s = self.scale;
        let theme = self.theme;
        let dark = Theme::is_dark(theme.bg);
        let (anchor_x, anchor_y) = (editor.x, editor.y);
        let current = editor.color;
        let armed = editor.armed;
        let note_focused = editor.note_focused;
        let draft = editor.draft.clone();
        let caret = editor.caret;

        let card_w = 258.0 * s;
        let row_h = 24.0 * s;
        let field_h = 24.0 * s;
        let card_h = 20.0 * s + row_h + if note_focused { 8.0 * s + field_h } else { 0.0 };
        let x = (anchor_x + 12.0 * s)
            .min(self.width as f32 - card_w - 8.0 * s)
            .max(8.0 * s);
        let y = (anchor_y + 18.0 * s)
            .min(self.height as f32 - card_h - 8.0 * s)
            .max(8.0 * s);
        let Some(card) = tiny_skia::Rect::from_xywh(x, y, card_w, card_h) else { return };
        if let Some(path) = rounded_rect_path(card, 7.0 * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }

        let mut hits = Vec::new();
        let mut cx = x + 10.0 * s;
        let sw = 16.0 * s;
        let cy = y + 10.0 * s + (row_h - sw) / 2.0;
        for name in ANNOTATION_COLORS {
            let [r, g, b, _] = annotation_color(name, dark);
            let Some(rect) = tiny_skia::Rect::from_xywh(cx, cy, sw, sw) else { continue };
            let mut fill = Paint::default();
            fill.set_color_rgba8(r, g, b, 255);
            if let Some(path) = rounded_rect_path(rect, 3.0 * s) {
                out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                if *name == current {
                    let mut ring = Paint::default();
                    ring.set_color_rgba8(theme.fg[0], theme.fg[1], theme.fg[2], 255);
                    let line = tiny_skia::Stroke { width: 1.5 * s, ..Default::default() };
                    out.stroke_path(&path, &ring, &line, Transform::identity(), None);
                }
            }
            hits.push((rect, AnnAction::Color(name)));
            cx += sw + 6.0 * s;
        }

        // The note button expands the note field.
        let note_w = 42.0 * s;
        let Some(note_rect) =
            tiny_skia::Rect::from_xywh(cx + 4.0 * s, y + 10.0 * s + (row_h - 18.0 * s) / 2.0, note_w, 18.0 * s)
        else {
            return;
        };
        if let Some(path) = rounded_rect_path(note_rect, 4.0 * s) {
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        let label_size = BODY * 0.72 * s;
        let label_h =
            self.engine.text_layout("note", note_w, label_size, SANS, color(theme.fg), &[], 1.2).height();
        let _ = self.paint_line(
            out,
            "note",
            label_size,
            SANS,
            color(theme.fg),
            note_rect.x() + 5.0 * s,
            note_rect.y() + (note_rect.height() - label_h) / 2.0,
            note_w - 8.0 * s,
        );
        hits.push((note_rect, AnnAction::Note));

        // Delete: the first click arms it, the second confirms.
        let del = 18.0 * s;
        let Some(del_rect) =
            tiny_skia::Rect::from_xywh(x + card_w - 10.0 * s - del, y + 10.0 * s + (row_h - del) / 2.0, del, del)
        else {
            return;
        };
        if let Some(path) = rounded_rect_path(del_rect, 4.0 * s) {
            let mut fill = Paint::default();
            let edge = if armed { [200, 40, 40] } else { theme.border };
            fill.set_color_rgba8(edge[0], edge[1], edge[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
        }
        let x_size = BODY * 0.7 * s;
        let ink = color([250, 247, 241]);
        let x_h = self.engine.text_layout("×", del, x_size, SANS, ink, &[], 1.2).height();
        let _ = self.paint_line(
            out,
            "×",
            x_size,
            SANS,
            ink,
            del_rect.x() + 4.0 * s,
            del_rect.y() + (del_rect.height() - x_h) / 2.0,
            del_rect.width() - 4.0 * s,
        );
        hits.push((del_rect, AnnAction::Delete));

        if note_focused {
            let fy = y + 10.0 * s + row_h + 8.0 * s;
            let fw = card_w - 20.0 * s;
            if let Some(field) = tiny_skia::Rect::from_xywh(x + 10.0 * s, fy, fw, field_h) {
                if let Some(path) = rounded_rect_path(field, 4.0 * s) {
                    let mut stroke = Paint::default();
                    stroke.set_color_rgba8(theme.fg[0], theme.fg[1], theme.fg[2], 255);
                    let line = tiny_skia::Stroke { width: s, ..Default::default() };
                    out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
                }
                let size = BODY * 0.78 * s;
                let ty = fy + 3.0 * s;
                let _ = self.paint_line(
                    out,
                    &draft,
                    size,
                    SANS,
                    color(theme.fg),
                    field.x() + 6.0 * s,
                    ty,
                    fw - 12.0 * s,
                );
                let prefix = &draft[..char_to_byte(&draft, caret)];
                let caret_x = field.x()
                    + 6.0 * s
                    + self
                        .engine
                        .text_layout(prefix, fw, size, SANS, color(theme.fg), &[], 1.4)
                        .width();
                let mut paint = Paint::default();
                paint.set_color_rgba8(theme.fg[0], theme.fg[1], theme.fg[2], 255);
                if let Some(r) = tiny_skia::Rect::from_xywh(caret_x, ty, s.max(1.0), size * 1.4) {
                    out.fill_rect(r, &paint, Transform::identity(), None);
                }
            }
        }
        if let Some(editor) = self.annotation_editor.as_mut() {
            editor.hits = hits;
        }
    }

    /// The annotation chrome over the document: the propose button under a
    /// selection, the count badge and the annotations panel. Fills their hit
    /// rects for the click handler.
    fn paint_annotation_chrome(&mut self, out: &mut Pixmap) {
        let s = self.scale;
        let theme = self.theme;
        let accent = accent(theme);
        let (w, h) = (self.width as f32, self.height as f32);
        let fg = color(theme.fg);
        let quote = color(theme.quote);
        let label_size = BODY * 0.72 * s;

        // Propose: a small button under the end of a non-empty selection.
        // Inert in edit mode: the cell owns the interaction there.
        self.propose_rect = None;
        let selection = self
            .selection_range()
            .filter(|r| r.end > r.start && !self.edit_mode);
        if let (Some(range), None) = (selection, self.annotation_editor.as_ref()) {
            let point = match self.point_at_offset(range.end) {
                Some(p) => Some(p),
                None => self.point_at_offset(range.start),
            };
            if let Some((x, y, lh)) = point {
                let text = "Highlight";
                let lw =
                    self.engine.text_layout(text, 1.0e6, label_size, SANS, fg, &[], 1.2).width();
                let th =
                    self.engine.text_layout(text, 1.0e6, label_size, SANS, fg, &[], 1.2).height();
                let bw = lw + 14.0 * s;
                let bh = 20.0 * s;
                let bx = (x + 6.0 * s).min(w - bw - 8.0 * s).max(8.0 * s);
                let by = (y + lh + 3.0 * s).min(h - bh - 8.0 * s).max(8.0 * s);
                if let Some(rect) = tiny_skia::Rect::from_xywh(bx, by, bw, bh) {
                    if let Some(path) = rounded_rect_path(rect, 5.0 * s) {
                        let mut fill = Paint::default();
                        fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
                        out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                        let mut stroke = Paint::default();
                        stroke.set_color_rgba8(accent[0], accent[1], accent[2], 255);
                        let line = tiny_skia::Stroke { width: s, ..Default::default() };
                        out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
                    }
                    let _ = self.paint_line(
                        out,
                        text,
                        label_size,
                        SANS,
                        fg,
                        bx + (bw - lw) / 2.0,
                        by + (bh - th) / 2.0,
                        bw - 4.0 * s,
                    );
                    self.propose_rect = Some(rect);
                }
            }
        }

        // Badge: the highlight count at the bottom-right; toggles the panel.
        self.badge_rect = None;
        let count = self.annotations.len();
        let mut badge_top = h;
        if count > 0 {
            let text = format!("{count} highlight{}", if count == 1 { "" } else { "s" });
            let tw =
                self.engine.text_layout(&text, 1.0e6, label_size, SANS, quote, &[], 1.2).width();
            let th =
                self.engine.text_layout(&text, 1.0e6, label_size, SANS, quote, &[], 1.2).height();
            let bw = tw + 20.0 * s;
            let bh = 20.0 * s;
            let bx = w - bw - 16.0 * s;
            let by = h - bh - 16.0 * s;
            if let Some(rect) = tiny_skia::Rect::from_xywh(bx, by, bw, bh) {
                if let Some(path) = rounded_rect_path(rect, 10.0 * s) {
                    let mut fill = Paint::default();
                    fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
                    out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                    let mut stroke = Paint::default();
                    let edge: [u8; 4] = if self.annotation_panel {
                        accent
                    } else {
                        [theme.border[0], theme.border[1], theme.border[2], 255]
                    };
                    stroke.set_color_rgba8(edge[0], edge[1], edge[2], 255);
                    let line = tiny_skia::Stroke { width: s, ..Default::default() };
                    out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
                }
                let _ = self.paint_line(
                    out,
                    &text,
                    label_size,
                    SANS,
                    quote,
                    bx + 10.0 * s,
                    by + (bh - th) / 2.0,
                    bw - 4.0 * s,
                );
                self.badge_rect = Some(rect);
                badge_top = by;
            }
        }

        // Panel: the highlights and notes, above the badge.
        self.panel_hits.clear();
        if !self.annotation_panel || count == 0 {
            return;
        }
        let pw = 300.0 * s;
        let row_h = 34.0 * s;
        let max_rows = (((h * 0.5) - 16.0 * s) / row_h).floor().max(1.0) as usize;
        let rows = count.min(max_rows);
        let ph = rows as f32 * row_h + 16.0 * s;
        let px = w - pw - 16.0 * s;
        let py = badge_top - 8.0 * s - ph;
        let Some(card) = tiny_skia::Rect::from_xywh(px, py, pw, ph) else { return };
        if let Some(path) = rounded_rect_path(card, 8.0 * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        let entries: Vec<(String, String, [u8; 4])> = (0..rows)
            .map(|i| {
                let painted = &self.annotations[i];
                let loaded = self.anchors.iter().find(|a| a.id == painted.id);
                (
                    loaded.map(|a| a.anchor.exact.clone()).unwrap_or_default(),
                    loaded.map(|a| a.note.clone()).unwrap_or_default(),
                    painted.color,
                )
            })
            .collect();
        let one_line = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
        for (i, (exact, note, color)) in entries.iter().enumerate() {
            let ry = py + 8.0 * s + i as f32 * row_h;
            let Some(rect) = tiny_skia::Rect::from_xywh(px + 2.0 * s, ry, pw - 4.0 * s, row_h)
            else {
                continue;
            };
            let mut dot = Paint::default();
            dot.set_color_rgba8(color[0], color[1], color[2], 255);
            if let Some(d) =
                tiny_skia::Rect::from_xywh(px + 12.0 * s, ry + row_h / 2.0 - 4.0 * s, 8.0 * s, 8.0 * s)
            {
                out.fill_rect(d, &dot, Transform::identity(), None);
            }
            let exact = one_line(exact);
            let note = one_line(note);
            let _ = self.paint_line(
                out,
                &exact,
                BODY * 0.8 * s,
                SANS,
                fg,
                px + 26.0 * s,
                ry + 4.0 * s,
                pw - 36.0 * s,
            );
            if !note.is_empty() {
                let _ = self.paint_line(
                    out,
                    &note,
                    BODY * 0.7 * s,
                    SANS,
                    quote,
                    px + 26.0 * s,
                    ry + 18.0 * s,
                    pw - 36.0 * s,
                );
            }
            self.panel_hits.push((rect, i));
        }
    }

    /// Lay out and paint one line of home-screen text, clipped to `max_w`;
    /// returns the line height.
    #[allow(clippy::too_many_arguments)]
    fn paint_line(
        &mut self,
        out: &mut Pixmap,
        text: &str,
        size: f32,
        family: &str,
        brush: Brush,
        x: f32,
        y: f32,
        max_w: f32,
    ) -> f32 {
        let layout = self.engine.text_layout(text, max_w, size, family, brush, &[], 1.4);
        let h = layout.height();
        let placed = PlacedText {
            x,
            y,
            layout,
            range: 0..0,
            extent: (0.0, 0.0),
            pad_top: 0.0,
            pad_bottom: 0.0,
            suffix_len: 0,
            paint_text: None,
            math: Vec::new(),
        };
        paint_text(out, &placed, 0.0, &mut self.cache, Some((x, x + max_w)));
        h
    }

    /// The home screen of an empty tab: the welcome copy, the saved-document
    /// search field and the recent/search rows (the page's `.empty` panel).
    /// Fills the hit rects the click handler reads, and the content height
    /// the scroll keys clamp to.
    fn paint_home(&mut self, out: &mut Pixmap) {
        let s = self.scale;
        let theme = self.theme;
        let w = self.width as f32;
        let left = PAGE_PAD_X * s;
        let max_w = (w - 2.0 * left).max(120.0);
        let top = self.top_inset;
        let scroll = self.scroll;
        let fg = color(theme.fg);
        let quote = color(theme.quote);
        let mut y = top + PAGE_PAD_TOP * s - scroll;

        // Welcome copy (the page's `.drop`).
        y += self.paint_line(out, "Paste anything — Ctrl+V", BODY * 1.7 * s, SERIF, fg, left, y, max_w);
        y += 6.0 * s;
        y += self.paint_line(
            out,
            "markdown text  •  a copied .md file  •  a file path  •  a URL",
            BODY * 0.86 * s,
            SANS,
            quote,
            left,
            y,
            max_w,
        );
        y += 14.0 * s;

        // Browse files button.
        let browse_w = 150.0 * s;
        let browse_h = 30.0 * s;
        self.home.browse_rect = tiny_skia::Rect::from_xywh(left, y, browse_w, browse_h);
        if let Some(rect) = self.home.browse_rect {
            if let Some(path) = rounded_rect_path(rect, 6.0 * s) {
                let mut fill = Paint::default();
                fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
                out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                let mut stroke = Paint::default();
                stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
                let line = tiny_skia::Stroke { width: s, ..Default::default() };
                out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
            }
            let label = BODY * 0.85 * s;
            let h = self.engine.text_layout("Browse files…", browse_w - 24.0 * s, label, SANS, fg, &[], 1.4).height();
            let _ = self.paint_line(
                out,
                "Browse files…",
                label,
                SANS,
                fg,
                left + 12.0 * s,
                y + (browse_h - h) / 2.0,
                browse_w - 24.0 * s,
            );
        }
        y += browse_h + 22.0 * s;

        // Saved documents heading and search field.
        y += self.paint_line(out, "Saved documents", BODY * 1.05 * s, SERIF, fg, left, y, max_w);
        y += 10.0 * s;
        let field_h = 30.0 * s;
        let field_w = max_w.min(520.0 * s);
        self.home.search_rect = tiny_skia::Rect::from_xywh(left, y, field_w, field_h);
        if let Some(rect) = self.home.search_rect {
            if let Some(path) = rounded_rect_path(rect, 6.0 * s) {
                let mut fill = Paint::default();
                fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
                out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                let mut stroke = Paint::default();
                let edge = if self.home.focused { theme.fg } else { theme.border };
                stroke.set_color_rgba8(edge[0], edge[1], edge[2], 255);
                let line = tiny_skia::Stroke { width: s, ..Default::default() };
                out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
            }
            let query = self.home.query.clone();
            let caret = self.home.caret;
            let focused = self.home.focused;
            let (text, brush) = if query.is_empty() {
                ("Search title or content…", quote)
            } else {
                (query.as_str(), fg)
            };
            let size = BODY * 0.85 * s;
            let h = self.engine.text_layout(text, field_w - 20.0 * s, size, SANS, brush, &[], 1.4).height();
            let ty = y + (field_h - h) / 2.0;
            let _ = self.paint_line(out, text, size, SANS, brush, left + 10.0 * s, ty, field_w - 20.0 * s);
            if focused {
                let prefix = &query[..char_to_byte(&query, caret)];
                let caret_x = left
                    + 10.0 * s
                    + self.engine.text_layout(prefix, field_w, size, SANS, fg, &[], 1.4).width();
                let mut paint = Paint::default();
                paint.set_color_rgba8(theme.fg[0], theme.fg[1], theme.fg[2], 255);
                if let Some(r) = tiny_skia::Rect::from_xywh(caret_x, ty, s.max(1.0), h) {
                    out.fill_rect(r, &paint, Transform::identity(), None);
                }
            }
        }
        y += field_h + 14.0 * s;

        // Result rows, or the empty/error message.
        let rows = self.home.rows.clone();
        let error = self.home.error.clone();
        let query = self.home.query.trim().to_string();
        if let Some(err) = error {
            y += self.paint_line(out, &err, BODY * 0.85 * s, SANS, quote, left, y, max_w);
        } else if rows.is_empty() {
            let msg = if query.is_empty() {
                "No saved documents yet. Save one with Ctrl+S.".to_string()
            } else {
                format!("No saved documents match “{query}”.")
            };
            y += self.paint_line(out, &msg, BODY * 0.85 * s, SANS, quote, left, y, max_w);
        }
        for (i, row) in rows.iter().enumerate() {
            let title_size = BODY * 0.95 * s;
            let small = BODY * 0.78 * s;
            let row_top = y;
            y += self.paint_line(out, &row.title, title_size, SANS, fg, left, y, max_w - 30.0 * s);
            // Right-aligned relative time on the title line.
            let meta_w = self.engine.text_layout(&row.meta, 1.0e6, small, SANS, quote, &[], 1.4).width();
            let _ = self.paint_line(
                out,
                &row.meta,
                small,
                SANS,
                quote,
                left + max_w - meta_w - 24.0 * s,
                row_top + (title_size - small) * 0.7,
                meta_w + 1.0,
            );
            let snippet: String = row.snippet.chars().take(120).collect();
            y += self.paint_line(out, &snippet, small, SANS, quote, left, y, max_w - 24.0 * s);
            y += 6.0 * s;
            let mut rule = Paint::default();
            rule.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            if let Some(r) = tiny_skia::Rect::from_xywh(left, y, max_w, s) {
                out.fill_rect(r, &rule, Transform::identity(), None);
            }
            y += 8.0 * s;
            self.home.rows[i].rect = tiny_skia::Rect::from_xywh(left, row_top, max_w, y - row_top);
            let armed = self.home.armed(i);
            let (label, btn_w) = if armed { ("Delete?", 52.0 * s) } else { ("×", 18.0 * s) };
            self.home.rows[i].delete_rect =
                tiny_skia::Rect::from_xywh(left + max_w - btn_w, row_top, btn_w, 18.0 * s);
            if let Some(r) = self.home.rows[i].delete_rect {
                let ink = if armed { color([166, 76, 64]) } else { quote };
                let size = if armed { BODY * 0.8 * s } else { BODY * s };
                let _ = self.paint_line(
                    out,
                    label,
                    size,
                    SANS,
                    ink,
                    r.x() + 4.0 * s,
                    r.y(),
                    r.width() - 4.0 * s,
                );
            }
        }
        // The scrollable extent: everything painted plus the page bottom pad.
        self.content_height = (y - top + scroll) + PAGE_PAD_BOTTOM * s;
    }

    /// The find bar: a card at the top-right with the query, a caret, and
    /// `n/m` (or `no results`). Drawn last so it floats over the document.
    fn paint_find_bar(&mut self, out: &mut Pixmap) {
        let Some(find) = &self.find else { return };
        let s = self.scale;
        let theme = self.theme;
        let width = self.width as f32;
        let margin = 12.0 * s;
        let bar_w = (340.0 * s).min(width - margin * 2.0);
        let bar_h = 34.0 * s;
        // Clear of the scrollbar's 8px track.
        let x0 = width - bar_w - margin - 10.0 * s;
        let y0 = margin + self.top_inset;
        let Some(rect) = tiny_skia::Rect::from_xywh(x0, y0, bar_w, bar_h) else { return };
        if let Some(path) = rounded_rect_path(rect, 8.0 * s) {
            let mut fill = Paint::default();
            fill.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
            out.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            stroke.anti_alias = true;
            let line = tiny_skia::Stroke {
                width: s,
                ..Default::default()
            };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        let pad = 10.0 * s;
        let counter = if find.query.is_empty() {
            String::new()
        } else if find.matches.is_empty() {
            "no results".to_string()
        } else {
            format!("{}/{}", find.current + 1, find.matches.len())
        };
        let counter_w = if counter.is_empty() {
            0.0
        } else {
            self.engine
                .text_layout(&counter, bar_w, 12.0, SANS, color(theme.quote), &[], 1.4)
                .width()
        };
        let query_w = (bar_w - pad * 3.0 - counter_w).max(0.0);
        let brush = if find.query.is_empty() {
            color(theme.quote)
        } else {
            color(theme.fg)
        };
        // The bar is one line: newlines show as spaces and only the last
        // MAX_BAR_QUERY_CHARS are considered, taken from the end backwards so
        // the cost is O(1) in the query length (a query can be the whole
        // document). Matching always uses the full query.
        let mut tail: Vec<char> = find
            .query
            .chars()
            .rev()
            .take(MAX_BAR_QUERY_CHARS)
            .collect();
        tail.reverse();
        let shown: String = if find.query.is_empty() {
            "Find…".to_string()
        } else {
            tail.into_iter()
                .map(|c| if c == '\n' { ' ' } else { c })
                .collect()
        };
        // The query is a text field: it follows its content's direction
        // (`Auto`), unlike document text, whose base is the app's LTR.
        let query = self.engine.text_layout_full(
            &shown,
            1.0e6,
            14.0,
            SANS,
            brush,
            &[],
            1.4,
            Alignment::Start,
            parley::BaseDirection::Auto,
        );
        let query_ink = query.width();
        // A Start-aligned line offset is zero for LTR but the full remaining
        // width for RTL (the paragraph starts at the right edge), so anchor by
        // the line's own offset instead of assuming x = 0. The base direction
        // is the paragraph's, not the first visual run's: a base-RTL query
        // ending in Latin has an LTR run leftmost.
        let line = query.lines().next();
        let offset = line.map_or(0.0, |l| l.metrics().offset);
        let rtl = query.is_rtl();
        let (caret_layout, last_run) = line.map_or((0.0, (0.0, 0.0)), |l| line_caret(&l));
        let (area0, area1) = (x0 + pad, x0 + pad + query_w);
        let (text_x, caret_x) = find_bar_anchor(
            offset,
            query_ink,
            caret_layout,
            last_run,
            (area0, area1),
            rtl,
        );
        let text_y = y0 + (bar_h - query.height()) / 2.0;
        let placed = PlacedText {
            x: text_x,
            y: text_y,
            layout: query,
            range: 0..0,
            extent: (0.0, 0.0),
            pad_top: 0.0,
            pad_bottom: 0.0,
            suffix_len: 0,
            paint_text: None,
            math: Vec::new(),
        };
        paint_text(out, &placed, 0.0, &mut self.cache, Some((area0, area1)));
        if !find.query.is_empty() {
            // Caret at the logical end of the query.
            let mut caret = Paint::default();
            caret.set_color_rgba8(theme.fg[0], theme.fg[1], theme.fg[2], 255);
            if let Some(rect) = tiny_skia::Rect::from_xywh(caret_x + s, y0 + 9.0 * s, s, bar_h - 18.0 * s) {
                out.fill_rect(rect, &caret, Transform::identity(), None);
            }
        }
        if !counter.is_empty() {
            let counter_layout =
                self.engine
                    .text_layout(&counter, bar_w, 12.0, SANS, color(theme.quote), &[], 1.4);
            let placed = PlacedText {
                x: x0 + bar_w - pad - counter_layout.width(),
                y: y0 + (bar_h - counter_layout.height()) / 2.0,
                layout: counter_layout,
                range: 0..0,
                extent: (0.0, 0.0),
                pad_top: 0.0,
                pad_bottom: 0.0,
                suffix_len: 0,
                paint_text: None,
                math: Vec::new(),
                };
            paint_text(out, &placed, 0.0, &mut self.cache, None);
        }
    }

    pub fn scroll_top(&mut self) {
        self.scroll = 0.0;
    }
}

/// The annotation highlight colour for a stored slot name, matching the
/// WebView's defaults and alpha (`ANN_DEFAULT_LIGHT`/`DARK`, `::highlight`
/// at .52/.62). The palette moves into the native window's prefs later.
fn annotation_color(name: &str, dark: bool) -> [u8; 4] {
    let (r, g, b) = match (name, dark) {
        ("yellow", false) => (0xe6, 0xb9, 0x3c),
        ("green", false) => (0x7c, 0xae, 0x78),
        ("blue", false) => (0x5d, 0x94, 0xc7),
        ("pink", false) => (0xc3, 0x78, 0x8f),
        ("purple", false) => (0x9b, 0x83, 0xc9),
        ("yellow", true) => (0xf0, 0xc8, 0x5a),
        ("green", true) => (0x8f, 0xca, 0x89),
        ("blue", true) => (0x7c, 0xb9, 0xe9),
        ("pink", true) => (0xe4, 0x96, 0xac),
        ("purple", true) => (0xb3, 0x9a, 0xe4),
        // Unknown slot: a neutral accent, never invisible.
        _ => (0x80, 0x80, 0x80),
    };
    [r, g, b, if dark { 158 } else { 133 }]
}

/// The native window's tabs: one `NativeView` per tab (its own document,
/// scroll, selection, find and annotations), with one active. Derefs to the
/// active tab, so the window code reads as a single-document window.
pub struct Tabs {
    tabs: Vec<NativeView>,
    active: usize,
    /// The inline tab-title editor, when open.
    pub renaming: Option<Rename>,
    /// The last tab-card click, for double-click detection.
    last_tab_click: Option<(std::time::Instant, usize)>,
}

impl Tabs {
    pub fn new(view: NativeView) -> Self {
        Self {
            tabs: vec![view],
            active: 0,
            renaming: None,
            last_tab_click: None,
        }
    }

    /// For the tab strip painting (the next slice).
    #[allow(dead_code)]
    pub fn views(&self) -> &[NativeView] {
        &self.tabs
    }

    /// The active tab's theme background: new tabs match the current theme.
    fn tab_background(&self) -> (u8, u8, u8, u8) {
        let t = self.tabs[self.active].theme;
        (t.bg[0], t.bg[1], t.bg[2], 255)
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    /// Open a file in a new tab (a drop), focusing it.
    pub fn open_path(&mut self, path: &std::path::Path) -> Result<(), String> {
        let mut view = NativeView::new("", String::new(), self.tab_background());
        view.open_path(path)?;
        self.tabs.push(view);
        self.active = self.tabs.len() - 1;
        Ok(())
    }

    /// Open a path into the active tab (a paste on an empty tab replaces it,
    /// the page's rule) - the file's directory becomes its media base.
    pub fn open_path_into_active(&mut self, path: &std::path::Path) -> Result<(), String> {
        self.tabs[self.active].open_path(path)
    }

    /// Drop a deleted document's row from every tab's home list: the page
    /// purges all views, so a stale home page cannot resurrect the entry.
    pub fn purge_home_row(&mut self, id: i64) {
        for tab in &mut self.tabs {
            tab.home.rows.retain(|r| r.id != id);
        }
    }

    pub fn active(&self) -> usize {
        self.active
    }

    /// Focus tab `i`, if it exists.
    pub fn activate(&mut self, i: usize) {
        if i < self.tabs.len() {
            self.active = i;
        }
    }

    /// Open a document in a new tab and focus it (the "+" and the tests;
    /// the strip that calls it is the next slice).
    #[allow(dead_code)]
    pub fn open(&mut self, text: &str, name: String) {
        self.tabs.push(NativeView::new(text, name, self.tab_background()));
        self.active = self.tabs.len() - 1;
    }

    /// Close tab `i`. The last tab never leaves the window: closing it resets
    /// it to a fresh empty tab, as the page does. Returns whether anything
    /// changed.
    pub fn close(&mut self, i: usize) -> bool {
        if i >= self.tabs.len() {
            return false;
        }
        if self.tabs.len() == 1 {
            self.tabs[0].set_document("", String::new());
            self.tabs[0].base = None;
            return true;
        }
        self.tabs.remove(i);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if i < self.active {
            self.active -= 1;
        }
        true
    }

    /// The title of tab `i` (`mdview` when it has no file name).
    pub fn title(&self, i: usize) -> &str {
        if self.tabs[i].name.is_empty() {
            "mdview"
        } else {
            &self.tabs[i].name
        }
    }

    /// A click on tab `i`'s card: activate it, and a second click on the same
    /// card within the system double-click interval starts renaming it (the
    /// page's double-click rename).
    pub fn click_tab(&mut self, i: usize) {
        let now = std::time::Instant::now();
        let interval = double_click_limits().0;
        let repeat = self.last_tab_click.is_some_and(|(then, last)| {
            last == i && now.checked_duration_since(then).is_some_and(|d| d < interval)
        });
        self.last_tab_click = Some((now, i));
        self.activate(i);
        if repeat {
            self.start_rename(i);
        }
    }

    /// Edit tab `i`'s title inline, caret at the end.
    pub fn start_rename(&mut self, i: usize) {
        if i < self.tabs.len() {
            let draft = self.tabs[i].name.clone();
            let caret = draft.chars().count();
            self.renaming = Some(Rename { tab: i, draft, caret });
        }
    }

    /// The tab-title editor's keys. Enter/Tab commit (the caller writes the
    /// name to the store on `RenameCommit`), Escape cancels, and printable
    /// keys edit at the caret with the usual movement keys.
    pub fn rename_key(
        &mut self,
        key: &tao::keyboard::Key<'_>,
        modifiers: tao::keyboard::ModifiersState,
    ) -> KeyAction {
        use tao::keyboard::Key;
        if self.renaming.is_none() {
            return KeyAction::Ignored;
        }
        let ctrl = modifiers.control_key() || modifiers.super_key();
        match key {
            Key::Enter | Key::Tab => {
                let Rename { tab, draft, .. } = self.renaming.take().expect("checked above");
                let name = draft.trim();
                if !name.is_empty() {
                    self.tabs[tab].name = name.chars().take(48).collect();
                }
                self.active = tab;
                self.last_tab_click = None;
                return KeyAction::RenameCommit;
            }
            Key::Escape => {
                self.renaming = None;
                self.last_tab_click = None;
                return KeyAction::Redraw;
            }
            _ => {}
        }
        if let Some(rename) = self.renaming.as_mut() {
            field_edit(&mut rename.draft, &mut rename.caret, key, ctrl);
        }
        KeyAction::Redraw
    }

    /// Load the home list lazily: an empty tab with no rows yet loads the
    /// recent documents once (the page loads it when the tab is created).
    pub fn ensure_home_loaded(&mut self, store: &crate::db::Store) {
        if self.home_active()
            && self.home.rows.is_empty()
            && self.home.query.is_empty()
            && self.home.error.is_none()
        {
            let _ = self.home.load(store);
        }
    }

    /// Keys while the home search field is focused: editing reloads the
    /// list, Enter opens the first result, Escape leaves the field.
    fn home_key(
        &mut self,
        key: &tao::keyboard::Key<'_>,
        modifiers: tao::keyboard::ModifiersState,
    ) -> KeyAction {
        use tao::keyboard::Key;
        match key {
            Key::Escape => {
                self.home.focused = false;
                KeyAction::Redraw
            }
            Key::Enter => {
                if self.home.rows.is_empty() {
                    KeyAction::Redraw
                } else {
                    KeyAction::HomeOpen(0)
                }
            }
            _ => {
                let ctrl = modifiers.control_key() || modifiers.super_key();
                if self.home.edit(key, ctrl) {
                    KeyAction::HomeSearch
                } else {
                    KeyAction::Redraw
                }
            }
        }
    }

    /// A click on the home screen at (x, y). Rects come from the last paint.
    pub fn home_click(&mut self, x: f32, y: f32) -> HomeHit {
        let inside = |r: Option<tiny_skia::Rect>| {
            r.is_some_and(|r| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom())
        };
        if inside(self.home.search_rect) {
            self.home.focused = true;
            return HomeHit::Search;
        }
        if inside(self.home.browse_rect) {
            return HomeHit::Browse;
        }
        for (i, row) in self.home.rows.iter().enumerate() {
            if inside(row.delete_rect) {
                return HomeHit::Delete(i);
            }
            if inside(row.rect) {
                return HomeHit::Open(i);
            }
        }
        self.home.focused = false;
        HomeHit::Blur
    }

    /// Apply a palette click to the view state: recolour, expand the note
    /// field, arm or confirm delete. The store change it implies is the
    /// caller's to perform (`PaletteChange`).
    pub fn palette_click(&mut self, action: AnnAction) -> PaletteChange {
        match action {
            AnnAction::Color(name) => {
                if let Some(e) = &mut self.annotation_editor {
                    e.color = name;
                }
                PaletteChange::Update
            }
            AnnAction::Note => {
                if let Some(e) = &mut self.annotation_editor {
                    e.note_focused = true;
                }
                PaletteChange::None
            }
            AnnAction::Delete => {
                if self.annotation_editor.as_ref().is_some_and(|e| e.armed) {
                    let id = self.annotation_editor.take().map(|e| e.id);
                    id.map_or(PaletteChange::None, PaletteChange::Delete)
                } else {
                    if let Some(e) = &mut self.annotation_editor {
                        e.armed = true;
                    }
                    PaletteChange::None
                }
            }
        }
    }
}

impl std::ops::Deref for Tabs {
    type Target = NativeView;

    fn deref(&self) -> &NativeView {
        &self.tabs[self.active]
    }
}

impl std::ops::DerefMut for Tabs {
    fn deref_mut(&mut self) -> &mut NativeView {
        &mut self.tabs[self.active]
    }
}

/// The inline tab-title editor's state.
#[derive(Clone, Debug)]
pub struct Rename {
    /// The tab whose title is being edited.
    pub tab: usize,
    pub draft: String,
    /// Caret position in chars.
    pub caret: usize,
}

/// Byte offset of char index `n` in `s` (its length past the end).
fn char_to_byte(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len())
}

/// Apply one editing key to a text field (draft plus caret in chars):
/// insert, backspace/delete, arrows and home/end. Ctrl-modified keys are left
/// alone. Returns whether the text changed.
fn field_edit(
    draft: &mut String,
    caret: &mut usize,
    key: &tao::keyboard::Key<'_>,
    ctrl: bool,
) -> bool {
    use tao::keyboard::Key;
    let chars = draft.chars().count();
    match key {
        Key::Backspace if !ctrl && *caret > 0 => {
            let start = char_to_byte(draft, *caret - 1);
            let end = char_to_byte(draft, *caret);
            draft.replace_range(start..end, "");
            *caret -= 1;
            true
        }
        Key::Delete if !ctrl && *caret < chars => {
            let start = char_to_byte(draft, *caret);
            let end = char_to_byte(draft, *caret + 1);
            draft.replace_range(start..end, "");
            true
        }
        Key::ArrowLeft if !ctrl => {
            *caret = caret.saturating_sub(1);
            false
        }
        Key::ArrowRight if !ctrl => {
            *caret = (*caret + 1).min(chars);
            false
        }
        Key::Home if !ctrl => {
            *caret = 0;
            false
        }
        Key::End if !ctrl => {
            *caret = chars;
            false
        }
        Key::Character(text) if !ctrl => {
            let mut changed = false;
            for ch in text.chars().filter(|c| !c.is_control()) {
                let at = char_to_byte(draft, *caret);
                draft.insert(at, ch);
                *caret += 1;
                changed = true;
            }
            changed
        }
        _ => false,
    }
}

/// What one key event asked for. The view resolves everything it can itself;
/// the event loop (or a test driver) performs the external side effects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyAction {
    /// The key did nothing here.
    Ignored,
    /// The view changed: redraw.
    Redraw,
    /// Paste the clipboard into the view.
    Paste,
    /// Export the active document as a PDF.
    ExportPdf,
    /// Open the file dialog.
    OpenFile,
    /// Store the selection as an annotation.
    AnnotateAdd,
    /// Delete the annotations the selection touches.
    AnnotateRemove,
    /// Save the active document to the store.
    Save,
    /// Write the open annotation palette's colour and note to the store.
    AnnotationSave,
    /// The renamed tab's title must be written to the store.
    RenameCommit,
    /// Open the home list's row at this index.
    HomeOpen(usize),
    /// The home search query changed: reload the list.
    HomeSearch,
    /// Nothing left to clear: close the window.
    Exit,
    /// A display setting changed: redraw and persist prefs.
    Display,
    /// Toggle the window's fullscreen state.
    Fullscreen,
    /// The confirmation chose apply for a tab: save it, then close it.
    SaveAndCloseTab(usize),
    /// The confirmation chose apply for the window: save, then exit.
    SaveAndExit,
}

/// What a palette click implies for the store. The view state (armed delete,
/// expanded note, applied colour) is already updated when this is returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaletteChange {
    None,
    /// Write the open row's colour and note.
    Update,
    /// Delete this store row (the editor is already closed).
    Delete(i64),
}

/// What a click on the home screen hit (rects from the last paint).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HomeHit {
    Search,
    Browse,
    Open(usize),
    Delete(usize),
    /// Nothing: the search field lost focus.
    Blur,
}

impl Tabs {
    /// One key press, resolved against the view: shortcuts, the find bar's
    /// typing, caret movement and scrolling. This is the single source of
    /// truth for keyboard behavior - the event loop only performs the
    /// returned external action, and the test driver calls the same method.
    pub fn key(
        &mut self,
        key: &tao::keyboard::Key<'_>,
        physical: tao::keyboard::KeyCode,
        modifiers: tao::keyboard::ModifiersState,
    ) -> KeyAction {
        use tao::keyboard::{Key, KeyCode};
        // The confirmation is modal: it owns every key while it is open.
        if self.confirm.is_some() {
            return self.confirm_key(physical, modifiers);
        }
        // The inline title editor owns every key while it is open.
        if self.renaming.is_some() {
            return self.rename_key(key, modifiers);
        }
        // Ctrl on Windows/Linux, Cmd on macOS. Match the logical key: on
        // AZERTY/Dvorak Ctrl+A is not the key labelled A physically.
        let ctrl = modifiers.control_key() || modifiers.super_key();
        // The whole-document source view owns the screen while it is open
        // (including Ctrl+E, which must not toggle edit mode underneath it).
        if self.source_view.is_some() {
            let action = self.source_key(key, physical, modifiers);
            if action != KeyAction::Ignored {
                return action;
            }
        }
        // Ctrl+Shift+E opens the whole-document source view (while it is
        // open, source_key above owns the chord).
        if ctrl && modifiers.shift_key() && !modifiers.alt_key() {
            if let Key::Character(c) = key {
                if c.eq_ignore_ascii_case("e") {
                    self.open_source_view();
                    return KeyAction::Redraw;
                }
            }
        }
        // Edit mode: Ctrl+E toggles it; a cell commits first. Ctrl+Shift+E
        // is the page's whole-document source view (handled above).
        if ctrl && !modifiers.alt_key() {
            if let Key::Character(c) = key {
                if c.eq_ignore_ascii_case("e") && !modifiers.shift_key() {
                    let on = !self.edit_mode;
                    self.set_edit_mode(on);
                    return KeyAction::Redraw;
                }
            }
        }
        // The edit cell owns every key while it is open (Ctrl+E above is the
        // one exception: it leaves edit mode and commits the cell).
        if self.cell.is_some() {
            let action = self.cell_key(key, physical, modifiers);
            if action != KeyAction::Ignored {
                return action;
            }
        }
        // Document-level undo/redo of committed edits, outside a cell.
        if ctrl && !modifiers.alt_key() && self.edit_mode && self.cell.is_none() {
            if let Key::Character(c) = key {
                if c.eq_ignore_ascii_case("z") && !modifiers.shift_key() {
                    self.doc_undo();
                    return KeyAction::Redraw;
                }
                if c.eq_ignore_ascii_case("y")
                    || (modifiers.shift_key() && c.eq_ignore_ascii_case("z"))
                {
                    self.doc_redo();
                    return KeyAction::Redraw;
                }
            }
        }
        if ctrl {
            match key {
                Key::Character(c) if c.eq_ignore_ascii_case("a") && modifiers.shift_key() => {
                    // Ctrl+Shift+A toggles the annotations panel.
                    self.annotation_panel = !self.annotation_panel;
                    return KeyAction::Redraw;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("a") => {
                    self.select_all();
                    return KeyAction::Redraw;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("c") => {
                    if let Some(Err(err)) = self.copy_selection() {
                        eprintln!("mdview: copy failed: {err}");
                    }
                    return KeyAction::Redraw;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("v") && !modifiers.alt_key() => {
                    return KeyAction::Paste;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("o") && !modifiers.alt_key() => {
                    return KeyAction::OpenFile;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("p") => {
                    // Print: paginate and write a PDF beside the document
                    // (there is no native print dialog yet).
                    return KeyAction::ExportPdf;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("h") && modifiers.alt_key() => {
                    return KeyAction::AnnotateAdd;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("d") && modifiers.alt_key() => {
                    return KeyAction::AnnotateRemove;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("w") => {
                    return self.request_close_tab(self.active());
                }
                Key::Character(c) if c.eq_ignore_ascii_case("t") => {
                    self.open("", String::new());
                    return KeyAction::Redraw;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("s") => {
                    return KeyAction::Save;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("f") => {
                    self.open_find();
                    return KeyAction::Redraw;
                }
                // Zoom: Ctrl+= / Ctrl+- / Ctrl+0 (the page's toolbar).
                Key::Character(c) if *c == "=" || *c == "+" => {
                    return if self.zoom_by(0.1) {
                        KeyAction::Display
                    } else {
                        KeyAction::Redraw
                    };
                }
                Key::Character(c) if *c == "-" || *c == "_" => {
                    return if self.zoom_by(-0.1) {
                        KeyAction::Display
                    } else {
                        KeyAction::Redraw
                    };
                }
                Key::Character(c) if *c == "0" => {
                    return if self.set_font_scale(1.0) {
                        KeyAction::Display
                    } else {
                        KeyAction::Redraw
                    };
                }
                // The theme toggle (the page has a toolbar button; the native
                // UI has no toolbar, so it gets a shortcut).
                Key::Character(c)
                    if modifiers.shift_key() && c.eq_ignore_ascii_case("d") =>
                {
                    self.toggle_theme();
                    return KeyAction::Display;
                }
                _ => {}
            }
        }
        // While the find bar is open it owns typing: every printable key
        // edits the query, Enter navigates, Escape closes. Other shortcuts
        // (arrows, scrolling) stay out of the way.
        if self.find_is_open() {
            if !ctrl {
                self.find_key(key, modifiers.shift_key());
            }
            return KeyAction::Redraw;
        }
        // An empty tab is the home screen; a focused search field owns typing.
        if self.home_active() && self.home.focused {
            return self.home_key(key, modifiers);
        }
        // The annotation palette owns Escape; its note field owns typing.
        if self.annotation_editor.is_some() {
            let action = self.annotation_editor_key(key, modifiers);
            if action != KeyAction::Ignored {
                return action;
            }
        }
        // The annotations panel closes on Escape before the document sees it.
        if self.annotation_panel && matches!(key, Key::Escape) {
            self.annotation_panel = false;
            return KeyAction::Redraw;
        }
        let step = SCROLL_STEP * self.scale;
        let page = self.height as f32 * 0.9;
        // With a caret, arrows and home/end move it (Shift extends); without
        // one they keep scrolling, as in a browser's reading mode.
        let shift = modifiers.shift_key();
        let caret = self.selection.is_some();
        match physical {
            // Reading width: bare [ / ] or Alt+arrows (the page's toolbar
            // slider). A cell or source view consumed these already.
            KeyCode::BracketLeft if !ctrl => {
                return if self.width_by(-40.0) {
                    KeyAction::Display
                } else {
                    KeyAction::Redraw
                };
            }
            KeyCode::BracketRight if !ctrl => {
                return if self.width_by(40.0) {
                    KeyAction::Display
                } else {
                    KeyAction::Redraw
                };
            }
            KeyCode::ArrowLeft if modifiers.alt_key() => {
                return if self.width_by(-40.0) {
                    KeyAction::Display
                } else {
                    KeyAction::Redraw
                };
            }
            KeyCode::ArrowRight if modifiers.alt_key() => {
                return if self.width_by(40.0) {
                    KeyAction::Display
                } else {
                    KeyAction::Redraw
                };
            }
            KeyCode::F11 => return KeyAction::Fullscreen,
            KeyCode::ArrowLeft if caret => self.caret_step(-1, shift),
            KeyCode::ArrowRight if caret => self.caret_step(1, shift),
            KeyCode::ArrowUp if caret => self.caret_line(-1, shift),
            KeyCode::ArrowDown if caret => self.caret_line(1, shift),
            KeyCode::Home if caret => self.caret_home_end(false, shift, ctrl),
            KeyCode::End if caret => self.caret_home_end(true, shift, ctrl),
            KeyCode::Tab => {
                let n = self.len();
                if n > 1 {
                    let a = self.active();
                    self.activate(if shift { (a + n - 1) % n } else { (a + 1) % n });
                }
            }
            KeyCode::ArrowDown => self.scroll_by(-step),
            KeyCode::ArrowUp => self.scroll_by(step),
            KeyCode::PageDown | KeyCode::Space => self.scroll_by(-page),
            KeyCode::PageUp => self.scroll_by(page),
            KeyCode::Home => self.scroll_top(),
            KeyCode::End => self.scroll_bottom(),
            KeyCode::Escape => {
                // Edit mode exits first; then Escape clears a selection,
                // then exits.
                if self.edit_mode {
                    self.set_edit_mode(false);
                } else if self.selection.is_some() {
                    self.clear_selection();
                } else {
                    return self.request_exit();
                }
            }
            _ => return KeyAction::Ignored,
        }
        KeyAction::Redraw
    }
}

/* ----------------------------- tab strip ----------------------------- */

/// Tab strip height, logical px.
const TAB_STRIP: f32 = 38.0;
/// Tab title size, logical px.
const TAB_FONT: f32 = 12.5;

/// What a click on the tab strip does.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TabAction {
    Activate(usize),
    Close(usize),
    New,
    /// Save/export the active document as a PDF (the same action as Ctrl+P).
    ExportPdf,
}

/// Paint the tab strip across the top of the window: one card per tab (title
/// and close box) and a "+" box. Fills `hits` with the physical-pixel rects
/// for click handling, close boxes first so they win over their card.
/// Returns the strip height.
fn paint_tabs(
    out: &mut Pixmap,
    tabs: &Tabs,
    engine: &mut Engine,
    cache: &mut GlyphCache,
    hits: &mut Vec<(tiny_skia::Rect, TabAction)>,
) -> f32 {
    let s = tabs.scale;
    let theme = tabs.theme;
    let h = TAB_STRIP * s;
    hits.clear();
    let mut fill = Paint::default();
    fill.set_color_rgba8(theme.bg[0], theme.bg[1], theme.bg[2], 255);
    if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, out.width() as f32, h) {
        out.fill_rect(rect, &fill, Transform::identity(), None);
    }
    // The strip's baseline rule.
    let mut rule = Paint::default();
    rule.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
    if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, h - s, out.width() as f32, s) {
        out.fill_rect(rect, &rule, Transform::identity(), None);
    }
    let pad = 8.0 * s;
    let card_h = h - 8.0 * s;
    let card_y = 4.0 * s;
    let close_w = 16.0 * s;
    // The export-as-PDF button is right-aligned and painted last (on top),
    // so its hit is registered before the tabs': the click handler takes the
    // first hit that contains the cursor, and a tab card underneath must not
    // steal the click.
    let btn_w = 34.0 * s;
    let btn_h = 22.0 * s;
    let pdf_rect = tiny_skia::Rect::from_xywh(
        out.width() as f32 - pad - btn_w,
        card_y + (card_h - btn_h) / 2.0,
        btn_w,
        btn_h,
    );
    if let Some(rect) = pdf_rect {
        hits.push((rect, TabAction::ExportPdf));
    }
    let mut x = pad;
    for i in 0..tabs.len() {
        let active = i == tabs.active();
        let brush = color(if active { theme.fg } else { theme.quote });
        // While a title is being edited, the card shows the draft.
        let editing = tabs.renaming.as_ref().filter(|r| r.tab == i);
        let title = editing.map_or(tabs.title(i), |r| r.draft.as_str());
        let layout = engine.text_layout(title, 1.0e6, TAB_FONT, SANS, brush, &[], 1.4);
        let card_w = (layout.width() + pad * 3.0 + close_w)
            .min(240.0 * s)
            .max(80.0 * s);
        let Some(rect) = tiny_skia::Rect::from_xywh(x, card_y, card_w, card_h) else { continue };
        // The active card is raised.
        if active {
            if let Some(path) = rounded_rect_path(rect, 7.0 * s) {
                let mut card = Paint::default();
                card.set_color_rgba8(theme.card[0], theme.card[1], theme.card[2], 255);
                out.fill_path(&path, &card, FillRule::Winding, Transform::identity(), None);
                let mut stroke = Paint::default();
                stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
                let line = tiny_skia::Stroke { width: s, ..Default::default() };
                out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
            }
        }
        // Title, clipped to the room left of the close box.
        let text_x = x + pad;
        let text_y = card_y + (card_h - layout.height()) / 2.0;
        let title_h = layout.height();
        let placed = PlacedText {
            x: text_x,
            y: text_y,
            layout,
            range: 0..0,
            extent: (0.0, 0.0),
            pad_top: 0.0,
            pad_bottom: 0.0,
            suffix_len: 0,
            paint_text: None,
            math: Vec::new(),
        };
        paint_text(out, &placed, 0.0, cache, Some((text_x, x + card_w - close_w - pad)));
        // The title editor's caret: the width of the shaped prefix, so it
        // tracks the caret through the draft instead of sitting at the end.
        if let Some(rename) = editing {
            let caret_byte = char_to_byte(&rename.draft, rename.caret);
            let prefix = &rename.draft[..caret_byte];
            let caret_x =
                text_x + engine.text_layout(prefix, 1.0e6, TAB_FONT, SANS, brush, &[], 1.4).width();
            if caret_x <= x + card_w - close_w - pad {
                let mut caret = Paint::default();
                caret.set_color_rgba8(theme.fg[0], theme.fg[1], theme.fg[2], 255);
                if let Some(r) =
                    tiny_skia::Rect::from_xywh(caret_x, text_y, s.max(1.0), title_h)
                {
                    out.fill_rect(r, &caret, Transform::identity(), None);
                }
            }
        }
        // Close box: a small ×.
        let close_x = x + card_w - close_w - pad / 2.0;
        if let Some(crect) =
            tiny_skia::Rect::from_xywh(close_x, card_y + (card_h - close_w) / 2.0, close_w, close_w)
        {
            hits.push((crect, TabAction::Close(i)));
            let (cx, cy, k) = (crect.x() + close_w / 2.0, crect.y() + close_w / 2.0, 4.0 * s);
            let mut glyph = Paint::default();
            glyph.set_color_rgba8(theme.quote[0], theme.quote[1], theme.quote[2], 255);
            let mut pb = PathBuilder::new();
            pb.move_to(cx - k, cy - k);
            pb.line_to(cx + k, cy + k);
            pb.move_to(cx + k, cy - k);
            pb.line_to(cx - k, cy + k);
            if let Some(path) = pb.finish() {
                let line = tiny_skia::Stroke { width: 1.2 * s, ..Default::default() };
                out.stroke_path(&path, &glyph, &line, Transform::identity(), None);
            }
        }
        // The card itself is hit-tested after its close box.
        hits.push((rect, TabAction::Activate(i)));
        x += card_w + 2.0 * s;
    }
    // The "+" box.
    let plus_w = 22.0 * s;
    if let Some(rect) =
        tiny_skia::Rect::from_xywh(x + 2.0 * s, card_y + (card_h - plus_w) / 2.0, plus_w, plus_w)
    {
        hits.push((rect, TabAction::New));
        let (cx, cy, k) = (rect.x() + plus_w / 2.0, rect.y() + plus_w / 2.0, 5.0 * s);
        let mut glyph = Paint::default();
        glyph.set_color_rgba8(theme.quote[0], theme.quote[1], theme.quote[2], 255);
        let mut pb = PathBuilder::new();
        pb.move_to(cx - k, cy);
        pb.line_to(cx + k, cy);
        pb.move_to(cx, cy - k);
        pb.line_to(cx, cy + k);
        if let Some(path) = pb.finish() {
            let line = tiny_skia::Stroke { width: 1.4 * s, ..Default::default() };
            out.stroke_path(&path, &glyph, &line, Transform::identity(), None);
        }
    }
    // Export-as-PDF button: the chrome's print action (Ctrl+P is the same).
    // A word rather than a glyph keeps it legible without an icon font. Its
    // hit rect was registered first, above.
    if let Some(rect) = pdf_rect {
        if let Some(path) = rounded_rect_path(rect, 5.0 * s) {
            let mut stroke = Paint::default();
            stroke.set_color_rgba8(theme.border[0], theme.border[1], theme.border[2], 255);
            let line = tiny_skia::Stroke { width: s, ..Default::default() };
            out.stroke_path(&path, &stroke, &line, Transform::identity(), None);
        }
        let layout = engine.text_layout(
            "PDF",
            1.0e6,
            TAB_FONT - 2.5,
            SANS,
            color(theme.quote),
            &[],
            1.0,
        );
        let placed = PlacedText {
            x: rect.x() + (btn_w - layout.width()) / 2.0,
            y: rect.y() + (btn_h - layout.height()) / 2.0,
            layout,
            range: 0..0,
            extent: (0.0, 0.0),
            pad_top: 0.0,
            pad_bottom: 0.0,
            suffix_len: 0,
            paint_text: None,
            math: Vec::new(),
        };
        paint_text(out, &placed, 0.0, cache, None);
    }
    h
}

/// Stored annotations for a document (empty without an id or a store).
fn stored_annotations(document_id: Option<i64>) -> Vec<crate::db::Annotation> {
    let Some(id) = document_id else {
        return Vec::new();
    };
    let Ok(store) = crate::db::store() else {
        return Vec::new();
    };
    let Ok(store) = store.lock() else {
        return Vec::new();
    };
    store.annotation_list(id).unwrap_or_default()
}

/// Map store rows to the view's annotation records (anchors, colour names and
/// notes): the one place the store shape becomes the view shape.
fn loaded_annotations(rows: &[crate::db::Annotation], dark: bool) -> Vec<LoadedAnnotation> {
    rows.iter()
        .map(|a| LoadedAnnotation {
            id: Some(a.id),
            anchor: AnnotationAnchor {
                exact: a.exact.clone(),
                prefix: a.prefix.clone(),
                suffix: a.suffix.clone(),
                start: a.start.max(0) as usize,
                end: a.end.max(0) as usize,
            },
            color: annotation_color(&a.color, dark),
            color_name: a.color.clone(),
            note: a.note.clone(),
        })
        .collect()
}

/// Reload the document's annotations into the view (after opening, saving or
/// deleting): the store is the source of truth for their ids.
fn load_annotations(view: &mut NativeView, document_id: Option<i64>, dark: bool) {
    view.set_annotations(&loaded_annotations(&stored_annotations(document_id), dark));
}

/// Run `f` with the document store, logging a failure instead of panicking.
fn with_store<T>(f: impl FnOnce(&crate::db::Store) -> T) -> Option<T> {
    match crate::db::store()
        .and_then(|m| m.lock().map_err(|_| "document database lock poisoned".to_string()))
    {
        Ok(store) => Some(f(&store)),
        Err(e) => {
            eprintln!("mdview: {e}");
            None
        }
    }
}

/// Open a home-list row as a new tab (the page's saved-document open).
fn open_saved(view: &mut Tabs, store: &crate::db::Store, index: usize) {
    let Some(row) = view.home.rows.get(index) else { return };
    let Ok(Some(doc)) = store.open_document(row.id) else { return };
    view.open(&doc.text, doc.title.clone());
    view.base = if doc.base.is_empty() { None } else { Some(doc.base.clone()) };
    view.source = doc.source_ref.clone();
    view.adopt_saved(store, doc.id);
}

impl NativeView {
    /// Adopt a saved row for the active document and bring its annotations
    /// back: the page refreshes them whenever a tab has a saved id.
    pub fn adopt_saved(&mut self, store: &crate::db::Store, id: i64) {
        self.saved_id = Some(id);
        let dark = Theme::is_dark(self.theme.bg);
        if let Ok(rows) = store.annotation_list(id) {
            self.set_annotations(&loaded_annotations(&rows, dark));
        }
    }
}

/// Perform a palette click's store change; the caller refreshes the view
/// (the window reloads from the global store, the driver from its own).
fn apply_palette_change(view: &Tabs, change: PaletteChange, store: Option<&crate::db::Store>) {
    match change {
        PaletteChange::None => {}
        PaletteChange::Update => {
            let saved = view
                .annotation_editor
                .as_ref()
                .map(|e| (e.id, e.color, e.draft.clone()));
            if let (Some(store), Some((id, color, note))) = (store, saved) {
                let _ = store.annotation_update(id, color, &note);
            }
        }
        PaletteChange::Delete(id) => {
            if let Some(store) = store {
                let _ = store.annotation_delete(id);
            }
        }
    }
}

/// Store the current selection as a yellow annotation and repaint it. Does
/// nothing without a selection; an unsaved document has no row to attach to.
/// Store the selection as a default highlight. The anchor's offsets describe
/// the text on screen, so the document is saved first - the page's
/// auto-save-before-annotation order. Returns whether a row was added.
fn propose_selection(view: &mut Tabs, store: &crate::db::Store) -> bool {
    let Some(anchor) = view.anchor_selection() else { return false };
    let Some(id) = view.saved_id else { return false };
    if view.save(store).is_err() {
        return false;
    }
    let _ = store.annotation_add(
        id,
        &anchor.exact,
        &anchor.prefix,
        &anchor.suffix,
        anchor.start as i64,
        anchor.end as i64,
        "yellow",
        "",
    );
    // The page deselects after proposing: the new highlight must be visible,
    // and the propose button hides with the selection.
    view.clear_selection();
    true
}

fn add_selection_annotation(view: &mut Tabs, dark: bool) {
    let doc = view.saved_id;
    with_store(|store| propose_selection(view, store));
    load_annotations(view, doc, dark);
}

/// Write the open palette's colour and note to the store, and keep the view's
/// copy of the anchor's note in sync (it feeds the next palette open).
fn save_editor_note(view: &mut Tabs, store: &crate::db::Store) {
    let saved = view
        .annotation_editor
        .as_ref()
        .map(|e| (e.id, e.color, e.draft.clone()));
    if let Some((id, color, note)) = saved {
        let _ = store.annotation_update(id, color, &note);
        if let Some(a) = view.anchors.iter_mut().find(|a| a.id == Some(id)) {
            a.note = note;
        }
    }
}

/// Write a committed tab rename to the store row: the tab already holds the
/// new name, and a tab that was never saved has no row to rename.
fn commit_rename(view: &mut Tabs) {
    let name = view.name.clone();
    if view.saved_id.is_none() {
        return;
    }
    match crate::db::store()
        .and_then(|m| m.lock().map_err(|_| "document database lock poisoned".to_string()))
    {
        Ok(store) => {
            if let Err(e) = view.rename(Some(&store), &name) {
                eprintln!("mdview: could not rename: {e}");
            }
        }
        Err(e) => eprintln!("mdview: could not rename: {e}"),
    }
}

/// Save/export the active document as a PDF beside it (or in the temp
/// directory), then hand it to the system PDF viewer: there is no native
/// print dialog. Ctrl+P and the tab strip's PDF button both run this.
fn export_pdf(view: &NativeView) {
    let pdf = print::print_pdf(&view.document, print::PAPER_A4, view.base.as_deref(), &view.theme);
    let path = print::output_path(view.base.as_deref(), &view.name);
    match std::fs::write(&path, &pdf) {
        Ok(()) => {
            eprintln!("mdview: exported {}", path.display());
            if let Err(e) = crate::open_external(&path.to_string_lossy()) {
                eprintln!("mdview: could not open {}: {e}", path.display());
            }
        }
        Err(e) => eprintln!("mdview: could not write {}: {e}", path.display()),
    }
}

/// A second launch's request, delivered into the native event loop.
#[derive(Debug)]
enum NativeRemote {
    NewTab,
    Open { name: String, text: String, base: String, source: String },
}

/// Accept single-instance connections on a thread and hand ready documents to
/// the event loop. Parsing (file/URL reads) happens off the UI thread.
fn spawn_remote_opens(
    listener: std::net::TcpListener,
    proxy: tao::event_loop::EventLoopProxy<NativeRemote>,
) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = vec![0u8; 4096];
            let Ok(n) = std::io::Read::read(&mut s, &mut buf) else { continue };
            let msg = String::from_utf8_lossy(&buf[..n]).to_string();
            let event = match crate::remote_open_message(&msg) {
                crate::RemoteOpen::NewTab => NativeRemote::NewTab,
                crate::RemoteOpen::Document { name, text, base, source } => {
                    NativeRemote::Open { name, text, base, source }
                }
            };
            let _ = proxy.send_event(event);
        }
    });
}

/// The page's paste rule: an empty tab takes the text, a rendered document
/// gets a new tab (a paste never replaces what is being read).
/// The page's `titleOf`: a tab's name from its markdown - the first ATX
/// heading (1-3 hashes, up to 42 UTF-16 units), else the first line longer
/// than two characters (up to 32), else "untitled".
fn title_of(md: &str) -> String {
    let utf16_prefix = |s: &str, max: usize| -> String {
        let mut out = String::new();
        let mut units = 0;
        for c in s.chars() {
            if units + c.len_utf16() > max {
                break;
            }
            units += c.len_utf16();
            out.push(c);
        }
        out
    };
    for line in md.lines() {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if (1..=3).contains(&hashes) {
            let rest = line[hashes..].trim_start();
            if rest.len() < line[hashes..].len() && !rest.is_empty() {
                return utf16_prefix(rest, 42);
            }
        }
    }
    md.lines()
        .map(str::trim)
        .find(|s| s.chars().count() > 2)
        .map(|s| utf16_prefix(s, 32))
        .unwrap_or_else(|| "untitled".into())
}

fn apply_pasted_text(view: &mut Tabs, text: &str) {
    // A paste inside an editor surface inserts at the caret: it never
    // replaces the tab.
    if view.cell.is_some() || view.source_view.is_some() {
        view.cell_insert(text);
        return;
    }
    // A pasted path opens the file it names: the document is stored under
    // the file itself, so two docs from one folder never collide on it.
    let path = text.trim();
    if !path.is_empty() && !path.contains(['\n', '\r']) {
        let p = std::path::Path::new(path);
        if p.is_file() {
            if view.document.blocks.is_empty() {
                let _ = view.open_path_into_active(p);
            } else {
                let _ = view.open_path(p);
            }
            return;
        }
    }
    if view.document.blocks.is_empty() {
        view.set_document(text, title_of(text));
    } else {
        view.open(text, title_of(text));
    }
}

/// Ctrl+V: files copied in an Explorer window open as documents (they carry
/// their directory, so images resolve); otherwise the clipboard text fills an
/// empty tab or opens a new one - the page's paste rule is that a paste never
/// replaces a rendered document.
fn paste_from_clipboard(view: &mut Tabs, window: &tao::window::Window) {
    // Inside an editor surface a paste is text at the caret, never a new
    // document.
    if view.cell.is_some() || view.source_view.is_some() {
        if let Ok(text) = crate::clipboard_text() {
            if !text.is_empty() {
                view.cell_insert(&text);
            }
        }
        window.request_redraw();
        return;
    }
    let mut opened = false;
    if let Ok(paths) = crate::clipboard_file_paths() {
        for doc in crate::docs_from_paths(&paths) {
            view.open(&doc.text, doc.name);
            view.base = if doc.base.is_empty() { None } else { Some(doc.base.clone()) };
            view.saved_id = crate::native_document_id(&doc.source, &doc.base);
            if let Some(id) = view.saved_id {
                with_store(|store| view.adopt_saved(store, id));
            }
            view.source = doc.source;
            opened = true;
        }
    }
    if !opened {
        let Ok(text) = crate::clipboard_text() else { return };
        if text.is_empty() {
            return;
        }
        apply_pasted_text(view, &text);
    }
    window.set_title(&format!("mdview — {}", view.title(view.active())));
    window.request_redraw();
}

/// Ctrl+O: the same comdlg32 picker the WebView path uses, opening every
/// picked document (a folder expands to its markdown files) as a tab.
#[cfg(target_os = "windows")]
fn open_file_dialog(view: &mut Tabs, window: &tao::window::Window) {
    let Ok(paths) = crate::pick_file_dialog(window.hwnd()) else { return };
    for doc in crate::docs_from_paths(&paths) {
        view.open(&doc.text, doc.name);
        view.base = if doc.base.is_empty() { None } else { Some(doc.base.clone()) };
        view.saved_id = crate::native_document_id(&doc.source, &doc.base);
        if let Some(id) = view.saved_id {
            with_store(|store| view.adopt_saved(store, id));
        }
        view.source = doc.source;
    }
    window.set_title(&format!("mdview — {}", view.title(view.active())));
    window.request_redraw();
}

/// Save the native display settings, keeping the prefs keys this UI does not
/// interpret (tocPos, escAction, the annotation palettes).
fn persist_prefs(view: &Tabs) {
    let old: serde_json::Value =
        serde_json::from_str(&crate::load_prefs_json()).unwrap_or_else(|_| serde_json::json!({}));
    let mut map = old.as_object().cloned().unwrap_or_default();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&view.prefs_json()) {
        if let Some(o) = v.as_object() {
            for (k, val) in o {
                map.insert(k.clone(), val.clone());
            }
        }
    }
    crate::save_prefs_json(&serde_json::Value::Object(map).to_string());
}

pub fn run(
    initial_text: &str,
    name: String,
    base: String,
    source: String,
    background: (u8, u8, u8, u8),
    document_id: Option<i64>,
    primary_listener: Option<std::net::TcpListener>,
) {
    let event_loop = EventLoopBuilder::<NativeRemote>::with_user_event().build();
    if let Some(listener) = primary_listener {
        spawn_remote_opens(listener, event_loop.create_proxy());
    }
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
    let mut view = Tabs::new(NativeView::new(initial_text, name, background));
    // Persisted reading prefs (zoom, width, theme) apply before first paint.
    view.apply_prefs_json(&crate::load_prefs_json());
    // The startup document's origin and store row: annotation shortcuts and
    // saves follow the active tab's id from here on.
    view.source = source;
    view.saved_id = document_id;
    if !base.is_empty() {
        // Same confinement as the WebView path: local media may only come
        // from folders the user opened.
        crate::grant_open_root(&base);
        view.base = Some(base);
    }
    view.set_scale(window.scale_factor() as f32);
    // Stored annotations: anchors re-resolve against the laid-out text, so
    // they paint at the passage even when offsets have drifted.
    let dark = Theme::is_dark([background.0, background.1, background.2]);
    load_annotations(&mut view, document_id, dark);
    if view.home_active() {
        with_store(|store| {
            let _ = view.home.load(store);
        });
    }

    let mut cursor = (0.0f64, 0.0f64);
    let mut dragging = false;
    // Last press, for double-click detection; and the word a double click
    // started from, while dragging by words.
    let mut last_click: Option<(std::time::Instant, f64, f64)> = None;
    let mut click_count = 1u32;
    // Window chrome: its own engine and glyph cache, and the tab hit rects
    // from the last paint.
    let mut chrome = Engine::new();
    let mut chrome_cache = GlyphCache::new();
    let mut tab_hits: Vec<(tiny_skia::Rect, TabAction)> = Vec::new();
    let mut word_anchor: Option<usize> = None;
    let mut press = (0.0f64, 0.0f64);
    let mut modifiers = tao::keyboard::ModifiersState::empty();

    event_loop.run(move |event, _, control_flow| {
        let window = window.clone();
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => match view.request_exit() {
                    KeyAction::Exit => *control_flow = ControlFlow::Exit,
                    _ => window.request_redraw(),
                },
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
                        // Dragging past an edge keeps scrolling, so a
                        // selection can run beyond one screenful.
                        let edge = DRAG_EDGE * view.scale as f64;
                        let dy = drag_scroll_delta(cursor.1, view.height as f64, edge);
                        if dy != 0.0 {
                            view.scroll_by(dy);
                            window.request_redraw();
                        }
                        // Cursor positions are physical pixels; the layout
                        // is physical too, so no DPI conversion.
                        if let Some(pos) = view.position_at_cursor(cursor.0, cursor.1) {
                            if let Some(anchor) = word_anchor {
                                view.extend_selection_by_word(anchor, pos);
                            } else if let Some(sel) = &mut view.selection {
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
                                // The confirmation is modal: it takes every
                                // click.
                                if view.confirm.is_some() {
                                    match view.confirm_click(cursor.0 as f32, cursor.1 as f32) {
                                        KeyAction::SaveAndCloseTab(i) => {
                                            with_store(|store| {
                                                let _ = view.save(store);
                                            });
                                            view.close(i);
                                        }
                                        KeyAction::SaveAndExit => {
                                            *control_flow = ControlFlow::Exit
                                        }
                                        _ => {}
                                    }
                                    window.request_redraw();
                                    return;
                                }
                                // The tab strip owns clicks above the document.
                                if cursor.1 < (TAB_STRIP * view.scale) as f64 {
                                    // A click while the title editor is open commits it
                                    // and is consumed (the editor closes first).
                                    if view.renaming.is_some() {
                                        let _ = view.rename_key(&tao::keyboard::Key::Enter, modifiers);
                                        commit_rename(&mut view);
                                        window.set_title(&format!(
                                            "mdview — {}",
                                            view.title(view.active())
                                        ));
                                        window.request_redraw();
                                        return;
                                    }
                                    let (mx, my) = (cursor.0 as f32, cursor.1 as f32);
                                    let hit = tab_hits
                                        .iter()
                                        .find(|(r, _)| mx >= r.left() && mx <= r.right() && my >= r.top() && my <= r.bottom())
                                        .map(|(_, a)| *a);
                                    match hit {
                                        Some(TabAction::Activate(i)) => view.click_tab(i),
                                        Some(TabAction::Close(i)) => {
                                            view.last_tab_click = None;
                                            view.close(i);
                                        }
                                        Some(TabAction::New) => {
                                            view.last_tab_click = None;
                                            view.open("", String::new());
                                        }
                                        Some(TabAction::ExportPdf) => export_pdf(&view),
                                        None => {}
                                    }
                                    if hit.is_some() {
                                        window.set_title(&format!(
                                            "mdview — {}",
                                            view.title(view.active())
                                        ));
                                        window.request_redraw();
                                    }
                                    last_click = None;
                                    click_count = 1;
                                    word_anchor = None;
                                    return;
                                }
                                // The similarity banner is part of the page.
                                match view.similar_click(cursor.0 as f32, cursor.1 as f32) {
                                    SimilarHit::Open => {
                                        with_store(|store| {
                                            view.similar_open(store);
                                        });
                                        window.request_redraw();
                                        return;
                                    }
                                    SimilarHit::Dismiss => {
                                        view.similar_dismiss();
                                        window.request_redraw();
                                        return;
                                    }
                                    SimilarHit::None => {}
                                }
                                // The contents pill floats over the document.
                                match view.toc_click(cursor.0 as f32, cursor.1 as f32) {
                                    TocHit::Toggled | TocHit::Jump(_) => {
                                        window.request_redraw();
                                        return;
                                    }
                                    TocHit::DockChanged => {
                                        persist_prefs(&view);
                                        window.request_redraw();
                                        return;
                                    }
                                    TocHit::None => {}
                                }
                                // The annotation palette floats over the
                                // document and takes its clicks first.
                                if let Some(action) =
                                    view.annotation_palette_hit(cursor.0 as f32, cursor.1 as f32)
                                {
                                    let change = view.palette_click(action);
                                    // The store write is best effort: the
                                    // palette's view state is already updated.
                                    let guard = crate::db::store()
                                        .and_then(|m| {
                                            m.lock().map_err(|_| {
                                                "document database lock poisoned".to_string()
                                            })
                                        })
                                        .ok();
                                    apply_palette_change(&view, change, guard.as_deref());
                                    let doc = view.saved_id;
                                    load_annotations(&mut view, doc, dark);
                                    window.request_redraw();
                                    return;
                                }
                                // The propose button, badge and panel sit over
                                // the document too.
                                match view.annotation_chrome_click(cursor.0 as f32, cursor.1 as f32) {
                                    AnnChromeHit::Propose => {
                                        add_selection_annotation(&mut view, dark);
                                        window.request_redraw();
                                        return;
                                    }
                                    AnnChromeHit::Badge | AnnChromeHit::Row(_) => {
                                        window.request_redraw();
                                        return;
                                    }
                                    AnnChromeHit::None => {}
                                }
                                // The source view covers the document: a
                                // click places its caret.
                                if view.source_view.is_some() {
                                    view.source_click(cursor.0 as f32, cursor.1 as f32);
                                    last_click = None;
                                    click_count = 1;
                                    word_anchor = None;
                                    window.request_redraw();
                                    return;
                                }
                                // Edit mode is modal: a click edits a block
                                // (or places the cell caret) and nothing
                                // else. Chrome above is already handled.
                                if view.edit_mode {
                                    view.edit_click(cursor.0 as f32, cursor.1 as f32);
                                    last_click = None;
                                    click_count = 1;
                                    word_anchor = None;
                                    window.request_redraw();
                                    return;
                                }
                                // The home screen has its own targets: the
                                // search field, Browse, and each saved row.
                                if view.home_active() {
                                    match view.home_click(cursor.0 as f32, cursor.1 as f32) {
                                        HomeHit::Search | HomeHit::Blur => view.home.disarm(),
                                        HomeHit::Browse => {
                                            view.home.disarm();
                                            #[cfg(target_os = "windows")]
                                            open_file_dialog(&mut view, &window);
                                        }
                                        HomeHit::Open(i) => {
                                            view.home.disarm();
                                            with_store(|store| open_saved(&mut view, store, i));
                                            window.set_title(&format!(
                                                "mdview — {}",
                                                view.title(view.active())
                                            ));
                                        }
                                        HomeHit::Delete(i) => {
                                            // Two steps: arm ("Delete?"), then
                                            // delete within three seconds.
                                            if view.home.arm_or_delete(i) {
                                                with_store(|store| {
                                                    if let Some(row) = view.home.rows.get(i) {
                                                        let id = row.id;
                                                        let _ = store.delete(id);
                                                        // Every view forgets it,
                                                        // not only this one.
                                                        view.purge_home_row(id);
                                                    }
                                                    let _ = view.home.load(store);
                                                });
                                            }
                                        }
                                    }
                                    window.request_redraw();
                                    return;
                                }
                                let now = std::time::Instant::now();
                                let repeat = is_double_click(
                                    last_click,
                                    now,
                                    cursor.0,
                                    cursor.1,
                                    double_click_limits(),
                                );
                                // Chromium keeps counting (a 4th click is
                                // still paragraph-level), so no wrap.
                                click_count = if repeat { click_count + 1 } else { 1 };
                                last_click = Some((now, cursor.0, cursor.1));
                                press = cursor;
                                if let Some(pos) = view.position_at_cursor(cursor.0, cursor.1) {
                                    let shift = modifiers.shift_key();
                                    match click_count {
                                        n if n >= 3 => {
                                            view.select_run_at(pos);
                                            word_anchor = None;
                                        }
                                        // Shift+double click starts a word
                                        // selection at the word (Chromium
                                        // ignores the earlier click).
                                        2 => {
                                            view.select_word_at(pos);
                                            word_anchor = view.selection.map(|s| s.range().start);
                                        }
                                        // Shift+click after a word selection
                                        // extends by words from the word the
                                        // selection started at.
                                        _ if shift && word_anchor.is_some() => {
                                            view.extend_selection_by_word(word_anchor.unwrap(), pos);
                                        }
                                        _ => {
                                            let anchor = if shift {
                                                view.selection.map_or(pos, |sel| sel.anchor)
                                            } else {
                                                pos
                                            };
                                            view.set_selection(anchor, pos);
                                            word_anchor = None;
                                        }
                                    }
                                } else {
                                    view.clear_selection();
                                    word_anchor = None;
                                }
                                dragging = true;
                                window.request_redraw();
                            }
                            ElementState::Released => {
                                dragging = false;
                                // A real drag ends the click sequence: the
                                // next press is a new single click.
                                let slop = double_click_limits().1;
                                let dragged = (cursor.0 - press.0).abs() > slop
                                    || (cursor.1 - press.1).abs() > slop;
                                if dragged {
                                    last_click = None;
                                } else if click_count == 1
                                    && view.release_click(cursor.0 as f32, cursor.1 as f32)
                                {
                                    // A click (not a drag) opens a
                                    // highlight's palette, or dismisses it.
                                    window.request_redraw();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    let dy = match delta {
                        tao::event::MouseScrollDelta::LineDelta(_, y) => {
                            y * SCROLL_STEP * view.scale
                        }
                        tao::event::MouseScrollDelta::PixelDelta(p) => p.y as f32,
                        // `MouseScrollDelta` is #[non_exhaustive] in tao, so
                        // the wildcard is required by the compiler even
                        // though there are two variants today.
                        _ => 0.0,
                    };
                    // Ctrl+wheel is the page's zoom gesture.
                    if modifiers.control_key() || modifiers.super_key() {
                        let target = view.font_scale + if dy < 0.0 { 0.1 } else { -0.1 };
                        if view.set_font_scale(target) {
                            persist_prefs(&view);
                        }
                    } else {
                        view.scroll_by(dy);
                    }
                    window.request_redraw();
                }
                WindowEvent::KeyboardInput { event, .. } => {
                    use tao::event::ElementState;
                    if event.state == ElementState::Pressed {
                        match view.key(&event.logical_key, event.physical_key, modifiers) {
                            KeyAction::Ignored => {}
                            KeyAction::Redraw => {
                                // The title follows the active document, so
                                // closing or switching tabs retitles at once.
                                window.set_title(&format!("mdview — {}", view.title(view.active())));
                                // A newly shown empty tab loads its recent list.
                                with_store(|store| view.ensure_home_loaded(store));
                                window.request_redraw();
                            }
                            KeyAction::Paste => {
                                paste_from_clipboard(&mut view, &window);
                                // A pasted document may match a saved one.
                                with_store(|store| view.check_similar(store));
                            }
                            KeyAction::ExportPdf => export_pdf(&view),
                            KeyAction::OpenFile => {
                                #[cfg(target_os = "windows")]
                                open_file_dialog(&mut view, &window);
                            }
                            KeyAction::AnnotateAdd => {
                                // Ctrl+Alt+H: highlight the selection.
                                add_selection_annotation(&mut view, dark);
                                window.request_redraw();
                            }
                            KeyAction::AnnotateRemove => {
                                // Ctrl+Alt+D: remove the annotations the
                                // selection touches.
                                let ids = view.annotation_ids_in_selection();
                                if !ids.is_empty() {
                                    if let Ok(store) = crate::db::store() {
                                        if let Ok(store) = store.lock() {
                                            for id in ids {
                                                let _ = store.annotation_delete(id);
                                            }
                                        }
                                    }
                                    let doc = view.saved_id;
                                    load_annotations(&mut view, doc, dark);
                                    window.request_redraw();
                                }
                            }
                            KeyAction::Save => {
                                // Ctrl+S: one store write for the active
                                // document; its row id is kept for renames and
                                // later saves, and its annotations reload.
                                match crate::db::store().and_then(|store| {
                                    store
                                        .lock()
                                        .map_err(|_| "document database lock poisoned".to_string())
                                }) {
                                    Ok(store) => match view.save(&store) {
                                        Ok(()) => {
                                            let doc = view.saved_id;
                                            load_annotations(&mut view, doc, dark);
                                            window.set_title(&format!(
                                                "mdview — {}",
                                                view.title(view.active())
                                            ));
                                            window.request_redraw();
                                        }
                                        Err(err) => eprintln!("mdview: could not save: {err}"),
                                    },
                                    Err(err) => eprintln!("mdview: could not save: {err}"),
                                }
                            }
                            KeyAction::RenameCommit => {
                                commit_rename(&mut view);
                                window.set_title(&format!(
                                    "mdview — {}",
                                    view.title(view.active())
                                ));
                                window.request_redraw();
                            }
                            KeyAction::HomeSearch => {
                                with_store(|store| {
                                    let _ = view.home.load(store);
                                });
                                view.scroll = 0.0;
                                window.request_redraw();
                            }
                            KeyAction::HomeOpen(i) => {
                                with_store(|store| open_saved(&mut view, store, i));
                                window.set_title(&format!(
                                    "mdview — {}",
                                    view.title(view.active())
                                ));
                                window.request_redraw();
                            }
                            KeyAction::AnnotationSave => {
                                // The palette's note auto-saves as it is
                                // typed: one store write per change.
                                with_store(|store| save_editor_note(&mut view, store));
                                window.request_redraw();
                            }
                            KeyAction::Display => {
                                persist_prefs(&view);
                                window.request_redraw();
                            }
                            KeyAction::Fullscreen => {
                                let on = window.fullscreen().is_some();
                                window.set_fullscreen(if on {
                                    None
                                } else {
                                    Some(tao::window::Fullscreen::Borderless(None))
                                });
                            }
                            KeyAction::SaveAndCloseTab(i) => {
                                match crate::db::store().and_then(|store| {
                                    store
                                        .lock()
                                        .map_err(|_| "document database lock poisoned".to_string())
                                }) {
                                    Ok(store) => {
                                        let _ = view.save(&store);
                                    }
                                    Err(err) => eprintln!("mdview: could not save: {err}"),
                                }
                                view.close(i);
                                window.request_redraw();
                            }
                            KeyAction::SaveAndExit => {
                                match crate::db::store().and_then(|store| {
                                    store
                                        .lock()
                                        .map_err(|_| "document database lock poisoned".to_string())
                                }) {
                                    Ok(store) => {
                                        let _ = view.save(&store);
                                    }
                                    Err(err) => eprintln!("mdview: could not save: {err}"),
                                }
                                *control_flow = ControlFlow::Exit;
                            }
                            KeyAction::Exit => *control_flow = ControlFlow::Exit,
                        }
                        // Settings changed by the key need one prefs write.
                        if view.prefs_dirty {
                            persist_prefs(&view);
                            view.prefs_dirty = false;
                        }
                    }
                }
                WindowEvent::DroppedFile(path) => match view.open_path(&path) {
                    Ok(()) => {
                        window.set_title(&format!("mdview — {}", view.title(view.active())));
                        window.request_redraw();
                    }
                    Err(err) => {
                        // The document is unchanged; say so instead of
                        // silently ignoring the drop.
                        eprintln!("mdview: could not open dropped file: {err}");
                    }
                },
                _ => {}
            },
            Event::UserEvent(remote) => {
                match remote {
                    NativeRemote::NewTab => view.open("", String::new()),
                    NativeRemote::Open { name, text, base, source } => {
                        if !base.is_empty() {
                            // Same confinement as the WebView path: local
                            // media may only come from folders the user opened.
                            crate::grant_open_root(&base);
                        }
                        view.open(&text, name);
                        view.base = if base.is_empty() { None } else { Some(base) };
                        let base_ref = view.base.clone().unwrap_or_default();
                        view.saved_id = crate::native_document_id(&source, &base_ref);
                        if let Some(id) = view.saved_id {
                            with_store(|store| view.adopt_saved(store, id));
                        }
                        view.source = source;
                    }
                }
                window.set_title(&format!("mdview — {}", view.title(view.active())));
                window.request_redraw();
            }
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
                // The document lays out below the tab strip.
                let strip = TAB_STRIP * view.scale;
                view.set_top_inset(strip);
                view.paint(&mut pixmap);
                chrome.set_scale(view.scale);
                paint_tabs(&mut pixmap, &view, &mut chrome, &mut chrome_cache, &mut tab_hits);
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

    /// The painted horizontal span of a text item, from its shaped glyphs.
    fn painted_span(t: &PlacedText) -> (f32, f32) {
        let (mut lo, mut hi) = (f32::MAX, f32::MIN);
        for line in t.layout.lines() {
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(g) = item {
                    for glyph in g.positioned_glyphs() {
                        lo = lo.min(glyph.x);
                        hi = hi.max(glyph.x + glyph.advance);
                    }
                }
            }
        }
        (lo, hi)
    }

    #[test]
    fn an_rtl_paragraph_starts_at_the_left_edge() {
        // The app's CSS sets no `direction`, so a block's base is LTR: an
        // Arabic-only paragraph is an RTL run inside an LTR paragraph,
        // aligned to the left edge. `Auto` would make the paragraph itself
        // RTL and push the whole line to the right margin.
        let laid = Engine::new().layout(
            &Document::parse("مرحبا بالعالم\n"),
            800.0,
            1.0,
            None,
            &Theme::light(),
        );
        let t = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) => Some(t),
                _ => None,
            })
            .unwrap();
        let (lo, hi) = painted_span(t);
        assert!(lo < 1.0, "RTL paragraph does not start at the left edge: {lo}");
        assert!(hi < 400.0, "RTL paragraph is right-aligned: {hi}");
    }

    #[test]
    fn an_rtl_html_block_starts_at_the_left_edge() {
        // A raw HTML block is laid out through `Cursor::text` ->
        // `Engine::text_layout`, a different path from a markdown paragraph
        // (`text_flat`). Its base direction is LTR too (the app sets no
        // `direction`), so Arabic-only <details> content is left-aligned,
        // exactly as Chromium renders it; `Auto` would right-align it.
        let laid = Engine::new().layout(
            &Document::parse("<details open>\nمرحبا بالعالم\n</details>\n"),
            800.0,
            1.0,
            None,
            &Theme::light(),
        );
        let t = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if laid.text[t.range.clone()].contains("مرحبا") => Some(t),
                _ => None,
            })
            .expect("the HTML block's text is placed");
        let (lo, hi) = painted_span(t);
        assert!(lo < 1.0, "RTL HTML block does not start at the left edge: {lo}");
        assert!(hi < 400.0, "RTL HTML block is right-aligned: {hi}");
    }

    #[test]
    fn display_math_inside_a_paragraph_is_a_block() {
        // `.math-display{display:block}`: a display formula mid-sentence
        // takes its own centred line with KaTeX's 1em margins, and the text
        // after it continues on a new line below - the same geometry as a
        // standalone display block.
        let inline = Engine::new().layout(
            &Document::parse("before $$\\frac{1}{2}$$ after\n"),
            800.0,
            1.0,
            None,
            &Theme::light(),
        );
        let standalone = Engine::new().layout(
            &Document::parse("before\n\n$$\\frac{1}{2}$$\n\nafter\n"),
            800.0,
            1.0,
            None,
            &Theme::light(),
        );
        let parts = |laid: &LaidOut| {
            let (mut before, mut image, mut after) = (None, None, None);
            for item in &laid.items {
                match item {
                    Placed::Image(i) => image = Some((i.x, i.y, i.w, i.h)),
                    Placed::Text(t) if laid.text[t.range.clone()].trim().starts_with("before") => {
                        before = Some((t.y, t.layout.height()))
                    }
                    Placed::Text(t) if laid.text[t.range.clone()].trim().starts_with("after") => {
                        after = Some(t.y)
                    }
                    _ => {}
                }
            }
            (before.unwrap(), image.unwrap(), after.unwrap())
        };
        let ((by, bh), (x, y, w, h), after) = parts(&inline);
        let ((_, _), (sx, _, sw, sh), _) = parts(&standalone);
        // The formula is centred in the column exactly where the standalone
        // block puts it, at the same size.
        assert!((x - sx).abs() < 0.5, "centred at {x}, standalone {sx}");
        assert!((w - sw).abs() < 0.5 && (h - sh).abs() < 0.5, "size {w}x{h}, standalone {sw}x{sh}");
        // The text before the formula ends above it, the text after starts
        // below it, and both gaps are KaTeX's 1em margins (the line box may
        // add its own leading below the text).
        assert!(by + bh <= y, "text before ends at {}, formula starts at {y}", by + bh);
        assert!(y - (by + bh) >= BODY - 1.0, "top margin {}", y - (by + bh));
        assert!(after >= y + h + BODY - 1.0, "text after starts at {after}, formula ends at {}", y + h);
        // The copy index carries the TeX source once, between the words.
        assert_eq!(inline.text.matches("\\frac{1}{2}").count(), 1);
        assert!(inline.text.starts_with("before"));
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
        // What the app's Ctrl+A / Ctrl+C yields: select_all selects the whole
        // document index (not the TOC page chrome), separators and all, and
        // the copy adds the page-chrome exits when the tail protects them.
        let mut view = NativeView::new(&text, "fixture".into(), (255, 255, 255, 255));
        view.base = base.clone();
        view.resize(788, 750);
        view.select_all();
        let copied = view.selection_text().unwrap_or_default();
        let mut expected = laid.text.clone();
        if laid.ends_at_exit {
            expected.push_str(&"\n".repeat(view.toc_exits));
        }
        assert_eq!(
            copied,
            expected,
            "Ctrl+A copy must be the whole index plus page-chrome exits"
        );
        std::fs::write(out, &copied).unwrap();
    }

    #[test]
    fn thai_breaks_at_word_boundaries() {
        // ICU4X's complex-script dictionaries (parley's `complex-scripts`
        // feature) are what let a Thai line break between words; without them
        // the segmenter logs "No segmentation model" and cuts mid-word, as
        // this test's sentinels catch. The text has no spaces, so every break
        // is a dictionary decision.
        let md = "ภาษาไทยไม่มีช่องว่างระหว่างคำดังนั้นการตัดบรรทัดต้องอาศัยการแบ่งคำที่ถูกต้อง";
        // Common Thai words that must never straddle a line boundary.
        const WORDS: &[&str] = &["ระหว่าง", "บรรทัด", "ช่องว่าง", "ถูกต้อง"];
        let theme = Theme::light();
        // Narrow enough to wrap many times (the layout clamps its column to
        // 160 px, so the exact width is not the knob).
        let laid = Engine::new().layout(&Document::parse(md), 160.0, 1.0, None, &theme);
        let t = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) => Some(t),
                _ => None,
            })
            .unwrap();
        // Every line boundary as an offset into the paragraph's text.
        let bounds: Vec<usize> = t.layout.lines().map(|l| l.text_range().end).collect();
        assert!(bounds.len() > 3, "the fixture did not wrap: {bounds:?}");
        for bound in bounds {
            for word in WORDS {
                for (at, _) in md.match_indices(word) {
                    assert!(
                        bound <= at || bound >= at + word.len(),
                        "line break at {bound} splits {word:?}"
                    );
                }
            }
        }
    }


    #[test]
    fn inline_math_is_one_box_in_the_layout_and_the_tex_in_the_index() {
        let doc = Document::parse("a $x^2$ b\n");
        let laid = Engine::new().layout(&doc, 800.0, 1.0, None, &Theme::light());
        // The copy index keeps the TeX source, like Chromium's serializer.
        assert_eq!(laid.text.trim_end(), "a x^2 b");
        let t = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if !t.math.is_empty() => Some(t),
                _ => None,
            })
            .expect("the math run is placed");
        assert_eq!(t.math.len(), 1);
        let m = &t.math[0];
        assert_eq!(m.layout.len(), '\u{fffc}'.len_utf8());
        // Both edges of the object map onto its source, and text after it is
        // shifted by the length difference.
        assert_eq!(t.index_at(m.layout.start), m.index.start);
        assert_eq!(t.index_at(m.layout.end), m.index.end);
        assert_eq!(t.index_at(m.layout.end + 2), m.index.end + 2);
        // A caret anywhere inside the source sits on the object.
        assert_eq!(t.layout_at(m.index.start + 1), m.layout.start);
        assert_eq!(t.index_range(m.layout.clone()), m.index.clone());
        assert!(m.width > 0.0 && m.height > 0.0 && m.baseline > 0.0);
    }

    #[test]
    fn clicking_inline_math_lands_in_its_source() {
        let mut view = NativeView::new("a $x^2$ b\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let laid = view.laid.as_ref().unwrap();
        let t = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if !t.math.is_empty() => Some(t),
                _ => None,
            })
            .unwrap();
        let (index, base) = (t.math[0].index.clone(), t.range.start);
        let mut rect = None;
        for line in t.layout.lines() {
            for item in line.items() {
                if let PositionedLayoutItem::InlineBox(b) = item {
                    rect = Some((t.x + b.x, t.y + b.y, b.width, b.height));
                }
            }
        }
        let (x, y, w, h) = rect.expect("the box is positioned");
        // Anywhere on the box - across and down; the box is the formula's
        // full inline-block extent - lands inside the TeX source it stands
        // for...
        for fx in [0.1, 0.5, 0.9] {
            for fy in [0.1, 0.5, 0.9] {
                let at = view.position_at(x + w * fx, y + h * fy).unwrap();
                let local = at - base;
                assert!(local >= index.start && local <= index.end, "{at} outside {index:?}");
            }
        }
        // ...and a point past the box is past the source too.
        let at = view.position_at(x + w + 40.0, y + h / 2.0).unwrap();
        assert!(at - base > index.end, "{at} not past {index:?}");
    }

    #[test]
    fn inline_math_paints_inside_its_box() {
        let doc = Document::parse("M $x^2+1$ M\n");
        let laid = Engine::new().layout(&doc, 800.0, 1.0, None, &Theme::light());
        let theme = Theme::light();
        let mut pixmap = Pixmap::new(800, 200).unwrap();
        paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
        let mut rect = None;
        for item in &laid.items {
            let Placed::Text(t) = item else { continue };
            for line in t.layout.lines() {
                for item in line.items() {
                    if let PositionedLayoutItem::InlineBox(b) = item {
                        rect = Some((t.x + b.x, t.y + b.y, b.width, b.height, b.y + b.baseline.unwrap(), line.metrics().baseline));
                    }
                }
            }
        }
        let (x, y, w, h, box_baseline, line_baseline) = rect.expect("the box is positioned");
        // The box is an inline-block: it has the formula's extent, and its
        // baseline sits on the line's baseline (one line, so the line's
        // baseline is measured from the same origin as the box's y).
        assert!(h > 4.0, "the box reserves the formula's height ({h})");
        assert!(
            (box_baseline - line_baseline).abs() < 0.5,
            "box baseline {box_baseline} is not on the line baseline {line_baseline}"
        );
        let bg = [theme.bg[0], theme.bg[1], theme.bg[2]];
        let ink = |x0: f32, y0: f32, x1: f32, y1: f32| {
            let mut n = 0;
            for py in y0.max(0.0) as u32..(y1.min(200.0)) as u32 {
                for px in x0.max(0.0) as u32..(x1.min(800.0)) as u32 {
                    let i = ((py * 800 + px) * 4) as usize;
                    let d = pixmap.data();
                    if [d[i], d[i + 1], d[i + 2]] != bg {
                        n += 1;
                    }
                }
            }
            n
        };
        assert!(ink(x, y, x + w, y + h) > 20, "the formula drew nothing");
        // One line of text: everything above and below the box is empty
        // paper, so all the ink is the box's (one pixel of slack for
        // antialiasing at the edges).
        assert_eq!(ink(x, 0.0, x + w, y - 1.0), 0, "ink above the box");
        assert_eq!(ink(x, y + h + 1.0, x + w, 200.0), 0, "ink below the box");
    }

    #[test]
    fn fallback_covers_every_sample_script() {
        // fontique returns one family per script on Windows (Han -> Yu Gothic
        // UI, which lacks simplified-only Han; Common -> nothing), so the
        // font context appends stacks of its own. A missing face shows as a
        // .notdef glyph (id 0), never as an error.
        let theme = Theme::light();
        for sample in ["这", "⑀", "日本語", "한국어", "مرحبا", "שלום", "नमस्ते", "ภาษาไทย", "ខ្មែរ", "தமிழ்"] {
            let laid = Engine::new().layout(&Document::parse(sample), 800.0, 1.0, None, &theme);
            let t = laid
                .items
                .iter()
                .find_map(|i| match i {
                    Placed::Text(t) => Some(t),
                    _ => None,
                })
                .unwrap();
            for line in t.layout.lines() {
                for run in line.runs() {
                    for cluster in run.clusters() {
                        for glyph in cluster.glyphs() {
                            assert_ne!(glyph.id, 0, "{sample:?} fell back to .notdef");
                        }
                    }
                }
            }
        }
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
        let ImageData::Pixels(pixels) = &image.data else {
            panic!("a decoded image is pixels");
        };
        assert_eq!(
            (pixels.width(), pixels.height()),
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
                let tag = match item {
                    Placed::Text(_) => "text",
                    Placed::IndexOnly(_) => "index",
                    _ => "other",
                };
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
                        // A code line's source carries its own line break,
                        // which has no glyph to paint: the run may own one
                        // trailing '\n' beyond its painted text.
                        let owns = t.range.len() == t.layout.text_len()
                            || (t.range.len() == t.layout.text_len() + 1
                                && laid.text[t.range.clone()].ends_with('\n'));
                        assert!(owns, "range {:?}", t.range);
                        t.range.clone()
                    }
                    Placed::IndexOnly(i) => i.range.clone(),
                    _ => continue,
                };
                runs += 1;
                assert!(range.start >= last, "runs overlap: {:?} after {last}", range);
                assert!(!range.is_empty(), "indexed run owns nothing");
                assert!(
                    range.end <= laid.text.len(),
                    "{tag} range {:?} beyond the index ({} bytes), tail {:?}",
                    range,
                    laid.text.len(),
                    &laid.text[range.start.min(laid.text.len())..]
                );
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
    fn find_all_is_case_insensitive_and_slices_the_original() {
        let text = "Hello hello HELLO";
        let hits = find_all(text, "hello");
        assert_eq!(hits.len(), 3);
        for r in &hits {
            assert_eq!(text[r.clone()].to_lowercase(), "hello");
        }
        // Non-overlapping, left to right.
        assert_eq!(find_all("aaaa", "aa"), vec![0..2, 2..4]);
        // An empty or absent needle finds nothing.
        assert!(find_all("abc", "").is_empty());
        assert!(find_all("abc", "abcd").is_empty());
        // Every range is non-empty and on char boundaries.
        let text = "one ONE One one";
        for r in find_all(text, "one") {
            assert!(r.start < r.end);
            assert!(text.is_char_boundary(r.start) && text.is_char_boundary(r.end));
        }
    }

    #[test]
    fn find_all_matches_whole_chars_only() {
        // 'İ' lowers to "i" + combining dot: "i" alone is not a whole-char
        // match, the full lowering is.
        let text = "İstanbul";
        assert!(find_all(text, "i").is_empty());
        let hits = find_all(text, "i\u{307}");
        assert_eq!(hits, vec![0..2]);
        assert_eq!(&text[hits[0].clone()], "İ");
        // Astral chars are 4 bytes; ranges still slice the original exactly.
        let text = "😀日本語😀 日本語";
        let hits = find_all(text, "日本語");
        assert_eq!(hits.len(), 2);
        for r in &hits {
            assert_eq!(&text[r.clone()], "日本語");
        }
    }

    #[test]
    fn find_all_folds_case_like_unicode() {
        // Full case folding, not just lowercase: ß folds to "ss", so it
        // matches SS, and final sigma folds to sigma.
        let text = "Straße STRASSE";
        let hits = find_all(text, "strasse");
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(&text[hits[0].clone()], "Straße");
        assert_eq!(&text[hits[1].clone()], "STRASSE");
        assert_eq!(find_all("ΟΣ", "ος").len(), 1, "final sigma must match sigma");
        assert_eq!(find_all("ς σ Σ", "σ").len(), 3);
        // A ligature folds to its letters.
        assert_eq!(find_all("e\u{fb03}cient", "efficient").len(), 1);
    }

    /// The brute-force definition: try every char start, consume whole
    /// haystack chars while their fold matches the needle's next chars, and
    /// take the leftmost non-overlapping hits. Independent of the KMP code.
    fn find_naive(haystack: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
        let needle: Vec<char> = needle.chars().flat_map(fold).collect();
        if needle.is_empty() {
            return Vec::new();
        }
        let chars: Vec<(usize, Vec<char>)> = haystack
            .char_indices()
            .map(|(i, c)| (i, fold(c).into_iter().collect()))
            .collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let mut m = 0;
            let mut j = i;
            while j < chars.len()
                && m + chars[j].1.len() <= needle.len()
                && needle[m..m + chars[j].1.len()] == chars[j].1[..]
            {
                m += chars[j].1.len();
                j += 1;
            }
            if m == needle.len() {
                let end = chars.get(j).map_or(haystack.len(), |c| c.0);
                out.push(chars[i].0..end);
                i = j;
            } else {
                i += 1;
            }
        }
        out
    }

    #[test]
    fn find_all_agrees_with_the_brute_force_definition() {
        // A tiny deterministic generator: xorshift over an alphabet of the
        // chars that make folding and char alignment interesting.
        let alphabet: Vec<char> =
            "aAİi̇ßẞΣσς高😀e\u{301}f\u{fb03}\u{0} \n".chars().collect();
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        for _ in 0..2000 {
            let h: String = (0..next(24)).map(|_| alphabet[next(alphabet.len())]).collect();
            let n: String = (0..next(5)).map(|_| alphabet[next(alphabet.len())]).collect();
            assert_eq!(find_all(&h, &n), find_naive(&h, &n), "haystack {h:?} needle {n:?}");
        }
    }

    #[test]
    fn find_all_is_capped() {
        let text = "a".repeat(MAX_FIND_MATCHES + 100);
        let hits = find_all(&text, "a");
        assert_eq!(hits.len(), MAX_FIND_MATCHES);
        assert_eq!(hits[MAX_FIND_MATCHES - 1], MAX_FIND_MATCHES - 1..MAX_FIND_MATCHES);
    }

    #[test]
    fn find_navigation_wraps_and_stays_in_bounds() {
        let md = "alpha beta gamma\n\nalpha delta alpha\n";
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        view.open_find();
        assert!(view.find_is_open());
        for ch in "alpha".chars() {
            view.find_type(ch);
        }
        let find = view.find.clone().unwrap();
        assert_eq!(find.matches.len(), 3);
        assert_eq!(find.current, 0);
        view.find_next();
        assert_eq!(view.find.as_ref().unwrap().current, 1);
        view.find_next();
        assert_eq!(view.find.as_ref().unwrap().current, 2);
        view.find_next();
        assert_eq!(view.find.as_ref().unwrap().current, 0, "next wraps");
        view.find_previous();
        assert_eq!(view.find.as_ref().unwrap().current, 2, "previous wraps");
        // Backspacing to an empty query clears the matches.
        for _ in 0..5 {
            view.find_backspace();
        }
        let find = view.find.as_ref().unwrap();
        assert_eq!(find.query, "");
        assert!(find.matches.is_empty());
        view.close_find();
        assert!(!view.find_is_open());
    }

    #[test]
    fn open_find_seeds_from_the_selection() {
        let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let start = text.find("quoted").unwrap();
        view.set_selection(start, start + "quoted text".len());
        view.open_find();
        assert_eq!(view.find.as_ref().unwrap().query, "quoted text");
        assert!(!view.find.as_ref().unwrap().matches.is_empty());
    }

    #[test]
    fn find_reveals_the_current_match_without_touching_the_index() {
        // One long paragraph: a single text run of many lines, so revealing
        // the run's top instead of the match's line would leave the match
        // off-screen.
        let md = format!(
            "{} needle at the end\n",
            "filler words that wrap across the window width. ".repeat(200)
        );
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let before = view.laid.as_ref().unwrap().text.clone();
        assert_eq!(view.scroll, 0.0);
        view.open_find();
        for ch in "needle".chars() {
            view.find_type(ch);
        }
        // The find bar's own text is not part of the document index.
        assert_eq!(view.laid.as_ref().unwrap().text, before);
        let find = view.find.clone().unwrap();
        assert_eq!(find.matches.len(), 1);
        let range = find.matches[0].clone();
        // The match's own line is in the viewport...
        let t = view
            .laid
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find_map(|item| match item {
                Placed::Text(t) if t.range.contains(&range.start) => Some(t),
                _ => None,
            })
            .unwrap();
        let local = t.layout_at(range.start - t.range.start);
        let line = t
            .layout
            .lines()
            .find(|l| l.text_range().contains(&local))
            .unwrap();
        let y = t.y + line.metrics().content_block_min_coord;
        let (top, bottom) = (view.scroll, view.scroll + view.height as f32);
        assert!(y >= top && y <= bottom, "match line at {y} outside [{top}, {bottom}]");
        // ...while the paragraph itself starts well above the viewport, so
        // revealing the run top cannot have produced this scroll.
        assert!(t.layout.height() > view.height as f32 * 2.0);
        assert!(t.y < top, "paragraph top {} is still visible", t.y);
    }

    /// The painted x-span of the clusters covering `range` in one run, walked
    /// independently of the painter (per line: line offset, then advances).
    fn cluster_span(text: &PlacedText, range: &std::ops::Range<usize>) -> (f32, f32) {
        let mut lo = f32::MAX;
        let mut hi = f32::MIN;
        for line in text.layout.lines() {
            let mut pen = line.metrics().offset + line.metrics().inline_min_coord;
            for run in line.runs() {
                for cluster in run.visual_clusters() {
                    let a = text.range.start + cluster.text_range().start;
                    let b = text.range.start + cluster.text_range().end;
                    if a < range.end && b > range.start && b > a {
                        lo = lo.min(pen);
                        hi = hi.max(pen + cluster.advance());
                    }
                    pen += cluster.advance();
                }
            }
        }
        (lo, hi)
    }

    #[test]
    fn find_highlights_are_painted_behind_the_glyphs() {
        // The match sits in the second paragraph, so its run has a nonzero
        // text offset: a local-vs-absolute mixup would highlight the whole
        // run, and the span check below would see it.
        let document = Document::parse("first paragraph here\n\nhello world again\n");
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 500.0, 1.0, None, &theme);
        let world = laid.text.find("world").unwrap();
        let range = world..world + "world".len();
        let mut plain = Pixmap::new(400, 200).unwrap();
        let mut all_only = Pixmap::new(400, 200).unwrap();
        let mut current = Pixmap::new(400, 200).unwrap();
        paint(&mut plain, &laid, &theme, 0.0, &mut GlyphCache::new());
        paint_highlights(
            &mut all_only,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            std::slice::from_ref(&range),
            None,
            &[],
        );
        paint_highlights(
            &mut current,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            std::slice::from_ref(&range),
            Some(&range),
            &[],
        );
        let changed = plain
            .data()
            .chunks_exact(4)
            .zip(all_only.data().chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(changed > 50, "find highlight not painted ({changed} px)");
        // The current match is painted stronger than the other matches.
        assert!(
            all_only.data() != current.data(),
            "current match looks like a plain match"
        );
        assert!(
            theme.find_current_color()[3] > theme.find_match_color()[3],
            "current must be stronger"
        );
        // Glyphs are drawn on top of the highlight: the ink survives.
        let ink = |p: &Pixmap| p.data().chunks_exact(4).filter(|px| px[0] < 150).count();
        assert!(ink(&current) >= ink(&plain));
        // Every changed pixel is inside the match's own span: nothing before
        // it in the run is highlighted.
        let t = laid
            .items
            .iter()
            .find_map(|item| match item {
                Placed::Text(t) if t.range.contains(&range.start) => Some(t),
                _ => None,
            })
            .unwrap();
        assert!(t.range.start > 0, "the fixture must exercise a nonzero run offset");
        let (lo, hi) = cluster_span(t, &range);
        assert!(hi > lo);
        for (i, (a, b)) in plain
            .data()
            .chunks_exact(4)
            .zip(all_only.data().chunks_exact(4))
            .enumerate()
        {
            if a != b {
                let x = (i % 400) as f32;
                assert!(
                    x >= t.x + lo - 1.0 && x <= t.x + hi + 1.0,
                    "highlight at x={x} outside the match span [{}, {}]",
                    t.x + lo,
                    t.x + hi
                );
            }
        }
    }

    /* ----------------------------- annotations ----------------------------- */

    fn anchor(exact: &str, prefix: &str, suffix: &str, start: usize, end: usize) -> AnnotationAnchor {
        AnnotationAnchor {
            exact: exact.to_string(),
            prefix: prefix.to_string(),
            suffix: suffix.to_string(),
            start,
            end,
        }
    }

    #[test]
    fn anchors_resolve_like_the_webview() {
        // Offsets win when the quote is still there.
        let text = "one target two target";
        let a = anchor("target", "", "", 4, 10);
        assert_eq!(resolve_anchor(text, &a), Some(4..10));
        // A unique quote is found anywhere.
        let unique = "one target here";
        let a = anchor("target", "", "", 0, 6);
        assert_eq!(resolve_anchor(unique, &a), Some(4..10));
        // Duplicated with stale offsets and agreeing context: the context
        // decides (long prefix before the second occurrence).
        let a = anchor("target", "o target two ", "", 99, 99);
        assert_eq!(resolve_anchor(text, &a), Some(15..21));
        // Duplicated with no context to tell them apart: a tie is refused.
        let a = anchor("target", "", "", 99, 99);
        assert_eq!(resolve_anchor(text, &a), None);
        // No occurrence, empty quote: nothing.
        assert_eq!(resolve_anchor(text, &anchor("absent", "", "", 0, 6)), None);
        assert_eq!(resolve_anchor(text, &anchor("  ", "", "", 0, 2)), None);
        // Offsets are UTF-16 units, like the store's JS positions: unit 2
        // in "éee" is the second e (byte 3), not byte 2.
        let a = anchor("e", "", "", 2, 3);
        assert_eq!(resolve_anchor("éee", &a), Some(3..4));
        // Overlapping occurrences count separately, like indexOf(i + 1).
        let a = anchor("aa", "", "", 9, 11);
        assert_eq!(resolve_anchor("aaa", &a), None);
        // Context is scored in UTF-16 units: 4 emoji are 8 units, so the
        // context gate passes where a char count (4) would refuse.
        let text = "😀😀😀😀target xx target";
        let a = anchor("target", "😀😀😀😀", "", 99, 105);
        assert_eq!(resolve_anchor(text, &a), Some(16..22));
        // The suffix counts units too: two different astral chars share a
        // low surrogate, and the WebView counts that half-match.
        let text = "abcd🈀target1234567ZZZZZZZZtargetyyyyyyy";
        let a = anchor("target", "abcd😀", "1234567", 0, 6);
        assert_eq!(resolve_anchor(text, &a), Some(8..14));
        // `trim()` is ECMAScript's: NEL is kept (a valid anchor), the BOM and
        // the information separators are not JS whitespace either.
        let a = anchor("\u{85}", "", "", 0, 1);
        assert_eq!(resolve_anchor("\u{85}abc", &a), Some(0..2));
        let a = anchor("\u{1c}", "", "", 0, 1);
        assert_eq!(resolve_anchor("\u{1c}abc", &a), Some(0..1));
        let a = anchor("\u{feff}", "", "", 0, 1);
        assert_eq!(resolve_anchor("\u{feff}abc", &a), None);
    }

    #[test]
    fn annotations_reanchor_across_edits_and_paint() {
        let md = "intro line\n\nthe marked passage here\n";
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let start = text.find("marked").unwrap();
        let a = anchor("marked passage", &text[..start], " here", start, start + 14);
        view.set_annotations(&[LoadedAnnotation { id: None, anchor: a, color: [255, 200, 0, 120], color_name: "yellow".into(), note: String::new() }]);
        assert_eq!(view.annotations()[0].range, start..start + 14);
        // An edit before the passage moves it; the anchor follows on paint.
        view.set_document("a much longer introduction line\n\nthe marked passage here\n", String::new());
        // The accessor never returns ranges into the old text.
        assert!(view.annotations().is_empty(), "stale ranges after set_document");
        let mut pixmap = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut pixmap);
        let text = view.laid.as_ref().unwrap().text.clone();
        let moved = text.find("marked").unwrap();
        assert!(moved > start);
        assert_eq!(view.annotations()[0].range, moved..moved + 14);
        // Painting the annotation changes pixels where no other layer is.
        // Compare only the highlight layer (paint_highlights): the window
        // chrome added around it (badge, propose button) is a different
        // layer and must not leak into the masks.
        view.set_annotations(&[LoadedAnnotation {
            id: None,
            anchor: anchor("marked passage", "", "", moved, moved + 14),
            color: [255, 200, 0, 120],
            color_name: "yellow".into(),
            note: String::new(),
        }]);
        let mut painted = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut painted);
        let changed = |a: &Pixmap, b: &Pixmap| -> Vec<usize> {
            a.data()
                .chunks_exact(4)
                .zip(b.data().chunks_exact(4))
                .enumerate()
                .filter(|(_, (x, y))| x != y)
                .map(|(i, _)| i)
                .collect()
        };
        let mut blank = Pixmap::new(1100, 750).unwrap();
        let mut ann_layer = Pixmap::new(1100, 750).unwrap();
        let mut sel_layer = Pixmap::new(1100, 750).unwrap();
        {
            let laid = view.laid.as_ref().unwrap();
            let theme = view.theme;
            let scroll = view.scroll;
            let mut cache = GlyphCache::new();
            paint_highlights(&mut blank, laid, &theme, scroll, &mut cache, None, &[], None, &[]);
            let mut cache = GlyphCache::new();
            paint_highlights(
                &mut ann_layer,
                laid,
                &theme,
                scroll,
                &mut cache,
                None,
                &[],
                None,
                &view.annotations,
            );
            let sel = moved..moved + 14;
            let mut cache = GlyphCache::new();
            paint_highlights(
                &mut sel_layer,
                laid,
                &theme,
                scroll,
                &mut cache,
                Some(&sel),
                &[],
                None,
                &[],
            );
        }
        let ann_mask = changed(&blank, &ann_layer);
        assert!(!ann_mask.is_empty(), "annotation not painted");
        // The same range selected paints the same cells: the annotation is
        // confined to its own range, not just painted somewhere.
        assert_eq!(ann_mask, changed(&blank, &sel_layer), "annotation mask is not its range");
        // A note paints its marker at the end of the highlight.
        let end = moved + 14;
        let (mx, my, mh) = view.point_at_offset(end).unwrap();
        let (cx, cy) = (mx + 8.5, my + mh - 8.5 - view.scroll);
        let pixel = |p: &Pixmap, x: f32, y: f32| {
            let i = (y as usize * 1100 + x as usize) * 4;
            p.data()[i..i + 4].to_vec()
        };
        let before = pixel(&painted, cx, cy);
        view.set_annotations(&[LoadedAnnotation {
            id: Some(1),
            anchor: anchor("marked passage", "", "", moved, moved + 14),
            color: [255, 200, 0, 120],
            color_name: "yellow".into(),
            note: "a note".into(),
        }]);
        let mut noted = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut noted);
        assert_ne!(pixel(&noted, cx, cy), before, "note marker not painted");
    }

    #[test]
    fn annotation_layers_and_bounds() {
        let theme = Theme::light();
        let document = Document::parse("hello world\n");
        let laid = Engine::new().layout(&document, 800.0, 1.0, None, &theme);
        let world = laid.text.find("world").unwrap();
        let range = world..world + "world".len();
        let ann = |r: std::ops::Range<usize>| PaintedAnnotation { id: None, range: r, color: [255, 0, 0, 255] };
        let mut plain = Pixmap::new(400, 120).unwrap();
        paint(&mut plain, &laid, &theme, 0.0, &mut GlyphCache::new());
        // An empty range paints nothing - even inside one cluster, where the
        // binary search cannot skip it: "e" + combining acute is one grapheme.
        let combining = Document::parse("e\u{301}x\n");
        let laid_c = Engine::new().layout(&combining, 800.0, 1.0, None, &theme);
        let inside = laid_c.text.find('\u{301}').unwrap();
        let mut plain_c = Pixmap::new(400, 120).unwrap();
        paint(&mut plain_c, &laid_c, &theme, 0.0, &mut GlyphCache::new());
        let mut empty = Pixmap::new(400, 120).unwrap();
        paint_highlights(
            &mut empty,
            &laid_c,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            &[],
            None,
            &[ann(inside..inside)],
        );
        assert_eq!(plain_c.data(), empty.data(), "empty annotation painted");
        // The selection paints on top of an annotation strictly inside it
        // (its own antialiased edges are the only pixels where what lies
        // below can show, so the inner annotation must not change any).
        let mask = |p: &Pixmap| {
            p.data()
                .chunks_exact(4)
                .zip(plain.data().chunks_exact(4))
                .map(|(x, y)| x != y)
                .collect::<Vec<_>>()
        };
        let mut all = Pixmap::new(400, 120).unwrap();
        paint_highlights(
            &mut all,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            Some(&range),
            &[],
            None,
            &[ann(range.start + 2..range.end - 2)],
        );
        let mut sel = Pixmap::new(400, 120).unwrap();
        paint_highlights(
            &mut sel,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            Some(&range),
            &[],
            None,
            &[],
        );
        assert!(mask(&all).iter().any(|&x| x), "nothing painted");
        // The selection is opaque in this theme, so identical pixels prove
        // the annotation is under it.
        let diff = all
            .data()
            .chunks_exact(4)
            .zip(sel.data().chunks_exact(4))
            .enumerate()
            .find(|(_, (a, b))| a != b);
        assert!(
            diff.is_none(),
            "annotation shows above the selection at {:?}",
            diff.map(|(i, (a, b))| (i % 400, i / 400, a.to_vec(), b.to_vec()))
        );
        // A find match blends over an annotation, never replaces it: with the
        // annotation opaque red, no overlap pixel may be pure red, and some
        // must differ from the match alone (proving the annotation is there).
        let mut match_only = Pixmap::new(400, 120).unwrap();
        paint_highlights(
            &mut match_only,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            std::slice::from_ref(&range),
            None,
            &[],
        );
        let mut under = Pixmap::new(400, 120).unwrap();
        paint_highlights(
            &mut under,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            std::slice::from_ref(&range),
            None,
            &[ann(range.clone())],
        );
        let red = [255u8, 0, 0, 255];
        let mut differs = 0;
        for (a, b) in under.data().chunks_exact(4).zip(match_only.data().chunks_exact(4)) {
            assert_ne!(a, red, "annotation painted over the match");
            if a != b {
                differs += 1;
            }
        }
        assert!(differs > 20, "annotation not painted under the match ({differs} px)");
        // Index-only boxes (image alt text) highlight annotations too.
        let mut laid = LaidOut::default();
        laid.items.push(Placed::IndexOnly(PlacedIndex {
            range: 0..5,
            x: 10.0,
            y: 10.0,
            w: 20.0,
            h: 10.0,
        }));
        let mut boxed = Pixmap::new(100, 100).unwrap();
        paint_highlights(
            &mut boxed,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            &[],
            None,
            &[ann(0..5)],
        );
        let px = boxed.pixel(15, 12).unwrap();
        assert_ne!([px.red(), px.green(), px.blue()], theme.bg, "index-only annotation not painted");
        // ...but an empty range there paints nothing either.
        let mut boxed = Pixmap::new(100, 100).unwrap();
        paint_highlights(
            &mut boxed,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            &[],
            None,
            &[ann(2..2)],
        );
        let px = boxed.pixel(15, 12).unwrap();
        assert_eq!([px.red(), px.green(), px.blue()], theme.bg, "empty index-only annotation painted");
        // The strongest layer wins on index-only boxes too: a find match
        // over an annotation paints exactly the match, never the annotation.
        let mut both = Pixmap::new(100, 100).unwrap();
        paint_highlights(
            &mut both,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            &[0..5],
            None,
            &[ann(0..5)],
        );
        let mut match_box = Pixmap::new(100, 100).unwrap();
        paint_highlights(
            &mut match_box,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            &[0..5],
            None,
            &[],
        );
        assert_eq!(
            both.data(),
            match_box.data(),
            "annotation beat the find match on an index box"
        );
        let px = both.pixel(15, 12).unwrap();
        assert_ne!(
            [px.red(), px.green(), px.blue()],
            [255, 0, 0],
            "the annotation painted over the match"
        );
        // The rest of the chain: the selection and the current match alone
        // must each beat the annotation too.
        for (sel, cur) in [(Some(0..5), None), (None, Some(0..5))] {
            let mut with = Pixmap::new(100, 100).unwrap();
            paint_highlights(
                &mut with,
                &laid,
                &theme,
                0.0,
                &mut GlyphCache::new(),
                sel.as_ref(),
                &[],
                cur.as_ref(),
                &[ann(0..5)],
            );
            let mut without = Pixmap::new(100, 100).unwrap();
            paint_highlights(
                &mut without,
                &laid,
                &theme,
                0.0,
                &mut GlyphCache::new(),
                sel.as_ref(),
                &[],
                cur.as_ref(),
                &[],
            );
            assert_eq!(
                with.data(),
                without.data(),
                "annotation beat a stronger layer ({sel:?}, {cur:?}) on an index box"
            );
        }
    }

    #[test]
    fn the_find_bar_is_drawn_over_the_document() {
        let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let mut closed = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut closed);
        view.open_find();
        // Far longer than the bar can show: it must show its tail, clipped.
        for ch in "x".repeat(600).chars() {
            view.find_type(ch);
        }
        // Typing revealed a match while the query was still one char; the
        // final query matches nothing, so put the document back.
        view.scroll_top();
        let mut open = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut open);
        let w = 1100usize;
        let mut bar_px = 0;
        let mut outside = 0;
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (usize::MAX, 0, usize::MAX, 0);
        // The bar is (1100 - 340 - 12 - 10) .. (1100 - 22) wide, 12 .. 46 tall.
        for y in 0..750 {
            for x in 0..1100 {
                let i = (y * w + x) * 4;
                if closed.data()[i..i + 4] == open.data()[i..i + 4] {
                    continue;
                }
                if (736..=1079).contains(&x) && y <= 48 {
                    bar_px += 1;
                } else {
                    outside += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(bar_px > 1000, "find bar not painted ({bar_px} px)");
        assert_eq!(
            outside, 0,
            "the query leaked outside the bar ({outside} px in x {min_x}..={max_x}, y {min_y}..={max_y})"
        );
    }

    #[test]
    fn find_matches_follow_a_document_change() {
        let mut view = NativeView::new("alpha beta alpha\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.open_find();
        for ch in "alpha".chars() {
            view.find_type(ch);
        }
        assert_eq!(view.find.as_ref().unwrap().matches.len(), 2);
        // The new document contains the query twice: the stale ranges are
        // dropped, and the next paint must recompute them from the new text.
        view.set_document("alpha one alpha two alpha\n", String::new());
        assert!(view.find.as_ref().unwrap().matches.is_empty());
        let mut pixmap = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut pixmap);
        let find = view.find.as_ref().unwrap();
        assert_eq!(find.matches.len(), 3, "matches were not recomputed");
        let text = view.laid.as_ref().unwrap().text.clone();
        for m in &find.matches {
            assert_eq!(&text[m.clone()], "alpha");
        }
    }

    #[test]
    fn open_find_seeds_the_exact_index_slice() {
        let mut view = NativeView::new("first line here\n\nsecond line here\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let start = text.find("first").unwrap();
        let end = text.find("second").unwrap() + "second".len();
        view.set_selection(start, end);
        view.open_find();
        let find = view.find.as_ref().unwrap();
        // Newlines are kept: the query is matched against the same index.
        assert_eq!(find.query, text[start..end]);
        assert!(!find.matches.is_empty(), "a multi-line seed must match itself");
        assert_eq!(find.matches[0].start, start);
        view.close_find();

        // A resize drops the layout; the seed must still be there.
        view.set_selection(start, start + 5);
        view.resize(900, 750);
        view.open_find();
        assert_eq!(view.find.as_ref().unwrap().query, text[start..start + 5]);
    }

    #[test]
    fn find_bar_anchor_keeps_the_caret_visible() {
        let area = (100.0, 400.0);
        // Short LTR: left-aligned, caret after the text.
        assert_eq!(find_bar_anchor(0.0, 80.0, 80.0, (80.0, 80.0), area, false), (100.0, 180.0));
        // Short RTL: the line is right-aligned (offset 200 in a 280 wide
        // layout) and the caret is the logical end, the text's left edge.
        assert_eq!(find_bar_anchor(200.0, 80.0, 200.0, (200.0, 280.0), area, true), (120.0, 320.0));
        // Overflowing LTR: the caret anchors at the right edge.
        assert_eq!(find_bar_anchor(0.0, 900.0, 900.0, (0.0, 900.0), area, false), (-500.0, 400.0));
        // Overflowing RTL: the caret (the run's left edge) anchors left.
        assert_eq!(find_bar_anchor(100.0, 900.0, 100.0, (100.0, 1000.0), area, true), (0.0, 100.0));
        // Base RTL whose last logical run is LTR: the caret is that run's
        // right edge, and the run stays visible at the left edge.
        assert_eq!(find_bar_anchor(0.0, 900.0, 40.0, (0.0, 40.0), area, true), (100.0, 140.0));
        // Base LTR whose last logical run is RTL: mirrored.
        assert_eq!(find_bar_anchor(0.0, 900.0, 640.0, (640.0, 700.0), area, false), (-300.0, 340.0));
        // A last run wider than the area cannot fully fit: the caret stays
        // at the edge the run extends away from (left of an LTR run).
        assert_eq!(find_bar_anchor(0.0, 900.0, 500.0, (0.0, 500.0), area, true), (-100.0, 400.0));
        // Mirrored: an RTL run wider than the area, caret at its left edge.
        assert_eq!(find_bar_anchor(0.0, 900.0, 400.0, (400.0, 900.0), area, false), (-300.0, 100.0));
    }

    #[test]
    fn word_at_follows_uax29_boundaries() {
        let text = "hello, world";
        // A word keeps the spaces after it, like Chromium's double click.
        assert_eq!(word_at(text, 0), (0, 5));
        assert_eq!(word_at(text, 2), (0, 5));
        assert_eq!(word_at(text, 7), (7, 12));
        assert_eq!(word_at(text, 12), (7, 12));
        // In the space: the whitespace run itself.
        assert_eq!(word_at(text, 6), (6, 7));
        // Punctuation is its own segment, also keeping the following space.
        assert_eq!(word_at(text, 5), (5, 7));
        // Past the end clamps.
        assert_eq!(word_at(text, 99), (7, 12));

        // Multibyte text never splits a char; the word keeps its space.
        let text = "café au lait";
        assert_eq!(word_at(text, 1), (0, 6));
        for offset in 0..=text.len() {
            let (s, e) = word_at(text, offset);
            assert!(text.is_char_boundary(s) && text.is_char_boundary(e) && s < e);
        }
        // CJK segments per ideograph (UAX #29 without a dictionary).
        assert_eq!(word_at("日本語", 0), (0, 3));
        // An emoji is its own word.
        assert_eq!(word_at("a😀b", 2), (1, 5));
        assert_eq!(word_at("", 0), (0, 0));
    }

    #[test]
    fn word_drag_extends_by_whole_words() {
        let text = "alpha beta gamma";
        // Double click on "beta" (6..10), drag right into "gamma".
        let r = word_range_near(text, 6, 13);
        assert_eq!(&text[r], "beta gamma");
        // Dragging into a word does not pull in its trailing space (the
        // Chromium measurement: "alpha beta", not "alpha beta ").
        let r = word_range_near(text, 2, 7);
        assert_eq!(&text[r], "alpha beta");
        // ...but dragging into the space does.
        let r = word_range_near(text, 0, 5);
        assert_eq!(&text[r], "alpha ");
        // Drag left into "alpha".
        let r = word_range_near(text, 6, 2);
        assert_eq!(&text[r], "alpha beta");
        // Inside the same word stays that word.
        let r = word_range_near(text, 6, 8);
        assert_eq!(&text[r], "beta");
        // A whitespace anchor keeps its extent when dragging left.
        let r = word_range_near(text, 10, 8);
        assert_eq!(&text[r], "beta ");
        let r = word_range_near(text, 5, 2);
        assert_eq!(&text[r], "alpha ");
        // At a paragraph end the whole break is one word: "\n\n", not "\n".
        let text = "one two\n\nthree";
        let r = word_range_near(text, 0, 7);
        assert_eq!(&text[r], "one two\n\n");
        assert_eq!(word_at(text, 7), (7, 9));
    }

    #[test]
    fn select_word_at_selects_the_word() {
        let mut view = NativeView::new("alpha beta gamma\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.select_word_at(7);
        // Including the space after it, as Chromium does.
        assert_eq!(view.selection_text().unwrap(), "beta ");
        // Dragging by words from there keeps whole words, and the selection
        // keeps the drag's direction for a following Shift+click.
        view.extend_selection_by_word(6, 14);
        assert_eq!(view.selection_text().unwrap(), "beta gamma");
        let sel = view.selection.unwrap();
        assert_eq!((sel.anchor, sel.focus), (6, 16));
        view.extend_selection_by_word(6, 2);
        assert_eq!(view.selection_text().unwrap(), "alpha beta");
        let sel = view.selection.unwrap();
        assert_eq!((sel.anchor, sel.focus), (10, 0), "the anchor is the dragged-to end");
    }

    #[test]
    fn select_run_at_selects_the_paragraph_like_chromium() {
        let md = "first paragraph\n\nsecond paragraph\n\n- one\n- two\n- three\n\n> quote one\n>\n> quote two\n\n```\ncode one\ncode two\n```\n\n| a | b |\n|---|---|\n| 1 | beta cell |\n";
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let at = |s: &str| text.find(s).unwrap();
        // A paragraph, with the line breaks its copy carries.
        view.select_run_at(3);
        assert_eq!(view.selection_text().unwrap(), "first paragraph\n\n");
        // One list item, not the whole list.
        view.select_run_at(at("two"));
        assert_eq!(view.selection_text().unwrap(), "two\n");
        // One quote paragraph (the index keeps the block separator; the
        // WebView clipboard collapses it, whole-document copy parity is exact).
        view.select_run_at(at("quote two"));
        assert_eq!(view.selection_text().unwrap(), "quote two\n\n");
        // One pre line.
        view.select_run_at(at("code two"));
        assert_eq!(view.selection_text().unwrap(), "code two\n");
        // One table cell.
        view.select_run_at(at("beta cell"));
        assert_eq!(view.selection_text().unwrap(), "beta cell");
        // A click just past a line's last glyph still selects that line, and
        // one at the very end selects the last run.
        let end_of_para = at("first paragraph") + "first paragraph".len();
        view.select_run_at(end_of_para);
        assert_eq!(view.selection_text().unwrap(), "first paragraph\n\n");
        view.select_run_at(view.laid.as_ref().unwrap().text.len());
        assert_eq!(view.selection_text().unwrap(), "beta cell");
        // An empty trailing list item keeps a marker range past the
        // truncated index: no panic, no stale selection.
        let mut tail = NativeView::new("hello\n\n- \n", String::new(), (250, 247, 241, 255));
        tail.resize(1100, 750);
        tail.layout();
        let len = tail.laid.as_ref().unwrap().text.len();
        tail.select_run_at(len);
        assert!(tail.selection_range().map_or(true, |r| r.end <= len));
    }

    #[test]
    fn double_click_needs_the_same_spot_quickly() {
        let now = std::time::Instant::now();
        let near = Some((now, 100.0, 100.0));
        let limits = (std::time::Duration::from_millis(500), 4.0);
        assert!(is_double_click(near, now + std::time::Duration::from_millis(300), 102.0, 101.0, limits));
        assert!(is_double_click(near, now + std::time::Duration::from_millis(300), 104.0, 96.0, limits));
        assert!(!is_double_click(near, now + std::time::Duration::from_millis(600), 100.0, 100.0, limits));
        assert!(!is_double_click(near, now + std::time::Duration::from_millis(100), 120.0, 100.0, limits));
        assert!(!is_double_click(None, now, 100.0, 100.0, limits));
        // A clock that jumps backwards is a miss, not a panic.
        assert!(!is_double_click(near, now - std::time::Duration::from_millis(10), 100.0, 100.0, limits));
        // The platform limits come from the system settings (scaled by DPI).
        let (interval, slop) = double_click_limits();
        assert!(interval >= std::time::Duration::from_millis(200));
        assert!(slop >= 2.0);
    }

    #[test]
    fn drag_past_the_edge_scrolls() {
        let (h, edge) = (750.0, 24.0);
        // Away from the edges nothing scrolls, including exactly at them.
        assert_eq!(drag_scroll_delta(375.0, h, edge), 0.0);
        assert_eq!(drag_scroll_delta(edge, h, edge), 0.0);
        assert_eq!(drag_scroll_delta(h - edge, h, edge), 0.0);
        // Above the top band scrolls up, below the bottom band down, and
        // deeper past the edge scrolls faster.
        assert!(drag_scroll_delta(0.0, h, edge) > 0.0);
        assert!(drag_scroll_delta(h - 1.0, h, edge) < 0.0);
        assert!(drag_scroll_delta(h - 1.0, h, edge) < drag_scroll_delta(h - 30.0, h, edge));
    }

    /* ------------------------------- caret ------------------------------- */

    fn focus(view: &NativeView) -> usize {
        view.selection.expect("caret").focus
    }

    #[test]
    fn caret_steps_by_grapheme() {
        // a | é | space | e + combining acute | x | newline
        let mut view = NativeView::new("aé e\u{301}x\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        // No selection: nothing to move (arrows keep scrolling).
        view.caret_step(1, false);
        assert_eq!(view.selection, None);
        view.set_selection(0, 0);
        for want in [1, 3, 4, 7] {
            view.caret_step(1, false);
            assert_eq!(focus(&view), want);
        }
        view.caret_step(-1, false);
        assert_eq!(focus(&view), 4);
        // Clamps at both ends.
        view.set_selection(0, 0);
        view.caret_step(-1, false);
        assert_eq!(focus(&view), 0);
        let len = view.laid.as_ref().unwrap().text.len();
        view.set_selection(len, len);
        view.caret_step(1, false);
        assert_eq!(focus(&view), len);
    }

    #[test]
    fn caret_extends_and_collapses() {
        let mut view = NativeView::new("alpha beta\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        // Without Shift a step collapses the selection to that edge first.
        view.set_selection(0, 5);
        view.caret_step(1, false);
        let sel = view.selection.unwrap();
        assert_eq!((sel.anchor, sel.focus), (6, 6));
        view.set_selection(2, 8);
        view.caret_step(-1, false);
        let sel = view.selection.unwrap();
        assert_eq!((sel.anchor, sel.focus), (1, 1));
        // With Shift the anchor stays.
        view.set_selection(0, 10);
        view.caret_step(-1, true);
        let sel = view.selection.unwrap();
        assert_eq!((sel.anchor, sel.focus), (0, 9));
    }

    #[test]
    fn caret_home_and_end() {
        let md = "first line\n\nsecond line here\n\nthird\n";
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let at = text.find("line here").unwrap() + 2;
        view.set_selection(at, at);
        // The logical line, then the whole document with `document`.
        view.caret_home_end(false, false, false);
        assert_eq!(focus(&view), text[..at].rfind('\n').unwrap() + 1);
        view.caret_home_end(true, false, false);
        assert_eq!(focus(&view), at + text[at..].find('\n').unwrap());
        // Shift keeps the anchor.
        view.caret_home_end(false, true, true);
        let sel = view.selection.unwrap();
        assert_eq!((sel.anchor, sel.focus), (at + text[at..].find('\n').unwrap(), 0));
        view.caret_home_end(true, false, true);
        assert_eq!(focus(&view), text.len());
    }

    #[test]
    fn caret_moves_by_visual_line() {
        // A wrapped paragraph: one text run, many lines.
        let md = "word ".repeat(300) + "\n\nsecond paragraph\n\n" + &"مرحبا بالعالم ".repeat(80);
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        // From the first line down: the next line, at roughly the same x.
        view.set_selection(10, 10);
        let (i0, x0, _) = view.caret_lines(10).unwrap();
        view.caret_line(1, false);
        let at = view.selection.unwrap().focus;
        assert!(at > 10);
        let (i1, x1, _) = view.caret_lines(at).unwrap();
        assert_eq!(i1, i0 + 1, "not the next line");
        assert!((x1 - x0).abs() < 20.0, "x drifted: {x0} -> {x1}");
        // ...and up returns to the first line.
        view.caret_line(-1, false);
        let back = view.selection.unwrap().focus;
        let (i2, _, _) = view.caret_lines(back).unwrap();
        assert_eq!(i2, i0);
        // Shift keeps the anchor.
        view.set_selection(10, 10);
        view.caret_line(1, true);
        let sel = view.selection.unwrap();
        assert_eq!(sel.anchor, 10);
        assert!(sel.focus > 10);
        // Clamps at both ends.
        let len = view.laid.as_ref().unwrap().text.len();
        view.set_selection(len, len);
        view.caret_line(1, false);
        assert_eq!(view.selection.unwrap().focus, len);
        view.set_selection(0, 0);
        view.caret_line(-1, false);
        assert_eq!(view.selection.unwrap().focus, 0);
    }

    #[test]
    fn caret_crosses_blocks_and_rtl_lines() {
        let md = format!("first paragraph\n\nsecond paragraph\n\n{}", "مرحبا بالعالم ".repeat(80));
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let at = text.find("first").unwrap();
        view.set_selection(at, at);
        view.caret_line(1, false);
        let down = view.selection.unwrap().focus;
        assert!(
            down >= text.find("second").unwrap(),
            "did not cross into the second paragraph: {down}"
        );
        // Inside the RTL paragraph, a line down is still one line down.
        let arabic = text.find("مرحبا").unwrap();
        view.set_selection(arabic, arabic);
        let (i0, _, _) = view.caret_lines(arabic).unwrap();
        view.caret_line(1, false);
        let (i1, _, _) = view.caret_lines(view.selection.unwrap().focus).unwrap();
        assert_eq!(i1, i0 + 1, "RTL line move");
    }

    #[test]
    fn annotation_colours_match_the_webview_palette() {
        // The slots and hexes are the WebView's defaults (frontend
        // ANN_DEFAULT_LIGHT/DARK), painted at its highlight alpha
        // (.52 light, .62 dark).
        assert_eq!(annotation_color("yellow", false), [0xe6, 0xb9, 0x3c, 133]);
        assert_eq!(annotation_color("purple", true), [0xb3, 0x9a, 0xe4, 158]);
        for dark in [false, true] {
            let mut seen = Vec::new();
            for name in ["yellow", "green", "blue", "pink", "purple"] {
                let c = annotation_color(name, dark);
                assert!(!seen.contains(&c), "{name} duplicates another slot");
                assert!(c[3] > 0, "{name} is invisible");
                seen.push(c);
            }
        }
    }

    #[test]
    fn tabs_keep_independent_document_state() {
        let mut tabs =
            Tabs::new(NativeView::new("alpha beta\n", "one.md".into(), (250, 247, 241, 255)));
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.title(0), "one.md");
        tabs.layout();
        // A selection in the first tab...
        tabs.set_selection(0, 5);
        assert_eq!(tabs.selection_text().unwrap(), "alpha");
        // ...is not visible through a new tab, which has its own document.
        tabs.open("gamma delta\n", "two.md".into());
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs.active(), 1);
        assert_eq!(tabs.selection, None);
        assert_eq!(tabs.title(1), "two.md");
        tabs.layout();
        assert!(tabs.laid.as_ref().unwrap().text.contains("gamma"));
        // Switching back restores the first tab's state.
        tabs.activate(0);
        assert_eq!(tabs.selection_text().unwrap(), "alpha");
        // Closing the active tab focuses a neighbour; the last one resets to
        // a fresh empty tab instead of leaving the window (the page's rule).
        assert!(tabs.close(0));
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.active(), 0);
        assert!(tabs.close(0), "the last tab resets, it does not leave");
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.title(0), "mdview");
        assert!(tabs.document.blocks.is_empty());
        // An unnamed document titles itself mdview.
        tabs.open("x\n", String::new());
        assert_eq!(tabs.title(1), "mdview");
    }

    #[test]
    fn the_tab_strip_insets_the_document() {
        let mut view = NativeView::new("hello\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let y0 = view.laid.as_ref().unwrap().blocks[0].y0;
        view.set_top_inset(40.0);
        assert!(view.laid.is_none(), "an inset change must invalidate the layout");
        view.layout();
        let y1 = view.laid.as_ref().unwrap().blocks[0].y0;
        assert!((y1 - y0 - 40.0).abs() < 0.5, "{y0} -> {y1}");
        // An unchanged inset keeps the layout.
        view.set_top_inset(40.0);
        assert!(view.laid.is_some());
    }

    #[test]
    fn the_tab_strip_paints_cards_and_hit_rects() {
        let background = (250, 247, 241, 255);
        let theme = Theme::light();
        let mut tabs = Tabs::new(NativeView::new("one\n", "one.md".into(), background));
        tabs.open("two\n", "two.md".into());
        tabs.layout();
        let mut pixmap = Pixmap::new(600, 200).unwrap();
        let mut engine = Engine::new();
        let mut cache = GlyphCache::new();
        let mut hits = Vec::new();
        let h = paint_tabs(&mut pixmap, &tabs, &mut engine, &mut cache, &mut hits);
        assert!(h >= TAB_STRIP - 0.1);
        let actions: Vec<TabAction> = hits.iter().map(|(_, a)| *a).collect();
        for want in [
            TabAction::Activate(0),
            TabAction::Activate(1),
            TabAction::Close(0),
            TabAction::Close(1),
            TabAction::New,
            TabAction::ExportPdf,
        ] {
            assert!(actions.contains(&want), "missing {want:?} in {actions:?}");
        }
        // The PDF button sits at the right edge, inside the strip.
        let pdf = hits.iter().find(|(_, a)| *a == TabAction::ExportPdf).unwrap().0;
        assert!(pdf.right() <= 600.0 && pdf.right() > 600.0 - TAB_STRIP, "{pdf:?}");
        // A close box is hit before its card, so clicks on it close.
        let close0 = hits.iter().position(|(_, a)| *a == TabAction::Close(0)).unwrap();
        let card0 = hits.iter().position(|(_, a)| *a == TabAction::Activate(0)).unwrap();
        assert!(close0 < card0);
        // The active card ("two", opened last) is raised, the other is not.
        let card = |i: usize| hits.iter().find(|(_, a)| *a == TabAction::Activate(i)).unwrap().0;
        let at = |r: &tiny_skia::Rect| {
            let px = pixmap.pixel(r.x() as u32 + 2, (r.y() + r.height() / 2.0) as u32).unwrap();
            [px.red(), px.green(), px.blue()]
        };
        assert_eq!(at(&card(1)), theme.card, "the active card is not raised");
        assert_eq!(at(&card(0)), theme.bg, "an inactive card is raised");
    }

    #[test]
    fn anchor_selection_matches_the_store_shape() {
        let md = "😀 alpha beta gamma\n";
        let mut view = NativeView::new(md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let start = text.find("beta").unwrap();
        view.set_selection(start, start + 4);
        let a = view.anchor_selection().unwrap();
        assert_eq!(a.exact, "beta");
        assert_eq!(a.prefix, text[..start]);
        assert!(a.suffix.starts_with(" gamma"), "{:?}", a.suffix);
        // Offsets are UTF-16 units, the store's positions: the emoji before
        // is one char but two units (four bytes).
        assert_eq!(a.start, text[..start].encode_utf16().count());
        assert_eq!(a.start, start - 2, "the emoji is 2 UTF-16 units, 4 bytes");
        assert_eq!(a.end - a.start, 4);
        // An empty selection has no anchor.
        view.set_selection(start, start);
        assert_eq!(view.anchor_selection(), None);
    }

    #[test]
    fn annotation_ids_come_from_the_selection() {
        let md = "alpha beta gamma\n";
        let mut view = NativeView::new(md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.set_annotations(&[
            LoadedAnnotation {
                id: Some(7),
                anchor: anchor("beta", "", "", 6, 10),
                color: [1, 2, 3, 4],
                color_name: "yellow".into(),
                note: String::new(),
            },
            LoadedAnnotation {
                id: Some(8),
                anchor: anchor("gamma", "", "", 11, 16),
                color: [1, 2, 3, 4],
                color_name: "yellow".into(),
                note: String::new(),
            },
        ]);
        view.set_selection(7, 8);
        assert_eq!(view.annotation_ids_in_selection(), vec![7]);
        // A selection spanning two annotations takes both.
        view.set_selection(9, 12);
        assert_eq!(view.annotation_ids_in_selection(), vec![7, 8]);
        // One outside them takes none.
        view.set_selection(0, 1);
        assert!(view.annotation_ids_in_selection().is_empty());
    }

    #[test]
    fn the_caret_sits_at_the_logical_end() {
        let mut engine = Engine::new();
        // Independent oracle at cluster granularity: the trailing edge of
        // the cluster holding the last logical char, in its run's direction,
        // plus the painted span of that run.
        fn expected(layout: &Layout<Brush>) -> (f32, (f32, f32)) {
            let line = layout.lines().next().unwrap();
            let mut pen = line.metrics().offset + line.metrics().inline_min_coord;
            let mut best = (0usize, f32::MAX, f32::MIN, false);
            for run in line.runs() {
                let mut lo = f32::MAX;
                let mut hi = f32::MIN;
                for cluster in run.visual_clusters() {
                    let (x0, x1) = (pen, pen + cluster.advance());
                    pen += cluster.advance();
                    lo = lo.min(x0);
                    hi = hi.max(x1);
                }
                let r = run.text_range();
                if r.end >= best.0 {
                    best = (r.end, lo, hi, run.is_rtl());
                }
            }
            let (_, lo, hi, rtl) = best;
            (if rtl { lo } else { hi }, (lo, hi))
        }
        for text in [
            "abc", "مرحبا", "مرحبا abc", "abc مرحبا", "123 مرحبا", "مرحبا 123", "אבג abc",
            "aمرb", "اabcا",
        ] {
            let layout = engine.text_layout(text, 1.0e6, 14.0, SANS, color([0, 0, 0]), &[], 1.4);
            let line = layout.lines().next().unwrap();
            let (caret, span) = line_caret(&line);
            let (want, want_span) = expected(&layout);
            assert!((caret - want).abs() < 0.1, "{text:?}: caret {caret} != {want}");
            assert!(
                (span.0 - want_span.0).abs() < 0.1 && (span.1 - want_span.1).abs() < 0.1,
                "{text:?}: span {span:?} != {want_span:?}"
            );
        }
    }

    #[test]
    fn index_only_boxes_cull_and_binary_search_their_matches() {
        let theme = Theme::light();
        let mut laid = LaidOut::default();
        // 500 boxes far below the viewport...
        for i in 0..500 {
            laid.items.push(Placed::IndexOnly(PlacedIndex {
                range: i * 10..i * 10 + 5,
                x: 10.0,
                y: 5000.0 + i as f32,
                w: 20.0,
                h: 10.0,
            }));
        }
        // ...and one visible box.
        laid.items.push(Placed::IndexOnly(PlacedIndex {
            range: 9000..9005,
            x: 10.0,
            y: 10.0,
            w: 20.0,
            h: 10.0,
        }));
        // Many matches, the visible box's last: found by binary search.
        let matches: Vec<_> = (0..1000)
            .map(|i| i * 10..i * 10 + 5)
            .chain(std::iter::once(9000..9005))
            .collect();
        let mut pixmap = Pixmap::new(100, 100).unwrap();
        let stats = paint_highlights(
            &mut pixmap,
            &laid,
            &theme,
            0.0,
            &mut GlyphCache::new(),
            None,
            &matches,
            None,
            &[],
        );
        assert_eq!(stats.items_visited, 1, "off-screen index boxes were visited");
        let px = pixmap.pixel(15, 12).unwrap();
        assert_ne!([px.red(), px.green(), px.blue()], theme.bg, "visible box not highlighted");
    }

    #[test]
    fn index_only_search_cost_does_not_grow_with_the_match_count() {
        // The same paint work with the matching ranges at the start vs the
        // end of a 10k list: a binary search costs the same either way, a
        // linear scan does not. Comparing the two paints self-calibrates
        // against machine speed.
        let theme = Theme::light();
        let matches: Vec<_> = (0..10_000).map(|k| k * 100..k * 100 + 5).collect();
        let paint_at = |first: usize| {
            let mut laid = LaidOut::default();
            for i in 0..1000 {
                laid.items.push(Placed::IndexOnly(PlacedIndex {
                    range: first + i * 10..first + i * 10 + 5,
                    x: 10.0,
                    y: (i % 100) as f32 * 10.0,
                    w: 20.0,
                    h: 8.0,
                }));
            }
            let mut pixmap = Pixmap::new(100, 1000).unwrap();
            let t = std::time::Instant::now();
            paint_highlights(
                &mut pixmap,
                &laid,
                &theme,
                0.0,
                &mut GlyphCache::new(),
                None,
                &matches,
                None,
                &[],
            );
            t.elapsed()
        };
        let (early, late) = (paint_at(0), paint_at(900_000));
        assert!(
            late < early * 5 + std::time::Duration::from_millis(2),
            "match position changed the cost {early:?} -> {late:?}: not a binary search"
        );
    }

    #[test]
    fn rtl_queries_are_painted_in_the_find_bar() {
        let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        view.open_find();
        // The horizontal ink extent inside the query area (x 748..1028).
        let bbox = |p: &Pixmap| {
            let (mut lo, mut hi) = (usize::MAX, 0);
            for y in 12..46 {
                for x in 748..1028 {
                    let i = (y * 1100 + x) * 4;
                    if p.data()[i] < 80 {
                        lo = lo.min(x);
                        hi = hi.max(x);
                    }
                }
            }
            (lo, hi)
        };
        for ch in "abcde".chars() {
            view.find_type(ch);
        }
        let mut latin = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut latin);
        let (lo, hi) = bbox(&latin);
        assert!(lo <= 752 && hi < 900, "LTR query not left-aligned: {lo}..{hi}");
        for _ in 0..5 {
            view.find_backspace();
        }
        for ch in "مرحبا".chars() {
            view.find_type(ch);
        }
        let mut arabic = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut arabic);
        let (arabic_lo, hi) = bbox(&arabic);
        assert!(hi >= 1000, "RTL query not right-aligned: {arabic_lo}..{hi}");
        assert!(arabic_lo > 950, "RTL query too wide or misplaced: {arabic_lo}..{hi}");
        // Base-RTL query ending in Latin: the leftmost visual run is LTR and
        // must not flip the anchoring.
        for _ in 0..5 {
            view.find_backspace();
        }
        for ch in "مرحبا abc".chars() {
            view.find_type(ch);
        }
        let mut mixed = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut mixed);
        let (lo, hi) = bbox(&mixed);
        assert!(hi >= 1000, "mixed RTL query not right-anchored: {lo}..{hi}");
        // Wider than the Arabic-only query, extending further left.
        assert!(lo + 10 < arabic_lo, "mixed RTL query too narrow: {lo} vs {arabic_lo}");
        // Overflowing mixed queries keep the last logical run visible at the
        // anchored edge, not just the caret: count inked columns (a caret is
        // one column, a word is many).
        let ink_columns = |p: &Pixmap, x0: usize, x1: usize| {
            let mut cols = 0;
            for x in x0..x1 {
                let mut dark = false;
                for y in 12..46 {
                    let i = (y * 1100 + x) * 4;
                    if p.data()[i] < 80 {
                        dark = true;
                        break;
                    }
                }
                if dark {
                    cols += 1;
                }
            }
            cols
        };
        let long_rtl: String = "مرحبا ".repeat(10) + "abc";
        for _ in 0.."مرحبا abc".chars().count() {
            view.find_backspace();
        }
        for ch in long_rtl.chars() {
            view.find_type(ch);
        }
        let mut overflow = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut overflow);
        // Base RTL ending in Latin: the Latin run sits at the left edge.
        let near = ink_columns(&overflow, 748, 778);
        assert!(near >= 10, "last run hidden at the left edge ({near} columns)");
        let long_ltr: String = "abc ".repeat(10) + "مرحبا";
        for _ in 0..long_rtl.chars().count() {
            view.find_backspace();
        }
        for ch in long_ltr.chars() {
            view.find_type(ch);
        }
        let mut overflow = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut overflow);
        // Base LTR ending in Arabic: the Arabic run sits at the right edge
        // (the query area ends at ~1006 with a counter shown).
        let near = ink_columns(&overflow, 978, 1006);
        assert!(near >= 10, "last run hidden at the right edge ({near} columns)");
        // A last logical run WIDER than the query area, opposing the base
        // direction: it must still show, at the edge it extends away from.
        let mut typed = long_ltr;
        let retype = |view: &mut NativeView, typed: &mut String, next: String| {
            for _ in 0..typed.chars().count() {
                view.find_backspace();
            }
            for ch in next.chars() {
                view.find_type(ch);
            }
            *typed = next;
        };
        retype(&mut view, &mut typed, "مرحبا".to_string() + &" ".repeat(20) + &"a".repeat(60));
        let mut overflow = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut overflow);
        let near = ink_columns(&overflow, 975, 1000);
        assert!(near >= 10, "wide LTR run hidden at the right edge ({near} columns)");
        retype(&mut view, &mut typed, "abc".to_string() + &" ".repeat(20) + &"م".repeat(60));
        let mut overflow = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut overflow);
        let near = ink_columns(&overflow, 750, 780);
        assert!(near >= 10, "wide RTL run hidden at the left edge ({near} columns)");
    }

    #[test]
    fn find_highlights_matches_in_image_alt_text() {
        let dir = std::env::temp_dir().join(format!("mdview-native-find-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut png = Pixmap::new(40, 20).unwrap();
        png.fill(tiny_skia::Color::from_rgba8(200, 30, 30, 255));
        png.save_png(dir.join("pic.png")).unwrap();
        crate::grant_open_root(dir.to_str().unwrap());
        let md = format!(
            "{}![uniquealt](pic.png)\n",
            "filler words that wrap across the window width. ".repeat(120) + "\n\n"
        );
        let mut view = NativeView::new(&md, String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.base = Some(dir.to_str().unwrap().to_string());
        view.layout();
        let text = view.laid.as_ref().unwrap().text.clone();
        let at = text.find("uniquealt").unwrap();
        let range = at..at + "uniquealt".len();
        // The image's index-only box, before find moves the viewport.
        let (bx, by, bw, bh) = view
            .laid
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find_map(|item| match item {
                Placed::IndexOnly(i) if i.range.contains(&range.start) => Some((i.x, i.y, i.w, i.h)),
                _ => None,
            })
            .unwrap();
        view.open_find();
        for ch in "uniquealt".chars() {
            view.find_type(ch);
        }
        let scroll = view.scroll;
        let mut found = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut found);
        // The reference: the same viewport with find closed, so the only
        // possible difference is the highlight itself.
        view.close_find();
        view.scroll = scroll;
        let mut plain = Pixmap::new(1100, 750).unwrap();
        view.paint(&mut plain);
        // A match in alt text is a match over an index-only box: it paints as
        // the whole box...
        let (x0, x1) = (bx.max(0.0) as usize, ((bx + bw).min(1100.0)).max(0.0) as usize);
        let (y0, y1) = (
            (by - scroll).max(0.0) as usize,
            ((by - scroll + bh).min(750.0)).max(0.0) as usize,
        );
        assert!(x1 > x0 && y1 > y0, "image box is empty: {bx},{by} {bw}x{bh}");
        let mut changed = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = (y * 1100 + x) * 4;
                if plain.data()[i..i + 4] != found.data()[i..i + 4] {
                    changed += 1;
                }
            }
        }
        assert!(changed > 100, "image alt match not highlighted ({changed} px)");
        // ...and reveals to the image, not to some later text run.
        let (top, bottom) = (scroll, scroll + view.height as f32);
        assert!(by >= top && by <= bottom, "image at {by} outside [{top}, {bottom}]");
    }

    #[test]
    fn find_keys_drive_the_bar() {
        use tao::keyboard::Key;
        let mut view = NativeView::new("one two one two\n", String::new(), (250, 247, 241, 255));
        view.resize(1100, 750);
        view.layout();
        view.open_find();
        assert!(view.find_key(&Key::Character("one"), false));
        assert_eq!(view.find.as_ref().unwrap().matches.len(), 2);
        assert!(view.find_key(&Key::Enter, false));
        assert_eq!(view.find.as_ref().unwrap().current, 1);
        assert!(view.find_key(&Key::Enter, true));
        assert_eq!(view.find.as_ref().unwrap().current, 0);
        assert!(view.find_key(&Key::Backspace, false));
        assert_eq!(view.find.as_ref().unwrap().query, "on");
        // Keys that are not the bar's are left for the document.
        assert!(!view.find_key(&Key::Tab, false));
        // Escape closes the bar, and only then does the document see it.
        assert!(view.find_key(&Key::Escape, false));
        assert!(!view.find_is_open());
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

    /* ----------------------- page box and margins ----------------------- */

    #[test]
    fn page_padding_is_separate_from_horizontal_centring() {
        // `.page{max-width:860px;margin:0 auto;padding:40px 36px 96px}`: the
        // centring offset is not vertical padding. At 1100px the column starts
        // at 120+36=156px horizontally, but the content starts at 40px, and
        // the page is 40+content+96 tall.
        for (width, height, scale) in [
            (1100u32, 750u32, 1.0f32),
            (860, 750, 1.0),
            (700, 750, 1.0),
            (480, 750, 1.0),
            // Every part of the page box scales with the DPI factor.
            (2200, 1500, 2.0),
        ] {
            let mut view = NativeView::new(FIXTURE, String::new(), (250, 247, 241, 255));
            view.resize(width, height);
            view.set_scale(scale);
            view.layout();
            let laid = view.laid.as_ref().unwrap();
            let s = view.scale;
            assert!(
                (laid.blocks[0].y0 - PAGE_PAD_TOP * s).abs() <= 1.0,
                "width {width}: first block at {} not {}",
                laid.blocks[0].y0,
                PAGE_PAD_TOP * s
            );
            let bottom = laid
                .items
                .iter()
                .map(|i| item_extent(i).1)
                .fold(f32::MIN, f32::max);
            // The page's bottom padding is added after the layout, never
            // inside it. Trailing margins inside the last block (a display
            // equation's centred margins) are content: they may stay empty
            // below the last painted item, but they are part of the height.
            assert!(
                (view.content_height - (laid.height + PAGE_PAD_BOTTOM * s)).abs() <= 1.0,
                "width {width}: content height {} != layout {} + {}",
                view.content_height,
                laid.height,
                PAGE_PAD_BOTTOM * s
            );
            assert!(
                bottom <= laid.height + 0.5,
                "width {width}: item bottom {bottom} paints past the layout {}",
                laid.height
            );
            // A display equation's 1em margin lives inside its block (see the
            // math arm), and item_extent already adds the image's descent, so
            // the last item's extent reaches the layout height: any non-zero
            // trailing gap means the margin was dropped from the extent or
            // doubled into the flow.
            assert!(
                laid.height - bottom <= 0.5,
                "width {width}: {} px of empty space below the last item",
                laid.height - bottom
            );
            let page = (PAGE_MAX_WIDTH * s).min(width as f32);
            let center = ((width as f32 - page) / 2.0).max(0.0);
            let first_text_x = laid
                .items
                .iter()
                .find_map(|i| match i {
                    Placed::Text(t) => Some(t.x),
                    _ => None,
                })
                .unwrap();
            assert!(
                (first_text_x - (center + PAGE_PAD_X * s)).abs() <= 1.0,
                "width {width}: text x {first_text_x} != {}",
                center + PAGE_PAD_X * s
            );
            if width == 1100 {
                // The concrete numbers from the stylesheet at the default
                // window: 120 centring + 36 padding.
                assert!((first_text_x - 156.0).abs() <= 1.0, "text x {first_text_x}");
            }
        }
    }

    #[test]
    fn block_margins_come_from_the_stylesheet() {
        let theme = Theme::light();
        let layout =
            |md: &str| Engine::new().layout(&Document::parse(md), 600.0, 1.0, None, &theme);
        let gap = |laid: &LaidOut, i: usize| laid.blocks[i].y0 - laid.blocks[i - 1].y1;

        // hr{ margin:2.6em auto } on both sides, not a hand-tuned 12+14.
        let laid = layout("a\n\n---\n\nb\n");
        assert!((gap(&laid, 1) - 2.6 * BODY).abs() < 1.0, "hr top {}", gap(&laid, 1));
        assert!((gap(&laid, 2) - 2.6 * BODY).abs() < 1.0, "hr bottom {}", gap(&laid, 2));

        // `.markdown-body>*:first-child{ margin-top:0 }` applies to an hr too.
        let laid = layout("---\n\nb\n");
        assert!(laid.blocks[0].y0 <= 0.5, "first hr starts at {}", laid.blocks[0].y0);

        // Adjacent margins collapse: max(1.05em, 1.6*33px), not their sum.
        let laid = layout("a\n\n# H\n");
        assert!(
            (gap(&laid, 1) - 1.6 * 33.0).abs() < 1.0,
            "heading gap {} (margins added instead of collapsed)",
            gap(&laid, 1)
        );

        // `.markdown-body>*:last-child{ margin-bottom:0 }`: the document ends
        // at the last painted box, with no trailing margin.
        let laid = layout("a\n\nb\n");
        assert!(
            (laid.height - laid.blocks[1].y1).abs() < 0.6,
            "trailing margin kept: height {} vs last block {}",
            laid.height,
            laid.blocks[1].y1
        );

        // .tw{ margin:0 auto 1.4em }
        let laid = layout("a\n\n| x |\n|---|\n| y |\n\nb\n");
        assert!((gap(&laid, 2) - 1.4 * BODY).abs() < 1.0, "table gap {}", gap(&laid, 2));

        // blockquote{ margin:0 0 1.4em; padding-left:1.1em } at its own
        // 1.05em font size, not the body's.
        let laid = layout("a\n\n> q\n\nb\n");
        assert!(
            (gap(&laid, 2) - 1.4 * BODY * 1.05).abs() < 1.0,
            "quote gap {}",
            gap(&laid, 2)
        );
        let quote_x = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if laid.text.get(t.range.clone()) == Some("q") => Some(t.x),
                _ => None,
            })
            .unwrap();
        assert!(
            (quote_x - (2.0 + 1.1 * BODY * 1.05)).abs() < 0.5,
            "quote padding at {quote_x}"
        );
    }

    /* ------------------------------ lists ------------------------------ */

    #[test]
    fn empty_list_items_still_occupy_a_marker_line() {
        // An item that painted nothing still reserves one marker line. The
        // decision is the painted-item count, not the cursor y: a child can
        // move the cursor without painting anything, and float equality is a
        // brittle proxy for "the item is empty".
        let two_items = |first: Vec<Block>| Document {
            blocks: vec![Block::List {
                start: None,
                items: vec![
                    Block::ListItem(first),
                    Block::ListItem(vec![Block::Inline(vec![Inline::Text("two".into())])]),
                ],
            }],
            spans: Vec::new(),
            text: String::new(),
        };
        let cases = [
            ("empty item", vec![]),
            ("empty paragraph", vec![Block::Paragraph(vec![Inline::Text(" ".into())])]),
            ("zero-height block", vec![Block::HtmlBlock(String::new())]),
        ];
        for (label, first) in cases {
            let laid = Engine::new().layout(&two_items(first), 600.0, 1.0, None, &Theme::light());
            let tops: Vec<f32> = laid
                .items
                .iter()
                .filter_map(|i| match i {
                    Placed::Text(t) if t.range.is_empty() && t.layout.text_len() > 0 => Some(t.y),
                    _ => None,
                })
                .collect();
            assert_eq!(tops.len(), 2, "{label}: markers {tops:?}");
            let gap = tops[1] - tops[0];
            assert!(
                gap >= BODY * LINE - 0.01,
                "{label}: items {gap}px apart, less than one {}-px line",
                BODY * LINE
            );
        }
    }

    #[test]
    fn list_markers_are_measured_and_never_wrap() {
        // One list numbered 1..=9999: every marker must fit on one line, and
        // the item text must start at the marker's right edge - no guessed
        // 9px-per-character gap, no marker wrapped inside its own column.
        let mut md = String::new();
        for n in 1..=9999 {
            md.push_str(&format!("{n}. item\n"));
        }
        let document = Document::parse(&md);
        let laid = Engine::new().layout(&document, 788.0, 1.0, None, &Theme::light());
        let texts: Vec<&PlacedText> = laid
            .items
            .iter()
            .filter_map(|i| match i {
                Placed::Text(t) => Some(t),
                _ => None,
            })
            .collect();
        let mut checked = 0;
        for pair in texts.windows(2) {
            let (marker, body) = (&pair[0], &pair[1]);
            if !marker.range.is_empty() {
                continue;
            }
            assert_eq!(
                marker.layout.lines().count(),
                1,
                "marker at x={} wrapped",
                marker.x
            );
            let right = marker.x + marker.layout.width();
            assert!(
                body.x >= right - 0.01,
                "item text at {} overlaps the marker ending at {right}",
                body.x
            );
            assert!(
                body.x - right <= 1.0,
                "{}px guessed gap between marker and item text",
                body.x - right
            );
            checked += 1;
        }
        assert_eq!(checked, 9999, "not every ordered item was checked");
    }

    #[test]
    fn clicking_a_marker_places_the_caret_at_the_item_start() {
        // A marker is paint-only: its range is empty but its layout is not.
        // A cluster offset from that layout would land inside the item's text
        // (or past the end of the index for an empty item at the end).
        let mut view = NativeView::new("- one\n- \n- three\n", String::new(), (250, 247, 241, 255));
        view.resize(800, 600);
        view.layout();
        let markers = marker_clicks(&view);
        assert_eq!(markers.len(), 3, "{markers:?}");
        let first_indexed = view
            .laid
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if !t.range.is_empty() => Some(t.range.start),
                _ => None,
            })
            .unwrap();
        assert_eq!(markers[0].2, first_indexed, "the first marker precedes the item text");
        let len = view.laid.as_ref().unwrap().text.len();
        for (x, y, boundary) in markers {
            let hit = view.position_at(x, y).expect("a click on the marker hits");
            assert_eq!(hit, boundary, "marker click landed inside the item text");
            assert!(hit < len);
        }

        // An empty item at the very end: the marker sits on the separator
        // the index trims. Its range is clamped to the index, and a caret
        // must never land past the text.
        let mut view = NativeView::new("- one\n- \n", String::new(), (250, 247, 241, 255));
        view.resize(800, 600);
        view.layout();
        let markers = marker_clicks(&view);
        let (x, y, boundary) = *markers.last().unwrap();
        let len = view.laid.as_ref().unwrap().text.len();
        assert_eq!(boundary, len, "the final marker is clamped to the trimmed index");
        assert_eq!(view.position_at(x, y), Some(len), "caret past the index end");
    }

    /// (centre x, centre y, index boundary) of every paint-only marker.
    fn marker_clicks(view: &NativeView) -> Vec<(f32, f32, usize)> {
        view.laid
            .as_ref()
            .unwrap()
            .items
            .iter()
            .filter_map(|i| match i {
                Placed::Text(t) if t.range.is_empty() && t.layout.text_len() > 0 => Some((
                    t.x + (t.extent.0 + t.extent.1) / 2.0,
                    t.y + t.layout.height() / 2.0,
                    t.range.start,
                )),
                _ => None,
            })
            .collect()
    }

    /* ------------------------------ tables ----------------------------- */

    #[test]
    fn table_cells_wrap_at_the_36ch_cap() {
        // `td,th{ max-width:36ch }`: a long cell wraps instead of forcing the
        // whole table to one unwrapped line per cell.
        let long = "word ".repeat(40); // 200 characters
        let document = Document::parse(&format!("| h |\n|---|\n| {long} |\n"));
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 788.0, 1.0, None, &theme);
        let ch = Engine::new()
            .text_layout("0", 1.0e6, 16.5 * 0.86, SANS, color(theme.fg), &[], 1.0)
            .width();
        // `*{box-sizing:border-box}`: 36ch covers the 16px side padding.
        let cap = 36.0 * ch - 16.0 * 2.0;
        let body = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if t.layout.text_len() > 100 => Some(t),
                _ => None,
            })
            .expect("the long cell is laid out");
        assert!(
            body.layout.lines().count() > 1,
            "the 200-char cell stayed on one line"
        );
        assert!(
            body.layout.width() <= cap + 0.5,
            "cell laid out at {} > 36ch border-box cap {cap}",
            body.layout.width()
        );
    }

    #[test]
    fn uppercase_exact_keeps_offsets() {
        // Every code point, not a hand-picked sample: cluster ranges are added
        // to index offsets, so each char must keep its exact byte length.
        let all: String = (0..=0x10FFFFu32).filter_map(char::from_u32).collect();
        let up = uppercase_exact(&all);
        assert_eq!(up.len(), all.len());
        assert_eq!(up.chars().count(), all.chars().count());
        for (a, b) in all.chars().zip(up.chars()) {
            assert_eq!(a.len_utf8(), b.len_utf8(), "{a:?} -> {b:?}");
        }
        assert_eq!(uppercase_exact("Benchmark"), "BENCHMARK");
        // ß uppercases to SS (2 chars) and 'ı' to a shorter 'I': kept as-is.
        assert_eq!(uppercase_exact("Straße"), "STRAßE");
        assert_eq!(uppercase_exact("ıx"), "ıX");
    }

    #[test]
    fn table_headers_are_styled_but_index_the_original_text() {
        let document = Document::parse("| mmm | b |\n|---|---|\n| 1 | 2 |\n");
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 788.0, 1.0, None, &theme);
        // Copy keeps the source casing (the CSS transform is visual only).
        assert!(laid.text.contains("mmm"), "{:?}", laid.text);
        assert!(!laid.text.contains("MMM"), "{:?}", laid.text);
        // The header cell paints the styled display text...
        let at = laid.text.find("mmm").unwrap();
        let header = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if t.range.start == at => Some(t),
                _ => None,
            })
            .expect("header cell is laid out");
        let flat = FlatInline {
            text: "mmm".into(),
            styles: Vec::new(),
            math: Vec::new(),
            pending_space: false,
            verbatim: Vec::new(),
            box_first: false,
            box_last: false,
        };
        let (display, styles) = cell_display(&flat, true);
        assert_eq!(display, "MMM");
        let expected = Engine::new().text_layout(
            &display,
            1.0e6,
            16.5 * 0.86 * 0.8,
            SANS,
            color(theme.quote),
            &styles,
            1.68,
        );
        assert!(
            (header.layout.width() - expected.width()).abs() < 0.1,
            "header {} is not the styled display {}",
            header.layout.width(),
            expected.width()
        );
        // ...which is measurably wider than the unstyled original: the
        // weight and letter-spacing are applied too.
        let plain = Engine::new().text_layout(
            "mmm",
            1.0e6,
            16.5 * 0.86 * 0.8,
            SANS,
            color(theme.fg),
            &[],
            1.68,
        );
        assert!(header.layout.width() > plain.width() + 1.0);
        // Independent oracle: the same text built directly with parley's
        // properties, not through the app's style mapping. Dropping either
        // the 600 weight or the letter-spacing changes this width.
        let mut font_cx = FontContext::new();
        let mut layout_cx: LayoutContext<Brush> = LayoutContext::new();
        let size = 16.5 * 0.86 * 0.8;
        let mut builder = layout_cx.ranged_builder(&mut font_cx, "MMM", 1.0, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(SANS.into())));
        builder.push_default(StyleProperty::FontSize(size));
        builder.push_default(StyleProperty::LineHeight(
            parley::LineHeight::FontSizeRelative(1.68),
        ));
        builder.push(StyleProperty::FontWeight(FontWeight::new(600.0)), 0..3);
        builder.push(StyleProperty::LetterSpacing(0.07 * size), 0..3);
        let mut direct = builder.build("MMM");
        direct.break_all_lines(Some(1.0e6));
        assert!(
            (header.layout.width() - direct.width()).abs() < 0.1,
            "header {} != direct parley {}",
            header.layout.width(),
            direct.width()
        );
    }

    #[test]
    fn table_columns_honour_their_alignment() {
        // `:--`, `:-:` and `--:` reach the cells as text-align. Identical
        // columns make the available widths equal, so the offsets are
        // comparable: left 0, centre half, right full. CSS text-align is
        // physical and the cell is LTR-based, so the same holds for RTL text.
        // A long last row widens every column, leaving free space in both the
        // header and the first body row.
        let theme = Theme::light();
        for word in ["mmm", "عربي"] {
            let long = word.repeat(8);
            let md = format!(
                "| {word} | {word} | {word} |\n|:--|:-:|--:|\n| {word} | {word} | {word} |\n| {long} | {long} | {long} |\n"
            );
            let document = Document::parse(&md);
            let laid = Engine::new().layout(&document, 788.0, 1.0, None, &theme);
            let texts: Vec<&PlacedText> = laid
                .items
                .iter()
                .filter_map(|i| match i {
                    Placed::Text(t) => Some(t),
                    _ => None,
                })
                .collect();
            for (row, cells) in texts.chunks(3).take(2).enumerate() {
                let offsets: Vec<f32> = cells
                    .iter()
                    .map(|t| t.layout.lines().next().unwrap().metrics().offset)
                    .collect();
                assert_eq!(offsets.len(), 3);
                assert!(
                    offsets[0].abs() < 0.1,
                    "{word} row {row}: left column offset {}",
                    offsets[0]
                );
                assert!(
                    offsets[2] > 1.0,
                    "{word} row {row}: right column not right-aligned: {}",
                    offsets[2]
                );
                assert!(
                    (offsets[1] - offsets[2] / 2.0).abs() < 0.1,
                    "{word} row {row}: centre {} is not half of right {}",
                    offsets[1],
                    offsets[2]
                );
            }
        }
        // The base direction is the CSS one (ltr), not the text's: mixed
        // content keeps its logical start at the left, in header and body.
        let document = Document::parse("| عربي abc |\n|---|\n| عربي abc |\n");
        let laid = Engine::new().layout(&document, 788.0, 1.0, None, &theme);
        let starts: Vec<usize> = laid
            .items
            .iter()
            .filter_map(|i| match i {
                Placed::Text(t) => Some(
                    t.layout
                        .lines()
                        .next()
                        .unwrap()
                        .runs()
                        .next()
                        .unwrap()
                        .text_range()
                        .start,
                ),
                _ => None,
            })
            .take(2)
            .collect();
        assert_eq!(starts, vec![0, 0], "cell base direction is not LTR");
    }

    #[test]
    fn an_exactly_fitting_cell_does_not_wrap() {
        // The column width is max-content + padding, rounded in f32; for a
        // cell whose max-content exactly fills it, subtracting the padding
        // back can land a few ulps short (measured: 54.021103 available for
        // 54.021107 of text). Such a cell must stay on one line.
        let document = Document::parse("| Idle CPU |\n|---|\n| 0.0 % |\n");
        let theme = Theme::light();
        let laid = Engine::new().layout(&document, 788.0, 1.0, None, &theme);
        let header = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if t.range.start == 0 => Some(t),
                _ => None,
            })
            .unwrap();
        let mc = Engine::new()
            .text_layout("IDLE CPU", 1.0e6, 16.5 * 0.86 * 0.8, SANS, color(theme.quote), &[
                StyleRun { range: 0..8, style: InlineStyle::TableHeader, color: None },
            ], 1.68)
            .width();
        assert_eq!(
            header.layout.lines().count(),
            1,
            "header wrapped at its own max-content {mc}"
        );
    }

    #[test]
    fn blockquote_kind_is_not_styled_yet() {
        // The model carries BlockQuoteKind and the HTML backend emits
        // markdown-alert-* classes, but the app stylesheet has no rule for
        // them. Pin that decision: every alert kind renders exactly like a
        // plain quote. Styling alerts means styling BOTH renderers, and this
        // test then has to change with them.
        let theme = Theme::light();
        let render = |md: &str| {
            let laid = Engine::new().layout(&Document::parse(md), 600.0, 1.0, None, &theme);
            let mut pixmap = Pixmap::new(600, (laid.height.ceil() as u32 + 2).min(1000)).unwrap();
            paint(&mut pixmap, &laid, &theme, 0.0, &mut GlyphCache::new());
            (laid.height, laid.text, pixmap.data().to_vec())
        };
        let plain = render("> quoted text\n");
        for kind in ["NOTE", "TIP", "IMPORTANT", "WARNING", "CAUTION"] {
            let alert = render(&format!("> [!{kind}]\n> quoted text\n"));
            assert_eq!(alert.0, plain.0, "{kind}: height");
            assert_eq!(alert.1, plain.1, "{kind}: index text");
            assert_eq!(alert.2, plain.2, "{kind}: pixels");
        }
    }

    /* ------------------------------ theme ------------------------------ */

    #[test]
    fn theme_darkness_is_wcag_luminance_not_the_red_channel() {
        // Every case makes the red-channel test and WCAG luminance disagree.
        let cases = [
            ((0u8, 255u8, 0u8), false), // pure green: red 0, but very light
            ((0, 255, 255), false),
            ((200, 0, 0), true), // red 200 says light, but it is dark
            ((180, 40, 20), true),
        ];
        for (rgb, dark) in cases {
            assert_eq!(Theme::is_dark([rgb.0, rgb.1, rgb.2]), dark, "{rgb:?}");
            let theme = Theme::from_background((rgb.0, rgb.1, rgb.2, 255));
            let expected = if dark { Theme::dark() } else { Theme::light() };
            assert_eq!(theme.bg, expected.bg, "{rgb:?}: wrong palette");
            assert_eq!(theme.selection_color(), expected.accent_soft, "{rgb:?}");
        }
        // The stylesheet's exact --accent-soft values, per theme.
        assert_eq!(Theme::light().selection_color(), [226, 232, 218, 255]);
        assert_eq!(Theme::dark().selection_color(), [200, 160, 106, 41]);
    }

    /* ---------------------- selection span merging ---------------------- */

    #[test]
    fn selection_spans_merge_by_index_contiguity_not_pixel_gap() {
        let mut span = None;
        assert_eq!(merge_span(&mut span, 0.0, 10.0, 0..2), None);
        // Contiguous in the index even with a visible pixel gap: one span.
        assert_eq!(merge_span(&mut span, 11.0, 20.0, 2..4), None);
        assert_eq!(span, Some((0.0, 20.0, 0..4)));
        // 0.2px away but a hole in the index: must NOT merge (the old
        // pixel-gap rule did).
        assert_eq!(merge_span(&mut span, 20.2, 30.0, 5..7), Some((0.0, 20.0)));
        assert_eq!(span, Some((20.2, 30.0, 5..7)));
        // RTL visual order runs backwards in the index: still contiguous.
        let mut rtl = Some((10.0, 20.0, 6..7));
        assert_eq!(merge_span(&mut rtl, 0.0, 10.0, 5..6), None);
        assert_eq!(rtl, Some((0.0, 20.0, 5..7)));
    }

    /* --------------------------- small fixes --------------------------- */

    #[test]
    fn end_scrolls_to_the_real_content_height() {
        let mut view = NativeView::new(&"word ".repeat(400), String::new(), (250, 247, 241, 255));
        view.resize(800, 400);
        view.scroll_bottom();
        let want = (view.content_height - 400.0).max(0.0);
        assert!(want > 0.0, "fixture must be taller than the viewport");
        assert!((view.scroll - want).abs() < 0.01, "{} vs {want}", view.scroll);
        view.scroll_top();
        assert_eq!(view.scroll, 0.0);
    }

    #[test]
    fn layout_keeps_media_as_svg_until_paint() {
        // Layout runs on every resize; rasterizing there would re-render every
        // diagram each time. Only paint (and the PDF) may pay for pixels.
        let document = Document::parse("```mermaid\ngraph LR\n  A --> B\n```\n");
        let mut engine = Engine::new();
        let laid = engine.layout(&document, 788.0, 1.0, None, &Theme::light());
        let before = media::RASTERIZATIONS.with(|n| n.get());
        assert_eq!(before, 0, "layout rasterized media");

        let mut out = Pixmap::new(788, laid.height.ceil().max(1.0) as u32).unwrap();
        let mut cache = GlyphCache::new();
        paint(&mut out, &laid, &Theme::light(), 0.0, &mut cache);
        let painted = media::RASTERIZATIONS.with(|n| n.get());
        assert!(painted > 0, "paint did not rasterize the diagram");

        // A new width re-lays out; the diagram's SVG is unchanged, so nothing
        // is rasterized again.
        let _ = engine.layout(&document, 700.0, 1.0, None, &Theme::light());
        assert_eq!(
            media::RASTERIZATIONS.with(|n| n.get()),
            painted,
            "re-layout rasterized media again"
        );
    }

    #[test]
    fn unrasterizable_media_paints_a_visible_box() {
        // An OOM or a broken SVG must not leave an invisible hole: the outline
        // is drawn where the image would be.
        let theme = Theme::light();
        let mut laid = LaidOut::default();
        laid.items.push(Placed::Image(PlacedImage {
            x: 2.0,
            y: 2.0,
            w: 20.0,
            h: 10.0,
            pad_top: 0.0,
            descent: 0.0,
            data: ImageData::Svg("not an svg".into()),
        }));
        laid.height = 14.0;
        let mut out = Pixmap::new(40, 20).unwrap();
        paint(&mut out, &laid, &theme, 0.0, &mut GlyphCache::new());
        let bg = theme.bg;
        let px = |x, y| {
            let p = out.pixel(x, y).unwrap();
            [p.red(), p.green(), p.blue()]
        };
        // A pixel on the top edge of the box has ink; the interior stays the
        // background: the placeholder is an outline, not a filled block.
        assert_ne!(px(12, 2), bg, "no visible box");
        assert_eq!(px(12, 7), bg, "the box must not be filled");
    }

    #[test]
    fn the_tab_strip_scales_with_the_display() {
        let background = (250, 247, 241, 255);
        let mut tabs =
            Tabs::new(NativeView::new("one\n", "one.md".into(), background));
        tabs.set_scale(2.0);
        tabs.layout();
        let mut pixmap = Pixmap::new(1200, 400).unwrap();
        let mut engine = Engine::new();
        engine.set_scale(tabs.scale);
        let mut hits = Vec::new();
        let h = paint_tabs(&mut pixmap, &tabs, &mut engine, &mut GlyphCache::new(), &mut hits);
        assert!((h - TAB_STRIP * 2.0).abs() < 0.1, "strip height {h}");
        let pdf = hits.iter().find(|(_, a)| *a == TabAction::ExportPdf).unwrap().0;
        assert!((pdf.width() - 34.0 * 2.0).abs() < 0.1, "unscaled button {pdf:?}");
    }

    #[test]
    fn the_pdf_button_wins_over_the_tabs_under_it() {
        // The button is painted on top; the click handler takes the first hit
        // that contains the cursor, so its hit must be registered first.
        let background = (250, 247, 241, 255);
        let mut tabs =
            Tabs::new(NativeView::new("one\n", "one.md".into(), background));
        for i in 0..12 {
            tabs.open("x\n", format!("tab-{i}.md"));
        }
        tabs.layout();
        let mut pixmap = Pixmap::new(600, 200).unwrap();
        let mut hits = Vec::new();
        paint_tabs(&mut pixmap, &tabs, &mut Engine::new(), &mut GlyphCache::new(), &mut hits);
        let pdf = hits.iter().find(|(_, a)| *a == TabAction::ExportPdf).unwrap().0;
        let (cx, cy) = (pdf.x() + pdf.width() / 2.0, pdf.y() + pdf.height() / 2.0);
        let hit = hits
            .iter()
            .find(|(r, _)| cx >= r.left() && cx <= r.right() && cy >= r.top() && cy <= r.bottom())
            .map(|(_, a)| *a);
        assert_eq!(hit, Some(TabAction::ExportPdf), "a tab stole the PDF button's click");
    }

    #[test]
    fn a_failed_resize_keeps_the_original_image() {
        // The fallback must be lossless: a 1x1 pixel would erase the image.
        let original = Pixmap::new(4, 3).unwrap();
        let kept = resized_or_original(original, None);
        assert_eq!(
            (kept.width(), kept.height()),
            (4, 3),
            "a failed resize replaced the image with a pixel"
        );
    }

    #[test]
    fn scrolled_images_are_floored_not_truncated() {
        // `as i32` truncates towards zero: at y-scroll = -0.5 it draws at 0,
        // one pixel below where the glyphs would. floor keeps them together.
        let theme = Theme::light();
        let mut sprite = Pixmap::new(1, 2).unwrap();
        sprite.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        sprite.data_mut()[4..8].copy_from_slice(&[0, 255, 0, 255]);
        let mut laid = LaidOut::default();
        laid.items.push(Placed::Image(PlacedImage {
            x: 0.0,
            y: 99.5,
            w: 1.0,
            h: 2.0,
            pad_top: 0.0,
            descent: 0.0,
            data: ImageData::Pixels(sprite),
        }));
        let mut out = Pixmap::new(1, 2).unwrap();
        paint(&mut out, &laid, &theme, 100.0, &mut GlyphCache::new());
        assert_eq!(
            &out.data()[0..4],
            &[0, 255, 0, 255],
            "truncation painted the clipped top row at y=0"
        );
    }

    #[test]
    fn unknown_footnote_names_do_not_collide_with_number_one() {
        let mut map = std::collections::HashMap::new();
        map.insert("real".to_string(), 1usize);
        map.insert("second".to_string(), 2usize);
        assert_eq!(footnote_number(&map, "real"), 1);
        // The old fallback was 1, the same label as the first real footnote.
        assert_eq!(footnote_number(&map, "unknown"), 3);
        // The inline path uses the same rule.
        let flat = FlatInline::from_inlines(
            &[Inline::FootnoteReference("unknown".into())],
            accent(Theme::light()),
            &map,
        );
        assert_eq!(flat.text, "3");
    }

    #[test]
    fn a_failed_drop_leaves_the_document_unchanged() {
        let mut view = NativeView::new("# Kept\n", "kept.md".into(), (250, 247, 241, 255));
        let before = view.document.text.clone();
        let err = view
            .open_path(std::path::Path::new("C:/definitely/not/here/nope.md"))
            .unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(view.name, "kept.md");
        assert_eq!(view.document.text, before, "the document changed on a failed read");
        assert_eq!(view.last_error.as_deref(), Some(err.as_str()));
        // A readable drop replaces the document and clears the error. (Under
        // target/, not the shared temp dir: a successful drop grants its
        // folder as an open root, which would race the image-confinement test.)
        std::fs::create_dir_all("target").unwrap();
        let path = std::path::Path::new("target")
            .join(format!("mdview-drop-{}.md", std::process::id()));
        std::fs::write(&path, "# New\n").unwrap();
        view.open_path(&path).unwrap();
        assert_eq!(view.name, path.file_name().unwrap().to_string_lossy());
        assert!(view.document.text.contains("New"));
        assert_eq!(view.last_error, None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn copy_selection_keeps_a_clipboard_error() {
        let mut view = NativeView::new("hello\n", String::new(), (250, 247, 241, 255));
        view.resize(800, 600);
        view.select_all();
        let result = view
            .copy_selection_with(|_| Err("clipboard is busy".into()))
            .expect("a selection exists");
        assert_eq!(result, Err("clipboard is busy".to_string()));
        assert_eq!(view.last_error.as_deref(), Some("clipboard is busy"));
        // Nothing selected: nothing to copy, and no stale error invented.
        view.clear_selection();
        assert!(view.copy_selection_with(|_| Ok(())).is_none());
    }

    #[test]
    fn display_math_in_a_heading_is_a_block_and_trims_hugging_spaces() {
        // `.math-display{display:block}` inside a heading: the formula is its
        // own block between two text lines, and the spaces hugging it collapse
        // away - the copy index Chromium produces for the same heading
        // (tools/compare-copy-parity.js).
        let laid = Engine::new().layout(
            &Document::parse("## Before $$x + y$$ after\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        assert_eq!(laid.text, "Before\nx + y\nafter");
        let size = heading_size(pulldown_cmark::HeadingLevel::H2);
        // Two 1em margins and a 1.2em line-box floor around the formula, on
        // top of the heading's own text lines.
        assert!(
            laid.height > 2.0 * size + 1.2 * 1.21 * size,
            "height {} does not cover the display block",
            laid.height
        );
        assert!(laid.items.iter().any(|i| matches!(i, Placed::Image(_))));
    }

    #[test]
    fn nested_quote_font_compounds_for_every_content_kind() {
        // `blockquote{font-size:1.05em}` compounds per nesting level, and
        // every em-relative length inside resolves against it: running text,
        // headings, code, and list content. Each kind's first text line is
        // line-height * font-size at the compounded size.
        let theme = Theme::light();
        let line_height = |md: &str| {
            let laid = Engine::new().layout(&Document::parse(md), 600.0, 1.0, None, &theme);
            laid.items
                .iter()
                .find_map(|i| match i {
                    Placed::Text(t) => Some(t.layout.height()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no text in {md:?}"))
        };
        let q = quote_font(2);
        assert!(q > BODY * 1.1, "the quote font compounds");
        // blockquote line-height 1.6, headings 1.22, code 1.55 at 84 % of
        // the inherited size, list content the body 1.68.
        for (md, expected) in [
            ("> > para\n", 1.6 * q),
            ("> > # H\n", 1.22 * heading_size(pulldown_cmark::HeadingLevel::H1) * 1.05 * 1.05),
            ("> > ```\n> > code\n> > ```\n", 1.55 * q * 0.84),
            ("> > - item\n", 1.68 * q),
        ] {
            let got = line_height(md);
            assert!(
                (got - expected).abs() < 0.02 * expected,
                "{md:?}: {got} vs {expected}"
            );
        }
        // The heading's own margins are em-relative too: between two h1s the
        // gap is the line, the rule's padding and border, and the collapsed
        // margin max(.7em, 1.6em).
        let laid = Engine::new().layout(
            &Document::parse("> > # A\n> >\n> > # B\n"),
            600.0,
            1.0,
            None,
            &theme,
        );
        let ys: Vec<f32> = laid
            .items
            .iter()
            .filter_map(|i| match i {
                Placed::Text(t) if !t.layout.lines().next().is_none() => Some(t.y),
                _ => None,
            })
            .collect();
        assert_eq!(ys.len(), 2, "one text line per heading");
        let h1 = heading_size(pulldown_cmark::HeadingLevel::H1) * 1.05 * 1.05;
        let expected = (1.22 + 0.35 + 1.6) * h1 + 1.0;
        assert!(
            (ys[1] - ys[0] - expected).abs() < 0.6,
            "heading gap {} vs {expected}",
            ys[1] - ys[0]
        );
    }

    #[test]
    fn tight_list_display_math_copies_like_chromium() {
        // A display formula is a block even inside a tight list item: the
        // spaces hugging it collapse in the copy index (Chromium:
        // "item\nw\ntail\nsecond").
        let laid = Engine::new().layout(
            &Document::parse("- item $$w$$ tail\n- second\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        assert_eq!(laid.text.trim_end(), "item\nw\ntail\nsecond");
    }

    #[test]
    fn a_style_run_follows_text_trimmed_before_it() {
        // A leading collapsible space is trimmed from a run; the style ranges
        // must shift with the text, or the first character of a link after a
        // display formula loses its accent.
        let styles = [StyleRun::new(1..5, InlineStyle::Link)];
        let out = remap_styles(&styles, 1, 4);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].range, 0..4);
        // A run entirely inside the trimmed part disappears.
        assert!(remap_styles(&[StyleRun::new(0..1, InlineStyle::Link)], 1, 4).is_empty());
    }

    #[test]
    fn empty_display_math_is_a_block_in_headings_and_emphasis() {
        // An empty display formula still breaks the line: Chromium's measured
        // heights are the oracle (69.22 px for the heading, 71.94 px for the
        // emphasis paragraph).
        let laid = |md: &str| Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light());
        let heading = laid("### Head $$ $$ ing\n");
        assert!(
            (heading.height - 69.22).abs() < 0.5,
            "heading {} vs Chromium 69.22",
            heading.height
        );
        assert_eq!(heading.text.trim_end(), "Head\ning");
        let emphasis = laid("*em* $$ $$ *phasis* and plain\n");
        assert!(
            (emphasis.height - 71.94).abs() < 0.5,
            "emphasis {} vs Chromium 71.94",
            emphasis.height
        );
        assert_eq!(emphasis.text.trim_end(), "em\nphasis and plain");
    }

    #[test]
    fn quoted_table_cells_use_the_inherited_line_height() {
        // `table{font-size:.86em}` inherits the quote's compounded font, and
        // `blockquote{line-height:1.6}` is inherited too (the body is 1.68):
        // a cell's line box is its size times 1.6.
        let laid = Engine::new().layout(
            &Document::parse("> | a |\n> |---|\n> | b |\n"),
            600.0,
            1.0,
            None,
            &Theme::light(),
        );
        let head = quote_font(1) * 0.86 * 0.8 * 1.6;
        let body = quote_font(1) * 0.86 * 1.6;
        let mut seen = 0;
        for item in &laid.items {
            if let Placed::Text(t) = item {
                let h = t.layout.height();
                assert!(
                    (h - head).abs() < 0.01 || (h - body).abs() < 0.01,
                    "cell line {h} is neither header {head} nor body {body}"
                );
                seen += 1;
            }
        }
        assert!(seen >= 2, "no cell text was laid out");
    }

    #[test]
    fn task_lists_paint_a_bullet_like_the_webview() {
        // The app's stylesheet has `ul.contains-task-list{ list-style:none }`
        // but the HTML renderer never emits that class, so the WebView paints
        // the bullet and keeps the 1.7em indent (measured in Chromium).
        // Styling task lists means styling BOTH renderers; until then native
        // matches the WebView.
        let laid = Engine::new().layout(
            &Document::parse("- [ ] task\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        let bullet = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) if t.paint_text.as_deref() == Some("• ") => Some(t),
                _ => None,
            })
            .expect("no bullet was painted for a task item");
        // The marker is right-aligned against the 1.7em content edge, like a
        // browser's outside marker.
        assert!(
            (bullet.x + bullet.extent.1 - 1.7 * BODY).abs() < 0.01,
            "marker edge {} != 1.7em {}",
            bullet.x + bullet.extent.1,
            1.7 * BODY
        );
    }

    #[test]
    fn an_empty_display_formula_in_a_cell_keeps_its_collapsed_margin() {
        // Chromium measures 96.0938 px for this table: the empty formula has
        // no line box, but its two 1em margins collapse into one 14.19 px
        // margin above the cell's text line.
        let laid = Engine::new().layout(
            &Document::parse("| a |\n|---|\n| $$ $$ b |\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        let h = laid.blocks[0].y1 - laid.blocks[0].y0;
        assert!((h - 96.0938).abs() < 0.2, "table height {h} != Chromium 96.0938");
    }

    #[test]
    fn a_display_formula_in_a_cell_is_a_block_in_the_copy() {
        // Chromium's cell copy, on the tool's documented oracle: the page as
        // rendered from the document model, BEFORE the KaTeX enhancement
        // (once KaTeX runs, its MathML annotation and glyph spans duplicate
        // the formula text in the clipboard). A block formula sits on its
        // own line and replaces the tab separator that follows it.
        let laid = |md: &str| {
            Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light())
        };
        assert_eq!(
            laid("| h1 | h2 |\n|---|---|\n| a $$ $$ b | c |\n").text,
            "h1\th2\na\nb\tc\n"
        );
        assert_eq!(
            laid("| h1 | h2 |\n|---|---|\n| $$m$$ | c |\n").text,
            "h1\th2\nm\nc\n"
        );
        assert_eq!(
            laid("| h1 | h2 |\n|---|---|\n| x | $$ $$ |\n").text,
            "h1\th2\nx\t\n"
        );
    }

    #[test]
    fn text_after_an_image_keeps_its_space() {
        // An image is content on the line: the space after it is not at a
        // line start, so it is copied (Chromium copies "a text").
        let laid = Engine::new().layout(
            &Document::parse("![a](missing.png) text\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        assert!(laid.text.starts_with("a text"), "{:?}", laid.text);
    }

    #[test]
    fn alt_text_whitespace_is_never_collapsed_or_trimmed() {
        // Chromium copies the alt attribute verbatim: its spaces are not
        // HTML whitespace, so the line-start trim and the block-edge space
        // pop must both leave them alone.
        let laid = Engine::new().layout(
            &Document::parse("![ a](missing.png) x\n"), 788.0, 1.0, None, &Theme::light(),
        );
        assert!(laid.text.starts_with(" a"), "{:?}", laid.text);
        // A space at the end of the alt is not the space hugging the display
        // formula: the verbatim tail survives the block boundary.
        let laid = Engine::new().layout(
            &Document::parse("![a ](missing.png) $$x$$\n"), 788.0, 1.0, None, &Theme::light(),
        );
        assert!(laid.text.starts_with("a "), "{:?}", laid.text);
    }

    #[test]
    fn an_image_only_paragraph_copies_one_newline_until_text_appears() {
        // Chromium's ExitNode is gated on last_text_node_, and an image's alt
        // text is emitted as the element, not as a text node: paragraphs that
        // only hold images copy a single newline (the next block's entry)
        // instead of a paragraph blank line, until some real text is copied.
        let laid = Engine::new().layout(
            &Document::parse("![a](missing.png)\n\n![b](missing.png)\n\ntext\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        assert_eq!(laid.text, "a\nb\ntext");
        // The same rule means a lone image paragraph has no trailing newline.
        let laid = Engine::new().layout(
            &Document::parse("![a](missing.png)\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        assert_eq!(laid.text, "a");
    }


    #[test]
    fn a_failed_formula_is_plain_red_source_text() {
        // KaTeX's error output is the bare source span at the INHERITED font
        // and line box (no `.katex-display` wrapper, no margins, normal
        // wrapping): Chromium measures a 27.72 px block at 1x.
        let laid = Engine::new().layout(
            &Document::parse("$$\\begin{matrix} a & b$$\n"),
            788.0, 1.0, None, &Theme::light(),
        );
        let h = laid.blocks[0].y1 - laid.blocks[0].y0;
        assert!((h - 27.72).abs() < 0.2, "standalone error block {h} != 27.72");
        assert_eq!(laid.text, "\\begin{matrix} a & b");
    }

    #[test]
    fn a_failed_formula_in_a_cell_keeps_the_cell_line_box() {
        // One cell line box (23.84) inside the row's 18 px padding plus the
        // header: Chromium measures the table at 82 px.
        let laid = Engine::new().layout(
            &Document::parse("| h |\n|---|\n| $$\\begin{matrix} a & b$$ |\n"),
            788.0, 1.0, None, &Theme::light(),
        );
        let h = laid.blocks[0].y1 - laid.blocks[0].y0;
        assert!((h - 82.0).abs() < 0.5, "cell error table {h} != Chromium's 82");
    }

    #[test]
    fn html_blocks_copy_like_the_page() {
        // Measured against Chromium with compare-copy-parity.js probes: the
        // block wrapper is display:contents, so its fragment is inline
        // content of the article, and the separator belongs to the flow.
        let laid =
            |md: &str| Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light());
        // <br> ends a line; the next block adds no separator after it.
        assert_eq!(laid("hello\n\n<br>\n\nworld\n").text, "hello\n\n\nworld");
        // An image is a replaced box: its alt text copies, empty or not.
        assert_eq!(
            laid("hello\n\n<img alt=\"pic\" src=\"x\">\n\nworld\n").text,
            "hello\n\npic\nworld"
        );
        // <hr> is an empty block: it emits nothing.
        assert_eq!(laid("hello\n\n<hr>\n\nworld\n").text, "hello\n\nworld");
        // A comment leaves no line box at all.
        assert_eq!(laid("hello\n\n<!-- x -->\n\nworld\n").text, "hello\n\nworld");
        // <details> copies its generated label; closed content is hidden.
        assert_eq!(
            laid("hello\n\n<details>body</details>\n\nworld\n").text,
            "hello\n\nDetails\nworld"
        );
        assert_eq!(
            laid("hello\n\n<details open>body</details>\n\nworld\n").text,
            "hello\n\nDetails\nbody\nworld"
        );
        // At the document end: a br's last newline collapses, an image's
        // replaced line keeps its exit.
        assert_eq!(laid("hello\n\n<br>\n").text, "hello");
        assert_eq!(laid("hello\n\n<br><br>\n").text, "hello\n\n\n");
        assert_eq!(laid("hello\n\n<img alt=\"pic\" src=\"x\">\n").text, "hello\n\npic\n");
        assert_eq!(laid("hello\n\n<details></details>\n").text, "hello\n\nDetails\n");
    }

    #[test]
    fn exit_decision_covers_every_block_kind() {
        let one = |md: &str| {
            let mut doc = Document::parse(md);
            doc.blocks.swap_remove(0)
        };
        // A void rule and metadata emit nothing at all.
        assert_eq!(exit_decision(&one("---\n")), None);
        assert_eq!(
            exit_decision(&Block::MetadataBlock {
                kind: pulldown_cmark::MetadataBlockKind::YamlStyle,
                text: "a: b".into(),
            }),
            None
        );
        // Bare inline content (a tight list item) behaves like a paragraph.
        assert_eq!(exit_decision(&Block::Inline(vec![Inline::Text("x".into())])), Some(false));
        // An HTML fragment decides by its content: a comment leaves no line
        // box, a <br> does.
        assert_eq!(exit_decision(&one("<!-- x -->\n")), None);
        assert_eq!(exit_decision(&one("<br>\n")), Some(false));
        // Empty display math paints nothing; a formula reaches its exit.
        assert_eq!(exit_decision(&one("$$\n$$\n")), None);
        assert_eq!(exit_decision(&one("$$\nx\n$$\n")), Some(false));
        // Text decides false, a replaced element true, a <br>-only line is
        // content too.
        assert_eq!(exit_decision(&one("text\n")), Some(false));
        assert_eq!(exit_decision(&one("![alt](x)\n")), Some(true));
        assert_eq!(exit_decision(&one("<br><br>\n")), Some(false));
        // Containers, pre, headings and tables reach their exit node.
        assert_eq!(exit_decision(&one("- x\n")), Some(true));
        assert_eq!(exit_decision(&one("> x\n")), Some(true));
        assert_eq!(exit_decision(&one("# h\n")), Some(true));
        assert_eq!(exit_decision(&one("    code\n")), Some(true));
        assert_eq!(exit_decision(&one("| a |\n|---|\n| b |\n")), Some(true));
        // Footnote definitions take the default arm.
        assert_eq!(exit_decision(&one("[^a]: x\n")), Some(false));
    }

    #[test]
    fn html_block_copy_models_the_text_iterator() {
        let copy = crate::sanitize::html_block_copy;
        // No line box: comments, doctypes and CDATA (a bogus comment in HTML).
        for s in ["<!-- x -->", "<!DOCTYPE html>", "<![CDATA[x]]>"] {
            let c = copy(s);
            assert!(!c.laid_out, "{s:?} lays out nothing");
            assert_eq!(c.text, "", "{s:?} copies nothing");
        }
        // A br is a line box, an image one even with empty alt, details its
        // generated summary.
        let br = copy("<br>");
        assert!(br.laid_out);
        assert_eq!(br.text, "\n");
        assert!(!br.tail.keeps_exit(), "a final br collapses its empty line");
        // A replaced box reaches the exit with or without alt text; the alt
        // itself copies verbatim.
        let img = copy("<img alt=\"pic\" src=\"x\">");
        assert!(img.laid_out && img.tail.keeps_exit());
        let empty = copy("<img src=\"x\">");
        assert!(empty.laid_out && empty.tail.keeps_exit());
        assert_eq!(copy("<img alt=\" one  two \" src=\"x\">").text, " one  two ");
        let details = copy("<details></details>");
        assert!(details.laid_out && details.tail.keeps_exit());
        assert_eq!(details.text, "Details\n");
    }

    #[test]
    fn inline_block_html_splits_copy_like_chromium() {
        // Measured against the copy oracle: the parser closes the paragraph at
        // a block-level raw element, so the P exit copies a blank line and
        // later blocks get one line break. Tight-list content has no P.
        let laid = |md: &str| {
            Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light())
        };
        assert_eq!(laid("a<hr>b\n").text, "a\n\nb");
        assert_eq!(laid("a<hr>b<hr>c\n").text, "a\n\nb\nc");
        assert_eq!(laid("- a<hr>b\n").text, "a\nb");
        assert_eq!(laid("> a<hr>b\n").text, "a\n\nb");
        // A details block copies its generated summary; closed content is
        // hidden, open content is copied.
        assert_eq!(laid("a <details>x</details> b\n").text, "a\n\nDetails\nb");
        assert_eq!(laid("a <details open>x</details> b\n").text, "a\n\nDetails\nx\nb");
        assert_eq!(
            laid("a <details><details>x</details></details> b\n").text,
            "a\n\nDetails\nb"
        );
        // Containers reopen on the far side of the block.
        assert_eq!(laid("*a <details>x</details> b*\n").text, "a\n\nDetails\nb");
        assert_eq!(
            laid("[a <details>x</details> b](https://e.com)\n").text,
            "a\n\nDetails\nb"
        );
    }

    #[test]
    fn a_space_before_an_empty_alt_image_survives_a_block_boundary() {
        // The replaced box follows the space, so the space is not at a line
        // edge and Blink's block newline does not collapse it (measured).
        let laid = |md: &str| {
            Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light())
        };
        assert_eq!(laid("a <img src=\"x\"><hr>b\n").text, "a \n\nb");
        assert_eq!(
            laid("a <img src=\"x\"><details>x</details>b\n").text,
            "a \n\nDetails\nb"
        );
    }

    #[test]
    fn inline_block_html_in_headings_and_cells() {
        let laid = |md: &str| {
            Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light())
        };
        // A heading has no P element: one line break before the block.
        assert_eq!(laid("# a<hr>b\n").text, "a\nb");
        assert_eq!(laid("# a <details open>x</details> b\n").text, "a\nDetails\nx\nb");
        // A cell is a block too, and cells still join with tabs.
        assert_eq!(
            laid("| a<hr>b | c |\n|---|---|\n| d | e |\n").text,
            "a\nb\tc\nd\te\n"
        );
        assert_eq!(
            laid("| a <details>x</details> b | c |\n|---|---|\n| d | e |\n").text,
            "a\nDetails\nb\tc\nd\te\n"
        );
    }

    #[test]
    fn page_chrome_exits_follow_only_a_protected_tail() {
        // A selection that ends on a replaced box or a details summary reaches
        // the page-chrome ancestors after the content, so their block exits
        // are copied too. Ordinary text, code and a table row terminator end
        // before them (measured against the copy oracle with the contents pill
        // laid out).
        let laid = |md: &str| {
            Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light())
        };
        assert!(laid("# H\n\n# H2\n\n<img src=\"x\">\n").ends_at_exit);
        assert!(laid("# H\n\n# H2\n\n<details></details>\n").ends_at_exit);
        assert!(!laid("# H\n\n# H2\n\ntext\n").ends_at_exit);
        assert!(!laid("# H\n\n# H2\n\n```\ncode\n```\n").ends_at_exit);
        assert!(!laid("# H\n\n# H2\n\n| a |\n|---|\n| b |\n").ends_at_exit);
        // A nested replaced tail does not reach the exits.
        assert!(!laid("# H\n\n# H2\n\n- <img src=\"x\">\n").ends_at_exit);
    }

    #[test]
    fn a_final_hard_break_drops_one_newline() {
        // Blink's Advance stops at the end of the range before handling the
        // document's last <br>: n breaks copy n-1 newlines.
        let laid = |md: &str| {
            Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light())
        };
        assert_eq!(laid("some text<br>\n").text, "some text");
        assert_eq!(laid("some text<br><br>\n").text, "some text\n");
        assert_eq!(laid("some text\n").text, "some text");
    }

    #[test]
    fn a_code_block_ending_in_a_blank_line_keeps_its_text_node_minus_one() {
        // The pre's text node contains the source newlines verbatim ("code
        // line\n\n" is Chromium's own textContent) and the last is Blink's
        // pending exit: the clipboard has one fewer (measured: web copies
        // "paragraph\n\ncode line\n").
        let laid = |md: &str| {
            Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light())
        };
        assert_eq!(
            laid("paragraph\n\n```\ncode line\n\n```\n").text,
            "paragraph\n\ncode line\n"
        );
        assert_eq!(
            laid("paragraph\n\n```\ncode line\n```\n").text,
            "paragraph\n\ncode line"
        );
        // An empty pre contributes its exit newline when content follows.
        assert_eq!(laid("```\n```\n\npara\n").text, "\npara");
        // A final empty block leaves the previous separator pending.
        assert_eq!(laid("- one\n- \n").text, "one\n");
        assert_eq!(laid("hello\n\n- \n").text, "hello\n\n");
        assert_eq!(laid("para\n\n> \n").text, "para\n\n");
        // A final leaf that emits no exit (hr, empty display math, empty
        // styled paragraph) leaves the separator pending instead.
        assert_eq!(laid("hello\n\n---\n").text, "hello");
        assert_eq!(laid("hello\n\n$$\n$$\n").text, "hello");
        assert_eq!(laid("hello\n\n** **\n").text, "hello");
        // A replaced element reaches its exit node.
        assert_eq!(laid("hello\n\n![](missing.png)\n").text, "hello\n\n");
        // A final empty pre keeps the paragraph separator, dropping only its
        // own pending exit.
        assert_eq!(laid("para\n\n```\n```\n").text, "para\n\n");
        // An intermediate empty container emits the separator even when a
        // final hr follows (the hr itself emits nothing).
        assert_eq!(laid("hello\n\n- \n\n---\n").text, "hello\n\n");
        assert_eq!(laid("hello\n\n- \n\n** **\n").text, "hello\n\n");
    }

    #[test]
    fn math_spans_carry_the_enclosing_emphasis_and_strong() {
        // The error path reads this context: nested em/strong is both italic
        // and bold in the page, so neither may overwrite the other.
        let flat = |md: &str| {
            let doc = Document::parse(md);
            let Block::Paragraph(inlines) = &doc.blocks[0] else {
                panic!("expected a paragraph");
            };
            FlatInline::from_inlines(inlines, [0, 0, 0, 255], &Default::default())
        };
        let em = flat("*em $$x$$*\n");
        assert_eq!(em.math.len(), 1);
        assert!(em.math[0].emphasis && !em.math[0].strong);
        let nested = flat("*em **$$x$$***\n");
        assert_eq!(nested.math.len(), 1);
        assert!(nested.math[0].emphasis && nested.math[0].strong);
        let strong = flat("**$$x$$**\n");
        assert!(strong.math[0].strong && !strong.math[0].emphasis);
        // The outer style must survive the inner one in both orders.
        let reversed = flat("**strong *$$x$$***\n");
        assert_eq!(reversed.math.len(), 1);
        assert!(reversed.math[0].emphasis && reversed.math[0].strong);
    }

    #[test]
    fn a_failed_formula_paints_the_inherited_font() {
        // End to end: the laid-out run's resolved font attributes, not just
        // the intermediate flags. KaTeX's bare `.katex-error` is italic in an
        // em and bold in a strong (nested: both).
        let attrs = |md: &str| {
            let laid =
                Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light());
            let mut out = Vec::new();
            for item in &laid.items {
                let Placed::Text(t) = item else { continue };
                for line in t.layout.lines() {
                    for run in line.runs() {
                        let a = run.font_attrs();
                        out.push((a.style, a.weight));
                    }
                }
            }
            out
        };
        let italic = |v: &Vec<(parley::style::FontStyle, parley::style::FontWeight)>| {
            v.iter().any(|(s, _)| *s == parley::style::FontStyle::Italic)
        };
        let bold = |v: &Vec<(parley::style::FontStyle, parley::style::FontWeight)>| {
            v.iter().any(|(_, w)| *w != parley::style::FontWeight::NORMAL)
        };
        let em = attrs(concat!("*$$", r"\begin{matrix} a & b", "$$*\n"));
        assert!(italic(&em) && !bold(&em), "{em:?}");
        // Nested styles with no text of their own: the only run is the error
        // source, so this pins display_math's context arguments.
        let nested = attrs(concat!("***$$", r"\begin{matrix} a & b", "$$***\n"));
        assert!(italic(&nested) && bold(&nested), "{nested:?}");
        // Inline (single-$) failures keep their source too, with no styled
        // prefix run that could satisfy the assertion by accident.
        let inline = attrs("*$\\frac$*\n");
        assert!(italic(&inline) && !bold(&inline), "{inline:?}");
        let inline_strong = attrs("**$\\frac$**\n");
        assert!(bold(&inline_strong) && !italic(&inline_strong), "{inline_strong:?}");
    }

    #[test]
    fn an_undefined_command_is_red_text_in_a_math_box() {
        // KaTeX does not throw for an unknown command: the source is red
        // KaTeX_Main inside `.katex` - 1.21em on a 1.2 line box between
        // `.katex-display`'s 1em margins (measured: 57 px standalone).
        let laid = Engine::new().layout(
            &Document::parse("$$\\undefinedcmd$$\n"),
            788.0, 1.0, None, &Theme::light(),
        );
        let h = laid.blocks[0].y1 - laid.blocks[0].y0;
        assert!((h - 57.0).abs() < 0.5, "undefined-command block {h} != 57");
        assert_eq!(laid.text, "\\undefinedcmd");
    }

    #[test]
    fn every_run_stays_inside_the_copy_index() {
        // Selection, hit testing and the PDF text map slice `text[range]`:
        // the final trim must never leave a run pointing past the index or
        // inverted (it aborted the PDF export when it did).
        let docs = [
            "paragraph\n\n```\ncode line\n\n```\n",
            "some text<br><br>\n",
            "- one\n- two\n",
            "| h |\n|---|\n| c |\n",
            "$$\n\\frac{1}{2}\n$$\n",
            "a ![](pixel.png) b\n",
        ];
        for md in docs {
            let laid =
                Engine::new().layout(&Document::parse(md), 788.0, 1.0, None, &Theme::light());
            for item in &laid.items {
                if let Placed::Text(t) = item {
                    assert!(
                        t.range.start <= t.range.end && t.range.end <= laid.text.len(),
                        "{:?}: run {:?} outside the {}-byte index",
                        md,
                        t.range,
                        laid.text.len()
                    );
                }
            }
        }
    }

    #[test]
    fn trim_run_moves_styles_with_the_text_it_trims() {
        // The coordinate between the trim and the style remap: the leading
        // space removed from a run shifts its style ranges by the same
        // amount, or the first character of a link after a formula loses its
        // accent.
        let flat = FlatInline {
            text: " x".into(),
            styles: vec![StyleRun::new(1..2, InlineStyle::Link)],
            ..Default::default()
        };
        let (text, styles) = trim_run(&flat, &flat.styles, true, false);
        assert_eq!(text.text, "x");
        assert_eq!(styles.len(), 1);
        assert_eq!(styles[0].range, 0..1);
        // A verbatim alt-text space is never trimmed.
        let mut flat = FlatInline { text: " alt".into(), ..Default::default() };
        flat.mark_verbatim();
        let (text, _) = trim_run(&flat, &[], true, false);
        assert_eq!(text.text, " alt");
    }

    #[test]
    fn a_link_after_a_display_formula_keeps_its_accent() {
        // The trim of a run's leading space and the style remap must stay one
        // operation inside `text_flat`: reverting the call site to a plain
        // min-clamp drops the link's style range (1..2 clamped to the kept
        // length 1), so the 'a' loses its accent. The unit test above locks
        // `trim_run` itself; this locks its use.
        let theme = Theme::light();
        let laid = Engine::new().layout(
            &Document::parse("$$x$$ [a](https://example.com)\n"),
            788.0,
            1.0,
            None,
            &theme,
        );
        let accent = accent(theme);
        let mut checked = false;
        for item in &laid.items {
            let Placed::Text(t) = item else { continue };
            // The link's text run: the index text is exactly the link text.
            if &laid.text[t.range.clone()] != "a" {
                continue;
            }
            for line in t.layout.lines() {
                for item in line.items() {
                    let PositionedLayoutItem::GlyphRun(run) = item else { continue };
                    assert_eq!(run.style().brush.color, accent, "the link lost its accent");
                    checked = true;
                }
            }
        }
        assert!(checked, "the link's text run was not found");
    }

    #[test]
    fn a_checkbox_keeps_the_space_after_a_display_formula() {
        // The checkbox is content on the line: the space that follows it is
        // not at a line start, even right after a display formula
        // (Chromium copies " task").
        let laid = Engine::new().layout(
            &Document::parse("$$m$$\n\n- [ ] task\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        assert!(laid.text.ends_with(" task"), "{:?}", laid.text);
    }

    #[test]
    fn a_display_formula_starts_its_own_copy_line() {
        // Even when the preceding content left no break (an image's alt
        // text), a block formula starts a new line in the copy index. The
        // alt's trailing space is verbatim attribute text, so it survives.
        let laid = Engine::new().layout(
            &Document::parse("![alt ](missing.png) $$m$$\n"),
            788.0,
            1.0,
            None,
            &Theme::light(),
        );
        assert!(laid.text.contains("alt \nm"), "{:?}", laid.text);
    }

    #[test]
    fn strut_split_matches_measured_blink_line_boxes() {
        // Chrome, Palatino Linotype: font ascent/descent from canvas
        // `fontBoundingBoxAscent`/`Descent`, baseline from a zero-height
        // inline-block probe, for four sizes and line-heights...
        let cases = [
            (17.0, 5.0, 27.71875, 19.0),
            (21.0, 6.0, 33.59375, 24.0),
            (17.0, 5.0, 24.75, 18.0),
            (14.0, 4.0, 28.59375, 19.0),
            // ...and two where the line is shorter than the content box
            // (line-height 1.2): the negative half-leading is floored.
            (17.0, 5.0, 19.8, 15.0),
            (18.0, 4.0, 19.8, 16.0),
        ];
        for (a, d, lh, expected) in cases {
            let (ascent, descent) = strut_split(a, d, lh);
            assert!(
                (ascent - expected).abs() < 1e-3,
                "ascent {ascent} != Chrome's {expected} for font {a}/{d} at line {lh}"
            );
            assert!((ascent + descent - lh).abs() < 1e-3);
        }
    }

    #[test]
    fn paste_fills_an_empty_tab_and_opens_a_new_one_over_a_document() {
        let bg = (250, 247, 241, 255);
        let mut tabs = Tabs::new(NativeView::new("", String::new(), bg));
        apply_pasted_text(&mut tabs, "# one\n\nbody");
        assert_eq!(tabs.len(), 1, "an empty tab takes the paste");
        assert!(matches!(tabs.document.blocks.first(), Some(Block::Heading(_))));
        apply_pasted_text(&mut tabs, "# two\n\nbody");
        assert_eq!(tabs.len(), 2, "a rendered document is never replaced");
        assert_eq!(tabs.active(), 1);
    }
}
