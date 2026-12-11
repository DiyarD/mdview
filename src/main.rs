// mdview — extremely efficient markdown viewer.
// Tiny idle cost by design: NO background webview. A ~1MB tray helper owns a
// real global hotkey and launches us on demand; single WebView2 + Rust
// pulldown-cmark rendering when open.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::borrow::Cow;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::json;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
#[cfg(target_os = "windows")]
use tao::platform::windows::WindowExtWindows;
use tao::window::{Fullscreen, WindowBuilder};
use wry::{DragDropEvent, NewWindowResponse, PageLoadEvent, WebViewBuilder};

mod appicon;
mod db;
mod doc;
mod highlight;
#[cfg(feature = "native")]
mod native;
mod sanitize;

const SINGLE_ADDR: &str = "127.0.0.1:17842";
const MAX_MD_BYTES: usize = 4 * 1024 * 1024; // 4MB cap per paste keeps memory flat
const MAX_FETCH_BYTES: usize = 3 * 1024 * 1024;
#[cfg(target_os = "windows")]
const CF_HDROP_FMT: u32 = 15; // clipboard format holding dropped file paths
const MAX_DOC_BATCH: usize = 8; // one drop/pick opens at most this many docs

#[derive(Debug)]
enum UserEvent {
    IpcEval(String),
    NewTabRemote,
    OpenTabRemote { name: String, text: String, base: String, source: String },
    ToggleFullscreen(String),
    SetTitle(String),
    ShowWindow,
    PickFile { id: String },
    ConfirmClose,
}

/// Open a URL/path in the system default handler (browser / media player).
/// ShellExecuteW takes the target as one opaque string: unlike `cmd /c start`,
/// nothing re-parses quotes or `&`, so document content can never inject a
/// command. Windows shows no console window for the shell itself.
fn open_external(target: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let file = wide(target);
        let op = wide("open");
        // ShellExecuteW's HINSTANCE is only a success code: > 32 means the
        // handler was launched, anything else is a documented error code.
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if rc <= 32 {
            return Err(format!("could not open {target}: ShellExecuteW error {rc}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("could not open {target}: {e}"))?;
        Ok(())
    }
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// Theme-aware startup background so first paint isn't a white flash.
/// Prefers the stored pref; on first run asks Windows (std-only reg query).
fn startup_bg() -> (u8, u8, u8, u8) {
    const DARK: (u8, u8, u8, u8) = (26, 21, 18, 255); // warm charcoal
    const LIGHT: (u8, u8, u8, u8) = (250, 247, 241, 255); // paper
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&load_prefs_json()) {
        match v.get("theme").and_then(|t| t.as_str()) {
            Some("dark") => return DARK,
            Some("light") => return LIGHT,
            _ => {}
        }
    }
    #[cfg(target_os = "windows")]
    {
        // AppsUseLightTheme=0 => dark mode. ~20ms one-shot at startup.
        // CREATE_NO_WINDOW: reg.exe is a console app, never flash it.
        use std::os::windows::process::CommandExt;
        if let Ok(out) = std::process::Command::new("reg")
            .args([
                "query",
                "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
                "/v",
                "AppsUseLightTheme",
            ])
            .creation_flags(0x08000000)
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if txt.contains("0x0") {
                return DARK;
            }
        }
    }
    LIGHT
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--install-hotkey") {
        std::process::exit(install_hotkey());
    }
    if args.iter().any(|a| a == "--uninstall-hotkey") {
        std::process::exit(uninstall_hotkey());
    }

    // Possible file/URL argument (Explorer "Open with" or CLI).
    let open_arg: Option<String> = args.iter().find(|a| !a.starts_with("--")).cloned();

    // Phase 8: the native reading renderer is the default. `--webview` keeps
    // the old WebView2 path for one release, and `--native` stays accepted as
    // an explicit alias so existing shortcuts keep working.
    let want_webview = args.iter().any(|a| a == "--webview");

    #[cfg(feature = "native")]
    if !want_webview {
        let initial = open_arg
            .as_deref()
            .map(resolve_open_arg)
            .unwrap_or(InitialDoc {
                name: String::new(),
                text: String::new(),
                base: String::new(),
                source: String::new(),
            });
        // ---- single instance: a second launch signals the first, then exits ----
        // Shared with the WebView path: whichever instance bound the address
        // first owns later opens, regardless of which renderer it runs.
        let primary_listener = match TcpListener::bind(SINGLE_ADDR) {
            Ok(l) => Some(l),
            Err(_) => {
                signal_primary(&open_arg);
                return;
            }
        };
        let document_id = native_document_id(&initial.source, &initial.base);
        native::run(
            &initial.text,
            initial.name,
            initial.base,
            initial.source,
            startup_bg(),
            document_id,
            primary_listener,
        );
        return;
    }
    // Never silently fall back to the WebView path: native is the default,
    // and a build without it cannot deliver that.
    #[cfg(not(feature = "native"))]
    if !want_webview {
        eprintln!("this build has no native renderer: run with --webview");
        std::process::exit(2);
    }

    // ---- single instance: second launch just signals the first, then exits ----
    let primary_listener: TcpListener = match TcpListener::bind(SINGLE_ADDR) {
        Ok(l) => l,
        Err(_) => {
            signal_primary(&open_arg);
            return;
        }
    };

    let initial = open_arg
        .as_deref()
        .map(resolve_open_arg)
        .unwrap_or(InitialDoc { name: String::new(), text: String::new(), base: String::new(), source: String::new() });
    if !initial.source.is_empty() {
        grant_open_root(&initial.source);
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    spawn_accept_loop(primary_listener, proxy.clone());

    // Hidden until first paint: kills the white-flash window (see ShowWindow).
    let bg = startup_bg();
    // Warm-ink M mark (paper tile would vanish on light taskbars; the tray
    // keeps the blue variant so the two are distinguishable).
    let win_icon =
        tao::window::Icon::from_rgba(appicon::m_rgba((44, 38, 32), (250, 247, 241), 64), 64, 64).ok();
    let window = WindowBuilder::new()
        .with_title("mdview — paste anything")
        .with_inner_size(LogicalSize::new(1100.0, 750.0))
        .with_min_inner_size(LogicalSize::new(480.0, 360.0))
        .with_visible(false)
        .with_background_color(bg)
        .with_window_icon(win_icon)
        .build(&event_loop)
        .expect("create window");

    // Fallback: never stay invisible if the page-load event misfires.
    {
        let p = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2500));
            let _ = p.send_event(UserEvent::ShowWindow);
        });
    }

    let html = build_html(&initial);
    let proxy_ipc = proxy.clone();
    let proxy_page = proxy.clone();
    let proxy_nav = proxy.clone();
    let proxy_nw = proxy.clone();
    let proxy_drop = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_html(html)
        .with_background_color(bg)
        .with_clipboard(true)
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |url| {
            // Our own assets (KaTeX) and local files must never escape to the
            // browser: a subresource load never reaches here, but a stray
            // top-level navigation to one would. Check before the http branch.
            if url.contains("/asset/") {
                return false;
            }
            // Internal "link might be an image" handler URL: never navigate.
            if url.contains("/fetch?url=") {
                return false;
            }
            // Local asset/doc links (http://mdview.localhost/local/... —
            // wry's workaround form, plus legacy mdview://). MUST be checked
            // before the http branch below, or they'd open in the browser.
            if url.contains("/local/") {
                // JS handles doc/media clicks via IPC too; never let this
                // replace the viewer content.
                if let Some(path) = decode_local_media_url(&url) {
                    if !path_is_within_open_roots(&path) {
                        return false;
                    }
                    if is_doc_path(&path) {
                        if let Ok(text) = read_file_limited(&path, MAX_MD_BYTES) {
                            let _ = proxy_nav.send_event(UserEvent::OpenTabRemote {
                                name: short_name(&path),
                                text,
                                base: parent_dir_of(&path),
                                source: path.clone(),
                            });
                        }
                    } else {
                        if is_launchable_path(&path) {
                            return false;
                        }
                        if let Err(e) = open_external(&path) {
                            eprintln!("mdview: {e}");
                        }
                    }
                }
                return false;
            }
            // Keep the viewer a viewer: external links open in the real browser.
            if is_http_url(&url) {
                if let Err(e) = open_external(&url) {
                    eprintln!("mdview: {e}");
                }
                return false;
            }
            true
        })
        .with_new_window_req_handler(move |url, _| {
            // <a target="_blank"> clicks land here, NOT in the navigation
            // handler — this was why links silently did nothing. Local refs
            // get the same treatment as above (never the external browser).
            if url.contains("/asset/") {
                return NewWindowResponse::Deny;
            }
            if url.contains("/local/") {
                if let Some(path) = decode_local_media_url(&url) {
                    if !path_is_within_open_roots(&path) {
                        return NewWindowResponse::Deny;
                    }
                    if is_doc_path(&path) {
                        if let Ok(text) = read_file_limited(&path, MAX_MD_BYTES) {
                            let _ = proxy_nw.send_event(UserEvent::OpenTabRemote {
                                name: short_name(&path),
                                text,
                                base: parent_dir_of(&path),
                                source: path.clone(),
                            });
                        }
                    } else {
                        if is_launchable_path(&path) {
                            return NewWindowResponse::Deny;
                        }
                        if let Err(e) = open_external(&path) {
                            eprintln!("mdview: {e}");
                        }
                    }
                }
                return NewWindowResponse::Deny;
            }
            if is_http_url(&url) {
                if let Err(e) = open_external(&url) {
                    eprintln!("mdview: {e}");
                }
            }
            NewWindowResponse::Deny
        })
        .with_on_page_load_handler(move |event, _| {
            if matches!(event, PageLoadEvent::Finished) {
                let _ = proxy_page.send_event(UserEvent::ShowWindow);
            }
        })
        .with_asynchronous_custom_protocol("mdview".into(), |_id, request, responder| {
            let uri = request.uri().to_string();
            std::thread::spawn(move || {
                let r = serve_app_asset(&uri)
                    .or_else(|| serve_remote_media(&uri))
                    .unwrap_or_else(|| serve_local_media(&uri));
                responder.respond(r);
            });
        })
        .with_ipc_handler(move |req| {
            handle_ipc(req.body(), &proxy_ipc);
        })
        .with_drag_drop_handler(move |event| {
            // Native OLE drop: the one place Windows hands us the REAL
            // paths of dragged files (WebView2's HTML5 DnD hides them by
            // design). Rust opens each doc with its directory, so relative
            // images serve with zero clicks — into the unloaded tab.
            if let DragDropEvent::Drop { paths, .. } = event {
                for d in docs_from_paths(&paths) {
                    let _ = proxy_drop.send_event(UserEvent::OpenTabRemote {
                        name: d.name,
                        text: d.text,
                        base: d.base,
                        source: d.source,
                    });
                }
            }
            true
        })
        .build(&window)
        .expect("build webview");

    let mut is_fullscreen = false;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => {
                    // Never exit mid-edit: the page decides whether there is
                    // anything uncommitted, prompts, flushes, and only then
                    // posts "confirm_close". If the page cannot answer, fall
                    // through to the plain close it would have done anyway.
                    let _ = webview.evaluate_script(&close_script());
                }
                WindowEvent::DroppedFile(path) => {
                    // OS-level file drop (JS drop handler covers the WebView area too).
                    if let Some(doc) = read_path_as_doc(&path) {
                        let _ = proxy.send_event(UserEvent::OpenTabRemote {
                            name: doc.name,
                            text: doc.text,
                            base: doc.base,
                            source: doc.source,
                        });
                    }
                }
                _ => {}
            },
            Event::UserEvent(ue) => match ue {
                UserEvent::IpcEval(js) => {
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::NewTabRemote => {
                    window.set_focus();
                    window.set_visible(true);
                    let _ = webview.evaluate_script(
                        "window.__mdview_new_tab_remote && window.__mdview_new_tab_remote();",
                    );
                }
                UserEvent::OpenTabRemote { name, text, base, source } => {
                    window.set_focus();
                    window.set_visible(true);
                    let payload = serde_json::to_string(&json!({ "name": name, "text": text, "base": base, "source": source }))
                        .unwrap_or_else(|_| "{\"name\":\"pasted\",\"text\":\"\",\"base\":\"\",\"source\":\"\"}".into());
                    let js = format!(
                        "window.__mdview_open_payload && window.__mdview_open_payload({});",
                        payload
                    );
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::SetTitle(title) => {
                    // The window chrome follows the active document, so renaming
                    // a tab is visible without opening the tab.
                    window.set_title(&format!("mdview — {}", title));
                }
                UserEvent::PickFile { id } => {
                    // Modal file dialog runs on the UI thread (owner window + z-order).
                    let id_json = serde_json::to_string(&id).unwrap_or("\"\"".into());
                    let js = match pick_file_dialog(window_owner(&window)) {
                        Ok(paths) => {
                            let payload = serde_json::to_string(&docs_from_paths(&paths))
                                .unwrap_or_else(|_| "[]".into());
                            format!(
                                "window.__mdview_ipc_result && window.__mdview_ipc_result({}, true, {});",
                                id_json, payload
                            )
                        }
                        Err(msg) => format!(
                            "window.__mdview_ipc_result && window.__mdview_ipc_result({}, false, {});",
                            id_json,
                            serde_json::to_string(&msg).unwrap_or("\"error\"".into())
                        ),
                    };
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::ToggleFullscreen(id) => {
                    is_fullscreen = !is_fullscreen;
                    window.set_fullscreen(if is_fullscreen {
                        Some(Fullscreen::Borderless(None))
                    } else {
                        None
                    });
                    let js = format!(
                        "window.__mdview_ipc_result && window.__mdview_ipc_result({}, true, {});",
                        serde_json::to_string(&id).unwrap_or("\"\"".into()),
                        if is_fullscreen { "true" } else { "false" }
                    );
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::ShowWindow => {
                    window.set_visible(true);
                    window.set_focus();
                }
                UserEvent::ConfirmClose => {
                    // The page has committed/discarded and flushed its writes.
                    *control_flow = ControlFlow::Exit;
                }
            },
            _ => {}
        }
    });
}

/* ================= markdown rendering (Rust, streaming, low-alloc) ================= */

/// Every markdown option the renderer understands — block-span extraction must
/// see exactly the same document the HTML renderer sees.
#[cfg(test)]
fn md_options() -> pulldown_cmark::Options {
    doc::md_options()
}

/// The kind of one top-level markdown block — used to tag rendered blocks for
/// the editor (and for sanity-checking the DOM). `None` = not a top-level
/// block start.
#[cfg(test)]
fn top_block_kind(tag: &pulldown_cmark::Tag) -> Option<&'static str> {
    use pulldown_cmark::Tag;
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

/// One top-level markdown block, in line coordinates (see `doc::BlockSpan`).
pub(crate) use doc::BlockSpan;

/// Top-level block spans for the editor. Uses the span-only fast path: the
/// same contract as the model without building the tree or text index.
pub(crate) fn block_spans(md: &str) -> Vec<BlockSpan> {
    doc::spans_only(md)
}

