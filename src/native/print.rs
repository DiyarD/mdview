//! Native printing (Phase 6): paginate the native layout the way the app's
//! print CSS asks, for the PDF backend that follows.
//!
//! The print stylesheet (`@media print` in frontend/index.html) is the spec:
//! the page margins live in `@page`, headings and rules never end a sheet
//! (`break-after:avoid`), and blocks such as `pre`, quotes and images are
//! never cut across sheets (`break-inside:avoid`) - a block taller than a
//! page simply gets a page to itself and overflows, which is what a browser
//! does when it cannot honour the rule.

#![cfg_attr(not(test), allow(dead_code))] // The PDF backend is the next slice.

use super::LaidOut;
use crate::doc::{Block, Document};

/// A4 in CSS pixels (96 dpi): 210 x 297 mm. The layout works in CSS px; the
/// PDF converts them to points (see `PT_PER_PX`), so the printed sheet is
/// exactly A4.
pub const PAPER_A4: (f32, f32) = (793.7, 1122.5);

/// `@page{ margin:16mm 14mm 18mm }`, in CSS pixels: (top, side, bottom).
pub fn print_margins() -> (f32, f32, f32) {
    let mm = 96.0 / 25.4;
    (16.0 * mm, 14.0 * mm, 18.0 * mm)
}

/// One printed sheet: the top-level blocks it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct PrintedPage {
    pub first: usize,
    /// Exclusive.
    pub last: usize,
}

impl PrintedPage {
    pub fn blocks(&self) -> std::ops::Range<usize> {
        self.first..self.last
    }
}

/// Blocks that must not end a sheet: `h1..h6, hr{ break-after:avoid }`.
fn avoids_break_after(block: &Block) -> bool {
    matches!(block, Block::Heading(_) | Block::Rule)
}

/// Whether an item at `y` belongs to the sheet spanning `top..bottom`, whose
/// successor sheet starts at `next`. Sheets are half-open so a block that
/// starts exactly on the boundary is drawn once, on the later sheet; the last
/// sheet is closed. The tolerance absorbs float rounding at the edges.
fn on_sheet(y: f32, top: f32, bottom: f32, next: Option<f32>) -> bool {
    match next {
        Some(next) => y >= top - 0.5 && y < next - 0.5,
        None => y >= top - 0.5 && y <= bottom + 0.5,
    }
}

/// Split the laid-out document into sheets that fit `page_height` (the paper
/// minus its margins), using the blocks' real laid-out extents so margins and
/// gaps count.
pub fn paginate(document: &Document, laid: &LaidOut, page_height: f32) -> Vec<PrintedPage> {
    let mut pages = Vec::new();
    let mut first = 0;
    while first < laid.blocks.len() {
        let top = laid.blocks[first].y0;
        let mut last = first + 1;
        // Always at least one block: a tall block overflows its own sheet
        // rather than being cut.
        while last < laid.blocks.len() && laid.blocks[last].y1 - top <= page_height {
            last += 1;
        }
        // A heading or rule that would end the sheet moves to the next one,
        // unless that would empty it.
        while last < laid.blocks.len()
            && last - first > 1
            && avoids_break_after(&document.blocks[last - 1])
        {
            last -= 1;
        }
        pages.push(PrintedPage { first, last });
        first = last;
    }
    pages
}

/* ------------------------------- PDF ------------------------------- */

use super::{Engine, Placed, PlacedText, Theme, BODY};
use krilla::color::rgb;
use krilla::geom::Point;
use krilla::num::NormalizedF32;
use krilla::page::PageSettings;
use krilla::paint::{Fill, Stroke};
use krilla::surface::Surface;
use krilla::text::{Font, GlyphId, KrillaGlyph};
use krilla::Document as PdfDocument;

/// Media in the PDF is a bitmap: the layout is in CSS pixels and the sheet
/// draws the same box physically, so rasterizing at 1x would print a ~96 dpi
/// screenshot. 3x is about 288 dpi, the usual print resolution.
const PRINT_RASTER_SCALE: f32 = 3.0;

/// Per-image pixel budget (~32 MB of RGBA). A very tall diagram lowers its
/// scale to fit instead of allocating unbounded memory for one page.
const PRINT_RASTER_MAX_PIXELS: f32 = 8.0 * 1024.0 * 1024.0;

/// Whole-document raster budget (~64 MB of RGBA). The PDF writer retains
/// every image until the file is serialized, so the scale is reduced for the
/// whole document when its media would exceed this, not only per image.
const PRINT_RASTER_TOTAL_PIXELS: f32 = 16.0 * 1024.0 * 1024.0;

/// PDF user units are points (1/72 inch); the layout is in CSS pixels
/// (1/96 inch). Every coordinate is drawn in CSS px inside a page transform
/// of this factor, so the page is true A4 (210 x 297 mm) and a 3x raster is
/// exactly 288 dpi.
const PT_PER_PX: f32 = 72.0 / 96.0;

