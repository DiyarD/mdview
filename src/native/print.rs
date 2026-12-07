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
/// US Letter in CSS pixels (96 dpi).
pub const PAPER_LETTER: (f32, f32) = (816.0, 1056.0);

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