/// Reference writer: the pre-model event-stream path, kept only so the parity
/// test can prove the model's HTML backend is byte-identical.
/// pulldown's HTML writer is invoked per top-level block here, so its footnote
/// counter restarts in every block: two different footnotes end up labelled
/// "1". Browsers number footnotes across the whole document (the copy-parity
/// tool measures exactly that), so the reference output is renumbered before it
/// is used as an oracle. Test-only correction of the oracle, not of the model.
#[cfg(test)]
fn renumber_footnotes(html: &str) -> String {
    const REF: &str = "footnote-reference\"><a href=\"#";
    const DEF: &str = "footnote-definition\" id=\"";
    let mut numbers: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let next = match (rest.find(REF), rest.find(DEF)) {
            (Some(a), Some(b)) => Some(if a < b { (true, a) } else { (false, b) }),
            (Some(a), None) => Some((true, a)),
            (None, Some(b)) => Some((false, b)),
            (None, None) => None,
        };
        let Some((is_ref, at)) = next else { break };
        let marker = if is_ref { REF } else { DEF };
        let name_at = at + marker.len();
        let Some(name_len) = rest[name_at..].find('"') else { break };
        let name = rest[name_at..name_at + name_len].to_string();
        let after_name = name_at + name_len;
        let num_marker = if is_ref {
            "\">"
        } else {
            "\"><sup class=\"footnote-definition-label\">"
        };
        let Some(m) = rest[after_name..].find(num_marker) else { break };
        let num_at = after_name + m + num_marker.len();
        let Some(num_len) = rest[num_at..].find('<') else { break };
        out.push_str(&rest[..name_at]);
        out.push_str(&name);
        out.push_str(&rest[after_name..num_at]);
        let next_number = numbers.len() + 1;
        let number = *numbers.entry(name).or_insert(next_number);
        out.push_str(&number.to_string());
        rest = &rest[num_at + num_len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
fn render_markdown_reference(md: &str, base: Option<&str>) -> String {
    use pulldown_cmark::{html, Parser};
    let md = truncate_str(md, MAX_MD_BYTES);
    let opts = md_options();
    // Render block-by-block instead of one push_html pass: each top-level
    // block becomes <div class="md-block" data-blk="N">…</div>. The page maps
    // rendered elements back to source lines via data-blk (display:contents
    // in CSS keeps the wrapper boxless). Per-block rendering is exact: the
    // event stream, not HTML string surgery, decides block boundaries.
    let mut out = String::with_capacity(md.len().min(1 << 20));
    let mut buf: Vec<pulldown_cmark::Event<'_>> = Vec::new();
    let mut depth: i32 = 0;
    let mut top_open = 0usize;
    let mut blk_index = 0usize;
    // Phase 2: a fenced block's single Text event is rewritten to highlighted
    // HTML before the writer sees it. Start/End stay pulldown's, so the
    // <pre><code class="language-…"> wrapper and block boundaries are
    // untouched; only the text inside changes representation.
    let mut fence_lang: Option<String> = None;
    let mut in_fence = false;
    let flush = |out: &mut String, buf: &mut Vec<pulldown_cmark::Event<'_>>, blk_index: &mut usize, wrapped: bool| {
        if buf.is_empty() {
            return;
        }
        if wrapped {
            out.push_str("<div class=\"md-block\" data-blk=\"");
            out.push_str(&blk_index.to_string());
            out.push_str("\">");
            *blk_index += 1;
        }
        html::push_html(out, buf.drain(..));
        if wrapped {
            out.push_str("</div>\n");
        }
    };
    for (ev, _range) in Parser::new_ext(&md, opts).into_offset_iter() {
        let mut ev = sanitize_event(ev.into_static());
        if let pulldown_cmark::Event::Start(pulldown_cmark::Tag::CodeBlock(kind)) = &ev {
            in_fence = true;
            fence_lang = match kind {
                pulldown_cmark::CodeBlockKind::Fenced(info) => info
                    .split_whitespace()
                    .next()
                    .map(|s| s.to_ascii_lowercase()),
                pulldown_cmark::CodeBlockKind::Indented => None,
            };
        }
        if in_fence {
            if let (Some(lang), pulldown_cmark::Event::Text(code)) = (fence_lang.as_deref(), &ev) {
                if let highlight::Highlighted::Html(h) = highlight::highlight(code, lang) {
                    ev = pulldown_cmark::Event::Html(pulldown_cmark::CowStr::Boxed(
                        h.into_boxed_str(),
                    ));
                }
            }
        }
        let opens_block = matches!(&ev, pulldown_cmark::Event::Start(tag) if top_block_kind(tag).is_some());
        if depth == 0 && opens_block && !buf.is_empty() {
            // Streams from our option set never do this; flush the stray
            // buffer rather than losing its bytes.
            flush(&mut out, &mut buf, &mut blk_index, false);
        }
        if matches!(&ev, pulldown_cmark::Event::End(pulldown_cmark::TagEnd::CodeBlock)) {
            in_fence = false;
            fence_lang = None;
        }
        match &ev {
            pulldown_cmark::Event::Start(_) => depth += 1,
            pulldown_cmark::Event::End(_) => depth -= 1,
            _ => {}
        }
        if opens_block {
            top_open += 1;
        }
        // Leaf events that ARE blocks: a horizontal rule, a display-math block.
        // Both carry no Start/End pair, so close their block on sight.
        let leaf_block = matches!(&ev, pulldown_cmark::Event::Rule | pulldown_cmark::Event::DisplayMath(_));
        buf.push(ev);
        if leaf_block && depth == 0 {
            flush(&mut out, &mut buf, &mut blk_index, true);
        } else if depth == 0 && matches!(buf.last(), Some(pulldown_cmark::Event::End(_))) {
            if top_open > 0 {
                flush(&mut out, &mut buf, &mut blk_index, true);
                top_open -= 1;
            } else {
                flush(&mut out, &mut buf, &mut blk_index, false);
            }
        }
    }
    flush(&mut out, &mut buf, &mut blk_index, false);
    let out = renumber_footnotes(&out);
    let out = resolve_media_urls(out, base);
    let out = upgrade_image_links(out);
    let out = ensure_video_controls(out);
    wrap_tables(out)
}

/// The document rendered through the typed model (`doc`): the only shipping
/// HTML backend. The model owns structure; this applies the URL/media/table
/// post-passes that operate on the emitted fragment.
fn render_markdown_to_html(md: &str, base: Option<&str>) -> String {
    let md = truncate_str(md, MAX_MD_BYTES);
    let out = doc::Document::parse(md).to_html();
    let out = resolve_media_urls(out, base);
    let out = upgrade_image_links(out);
    let out = ensure_video_controls(out);
    wrap_tables(out)
}

/// Raw HTML is the only untrusted markup in the event stream: pulldown emits
/// it verbatim (`Event::Html` / `Event::InlineHtml`) and the writer copies it
/// through. Run every such event through the allow-list sanitizer before it
/// reaches the writer; everything else is already generated by us.
#[cfg(test)]
fn sanitize_event(ev: pulldown_cmark::Event<'static>) -> pulldown_cmark::Event<'static> {
    use pulldown_cmark::{CowStr, Event};
    fn clean(s: CowStr<'static>) -> CowStr<'static> {
        CowStr::Boxed(sanitize::raw_html(&s).into_boxed_str())
    }
    match ev {
        Event::Html(s) => Event::Html(clean(s)),
        Event::InlineHtml(s) => Event::InlineHtml(clean(s)),
        other => other,
    }
}

pub(crate) fn truncate_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/* ================= media URL resolution + local file serving ================= */
// The view has an opaque origin (with_html), so relative asset refs and local
// paths can never load directly. Every tab carries a `base` (source file's
// parent dir, or the fetched page URL); relative refs are absolutized against
// it, local files are served through http://mdview.localhost/local/.

const DOC_EXTS: &[&str] = &["md", "markdown", "mdown", "mkd", "txt", "text"];
const MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;

fn ext_of(path: &str) -> String {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    clean
        .rsplit(['/', '\\', '.'])
        .next()
        .unwrap_or("")
        .to_lowercase()
}

fn is_doc_path(path: &str) -> bool {
    DOC_EXTS.iter().any(|e| *e == ext_of(path))
}

/// A document link must never launch a program or script in the OS handler.
/// These extensions are refused outright; media and ordinary documents still
/// open normally.
const NEVER_OPEN_EXT: &[&str] = &[
    "exe", "com", "bat", "cmd", "ps1", "psm1", "psd1", "vbs", "vbe", "js", "jse", "wsf", "wsh",
    "hta", "scr", "cpl", "msi", "msp", "jar", "lnk", "reg", "url", "pif", "msc", "gadget",
    "application", "appref-ms", "inf", "iso", "img", "vhd", "vhdx", "dll", "sys", "drv",
];

fn is_launchable_path(path: &str) -> bool {
    NEVER_OPEN_EXT.contains(&ext_of(path).as_str())
}

/// Unambiguous Windows-local: drive-letter path or backslash UNC.
/// (A lone leading `/` is NOT included: against an http base it is a
/// root-absolute URL; `//x` is protocol-relative on the web.)
#[cfg(windows)]
fn is_windows_abs(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() > 2 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || path.starts_with("\\\\")
}

fn parent_dir_of(path: &str) -> String {
    let clean = path.trim().trim_matches(|c| c == '"' || c == '\'');
    Path::new(clean)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".into())
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        // Byte-wise: `%` is ASCII, but the bytes after it may be the start of a
        // multi-byte character. Slicing the &str here would panic on a char
        // boundary; two ASCII hex digits is the only valid escape.
        if b[i] == b'%' && i + 2 < b.len() {
            let (hi, lo) = (hex_digit(b[i + 1]), hex_digit(b[i + 2]));
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Local filesystem URL in the form WebView2 can actually FETCH as a
/// subresource. WebView2 refuses non-standard schemes for <img>/<video>
/// (ERR_UNKNOWN_URL_SCHEME), so wry maps our custom `mdview` protocol to
/// `http://mdview.localhost/...` (its documented workaround) and intercepts
/// that host — emitting plain `mdview://` URLs meant images never loaded.
fn to_local_url(abs_path: &str) -> String {
    // URL paths are always '/'-separated. Windows accepts both separators, so
    // translate there; on Unix '\' is an ordinary filename byte.
    #[cfg(windows)]
    let norm = abs_path.replace('\\', "/");
    #[cfg(windows)]
    let norm = norm.as_str();
    // The prefix ends in '/', and a Unix absolute path starts with '/': drop
    // exactly one so the URL keeps a single separator. The decoder restores
    // it. Windows paths (drive or UNC) keep their existing shape.
    #[cfg(not(windows))]
    let norm = abs_path.strip_prefix('/').unwrap_or(abs_path);
    format!("http://mdview.localhost/local/{}", percent_encode_path(norm))
}

/// Extract the filesystem path from an mdview://local/... URL in ANY wrapping
/// (mdview://... on some platforms, http://mdview.localhost/... on Windows).
pub(crate) fn decode_local_media_url(url: &str) -> Option<String> {
    let idx = url.find("/local/")?;
    let enc = &url[idx + "/local/".len()..];
    let enc = enc.split(['?', '#']).next().unwrap_or(enc);
    if enc.is_empty() {
        return None;
    }
    let decoded = percent_decode(enc);
    #[cfg(windows)]
    let path = {
        let mut path = decoded.replace('/', "\\");
        // file:///C:/x style leftovers: strip a single leading slash before drive.
        if path.len() > 3 && path.as_bytes()[0] == b'\\' && path.as_bytes()[2] == b':' {
            path.remove(0);
        }
        path
    };
    // On Unix '/' already is the separator. `to_local_url` dropped one leading
    // slash from an absolute path, so restore it (legacy double-slash URLs
    // already carry it and are left alone).
    #[cfg(not(windows))]
    let path = if decoded.starts_with('/') {
        decoded
    } else {
        format!("/{decoded}")
    };
    // Safety: never serve anything with directory traversal.
    if Path::new(&path)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(path)
}

/// Resolve one raw src/href value against the tab base.
pub(crate) fn resolve_media_ref(raw: &str, base: Option<&str>) -> String {
    let raw_t = raw.trim();
    if raw_t.is_empty() {
        return raw.to_string();
    }
    let low = raw_t.to_lowercase();
    for p in ["http://", "https://", "data:", "blob:", "mdview://", "mdview:"] {
        if low.starts_with(p) {
            return raw.to_string();
        }
    }
    // pulldown-cmark percent-encodes destinations (e.g. `\` -> %5C);
    // undo that first so we resolve (and re-encode) exactly once.
    let r = percent_decode(raw_t);
    if low.starts_with("file:///") {
        // The remainder is root-relative for a proper file URL, but callers
        // often append an already-absolute path (file:////home/x), so keep a
        // leading slash when it is there.
        #[cfg(windows)]
        let p = {
            let mut p = r[8..].replace('/', "\\");
            if p.len() > 2 && p.as_bytes()[0] == b'\\' && p.as_bytes()[2] == b':' {
                p.remove(0);
            }
            p
        };
        #[cfg(not(windows))]
        let p = {
            let rest = &r[8..];
            if rest.starts_with('/') {
                rest.to_string()
            } else {
                format!("/{rest}")
            }
        };
        return to_local_url(&p);
    }
    #[cfg(windows)]
    if is_windows_abs(r.as_str()) {
        return to_local_url(&r.replace('/', "\\"));
    }
    // Relative ref (incl. `/root-abs` and `//proto-relative`): needs a base.
    let Some(b) = base.map(str::trim).filter(|s| !s.is_empty()) else {
        // Without a base, a single leading '/' is unambiguously an absolute
        // filesystem path on Unix (`//x` stays protocol-relative). Windows
        // keeps the raw value: there `/x` is also a URL-root reference.
        #[cfg(not(windows))]
        if r.starts_with('/') && !r.starts_with("//") {
            return to_local_url(&normalize_path(Path::new(&r)).to_string_lossy());
        }
        return raw.to_string();
    };
    if b.starts_with("http://") || b.starts_with("https://") {
        // url::Url::join handles ./ ../ /root and //proto-relative correctly.
        if let Ok(base_url) = url::Url::parse(b) {
            if let Ok(abs) = base_url.join(&r) {
                return abs.to_string();
            }
        }
        return raw.to_string();
    }
    // Filesystem base dir. On Unix the decoded ref already uses the native
    // separator, so only Windows needs the '\' translation and leading-slash
    // trim (that trim would turn an absolute Unix ref into a relative one).
    #[cfg(windows)]
    let rel = r.replace('/', "\\");
    #[cfg(windows)]
    let rel = rel.trim_start_matches('\\');
    #[cfg(not(windows))]
    let rel = r.as_str();
    // A relative base ("." for a bare filename) must become absolute first on
    // Unix: media URLs there carry absolute paths, so `local/pic.png` would
    // decode to `/pic.png` at the filesystem root and escape the cwd grant.
    // Windows keeps its existing relative URL shape.
    #[cfg(windows)]
    let base_dir = PathBuf::from(b);
    #[cfg(not(windows))]
    let base_dir = {
        let p = Path::new(b);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(p))
                .unwrap_or_else(|_| p.to_path_buf())
        }
    };
    to_local_url(&resolve_file_ref(&base_dir, rel))
}

/// Resolve a relative ref against a document's directory, falling back to a
/// few parent directories when the ref isn't next to the document. Papers are
/// routinely laid out as `paper/paper.md` + `figures/fig1.png`, so the figures
/// live one level up rather than beside the .md. The exact join is always
/// tried first, so a correct document is never affected. A parent candidate
/// is used only when it is already inside a granted open root: resolution
/// never widens access, so the media server's confinement policy (see
/// `OPEN_ROOTS`) stays the single authority on what may be read.
fn resolve_file_ref(base_dir: &Path, rel: &str) -> String {
    let direct = normalize_path(&base_dir.join(rel));
    if direct.is_file() {
        return direct.to_string_lossy().into_owned();
    }
    let mut up = base_dir;
    for _ in 0..3 {
        let Some(parent) = up.parent() else { break };
        if parent.as_os_str().is_empty() {
            break;
        }
        up = parent;
        let cand = normalize_path(&up.join(rel));
        if cand.is_file() && path_is_within_open_roots(&cand.to_string_lossy()) {
            return cand.to_string_lossy().into_owned();
        }
    }
    direct.to_string_lossy().into_owned()
}

/// Collapse `a/../b` and `.` segments. Written by hand (no `canonicalize`):
/// the file may not exist yet, and canonicalize would also resolve symlinks
/// and force an absolute path. Without this, a plain `../images/x.png` ref —
/// extremely common in papers — would be rejected downstream as a traversal
/// attempt even though it points somewhere entirely legitimate.
fn normalize_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Rewrite relative src=/href= in rendered HTML against the tab base.
/// Byte-based: values/positions are ASCII-delimited, content is UTF-8.
fn resolve_media_urls(html: String, base: Option<&str>) -> String {
    let b = html.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let mut hit: Option<(&[u8], usize)> = None; // (attr incl. quote, value_start)
        for attr in [b"src=\"".as_slice(), b"href=\"".as_slice(), b"src='".as_slice(), b"href='".as_slice()] {
            if b[i..].starts_with(attr) {
                hit = Some((attr, i + attr.len()));
                break;
            }
        }
        if let Some((attr, vs)) = hit {
            let q = *attr.last().unwrap();
            if let Some(rel) = b[vs..].iter().position(|&c| c == q) {
                let raw = String::from_utf8_lossy(&b[vs..vs + rel]).to_string();
                let is_src = attr == b"src=\"".as_slice() || attr == b"src='".as_slice();
                let url_use = if is_src { sanitize::UrlUse::Image } else { sanitize::UrlUse::Link };
                // Markdown link/image destinations are not raw HTML, so the
                // event-level sanitizer never saw them. Refuse scriptable and
                // cross-origin-reading schemes here, for every src/href that
                // reaches the page.
                let resolved = if !sanitize::url_is_safe(&raw, url_use) {
                    "#blocked".to_string()
                } else if raw.starts_with('#') {
                    raw
                } else {
                    let resolved = resolve_media_ref(&raw, base);
                    // Every remote image goes through the app's fetch handler
                    // (Chrome TLS/HTTP2 impersonation, content-type check) —
                    // extensionless and Cloudflare-gated URLs included. This
                    // also avoids double-loading: WebView2 only ever sees the
                    // mdview.localhost URL, never the original.
                    if is_src && is_http_url(&resolved) && !is_mdview_serve(&resolved) {
                        to_fetch_url(&resolved)
                    } else {
                        resolved
                    }
                };
                out.extend_from_slice(attr);
                out.extend_from_slice(resolved.as_bytes());
                out.push(q);
                i = vs + rel + 1;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or(html)
}

/// Wrap every <table> in a scroll container so a wide table can scroll
/// horizontally without the page itself ever scrolling sideways.
///
/// This is deliberately done here, at render time, rather than by measuring in
/// the frontend: intrinsic width is a layout property, and guessing it in JS
/// meant a measure/mutate/re-measure pass on every render, tab switch, zoom and
/// window resize. Emitting the wrapper as part of the HTML makes it a plain
/// structural guarantee instead.
///
/// Byte-based, like the other passes, because the input is arbitrary UTF-8 and
/// slicing at a non-char boundary would panic. Tracks nesting depth so a table
/// inside a cell would be wrapped correctly rather than truncated.
fn wrap_tables(html: String) -> String {
    let b = html.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len() + 64);
    let mut i = 0;
    // Stack of open <table> depths: how many wrappers are currently unclosed.
    let mut open: usize = 0;
    while i < b.len() {
        if b[i] == b'<' {
            if b[i..].starts_with(b"<table") {
                // Only a real tag, not a prefix like <tablet>
                let boundary = b.get(i + 6).map_or(true, |&c| c == b'>' || c == b' ' || c == b'/');
                if boundary {
                    out.extend_from_slice(b"<div class=\"tw\"><table");
                    open += 1;
                    i += 6;
                    continue;
                }
            } else if b[i..].starts_with(b"</table>") {
                if open > 0 {
                    out.extend_from_slice(b"</table></div>");
                    open -= 1;
                } else {
                    out.extend_from_slice(b"</table>");
                }
                i += 8;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or(html)
}

/// GitHub READMEs embed <video> without controls (black box) — fix that.
/// Byte-based for the same UTF-8 safety reason.
fn ensure_video_controls(html: String) -> String {
    let b = html.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"<video") {
            if let Some(rel) = b[i..].iter().position(|&c| c == b'>') {
                let tag = &b[i..i + rel];
                let has_controls = tag
                    .windows(8)
                    .any(|w| w.eq_ignore_ascii_case(b"controls"));
                if has_controls {
                    out.extend_from_slice(tag);
                    out.push(b'>');
                } else {
                    out.extend_from_slice(b"<video controls preload=\"metadata\"");
                    out.extend_from_slice(&tag["<video".len()..]);
                    out.push(b'>');
                }
                i += rel + 1;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or(html)
}

fn media_content_type(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        _ => return None,
    })
}

fn media_response(status: u16, ctype: &str, body: Vec<u8>) -> http::Response<Cow<'static, [u8]>> {
    let status = http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::OK);
    http::Response::builder()
        .status(status)
        .header("Content-Type", ctype)
        .header("Access-Control-Allow-Origin", "*")
        .body(Cow::Owned(body))
        .unwrap()
}

/// True for URLs the app serves itself (assets, local media, remote fetch).
/// Never re-route those into the fetch handler (that would wrap a fetch URL
/// inside another fetch URL).
fn is_mdview_serve(s: &str) -> bool {
    s.starts_with("http://mdview.localhost/") || s.starts_with("mdview.localhost/")
}

/* ===== Remote images: fetched by the app over rustls =====
   Remote <img> targets are rewritten to http://mdview.localhost/fetch?url=…
   and WebView2 only ever sees that URL (no double loading). The app fetches
   with ureq/rustls, verifies the response really is an image, and streams it
   back under a hard size cap. The Chrome-TLS impersonation path (wreq/
   BoringSSL) was deleted: it cost clang + NASM at build time and only bought
   the Cloudflare-gated image subset, which §12 accepts losing. */

/// A realistic browser UA. Hosts that key on UA for images behave normally;
/// what is lost is the TLS-fingerprint-gated subset, which the product accepts.
const IMAGE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36";

fn http_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(5)
        .build()
        .new_agent()
}

fn image_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| http_agent(Duration::from_secs(30)))
}

fn probe_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| http_agent(Duration::from_secs(4)))
}

/// Fetch a remote image. The response headers are checked before the body is
/// read, and the body is read with a hard cap, so a non-image or an oversized
/// response costs no download. Any failure is an error, never a partial file.
fn fetch_remote_image(url: &str) -> Result<(String, Vec<u8>), String> {
    fetch_remote_image_capped(url, MAX_MEDIA_BYTES as usize)
}

fn fetch_remote_image_capped(url: &str, max: usize) -> Result<(String, Vec<u8>), String> {
    let mut resp = image_agent()
        .get(url)
        .header("User-Agent", IMAGE_UA)
        .header("Accept", "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8")
        .call()
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ctype.starts_with("image/") {
        return Err(format!("not an image: {ctype}"));
    }
    if let Some(len) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    {
        if len > max as u64 {
            return Err(format!("too large: {len} bytes"));
        }
    }
    let bytes = read_bytes_capped(resp.body_mut().as_reader(), max)?;
    if bytes.is_empty() {
        return Err("empty image".into());
    }
    let mime = ctype.split(';').next().unwrap_or(&ctype).trim().to_string();
    Ok((mime, bytes))
}


/// Create a fetch URL for the protocol handler.
fn to_fetch_url(url: &str) -> String {
    format!("http://mdview.localhost/fetch?url={}", percent_encode_path(url))
}

/// Decode a fetch URL to get the original URL.
fn decode_fetch_url(url: &str) -> Option<String> {
    let idx = url.find("/fetch?url=")?;
    let encoded = &url[idx + "/fetch?url=".len()..];
    let encoded = encoded.split(['?', '#']).next().unwrap_or(encoded);
    if encoded.is_empty() {
        return None;
    }
    Some(percent_decode(encoded))
}

/// Serve remote media from a /fetch?url=... URL. Any failure — DNS, HTTP,
/// wrong content-type, too large — returns 404, never a partially served
/// file and never a guess.
fn serve_remote_media(uri: &str) -> Option<http::Response<Cow<'static, [u8]>>> {
    let fail = || media_response(404, "text/plain", b"not found".to_vec());
    let url = decode_fetch_url(uri)?;
    match fetch_remote_image(&url) {
        Ok((ctype, bytes)) => Some(media_response(200, &ctype, bytes)),
        Err(_) => Some(fail()),
    }
}

/// HEAD-probe an ambiguous link: Some(content-type) when the server answers
/// image/*. Network access is skipped entirely when LINK_PROBE_NETWORK is
/// false (unit tests), and a probe failure/timeout means "keep the link".
static LINK_PROBE_NETWORK: AtomicBool = AtomicBool::new(true);

fn probe_remote_link(url: &str) -> Option<String> {
    if !LINK_PROBE_NETWORK.load(Ordering::Relaxed) {
        return None;
    }
    probe_content_type(url)
}

fn probe_content_type(url: &str) -> Option<String> {
    let resp = probe_agent()
        .head(url)
        .header("User-Agent", IMAGE_UA)
        .header("Accept", "image/*,*/*;q=0.8")
        .call()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ctype.starts_with("image/") {
        Some(ctype.split(';').next().unwrap_or("").trim().to_string())
    } else {
        None
    }
}



/// Markdown links whose target *is* an image must render as one (extension
/// counts for `.png`-style URLs; otherwise a HEAD content-type probe decides).
/// Everything else stays a link. Media wrappers (a link around an <img> or
/// <video>) are never upgraded — that markup is deliberate.
#[derive(Clone, Copy, PartialEq)]
enum LinkKind {
    Image,
    Video,
    Audio,
    NotImage,
    Unknown,
}