/// `.markdown-body{ font-size:11pt }` in the print stylesheet, in CSS px.
const PRINT_FONT_PX: f32 = 11.0 * 96.0 / 72.0;

/// Raster size for a laid-out `w` x `h` media box at up to `scale`,
/// reduced when the result would exceed [`PRINT_RASTER_MAX_PIXELS`].
fn print_raster_size(w: f32, h: f32, scale: f32) -> (u32, u32) {
    let (w, h) = (w.max(1.0), h.max(1.0));
    let scale = scale.min((PRINT_RASTER_MAX_PIXELS / (w * h)).sqrt());
    (
        (w * scale).round().max(1.0) as u32,
        (h * scale).round().max(1.0) as u32,
    )
}

/// A visible outline for media that could not be rasterized (allocation
/// failure): a silent hole would make a failure look like empty space.
fn media_placeholder(surface: &mut Surface<'_>, x: f32, y: f32, w: f32, h: f32) {
    let mut pb = krilla::geom::PathBuilder::new();
    pb.move_to(x, y);
    pb.line_to(x + w, y);
    pb.line_to(x + w, y + h);
    pb.line_to(x, y + h);
    pb.close();
    if let Some(path) = pb.finish() {
        surface.set_fill(None);
        surface.set_stroke(Some(Stroke {
            paint: rgb::Color::new(180, 60, 60).into(),
            width: 1.0,
            ..Default::default()
        }));
        surface.draw_path(&path);
    }
}

fn pdf_fill(color: [u8; 4]) -> Option<Fill> {
    Some(Fill {
        paint: rgb::Color::new(color[0], color[1], color[2]).into(),
        opacity: NormalizedF32::new(color[3] as f32 / 255.0)?,
        rule: Default::default(),
    })
}

/// Where a print job writes its PDF: beside the document when it has a
/// folder, otherwise the temp directory.
pub fn output_path(base: Option<&str>, name: &str) -> std::path::PathBuf {
    if let Some(dir) = base.map(std::path::Path::new).filter(|p| p.is_dir()) {
        let stem = std::path::Path::new(name)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "mdview".to_string());
        return dir.join(format!("{stem}.pdf"));
    }
    std::env::temp_dir().join("mdview.pdf")
}

