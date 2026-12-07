//! Phase 7: math and diagrams for the native renderer.
//!
//! Math is typeset by RaTeX (the KaTeX-compatible engine) and diagrams by
//! Merman (the headless Mermaid implementation), both to SVG; `resvg` turns
//! that into a pixmap the layout places like an image. Glyphs are embedded as
//! outlines so rasterizing needs no font files.

use tiny_skia::Pixmap;

/// SVG for a LaTeX math source, set at `font_size` CSS pixels per em in
/// `color`. RaTeX measures in the same em the browser gives KaTeX (1.21em of
/// the inherited font size), so callers pass the CSS size; rasterizing at a
/// DPI scale happens later, in [`rasterize`].
pub fn math_svg(latex: &str, font_size: f32, color: [u8; 3]) -> Option<String> {
    let nodes = ratex_parser::parse(latex).ok()?;
    let options = ratex_layout::LayoutOptions {
        color: ratex_types::Color::new(
            color[0] as f32 / 255.0,
            color[1] as f32 / 255.0,
            color[2] as f32 / 255.0,
            1.0,
        ),
        ..Default::default()
    };
    let root = ratex_layout::layout(&nodes, &options);
    let list = ratex_layout::to_display_list(&root);
    let svg = ratex_svg::SvgOptions {
        font_size: font_size as f64,
        // KaTeX has no padding around its box; the line box is the formula.
        padding: 0.0,
        embed_glyphs: true,
        ..Default::default()
    };
    Some(ratex_svg::render_to_svg(&list, &svg))
}

/// SVG for a Mermaid source, rendered headless by Merman.
///
/// Labels are emitted as SVG text, not `<foreignObject>` HTML: the rasterizer
/// is resvg, which has no HTML layout, and Mermaid's own text-label mode is
/// the canonical headless rendering.
pub fn diagram_svg(source: &str) -> Option<String> {
    let config = merman::SourcePresentationConfig::from_value(serde_json::json!({
        "htmlLabels": false,
    }));
    let engine = merman::MermaidEngine::new().with_site_config(config);
    let renderer = merman::Renderer::new().with_presentation_engine(engine);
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

/// System fonts for SVG text (diagram labels), loaded once: resvg's default
/// font database is empty and text would silently vanish without them.
fn fontdb() -> std::sync::Arc<resvg::usvg::fontdb::Database> {
    static DB: std::sync::OnceLock<std::sync::Arc<resvg::usvg::fontdb::Database>> =
        std::sync::OnceLock::new();
    DB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        std::sync::Arc::new(db)
    })
    .clone()
}

/// Rasterize an SVG at up to `max_width` logical pixels (its height follows
/// the SVG's aspect ratio), scaled by `scale` for the display DPI.
pub fn rasterize(svg: &str, max_width: f32, scale: f32) -> Option<Pixmap> {
    let options = resvg::usvg::Options {
        fontdb: fontdb(),
        // RaTeX writes its box in points (the SVG height is `47.608pt` for a
        // 47.608 CSS-pixel formula), so 1pt must map to 1px, not 96/72.
        dpi: 72.0,
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_str(svg, &options).ok()?;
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
        let svg = math_svg("x^2 + \\frac{1}{2}", 19.965, [34, 28, 22]).unwrap();
        assert!(svg.contains("<svg"), "not an SVG: {}", &svg[..svg.len().min(80)]);
        let px = rasterize(&svg, 400.0, 1.0).unwrap();
        assert!(px.width() > 10 && px.height() > 5, "{}x{}", px.width(), px.height());
        assert!(has_ink(&px), "blank math image");
        // A fraction is taller than a bare symbol at the same size.
        let tall = rasterize(&math_svg("\\frac{a}{b}", 19.965, [0, 0, 0]).unwrap(), 400.0, 1.0).unwrap();
        let short = rasterize(&math_svg("x", 19.965, [0, 0, 0]).unwrap(), 400.0, 1.0).unwrap();
        assert!(tall.height() > short.height(), "{} vs {}", tall.height(), short.height());
        // Invalid LaTeX is a clean None, not a panic.
        assert!(math_svg("\\frac{", 19.965, [0, 0, 0]).is_none());
    }

    #[test]
    fn mermaid_diagrams_render_to_a_drawable_svg() {
        let svg = diagram_svg("flowchart TD\n  A[Start] --> B{Choice}\n  B --> C[End]\n").unwrap();
        assert!(svg.contains("<svg"));
        // Labels must be real text, not <foreignObject> HTML that resvg drops.
        assert!(!svg.contains("foreignObject"), "HTML labels cannot rasterize");
        let px = rasterize(&svg, 600.0, 1.0).unwrap();
        assert!(px.width() > 10 && px.height() > 10);
        assert!(has_ink(&px), "blank diagram image");
        // Garbage is a clean None, not a panic.
        assert!(diagram_svg("this is not mermaid").is_none());
    }

    #[test]
    fn svg_text_paints_with_system_fonts() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="24"><text x="2" y="18" font-size="16" font-family="Arial">Hello</text></svg>"#;
        let px = rasterize(svg, 200.0, 1.0).unwrap();
        assert!(has_ink(&px), "text did not paint: the font database is empty");
    }

    #[test]
    fn rasterizing_scales_with_dpi() {
        let svg = math_svg("x", 19.965, [0, 0, 0]).unwrap();
        let one = rasterize(&svg, 100.0, 1.0).unwrap();
        let two = rasterize(&svg, 100.0, 2.0).unwrap();
        assert!(two.width() >= one.width() * 2 - 1, "{} vs {}", two.width(), one.width());
    }
}
