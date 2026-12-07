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

/// A4 in CSS pixels (96 dpi): 210 x 297 mm.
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

use super::{Engine, Placed, PlacedText, Theme, PAGE_MAX_WIDTH, PAGE_PAD_X};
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

/// Raster size for a laid-out `w` x `h` media box: [`PRINT_RASTER_SCALE`],
/// reduced when the result would exceed [`PRINT_RASTER_MAX_PIXELS`].
fn print_raster_size(w: f32, h: f32) -> (u32, u32) {
    let (w, h) = (w.max(1.0), h.max(1.0));
    let scale = PRINT_RASTER_SCALE.min((PRINT_RASTER_MAX_PIXELS / (w * h)).sqrt());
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

/// A printable PDF of the document: laid out at the paper's content width,
/// paginated by `paginate`, and drawn sheet by sheet - text glyph runs, rules,
/// table frames and lines, and images (media rasterized at print resolution,
/// see [`print_raster_size`]).
pub fn print_pdf(
    document: &Document,
    paper: (f32, f32),
    base: Option<&str>,
    theme: &Theme,
) -> Vec<u8> {
    let (top, side, bottom) = print_margins();
    let content_w = paper.0 - side * 2.0;
    let mut engine = Engine::new();
    let laid = engine.layout(document, content_w, 1.0, base, theme);
    let pages = paginate(document, &laid, paper.1 - top - bottom);
    // Left edge of the reading column inside the layout: the centred page
    // plus its padding, the same box `NativeView::layout` builds.
    let page_w = PAGE_MAX_WIDTH.min(content_w);
    let column_x = ((content_w - page_w) / 2.0).max(0.0) + PAGE_PAD_X;

    let mut pdf = PdfDocument::new();
    let mut fonts: std::collections::HashMap<u64, Font> = std::collections::HashMap::new();
    for sheet in &pages {
        let page_top = laid.blocks[sheet.first].y0;
        let page_bottom = laid.blocks[sheet.last - 1].y1;
        let on_page = |y: f32| y >= page_top - 0.5 && y <= page_bottom + 0.5;
        let mut page = pdf.start_page_with(PageSettings::from_wh(paper.0, paper.1).unwrap());
        let mut surface = page.surface();
        for item in &laid.items {
            match item {
                Placed::Text(t) if on_page(t.y) => {
                    draw_text(&mut surface, t, page_top, top, side, column_x, &mut fonts, &laid.text);
                }
                Placed::Rect(r) if on_page(r.y) => {
                    let mut pb = krilla::geom::PathBuilder::new();
                    let (x, y) = (r.x - column_x + side, r.y - page_top + top);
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
                    let (x1, y) = (l.x1 - column_x + side, l.y1 - page_top + top);
                    let (x2, w) = (l.x2 - column_x + side, l.width.max(1.0));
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
                    // SVGs rasterize here too: the PDF is a static consumer,
                    // so every media block on the page needs its pixels - at
                    // print resolution, and without touching the screen's
                    // raster cache.
                    let resolved;
                    let pixmap = match &img.data {
                        super::ImageData::Pixels(p) => p,
                        super::ImageData::Svg(svg) => {
                            let (pw, ph) = print_raster_size(img.w, img.h);
                            let Some(p) = super::media::rasterize_at(svg, pw, ph) else {
                                media_placeholder(
                                    &mut surface,
                                    img.x - column_x + side,
                                    img.y - page_top + top,
                                    img.w,
                                    img.h,
                                );
                                continue;
                            };
                            resolved = p;
                            &resolved
                        }
                    };
                    // tiny-skia stores premultiplied RGBA; PDF images are
                    // straight alpha.
                    let mut data = pixmap.data().to_vec();
                    for px in data.chunks_exact_mut(4) {
                        let a = px[3] as u32;
                        if a != 0 && a != 255 {
                            for k in 0..3 {
                                px[k] = ((px[k] as u32 * 255 + a / 2) / a).min(255) as u8;
                            }
                        }
                    }
                    let image = krilla::image::Image::from_rgba8(
                        data,
                        pixmap.width(),
                        pixmap.height(),
                    );
                    let Some(size) = krilla::geom::Size::from_wh(img.w, img.h) else {
                        continue;
                    };
                    let (x, y) = (img.x - column_x + side, img.y - page_top + top);
                    // draw_image draws at the current origin, scaled to size.
                    surface.push_transform(&krilla::geom::Transform::from_translate(x, y));
                    surface.draw_image(image, size);
                    surface.pop();
                }
                _ => {}
            }
        }
        surface.finish();
        page.finish();
    }
    pdf.finish().unwrap_or_default()
}

/// Draw one text run's glyphs at their laid-out positions.
#[allow(clippy::too_many_arguments)]
fn draw_text(
    surface: &mut Surface<'_>,
    t: &PlacedText,
    page_top: f32,
    top: f32,
    side: f32,
    column_x: f32,
    fonts: &mut std::collections::HashMap<u64, Font>,
    text: &str,
) {
    let run_text = &text[t.range.clone()];
    for line in t.layout.lines() {
        let baseline = t.y + line.metrics().baseline - page_top + top;
        let mut run_offset = line.metrics().offset + line.metrics().inline_min_coord;
        for item in line.items() {
            let parley::PositionedLayoutItem::GlyphRun(run) = item else {
                continue;
            };
            let color = run.style().brush.color;
            let font = run.run().font().clone();
            let size = run.run().font_size();
            let (font_data, id) = font.data.into_raw_parts();
            let pdf_font = fonts
                .entry(id)
                .or_insert_with(|| Font::new(font_data.into(), font.index).unwrap());
            let mut glyphs = Vec::new();
            let mut pen = run_offset;
            for cluster in run.run().visual_clusters() {
                for glyph in cluster.glyphs() {
                    glyphs.push(KrillaGlyph::new(
                        GlyphId::new(glyph.id as u32),
                        glyph.advance / size,
                        (pen - run_offset + glyph.x) / size,
                        glyph.y / size,
                        0.0,
                        cluster.text_range(),
                        None,
                    ));
                }
                pen += cluster.advance();
            }
            let x = t.x + run_offset - column_x + side;
            surface.set_fill(pdf_fill(color));
            surface.draw_glyphs(
                Point::from_xy(x, baseline),
                &glyphs,
                pdf_font.clone(),
                run_text,
                size,
                false,
            );
            run_offset += run.advance();
        }
    }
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
        // The PDF keeps the layout's CSS px geometry but must not print a
        // 96 dpi screenshot: a 100 x 50 box rasterizes at 3x.
        assert_eq!(print_raster_size(100.0, 50.0), (300, 150));
        // A very tall image is capped by the pixel budget, lowering its scale.
        let (w, h) = print_raster_size(700.0, 100_000.0);
        assert!(
            w as f32 * h as f32 <= PRINT_RASTER_MAX_PIXELS * 1.01,
            "{w}x{h} exceeds the budget"
        );
        assert!(h < 300_000, "the scale was not lowered: {w}x{h}");
        // Degenerate boxes still get a pixel.
        assert_eq!(print_raster_size(0.0, 0.0), (3, 3));
    }

    #[test]
    fn math_reaches_the_pdf_as_an_image() {
        let document = Document::parse("inline $x^2$ and\n\n$$\\frac{a}{b}$$\n");
        let pdf = print_pdf(&document, PAPER_A4, None, &crate::native::Theme::light());
        let hay = String::from_utf8_lossy(&pdf);
        assert!(hay.contains("/Image"), "the math XObject is missing");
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