/// A printable PDF of the document, laid out under the app's print
/// stylesheet (`@media print`): the body at 11pt with no page padding, the
/// paper as A4. Paginated by `paginate` and drawn sheet by sheet - text glyph
/// runs, rules, table frames and lines, and images (media rasterized at print
/// resolution, see [`print_raster_size`]).
pub fn print_pdf(
    document: &Document,
    paper: (f32, f32),
    base: Option<&str>,
    theme: &Theme,
) -> Vec<u8> {
    let (top, side, bottom) = print_margins();
    let content_w = paper.0 - side * 2.0;
    // `.markdown-body{ font-size:11pt }` in print, against the 16.5px the
    // screen layout is built for: lay out in screen units at the width that
    // keeps the same width/type ratio, then draw scaled. (The engine's scale
    // is a DPI factor, never below 1, so the ratio lives in the width.)
    let print_scale = PRINT_FONT_PX / BODY;
    let mut engine = Engine::new();
    // Absolute CSS lengths must stay physical under the print font scale.
    engine.set_print_scale(print_scale);
    let laid = engine.layout(document, content_w / print_scale, 1.0, base, theme);
    let pages = paginate(document, &laid, (paper.1 - top - bottom) / print_scale);
    // `.page{ padding:0 }` in print: the reading column starts at the page
    // margin, with no centring or padding of its own.
    let column_x = 0.0;

    // The PDF writer retains every image until the file is serialized: bound
    // the total, not just each image, by lowering the scale for the whole
    // document when its media demand exceeds the budget. Demand is the drawn
    // size on paper (CSS px), which the layout units map onto by
    // `print_scale`.
    let mut media_area = 0.0f32;
    for item in &laid.items {
        match item {
            Placed::Image(img) => {
                if matches!(img.data, super::ImageData::Svg(_)) {
                    media_area += img.w.max(1.0) * print_scale * (img.h.max(1.0) * print_scale);
                }
            }
            // Inline math inside a text run is an image in the PDF too.
            Placed::Text(t) => {
                for m in &t.math {
                    media_area +=
                        m.width.max(1.0) * print_scale * (m.height.max(1.0) * print_scale);
                }
            }
            _ => {}
        }
    }
    let raster_scale =
        PRINT_RASTER_SCALE.min((PRINT_RASTER_TOTAL_PIXELS / media_area.max(1.0)).sqrt());

    let mut pdf = PdfDocument::new();
    let mut fonts: std::collections::HashMap<u64, Font> = std::collections::HashMap::new();
    for (sheet_index, sheet) in pages.iter().enumerate() {
        let page_top = laid.blocks[sheet.first].y0;
        let page_bottom = laid.blocks[sheet.last - 1].y1;
        // Half-open sheets: a block that starts exactly where the previous
        // sheet ends (blocks are contiguous) belongs to the next sheet only.
        // A closed range with a tolerance would draw it at the bottom of the
        // previous sheet too - once clipped, once whole.
        let next_top = pages.get(sheet_index + 1).map(|p| laid.blocks[p.first].y0);
        let on_page = |y: f32| on_sheet(y, page_top, page_bottom, next_top);
        // The MediaBox is A4 in points; the content is drawn in layout
        // units, mapped to CSS px (`print_scale`) and then to points.
        let mut page = pdf.start_page_with(
            PageSettings::from_wh(paper.0 * PT_PER_PX, paper.1 * PT_PER_PX).unwrap(),
        );
        let mut surface = page.surface();
        surface.push_transform(&krilla::geom::Transform::from_scale(PT_PER_PX, PT_PER_PX));
        surface.push_transform(&krilla::geom::Transform::from_translate(side, top));
        surface.push_transform(&krilla::geom::Transform::from_scale(print_scale, print_scale));
        for item in &laid.items {
            match item {
                Placed::Text(t) if on_page(t.y) => {
                    draw_text(
                        &mut surface,
                        t,
                        page_top,
                        column_x,
                        &mut fonts,
                        &laid.text,
                        print_scale,
                        raster_scale,
                    );
                }
                Placed::Rect(r) if on_page(r.y) => {
                    let mut pb = krilla::geom::PathBuilder::new();
                    let (x, y) = (r.x - column_x, r.y - page_top);
                    pb.move_to(x, y);
                    pb.line_to(x + r.w, y);
                    pb.line_to(x + r.w, y + r.h);
                    pb.line_to(x, y + r.h);
                    pb.close();
                    if let Some(path) = pb.finish() {
                        surface.set_fill(pdf_fill(r.color));
                        surface.draw_path(&path);
                    }
                }
                Placed::Line(l) if on_page(l.y1) => {
                    let mut pb = krilla::geom::PathBuilder::new();
                    let (x1, y) = (l.x1 - column_x, l.y1 - page_top);
                    let (x2, w) = (l.x2 - column_x, l.width.max(1.0));
                    pb.move_to(x1, y - w / 2.0);
                    pb.line_to(x2, y - w / 2.0);
                    pb.line_to(x2, y + w / 2.0);
                    pb.line_to(x1, y + w / 2.0);
                    pb.close();
                    if let Some(path) = pb.finish() {
                        surface.set_fill(pdf_fill(l.color));
                        surface.draw_path(&path);
                    }
                }
                Placed::Image(img) if on_page(img.y) => {
                    let (x, y) = (img.x - column_x, img.y - page_top);
                    // SVGs rasterize here too: the PDF is a static consumer,
                    // so every media block on the page needs its pixels - at
                    // print resolution, and without touching the screen's
                    // raster cache.
                    let resolved;
                    let pixmap = match &img.data {
                        super::ImageData::Pixels(p) => p,
                        super::ImageData::Svg(svg) => {
                            let (pw, ph) = print_raster_size(
                                img.w * print_scale,
                                img.h * print_scale,
                                raster_scale,
                            );
                            let Some(p) = super::media::rasterize_at(svg, pw, ph) else {
                                media_placeholder(&mut surface, x, y, img.w, img.h);
                                continue;
                            };
                            resolved = p;
                            &resolved
                        }
                    };
                    draw_rgba_image(&mut surface, pixmap, x, y, img.w, img.h);
                }
                _ => {}
            }
        }
        surface.pop();
        surface.pop();
        surface.pop();
        surface.finish();
        page.finish();
    }
    pdf.finish().unwrap_or_default()
}