fn link_kind_of(url: &str) -> LinkKind {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or(path);
    match ext_of(last).as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico" | "avif" => LinkKind::Image,
        "mp4" | "m4v" | "webm" | "mov" | "ogv" => LinkKind::Video,
        "mp3" | "wav" | "ogg" | "m4a" | "aac" | "flac" | "opus" => LinkKind::Audio,
        "html" | "htm" | "xhtml" | "pdf" | "zip" | "tar" | "gz" | "rar" | "7z" | "exe" | "msi"
        | "css" | "js" | "mjs" | "cjs" | "json" | "xml" | "csv" | "md" | "markdown" | "txt"
        | "yaml" | "yml" | "toml" | "wasm" | "woff" | "woff2" | "ttf" | "otf" | "dmg" | "iso"
        | "apk" | "deb" | "rpm" => LinkKind::NotImage,
        _ => LinkKind::Unknown,
    }
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        if ch == '<' {
            in_tag = true;
            continue;
        }
        if ch == '>' {
            in_tag = false;
            continue;
        }
        if !in_tag {
            out.push(ch);
        }
    }
    out
}

/// Decode HTML entities in an attribute value. pulldown-cmark escapes `&`
/// as `&amp;` in emitted attributes; consumers that want the raw URL (probes,
/// to_fetch_url) must unescape, or `&amp;` lands inside the query string.
fn html_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(end) = s[i..].find(';') {
                let e = i + end;
                if e - i <= 10 {
                    let entity = &s[i + 1..e];
                    let repl = match entity {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        _ => entity.strip_prefix('#').and_then(|num| {
                            let n = if let Some(hex) = num.strip_prefix(['x', 'X']) {
                                u32::from_str_radix(hex, 16).ok()
                            } else {
                                num.parse::<u32>().ok()
                            }?;
                            char::from_u32(n)
                        }),
                    };
                    if let Some(c) = repl {
                        out.push(c);
                        i = e + 1;
                        continue;
                    }
                }
            }
        }
        let next = s[i..].find('&').map(|r| i + r).unwrap_or(s.len());
        out.push_str(&s[i..next]);
        i = next;
    }
    out
}

/// Find `name="value"` (or `name='value'`) inside a single HTML tag,
/// case-insensitive on the attribute name. The name must not be a suffix of
/// a longer attribute (data-href is not href).
fn find_attr_value(tag: &str, name: &str) -> Option<String> {
    let low = tag.to_ascii_lowercase();
    let bytes = low.as_bytes();
    let name_char = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b':';
    let mut from = 0;
    while let Some(rel) = low[from..].find(name) {
        let at = from + rel;
        if at > 0 && name_char(bytes[at - 1]) {
            from = at + name.len();
            continue;
        }
        let mut j = at + name.len();
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
            j += 1;
        }
        if bytes.get(j) != Some(&b'=') {
            from = at + name.len();
            continue;
        }
        j += 1;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
            j += 1;
        }
        let quote = *bytes.get(j)?;
        if quote != b'"' && quote != b'\'' {
            from = at + name.len();
            continue;
        }
        let value_start = j + 1;
        let value_len = low[value_start..].find(quote as char)?;
        return Some(html_unescape(&tag[value_start..value_start + value_len]));
    }
    None
}

/// One `<a ...>inner</a>` occurrence in the rendered HTML.
struct AnchorOccurrence {
    /// Byte range of the whole element (from '<' of the anchor to "</a>").
    start: usize,
    end: usize,
    href: String,
    inner: String,
}

fn find_anchors(html: &str) -> Vec<AnchorOccurrence> {
    let b = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 < b.len() {
        if b[i] == b'<'
            && b[i + 1] == b'a'
            && matches!(b.get(i + 2), Some(b' ' | b'\t' | b'\n' | b'\r' | b'>'))
        {
            // End of the opening tag: first unquoted '>'.
            let mut j = i + 2;
            let mut quote: u8 = 0;
            while j < b.len() {
                let c = b[j];
                if quote != 0 {
                    if c == quote {
                        quote = 0;
                    }
                } else if c == b'"' || c == b'\'' {
                    quote = c;
                } else if c == b'>' {
                    break;
                }
                j += 1;
            }
            if j >= b.len() {
                break;
            }
            let tag_end = j + 1;
            let tag = &html[i..tag_end];
            // Anchors don't nest in HTML5: the first "</a>" closes this one.
            let Some(close_rel) = html[tag_end..].find("</a>") else {
                i = tag_end;
                continue;
            };
            let inner = &html[tag_end..tag_end + close_rel];
            let href = find_attr_value(tag, "href").unwrap_or_default();
            out.push(AnchorOccurrence {
                start: i,
                end: tag_end + close_rel + "</a>".len(),
                href,
                inner: inner.to_string(),
            });
            i = tag_end + close_rel + "</a>".len();
            continue;
        }
        i += 1;
    }
    out
}

/// Upgrade `<a href="…">text</a>` to `<img>` when the target is an image.
/// Probes happen in parallel on the shared runtime, capped at 16 ambiguous
/// URLs per document; each probe has a 4s ceiling inside probe_client().
/// On any doubt the anchor is left alone — never guess.
fn upgrade_image_links(html: String) -> String {
    let anchors = find_anchors(&html);
    if anchors.is_empty() {
        return html;
    }
    // Decide per anchor.
    #[derive(Clone, Copy, PartialEq)]
    enum Upgrade {
        Image,
        Video,
        Audio,
    }
    let mut decisions: Vec<Option<Upgrade>> = Vec::with_capacity(anchors.len());
    let mut probe_idx: Vec<usize> = Vec::new();
    for a in &anchors {
        let inner_too_big = a.inner.len() > 400 || a.inner.contains('<');
        if !is_http_url(&a.href) || inner_too_big {
            decisions.push(None);
            continue;
        }
        match link_kind_of(&a.href) {
            LinkKind::Image => decisions.push(Some(Upgrade::Image)),
            LinkKind::Video => decisions.push(Some(Upgrade::Video)),
            LinkKind::Audio => decisions.push(Some(Upgrade::Audio)),
            LinkKind::NotImage => decisions.push(None),
            LinkKind::Unknown => {
                decisions.push(None);
                probe_idx.push(decisions.len() - 1);
            }
        }
    }
    // Ambiguous URLs: probe in parallel, capped.
    let probes: Vec<(usize, &str)> = probe_idx
        .iter()
        .take(16)
        .map(|&idx| (idx, anchors[idx].href.as_str()))
        .collect();
    let mut results: std::collections::HashMap<usize, bool> =
        std::collections::HashMap::with_capacity(probes.len());
    if !probes.is_empty() {
        let mut handles = Vec::with_capacity(probes.len());
        for (idx, url) in probes {
            let url = url.to_string();
            handles.push(std::thread::spawn(move || (idx, probe_remote_link(&url))));
        }
        for h in handles {
            if let Ok((idx, outcome)) = h.join() {
                results.insert(idx, outcome.is_some());
            }
        }
    }
    for &idx in &probe_idx {
        if results.get(&idx).copied().unwrap_or(false) {
            decisions[idx] = Some(Upgrade::Image);
        }
    }
    // Rebuild the document in one pass over segments.
    let mut out = String::with_capacity(html.len() + 64);
    let mut cursor = 0usize;
    for (idx, a) in anchors.iter().enumerate() {
        let Some(upgrade) = decisions[idx] else { continue };
        out.push_str(&html[cursor..a.start]);
        match upgrade {
            Upgrade::Image => {
                let alt = strip_tags(&a.inner);
                let alt = alt.trim();
                let alt: String = alt
                    .chars()
                    .take(160)
                    .map(|c| if c == '"' { '\'' } else { c })
                    .collect();
                out.push_str("<img src=\"");
                out.push_str(&to_fetch_url(&a.href));
                out.push_str("\" alt=\"");
                out.push_str(&alt);
                out.push_str("\">");
            }
            Upgrade::Video | Upgrade::Audio => {
                // Media links get an inline player (§6.6). No JS upgrades
                // these: a markdown link that names a media file *is* the
                // player request.
                let tag = if upgrade == Upgrade::Video { "video" } else { "audio" };
                out.push('<');
                out.push_str(tag);
                out.push_str(" controls preload=\"metadata\" src=\"");
                out.push_str(&a.href);
                out.push_str("\">");
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
        cursor = a.end;
    }
    if cursor == 0 {
        return html;
    }
    out.push_str(&html[cursor..]);
    out
}

/// Serve the app's own vendored assets (KaTeX: JS, CSS, fonts) over the same
/// custom protocol. The view has an opaque origin, so a bare `mdview://` src
/// is refused by WebView2 — assets use the http://mdview.localhost/asset/...
/// form, which this handler owns. Everything is compiled into the binary, so
/// math renders with no network at all.
/// Gzip wrapper around a raw DEFLATE stream: 10-byte header, deflate body,
/// 8-byte trailer. We verify the magic, skip the header, and let miniz stop at
/// the end of the stream (the CRC/ISIZE trailer is simply trailing bytes we
/// never look at — integrity is guaranteed by the test suite round-tripping
/// every vendored blob, not by re-checking the CRC at runtime).
fn gunzip(gz: &[u8]) -> Option<Vec<u8>> {
    if gz.len() < 18 || gz[0] != 0x1f || gz[1] != 0x8b {
        return None;
    }
    miniz_oxide::inflate::decompress_to_vec(&gz[10..]).ok()
}

/// Memoized decompression cache. Holds at most one inflated asset: the large
/// one (mermaid) is expensive to re-inflate on every diagram, but we refuse to
/// keep it resident longer than needed. `None` means nothing is cached, which is
/// the state for the entire life of a session that never opens a diagram.
static ASSET_CACHE: Mutex<Option<(String, Arc<Vec<u8>>)>> = Mutex::new(None);

/// Serve `name` from a gzipped vendor blob, inflating (and memoizing) on first
/// use. The cache keeps a single entry; requesting a different asset replaces
/// it, so peak extra memory is one inflated script rather than every asset
/// ever touched.
fn gz_asset(name: &str, gz: &'static [u8], ctype: &'static str) -> Option<http::Response<Cow<'static, [u8]>>> {
    if let Ok(guard) = ASSET_CACHE.lock() {
        if let Some((cached_name, body)) = guard.as_ref() {
            if cached_name == name {
                return Some(media_response(200, ctype, body.as_ref().clone()));
            }
        }
    }
    let inflated = gunzip(gz)?;
    let body = Arc::new(inflated);
    if let Ok(mut guard) = ASSET_CACHE.lock() {
        *guard = Some((name.to_string(), Arc::clone(&body)));
    }
    Some(media_response(200, ctype, body.as_ref().clone()))
}

/// Drop the inflated-asset cache. Called when the page reports that no diagram
/// or math document is open any more, so a long reading session returns to its
/// near-idle footprint.
fn release_asset_cache() {
    if let Ok(mut guard) = ASSET_CACHE.lock() {
        *guard = None;
    }
}

/// Serve the app's own vendored assets (KaTeX: JS, CSS, fonts; mermaid: JS)
/// over the same custom protocol. The view has an opaque origin, so a bare
/// `mdview://` src is refused by WebView2 — assets use the
/// http://mdview.localhost/asset/... form, which this handler owns.
/// Everything is compiled into the binary, so math and diagrams render with no
/// network at all. JS/CSS are stored gzipped (see tools/vendor-assets.py).
fn serve_app_asset(uri: &str) -> Option<http::Response<Cow<'static, [u8]>>> {
    let rest = uri.split_once("/asset/")?.1;
    let name = rest.split(['?', '#']).next().unwrap_or(rest);
    // Fonts are referenced relatively by the stylesheet, and the page has no
    // base URL to resolve them against — so hand out absolute paths.
    if let Some(f) = name.strip_prefix("katex/fonts/") {
        let body: &'static [u8] = match f {
            "KaTeX_AMS-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_AMS-Regular.woff2").as_slice(),
            "KaTeX_Caligraphic-Bold.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Caligraphic-Bold.woff2").as_slice(),
            "KaTeX_Caligraphic-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Caligraphic-Regular.woff2").as_slice(),
            "KaTeX_Fraktur-Bold.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Fraktur-Bold.woff2").as_slice(),
            "KaTeX_Fraktur-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Fraktur-Regular.woff2").as_slice(),
            "KaTeX_Main-Bold.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Main-Bold.woff2").as_slice(),
            "KaTeX_Main-BoldItalic.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Main-BoldItalic.woff2").as_slice(),
            "KaTeX_Main-Italic.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Main-Italic.woff2").as_slice(),
            "KaTeX_Main-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Main-Regular.woff2").as_slice(),
            "KaTeX_Math-BoldItalic.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Math-BoldItalic.woff2").as_slice(),
            "KaTeX_Math-Italic.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Math-Italic.woff2").as_slice(),
            "KaTeX_SansSerif-Bold.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_SansSerif-Bold.woff2").as_slice(),
            "KaTeX_SansSerif-Italic.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_SansSerif-Italic.woff2").as_slice(),
            "KaTeX_SansSerif-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_SansSerif-Regular.woff2").as_slice(),
            "KaTeX_Script-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Script-Regular.woff2").as_slice(),
            "KaTeX_Size1-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Size1-Regular.woff2").as_slice(),
            "KaTeX_Size2-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Size2-Regular.woff2").as_slice(),
            "KaTeX_Size3-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Size3-Regular.woff2").as_slice(),
            "KaTeX_Size4-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Size4-Regular.woff2").as_slice(),
            "KaTeX_Typewriter-Regular.woff2" => include_bytes!("../frontend/vendor/katex/fonts/KaTeX_Typewriter-Regular.woff2").as_slice(),
            _ => return None,
        };
        return Some(media_response(200, "font/woff2", body.to_vec()));
    }
    match name {
        "katex/katex.min.js" => gz_asset(
            name,
            include_bytes!("../frontend/vendor/katex/katex.min.js.gz"),
            "text/javascript",
        ),
        "mermaid/mermaid.min.js" => gz_asset(
            name,
            include_bytes!("../frontend/vendor/mermaid/mermaid.min.js.gz"),
            "text/javascript",
        ),
        "codemirror/codemirror.min.js" => gz_asset(
            name,
            include_bytes!("../frontend/vendor/codemirror.min.js.gz"),
            "text/javascript",
        ),
        "katex/katex.min.css" => {
            // Fonts are referenced relatively by the stylesheet, and the page
            // has no base URL to resolve them against, so they must be absolute.
            let css = String::from_utf8(gunzip(include_bytes!(
                "../frontend/vendor/katex/katex.min.css.gz"
            ))?)
            .ok()?
            .replace(
                "url(fonts/",
                "url(http://mdview.localhost/asset/katex/fonts/",
            );
            Some(media_response(200, "text/css", css.into_bytes()))
        }
        _ => None,
    }
}

/// Serve local media from a /local/ URL (http://mdview.localhost form):
/// images/video/audio only, size-capped, and confined to granted open roots
/// exactly like the navigation handler, `open_path` and the native renderer.
fn serve_local_media(uri: &str) -> http::Response<Cow<'static, [u8]>> {
    let fail = || media_response(404, "text/plain", b"not found".to_vec());
    let Some(path) = decode_local_media_url(uri) else {
        return fail();
    };
    // Document content must never make the app read media outside a folder
    // the user actually opened. A crafted `file:///...` or mdview.localhost
    // URL is just as untrusted as any other markdown link.
    if !path_is_within_open_roots(&path) {
        return fail();
    }
    let ctype = match media_content_type(&ext_of(&path)) {
        Some(c) => c,
        None => return fail(),
    };
    let meta = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() && m.len() <= MAX_MEDIA_BYTES => m,
        _ => return fail(),
    };
    let _ = meta;
    match std::fs::read(&path) {
        Ok(bytes) if (bytes.len() as u64) <= MAX_MEDIA_BYTES => media_response(200, ctype, bytes),
        _ => fail(),
    }
}

/* ================= IPC: JS -> Rust ================= */

/// Lock the process-wide document store. The DB is one connection behind a
/// mutex; every command is local and indexed, so reads are microseconds and a
/// save is low milliseconds.
fn db_lock() -> Result<std::sync::MutexGuard<'static, db::Store>, String> {
    db::store().and_then(|m| m.lock().map_err(|_| "document database lock poisoned".to_string()))
}

/// Stored annotations for the document the native window opens, keyed exactly
/// like the WebView's auto-save (source kind + reference) so both windows find
/// the same document row.
#[cfg(feature = "native")]
fn native_document_id(source: &str, base: &str) -> Option<i64> {
    let is_url = |s: &str| s.starts_with("http") || s.starts_with("file://");
    let (kind, reference) = if !source.is_empty() {
        (if is_url(source) { "url" } else { "file" }, source)
    } else if is_url(base) {
        ("url", base)
    } else if !base.is_empty() {
        ("file", base)
    } else {
        return None;
    };
    let store = db::store().ok()?;
    let store = store.lock().ok()?;
    store.document_id(kind, reference).ok().flatten()
}

