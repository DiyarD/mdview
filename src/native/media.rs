//! Phase 7: math and diagrams for the native renderer.
//!
//! Math is typeset by RaTeX (the KaTeX-compatible engine) and diagrams by
//! Merman (the headless Mermaid implementation), both to SVG; `resvg` turns
//! that into a pixmap the layout places like an image. Glyphs are embedded as
//! outlines so rasterizing needs no font files.

use tiny_skia::Pixmap;

/// Rendered SVG text, shared across layouts: the same formula or diagram is
/// re-rendered on every resize, theme change and tab switch, and Merman's
/// layout is the expensive part. The key is everything the output depends
/// on: kind, source, font size, ink colour and (for math) TeX math style.
type SvgKey = (u8, String, u32, [u8; 3], u8);

/// A rendered media SVG with its logical size. Size and text are cached
/// together: layout needs the size of every math/diagram block, and parsing
/// the SVG again on every relayout was the remaining resize cost.
#[derive(Clone)]
pub struct MediaSvg {
    pub svg: String,
    pub size: (f32, f32),
    /// Distance from the box's top edge to its baseline, in logical px: a
    /// formula's height above the baseline (its depth is the rest), and the
    /// full height for a diagram, whose bottom edge sits on the baseline.
    pub baseline: f32,
}

static SVG_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<SvgKey, MediaSvg>>> =
    std::sync::OnceLock::new();

/// Bound on retained SVG bytes; over it the cache is cleared wholesale, the
/// same simple policy as the raster cache.
const SVG_CACHE_BYTES: usize = 8 * 1024 * 1024;

fn svg_cache() -> std::sync::MutexGuard<'static, std::collections::HashMap<SvgKey, MediaSvg>> {
    SVG_CACHE
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn cached_svg(key: &SvgKey) -> Option<MediaSvg> {
    svg_cache().get(key).cloned()
}

fn store_svg(key: SvgKey, svg: String, baseline: Option<f32>) -> Option<MediaSvg> {
    let size = svg_size(&svg)?;
    // No explicit baseline: the box's bottom edge sits on the text baseline.
    let baseline = baseline.unwrap_or(size.1);
    let media = MediaSvg { svg, size, baseline };
    let mut cache = svg_cache();
    let bytes: usize = cache.values().map(|m| m.svg.len()).sum();
    if bytes + media.svg.len() > SVG_CACHE_BYTES {
        cache.clear();
    }
    cache.insert(key, media.clone());
    Some(media)
}

/// LaTeX math set at `font_size` CSS pixels per em in `color`, with its
/// logical size. RaTeX measures in the same em the browser gives KaTeX
/// (1.21em of the inherited font size), so callers pass the CSS size;
/// rasterizing at a DPI scale happens later, in [`cached_raster`]/
/// [`rasterize_at`]. `style` is TeX's math style: inline math is `Text`
/// (KaTeX sets `$...$` in text style), a display block is `Display`.
/// Whether a formula that [`math_media`] could not render is KaTeX's
/// "undefined control sequence" case. KaTeX does not throw for an unknown
/// command: it renders the source in red inside a normal `.katex` box (a
/// ColorError) - 1.21em text on a 1.2 line box, inside `.katex-display`'s
/// 1em margins for display math. Every other parse error throws, and the
/// page inserts a bare `.katex-error` span at the inherited font instead.
pub fn math_error_is_undefined(latex: &str) -> bool {
    matches!(
        ratex_parser::parse(latex),
        Err(e) if e.message.starts_with("Undefined control sequence")
    )
}