/// Draw one text run's glyphs at their laid-out positions, and the formula
/// images of its inline math boxes.
#[allow(clippy::too_many_arguments)]
fn draw_text(
    surface: &mut Surface<'_>,
    t: &PlacedText,
    page_top: f32,
    column_x: f32,
    fonts: &mut std::collections::HashMap<u64, Font>,
    text: &str,
    print_scale: f32,
    raster_scale: f32,
) {
    // What krilla needs to map glyphs back to characters: the indexed source
    // text, or, for a paint-only run (a list marker), the text the layout
    // itself painted.
    let run_text = match &t.paint_text {
        Some(text) => text.as_str(),
        None => &text[t.range.clone()],
    };
    // The text item's origin is the top of its first line box; positioned
    // glyphs carry their own baseline-relative y, so one origin serves every
    // style on the line (including superscripts, which shift the baseline).
    let (ox, oy) = (t.x - column_x, t.y - page_top);
    for line in t.layout.lines() {
        // One shaped run feeds several glyph-run items, split where the style
        // changes; `GlyphRun` exposes neither its slice of the run's clusters
        // nor a cluster iterator of its own. Glyph runs never span a style
        // change, so each run's visual clusters are consumed in order and an
        // item takes the next stretch whose style index is its own -- the
        // invariant parley documents on `Cluster::style_index`.
        let items: Vec<_> = line.items().collect();
        let mut next = 0;
        for run in line.runs() {
            let key = run.text_range();
            let ligatures = ligature_ranges(&run);
            let mut clusters = run.visual_clusters().peekable();
            while let Some(item) = items.get(next) {
                match item {
                    parley::PositionedLayoutItem::GlyphRun(glyph_run)
                        if glyph_run.run().text_range() == key =>
                    {
                        draw_glyph_run(
                            surface,
                            glyph_run,
                            &mut clusters,
                            &ligatures,
                            run_text,
                            t,
                            ox,
                            oy,
                            fonts,
                        );
                        next += 1;
                    }
                    parley::PositionedLayoutItem::InlineBox(b) => {
                        // An inline box is a glyphless replacement character
                        // in the run's text: consume it so the next run starts
                        // after it, and draw the formula it stands for.
                        if clusters.peek().is_some_and(|c| {
                            is_object(c.text_range(), run_text)
                                || (t.paint_text.is_none()
                                    && t.math.iter().any(|m| m.layout == c.text_range()))
                        }) {
                            let _ = clusters.next();
                        }
                        if let Some(m) = t.math.iter().find(|m| m.id == b.id) {
                            // The layout box is zero-height: `b.y` is the
                            // line baseline; the formula overhangs it.
                            let (x, y) = (ox + b.x, oy + b.y - m.baseline);
                            if !draw_svg_image(
                                surface,
                                &m.media.svg,
                                x,
                                y,
                                m.width,
                                m.height,
                                print_scale,
                                raster_scale,
                            ) {
                                media_placeholder(surface, x, y, m.width, m.height);
                            }
                        }
                        next += 1;
                    }
                    _ => break,
                }
            }
        }
    }
}

/// Draw an SVG as a PDF image XObject at `(x, y)`, `w` x `h` layout units,
/// rasterized for print. Returns false when it cannot be rasterized.
fn draw_svg_image(
    surface: &mut Surface<'_>,
    svg: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    print_scale: f32,
    raster_scale: f32,
) -> bool {
    let (pw, ph) = print_raster_size(w * print_scale, h * print_scale, raster_scale);
    let Some(pixmap) = super::media::rasterize_at(svg, pw, ph) else {
        return false;
    };
    draw_rgba_image(surface, &pixmap, x, y, w, h)
}