fn handle_ipc(body: &str, proxy: &tao::event_loop::EventLoopProxy<UserEvent>) {
    let v: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return,
    };
    // Capability check first, before any command is even named. The token is
    // generated per launch and injected into the app's own bootstrap script;
    // document markup never sees it because raw HTML is sanitized and cannot
    // execute. A message without the exact token is not from our page.
    if !ipc_authorized(&v) {
        return;
    }
    // `id` is the bridge's request-correlation key — it is NOT a document id.
    // Payload keys must never carry `id` (see `doc_id` below); if one ever
    // does, the answer is routed to a nonexistent pending entry and the JS
    // promise hangs with no error. Keep this strict.
    let cmd = v.get("cmd").and_then(|c| c.as_str()).unwrap_or("").to_string();
    let id = v.get("id").and_then(|c| c.as_str()).unwrap_or("").to_string();
    match cmd.as_str() {
        "render" => {
            // Typical pastes render in well under a millisecond; answer inline.
            let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let base = v.get("base").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let base_opt = if base.trim().is_empty() { None } else { Some(base.as_str()) };
            let html = render_markdown_to_html(&text, base_opt);
            let js = format!(
                "window.__mdview_ipc_result && window.__mdview_ipc_result({}, true, {});",
                serde_json::to_string(&id).unwrap_or("\"\"".into()),
                serde_json::to_string(&html).unwrap_or("\"\"".into())
            );
            let _ = proxy.send_event(UserEvent::IpcEval(js));
        }
        "blocks" => {
            // Source line extents of every top-level markdown block, for the
            // editor's click-to-edit mapping. Line coordinates, not bytes —
            // JS pages are UTF-16 and will do its own offset math.
            let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let truncated = truncate_str(&text, MAX_MD_BYTES);
            let spans = block_spans(truncated);
            let json = serde_json::to_string(&spans).unwrap_or_else(|_| "[]".into());
            let js = format!(
                "window.__mdview_ipc_result && window.__mdview_ipc_result({}, true, {});",
                serde_json::to_string(&id).unwrap_or("\"\"".into()),
                json
            );
            let _ = proxy.send_event(UserEvent::IpcEval(js));
        }
        "read_file" => {
            let path = v.get("path").and_then(|t| t.as_str()).unwrap_or("").to_string();
            // A pasted/typed path is a user action: it becomes an open root,
            // so links inside the opened document can reach its neighbours.
            grant_open_root(&path);
            let p2 = proxy.clone();
            std::thread::spawn(move || {
                send_ipc_result(&p2, &id, read_file_limited(&path, MAX_MD_BYTES));
            });
        }
        "fetch_url" => {
            let url = v.get("url").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let p2 = proxy.clone();
            std::thread::spawn(move || {
                send_ipc_result(&p2, &id, fetch_url_text(&url));
            });
        }
        "fullscreen" => {
            let _ = proxy.send_event(UserEvent::ToggleFullscreen(id));
        }
        "confirm_close" => {
            // The page has flushed pending edits; exiting is now safe.
            let _ = proxy.send_event(UserEvent::ConfirmClose);
        }
        "release_asset" => {
            // Nothing diagram- or math-shaped is open any more: drop the
            // inflated asset so idle memory returns to baseline.
            release_asset_cache();
        }
        "open_path" => {
            // Clicked a local file link (http://mdview.localhost/local/... —
            // JS already preventDefaulted).
            // Docs open as a new tab; media opens in the default app.
            let url = v.get("url").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let p2 = proxy.clone();
            std::thread::spawn(move || {
                let res: Result<String, String> = (|| {
                    let path = decode_local_media_url(&url).ok_or("bad link".to_string())?;
                    // Confinement: a link in a document may only open files in
                    // a folder the user actually opened. Without this, one
                    // crafted link can launch or read anything on disk.
                    if !path_is_within_open_roots(&path) {
                        return Err("blocked: outside the document's folder".into());
                    }
                    if is_doc_path(&path) {
                        let text = read_file_limited(&path, MAX_MD_BYTES)?;
                        Ok(serde_json::to_string(&json!({
                            "text": text,
                            "name": short_name(&path),
                            "base": parent_dir_of(&path),
                            "source": path,
                        }))
                        .unwrap_or_default())
                    } else {
                        if is_launchable_path(&path) {
                            return Err("blocked: document links cannot launch programs".into());
                        }
                        open_external(&path)?;
                        Ok("{\"opened\":true}".to_string())
                    }
                })();
                send_ipc_result(&p2, &id, res);
            });
        }
        "clipboard_files" => {
            // CF_HDROP: real paths of files copied in Explorer — the only
            // way a pasted file can bring its directory (and images) along.
            let p2 = proxy.clone();
            std::thread::spawn(move || {
                send_ipc_result(&p2, &id, clipboard_docs_json());
            });
        }
        "clipboard_text" => {
            // WebView2's navigator.clipboard.read() is permission-blocked in
            // the app, so the Paste button reads the clipboard via Win32 in
            // this process instead (same pattern as clipboard_files).
            let p2 = proxy.clone();
            std::thread::spawn(move || {
                send_ipc_result(&p2, &id, clipboard_text());
            });
        }
        "pick_file" => {
            // Needs the UI thread: modal dialog, owner window, z-order.
            let _ = proxy.send_event(UserEvent::PickFile { id });
        }
        "save_prefs" => {
            let payload = serde_json::to_string(&v).unwrap_or_default();
            save_prefs_json(&payload);
            let js = format!(
                "window.__mdview_ipc_result && window.__mdview_ipc_result({}, true, true);",
                serde_json::to_string(&id).unwrap_or("\"\"".into())
            );
            let _ = proxy.send_event(UserEvent::IpcEval(js));
        }
        "save_document" | "auto_save_document" => {
            // The bridge reserves `id` for request correlation — payload keys
            // must never carry it. Document ids travel as `doc_id`.
            let doc_id = v.get("doc_id").and_then(|x| x.as_i64());
            let title = v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let base = v.get("base").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let source_kind = v.get("source_kind").and_then(|x| x.as_str()).unwrap_or("paste").to_string();
            let source_ref = v.get("source_ref").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let res = db_lock()
                .and_then(|s| {
                    // An auto-save carrying a saved-document id updates that
                    // same row instead of inserting a new one each commit.
                    let r = if cmd == "auto_save_document" {
                        match doc_id {
                            Some(id) => s.save(Some(id), &title, &text, &base, &source_kind, &source_ref),
                            None => s.auto_save(&title, &text, &base, &source_kind, &source_ref),
                        }
                    } else {
                        s.save(doc_id, &title, &text, &base, &source_kind, &source_ref)
                    };
                    r.map_err(|e| e.to_string())
                })
                .and_then(|d| serde_json::to_string(&d).map_err(|e| e.to_string()));
            if res.is_ok() {
                // A saved document's base is where the user opened it; links
                // in it stay confined to that folder after a restart too.
                grant_open_root(&base);
            }
            send_ipc_result(&proxy, &id, res);
        }
        "open_document" => {
            let doc_id = v.get("doc_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let res = db_lock()
                .and_then(|s| s.open_document(doc_id).map_err(|e| e.to_string()))
                .and_then(|d| serde_json::to_string(&d).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "search_documents" => {
            let query = v.get("query").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let limit = v
                .get("limit")
                .and_then(|x| x.as_u64())
                .unwrap_or(db::DEFAULT_SEARCH_LIMIT as u64) as usize;
            let res = db_lock()
                .and_then(|s| s.search(&query, limit).map_err(|e| e.to_string()))
                .and_then(|hits| serde_json::to_string(&hits).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "recent_documents" => {
            let limit = v
                .get("limit")
                .and_then(|x| x.as_u64())
                .unwrap_or(db::DEFAULT_RECENT_LIMIT as u64) as usize;
            let res = db_lock()
                .and_then(|s| s.recent(limit).map_err(|e| e.to_string()))
                .and_then(|docs| serde_json::to_string(&docs).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "rename_document" => {
            let doc_id = v.get("doc_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let title = v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let res = db_lock()
                .and_then(|s| s.rename(doc_id, &title).map_err(|e| e.to_string()))
                .and_then(|ok| serde_json::to_string(&ok).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "delete_document" => {
            let doc_id = v.get("doc_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let res = db_lock()
                .and_then(|s| s.delete(doc_id).map_err(|e| e.to_string()))
                .and_then(|ok| serde_json::to_string(&ok).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "annotation_list" => {
            let doc_id = v.get("doc_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let res = db_lock()
                .and_then(|s| s.annotation_list(doc_id).map_err(|e| e.to_string()))
                .and_then(|rows| serde_json::to_string(&rows).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        // The bridge reserves `id` for request correlation — annotation ids
        // travel as `annotation_id`, never `id`.
        "annotation_add" => {
            let doc_id = v.get("doc_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let exact = v.get("exact").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let prefix = v.get("prefix").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let suffix = v.get("suffix").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let start = v.get("start").and_then(|x| x.as_i64()).unwrap_or(-1);
            let end = v.get("end").and_then(|x| x.as_i64()).unwrap_or(-1);
            let color = v.get("color").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let note = v.get("note").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let res = db_lock()
                .and_then(|s| {
                    s.annotation_add(doc_id, &exact, &prefix, &suffix, start, end, &color, &note)
                        .map_err(|e| e.to_string())
                })
                .and_then(|a| serde_json::to_string(&a).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "annotation_update" => {
            let aid = v.get("annotation_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let color = v.get("color").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let note = v.get("note").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let res = db_lock()
                .and_then(|s| s.annotation_update(aid, &color, &note).map_err(|e| e.to_string()))
                .and_then(|ok| serde_json::to_string(&ok).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "annotation_refresh_anchor" => {
            // System path: re-resolved offsets/context/state after a re-render.
            // `exact` is not accepted — the stored quote is never rewritten.
            let aid = v.get("annotation_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let prefix = v.get("prefix").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let suffix = v.get("suffix").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let start = v.get("start").and_then(|x| x.as_i64()).unwrap_or(-1);
            let end = v.get("end").and_then(|x| x.as_i64()).unwrap_or(-1);
            let state = v.get("state").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let res = db_lock()
                .and_then(|s| {
                    s.annotation_refresh_anchor(aid, &prefix, &suffix, start, end, &state)
                        .map_err(|e| e.to_string())
                })
                .and_then(|ok| serde_json::to_string(&ok).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "annotation_delete" => {
            let aid = v.get("annotation_id").and_then(|x| x.as_i64()).unwrap_or(-1);
            let res = db_lock()
                .and_then(|s| s.annotation_delete(aid).map_err(|e| e.to_string()))
                .and_then(|ok| serde_json::to_string(&ok).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "find_similar" => {
            let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let source_ref = v.get("source_ref").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let res = db_lock()
                .and_then(|s| s.find_similar(&text, &source_ref).map_err(|e| e.to_string()))
                .and_then(|m| serde_json::to_string(&m).map_err(|e| e.to_string()));
            send_ipc_result(&proxy, &id, res);
        }
        "set_title" => {
            let title = v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let _ = proxy.send_event(UserEvent::SetTitle(title));
            let js = format!(
                "window.__mdview_ipc_result && window.__mdview_ipc_result({}, true, true);",
                serde_json::to_string(&id).unwrap_or("\"\"".into())
            );
            let _ = proxy.send_event(UserEvent::IpcEval(js));
        }
        _ => {}
    }
}

/// Per-launch capability for the IPC bridge. `RandomState` is seeded from the
/// OS, so two hashes of fixed constants yield 128 unpredictable bits without a
/// new dependency. It is not a cryptographic secret; it is an unguessable,
/// unreadable-from-markup value that closes the "document markup drives IPC"
/// path.
fn ipc_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let mut a = std::collections::hash_map::RandomState::new().build_hasher();
        a.write_u64(0x9e37_79b9_7f4a_7c15);
        let mut b = std::collections::hash_map::RandomState::new().build_hasher();
        b.write_u64(0xd1b5_4a32_d192_ed03);
        format!("{:016x}{:016x}", a.finish(), b.finish())
    })
}

/// The whole authority check for one IPC message, in one place.
fn ipc_authorized(v: &serde_json::Value) -> bool {
    v.get("token").and_then(|t| t.as_str()) == Some(ipc_token())
}

/// JS run when the OS asks the window to close: give the page one chance to
/// flush or veto, then ask the host to confirm. The launch token is a global
/// whose *name* is the token itself (`frontend/index.html` assigns it in
/// bracket form and `build_html` substitutes the placeholder), so it must be
/// interpolated here. A dot property would be a syntax error whenever the
/// random token starts with a digit.
fn close_script() -> String {
    let token = ipc_token();
    format!(
        "if(window.__mdview_before_close){{\
           Promise.resolve(window.__mdview_before_close()).catch(function(){{\
             if(window.ipc){{window.ipc.postMessage(JSON.stringify({{cmd:'confirm_close',id:'close',token:window[\"{token}\"]}}));}}\
           }});\
         }}else if(window.ipc){{\
           window.ipc.postMessage(JSON.stringify({{cmd:'confirm_close',id:'close',token:window[\"{token}\"]}}));\
         }}"
    )
}

fn send_ipc_result(
    proxy: &tao::event_loop::EventLoopProxy<UserEvent>,
    id: &str,
    res: Result<String, String>,
) {
    let js = match res {
        Ok(text) => format!(
            "window.__mdview_ipc_result && window.__mdview_ipc_result({}, true, {});",
            serde_json::to_string(&id).unwrap_or("\"\"".into()),
            serde_json::to_string(&text).unwrap_or("\"\"".into())
        ),
        Err(e) => format!(
            "window.__mdview_ipc_result && window.__mdview_ipc_result({}, false, {});",
            serde_json::to_string(&id).unwrap_or("\"\"".into()),
            serde_json::to_string(&e).unwrap_or("\"error\"".into())
        ),
    };
    let _ = proxy.send_event(UserEvent::IpcEval(js));
}

/// Directories the user has actually opened content from. A local link inside
/// a document may only reach into these roots, so document content can never
/// make the app read or launch an arbitrary file elsewhere on disk. Grants
/// come exclusively from user-initiated opens: argv, OS drag-drop, the file
/// picker, a pasted path that the page asked us to read, and every tab Rust
/// opens itself. `resolve_file_ref`'s parent-directory fallback obeys the same
/// roots, so resolution can never propose a path this policy would reject.
#[cfg(not(test))]
static OPEN_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
// Tests are independent scenarios running in parallel in one process, so a
// grant in one must never leak into another (that made "outside the roots"
// assertions depend on scheduling). Each test thread gets its own roots;
// production keeps the single process-wide set above.
#[cfg(test)]
thread_local! {
    static OPEN_ROOTS: std::cell::RefCell<Vec<PathBuf>> = std::cell::RefCell::new(Vec::new());
}
const MAX_OPEN_ROOTS: usize = 32;

/// Run `f` on the current root set: process-global in production, per-thread
/// under `cfg(test)`.
fn with_open_roots<R>(f: impl FnOnce(&mut Vec<PathBuf>) -> R) -> Option<R> {
    #[cfg(test)]
    {
        Some(OPEN_ROOTS.with(|r| f(&mut r.borrow_mut())))
    }
    #[cfg(not(test))]
    {
        OPEN_ROOTS.lock().ok().map(|mut r| f(&mut r))
    }
}

/// Record the directory a user just opened something from. Only that
/// directory is granted: links may reach files the document's author could
/// reasonably ship next to the document, and nothing above it. The path is
/// canonicalised so a symlink cannot make a granted folder alias another one.
fn grant_open_root(path_or_dir: &str) {
    if path_or_dir.contains("://") {
        return;
    }
    let p = Path::new(path_or_dir.trim());
    let dir = if p.is_dir() { p } else { p.parent().unwrap_or(p) };
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_path(dir));
    let _ = with_open_roots(|roots| {
        if dir.as_os_str().is_empty() || roots.iter().any(|r| r == &dir) {
            return;
        }
        roots.push(dir);
        if roots.len() > MAX_OPEN_ROOTS {
            roots.remove(0);
        }
    });
}

/// Comparison key for a path. Windows paths are case-insensitive and accept
/// both separators; other platforms compare exactly. `canonicalize` supplies a
/// `\\?\` prefix on Windows, which both sides of the comparison share.
fn path_key(p: &Path) -> String {
    // Only Windows has two separators. On Unix '\' is an ordinary filename
    // byte, and translating it here would alias distinct paths (`/a\b` vs
    // `/a/b`) inside the confinement check.
    #[cfg(windows)]
    let s = p.to_string_lossy().replace('\\', "/");
    #[cfg(not(windows))]
    let s = p.to_string_lossy();
    let s = s.trim_end_matches('/').to_string();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

/// True when `target` sits inside a granted root. Canonicalising the target
/// resolves symlinks before the check, and the separator boundary stops
/// `C:\docs2` from matching a grant for `C:\docs`.
fn path_is_within_open_roots(target: &str) -> bool {
    let raw = Path::new(target.trim());
    let target = std::fs::canonicalize(raw).unwrap_or_else(|_| normalize_path(raw));
    let t = path_key(&target);
    with_open_roots(|roots| {
        roots.iter().any(|root| {
            let r = path_key(root);
            t == r || t.starts_with(&format!("{r}/"))
        })
    })
    .unwrap_or(false)
}

/// Read at most `max` bytes from a stream. One extra byte is read so an
/// oversized body is detected rather than silently truncated, and the stream
/// is never drained past that byte.
fn read_bytes_capped<R: Read>(mut reader: R, max: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take(max as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    if buf.len() > max {
        return Err(format!("too large (> {} MB)", max / 1024 / 1024));
    }
    Ok(buf)
}

fn read_file_limited(path: &str, max: usize) -> Result<String, String> {
    let clean = path.trim().trim_matches(|c| c == '"' || c == '\'');
    let p = PathBuf::from(clean);
    let meta = std::fs::metadata(&p).map_err(|e| format!("cannot stat file: {e}"))?;
    if !meta.is_file() {
        return Err("not a file".into());
    }
    // Exactly `max` is the limit: anything larger is an error, never a
    // silently truncated document.
    if meta.len() > max as u64 {
        return Err(format!("file too large (> {} MB)", max / 1024 / 1024));
    }
    let f = std::fs::File::open(&p).map_err(|e| format!("cannot open: {e}"))?;
    let mut buf = Vec::new();
    // max+1 catches a file that grew between the stat and the read.
    f.take(max as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read: {e}"))?;
    if buf.len() > max {
        return Err(format!("file too large (> {} MB)", max / 1024 / 1024));
    }
    // Binary guard: NUL byte in first 8KB => almost certainly not markdown.
    if buf.iter().take(8192).any(|&b| b == 0) {
        return Err("binary file — not markdown".into());
    }
    String::from_utf8(buf).map_err(|_| "file is not valid UTF-8 text".to_string())
}

fn fetch_url_text(url: &str) -> Result<String, String> {
    let url = url.trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("only http(s) URLs are fetched".into());
    }
    let mut resp = ureq::get(&url)
        .header("User-Agent", "mdview/0.1")
        .header("Accept", "text/markdown,text/plain,text/*;q=0.9,*/*;q=0.5")
        .call()
        .map_err(|e| format!("fetch failed: {e}"))?;
    if let Some(len) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
    {
        if len > MAX_FETCH_BYTES {
            return Err(format!("URL too large (> {} MB)", MAX_FETCH_BYTES / 1024 / 1024));
        }
    }
    // content-length is optional and attacker-controlled, so the real bound
    // is enforced while streaming: at most MAX+1 bytes are read.
    let body = read_bytes_capped(resp.body_mut().as_reader(), MAX_FETCH_BYTES)?;
    if body.iter().take(8192).any(|&b| b == 0) {
        return Err("URL did not return text".into());
    }
    String::from_utf8(body).map_err(|_| "URL did not return text (invalid UTF-8)".into())
}

/* ================= startup docs / open args ================= */

struct InitialDoc {
    name: String,
    text: String,
    base: String,
    /// Full source path/URL, when the document came from one. The internal
    /// database uses it as a stable alias for the same file or page.
    source: String,
}

fn resolve_open_arg(arg: &str) -> InitialDoc {
    let t = arg.trim().trim_matches(|c| c == '"' || c == '\'');
    if t.starts_with("http://") || t.starts_with("https://") {
        return match fetch_url_text(t) {
            Ok(text) => InitialDoc { name: short_name(t), text, base: t.to_string(), source: t.to_string() },
            Err(e) => InitialDoc {
                name: "error".into(),
                text: format!("# Could not fetch URL\n\n`{}`\n\n{}", t, e),
                base: String::new(),
                source: String::new(),
            },
        };
    }
    let p = PathBuf::from(t);
    if p.exists() {
        return match read_file_limited(t, MAX_MD_BYTES) {
            Ok(text) => InitialDoc { name: short_name(t), text, base: parent_dir_of(t), source: t.to_string() },
            Err(e) => InitialDoc {
                name: "error".into(),
                text: format!("# Could not open file\n\n`{}`\n\n{}", t, e),
                base: String::new(),
                source: String::new(),
            },
        };
    }
    // Bare markdown passed on the command line.
    InitialDoc { name: "pasted".into(), text: t.to_string(), base: String::new(), source: String::new() }
}

fn read_path_as_doc(path: &PathBuf) -> Option<InitialDoc> {
    let s = path.to_string_lossy().to_string();
    read_file_limited(&s, MAX_MD_BYTES)
        .ok()
        .map(|text| {
            grant_open_root(&s);
            InitialDoc { name: short_name(&s), text, base: parent_dir_of(&s), source: s.clone() }
        })
}

/* ============ paths -> docs (drops / clipboard / file dialog) ============ */
// Every native entry point (drag-drop, CF_HDROP paste, file dialog) lands
// here: real filesystem paths in, docs-with-base out. The base is what makes
// relative images resolve — Rust serves them through http://mdview.localhost.

#[derive(serde::Serialize)]
struct DocPayload {
    text: String,
    name: String,
    base: String,
    /// Full path/URL for the internal database's source alias.
    source: String,
}

fn docs_from_paths(paths: &[PathBuf]) -> Vec<DocPayload> {
    let mut docs = Vec::new();
    for p in paths {
        if p.is_dir() {
            collect_md(p, 0, &mut docs);
        } else {
            push_doc(p, &mut docs);
        }
        if docs.len() >= MAX_DOC_BATCH {
            break;
        }
    }
    docs
}

fn push_doc(p: &Path, docs: &mut Vec<DocPayload>) {
    if docs.len() >= MAX_DOC_BATCH {
        return;
    }
    let s = p.to_string_lossy().to_string();
    if !is_doc_path(&s) {
        return;
    }
    if let Ok(text) = read_file_limited(&s, MAX_MD_BYTES) {
        grant_open_root(&s);
        docs.push(DocPayload { text, name: short_name(&s), base: parent_dir_of(&s), source: s.clone() });
    }
}

/// Markdown files in a dropped folder: top level, then one level down
/// (paper.md / sub/paper.md), capped — a huge tree must not become 50 tabs.
fn collect_md(dir: &Path, depth: u8, docs: &mut Vec<DocPayload>) {
    if docs.len() >= MAX_DOC_BATCH {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut items: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if docs.len() >= MAX_DOC_BATCH {
            return;
        }
        if p.is_dir() {
            if depth < 1 {
                collect_md(&p, depth + 1, docs);
            }
        } else {
            push_doc(&p, docs);
        }
    }
}

/// Outcome of a capped text read.
#[cfg(any(unix, test))]
#[derive(Debug, PartialEq, Eq)]
enum CappedText {
    /// The stream ended within the cap. Invalid UTF-8 becomes U+FFFD, the
    /// same lossy policy as the Win32 UTF-16 clipboard read.
    Text(String),
    /// The stream holds more than the cap.
    TooLarge,
}

/// Read at most `cap` bytes of text from `reader`.
///
/// At most `cap + 1` bytes are ever pulled from the reader: an oversized
/// stream is detected by that one extra byte instead of being buffered whole
/// and truncated afterwards. Exactly `cap` bytes is accepted - the boundary
/// the Win32 clipboard read enforces with MAX_MD_BYTES. IO failures surface as
/// the `Err` of the result, so callers can tell them from `TooLarge`.
#[cfg(any(unix, test))]
fn read_capped<R: Read>(mut reader: R, cap: usize) -> std::io::Result<CappedText> {
    let mut buf = Vec::new();
    reader.by_ref().take(cap as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > cap {
        return Ok(CappedText::TooLarge);
    }
    Ok(CappedText::Text(String::from_utf8_lossy(&buf).into_owned()))
}

/// One clipboard tool's outcome, so callers can tell "missing or failed"
/// (try the next tool) from "produced too much" (a final error).
#[cfg(unix)]
enum ToolOutcome {
    Text(String),
    /// The tool could not be spawned, exited non-zero, or its output could
    /// not be read: another tool may still serve the clipboard.
    Unusable,
    /// The tool ran but its output exceeded the cap.
    TooLarge,
}

/// Run a clipboard tool, streaming its stdout through `read_capped`.
///
/// Spawn failures and non-zero exits are `Unusable`; oversized output is
/// `TooLarge`, a real answer from a working tool that must never fall through
/// to a tool which would truncate it.
#[cfg(unix)]
fn run_text_tool(cmd: &str, args: &[&str], cap: usize) -> ToolOutcome {
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new(cmd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return ToolOutcome::Unusable;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.wait();
        return ToolOutcome::Unusable;
    };
    match read_capped(stdout, cap) {
        Ok(CappedText::TooLarge) => {
            // Stop the producer rather than wait on a child that may be
            // blocked writing the rest of its oversized output.
            let _ = child.kill();
            let _ = child.wait();
            ToolOutcome::TooLarge
        }
        Ok(CappedText::Text(text)) => {
            if child.wait().map(|s| s.success()).unwrap_or(false) {
                ToolOutcome::Text(text)
            } else {
                ToolOutcome::Unusable
            }
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            ToolOutcome::Unusable
        }
    }
}

/// Read the text on the Windows clipboard directly, in the caller's process.
/// WebView2's navigator.clipboard.read() is permission-blocked here, so the
/// Paste button goes through Win32 like every other native read in the app.
#[cfg(target_os = "windows")]
fn clipboard_text() -> Result<String, String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13; // CF_UNICODETEXT
    const CF_TEXT: u32 = 1; // CF_TEXT
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("clipboard is busy".into());
        }
        let res = (|| -> Result<String, String> {
            const MAX_CHARS: usize = MAX_MD_BYTES / 2; // UTF-16 code units
            if IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 {
                let h = GetClipboardData(CF_UNICODETEXT);
                if h.is_null() {
                    return Err("clipboard data unavailable".into());
                }
                let p = GlobalLock(h) as *const u16;
                if p.is_null() {
                    return Err("clipboard data unavailable".into());
                }
                // The allocation size is the only real bound: NUL termination
                // is a convention another process may violate, and MAX_CHARS
                // says nothing about what was actually allocated. Build a
                // slice of the block (never past it) and scan that.
                let total_units = GlobalSize(h) / std::mem::size_of::<u16>();
                let scan_units = total_units.min(MAX_CHARS + 1);
                let block = std::slice::from_raw_parts(p, scan_units);
                let res = match block.iter().position(|&c| c == 0) {
                    Some(len) if len <= MAX_CHARS => Ok(String::from_utf16_lossy(&block[..len])),
                    Some(_) => Err("clipboard text too large".into()),
                    None if total_units > MAX_CHARS => Err("clipboard text too large".into()),
                    None => Err("clipboard text is not NUL-terminated".into()),
                };
                let _ = GlobalUnlock(h);
                res
            } else if IsClipboardFormatAvailable(CF_TEXT) != 0 {
                let h = GetClipboardData(CF_TEXT);
                if h.is_null() {
                    return Err("clipboard data unavailable".into());
                }
                let p = GlobalLock(h) as *const u8;
                if p.is_null() {
                    return Err("clipboard data unavailable".into());
                }
                let total_bytes = GlobalSize(h);
                let scan_bytes = total_bytes.min(MAX_MD_BYTES + 1);
                let block = std::slice::from_raw_parts(p, scan_bytes);
                let res = match block.iter().position(|&c| c == 0) {
                    Some(len) if len <= MAX_MD_BYTES => {
                        Ok(String::from_utf8_lossy(&block[..len]).into_owned())
                    }
                    Some(_) => Err("clipboard text too large".into()),
                    None if total_bytes > MAX_MD_BYTES => Err("clipboard text too large".into()),
                    None => Err("clipboard text is not NUL-terminated".into()),
                };
                let _ = GlobalUnlock(h);
                res
            } else {
                Err("no text in the clipboard".into())
            }
        })();
        let _ = CloseClipboard();
        res
    }
}

/// macOS: `pbpaste`, the counterpart of the pbcopy copy path, bounded like
/// the Win32 read.
#[cfg(target_os = "macos")]
fn clipboard_text() -> Result<String, String> {
    match run_text_tool("pbpaste", &[], MAX_MD_BYTES) {
        ToolOutcome::Text(text) => Ok(text),
        ToolOutcome::TooLarge => Err("clipboard text too large".into()),
        ToolOutcome::Unusable => Err("could not read the clipboard".into()),
    }
}

/// Linux: the same tools as the copy path, in read mode.
#[cfg(all(unix, not(target_os = "macos")))]
fn clipboard_text() -> Result<String, String> {
    let tools: [(&str, &[&str]); 3] = [
        // An explicit text type: without it wl-paste emits whatever MIME type
        // sits first on the clipboard (an image, a PDF, ...). "text" matches
        // text/plain;charset=utf-8, then text/plain, then any text MIME.
        ("wl-paste", &["--no-newline", "--type", "text"]),
        ("xclip", &["-selection", "clipboard", "-o"]),
        ("xsel", &["-b", "-o"]),
    ];
    for (cmd, args) in tools {
        match run_text_tool(cmd, args, MAX_MD_BYTES) {
            ToolOutcome::Text(text) => return Ok(text),
            // A working tool answered with too much: never fall through to
            // one that would truncate it.
            ToolOutcome::TooLarge => return Err("clipboard text too large".into()),
            ToolOutcome::Unusable => continue,
        }
    }
    Err("no clipboard tool (install wl-clipboard, xclip or xsel)".into())
}

/// Put text on the system clipboard (the native window's Ctrl+C).
#[cfg(feature = "native")]
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::GlobalFree;
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        const CF_UNICODETEXT: u32 = 13;
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err("clipboard is busy".into());
            }
            let res = (|| -> Result<(), String> {
                if EmptyClipboard() == 0 {
                    return Err("could not clear the clipboard".into());
                }
                let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
                if h.is_null() {
                    return Err("out of memory".into());
                }
                let p = GlobalLock(h) as *mut u16;
                if p.is_null() {
                    let _ = GlobalFree(h);
                    return Err("out of memory".into());
                }
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(h);
                if SetClipboardData(CF_UNICODETEXT, h).is_null() {
                    // Ownership only passes to the clipboard on success.
                    let _ = GlobalFree(h);
                    return Err("could not set the clipboard".into());
                }
                Ok(())
            })();
            let _ = CloseClipboard();
            res
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        let mut child = std::process::Command::new("pbcopy")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        child
            .stdin
            .as_mut()
            .ok_or("no stdin")?
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string())?;
        child.wait().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::io::Write;
        let tools: [(&str, &[&str]); 3] = [
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["-b", "-i"]),
        ];
        for (cmd, args) in tools {
            let Ok(mut child) = std::process::Command::new(cmd)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .spawn()
            else {
                continue;
            };
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().map(|s| s.success()).unwrap_or(false) {
                return Ok(());
            }
        }
        Err("no clipboard tool (install wl-clipboard, xclip or xsel)".into())
    }
}

/// Files copied in Explorer (CF_HDROP) -> their real paths.
#[cfg(target_os = "windows")]
fn clipboard_file_paths() -> Result<Vec<PathBuf>, String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows_sys::Win32::UI::Shell::DragQueryFileW;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("clipboard is busy".into());
        }
        let res = (|| -> Result<Vec<PathBuf>, String> {
            let h = GetClipboardData(CF_HDROP_FMT);
            if h.is_null() {
                return Err("no file in the clipboard".into());
            }
            let count = DragQueryFileW(h, 0xFFFF_FFFF, std::ptr::null_mut(), 0);
            let mut out = Vec::new();
            for i in 0..count {
                let len = DragQueryFileW(h, i, std::ptr::null_mut(), 0);
                let mut buf = vec![0u16; len as usize + 1];
                let got = DragQueryFileW(h, i, buf.as_mut_ptr(), buf.len() as u32);
                if got > 0 {
                    out.push(PathBuf::from(String::from_utf16_lossy(&buf[..got as usize])));
                }
                if out.len() >= MAX_DOC_BATCH {
                    break;
                }
            }
            if out.is_empty() {
                Err("no file in the clipboard".into())
            } else {
                Ok(out)
            }
        })();
        let _ = CloseClipboard();
        res
    }
}

/// macOS: a Finder copy stores a file URL (furl) on the clipboard. pbpaste
/// would only return the file's name, not its path, so ask AppleScript for the
/// POSIX path of the stored file URL.
#[cfg(target_os = "macos")]
fn clipboard_file_paths() -> Result<Vec<PathBuf>, String> {
    let out = std::process::Command::new("osascript")
        .args(["-e", "POSIX path of (the clipboard as «class furl»)"])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("no file in the clipboard".into());
    }
    // Only the one line terminator osascript appends is stripped: a path may
    // legitimately contain (or end in) spaces or newlines.
    let raw = String::from_utf8_lossy(&out.stdout);
    let path = raw.strip_suffix('\n').unwrap_or(&raw);
    let path = path.strip_suffix('\r').unwrap_or(path);
    if path.is_empty() {
        return Err("no file in the clipboard".into());
    }
    Ok(vec![PathBuf::from(path)])
}

/// Linux: not read here. The clipboard tools expose a copied file as a
/// URI-list or a text path, with no desktop-neutral way to turn that into the
/// real path; a pasted path already opens through the paste-a-path rule.
#[cfg(all(unix, not(target_os = "macos")))]
fn clipboard_file_paths() -> Result<Vec<PathBuf>, String> {
    Err("no file in the clipboard".into())
}

fn clipboard_docs_json() -> Result<String, String> {
    let paths = clipboard_file_paths()?;
    let docs = docs_from_paths(&paths);
    if docs.is_empty() {
        return Err("no markdown file in the clipboard".into());
    }
    serde_json::to_string(&docs).map_err(|e| e.to_string())
}

/// The native window handle for a modal dialog owner (0 where the
/// platform's picker has no owner concept).
#[cfg(target_os = "windows")]
fn window_owner(window: &tao::window::Window) -> isize {
    window.hwnd()
}
#[cfg(not(target_os = "windows"))]
fn window_owner(_window: &tao::window::Window) -> isize {
    0
}

/// Native open-file dialog (comdlg32) — the only picker that returns real
/// paths, so Browse gets a directory and images load like every other flow.
#[cfg(target_os = "windows")]
fn pick_file_dialog(owner: isize) -> Result<Vec<PathBuf>, String> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OPENFILENAMEW, OFN_EXPLORER, OFN_FILEMUSTEXIST,
        OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
    };
    let mut buf = vec![0u16; 4096];
    let filter: Vec<u16> =
        "Markdown (*.md;*.markdown;*.txt)\0*.md;*.markdown;*.mdown;*.mkd;*.txt;*.text\0All files (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner as HWND;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.Flags =
        OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY;
    if unsafe { GetOpenFileNameW(&mut ofn) } != 0 {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]);
        if s.is_empty() {
            return Err("cancelled".into());
        }
        return Ok(vec![PathBuf::from(s)]);
    }
    let err = unsafe { CommDlgExtendedError() };
    if err == 0 {
        Err("cancelled".into())
    } else {
        Err(format!("file dialog error {err}"))
    }
}

/// macOS: the system panel through AppleScript, the same external-tool
/// approach as the clipboard's pbcopy.
#[cfg(target_os = "macos")]
fn pick_file_dialog(_owner: isize) -> Result<Vec<PathBuf>, String> {
    let script = r#"set theFiles to (choose file with multiple selections allowed)
set thePaths to {}
repeat with f in theFiles
set end of thePaths to POSIX path of f
end repeat
set AppleScript's text item delimiters to linefeed
return thePaths as text"#;
    let out = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("cancelled".into());
    }
    let paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
        .lines()
        // Only line terminators are stripped: a filename may legitimately
        // start or end with whitespace.
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect();
    if paths.is_empty() {
        Err("no file selected".into())
    } else {
        Ok(paths)
    }
}

/// Linux: the desktop's own picker - zenity (GNOME) or kdialog (KDE), the
/// same external-tool approach as the clipboard's wl-copy/xclip.
#[cfg(all(unix, not(target_os = "macos")))]
fn pick_file_dialog(_owner: isize) -> Result<Vec<PathBuf>, String> {
    let attempts: [(&str, &[&str]); 2] = [
        (
            "zenity",
            &["--file-selection", "--multiple", "--separator=\n", "--title=Open"],
        ),
        (
            "kdialog",
            &["--getopenfilename", ".", "*.md *.txt", "--multiple", "--separate-output"],
        ),
    ];
    for (cmd, args) in attempts {
        let Ok(out) = std::process::Command::new(cmd).args(args).output() else {
            // Not installed: the next picker may still exist.
            continue;
        };
        if !out.status.success() {
            // The picker ran and the user cancelled (or it failed): same
            // answer as the Windows and macOS dialogs, never a second dialog.
            return Err("cancelled".into());
        }
        let paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
            .lines()
            // Only line terminators are stripped: filenames may contain
            // leading or trailing whitespace.
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect();
        return if paths.is_empty() { Err("cancelled".into()) } else { Ok(paths) };
    }
    Err("no file picker (install zenity or kdialog)".into())
}

fn short_name(p: &str) -> String {
    let s = p.replace('\\', "/");
    s.rsplit('/').next().unwrap_or("pasted").chars().take(40).collect()
}

/// JSON for embedding in an inline `<script>`: '<' is escaped as `\u003c`
/// so no document text can close the element, and `JSON.parse` returns the
/// identical value (a hand-edited prefs file can contain the same text).
fn inline_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".into())
        .replace('<', "\\u003c")
}

fn build_html(initial: &InitialDoc) -> String {
    let template = include_str!("../frontend/index.html");
    let init_json = inline_json(&json!({ "name": initial.name, "text": initial.text, "base": initial.base, "source": initial.source }));
    let prefs = serde_json::from_str(&load_prefs_json()).unwrap_or_else(|_| json!({}));
    template
        .replacen("__MDVIEW_INITIAL_JSON__", &init_json, 1)
        .replacen("__MDVIEW_PREFS_JSON__", &inline_json(&prefs), 1)
        .replacen("__MDVIEW_CODE_CSS__", include_str!("../frontend/code-highlight.css"), 1)
        // Harness-only seam: a test driver injects fixture shims here; the
        // shipped page has nothing to add before boot().
        .replacen("__MDVIEW_BOOT_SCRIPT__", "", 1)
        .replace("__MDVIEW_IPC_TOKEN__", ipc_token())
}

/* ================= preferences (Rust-owned file) ================= */
// NOTE: the view is loaded via with_html => opaque origin, where browsers
// refuse to persist localStorage (silently session-only). So prefs live in
// %APPDATA%\mdview\prefs.json, injected at boot, saved via "save_prefs" IPC.

fn prefs_path() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("mdview").join("prefs.json")
}

fn load_prefs_json() -> String {
    std::fs::read_to_string(prefs_path())
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "{\"theme\":null,\"fontScale\":1.0,\"readWidth\":860}".into())
}

fn save_prefs_json(text: &str) {
    let v: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return,
    };
    let theme_in = v.get("theme").and_then(|t| t.as_str()).unwrap_or("light");
    let theme = if theme_in == "dark" { "dark" } else { "light" };
    let fs = v
        .get("fontScale")
        .and_then(|n| n.as_f64())
        .unwrap_or(1.0)
        .clamp(0.6, 2.2);
    let rw = v
        .get("readWidth")
        .and_then(|n| n.as_f64())
        .unwrap_or(860.0)
        .clamp(620.0, 1180.0) as i64;
    let tp_in = v.get("tocPos").and_then(|t| t.as_str()).unwrap_or("center");
    let tp = if tp_in == "left" || tp_in == "right" {
        tp_in
    } else {
        "center"
    };
    // Carry the preferences this function does not interpret itself: the
    // annotation palettes are user-owned, and escAction is a one-time choice
    // that must survive restarts like the theme does. Dropping them here would
    // silently reset both on the next unrelated prefs save.
    let mut out = serde_json::Map::new();
    out.insert("theme".into(), json!(theme));
    out.insert("fontScale".into(), json!(fs));
    out.insert("readWidth".into(), json!(rw));
    out.insert("tocPos".into(), json!(tp));
    if let Some(ea) = v.get("escAction").and_then(|x| x.as_str()) {
        if ea == "apply" || ea == "discard" {
            out.insert("escAction".into(), json!(ea));
        }
    }
    if let Some(ac) = v.get("annColors").filter(|x| x.is_object()) {
        out.insert("annColors".into(), ac.clone());
    }
    let out = serde_json::Value::Object(out).to_string();
    if let Some(dir) = prefs_path().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(prefs_path(), out);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dump the real renderer output for a markdown file, so the README
    /// screenshots can be produced from the shipping render path instead of a
    /// re-implementation. Ignored by default:
    ///
    /// ```powershell
    /// cargo test --release fixture_render -- --ignored --nocapture
    /// ```
    ///
    /// Driven by `MDVIEW_FIXTURE_MD` (input) and `MDVIEW_FIXTURE_OUT`
    /// (rendered HTML fragment). See `tools/build-fixture.js`.
    #[test]
    #[ignore = "doc tooling, not a unit test"]
    fn fixture_render() {
        let (Ok(md_path), Ok(out)) = (
            std::env::var("MDVIEW_FIXTURE_MD"),
            std::env::var("MDVIEW_FIXTURE_OUT"),
        ) else {
            return;
        };
        let md = std::fs::read_to_string(&md_path).expect("fixture markdown must be readable");
        // Media resolve against the original document's folder even when the
        // fixture text was written elsewhere (tools/compare-copy-parity.js
        // strips Phase 7 math/diagrams into a temp copy).
        let base = std::env::var("MDVIEW_FIXTURE_BASE").ok().unwrap_or_else(|| {
            std::path::Path::new(&md_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        let html = render_markdown_to_html(&md, Some(&base));
        std::fs::write(&out, &html).expect("fixture output must be writable");
        eprintln!("fixture: {} -> {} ({} bytes)", md_path, out, html.len());
    }

    #[test]
    fn ipc_requires_the_launch_token() {
        // The exact payload an injected handler could post: no token, a wrong
        // token, a null token, and the real one.
        assert!(!ipc_authorized(&json!({ "cmd": "read_file", "path": "C:/x" })));
        assert!(!ipc_authorized(&json!({ "cmd": "read_file", "token": "deadbeef" })));
        assert!(!ipc_authorized(&json!({ "cmd": "read_file", "token": null })));
        assert!(!ipc_authorized(&json!({ "cmd": "read_file", "token": 5 })));
        assert!(ipc_authorized(&json!({ "cmd": "read_file", "token": ipc_token() })));
    }

    /// A scratch directory for a root-confinement scenario.
    fn test_scratch(tag: &str) -> PathBuf {
        // Under `--test-threads=1` every test shares one thread-local root
        // set, so start each scenario from no grants. Parallel tests each own
        // their thread-local set and this is a no-op for them.
        OPEN_ROOTS.with(|r| r.borrow_mut().clear());
        let d = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("mdview-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn local_links_are_confined_to_opened_folders() {
        let dir = test_scratch("roots");
        std::fs::create_dir_all(dir.join("paper")).unwrap();
        std::fs::create_dir_all(dir.join("figures")).unwrap();
        let doc = dir.join("paper").join("paper.md");
        let fig = dir.join("figures").join("fig1.png");
        std::fs::write(&doc, "# x").unwrap();
        std::fs::write(&fig, b"png").unwrap();
        let doc_s = doc.to_string_lossy().to_string();
        let fig_s = fig.to_string_lossy().to_string();
        assert!(!path_is_within_open_roots(&fig_s), "ungranted folder must be closed");
        grant_open_root(&doc_s);
        assert!(!path_is_within_open_roots(&fig_s), "only the document's own folder is granted");
        // A sibling file in the same folder is open; anything outside is not.
        let same = dir.join("paper").join("notes.txt");
        std::fs::write(&same, "x").unwrap();
        assert!(path_is_within_open_roots(&same.to_string_lossy()));
        assert!(!path_is_within_open_roots("C:\\Windows\\win.ini"));
        // A prefix-sharing neighbour directory must not inherit the grant.
        let evil = dir.with_file_name(format!(
            "{}-evil\\x.md",
            dir.file_name().unwrap().to_string_lossy()
        ));
        assert!(!path_is_within_open_roots(&evil.to_string_lossy()));
    }

    #[test]
    fn document_links_cannot_launch_programs() {
        for p in [
            "C:\\docs\\payload.exe",
            "C:\\docs\\run.bat",
            "C:\\docs\\run.cmd",
            "C:\\docs\\x.ps1",
            "C:\\docs\\x.vbs",
            "C:\\docs\\x.js",
            "C:\\docs\\x.hta",
            "C:\\docs\\x.msi",
            "C:\\docs\\x.lnk",
            "C:\\docs\\x.scr",
            "C:\\docs\\x.reg",
            "C:\\docs\\x.jar",
        ] {
            assert!(is_launchable_path(p), "must be refused: {p}");
        }
        for p in ["C:\\docs\\a.pdf", "C:\\docs\\a.mp4", "C:\\docs\\a.png", "C:\\docs\\a.md"] {
            assert!(!is_launchable_path(p), "must stay openable: {p}");
        }
    }

    #[test]
    fn a_document_cannot_close_the_initial_json_script() {
        // The initial document JSON is embedded in an inline <script>: a
        // "</script>" in the document text would end it early and break the
        // whole page. '<' is escaped as \u003c, the same JSON string after
        // parsing.
        let html = build_html(&InitialDoc {
            name: "x".into(),
            text: "before</script><b>after</b>".into(),
            base: String::new(),
            source: String::new(),
        });
        assert!(!html.contains("</script><b>after"), "raw document text reached the page");
        assert!(html.contains("\\u003c/script"), "the '<' is not escaped");
        // The escape changes no value: JSON.parse sees the original strings.
        let value = json!({ "text": "before</script><b>after</b>", "base": "C:/a<b" });
        let embedded = inline_json(&value);
        assert!(!embedded.contains("</script"), "an inline script can still be closed");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&embedded).unwrap(), value);
    }

    #[test]
    fn page_carries_a_launch_token() {
        let html = build_html(&InitialDoc {
            name: String::new(),
            text: String::new(),
            base: String::new(),
            source: String::new(),
        });
        assert!(!html.contains("__MDVIEW_IPC_TOKEN__"), "placeholder left in page");
        for p in [
            "__MDVIEW_INITIAL_JSON__",
            "__MDVIEW_PREFS_JSON__",
            "__MDVIEW_CODE_CSS__",
            "__MDVIEW_BOOT_SCRIPT__",
        ] {
            assert!(!html.contains(p), "unsubstituted placeholder {p} left in page");
        }
        let token = ipc_token();
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(html.contains(token), "launch token not injected");
        // Stable within a launch: every page build gets the same capability.
        assert_eq!(token, ipc_token());
    }

    #[test]
    fn close_script_reads_the_token_global_in_bracket_form() {
        let script = close_script();
        let token = ipc_token();
        // The page's global is *named* by the token value, so the script must
        // interpolate it, not reference the placeholder name.
        assert!(script.contains(&format!("window[\"{token}\"]")), "{script}");
        assert!(!script.contains("__MDVIEW_IPC_TOKEN__"), "{script}");
        assert!(!script.contains(&format!("window.{token}")), "{script}");
        // A digit-leading token is the case a dot property would break.
        assert!(script.contains("token:window[\""));
    }

    #[test]
    fn prefs_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mdview-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // SAFETY: tests run single-threaded here; APPDATA only affects this test.
        unsafe { std::env::set_var("APPDATA", &dir) };
        save_prefs_json("{\"theme\":\"dark\",\"fontScale\":1.5,\"readWidth\":1000,\"tocPos\":\"right\"}");
        let back = load_prefs_json();
        let v: serde_json::Value = serde_json::from_str(&back).unwrap();
        assert_eq!(v["theme"], "dark");
        assert!((v["fontScale"].as_f64().unwrap() - 1.5).abs() < 1e-9);
        assert_eq!(v["readWidth"], 1000);
        assert_eq!(v["tocPos"], "right");
        // Bogus tocPos sanitizes to center; other keys still persist.
        save_prefs_json("{\"theme\":\"dark\",\"fontScale\":1.5,\"readWidth\":1000,\"tocPos\":\"up\"}");
        let v2: serde_json::Value = serde_json::from_str(&load_prefs_json()).unwrap();
        assert_eq!(v2["tocPos"], "center");
        // Preferences this function does not interpret are user-owned and must
        // survive the rewrite: annotation palettes and the one-time Esc choice.
        save_prefs_json(
            "{\"theme\":\"dark\",\"fontScale\":1.5,\"readWidth\":1000,\"tocPos\":\"right\",\
             \"escAction\":\"discard\",\"annColors\":{\"light\":{\"yellow\":\"#112233\"}}}",
        );
        let v3: serde_json::Value = serde_json::from_str(&load_prefs_json()).unwrap();
        assert_eq!(v3["escAction"], "discard");
        assert_eq!(v3["annColors"]["light"]["yellow"], "#112233");
        // An unknown Esc action is not a preference; it must not be stored.
        save_prefs_json(
            "{\"theme\":\"dark\",\"fontScale\":1.5,\"readWidth\":1000,\"tocPos\":\"right\",\
             \"escAction\":\"nope\"}",
        );
        let v4: serde_json::Value = serde_json::from_str(&load_prefs_json()).unwrap();
        assert!(v4.get("escAction").is_none());
        // Garbage in => safe light defaults, no panic.
        save_prefs_json("not json{{{");
        let back2: serde_json::Value = serde_json::from_str(&load_prefs_json()).unwrap();
        assert_eq!(back2["theme"], "dark"); // unchanged
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_paths_expand_to_docs() {
        let dir = std::env::temp_dir().join(format!("mdview-drop-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("sub"));
        std::fs::write(dir.join("one.md"), "# one").unwrap();
        std::fs::write(dir.join("sub").join("two.markdown"), "# two").unwrap();
        std::fs::write(dir.join("skip.rs"), "fn main(){}").unwrap();

        // A single file path opens with its directory as base.
        let docs = docs_from_paths(&[dir.join("one.md")]);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].name, "one.md");
        assert_eq!(docs[0].text, "# one");
        assert_eq!(docs[0].base, dir.to_string_lossy());

        // A dropped folder yields md at the top level and one level down,
        // while non-markdown files are skipped.
        let docs = docs_from_paths(&[dir.clone()]);
        let names: Vec<&str> = docs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"one.md"), "{names:?}");
        assert!(names.contains(&"two.markdown"), "{names:?}");
        assert!(!names.iter().any(|n| n.ends_with(".rs")), "{names:?}");

        // Dropping a non-document opens nothing.
        assert!(docs_from_paths(&[dir.join("skip.rs")]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_scan_caps_docs() {
        let dir = std::env::temp_dir().join(format!("mdview-cap-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for i in 0..(MAX_DOC_BATCH + 4) {
            std::fs::write(dir.join(format!("f{i}.md")), "# x").unwrap();
        }
        let docs = docs_from_paths(&[dir.clone()]);
        assert!(!docs.is_empty());
        assert!(docs.len() <= MAX_DOC_BATCH, "{} docs", docs.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_relative_ref_is_normalized_and_confined() {
        // `../images/x.png` is ubiquitous in papers. Resolution must produce a
        // clean path (no `..`) and serving must stay confined to granted
        // roots: the document's own folder is granted, its parent is not.
        let root = test_scratch("updot");
        let doc = root.join("doc");
        let figs = root.join("figures");
        std::fs::create_dir_all(&doc).unwrap();
        std::fs::create_dir_all(&figs).unwrap();
        std::fs::write(figs.join("f.png"), b"x").unwrap();
        let doc_s = doc.to_string_lossy().to_string();
        grant_open_root(&doc_s);
        let got = resolve_media_ref("../figures/f.png", Some(&doc_s));
        assert!(!got.contains(".."), "unnormalized: {got}");
        assert!(!got.contains("%2E%2E"), "encoded traversal: {got}");
        let path = decode_local_media_url(&got).expect("decodable");
        assert!(!path_is_within_open_roots(&path), "parent must not inherit the document grant");
        assert_eq!(serve_local_media(&got).status(), http::StatusCode::NOT_FOUND);
        // Explicitly granting the parent (a user open there) makes it readable.
        grant_open_root(&root.to_string_lossy());
        assert_eq!(serve_local_media(&got).status(), http::StatusCode::OK);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn figures_dir_may_sit_beside_the_paper_dir() {
        // Real layout: project/paper/paper.md + project/figures/fig1.png
        let root = test_scratch("figs");
        let paper = root.join("paper");
        let figs = root.join("figures");
        std::fs::create_dir_all(&paper).unwrap();
        std::fs::create_dir_all(&figs).unwrap();
        std::fs::write(figs.join("fig1.png"), b"x").unwrap();
        let base = paper.to_string_lossy().to_string();
        // paper/figures/fig1.png is missing. Without a grant for the parent,
        // resolution stays beside the document instead of reaching upward.
        let got = resolve_media_ref("figures/fig1.png", Some(&base));
        assert!(got.to_lowercase().contains("/paper/figures/fig1.png"), "{got}");
        // Once the user has opened content in the parent folder, the same ref
        // resolves to the real file, and the media server can serve it.
        grant_open_root(&root.to_string_lossy());
        let got = resolve_media_ref("figures/fig1.png", Some(&base));
        assert!(got.to_lowercase().contains("/figures/fig1.png"), "{got}");
        assert!(!got.to_lowercase().contains("/paper/figures"), "{got}");
        assert_eq!(serve_local_media(&got).status(), http::StatusCode::OK);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_relative_ref_is_never_rewritten() {
        // A correct document must resolve to exactly base/rel, even though a
        // parent directory also has a file of that name.
        let root = std::env::temp_dir().join(format!("mdview-exact-{}", std::process::id()));
        let a = root.join("a");
        let b = root.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("x.png"), b"a").unwrap();
        std::fs::write(b.join("x.png"), b"b").unwrap();
        let got = resolve_media_ref("x.png", Some(&a.to_string_lossy()));
        assert!(!got.contains("/b/"), "{got}");
        assert!(got.to_lowercase().contains("/a/x.png"), "{got}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vendored_gzip_blobs_inflate() {
        // Guards the build steps that gzip vendor files (tools/vendor-assets.py,
        // tools/vendor-cm6.mjs): a corrupt or truncated blob must fail here, loudly,
        // rather than silently at runtime as a blank page.
        for (name, gz) in [
            (
                "katex.js",
                &include_bytes!("../frontend/vendor/katex/katex.min.js.gz")[..],
            ),
            (
                "katex.css",
                &include_bytes!("../frontend/vendor/katex/katex.min.css.gz")[..],
            ),
            (
                "mermaid",
                &include_bytes!("../frontend/vendor/mermaid/mermaid.min.js.gz")[..],
            ),
            (
                "codemirror",
                &include_bytes!("../frontend/vendor/codemirror.min.js.gz")[..],
            ),
        ] {
            let out = gunzip(gz).unwrap_or_else(|| panic!("{name} failed to inflate"));
            assert!(out.len() > 1000, "{name} inflated to only {} bytes", out.len());
            // Inflated payload must be real text, not compressed noise. Minified
            // bundles differ in how they open (comment banner, IIFE, ...), so
            // look for a marker that must appear somewhere in each one.
            let text = String::from_utf8_lossy(&out);
            let marker = match name {
                "katex.css" => "KaTeX",
                "katex.js" => "katex",
                "mermaid" => "mermaid",
                "codemirror" => "MDViewCM",
                other => panic!("unknown blob {other}"),
            };
            assert!(text.contains(marker), "{name} lacks {marker} marker");
        }
        // garbage must be rejected, not panic
        assert!(gunzip(b"not gzip at all").is_none());
        assert!(gunzip(&[0x1f, 0x8b, 0, 0]).is_none()); // truncated header
    }

    #[test]
    fn tables_are_wrapped_in_a_scroll_container() {
        // The wrapper is what lets a wide table scroll without the page doing
        // so, and what gives the sticky header a scrollport to pin against.
        let html = wrap_tables("<p>a</p><table><thead><tr><th>H</th></tr></thead></table>".into());
        assert!(html.contains("<div class=\"tw\"><table>"), "{}", html);
        assert!(html.contains("</table></div>"), "{}", html);
        assert_eq!(html.matches("<div class=\"tw\">").count(), 1);
    }

    #[test]
    fn wrapping_preserves_text_and_ignores_tag_prefixes() {
        // Byte scanning must not mangle multi-byte text, and must not treat a
        // tag that merely starts with "table" as a table.
        let html = wrap_tables("<p>caf\u{e9} \u{4f60}\u{597d}</p><tablet>x</tablet>".into());
        assert!(html.contains("caf\u{e9} \u{4f60}\u{597d}"), "{}", html);
        assert!(html.contains("<tablet>"), "{}", html);
        assert!(!html.contains("<div class=\"tw\"><tablet>"), "{}", html);
    }

    #[test]
    fn nested_tables_close_their_own_wrappers() {
        // A depth counter, not a blind find/replace: the inner </table> must
        // not close the outer wrapper early.
        let html = wrap_tables(
            "<table><tr><td><table><tr><td>x</td></tr></table></td></tr></table>".into(),
        );
        assert_eq!(html.matches("<div class=\"tw\">").count(), 2, "{}", html);
        assert_eq!(html.matches("</table></div>").count(), 2, "{}", html);
        assert!(html.ends_with("</table></div>"), "{}", html);
    }

    #[test]
    fn rendered_tables_carry_the_wrapper() {
        let out = render_markdown_to_html("| a | b |\n| --- | --- |\n| 1 | 2 |\n", None);
        assert!(out.contains("class=\"tw\""), "{}", out);
    }

    #[test]
    fn app_assets_are_served_offline() {
        // The whole point of vendoring: these resolve with zero network.
        for (path, needle) in [
            ("katex/katex.min.js", "katex"),
            ("mermaid/mermaid.min.js", "mermaid"),
            ("codemirror/codemirror.min.js", "CodeMirror"),
        ] {
            let uri = format!("http://mdview.localhost/asset/{path}");
            let r = serve_app_asset(&uri)
                .unwrap_or_else(|| panic!("{path} not served"));
            assert_eq!(r.status(), 200);
            assert!(r.headers()["Content-Type"].to_str().unwrap_or("").starts_with("text/javascript"), "{path}");
            assert!(r.body().len() > 1000, "{path} too small: {}", r.body().len());
            assert!(
                String::from_utf8_lossy(&r.body()).contains(needle),
                "{path} body lacks {needle}"
            );
        }
        // CSS must be served with absolute font URLs (page has an opaque origin).
        let css = serve_app_asset("http://mdview.localhost/asset/katex/katex.min.css").unwrap();
        let body = String::from_utf8_lossy(css.body());
        assert!(body.contains("http://mdview.localhost/asset/katex/fonts/"), "fonts not absolutized");
        assert!(!body.contains("url(fonts/"), "relative font URL survived");
        // A real font resolves, and a bogus one does not.
        let f = serve_app_asset("http://mdview.localhost/asset/katex/fonts/KaTeX_Main-Regular.woff2").unwrap();
        assert_eq!(f.headers()["Content-Type"], "font/woff2");
        assert!(f.body().len() > 1000);
        assert!(serve_app_asset("http://mdview.localhost/asset/katex/fonts/nope.woff2").is_none());
        // Unknown assets stay unknown (fall through to the media handler).
        assert!(serve_app_asset("http://mdview.localhost/asset/nope.js").is_none());
        // The inflated cache can be dropped back to empty at any time.
        release_asset_cache();
    }

    #[test]
    fn render_strips_scripts() {
        let html = render_markdown_to_html("# hi\n\n<script>alert(1)</script>\n\n[text](javascript:alert(1))", None);
        assert!(!html.to_lowercase().contains("<script"), "{html}");
        assert!(!html.contains("javascript:"), "{html}");
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "{html}");
        assert!(html.contains("hi"));
    }

    #[test]
    fn hostile_raw_html_is_inert_end_to_end() {
        // The five payloads that drove the Phase 0 finding, through the real
        // renderer: no tag, no handler, no scriptable URL survives.
        let payloads = [
            r#"<img src=x onerror="window.__pwn=1">"#,
            r#"<img src=x onerror="window.ipc.postMessage('x')">"#,
            r#"<iframe srcdoc="&lt;script&gt;parent.ipc.postMessage('x')&lt;/script&gt;"></iframe>"#,
            r#"<a href="java&#x73;cript:alert(1)">x</a>"#,
            r#"<script>window.__pwn=2</script>"#,
            r#"<svg onload="window.__pwn=3"><circle/></svg>"#,
            r#"<object data="javascript:alert(1)"></object>"#,
            r##"<a href="#x" onclick="window.__pwn=4">x</a>"##,
        ];
        for p in payloads {
            let html = render_markdown_to_html(p, None);
            let low = html.to_ascii_lowercase();
            for bad in [
                "<script", "<iframe", "<object", "<svg", "onerror=\"", "onclick=\"", "onload=\"",
                "srcdoc=\"", "href=\"javascript:", "src=\"javascript:",
            ] {
                assert!(!low.contains(bad), "payload leaked {bad}: {p} -> {html}");
            }
        }
    }

    #[test]
    fn raw_html_allow_list_renders_only_five_tags() {
        let html = render_markdown_to_html(
            "<br><hr><details open><summary>s</summary>body</details><img src=\"a.png\" alt=\"a\"><a href=\"https://e.x\" title=\"t\">link</a>",
            None,
        );
        assert!(html.contains("<br>"), "{html}");
        assert!(html.contains("<hr>"), "{html}");
        assert!(html.contains("<details open>"), "{html}");
        assert!(html.contains("<img src=\"a.png\" alt=\"a\">"), "{html}");
        assert!(html.contains("<a href=\"https://e.x\" title=\"t\">link</a>"), "{html}");
        // summary is not in the allow-list
        assert!(html.contains("&lt;summary&gt;s&lt;/summary&gt;"), "{html}");
    }

    #[test]
    fn media_urls_resolve_against_http_base() {
        let base = "https://raw.githubusercontent.com/u/r/refs/heads/main/README.md";
        let html = render_markdown_to_html(
            "![a](./demo.gif)\n\n![b](../x/y.png)\n\n![c](/root.png)\n\n![d](https://x.io/i.png)\n\n[clip](./clip.mp4)\n\n[song](./a.mp3)",
            Some(base),
        );
        assert!(html.contains("https://raw.githubusercontent.com/u/r/refs/heads/main/demo.gif"), "{}", html);
        assert!(html.contains("https://raw.githubusercontent.com/u/r/refs/heads/x/y.png"), "{}", html);
        assert!(html.contains("https://raw.githubusercontent.com/root.png"), "{}", html);
        assert!(html.contains("https://x.io/i.png"), "{}", html);
        assert!(html.contains("<video controls"), "{}", html);
        assert!(html.contains("src=\"https://raw.githubusercontent.com/u/r/refs/heads/main/clip.mp4\""), "{}", html);
        assert!(html.contains("<audio controls"), "{}", html);
        assert!(html.contains("src=\"https://raw.githubusercontent.com/u/r/refs/heads/main/a.mp3\""), "{}", html);
    }

    #[test]
    fn media_urls_resolve_against_file_base() {
        let html = render_markdown_to_html("![a](img\\a.png)\n\n![b](C:\\pics\\b.jpg)\n\n![c](data:image/png;base64,xx)", Some("C:\\docs"));
        // WebView2-fetchable workaround host, not the bare custom scheme.
        // On Windows these are real paths: '\' is a separator and `C:` a drive.
        #[cfg(windows)]
        {
            assert!(html.contains("http://mdview.localhost/local/C:/docs/img/a.png"), "{}", html);
            assert!(html.contains("http://mdview.localhost/local/C:/pics/b.jpg"), "{}", html);
        }
        // On Unix `C:\docs` is an ordinary relative directory name and '\' is
        // a filename byte: neither may be translated into '/' or a drive. The
        // base is made absolute, so only the path suffix is pinned here.
        #[cfg(not(windows))]
        {
            assert!(html.contains("/C:%5Cdocs/img%5Ca.png"), "{}", html);
            assert!(html.contains("/C:%5Cdocs/C:%5Cpics%5Cb.jpg"), "{}", html);
            assert!(!html.contains("C:/docs"), "{}", html);
        }
        assert!(html.contains("data:image/png;base64,xx"), "{}", html);
    }

    #[test]
    fn media_urls_keep_anchors_and_bare() {
        let html = render_markdown_to_html("[t](#sec)\n\n![a](./x.png)", None);
        assert!(html.contains("#sec"), "{}", html);
        assert!(html.contains("./x.png"), "{}", html); // no base: untouched
    }

    #[test]
    fn remote_img_src_rewrites_to_fetch_handler() {
        let html = render_markdown_to_html("![d](https://x.io/i.png)", None);
        assert!(html.contains("src=\"http://mdview.localhost/fetch?url=https://x.io/i.png\""), "{}", html);
        assert!(!html.contains("src=\"https://x.io/i.png\""), "{}", html);
    }

    #[test]
    fn remote_fetch_url_roundtrips() {
        let url = "https://x.io/serve?domain=https://a.b/c&sz=32#frag";
        assert_eq!(decode_fetch_url(&to_fetch_url(url)).as_deref(), Some(url));
    }

    #[test]
    fn mdview_serve_urls_are_not_double_wrapped() {
        assert!(is_mdview_serve("http://mdview.localhost/fetch?url=x"));
        assert!(is_mdview_serve("mdview.localhost/local/C:/a.png"));
        assert!(!is_mdview_serve("https://mdview.localhost.evil/x.png"));
        let html = render_markdown_to_html("![a](http://mdview.localhost/local/C:/pics/b.jpg)", None);
        assert!(html.contains("src=\"http://mdview.localhost/local/C:/pics/b.jpg\""), "{}", html);
    }

    #[test]
    fn link_to_image_extension_upgrades_to_img() {
        let html = render_markdown_to_html("[pic](https://x.io/i.png)", None);
        assert!(html.contains("<img src=\"http://mdview.localhost/fetch?url=https://x.io/i.png\""), "{}", html);
        assert!(!html.contains("<a href=\"https://x.io/i.png\""), "{}", html);
    }

    #[test]
    fn link_to_known_non_image_stays_a_link() {
        let html = render_markdown_to_html("[doc](https://x.io/f.pdf)", None);
        assert!(html.contains("<a href=\"https://x.io/f.pdf\""), "{}", html);
        assert!(!html.contains("<img"), "{}", html);
    }

    #[test]
    fn ambiguous_link_stays_a_link_without_probe() {
        // Probe disabled: no network, no upgrade, never guess.
        LINK_PROBE_NETWORK.store(false, Ordering::Relaxed);
        let html = render_markdown_to_html("[maybe](https://x.io/serve?domain=https://a.b&sz=32)", None);
        LINK_PROBE_NETWORK.store(true, Ordering::Relaxed);
        assert!(html.contains("<a href=\"https://x.io/serve?domain=https://a.b&amp;sz=32\""), "{}", html);
        assert!(!html.contains("<img"), "{}", html);
    }

    #[test]
    fn link_wrapper_around_img_is_not_upgraded() {
        // A link wrapping an image is deliberate markup (media anchors).
        let md = "[![thumb](https://x.io/t.png)](https://x.io/clip)";
        let html = render_markdown_to_html(md, None);
        assert!(html.contains("<a href=\"https://x.io/clip\""), "{}", html);
        assert!(html.contains("<img"), "{}", html); // the inner image stays an image
    }

    #[test]
    fn probe_head_helper_respects_flag() {
        LINK_PROBE_NETWORK.store(false, Ordering::Relaxed);
        assert_eq!(probe_remote_link("https://x.io/anything"), None);
        LINK_PROBE_NETWORK.store(true, Ordering::Relaxed);
    }

    // End-to-end against the real network: excluded from the default suite so
    // CI never depends on connectivity. Run explicitly with:
    //   cargo test --bin mdview remote_image_e2e -- --ignored --nocapture
    #[test]
    #[ignore]
    fn remote_image_e2e() {
        let favicon = "https://www.google.com/s2/favicons?domain=https://www.nice.org.uk&sz=32";
        let (ctype, bytes) = fetch_remote_image(favicon).expect("extensionless favicon must fetch");
        assert!(ctype.starts_with("image/"), "{ctype}");
        assert!(!bytes.is_empty());
        println!("favicon: {ctype}, {} bytes", bytes.len());

        let raw = "https://raw.githubusercontent.com/DiyarD/mdview/refs/heads/master/docs/screenshots/01-reading-light.png";
        let (ctype, bytes) = fetch_remote_image(raw).expect("raw github image must fetch");
        assert!(ctype.starts_with("image/"), "{ctype}");
        assert!(bytes.len() > 1024, "expected a real PNG, got {} bytes", bytes.len());
        println!("raw github png: {ctype}, {} bytes", bytes.len());
    }

    #[test]
    #[ignore]
    fn remote_link_to_image_upgrades_e2e() {
        // The user's exact case: a markdown link whose target is an image,
        // with no image extension.
        let md = "[image](https://www.google.com/s2/favicons?domain=https://www.nice.org.uk&sz=32)";
        let html = render_markdown_to_html(md, None);
        println!("{html}");
        assert!(html.contains("<img src=\"http://mdview.localhost/fetch?url="), "{html}");
    }

    #[test]
    fn multibyte_content_survives_pipeline() {
        // Regression: byte-indexed scanners panicked on non-ASCII input.
        let md = "# سلاو 🌍\n\nکوردی unicode تێست 🎬\n\n![w](./img/وێنە.png)\n\n<SCRIPT>alert(1)</SCRIPT>\n\n<video src=\"v.mp4\"></video>";
        let html = render_markdown_to_html(md, Some("https://x.io/u/r/main/README.md"));
        assert!(html.contains("سلاو"));
        assert!(html.contains("🌍"));
        assert!(!html.to_lowercase().contains("<script"));
        assert!(html.contains("https://x.io/u/r/main/img/"), "{}", html);
        // Raw <video> is outside the allow-list; the markup is literal text.
        assert!(html.contains("&lt;video src=&quot;v.mp4&quot;&gt;"), "{}", html);
    }

    /* ================= block spans (editor mapping) ================= */

    const FULL_FIXTURE: &str = "---\ntitle: Test & \"front matter\"\n---\n\nSetext Heading\n======\n\n# ATX heading\n\nпараagraph with **bold** and $x^2$ math\n\n- item a\n  - nested b\n- item c\n\n> quoted text\n> more quote\n\n```rust\n# not a heading\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nFootnote text[^1]\n\n[^1]: the note\n\n<div class=\"x\">raw</div>\n\n***\n";

    #[test]
    fn block_spans_cover_every_block_type_in_order() {
        let spans = block_spans(FULL_FIXTURE);
        let got: Vec<&str> = spans.iter().map(|s| s.kind).collect();
        assert_eq!(
            got,
            ["frontmatter", "heading", "heading", "paragraph", "list", "quote", "code", "table", "paragraph", "footnote", "html", "rule"],
            "{:?}",
            spans
        );
        // Indices are dense and spans are ordered and non-overlapping.
        for (i, s) in spans.iter().enumerate() {
            assert_eq!(s.index, i);
        }
        for w in spans.windows(2) {
            assert!(w[0].end_line <= w[1].start_line, "overlapping: {:?} vs {:?}", w[0], w[1]);
        }
        // Every span's first line begins a block; no span starts on a blank line.
        let lines: Vec<&str> = FULL_FIXTURE.split('\n').collect();
        for s in &spans {
            assert!(!lines[s.start_line].trim().is_empty(), "span starts on blank line: {:?}", s);
        }
        // Spot-check exact extents of known blocks.
        let find = |k: &str, n: usize| spans.iter().filter(|s| s.kind == k).nth(n).unwrap();
        assert_eq!((find("frontmatter", 0).start_line, find("frontmatter", 0).end_line), (0, 3));
        assert_eq!((find("heading", 0).start_line, find("heading", 0).end_line), (4, 6)); // setext: text + underline
        assert_eq!((find("heading", 1).start_line, find("heading", 1).end_line), (7, 8));
        assert_eq!((find("list", 0).start_line, find("list", 0).end_line), (11, 14));
        assert_eq!((find("code", 0).start_line, find("code", 0).end_line), (18, 21));
        assert_eq!((find("footnote", 0).start_line, find("footnote", 0).end_line), (28, 29));
        assert_eq!((find("rule", 0).start_line, find("rule", 0).end_line), (32, 33));
    }

    #[test]
    fn block_spans_use_line_coordinates_not_byte_offsets() {
        // Emoji and CJK must not shift the reported lines: a byte-counted
        // mapping would drift by one line per astral character here.
        let md = "# 🌍🌍🌍\n\n中文段落 with 🎵🎵🎵\n\n- 项目\n";
        let spans = block_spans(md);
        let kinds: Vec<&str> = spans.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ["heading", "paragraph", "list"]);
        assert_eq!((spans[0].start_line, spans[0].end_line), (0, 1));
        assert_eq!((spans[1].start_line, spans[1].end_line), (2, 3));
        assert_eq!((spans[2].start_line, spans[2].end_line), (4, 5));
    }

    #[test]
    fn block_spans_handle_crlf_documents() {
        let md = "# hi\r\n\r\npara one\r\n\r\n- a\r\n- b\r\n";
        let spans = block_spans(md);
        let kinds: Vec<&str> = spans.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ["heading", "paragraph", "list"]);
        assert_eq!((spans[0].start_line, spans[0].end_line), (0, 1));
        assert_eq!((spans[1].start_line, spans[1].end_line), (2, 3));
        assert_eq!((spans[2].start_line, spans[2].end_line), (4, 6));
    }

    #[test]
    fn block_spans_fenced_code_with_markdown_looking_content() {
        let md = "```\n# not a heading\n\n- not a list\n```\n\nreal paragraph\n";
        let spans = block_spans(md);
        assert_eq!(spans.iter().map(|s| s.kind).collect::<Vec<_>>(), ["code", "paragraph"]);
        assert_eq!((spans[0].start_line, spans[0].end_line), (0, 5));
        assert_eq!((spans[1].start_line, spans[1].end_line), (6, 7));
    }

    #[test]
    fn block_spans_mermaid_and_math_blocks() {
        let md = "```mermaid\ngraph TD\n  A-->B\n```\n\n$$\nx = 1\n$$\n\ntext $y = 2$ after\n";
        let spans = block_spans(md);
        // Mermaid fence is a code block; pulldown emits display math as a
        // paragraph wrapping an inline DisplayMath leaf — so the math paragraph
        // IS the editable block (raw $$...$$ source visible in the cell).
        let kinds: Vec<&str> = spans.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ["code", "paragraph", "paragraph"], "{:?}", spans);
        assert_eq!((spans[1].start_line, spans[1].end_line), (5, 8));
        assert_eq!((spans[2].start_line, spans[2].end_line), (9, 10));
    }

    #[test]
    fn script_only_block_renders_as_empty_wrapper_not_nothing() {
        // Every markdown block must produce a .md-block wrapper or the editor
        // mapping drifts for all subsequent blocks.
        let md = "# hi\n\n<script>alert(1)</script>\n\npara\n";
        let html = render_markdown_to_html(md, None);
        assert_eq!(html.matches("<div class=\"md-block\"").count(), 3, "{html}");
        assert!(!html.to_lowercase().contains("<script"), "{html}");
        let spans = block_spans(md);
        assert_eq!(spans.iter().map(|s| s.kind).collect::<Vec<_>>(), ["heading", "html", "paragraph"]);
    }

    #[test]
    fn rendered_wrappers_are_dense_and_match_span_count() {
        for doc in [
            FULL_FIXTURE,
            "# a\n\npara\n",
            "<script>x</script>\n",
            "---\nyaml: true\n---\n",
            "***\n",
            "",
        ] {
            let html = render_markdown_to_html(doc, None);
            let spans = block_spans(doc);
            let wrappers = html.matches("<div class=\"md-block\"").count();
            assert_eq!(wrappers, spans.len(), "doc {:?}: html {} vs spans {:?}", doc, wrappers, spans);
            for i in 0..wrappers {
                assert!(html.contains(&format!("data-blk=\"{}\"", i)), "missing data-blk {i} in {html}");
            }
        }
    }

    #[test]
    fn tables_render_inside_their_block_wrapper() {
        let html = render_markdown_to_html("| a | b |\n|--- | --- |\n| 1 | 2 |\n", None);
        let wrapper_at = html.find("<div class=\"md-block\"").expect("wrapper");
        let tw_at = html.find("<div class=\"tw\">").expect("tw wrapper");
        assert!(wrapper_at < tw_at, "md-block must enclose the table's .tw: {html}");
        assert!(html.matches("<div class=\"md-block\"").count() == 1, "{html}");
    }

    #[test]
    fn splicing_block_by_line_extents_round_trips() {
        // The exact operation the editor performs: replace the characters of
        // one block's lines with new source, leave everything else byte-identical.
        for doc in [FULL_FIXTURE.to_string(), "# 🌍 x\n\n中文 para\n".to_string(), "a\n\nb\n\nc\n".to_string()] {
            let spans = block_spans(&doc);
            // Build line start char offsets (char-based, like the JS side).
            let mut line_starts = vec![0usize];
            for (i, ch) in doc.char_indices() {
                if ch == '\n' { line_starts.push(i + 1); }
            }
            let end_of_doc = doc.char_indices().map(|(i, _)| i).last().map(|i| i + 1).unwrap_or(0);
            let char_end = end_of_doc;
            let block_text = |s: &BlockSpan| -> String {
                let st = line_starts[s.start_line];
                let en = if s.end_line < line_starts.len() { line_starts[s.end_line] } else { char_end };
                doc[st..en].to_string()
            };
            for (i, s) in spans.iter().enumerate() {
                let block = block_text(s);
                assert!(doc.contains(&block), "block {i} slice not found");
                let edited = format!("EDITED {}\n", i);
                let new_doc = doc.replacen(&block, &edited, 1);
                assert!(new_doc.contains(&edited), "splice broke block {i}");
            }
        }
    }

    #[test]
    fn fenced_code_is_highlighted_in_rust() {
        // The renderer, not the page, owns highlighting now: a tagged fence
        // must arrive with syntect spans inside pulldown's own <pre><code>.
        let html = render_markdown_to_html("```rust\nfn main() { let x = 1; }\n```\n", None);
        assert!(html.contains("class=\"language-rust\""), "{html}");
        assert!(html.contains("hl-"), "expected syntect spans: {html}");
        assert!(html.contains("main"), "code text must survive: {html}");
        // A tagged fence is wrapped exactly once by pulldown; syntect emits
        // spans only, so there is still a single <code> element.
        assert_eq!(html.matches("<code").count(), 1, "{html}");
    }

    #[test]
    fn untagged_unknown_and_indented_fences_stay_plain() {
        // No language token => nothing to trust, nothing to guess: keep the
        // escaped bytes instead of auto-detecting like the old JS did.
        for md in [
            "```\nplain text here\n```\n",
            "```definitely-not-a-language\nplain text here\n```\n",
            "    indented code here\n",
        ] {
            let html = render_markdown_to_html(md, None);
            assert!(!html.contains("hl-"), "{md:?} unexpectedly highlighted: {html}");
            assert!(html.contains("plain text here") || html.contains("indented code here"), "{html}");
        }
    }

    fn parity_corpus() -> Vec<(String, String)> {
        let mut corpus = Vec::new();
        for path in [
            "README.md",
            "refactor.md",
            "edit_mode_refactor.md",
            "editing_plan.md",
            "docs/demo/field-notes.md",
        ] {
            if let Ok(md) = std::fs::read_to_string(path) {
                corpus.push((path.to_string(), md));
            }
        }
        let generated: &[(&str, &str)] = &[
            ("empty", ""),
            ("headings", "# One\n\n## Two {#custom .cls key=val}\n\n### Three ###\n"),
            (
                "inline",
                "Text with *em*, **strong**, ~~strike~~, `code`, [link](https://x.test/a?b=1&c=2 \"t\"), and ![alt *em* `code`](img.png \"pic\").\n",
            ),
            (
                "table",
                "| left | center | right | none |\n|:--|:-:|--:|---|\n| a | b | c | d |\n| 1 | 2 | 3 | 4 |\n",
            ),
            (
                "footnotes",
                "Ref[^a] and again[^a] and other[^b].\n\n[^a]: first\n\n    second para\n\n[^b]: second\n",
            ),
            (
                "math",
                "Inline $a_{it} + b$ here.\n\n$$\n\\sum_{i=0}^n i\n$$\n",
            ),
            (
                "frontmatter",
                "---\ntitle: x\ntags: [a, b]\n---\n\n# Body\n\n+++\nk = 1\n+++\n\nafter\n",
            ),
            (
                "html",
                "<details><summary>s</summary>\n\nraw **md** inside\n\n</details>\n\n<img src=\"x.png\" onerror=\"alert(1)\">\n\npara <br> tail <script>x</script>\n",
            ),
            (
                "lists",
                "- a\n- b\n  - nested\n\n3. three\n4. four\n\n- [ ] todo\n- [x] done\n",
            ),
            (
                "quote",
                "> quoted\n> > nested\n\n> [!NOTE]\n> alert body\n\n> [!WARNING]\n> warn\n",
            ),
            (
                "code",
                "```rust\nfn main() { let x = 1; }\n```\n\n```\nplain <b>\n```\n\n    indented code\n\n```html\n</code></pre><script>alert(1)</script>\n```\n\n```rust ignore\nlet y = 2;\n```\n\n```\n```\n",
            ),
            ("rule", "a\n\n---\n\nb\n"),
            ("breaks", "soft\nline\n\nhard  \nline\n"),
            (
                "media",
                "![rel](pic.png) ![abs](https://x.test/i.png) ![data](data:image/png;base64,AA)\n\n[![wrapped](inner.png)](https://x.test/page)\n\n<video src=\"clip.mp4\"></video>\n\n[doc](note.md) [pdf](a.pdf)\n",
            ),
            ("crlf", "# Win\r\n\r\ntext\r\n\r\n- a\r\n- b\r\n"),
            ("unicode", "# Héllo → 世界\n\nEmoji 🎉 and combining é.\n"),
            ("entities", "a & b < c > d \" q ' z\n\n`<tag> & stuff`\n"),
            (
                "wide-table",
                "| a very long header | another very long header |\n|---|---|\n| 1 | 2 |\n",
            ),
            ("display-math-block", "$$\nx = 1\n$$\n"),
            ("task-nested", "- [x] done\n  - [ ] child\n"),
            ("image-alt-html", "![a <b>bold</b> c](x.png)\n"),
        ];
        for (name, md) in generated {
            corpus.push((name.to_string(), md.to_string()));
        }
        corpus
    }

    #[test]
    fn footnote_numbers_are_document_wide_in_both_renderers() {
        // The reference writer runs per block, so its footnote counter
        // restarted and two different footnotes were both labelled "1".
        // Browsers number across the document; both sides must agree.
        let md = "Ref[^a] and again[^a] and other[^b].\n\n[^a]: first\n\n    second para\n\n[^b]: second\n";
        for html in [render_markdown_reference(md, None), render_markdown_to_html(md, None)] {
            assert_eq!(html.matches("href=\"#a\">1<").count(), 2, "{html}");
            assert_eq!(html.matches("href=\"#b\">2<").count(), 1, "{html}");
            assert_eq!(html.matches("id=\"a\"><sup class=\"footnote-definition-label\">1<").count(), 1, "{html}");
            assert_eq!(html.matches("id=\"b\"><sup class=\"footnote-definition-label\">2<").count(), 1, "{html}");
            assert!(!html.contains("id=\"b\"><sup class=\"footnote-definition-label\">1<"), "{html}");
        }
    }

    #[test]
    fn model_html_matches_the_event_writer_byte_for_byte() {
        // Phase 3 exit criterion: the typed model's HTML backend must be
        // indistinguishable from the old event-stream writer on every fixture.
        let corpus = parity_corpus();
        assert!(corpus.len() >= 20, "corpus shrank: {}", corpus.len());
        let mut failures = Vec::new();
        for (name, md) in corpus {
            let old = render_markdown_reference(&md, Some("C:/docs"));
            let new = render_markdown_to_html(&md, Some("C:/docs"));
            if old != new {
                let at = old
                    .bytes()
                    .zip(new.bytes())
                    .position(|(a, b)| a != b)
                    .unwrap_or(old.len().min(new.len()));
                // Snap to char boundaries: the corpus contains multi-byte
                // text and slicing mid-char would panic instead of reporting.
                let window = |s: &str| {
                    let mut start = at.saturating_sub(40).min(s.len());
                    while !s.is_char_boundary(start) {
                        start -= 1;
                    }
                    let mut end = (at + 80).min(s.len());
                    while !s.is_char_boundary(end) {
                        end += 1;
                    }
                    s[start..end].to_string()
                };
                failures.push(format!(
                    "{name}: first difference at byte {at}\n old: {:?}\n new: {:?}",
                    window(&old),
                    window(&new),
                ));
            }
        }
        assert!(failures.is_empty(), "{} fixture(s) diverged:\n{}", failures.len(), failures.join("\n"));
    }

    #[test]
    fn model_spans_match_the_fast_path() {
        // Structure has one source of truth: the span-only scanner used by the
        // editor must equal the model's spans on every fixture.
        for (name, md) in parity_corpus() {
            let mut document = doc::Document::parse(&md);
            let model = std::mem::take(&mut document.spans);
            assert_eq!(model, block_spans(&md), "spans diverged on {name}");
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        // The model builder and emitter are iterative; a 2 KB paste of 10k
        // nested quotes used to abort the process on a 1 MiB stack.
        let quotes = "> ".repeat(10_000) + "x\n";
        let lists = (0..2_000).map(|_| "- ").collect::<String>() + "x\n";
        let emphasis = "*a ".repeat(10_000) + "x" + &" b*".repeat(10_000) + "\n";
        let handle = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || {
                for (name, md, tag) in [
                    ("quote", quotes, "<blockquote>"),
                    ("list", lists, "<li>"),
                    ("emphasis", emphasis, "<em>"),
                ] {
                    let model = render_markdown_to_html(&md, None);
                    let reference = render_markdown_reference(&md, None);
                    assert_eq!(model, reference, "{name}: model != reference");
                    assert!(
                        model.matches(tag).count() >= 2_000,
                        "{name}: nesting lost ({} of {tag})",
                        model.matches(tag).count()
                    );
                    assert!(!block_spans(&md).is_empty(), "{name}: no spans");
                }
            })
            .unwrap();
        handle.join().expect("deep nesting overflowed the stack or panicked");
    }

    #[test]
    fn highlight_stylesheet_covers_every_atom_it_colors() {
        // The palette is the only stylesheet for fenced code. If an atom the
        // highlighter emits loses its rule, that token silently falls back to
        // body ink — a legibility regression, not a crash, so pin it here.
        let css = include_str!("../frontend/code-highlight.css");
        for atom in [
            "comment", "string", "constant", "numeric", "keyword", "storage",
            "control", "type", "variable", "entity", "support", "inserted",
            "deleted",
        ] {
            let plain = format!(".markdown-body .hl-{atom}");
            let darkened = format!("html.dark .markdown-body .hl-{atom}");
            assert!(
                css.contains(&plain) || css.contains(&darkened),
                "code-highlight.css has no rule for hl-{atom}"
            );
        }
        // Function names are promoted by a two-class rule over the generic
        // entity ink, so they are checked as the compound selector they are.
        assert!(css.contains(".hl-entity.hl-function"), "no function-name rule");
    }

    #[test]
    fn video_controls_not_duplicated() {
        let out = ensure_video_controls("<video controls src=\"a.mp4\"></video>".to_string());
        assert_eq!(out.matches("controls").count(), 1, "{}", out);
    }

    #[test]
    fn local_media_serving_gates() {
        // Rejects: traversal, bad extension, missing file.
        let r = serve_local_media("mdview://local/C:/x/../evil.png");
        assert_eq!(r.status(), http::StatusCode::NOT_FOUND);
        let r = serve_local_media("mdview://local/C:/x/tool.exe");
        assert_eq!(r.status(), http::StatusCode::NOT_FOUND);
        let r = serve_local_media("mdview://local/C:/definitely/not/here.png");
        assert_eq!(r.status(), http::StatusCode::NOT_FOUND);
        // Serves a real temp png with the right type, once its folder is open.
        let dir = test_scratch("media");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("a.png");
        std::fs::write(&p, vec![137u8, 80, 78, 71]).unwrap();
        let uri = to_local_url(&p.to_string_lossy());
        // URL must be the WebView2-fetchable http form...
        assert!(uri.starts_with("http://mdview.localhost/local/"), "{uri}");
        // A path outside every granted root is refused before it is read.
        assert_eq!(serve_local_media(&uri).status(), http::StatusCode::NOT_FOUND);
        grant_open_root(&dir.to_string_lossy());
        let r = serve_local_media(&uri);
        assert_eq!(r.status(), http::StatusCode::OK);
        assert_eq!(r.headers()["Content-Type"], "image/png");
        assert_eq!(r.body().as_ref(), &[137u8, 80, 78, 71]);
        // ...and the handler must accept every form that can reach it:
        // wry reverts http://mdview.localhost/... to mdview://localhost/...,
        // and legacy links may still carry bare mdview://local/....
        for probe in [
            uri.replace("http://mdview.localhost", "mdview://localhost"),
            uri.replace("http://mdview.localhost", "mdview://"),
        ] {
            let r = serve_local_media(&probe);
            assert_eq!(r.status(), http::StatusCode::OK, "{probe}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        // Percent roundtrip incl. spaces.
        assert_eq!(percent_decode(&percent_encode_path("C:\\my dir\\a b.png")), "C:\\my dir\\a b.png");
    }

    #[test]
    fn local_media_url_roundtrips_absolute_paths() {
        // The URL is slash-separated on every platform and must decode back to
        // the exact filesystem path: no doubled separator after /local/, and
        // no cross-platform separator translation.
        let p = std::env::temp_dir().join("mdview roundtrip").join("a b.png");
        let p = p.to_string_lossy().to_string();
        let uri = to_local_url(&p);
        assert!(uri.starts_with("http://mdview.localhost/local/"), "{uri}");
        assert!(!uri.contains("/local//"), "doubled separator: {uri}");
        assert_eq!(decode_local_media_url(&uri).as_deref(), Some(p.as_str()), "{uri}");
    }

    #[cfg(not(windows))]
    #[test]
    fn dot_base_media_resolves_inside_the_cwd_grant() {
        // A bare filename arrives with base "." (parent_dir_of). The media
        // URL must still carry an absolute path so the confinement check can
        // match it against the canonicalized cwd grant. chdir is process-wide
        // and tests run in parallel, so the scenario runs in a child process
        // whose cwd is the scratch dir instead of changing ours.
        if std::env::var_os("MDVIEW_DOT_BASE_CHILD").is_some() {
            grant_open_root(".");
            let uri = resolve_media_ref("pic.png", Some("."));
            assert_eq!(serve_local_media(&uri).status(), http::StatusCode::OK, "{uri}");
            // A sibling outside the grant stays closed.
            let outside = PathBuf::from(std::env::var_os("MDVIEW_DOT_BASE_OUTSIDE").unwrap());
            let escape = outside.join("secret.png");
            let uri = resolve_media_ref(&escape.to_string_lossy(), Some("."));
            assert_eq!(serve_local_media(&uri).status(), http::StatusCode::NOT_FOUND, "{uri}");
            return;
        }
        let root = test_scratch("dotbase");
        std::fs::write(root.join("pic.png"), b"png").unwrap();
        let outside = root.with_file_name(format!(
            "{}-outside",
            root.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.png"), b"png").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::dot_base_media_resolves_inside_the_cwd_grant",
                "--test-threads=1",
            ])
            .env("MDVIEW_DOT_BASE_CHILD", "1")
            .env("MDVIEW_DOT_BASE_OUTSIDE", &outside)
            .current_dir(&root)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(
            output.status.success(),
            "dot-base media child failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn file_url_media_is_confined_like_the_native_path() {
        // A document containing `![x](file:///...)` is untrusted content: the
        // resolved URL may only serve files under a granted root.
        let root = test_scratch("fileurl");
        let open = root.join("open");
        let secret = root.join("secret");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        let ok_png = open.join("ok.png");
        let secret_png = secret.join("secret.png");
        std::fs::write(&ok_png, b"png").unwrap();
        std::fs::write(&secret_png, b"png").unwrap();
        let file_url = |p: &std::path::Path| {
            format!("file:///{}", p.to_string_lossy().replace('\\', "/"))
        };
        let outside = resolve_media_ref(&file_url(&secret_png), None);
        assert_eq!(serve_local_media(&outside).status(), http::StatusCode::NOT_FOUND);
        grant_open_root(&open.to_string_lossy());
        let inside = resolve_media_ref(&file_url(&ok_png), None);
        assert_eq!(serve_local_media(&inside).status(), http::StatusCode::OK);
        // Granting one folder must not open its sibling.
        assert_eq!(serve_local_media(&outside).status(), http::StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One-shot HTTP/1.1 server with a close-delimited body (no
    /// content-length), so the client gets no size hint at all.
    fn serve_once(body: Vec<u8>, content_type: &str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ct = content_type.to_string();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else { return };
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let header =
                format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nConnection: close\r\n\r\n");
            if s.write_all(header.as_bytes()).is_err() {
                return;
            }
            for chunk in body.chunks(64 * 1024) {
                if s.write_all(chunk).is_err() {
                    return;
                }
            }
        });
        format!("http://{addr}/")
    }

    #[test]
    fn percent_decode_rejects_malformed_escapes_without_panicking() {
        assert_eq!(percent_decode("%41"), "A");
        assert_eq!(percent_decode("%日"), "%日");
        assert_eq!(percent_decode("%é"), "%é");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%4"), "%4");
        // Property-style: every short mix of '%', hex digits and multi-byte
        // characters decodes to valid UTF-8 without panicking.
        let alphabet = ['%', '4', '1', 'z', '日', 'é'];
        for a in alphabet {
            for b in alphabet {
                for c in alphabet {
                    let s: String = [a, b, c].iter().collect();
                    let out = percent_decode(&s);
                    assert!(std::str::from_utf8(out.as_bytes()).is_ok(), "{s:?} -> {out:?}");
                }
            }
        }
    }

    #[test]
    fn file_one_byte_over_the_limit_is_an_error_not_a_truncated_document() {
        let dir = std::env::temp_dir().join(format!("mdview-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("big.md");
        std::fs::write(&p, vec![b'a'; MAX_MD_BYTES + 1]).unwrap();
        let err = read_file_limited(&p.to_string_lossy(), MAX_MD_BYTES)
            .expect_err("MAX+1 must be rejected");
        assert!(err.contains("too large"), "{err}");
        std::fs::write(&p, vec![b'a'; MAX_MD_BYTES]).unwrap();
        let text = read_file_limited(&p.to_string_lossy(), MAX_MD_BYTES)
            .expect("exactly MAX is still allowed");
        assert_eq!(text.len(), MAX_MD_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reader with a fixed budget that turns hostile once the budget is
    /// spent: a capped read that drains past cap+1 hits the error.
    struct CapTripwire(usize);
    impl std::io::Read for CapTripwire {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "read past the cap",
                ));
            }
            let n = buf.len().min(self.0).min(4);
            self.0 -= n;
            buf[..n].fill(b'x');
            Ok(n)
        }
    }

    #[test]
    fn capped_read_accepts_exactly_the_cap_and_rejects_one_more() {
        let cap = 8;
        assert_eq!(
            read_capped(std::io::Cursor::new(b"12345678".to_vec()), cap).unwrap(),
            CappedText::Text("12345678".into())
        );
        assert_eq!(
            read_capped(std::io::Cursor::new(b"123456789".to_vec()), cap).unwrap(),
            CappedText::TooLarge
        );
        // The real clipboard bound: exactly MAX_MD_BYTES is text, one byte
        // over is TooLarge (never a truncated document).
        match read_capped(std::io::Cursor::new(vec![b'a'; MAX_MD_BYTES]), MAX_MD_BYTES).unwrap() {
            CappedText::Text(t) => assert_eq!(t.len(), MAX_MD_BYTES),
            CappedText::TooLarge => panic!("exactly MAX_MD_BYTES must be accepted"),
        }
        assert_eq!(
            read_capped(
                std::io::Cursor::new(vec![b'a'; MAX_MD_BYTES + 1]),
                MAX_MD_BYTES
            )
            .unwrap(),
            CappedText::TooLarge
        );
    }

    #[test]
    fn capped_read_keeps_multi_byte_utf8_at_the_boundary_whole() {
        let cap = 8;
        // "é" is two bytes: 7 ASCII + é is 9 bytes, over the cap.
        assert_eq!(
            read_capped(std::io::Cursor::new("1234567é".as_bytes().to_vec()), cap).unwrap(),
            CappedText::TooLarge
        );
        // 6 ASCII + é is exactly 8 bytes and decodes intact.
        assert_eq!(
            read_capped(std::io::Cursor::new("123456é".as_bytes().to_vec()), cap).unwrap(),
            CappedText::Text("123456é".into())
        );
    }

    #[test]
    fn capped_read_never_drains_past_the_cap() {
        // cap+1 bytes exist and then the reader errors: the oversized answer
        // must be decided on that one extra byte, not by reading to EOF.
        assert_eq!(read_capped(CapTripwire(9), 8).unwrap(), CappedText::TooLarge);
    }

    #[test]
    fn capped_read_propagates_io_errors() {
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe",
                ))
            }
        }
        assert!(read_capped(Broken, 8).is_err());
    }

    #[test]
    fn fetch_url_text_caps_a_streamed_body_without_content_length() {
        // 12MB, no content-length. The old buffered read only stopped at
        // ureq's 10MB default and reported a read error; the streaming cap
        // must stop at MAX+1 and report the size limit itself.
        let url = serve_once(vec![b'a'; MAX_FETCH_BYTES * 4], "text/plain");
        let err = fetch_url_text(&url).expect_err("oversized stream must be rejected");
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn fetch_url_text_accepts_a_body_exactly_at_the_cap() {
        let url = serve_once(vec![b'a'; MAX_FETCH_BYTES], "text/plain");
        let text = fetch_url_text(&url).expect("exactly MAX must be accepted");
        assert_eq!(text.len(), MAX_FETCH_BYTES);
    }

    #[test]
    fn remote_image_cap_applies_while_streaming() {
        // 65 bytes with no content-length: a buffered reader that compares
        // against the 100MB constant afterwards would accept this.
        let url = serve_once(vec![7u8; 65], "image/png");
        let err = fetch_remote_image_capped(&url, 64).expect_err("65 > 64 must be rejected");
        assert!(err.contains("too large"), "{err}");
        let url = serve_once(vec![7u8; 64], "image/png");
        let (ctype, bytes) = fetch_remote_image_capped(&url, 64).expect("exactly 64 is allowed");
        assert_eq!(ctype, "image/png");
        assert_eq!(bytes.len(), 64);
    }

    #[test]
    fn open_external_never_executes_injected_commands() {
        // A simple relative name: the injected command must not need quoting,
        // since Rust's `\"` escaping is exactly what cmd re-parses.
        let marker = format!("mdview-pwned-{}.txt", std::process::id());
        let marker_path = std::env::current_dir().unwrap().join(&marker);
        let _ = std::fs::remove_file(&marker_path);
        // Under `cmd /c start "" "<target>"` the embedded quote closes the
        // argument and `&` starts a new command (the `"&calc&"` injection
        // class). ShellExecuteW receives the whole string as one opaque,
        // nonexistent file name instead.
        let target = format!("cmd /c exit\" & cd>{marker} & \"x");
        let _ = open_external(&target);
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(!marker_path.exists(), "shell metacharacters in a target were executed");
        let _ = std::fs::remove_file(&marker_path);
    }

    #[test]
    fn open_external_reports_a_failed_launch() {
        let err = open_external("C:\\definitely\\not\\here\\nope.txt")
            .expect_err("a nonexistent target must be an error");
        assert!(err.contains("could not open"), "{err}");
    }
}

/* ================= single instance (loopback TCP, std only) ================= */

/// A second launch's request, read off the single-instance socket.
pub(crate) enum RemoteOpen {
    /// Nothing to open: focus the window and add an empty tab.
    NewTab,
    Document { name: String, text: String, base: String, source: String },
}

/// Read one single-instance message into a remote open. File and URL content
/// is loaded here, on the accepting thread, so the event loop only receives
/// ready documents.
fn remote_open_message(msg: &str) -> RemoteOpen {
    let Some(path) = msg.strip_prefix("open-file") else {
        return RemoteOpen::NewTab;
    };
    let path = path.trim().to_string();
    if path.is_empty() {
        return RemoteOpen::NewTab;
    }
    if is_http_url(&path) {
        return match fetch_url_text(&path) {
            Ok(text) => RemoteOpen::Document {
                name: short_name(&path),
                text,
                base: path.clone(),
                source: path,
            },
            Err(_) => RemoteOpen::NewTab,
        };
    }
    match read_file_limited(&path, MAX_MD_BYTES) {
        Ok(text) => RemoteOpen::Document {
            name: short_name(&path),
            text,
            base: parent_dir_of(&path),
            source: path,
        },
        Err(_) => RemoteOpen::NewTab,
    }
}

fn signal_primary(open_arg: &Option<String>) {
    let msg = match open_arg {
        Some(a) if !a.starts_with("--") => format!("open-file {}\n", a),
        _ => "new-tab\n".to_string(),
    };
    if let Ok(addr) = SINGLE_ADDR.parse() {
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(800)) {
            let _ = std::io::Write::write_all(&mut s, msg.as_bytes());
        }
    }
}

fn spawn_accept_loop(listener: TcpListener, proxy: tao::event_loop::EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = vec![0u8; 4096];
            let Ok(n) = std::io::Read::read(&mut s, &mut buf) else { continue };
            let msg = String::from_utf8_lossy(&buf[..n]).to_string();
            let event = match remote_open_message(&msg) {
                RemoteOpen::NewTab => UserEvent::NewTabRemote,
                RemoteOpen::Document { name, text, base, source } => {
                    UserEvent::OpenTabRemote { name, text, base, source }
                }
            };
            let _ = proxy.send_event(event);
        }
    });
}

#[cfg(test)]
mod remote_open_tests {
    use super::*;

    #[test]
    fn socket_messages_map_to_remote_opens() {
        assert!(matches!(remote_open_message("new-tab\n"), RemoteOpen::NewTab));
        assert!(matches!(remote_open_message("open-file \n"), RemoteOpen::NewTab));
        // An unreadable path still focuses the window instead of erroring.
        assert!(matches!(
            remote_open_message("open-file C:\\no\\such\\file.md\n"),
            RemoteOpen::NewTab
        ));
        let dir = std::env::temp_dir().join(format!("mdview-remote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("doc.md");
        std::fs::write(&path, "# hi\n").unwrap();
        match remote_open_message(&format!("open-file {}\n", path.display())) {
            RemoteOpen::Document { name, text, base, source } => {
                assert_eq!(name, "doc.md");
                assert_eq!(text, "# hi\n");
                assert_eq!(base, dir.to_string_lossy());
                assert_eq!(source, path.to_string_lossy());
            }
            RemoteOpen::NewTab => panic!("a readable file must open a document"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/* ================= global hotkey via tiny tray helper ================= */
// The old Start-Menu .lnk Hotkey trick is unreliable (Explorer often ignores
// new shortcuts, combos get stolen silently). Instead a ~1MB tray process
// owns a REAL RegisterHotKey hotkey and launches us. Still ~zero cost:
// no webview, no runtime, blocking waits only.

fn tray_exe_path() -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    let dir = cur.parent()?;
    #[cfg(target_os = "windows")]
    let cand = dir.join("mdview-tray.exe");
    #[cfg(not(target_os = "windows"))]
    let cand = dir.join("mdview-tray");
    Some(cand)
}

fn startup_link() -> PathBuf {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
        .join("mdview-tray.lnk")
}

/// Remove the legacy .lnk-hotkey shortcuts (they never fired reliably).
fn remove_legacy_links() {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    let start = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("mdview.lnk");
    let _ = std::fs::remove_file(&start);
    if let Ok(home) = std::env::var("USERPROFILE") {
        let _ = std::fs::remove_file(PathBuf::from(home).join("Desktop").join("mdview.lnk"));
    }
}

fn install_hotkey() -> i32 {
    let Some(tray) = tray_exe_path() else {
        eprintln!("cannot locate exe dir");
        return 1;
    };
    if !tray.exists() {
        eprintln!("tray helper not found at {}", tray.display());
        eprintln!("build it with: cargo build --release");
        return 1;
    }
    remove_legacy_links();
    let link = startup_link();
    let ps = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $s = $ws.CreateShortcut('{}'); \
         $s.TargetPath = '{}'; \
         $s.WorkingDirectory = '{}'; \
         $s.Description = 'mdview tray helper (global hotkey)'; \
         $s.Save();",
        link.display().to_string().replace('\'', "''"),
        tray.display().to_string().replace('\'', "''"),
        tray.parent().map(|p| p.display().to_string()).unwrap_or_default().replace('\'', "''"),
    );
    let ok = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .status()
        .map(|st| st.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("failed to create autostart shortcut");
        return 1;
    }
    // (Re)launch the helper now (it self-dedups if already running).
    let _ = std::process::Command::new(&tray).spawn();
    println!("Installed tray helper (autostart: {})", link.display());
    println!("Press Ctrl+Shift+M anywhere (tray picks a free combo if taken).");
    println!("Right-click the tray icon to open mdview or quit the helper.");
    0
}

fn uninstall_hotkey() -> i32 {
    remove_legacy_links();
    let link = startup_link();
    match std::fs::remove_file(&link) {
        Ok(_) => println!("Removed {}", link.display()),
        Err(e) => eprintln!("autostart link: {} ({e})", link.display()),
    }
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/IM", "mdview-tray.exe"])
        .status();
    0
}