pub fn math_media(
    latex: &str,
    font_size: f32,
    color: [u8; 3],
    style: ratex_types::MathStyle,
) -> Option<MediaSvg> {
    let key = (
        0u8,
        latex.to_string(),
        font_size.to_bits(),
        color,
        style as u8,
    );
    if let Some(media) = cached_svg(&key) {
        return Some(media);
    }
    let nodes = ratex_parser::parse(latex).ok()?;
    let options = ratex_layout::LayoutOptions {
        style,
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
    let svg = relabel_root_units(&ratex_svg::render_to_svg(&list, &svg));
    // The SVG's top is the formula's top; the baseline is one height below it
    // (the depth hangs under the baseline).
    let baseline = (list.height * font_size as f64) as f32;
    store_svg(key, svg, Some(baseline))
}

/// RaTeX's SVG root labels its box `pt` although the numbers are CSS pixels
/// (`font_size` is documented as user units per em, i.e. pixels at DPR 1).
/// Relabel exactly the root width/height as `px`: a 96 dpi rasterizer would
/// otherwise scale the formula by 96/72.
fn relabel_root_units(svg: &str) -> String {
    let Some(end) = svg.find('>') else {
        return svg.to_string();
    };
    let (tag, rest) = svg.split_at(end);
    let mut tag = tag.to_string();
    for attr in ["width=\"", "height=\""] {
        let Some(at) = tag.find(attr) else { continue };
        let from = at + attr.len();
        let Some(len) = tag[from..].find("pt\"") else { continue };
        let to = from + len;
        tag.replace_range(to..to + 2, "px");
    }
    tag + rest
}

/// SVG for a Mermaid source, rendered headless by Merman.
///
/// Labels are emitted as SVG text, not `<foreignObject>` HTML: the rasterizer
/// is resvg, which has no HTML layout, and Mermaid's own text-label mode is
/// the canonical headless rendering.
pub fn diagram_media(source: &str) -> Option<MediaSvg> {
    let key = (1u8, source.to_string(), 0, [0u8; 3], 0);
    if let Some(media) = cached_svg(&key) {
        return Some(media);
    }
    let config = merman::SourcePresentationConfig::from_value(serde_json::json!({
        "htmlLabels": false,
        // Mermaid's own typography defaults (theme base), so labels are
        // measured and painted at the size the WebView uses.
        "themeVariables": {
            "fontSize": "16px",
            "fontFamily": "trebuchet ms, verdana, arial, sans-serif",
        },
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
        merman::RenderOutput::Svg(Some(svg)) => store_svg(key, svg.svg().to_string(), None),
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

fn options() -> resvg::usvg::Options<'static> {
    resvg::usvg::Options {
        fontdb: fontdb(),
        ..Default::default()
    }
}

/// Logical size of an SVG in CSS pixels, without rasterizing it.
fn svg_size(svg: &str) -> Option<(f32, f32)> {
    let tree = resvg::usvg::Tree::from_str(svg, &options()).ok()?;
    let size = tree.size();
    Some((size.width(), size.height()))
}

/// Rasterized SVGs, shared across layouts. A window re-lays out on every
/// resize, theme change and tab switch; without this every media block would
/// be rasterized again each time, even when nothing visible changed.
///
/// The retained bytes are bounded by [`RASTER_CACHE_BYTES`], not by what is
/// on screen: the cache keeps recently rasterized media from other tabs and
/// scroll positions too. Eviction is FIFO, which is enough for a cache whose
/// entries are cheap to re-render deterministically. One deliberate exception:
/// an image larger than the whole budget is kept as the only entry (see
/// [`RasterCache::insert_with_budget`]), so the bound is "the budget, or one
/// image that exceeds it alone".
#[derive(Default)]
struct RasterCache {
    map: std::collections::HashMap<(u64, u32, u32), std::sync::Arc<Pixmap>>,
    order: std::collections::VecDeque<(u64, u32, u32)>,
    bytes: usize,
}

impl RasterCache {
    fn get(&self, key: &(u64, u32, u32)) -> Option<std::sync::Arc<Pixmap>> {
        self.map.get(key).cloned()
    }

    /// Store one entry, evicting oldest entries until it fits. An image
    /// larger than the whole budget is kept as the only entry: it cannot
    /// share the cache, but dropping it would re-rasterize it every frame.
    fn insert_with_budget(&mut self, key: (u64, u32, u32), pixmap: std::sync::Arc<Pixmap>, budget: usize) {
        let size = pixmap.width() as usize * pixmap.height() as usize * 4;
        if size > budget {
            self.map.clear();
            self.order.clear();
            self.bytes = size;
            self.order.push_back(key);
            self.map.insert(key, pixmap);
            return;
        }
        while self.bytes + size > budget {
            let Some(old) = self.order.pop_front() else { break };
            if let Some(dropped) = self.map.remove(&old) {
                self.bytes -= dropped.width() as usize * dropped.height() as usize * 4;
            }
        }
        if let Some(previous) = self.map.insert(key, pixmap) {
            self.bytes -= previous.width() as usize * previous.height() as usize * 4;
        } else {
            self.order.push_back(key);
        }
        self.bytes += size;
    }
}

// Rasterizations performed on this thread, for tests that distinguish
// layout (must not rasterize) from paint (must).
#[cfg(test)]
thread_local! {
    pub static RASTERIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

static RASTER_CACHE: std::sync::OnceLock<std::sync::Mutex<RasterCache>> = std::sync::OnceLock::new();

/// Bound on retained rasterized SVG bytes.
const RASTER_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// Rasterize `svg` at exactly `width` x `height` physical pixels, memoized.
/// Returns `None` for an unparsable SVG or an impossible size.
pub fn cached_raster(svg: &str, width: u32, height: u32) -> Option<std::sync::Arc<Pixmap>> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    svg.hash(&mut hasher);
    let key = (hasher.finish(), width, height);
    let cache = RASTER_CACHE.get_or_init(|| std::sync::Mutex::new(RasterCache::default()));
    let lock = || cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = lock().get(&key) {
        return Some(hit);
    }
    #[cfg(test)]
    RASTERIZATIONS.with(|n| n.set(n.get() + 1));
    let pixmap = std::sync::Arc::new(rasterize_at(svg, width, height)?);
    lock().insert_with_budget(key, pixmap.clone(), RASTER_CACHE_BYTES);
    Some(pixmap)
}

/// Rasterize `svg` into exactly `width` x `height` physical pixels. Returns
/// `None` for an unparsable SVG or an impossible size.
pub fn rasterize_at(svg: &str, width: u32, height: u32) -> Option<Pixmap> {
    let tree = resvg::usvg::Tree::from_str(svg, &options()).ok()?;
    let size = tree.size();
    let mut pixmap = Pixmap::new(width, height)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(
            width as f32 / size.width().max(1.0),
            height as f32 / size.height().max(1.0),
        ),
        &mut pixmap.as_mut(),
    );
    Some(pixmap)
}

/// Rasterize an SVG at up to `max_width` logical pixels (its height follows
/// the SVG's aspect ratio), scaled by `scale` for the display DPI. The app
/// rasterizes lazily through [`cached_raster`]; this is the simple form for
/// tests.
#[cfg(test)]
pub fn rasterize(svg: &str, max_width: f32, scale: f32) -> Option<Pixmap> {
    let tree = resvg::usvg::Tree::from_str(svg, &options()).ok()?;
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
        let svg = math_media("x^2 + \\frac{1}{2}", 19.965, [34, 28, 22], ratex_types::MathStyle::Text).unwrap().svg;
        assert!(svg.contains("<svg"), "not an SVG: {}", &svg[..svg.len().min(80)]);
        // Glyphs come from the embedded KaTeX fonts as outlines. A <text>
        // with a KaTeX font family would be a silent system-font substitute.
        assert!(!svg.contains("font-family=\"KaTeX_"), "glyphs not embedded");
        assert!(svg.contains("<path"), "no glyph outlines");
        // The root box is CSS pixels, whatever unit RaTeX labels it with: the
        // rasterized size must equal the declared size at the default 96 dpi.
        let root = &svg[..svg.find('>').unwrap()];
        assert!(!root.contains("pt\""), "root box is not in px: {root}");
        let declared: f32 = root
            .split("height=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .and_then(|v| v.trim_end_matches("px").parse().ok())
            .expect("height attribute");
        let px = rasterize(&svg, 400.0, 1.0).unwrap();
        assert!(
            (px.height() as f32 - declared).abs() <= 1.0,
            "rasterized {} vs declared {declared}",
            px.height()
        );
        assert!(px.width() > 10 && px.height() > 5, "{}x{}", px.width(), px.height());
        assert!(has_ink(&px), "blank math image");
        // A fraction is taller than a bare symbol at the same size.
        let tall = rasterize(&math_media("\\frac{a}{b}", 19.965, [0, 0, 0], ratex_types::MathStyle::Text).unwrap().svg, 400.0, 1.0).unwrap();
        let short = rasterize(&math_media("x", 19.965, [0, 0, 0], ratex_types::MathStyle::Text).unwrap().svg, 400.0, 1.0).unwrap();
        assert!(tall.height() > short.height(), "{} vs {}", tall.height(), short.height());
        // Invalid LaTeX is a clean None, not a panic.
        assert!(math_media("\\frac{", 19.965, [0, 0, 0], ratex_types::MathStyle::Text).is_none());
    }

    #[test]
    fn mermaid_diagrams_render_to_a_drawable_svg() {
        let svg = diagram_media("flowchart TD\n  A[Start] --> B{Choice}\n  B --> C[End]\n").unwrap().svg;
        assert!(svg.contains("<svg"));
        // Labels must be real text, not <foreignObject> HTML that resvg drops.
        assert!(!svg.contains("foreignObject"), "HTML labels cannot rasterize");
        let px = rasterize(&svg, 600.0, 1.0).unwrap();
        assert!(px.width() > 10 && px.height() > 10);
        assert!(has_ink(&px), "blank diagram image");
        // The SVG declares width="100%": the placed image must keep the
        // viewBox aspect ratio instead of reading 100% as a default viewport.
        let vb = svg.split("viewBox=\"").nth(1).unwrap().split('"').next().unwrap();
        let nums: Vec<f32> = vb.split_whitespace().map(|v| v.parse().unwrap()).collect();
        let aspect = nums[2] / nums[3];
        let ratio = px.width() as f32 / px.height() as f32;
        assert!((ratio - aspect).abs() / aspect < 0.01, "aspect {ratio} vs {aspect}");
        // Garbage is a clean None, not a panic.
        assert!(diagram_media("this is not mermaid").is_none());
    }

    #[test]
    fn svg_text_paints_with_system_fonts() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="24"><text x="2" y="18" font-size="16" font-family="Arial">Hello</text></svg>"#;
        let px = rasterize(svg, 200.0, 1.0).unwrap();
        assert!(has_ink(&px), "text did not paint: the font database is empty");
    }

    #[test]
    fn the_raster_cache_is_bounded_and_reuses_entries() {
        let svg = math_media("x^2 + y^2", 19.965, [0, 0, 0], ratex_types::MathStyle::Text).unwrap().svg;
        let a = cached_raster(&svg, 100, 50).unwrap();
        let b = cached_raster(&svg, 100, 50).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b), "a repeated raster was re-rendered");
        // A different size is a different entry.
        let c = cached_raster(&svg, 50, 25).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a, &c));
        // FIFO eviction; an image larger than the whole budget becomes the
        // only entry (it cannot fit beside anything, but must not be
        // re-rasterized on every frame).
        let sprite = |n: u32| std::sync::Arc::new(Pixmap::new(n, 1).unwrap());
        let mut cache = RasterCache::default();
        cache.insert_with_budget((1, 1, 1), sprite(10), 80); // 10 px = 40 B
        cache.insert_with_budget((2, 1, 1), sprite(10), 80);
        assert!(cache.get(&(1, 1, 1)).is_some() && cache.get(&(2, 1, 1)).is_some());
        cache.insert_with_budget((3, 1, 1), sprite(10), 80);
        assert!(cache.get(&(1, 1, 1)).is_none(), "the oldest entry was not evicted");
        assert!(cache.bytes <= 80, "cache holds {} bytes", cache.bytes);
        cache.insert_with_budget((4, 1, 1), sprite(100), 80);
        assert!(cache.get(&(4, 1, 1)).is_some(), "an oversized entry was dropped");
        assert_eq!(cache.map.len(), 1, "an oversized entry must not share the cache");
        assert!(cache.get(&(2, 1, 1)).is_none() && cache.get(&(3, 1, 1)).is_none());
        // The deliberate exception to the bound: one image too large for the
        // budget stays as the only entry, exactly its own size.
        assert_eq!(cache.bytes, 100 * 4, "the oversized entry's bytes are not exact");
    }

    #[test]
    fn rasterizing_scales_with_dpi() {
        let svg = math_media("x", 19.965, [0, 0, 0], ratex_types::MathStyle::Text).unwrap().svg;
        let one = rasterize(&svg, 100.0, 1.0).unwrap();
        let two = rasterize(&svg, 100.0, 2.0).unwrap();
        assert!(two.width() >= one.width() * 2 - 1, "{} vs {}", two.width(), one.width());
    }
}
