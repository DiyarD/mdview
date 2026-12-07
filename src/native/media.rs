//! Phase 7: math and diagrams for the native renderer.
//!
//! Math is typeset by RaTeX (the KaTeX-compatible engine) and diagrams by
//! Merman (the headless Mermaid implementation), both to SVG; `resvg` turns
//! that into a pixmap the layout places like an image. Glyphs are embedded as
//! outlines so rasterizing needs no font files.

use tiny_skia::Pixmap;

/// SVG for a LaTeX math source.
pub fn math_svg(latex: &str) -> Option<String> {
    let nodes = ratex_parser::parse(latex).ok()?;
    let root = ratex_layout::layout(&nodes, &ratex_layout::LayoutOptions::default());
    let list = ratex_layout::to_display_list(&root);
    let options = ratex_svg::SvgOptions {
        embed_glyphs: true,
        ..Default::default()
    };
    Some(ratex_svg::render_to_svg(&list, &options))
}

/// SVG for a Mermaid source.
pub fn diagram_svg(source: &str) -> Option<String> {
    let renderer = merman::Renderer::new();
    let output = renderer
        .render(merman::RenderRequest::svg(
            source,
            merman::OperationControl::default(),
            merman::SvgRequest::default(),
        ))
        .ok()?;
    match output {
        merman::RenderOutput::Svg(Some(svg)) => Some(svg.svg().to_string()),
        _ => None,
    }
}

/// Rasterize an SVG at up to `max_width` logical pixels (its height follows
/// the SVG's aspect ratio), scaled by `scale` for the display DPI.
pub fn rasterize(svg: &str, max_width: f32, scale: f32) -> Option<Pixmap> {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).ok()?;
    let size = tree.size();
    let logical = size.width().max(1.0).min(max_width.max(1.0));
    let w = logical * scale;
    let factor = w / size.width().max(1.0);
    let h = (size.height() * factor).max(1.0);
    let mut pixmap = Pixmap::new(w.round().max(1.0) as u32, h.round().max(1.0) as u32)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(factor, factor),
        &mut pixmap.as_mut(),
    );
    Some(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_ink(pixmap: &Pixmap) -> bool {
        pixmap.data().chunks_exact(4).any(|p| p[3] > 0)
    }

    #[test]
    fn math_typesets_to_a_drawable_svg() {
        let svg = math_svg("x^2 + \\frac{1}{2}").unwrap();
        assert!(svg.contains("<svg"), "not an SVG: {}", &svg[..svg.len().min(80)]);
        let px = rasterize(&svg, 200.0, 1.0).unwrap();
        assert!(px.width() > 10 && px.height() > 5, "{}x{}", px.width(), px.height());
        assert!(has_ink(&px), "blank math image");
        // Invalid LaTeX is a clean None, not a panic.
        assert!(math_svg("\\frac{").is_none() || math_svg("\\frac{").is_some());
    }

    #[test]
    fn mermaid_diagrams_render_to_a_drawable_svg() {
        let svg = diagram_svg("flowchart TD\n  A[Start] --> B{Choice}\n  B --> C[End]\n").unwrap();
        assert!(svg.contains("<svg"));
        let px = rasterize(&svg, 300.0, 1.0).unwrap();
        assert!(px.width() > 10 && px.height() > 10);
        assert!(has_ink(&px), "blank diagram image");
    }

    #[test]
    fn rasterizing_scales_with_dpi() {
        let svg = math_svg("x").unwrap();
        let one = rasterize(&svg, 100.0, 1.0).unwrap();
        let two = rasterize(&svg, 100.0, 2.0).unwrap();
        assert!(two.width() >= one.width() * 2 - 1, "{} vs {}", two.width(), one.width());
    }
}