/// Draw a rasterized image at `(x, y)`, `w` x `h` layout units. tiny-skia
/// stores premultiplied RGBA; PDF images are straight alpha.
fn draw_rgba_image(
    surface: &mut Surface<'_>,
    pixmap: &super::Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> bool {
    let mut data = pixmap.data().to_vec();
    for px in data.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a != 0 && a != 255 {
            for k in 0..3 {
                px[k] = ((px[k] as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    let image = krilla::image::Image::from_rgba8(data, pixmap.width(), pixmap.height());
    let Some(size) = krilla::geom::Size::from_wh(w, h) else {
        return false;
    };
    // draw_image draws at the current origin, scaled to size.
    surface.push_transform(&krilla::geom::Transform::from_translate(x, y));
    surface.draw_image(image, size);
    surface.pop();
    true
}

/// The text range behind each positioned glyph of one glyph-run item, in
/// visual order: one entry per glyph, the whole cluster's range for each of
/// its glyphs (a ligature or a mark shares its base's range), mapped into the
/// copy index when the layout text differs from it.
fn glyph_text_ranges<'a>(
    clusters: &mut std::iter::Peekable<impl Iterator<Item = parley::Cluster<'a, crate::native::Brush>>>,
    style_index: u16,
    ligatures: &[(usize, std::ops::Range<usize>)],
    run_text: &str,
    t: &PlacedText,
) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    while let Some(cluster) = clusters.peek() {
        let count = cluster.glyphs().count();
        if count == 0 {
            let object = is_object(cluster.text_range(), run_text)
                || (t.paint_text.is_none()
                    && t.math.iter().any(|m| m.layout == cluster.text_range()));
            if object && !ranges.is_empty() {
                break;
            }
            // A glyphless cluster doesn't break a run (parley's rule).
            let _ = clusters.next();
            continue;
        }
        if cluster.style_index() != style_index {
            break;
        }
        let range = cluster.text_range();
        let range = ligatures
            .iter()
            .find(|(start, _)| *start == range.start)
            .map(|(_, merged)| merged.clone())
            .unwrap_or(range);
        // Inline math: the object character stands for the whole TeX source
        // in the index. A paint-only run's clusters already index its
        // painted text.
        let range = if t.paint_text.is_none() { t.index_range(range) } else { range };
        ranges.extend(std::iter::repeat_n(range, count));
        let _ = clusters.next();
    }
    ranges
}

/// Draw one glyph-run item: its glyphs at their laid-out positions, each
/// carrying the text range of the cluster it came from.
#[allow(clippy::too_many_arguments)]
fn draw_glyph_run<'a>(
    surface: &mut Surface<'_>,
    run: &parley::GlyphRun<'a, crate::native::Brush>,
    clusters: &mut std::iter::Peekable<impl Iterator<Item = parley::Cluster<'a, crate::native::Brush>>>,
    ligatures: &[(usize, std::ops::Range<usize>)],
    run_text: &str,
    t: &PlacedText,
    ox: f32,
    oy: f32,
    fonts: &mut std::collections::HashMap<u64, Font>,
) {
    let ranges = glyph_text_ranges(clusters, run.style_index(), ligatures, run_text, t);
    let color = run.style().brush.color;
    let font = run.run().font().clone();
    let size = run.run().font_size();
    let (font_data, id) = font.data.into_raw_parts();
    let pdf_font = fonts
        .entry(id)
        .or_insert_with(|| Font::new(font_data.into(), font.index).unwrap());
    let mut glyphs = Vec::new();
    // krilla positions each glyph at the pen plus its x_offset and then
    // advances the pen by x_advance, so the offset is relative to the pen:
    // zero for an ordinary glyph, only the intra-cluster shift for marks and
    // the parts of a ligature.
    let mut origin_x = None;
    let mut pen = 0.0;
    debug_assert_eq!(ranges.len(), run.positioned_glyphs().count());
    for (glyph, range) in run.positioned_glyphs().zip(ranges) {
        if origin_x.is_none() {
            origin_x = Some(glyph.x);
            pen = glyph.x;
        }
        glyphs.push(KrillaGlyph::new(
            GlyphId::new(glyph.id),
            glyph.advance / size,
            (glyph.x - pen) / size,
            // krilla subtracts y_offset from the origin (PDF's text rise is
            // up-positive) while the layout's y grows down.
            -glyph.y / size,
            0.0,
            range,
            None,
        ));
        pen += glyph.advance;
    }
    let Some(origin_x) = origin_x else {
        return;
    };
    surface.set_fill(pdf_fill(color));
    surface.draw_glyphs(
        Point::from_xy(ox + origin_x, oy),
        &glyphs,
        pdf_font.clone(),
        run_text,
        size,
        false,
    );
}

/// Whether a cluster is an inline box's replacement character.
fn is_object(range: std::ops::Range<usize>, text: &str) -> bool {
    text.get(range).is_some_and(|s| s.starts_with('\u{fffc}'))
}

/// The text behind a ligature belongs to the one glyph that draws it: map the
/// first cluster of every ligature to the range covering all of it, so that
/// glyph maps back to every character it stands for ("fi", lam-alef).
fn ligature_ranges(
    run: &parley::Run<'_, crate::native::Brush>,
) -> Vec<(usize, std::ops::Range<usize>)> {
    let mut out = Vec::new();
    // Open group: its range so far and whether a continuation joined it.
    let mut group: Option<(std::ops::Range<usize>, bool)> = None;
    for cluster in run.clusters() {
        let range = cluster.text_range();
        if cluster.is_ligature_continuation() {
            if let Some((group, merged)) = group.as_mut() {
                group.end = group.end.max(range.end);
                *merged = true;
            }
            continue;
        }
        if let Some((group, merged)) = group.take() {
            if merged {
                out.push((group.start, group));
            }
        }
        group = Some((range, false));
    }
    if let Some((group, merged)) = group {
        if merged {
            out.push((group.start, group));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::Engine;

    fn laid(md: &str) -> (Document, LaidOut) {
        let document = Document::parse(md);
        let laid = Engine::new().layout(&document, 718.0, 1.0, None, &crate::native::Theme::light());
        (document, laid)
    }

    #[test]
    fn a_boundary_item_is_drawn_on_exactly_one_sheet() {
        // Blocks are contiguous: the next sheet starts where this one ends.
        assert!(on_sheet(99.0, 0.0, 100.0, Some(100.0)));
        assert!(!on_sheet(100.0, 0.0, 100.0, Some(100.0)));
        assert!(on_sheet(100.0, 100.0, 200.0, None));
        // Float rounding at the edges still lands on one sheet.
        assert!(on_sheet(-0.4, 0.0, 100.0, Some(100.0)));
        assert!(on_sheet(99.6, 100.0, 200.0, None));
        assert!(!on_sheet(99.6, 0.0, 100.0, Some(100.0)));
    }

    #[test]
    fn every_painted_item_belongs_to_exactly_one_sheet() {
        // The drawn page is chosen by the item's y; a shared boundary must
        // not draw the same item on two sheets (a diagram split across a page
        // break was drawn clipped at the bottom of one sheet and whole at the
        // top of the next).
        let (document, laid) = laid(&"A paragraph of body text.\n\n".repeat(40));
        let sheets = paginate(&document, &laid, 400.0);
        assert!(sheets.len() > 2, "the fixture did not paginate: {}", sheets.len());
        for item in &laid.items {
            let y = match item {
                Placed::Text(t) => t.y,
                Placed::Rect(r) => r.y,
                Placed::Line(l) => l.y1,
                Placed::Image(i) => i.y,
                Placed::IndexOnly(_) => continue,
            };
            let count = sheets
                .iter()
                .enumerate()
                .filter(|(i, s)| {
                    let top = laid.blocks[s.first].y0;
                    let bottom = laid.blocks[s.last - 1].y1;
                    let next = sheets.get(i + 1).map(|p| laid.blocks[p.first].y0);
                    on_sheet(y, top, bottom, next)
                })
                .count();
            assert_eq!(count, 1, "item at {y} is on {count} sheets");
        }
    }

    #[test]
    fn each_cluster_feeds_exactly_one_glyph_run_item() {
        // One shaped run feeds several glyph-run items (split at style
        // changes). Each item's glyph count must equal the ranges it
        // consumed, and no cluster may be left unconsumed: the bug this
        // guards drew the whole run's glyphs in every item.
        let (_doc, laid) = laid("plain **bold** plain *italic* plain `code` end\n");
        let t = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) => Some(t),
                _ => None,
            })
            .unwrap();
        let run_text = &laid.text[t.range.clone()];
        let mut items_seen = 0;
        for line in t.layout.lines() {
            let items: Vec<_> = line.items().collect();
            let mut next = 0;
            for run in line.runs() {
                let key = run.text_range();
                let ligatures = ligature_ranges(&run);
                let mut clusters = run.visual_clusters().peekable();
                while let Some(item) = items.get(next) {
                    match item {
                        parley::PositionedLayoutItem::GlyphRun(g)
                            if g.run().text_range() == key =>
                        {
                            let ranges =
                                glyph_text_ranges(&mut clusters, g.style_index(), &ligatures, run_text, t);
                            assert_eq!(ranges.len(), g.positioned_glyphs().count());
                            items_seen += 1;
                            next += 1;
                        }
                        parley::PositionedLayoutItem::InlineBox(_) => next += 1,
                        _ => break,
                    }
                }
                assert_eq!(clusters.count(), 0, "clusters left unconsumed in {key:?}");
            }
        }
        assert!(items_seen > 1, "the fixture did not split the run: {items_seen}");
    }

    #[test]
    fn a_ligature_glyph_maps_to_every_character_it_stands_for() {
        // "fi" shapes as one glyph: its text range must cover both
        // characters, or copying the PDF's text loses one of them
        // ("five" -> "fve", Kurdish lam-alef -> alef).
        let (_doc, laid) = laid("five office\n");
        let t = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) => Some(t),
                _ => None,
            })
            .unwrap();
        let mut checked = 0;
        for line in t.layout.lines() {
            for run in line.runs() {
                for (start, merged) in ligature_ranges(&run) {
                    assert_eq!(merged.start, start);
                    assert!(merged.end > start + 1, "ligature covers one char: {merged:?}");
                    checked += 1;
                }
            }
        }
        assert!(checked > 0, "no ligature shaped");
    }

    #[test]
    fn inline_math_is_an_image_in_the_pdf() {
        let document = Document::parse("a $x^2 + y$ b\n");
        let theme = crate::native::Theme::light();
        let pdf = print_pdf(&document, PAPER_A4, None, &theme);
        let laid = Engine::new().layout(&document, 718.0, 1.0, None, &theme);
        let m = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Text(t) => t.math.first(),
                _ => None,
            })
            .expect("inline math was laid out");
        // The box draws at the print stylesheet's size, like display math.
        let want = print_raster_size(
            m.width * PRINT_FONT_PX / BODY,
            m.height * PRINT_FONT_PX / BODY,
            PRINT_RASTER_SCALE,
        );
        let dims = image_xobject_dims(&pdf);
        assert!(dims.contains(&want), "no {want:?} XObject in {dims:?}");
    }

    #[test]
    fn print_output_follows_the_document() {
        // Beside the document when its folder exists...
        let dir = std::env::temp_dir();
        let base = dir.to_string_lossy().into_owned();
        assert_eq!(output_path(Some(&base), "notes.md"), dir.join("notes.pdf"));
        // ...the temp directory otherwise (no folder, or a file as base).
        assert_eq!(output_path(None, "notes.md"), std::env::temp_dir().join("mdview.pdf"));
        let file = dir.join("notes.md");
        assert_eq!(
            output_path(Some(&file.to_string_lossy()), "notes.md"),
            std::env::temp_dir().join("mdview.pdf")
        );
    }

    #[test]
    fn pdf_media_is_rasterized_at_print_resolution() {
        // A 100 x 50 CSS px box rasterizes at 3x...
        assert_eq!(print_raster_size(100.0, 50.0, PRINT_RASTER_SCALE), (300, 150));
        // ...a whole-document budget lowers the scale...
        assert_eq!(print_raster_size(100.0, 50.0, 2.0), (200, 100));
        // ...and a very tall image is capped per image, lowering it further.
        let (w, h) = print_raster_size(700.0, 100_000.0, PRINT_RASTER_SCALE);
        assert!(
            w as f32 * h as f32 <= PRINT_RASTER_MAX_PIXELS * 1.01,
            "{w}x{h} exceeds the budget"
        );
        assert!(h < 300_000, "the scale was not lowered: {w}x{h}");
        // Degenerate boxes still get a pixel.
        assert_eq!(print_raster_size(0.0, 0.0, PRINT_RASTER_SCALE), (3, 3));
    }

    /// The `/Width`/`/Height` of every image XObject in a PDF, read from the
    /// (never compressed) object dictionaries.
    fn image_xobject_dims(pdf: &[u8]) -> Vec<(u32, u32)> {
        let hay = String::from_utf8_lossy(pdf);
        let mut dims = Vec::new();
        for (i, _) in hay.match_indices("/Subtype/Image") {
            let start = hay[..i].rfind("obj").map(|o| o + 3).unwrap_or(0);
            // The PDF holds binary streams: never slice inside a char.
            let mut end = (i + 600).min(hay.len());
            while end > start && !hay.is_char_boundary(end) {
                end -= 1;
            }
            let dict = &hay[start..end];
            let num = |key: &str| {
                dict.split(key)
                    .nth(1)
                    .and_then(|v| v.trim_start().split(|c: char| !c.is_ascii_digit()).next())
                    .and_then(|v| v.parse::<u32>().ok())
            };
            if let (Some(w), Some(h)) = (num("/Width"), num("/Height")) {
                dims.push((w, h));
            }
        }
        dims
    }

    #[test]
    fn the_pdf_embeds_media_at_3x_on_an_a4_page() {
        let document = Document::parse("$$\\frac{a}{b}$$\n");
        let theme = crate::native::Theme::light();
        let (_, side, _) = print_margins();
        let mut engine = Engine::new();
        let laid = engine.layout(&document, PAPER_A4.0 - side * 2.0, 1.0, None, &theme);
        let img = laid
            .items
            .iter()
            .find_map(|i| match i {
                Placed::Image(img) => Some(img),
                _ => None,
            })
            .expect("math image");
        let pdf = print_pdf(&document, PAPER_A4, None, &theme);
        // The image is drawn at the print stylesheet's 11pt, so its raster
        // covers the printed size, not the screen size.
        let printed = (img.w * PRINT_FONT_PX / BODY, img.h * PRINT_FONT_PX / BODY);
        let want = print_raster_size(printed.0, printed.1, PRINT_RASTER_SCALE);
        let dims = image_xobject_dims(&pdf);
        assert!(dims.contains(&want), "no {want:?} XObject in {dims:?}");
        // The page is A4 in points (595.28 x 841.89), not CSS px written as
        // points (793.7 x 1122.5, which would be 280 x 396 mm).
        let hay = String::from_utf8_lossy(&pdf);
        let box_text = hay.split("/MediaBox").nth(1).expect("MediaBox");
        let nums: Vec<f32> = box_text
            .split(|c: char| c.is_whitespace() || c == '[' || c == ']')
            .filter_map(|t| t.parse::<f32>().ok())
            .take(4)
            .collect();
        assert_eq!(nums.len(), 4, "{box_text}");
        assert!(
            (nums[2] - 595.28).abs() < 0.5 && (nums[3] - 841.89).abs() < 0.5,
            "MediaBox is not A4: {nums:?}"
        );
    }

    #[test]
    fn a_media_placeholder_draws_something() {
        // The PDF fallback for an unrasterizable image is only reachable on
        // allocation failure, but it must draw (a silent hole would look like
        // empty space): a page with it holds more than an empty page.
        let empty = {
            let mut pdf = PdfDocument::new();
            let mut page = pdf.start_page_with(PageSettings::from_wh(100.0, 100.0).unwrap());
            page.surface().finish();
            page.finish();
            pdf.finish().unwrap()
        };
        let with_box = {
            let mut pdf = PdfDocument::new();
            let mut page = pdf.start_page_with(PageSettings::from_wh(100.0, 100.0).unwrap());
            let mut surface = page.surface();
            media_placeholder(&mut surface, 10.0, 10.0, 50.0, 20.0);
            surface.finish();
            page.finish();
            pdf.finish().unwrap()
        };
        assert!(with_box.len() > empty.len(), "the placeholder drew nothing");
    }

    /// PDF fixture for tools/compare-pdf-parity.js: writes the native PDF of
    /// MDVIEW_FIXTURE_MD to MDVIEW_FIXTURE_OUT (optionally themed).
    #[test]
    #[ignore = "PDF fixture for tools/compare-pdf-parity.js"]
    fn pdf_fixture() {
        let md_path = std::env::var("MDVIEW_FIXTURE_MD").expect("MDVIEW_FIXTURE_MD");
        let out = std::env::var("MDVIEW_FIXTURE_OUT").expect("MDVIEW_FIXTURE_OUT");
        let md = std::fs::read_to_string(&md_path).unwrap();
        let base = std::path::Path::new(&md_path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned());
        if let Some(base) = &base {
            crate::grant_open_root(base);
        }
        let theme = match std::env::var("MDVIEW_FIXTURE_THEME").as_deref() {
            Ok("dark") => crate::native::Theme::dark(),
            _ => crate::native::Theme::light(),
        };
        let pdf = print_pdf(&Document::parse(&md), PAPER_A4, base.as_deref(), &theme);
        std::fs::write(&out, pdf).unwrap();
    }

    #[test]
    fn a_document_prints_as_a_pdf() {
        let document = Document::parse(
            "# Title\n\nA paragraph with **bold** and `code`.\n\n```\nfn main() {}\n```\n\n> quote\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        );
        let pdf = print_pdf(&document, PAPER_A4, None, &crate::native::Theme::light());
        assert!(pdf.starts_with(b"%PDF-"), "not a PDF");
        assert!(pdf.ends_with(b"%%EOF\n") || pdf.ends_with(b"%%EOF"), "no EOF marker");
        assert!(pdf.len() > 1000, "suspiciously small: {}", pdf.len());
    }

    #[test]
    fn images_reach_the_pdf() {
        let dir = std::env::temp_dir().join(format!("mdview-print-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut png = tiny_skia::Pixmap::new(40, 20).unwrap();
        png.fill(tiny_skia::Color::from_rgba8(200, 30, 30, 255));
        png.save_png(dir.join("pic.png")).unwrap();
        crate::grant_open_root(dir.to_str().unwrap());
        let base = dir.to_str().unwrap();
        let document = Document::parse("before\n\n![alt](pic.png)\n\nafter\n");
        let pdf = print_pdf(&document, PAPER_A4, Some(base), &crate::native::Theme::light());
        let hay = String::from_utf8_lossy(&pdf);
        assert!(hay.contains("/Image"), "the image XObject is missing");
        // The same document without a resolvable image is smaller.
        let plain = print_pdf(&Document::parse("before\n\nafter\n"), PAPER_A4, Some(base), &crate::native::Theme::light());
        assert!(pdf.len() > plain.len(), "{} vs {}", pdf.len(), plain.len());
    }

    #[test]
    fn pages_cover_every_block_once_in_order() {
        let md = std::fs::read_to_string("docs/demo/field-notes.md")
            .unwrap_or_else(|_| "# Title\n\nA paragraph.\n\n```\ncode\n```\n\n> quote\n".to_string());
        let (document, laid) = laid(&md);
        let page_height = 600.0;
        let pages = paginate(&document, &laid, page_height);
        assert!(!pages.is_empty());
        assert_eq!(pages[0].first, 0);
        assert_eq!(pages.last().unwrap().last, laid.blocks.len());
        for pair in pages.windows(2) {
            assert_eq!(pair[0].last, pair[1].first, "pages must tile the blocks");
        }
        // Every page but an overflowing single block fits.
        for page in &pages {
            let h = laid.blocks[page.last - 1].y1 - laid.blocks[page.first].y0;
            assert!(
                h <= page_height + 0.5 || page.last - page.first == 1,
                "page {:?} is {h} tall",
                page
            );
        }
    }

    #[test]
    fn a_tall_block_gets_its_own_page() {
        let md = "short\n\n```\n```\n\nshort after\n";
        let (document, laid) = laid(md);
        // A page height smaller than any block: every page holds one block.
        let pages = paginate(&document, &laid, 1.0);
        assert_eq!(pages.len(), laid.blocks.len());
        for (i, page) in pages.iter().enumerate() {
            assert_eq!(page.blocks(), i..i + 1);
        }
    }

    #[test]
    fn a_heading_never_ends_a_page() {
        // Enough filler to fill a sheet, then a heading that would land at its
        // bottom, then the section it introduces.
        let filler = "filler paragraph text\n\n".repeat(6);
        let md = format!("{filler}# Section\n\nsection body\n\n{filler}");
        let (document, laid) = laid(&md);
        let heading = document
            .blocks
            .iter()
            .position(|b| matches!(b, Block::Heading(_)))
            .unwrap();
        // Pick a page height that cuts just below the heading's start.
        let heading_top = laid.blocks[heading].y0 - laid.blocks[0].y0;
        let pages = paginate(&document, &laid, heading_top + 2.0);
        for page in &pages {
            let last = page.last - 1;
            assert!(
                !matches!(document.blocks[last], Block::Heading(_)),
                "page {:?} ends with a heading",
                page
            );
        }
    }
}


