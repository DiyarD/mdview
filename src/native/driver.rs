//! A headless driver for the native window: the same view code the event loop
//! runs, without a window, so behaviour checks can run natively.
//!
//! The interface mirrors the DOM driver `tools/test-ui.js` uses today:
//! `click` on a named control, `press`/`type_text` for keys, `visible` and
//! `text` for assertions. The event loop and this driver share one keyboard
//! resolver ([`Tabs::key`]), so a check that passes here exercises the same
//! code the window runs - not a reimplementation.

use super::*;
use tao::keyboard::{Key, KeyCode, ModifiersState};

/// What a check can ask to be visible.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Visible {
    /// The find bar is open.
    FindBar,
    /// The strip holds exactly this many tabs.
    Tabs(usize),
}

/// A contents-pill control a check can click.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TocTarget {
    Pill,
    Row(usize),
    DockLeft,
    DockRight,
}

/// One native window's state plus the external actions its keys requested.
pub struct Driver {
    pub tabs: Tabs,
    width: u32,
    height: u32,
    /// Every action the keyboard resolver returned, in order.
    pub actions: Vec<KeyAction>,
    /// What a paste would read.
    pub clipboard: String,
    /// PDF exports requested (Ctrl+P or the strip button).
    pub exports: usize,
    /// A store for Ctrl+S and rename checks; none in the plain driver.
    pub store: Option<crate::db::Store>,
}

impl Driver {
    pub fn new(markdown: &str) -> Self {
        let bg = (250, 247, 241, 255);
        let tabs = Tabs::new(NativeView::new(markdown, String::new(), bg));
        let mut driver = Self {
            tabs,
            width: 1100,
            height: 750,
            actions: Vec::new(),
            clipboard: String::new(),
            exports: 0,
            store: None,
        };
        driver.tabs.resize(driver.width, driver.height);
        driver
    }

    /// One key press through the shared resolver, performing the actions the
    /// event loop would perform (paste uses the driver clipboard; export and
    /// open are recorded instead of touching the file system).
    pub fn press(
        &mut self,
        physical: KeyCode,
        key: Key<'_>,
        modifiers: ModifiersState,
    ) -> KeyAction {
        let action = self.tabs.key(&key, physical, modifiers);
        self.actions.push(action);
        match action {
            KeyAction::Paste if !self.clipboard.is_empty() => {
                let text = self.clipboard.clone();
                apply_pasted_text(&mut self.tabs, &text);
                // A pasted document may match a saved one.
                if let Some(store) = &self.store {
                    self.tabs.check_similar(store);
                }
            }
            KeyAction::ExportPdf => self.exports += 1,
            KeyAction::Save => {
                if let Some(store) = &self.store {
                    self.tabs.save(store).expect("save to the driver store");
                }
            }
            KeyAction::RenameCommit => {
                if let Some(store) = &self.store {
                    let name = self.tabs.name.clone();
                    self.tabs.rename(Some(store), &name).expect("rename in the driver store");
                }
            }
            KeyAction::HomeSearch => self.reload_home(),
            KeyAction::HomeOpen(i) => {
                if let Some(store) = &self.store {
                    open_saved(&mut self.tabs, store, i);
                }
            }
            KeyAction::AnnotationSave => {
                if let Some(store) = &self.store {
                    save_editor_note(&mut self.tabs, store);
                }
            }
            KeyAction::SaveAndCloseTab(i) => {
                if let Some(store) = &self.store {
                    let _ = self.tabs.save(store);
                }
                self.tabs.close(i);
            }
            KeyAction::SaveAndExit => {
                if let Some(store) = &self.store {
                    let _ = self.tabs.save(store);
                }
            }
            _ => {}
        }
        action
    }

    /// A Ctrl/Cmd shortcut by its letter.
    pub fn shortcut(&mut self, c: char) -> KeyAction {
        let letter = c.to_string();
        self.press(KeyCode::KeyX, Key::Character(&letter), ModifiersState::CONTROL)
    }

    /// Type text one key at a time (the find bar receives it while open).
    pub fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            let typed = ch.to_string();
            self.press(
                KeyCode::KeyX,
                Key::Character(&typed),
                ModifiersState::empty(),
            );
        }
    }

    /// Click a tab-strip control: the strip is painted offscreen and
    /// hit-tested exactly like the window does.
    pub fn click(&mut self, target: TabAction) -> bool {
        let mut engine = Engine::new();
        let mut cache = GlyphCache::new();
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        let mut hits = Vec::new();
        let strip = TAB_STRIP * self.tabs.scale;
        self.tabs.set_top_inset(strip);
        paint_tabs(&mut pixmap, &self.tabs, &mut engine, &mut cache, &mut hits);
        let Some(action) = hits.iter().find(|(_, a)| *a == target).map(|(_, a)| *a) else {
            return false;
        };
        match action {
            TabAction::Activate(i) => self.tabs.click_tab(i),
            TabAction::Close(i) => {
                self.tabs.last_tab_click = None;
                self.tabs.request_close_tab(i);
            }
            TabAction::New => {
                self.tabs.last_tab_click = None;
                self.tabs.open("", String::new());
            }
            TabAction::ExportPdf => self.exports += 1,
        }
        true
    }

    pub fn visible(&self, what: Visible) -> bool {
        match what {
            Visible::FindBar => self.tabs.find_is_open(),
            Visible::Tabs(n) => self.tabs.len() == n,
        }
    }

    /// Load the home tab's rows from the driver store, if any (the window
    /// does this when the list changes).
    pub fn reload_home(&mut self) {
        if let Some(store) = &self.store {
            let _ = self.tabs.home.load(store);
        }
    }

    /// A click on the home screen at (x, y): the screen is painted first so
    /// the hit rects are the ones the window would use.
    pub fn click_home(&mut self, x: f32, y: f32) -> HomeHit {
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        self.tabs.paint(&mut pixmap);
        let hit = self.tabs.home_click(x, y);
        match hit {
            HomeHit::Open(i) => {
                self.tabs.home.disarm();
                if let Some(store) = &self.store {
                    open_saved(&mut self.tabs, store, i);
                }
            }
            HomeHit::Delete(i) => {
                if self.tabs.home.arm_or_delete(i) {
                    if let Some(store) = &self.store {
                        if let Some(row) = self.tabs.home.rows.get(i) {
                            let id = row.id;
                            let _ = store.delete(id);
                            self.tabs.purge_home_row(id);
                        }
                    }
                    self.reload_home();
                }
            }
            _ => self.tabs.home.disarm(),
        }
        hit
    }

    /// Click the center of a named home target (painting first for its rect).
    pub fn click_home_target(&mut self, target: HomeHit) -> HomeHit {
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        self.tabs.paint(&mut pixmap);
        let rect = match target {
            HomeHit::Search => self.tabs.home.search_rect,
            HomeHit::Browse => self.tabs.home.browse_rect,
            HomeHit::Open(i) => self.tabs.home.rows.get(i).and_then(|r| r.rect),
            HomeHit::Delete(i) => self.tabs.home.rows.get(i).and_then(|r| r.delete_rect),
            HomeHit::Blur => None,
        };
        match rect {
            Some(r) => self.click_home(r.x() + r.width() / 2.0, r.y() + r.height() / 2.0),
            None => HomeHit::Blur,
        }
    }

    /// Load the active tab's stored annotations (the window does this after
    /// opening or saving).
    pub fn load_annotations(&mut self, dark: bool) {
        if let (Some(store), Some(id)) = (&self.store, self.tabs.saved_id) {
            if let Ok(rows) = store.annotation_list(id) {
                self.tabs.set_annotations(&loaded_annotations(&rows, dark));
            }
        }
    }

    /// Click the first painted annotation: its palette opens.
    pub fn click_first_annotation(&mut self) -> bool {
        let Some(pos) = self.tabs.annotations().first().map(|a| a.range.start) else {
            return false;
        };
        let Some((x, y, h)) = self.tabs.point_at_offset(pos) else { return false };
        self.tabs.open_annotation_at(x + 1.0, y + h / 2.0)
    }

    /// Click a palette control: the palette is painted first so the hit rects
    /// are real, then the shared view transition and store change run.
    pub fn click_palette(&mut self, want: AnnAction) -> bool {
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        self.tabs.paint(&mut pixmap);
        let rect = self
            .tabs
            .annotation_editor
            .as_ref()
            .and_then(|e| e.hits.iter().find(|(_, a)| *a == want).map(|(r, _)| *r));
        let Some(r) = rect else { return false };
        let Some(action) = self
            .tabs
            .annotation_palette_hit(r.x() + r.width() / 2.0, r.y() + r.height() / 2.0)
        else {
            return false;
        };
        let change = self.tabs.palette_click(action);
        apply_palette_change(&self.tabs, change, self.store.as_ref());
        self.load_annotations(false);
        true
    }

    /// Click a top-level block by span index (edit mode must be on). The
    /// document is laid out first so the block's rect is real, and the click
    /// goes through the same `edit_click` the window's mouse handler calls.
    pub fn click_block(&mut self, span: usize) -> bool {
        self.tabs.layout();
        let Some(block) = self
            .tabs
            .laid
            .as_ref()
            .and_then(|l| l.blocks.iter().find(|b| b.index == span).cloned())
        else {
            return false;
        };
        let x = self.width as f32 / 2.0;
        let y = (block.y0 + block.y1) / 2.0 - self.tabs.scroll;
        self.tabs.edit_click(x, y)
    }

    /// The open cell's draft, if any.
    pub fn cell_text(&self) -> Option<String> {
        self.tabs.cell.as_ref().map(|c| c.draft.clone())
    }

    /// The source view's draft, if open.
    pub fn source_text(&self) -> Option<String> {
        self.tabs.source_view.as_ref().map(|s| s.cell.draft.clone())
    }

    /// Resize the headless window (the contents pill needs a scrollable
    /// document, like the page).
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.tabs.resize(width, height);
    }

    /// Paint once so chrome hit rects are populated.
    pub fn paint(&mut self) {
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        self.tabs.paint(&mut pixmap);
    }

    /// Click a contents-pill control (painted first so its rect is real).
    pub fn click_toc(&mut self, target: TocTarget) -> TocHit {        self.paint();
        let rect = match target {
            TocTarget::Pill => self.tabs.toc.pill_rect,
            TocTarget::Row(i) => self
                .tabs
                .toc
                .row_hits
                .iter()
                .find(|(_, n)| *n == i)
                .map(|(r, _)| *r),
            TocTarget::DockLeft => self.tabs.toc.dock_left,
            TocTarget::DockRight => self.tabs.toc.dock_right,
        };
        let Some(r) = rect else { return TocHit::None };
        self.tabs.toc_click(r.x() + r.width() / 2.0, r.y() + r.height() / 2.0)
    }

    /// Click a similarity-banner button (painted first for its rect) and
    /// perform it: Open saved replaces the tab's document from the store.
    pub fn click_similar(&mut self, open: bool) -> SimilarHit {
        self.paint();
        let rect = self
            .tabs
            .similar
            .as_ref()
            .and_then(|o| if open { o.open_rect } else { o.dismiss_rect });
        let Some(r) = rect else { return SimilarHit::None };
        let hit = self.tabs.similar_click(r.x() + r.width() / 2.0, r.y() + r.height() / 2.0);
        match hit {
            SimilarHit::Open => {
                if let Some(store) = &self.store {
                    self.tabs.similar_open(store);
                }
            }
            SimilarHit::Dismiss => self.tabs.similar_dismiss(),
            SimilarHit::None => {}
        }
        hit
    }

    /// Click the propose button under the selection (painting first for its
    /// rect). The chrome click handler mirrors the window's.
    pub fn click_propose(&mut self) -> AnnChromeHit {
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        self.tabs.paint(&mut pixmap);
        let Some(r) = self.tabs.propose_rect else { return AnnChromeHit::None };
        self.chrome_click(r.x() + r.width() / 2.0, r.y() + r.height() / 2.0)
    }

    /// Click the count badge (toggles the panel).
    pub fn click_badge(&mut self) -> AnnChromeHit {
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        self.tabs.paint(&mut pixmap);
        let Some(r) = self.tabs.badge_rect else { return AnnChromeHit::None };
        self.chrome_click(r.x() + r.width() / 2.0, r.y() + r.height() / 2.0)
    }

    /// Click panel row `i`.
    pub fn click_panel_row(&mut self, i: usize) -> AnnChromeHit {
        let mut pixmap = Pixmap::new(self.width, self.height).expect("pixmap");
        self.tabs.paint(&mut pixmap);
        let Some(r) = self.tabs.panel_hits.iter().find(|(_, n)| *n == i).map(|(r, _)| *r) else {
            return AnnChromeHit::None;
        };
        self.chrome_click(r.x() + r.width() / 2.0, r.y() + r.height() / 2.0)
    }

    /// The event loop's annotation-chrome work.
    fn chrome_click(&mut self, x: f32, y: f32) -> AnnChromeHit {
        let hit = self.tabs.annotation_chrome_click(x, y);
        if hit == AnnChromeHit::Propose {
            if let Some(store) = self.store.as_ref() {
                propose_selection(&mut self.tabs, store);
            }
            self.load_annotations(false);
        }
        hit
    }

    /// The document's text index: what select-all plus copy would put on the
    /// clipboard (page chrome excluded).
    pub fn text(&mut self) -> String {
        self.tabs.layout();
        self.tabs
            .laid
            .as_ref()
            .map(|laid| laid.text.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn boot_creates_one_tab() {
        let d = Driver::new("# Title\n\nbody\n");
        assert!(d.visible(Visible::Tabs(1)));
    }

    #[test]
    fn ctrl_t_opens_a_tab_and_ctrl_w_closes_it() {
        let mut d = Driver::new("one\n");
        assert_eq!(d.shortcut('t'), KeyAction::Redraw);
        assert!(d.visible(Visible::Tabs(2)));
        assert_eq!(d.tabs.active(), 1);
        assert_eq!(d.shortcut('w'), KeyAction::Redraw);
        assert!(d.visible(Visible::Tabs(1)));
    }

    #[test]
    fn closing_the_last_tab_keeps_a_fresh_empty_one() {
        // The page's rule (test-ui: "closing the last tab creates a fresh
        // empty tab"), not a window that refuses to close.
        let mut d = Driver::new("# Title\n\nbody\n");
        assert_eq!(d.shortcut('w'), KeyAction::Redraw);
        assert!(d.visible(Visible::Tabs(1)));
        assert!(d.tabs.document.blocks.is_empty());
        assert_eq!(d.tabs.name, "");
    }

    #[test]
    fn tab_key_cycles_forward_and_back() {
        let mut d = Driver::new("one\n");
        d.tabs.open("two\n", "two.md".into());
        d.tabs.open("three\n", "three.md".into());
        assert_eq!(d.tabs.active(), 2);
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty());
        assert_eq!(d.tabs.active(), 0);
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::SHIFT);
        assert_eq!(d.tabs.active(), 2);
    }

    #[test]
    fn strip_clicks_activate_and_close_tabs() {
        let mut d = Driver::new("one\n");
        d.tabs.open("two\n", "two.md".into());
        assert_eq!(d.tabs.active(), 1);
        assert!(d.click(TabAction::Activate(0)));
        assert_eq!(d.tabs.active(), 0);
        assert!(d.click(TabAction::Close(0)));
        assert!(d.visible(Visible::Tabs(1)));
        // The close box of the last tab resets it instead of doing nothing.
        assert!(d.click(TabAction::Close(0)));
        assert!(d.visible(Visible::Tabs(1)));
        assert!(d.tabs.document.blocks.is_empty());
    }

    #[test]
    fn find_opens_filters_and_closes() {
        let mut d = Driver::new("# Title\n\npara one\n\npara two\n");
        assert!(!d.visible(Visible::FindBar));
        assert_eq!(d.shortcut('f'), KeyAction::Redraw);
        assert!(d.visible(Visible::FindBar));
        d.type_text("para");
        let find = d.tabs.find.as_ref().expect("find stays open");
        assert_eq!(find.query, "para");
        assert_eq!(find.matches.len(), 2);
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(!d.visible(Visible::FindBar));
    }

    #[test]
    fn paste_fills_an_empty_tab_then_opens_a_new_one() {
        let mut d = Driver::new("");
        d.clipboard = "# UI test doc\n\nalpha bravo charlie".into();
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.visible(Visible::Tabs(1)));
        assert!(matches!(d.tabs.document.blocks.first(), Some(Block::Heading(_))));
        // The tab is titled from the markdown heading, the page's titleOf.
        assert_eq!(d.tabs.name, "UI test doc");
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.visible(Visible::Tabs(2)));
    }

    #[test]
    fn a_pasted_path_opens_the_file_and_saves_under_it() {
        let dir = std::env::temp_dir().join("mdview-driver-paste");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("alpha.md");
        std::fs::write(&file, "# From disk\n\nfrom disk").expect("write");
        let mut d = Driver::new("");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        d.clipboard = file.to_string_lossy().into_owned();
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.tabs.text.contains("from disk"));
        assert_eq!(d.tabs.source_info().0, "file");
        assert_eq!(d.tabs.source_info().1, file.to_string_lossy());
        assert_eq!(d.shortcut('s'), KeyAction::Save);
        let rows = d.store.as_ref().unwrap().recent(8).unwrap();
        assert_eq!(rows.len(), 1);
        let doc = d.store.as_ref().unwrap().open_document(rows[0].id).unwrap().unwrap();
        assert_eq!(doc.source_kind, "file");
        assert_eq!(doc.source_ref, file.to_string_lossy());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_and_edit_mode_contracts() {
        // An empty document is still a document: edit mode turns on.
        let mut d = Driver::new("");
        assert_eq!(d.shortcut('e'), KeyAction::Redraw);
        assert!(d.tabs.edit_mode);
        // Escape with no cell leaves edit mode.
        assert_eq!(
            d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty()),
            KeyAction::Redraw
        );
        assert!(!d.tabs.edit_mode);
        // A clean cell closes on Escape without asking.
        let mut d = Driver::new("# one\n\nbody\n");
        d.shortcut('e');
        assert!(d.click_block(1));
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.cell.is_none());
        assert!(d.tabs.confirm.is_none());
        // Edit mode is per tab: a fresh tab never inherits it.
        let mut d = Driver::new("# one\n\nbody\n");
        d.shortcut('e');
        assert!(d.tabs.edit_mode);
        d.shortcut('t');
        assert!(!d.tabs.edit_mode);
        // Window close with a dirty cell: Cancel keeps the cell and the
        // window open.
        let mut d = Driver::new("# one\n\nbody\n");
        d.shortcut('e');
        assert!(d.click_block(1));
        d.type_text("X");
        assert_eq!(d.tabs.request_exit(), KeyAction::Redraw);
        assert!(d.tabs.confirm.is_some());
        assert_eq!(
            d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty()),
            KeyAction::Redraw
        );
        assert!(d.tabs.confirm.is_none());
        assert!(d.tabs.cell.is_some());
    }

    #[test]
    fn export_and_open_leave_the_view_untouched() {
        let mut d = Driver::new("one\n");
        assert_eq!(d.shortcut('p'), KeyAction::ExportPdf);
        assert_eq!(d.exports, 1);
        assert_eq!(d.shortcut('o'), KeyAction::OpenFile);
        assert!(d.visible(Visible::Tabs(1)));
    }

    #[test]
    fn escape_clears_the_selection_then_exits() {
        let mut d = Driver::new("alpha beta gamma\n");
        assert_eq!(d.shortcut('a'), KeyAction::Redraw);
        assert!(d.tabs.selection.is_some());
        assert_eq!(
            d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty()),
            KeyAction::Redraw
        );
        assert!(d.tabs.selection.is_none());
        assert_eq!(
            d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty()),
            KeyAction::Exit
        );
    }

    #[test]
    fn text_is_the_document_index() {
        let mut d = Driver::new("# Title\n\nbody text\n");
        let text = d.text();
        assert!(text.contains("Title"), "{text:?}");
        assert!(text.contains("body text"), "{text:?}");
    }

    #[test]
    fn ctrl_s_saves_and_rename_hits_the_same_row() {
        let mut d = Driver::new("# Saved doc\n\nbody\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        d.tabs.name = "Saved doc".into();
        assert_eq!(d.shortcut('s'), KeyAction::Save);
        let id = d.tabs.saved_id.expect("Ctrl+S records the row id");
        // Saving identical content from the same source updates the same row.
        d.shortcut('s');
        assert_eq!(d.tabs.saved_id, Some(id));
        // Rename trims, caps, and reaches the store row.
        d.tabs.rename(d.store.as_ref(), "  Renamed tab  ").expect("rename");
        assert_eq!(d.tabs.name, "Renamed tab");
        let hits = d.store.as_ref().unwrap().search("Renamed tab", 10).expect("search");
        assert!(hits.iter().any(|h| h.id == id), "{hits:?}");
        // A different pasted document is its own row.
        d.tabs.set_document("# other\n", "other".into());
        d.shortcut('s');
        assert_ne!(d.tabs.saved_id, Some(id));
    }

    #[test]
    fn double_click_renames_and_enter_commits_to_the_store() {
        let mut d = Driver::new("# doc\n\nbody\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        d.tabs.name = "old".into();
        d.shortcut('s');
        let id = d.tabs.saved_id.expect("saved");
        // Two clicks on the same card are a double click.
        d.click(TabAction::Activate(0));
        d.click(TabAction::Activate(0));
        assert!(d.tabs.renaming.is_some());
        // Replace the draft: three backspaces clear "old", then type.
        for _ in 0..3 {
            d.press(KeyCode::Backspace, Key::Backspace, ModifiersState::empty());
        }
        d.type_text("new");
        assert_eq!(
            d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty()),
            KeyAction::RenameCommit
        );
        assert_eq!(d.tabs.name, "new");
        assert_eq!(d.tabs.title(d.tabs.active()), "new");
        assert!(d.tabs.renaming.is_none());
        let hits = d.store.as_ref().unwrap().search("new", 10).expect("search");
        assert!(hits.iter().any(|h| h.id == id), "{hits:?}");
        // Escape cancels and leaves the name alone.
        d.click(TabAction::Activate(0));
        d.click(TabAction::Activate(0));
        assert!(d.tabs.renaming.is_some());
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.renaming.is_none());
        assert_eq!(d.tabs.name, "new");
    }

    #[test]
    fn home_lists_searches_and_opens_saved_documents() {
        let mut d = Driver::new("");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let alpha = {
            let store = d.store.as_ref().unwrap();
            store.save(None, "Alpha notes", "# Alpha\n\nalpha body", "", "paste", "").unwrap().id
        };
        d.store
            .as_ref()
            .unwrap()
            .save(None, "Beta notes", "# Beta\n\nbeta body", "", "paste", "")
            .unwrap();
        d.reload_home();
        assert_eq!(d.tabs.home.rows.len(), 2, "empty query lists recents");
        // Clicking the search field focuses it; typing filters the list.
        assert_eq!(d.click_home_target(HomeHit::Search), HomeHit::Search);
        assert!(d.tabs.home.focused);
        d.type_text("alpha");
        assert_eq!(d.tabs.home.query, "alpha");
        assert_eq!(d.tabs.home.rows.len(), 1);
        assert_eq!(d.tabs.home.rows[0].id, alpha);
        // Enter opens the first result in a new tab, with its row id.
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty());
        assert!(d.visible(Visible::Tabs(2)));
        assert_eq!(d.tabs.name, "Alpha notes");
        assert_eq!(d.tabs.saved_id, Some(alpha));
        // Back on the home tab, deleting a row removes it from the store.
        d.tabs.activate(0);
        d.tabs.home.focused = false;
        d.tabs.home.query.clear();
        d.tabs.home.caret = 0;
        d.reload_home();
        assert_eq!(d.tabs.home.rows.len(), 2);
        // A second view carries its own loaded home list.
        d.shortcut('t');
        d.reload_home();
        assert_eq!(d.tabs.home.rows.len(), 2);
        d.tabs.activate(0);
        d.reload_home();
        let doomed = d.tabs.home.rows[0].id;
        // Two steps: the first click arms ("Delete?"), the second deletes.
        assert_eq!(d.click_home_target(HomeHit::Delete(0)), HomeHit::Delete(0));
        assert!(d.tabs.home.armed(0));
        assert!(d.store.as_ref().unwrap().open_document(doomed).unwrap().is_some());
        assert_eq!(d.tabs.home.rows.len(), 2);
        assert_eq!(d.click_home_target(HomeHit::Delete(0)), HomeHit::Delete(0));
        assert!(d.store.as_ref().unwrap().open_document(doomed).unwrap().is_none());
        assert_eq!(d.tabs.home.rows.len(), 1);
        // The other view forgot it too: no stale row can resurrect it.
        d.tabs.activate(2);
        assert!(!d.tabs.home.rows.iter().any(|r| r.id == doomed));
        // Any other click disarms the box.
        assert_eq!(d.click_home_target(HomeHit::Delete(0)), HomeHit::Delete(0));
        assert!(d.tabs.home.armed(0));
        assert_eq!(d.click_home_target(HomeHit::Search), HomeHit::Search);
        assert!(!d.tabs.home.armed(0));
    }

    #[test]
    fn annotation_palette_edits_color_note_and_deletes() {
        let mut d = Driver::new("alpha beta gamma\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let doc_id = {
            let store = d.store.as_ref().unwrap();
            store
                .save(None, "doc", "alpha beta gamma\n", "", "paste", "")
                .expect("save")
                .id
        };
        d.tabs.saved_id = Some(doc_id);
        d.store
            .as_ref()
            .unwrap()
            .annotation_add(doc_id, "beta", "alpha ", " gamma", 6, 10, "yellow", "")
            .expect("annotation");
        d.load_annotations(false);
        assert_eq!(d.tabs.annotations().len(), 1);
        // Clicking the highlight opens its palette, collapsed while it has
        // no note.
        assert!(d.click_first_annotation());
        assert!(d.tabs.annotation_editor.is_some());
        assert!(!d.tabs.annotation_editor.as_ref().unwrap().note_focused);
        // Picking a colour updates the store row and the palette's own state
        // together (the native equivalent of the optimistic paint).
        assert!(d.click_palette(AnnAction::Color("green")));
        assert_eq!(d.tabs.annotation_editor.as_ref().unwrap().color, "green");
        let rows = d.store.as_ref().unwrap().annotation_list(doc_id).unwrap();
        assert_eq!(rows[0].color, "green");
        // The note button expands the field; typing auto-saves the note.
        assert!(d.click_palette(AnnAction::Note));
        assert!(d.tabs.annotation_editor.as_ref().unwrap().note_focused);
        d.type_text("hello");
        let rows = d.store.as_ref().unwrap().annotation_list(doc_id).unwrap();
        assert_eq!(rows[0].note, "hello");
        // Reopening a noted highlight shows its note; a note-free one is
        // collapsed.
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.annotation_editor.is_none());
        assert!(d.click_first_annotation());
        let editor = d.tabs.annotation_editor.as_ref().unwrap();
        assert!(editor.note_focused);
        assert_eq!(editor.draft, "hello");
        // Delete arms first, then deletes.
        assert!(d.click_palette(AnnAction::Delete));
        assert!(d.tabs.annotation_editor.as_ref().unwrap().armed);
        assert_eq!(d.store.as_ref().unwrap().annotation_list(doc_id).unwrap().len(), 1);
        assert!(d.click_palette(AnnAction::Delete));
        assert!(d.tabs.annotation_editor.is_none());
        assert!(d.store.as_ref().unwrap().annotation_list(doc_id).unwrap().is_empty());
        // Deleting the last highlight clears the badge.
        d.paint();
        assert!(d.tabs.badge_rect.is_none());
        // Layering: clicking an overlap opens the INNER (most specific)
        // annotation, and the palette shows its stored colour.
        let _outer = d
            .store
            .as_ref()
            .unwrap()
            .annotation_add(doc_id, "alpha beta gamma", "", "", 0, 16, "yellow", "")
            .unwrap();
        let inner = d
            .store
            .as_ref()
            .unwrap()
            .annotation_add(doc_id, "beta", "alpha ", " gamma", 6, 10, "blue", "")
            .unwrap();
        d.load_annotations(false);
        let (x, y, h) = d.tabs.point_at_offset(7).unwrap();
        assert!(d.tabs.release_click(x + 1.0, y + h / 2.0));
        let editor = d.tabs.annotation_editor.as_ref().unwrap();
        assert_eq!(editor.id, inner.id);
        assert_eq!(editor.color, "blue");
        // A click on plain text dismisses the palette.
        let (x, y, h) = d.tabs.point_at_offset(16).unwrap();
        assert!(d.tabs.release_click(x + 1.0, y + h / 2.0));
        assert!(d.tabs.annotation_editor.is_none());
    }

    #[test]
    fn propose_badge_and_panel_follow_the_annotations() {
        let mut d = Driver::new("alpha beta gamma\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let doc_id = {
            let store = d.store.as_ref().unwrap();
            store
                .save(None, "doc", "alpha beta gamma\n", "", "paste", "")
                .expect("save")
                .id
        };
        d.tabs.saved_id = Some(doc_id);
        // An unsaved edit: the anchor offsets describe the text on screen,
        // so proposing must save the document first.
        d.tabs.replace_source("alpha beta gamma!\n");
        // A selection reveals the propose button; clicking it stores a
        // highlight on the row.
        d.shortcut('a');
        assert_eq!(d.click_propose(), AnnChromeHit::Propose);
        // Storing the highlight opens no editor.
        assert!(d.tabs.annotation_editor.is_none());
        let rows = d.store.as_ref().unwrap().annotation_list(doc_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].color, "yellow");
        assert_eq!(rows[0].note, "");
        assert!(rows[0].exact.contains("alpha beta gamma!"));
        let row = d.store.as_ref().unwrap().open_document(doc_id).unwrap().unwrap();
        assert_eq!(row.text, "alpha beta gamma!\n", "the document saved before the annotation");
        // Proposing deselects: the highlight is visible and the button is gone.
        assert!(d.tabs.selection.is_none());
        d.load_annotations(false);
        assert_eq!(d.tabs.annotations().len(), 1);
        // The badge opens the panel, and a row selects its annotation.
        assert_eq!(d.click_badge(), AnnChromeHit::Badge);
        assert!(d.tabs.annotation_panel);
        assert_eq!(d.click_panel_row(0), AnnChromeHit::Row(0));
        assert!(d.tabs.selection.is_some());
        // Ctrl+Shift+A toggles the panel too.
        let shift_ctrl = ModifiersState::CONTROL | ModifiersState::SHIFT;
        d.press(KeyCode::KeyA, Key::Character("A"), shift_ctrl);
        assert!(!d.tabs.annotation_panel);
        // Annotation creation is inert in edit mode: the cell owns the
        // interaction, so a selection shows no propose button.
        d.shortcut('e');
        d.shortcut('a');
        d.paint();
        assert!(d.tabs.propose_rect.is_none());
        d.shortcut('e');
        d.paint();
        assert!(d.tabs.propose_rect.is_some());
    }

    #[test]
    fn edit_mode_opens_a_cell_types_and_commits() {
        let mut d = Driver::new("# Edit me\n\nfirst body\n\nsecond body\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let doc_id = d
            .store
            .as_ref()
            .unwrap()
            .save(None, "doc", "# Edit me\n\nfirst body\n\nsecond body\n", "", "paste", "")
            .expect("save")
            .id;
        d.tabs.saved_id = Some(doc_id);
        // Ctrl+E enables edit mode.
        assert_eq!(d.shortcut('e'), KeyAction::Redraw);
        assert!(d.tabs.edit_mode);
        // A click on the heading opens its raw source.
        assert!(d.click_block(0));
        assert_eq!(d.cell_text().as_deref(), Some("# Edit me\n"));
        // Typing lands in the cell at the caret.
        d.press(KeyCode::End, Key::End, ModifiersState::empty());
        d.type_text(" (edited)");
        assert_eq!(d.cell_text().as_deref(), Some("# Edit me (edited)\n"));
        // Ctrl+Enter applies, closes the cell and saves the document.
        assert_eq!(
            d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL),
            KeyAction::Save
        );
        assert!(d.tabs.cell.is_none());
        assert!(d.tabs.text.contains("# Edit me (edited)"));
        let row = d.store.as_ref().unwrap().open_document(doc_id).unwrap().unwrap();
        assert!(row.text.contains("# Edit me (edited)"));
        // Ctrl+E leaves edit mode.
        d.shortcut('e');
        assert!(!d.tabs.edit_mode);
    }

    #[test]
    fn edit_cells_advance_insert_delete_and_undo() {
        let mut d = Driver::new("# Edit me\n\nfirst body\n\nsecond body\n");
        d.shortcut('e');
        assert!(d.click_block(0));
        // Shift+Enter commits and moves to the next block.
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::SHIFT);
        assert_eq!(d.cell_text().as_deref(), Some("first body\n"));
        // Alt+Enter opens a new-paragraph cell after it.
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::ALT);
        assert!(d.tabs.cell.as_ref().unwrap().is_insert);
        d.type_text("inserted para");
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::SHIFT);
        assert!(d.tabs.text.contains("inserted para"));
        assert_eq!(d.tabs.document.spans.len(), 4);
        // Shift+Enter advanced into the inserted block; close it first.
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert!(d.tabs.cell.is_none());
        // Ctrl+Z outside the cell undoes the committed edits, Ctrl+Y redoes.
        d.shortcut('z');
        assert!(!d.tabs.text.contains("inserted para"));
        d.shortcut('y');
        assert!(d.tabs.text.contains("inserted para"));
        // Ctrl+A + Backspace empties a cell; committing it deletes the block.
        assert!(d.click_block(2));
        assert_eq!(d.cell_text().as_deref(), Some("inserted para\n"));
        d.shortcut('a');
        d.press(KeyCode::Backspace, Key::Backspace, ModifiersState::empty());
        assert_eq!(d.cell_text().as_deref(), Some(""));
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert_eq!(d.tabs.document.spans.len(), 3);
        // Undo restores the deleted block, redo deletes it again.
        d.shortcut('z');
        assert_eq!(d.tabs.document.spans.len(), 4);
        assert!(d.tabs.text.contains("inserted para"));
        d.shortcut('y');
        assert_eq!(d.tabs.document.spans.len(), 3);
        assert!(!d.tabs.text.contains("inserted para"));
        d.shortcut('z');
        assert_eq!(d.tabs.document.spans.len(), 4);
        // A press inside the cell keeps it; a click outside every block
        // commits it (the page's click-away).
        assert!(d.click_block(0));
        let rect = d.tabs.cell_rect().unwrap();
        let scroll = d.tabs.scroll;
        assert!(d.tabs.edit_click(rect.x() + 4.0, rect.y() + 4.0 - scroll));
        assert!(d.tabs.cell.is_some());
        let below = d.tabs.laid.as_ref().unwrap().blocks.last().map(|b| b.y1).unwrap_or(0.0) + 20.0;
        assert!(d.tabs.edit_click(5.0, below - scroll));
        // The first cell was committed by the click; the click then opened
        // the nearest block.
        assert_ne!(d.tabs.cell.as_ref().map(|c| c.span), Some(0));
        // A paragraph appended at EOF after a block with no trailing newline
        // needs its own blank line: one separator would be a soft break.
        let mut tail = Driver::new("# Tail doc\n\nlast block");
        tail.shortcut('e');
        assert!(tail.click_block(1));
        tail.press(KeyCode::Enter, Key::Enter, ModifiersState::ALT);
        tail.type_text("appended para");
        tail.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert_eq!(tail.tabs.text, "# Tail doc\n\nlast block\n\nappended para\n");
        assert_eq!(tail.tabs.document.spans.len(), 3);
    }

    #[test]
    fn ctrl_s_stays_in_the_cell_and_never_duplicates_a_new_paragraph() {
        let mut d = Driver::new("# Edit me\n\nfirst body\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let doc_id = d
            .store
            .as_ref()
            .unwrap()
            .save(None, "doc", "# Edit me\n\nfirst body\n", "", "paste", "")
            .expect("save")
            .id;
        d.tabs.saved_id = Some(doc_id);
        d.shortcut('e');
        assert!(d.click_block(1));
        d.press(KeyCode::End, Key::End, ModifiersState::empty());
        d.type_text(" cell-save-marker");
        // Ctrl+S saves what was typed and keeps the cell open.
        assert_eq!(d.shortcut('s'), KeyAction::Save);
        assert!(d.cell_text().unwrap().contains("cell-save-marker"));
        let row = d.store.as_ref().unwrap().open_document(doc_id).unwrap().unwrap();
        assert!(row.text.contains("cell-save-marker"));
        // Closing afterwards renders the saved text.
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert!(d.tabs.cell.is_none());
        assert!(d.tabs.text.contains("cell-save-marker"));
        // A new-paragraph cell: two Ctrl+S in a row must write it exactly once.
        assert!(d.click_block(1));
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::ALT);
        assert!(d.tabs.cell.as_ref().unwrap().is_insert);
        d.type_text("once-only para");
        assert_eq!(d.shortcut('s'), KeyAction::Save);
        assert_eq!(d.shortcut('s'), KeyAction::Save);
        assert!(d.tabs.cell.is_some(), "the cell stays open across Ctrl+S");
        let row = d.store.as_ref().unwrap().open_document(doc_id).unwrap().unwrap();
        assert_eq!(row.text.matches("once-only para").count(), 1);
        // Repeated saves keep one document row.
        assert_eq!(d.store.as_ref().unwrap().recent(8).unwrap().len(), 1);
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert_eq!(d.tabs.text.matches("once-only para").count(), 1);
        // A remembered "discard" choice is honoured without asking.
        d.tabs.esc_action = Some("discard".into());
        assert!(d.click_block(1));
        d.press(KeyCode::End, Key::End, ModifiersState::empty());
        d.type_text(" never-saved");
        let before = d.tabs.text.clone();
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.confirm.is_none());
        assert!(d.tabs.cell.is_none());
        assert_eq!(d.tabs.text, before);
    }

    #[test]
    fn closing_mid_edit_asks_then_applies_or_discards() {
        let mut d = Driver::new("# one\n\nbody\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let doc_id = d
            .store
            .as_ref()
            .unwrap()
            .save(None, "doc", "# one\n\nbody\n", "", "paste", "")
            .expect("save")
            .id;
        d.tabs.saved_id = Some(doc_id);
        d.shortcut('e');
        assert!(d.click_block(0));
        d.type_text("X"); // at the caret start: "X# one\n"
        // Ctrl+W asks first: the tab is still there.
        assert_eq!(d.shortcut('w'), KeyAction::Redraw);
        assert!(d.tabs.confirm.is_some());
        assert_eq!(d.tabs.len(), 1);
        // Cancel keeps the tab and the cell.
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.confirm.is_none());
        assert!(d.tabs.cell.is_some());
        // Discard drops the edit and closes the (last) tab to an empty one.
        d.shortcut('w');
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty()); // focus Discard
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty());
        assert!(d.tabs.confirm.is_none());
        assert!(d.tabs.cell.is_none());
        assert_eq!(d.tabs.text, "");
        assert_eq!(d.tabs.len(), 1);
        // Apply commits and saves before the tab closes.
        let doc_id = d
            .store
            .as_ref()
            .unwrap()
            .save(None, "two", "# two\n\nbody\n", "", "paste", "")
            .expect("save")
            .id;
        d.tabs.open("# two\n\nbody\n", "two".into());
        d.tabs.saved_id = Some(doc_id);
        d.shortcut('e');
        assert!(d.click_block(0));
        d.press(KeyCode::End, Key::End, ModifiersState::empty());
        d.type_text("!");
        d.shortcut('w');
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty());
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty()); // focus Save & close
        assert_eq!(
            d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty()),
            KeyAction::SaveAndCloseTab(1)
        );
        let row = d.store.as_ref().unwrap().open_document(doc_id).unwrap().unwrap();
        assert!(row.text.contains("# two!"));
        // Escape with uncommitted text asks once and remembers the choice.
        d.tabs.open("# three\n\nbody\n", "three".into());
        d.shortcut('e');
        assert!(d.click_block(0));
        d.type_text("Y");
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.confirm.is_some());
        {
            let prompt = d.tabs.confirm.as_ref().unwrap();
            assert_eq!(prompt.cancel, "Cancel");
            assert_eq!(prompt.discard, "Discard changes");
            assert_eq!(prompt.apply, "Keep & apply");
            assert_eq!(prompt.focus, 0);
        }
        // Cancel keeps the cell and saves no preference.
        assert_eq!(
            d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty()),
            KeyAction::Redraw
        );
        assert!(d.tabs.confirm.is_none());
        assert!(d.tabs.cell.is_some());
        assert!(d.tabs.esc_action.is_none());
        // Ask again and Keep & apply (focus 2).
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty());
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty());
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty());
        assert_eq!(d.tabs.esc_action.as_deref(), Some("apply"));
        assert!(d.tabs.cell.is_none());
        assert!(d.tabs.text.contains("Y# three"));
        let prefs: serde_json::Value = serde_json::from_str(&d.tabs.prefs_json()).unwrap();
        assert_eq!(prefs["escAction"], "apply");
        // The remembered choice applies directly: no prompt next time.
        assert!(d.click_block(0));
        d.type_text("Z");
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.confirm.is_none());
        assert!(d.tabs.text.contains("ZY# three"));
        // A window-close request with an uncommitted edit asks too.
        assert!(d.click_block(0));
        d.type_text("Q");
        assert_eq!(d.tabs.request_exit(), KeyAction::Redraw);
        assert!(d.tabs.confirm.is_some());
        // Discard allows the exit.
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty());
        assert_eq!(
            d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty()),
            KeyAction::Exit
        );
    }

    #[test]
    fn similar_document_offer_opens_or_dismisses() {
        let mut d = Driver::new("");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let text = "# Sim doc\n\nsim-target-marker alpha bravo charlie";
        let doc_id = d
            .store
            .as_ref()
            .unwrap()
            .save(None, "Renamed doc", text, "", "paste", "")
            .expect("save")
            .id;
        // Pasting a matching document offers the saved one (never a silent
        // swap).
        d.clipboard = text.into();
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.tabs.similar.is_some());
        let message = d.tabs.similar.as_ref().unwrap().message();
        assert!(message.contains("Renamed doc"), "{message}");
        assert!(message.starts_with("This is identical to"), "{message}");
        // Dismiss hides it for this tab, and it is not offered again.
        assert_eq!(d.click_similar(false), SimilarHit::Dismiss);
        assert!(d.tabs.similar.is_none());
        assert!(d.tabs.similar_dismissed);
        d.tabs.check_similar(d.store.as_ref().unwrap());
        assert!(d.tabs.similar.is_none());
        // A fresh tab pasting it again offers it; Open saved replaces the
        // tab with the stored document and adopts its row.
        d.shortcut('t');
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.tabs.similar.is_some());
        assert_eq!(d.click_similar(true), SimilarHit::Open);
        assert!(d.tabs.similar.is_none());
        assert_eq!(d.tabs.saved_id, Some(doc_id));
        assert_eq!(d.tabs.text, text);
    }

    #[test]
    fn reopening_a_saved_document_restores_its_annotations() {
        let mut d = Driver::new("");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let doc_id = d
            .store
            .as_ref()
            .unwrap()
            .save(None, "Annotated", "alpha beta gamma\n", "", "paste", "")
            .expect("save")
            .id;
        d.store
            .as_ref()
            .unwrap()
            .annotation_add(doc_id, "beta", "alpha ", " gamma", 6, 10, "green", "a note")
            .expect("annotation");
        d.reload_home();
        // Open the row from the home screen: its annotation loads with it.
        assert_eq!(d.click_home_target(HomeHit::Open(0)), HomeHit::Open(0));
        assert_eq!(d.tabs.saved_id, Some(doc_id));
        assert_eq!(d.tabs.annotations().len(), 1);
        assert_eq!(d.tabs.anchors[0].color_name, "green");
        assert_eq!(d.tabs.anchors[0].note, "a note");
    }

    #[test]
    fn toc_lists_headings_jumps_and_docks() {
        // A long tail so the last heading can reach the top of the viewport.
        let tail = "filler line\n\n".repeat(40);
        let mut d = Driver::new(&format!(
            "# One\n\nintro\n\n## Two\n\nmiddle\n\n### Three\n\n{tail}"
        ));
        // The pill needs a scrollable document: shrink the window.
        d.resize(1100, 220);
        d.paint();
        assert_eq!(d.tabs.toc.items.len(), 3);
        assert!(d.tabs.toc.pill_rect.is_some());
        // Clicking the pill opens the menu with one row per heading.
        assert_eq!(d.click_toc(TocTarget::Pill), TocHit::Toggled);
        assert!(d.tabs.toc.open);
        d.paint();
        assert_eq!(d.tabs.toc.row_hits.len(), 3);
        // Clicking the third row jumps to its block and closes the menu.
        assert_eq!(d.click_toc(TocTarget::Row(2)), TocHit::Jump(2));
        assert!(!d.tabs.toc.open);
        assert!(d.tabs.scroll > 0.0);
        let span = d.tabs.toc.items[2].span;
        let block_y = d
            .tabs
            .laid
            .as_ref()
            .unwrap()
            .blocks
            .iter()
            .find(|b| b.index == span)
            .unwrap()
            .y0;
        assert!((block_y - d.tabs.scroll - d.tabs.top_inset).abs() < 1.0);
        // The active heading follows the jump.
        d.paint();
        assert_eq!(d.tabs.toc.active, 2);
        // Docking moves the pill and is carried in the prefs object.
        assert_eq!(d.click_toc(TocTarget::Pill), TocHit::Toggled);
        assert_eq!(d.click_toc(TocTarget::DockRight), TocHit::DockChanged);
        assert_eq!(d.tabs.toc.pos, TocPos::Right);
        let prefs: serde_json::Value = serde_json::from_str(&d.tabs.prefs_json()).unwrap();
        assert_eq!(prefs["tocPos"], "right");
        // A docked pill's remaining arrow leads back to the center.
        assert_eq!(d.click_toc(TocTarget::Pill), TocHit::Toggled);
        assert_eq!(d.click_toc(TocTarget::DockLeft), TocHit::DockChanged);
        assert_eq!(d.tabs.toc.pos, TocPos::Center);
        // Restoring prefs restores the docking.
        d.tabs.apply_prefs_json("{\"tocPos\":\"left\"}");
        assert_eq!(d.tabs.toc.pos, TocPos::Left);
        // A document that fits the window never shows the pill.
        d.resize(1100, 4000);
        d.paint();
        assert!(d.tabs.toc.pill_rect.is_none());
    }

    #[test]
    fn display_settings_zoom_width_theme_and_prefs() {
        let mut d = Driver::new("# one\n\nbody\n");
        // Zoom in 0.1 steps, capped at 2.2; Ctrl+0 resets.
        assert_eq!(
            d.press(KeyCode::Equal, Key::Character("="), ModifiersState::CONTROL),
            KeyAction::Display
        );
        assert!((d.tabs.font_scale - 1.1).abs() < 1.0e-6);
        d.press(KeyCode::Minus, Key::Character("-"), ModifiersState::CONTROL);
        assert!((d.tabs.font_scale - 1.0).abs() < 1.0e-6);
        for _ in 0..20 {
            d.press(KeyCode::Equal, Key::Character("="), ModifiersState::CONTROL);
        }
        assert_eq!(d.tabs.font_scale, 2.2);
        d.press(KeyCode::Digit0, Key::Character("0"), ModifiersState::CONTROL);
        assert_eq!(d.tabs.font_scale, 1.0);
        // Reading width: 40 px steps, clamped to 620..1180.
        d.press(KeyCode::BracketLeft, Key::Character("["), ModifiersState::empty());
        assert_eq!(d.tabs.read_width, 820.0);
        d.press(KeyCode::BracketRight, Key::Character("]"), ModifiersState::empty());
        assert_eq!(d.tabs.read_width, 860.0);
        for _ in 0..10 {
            d.press(KeyCode::BracketLeft, Key::Character("["), ModifiersState::empty());
        }
        assert_eq!(d.tabs.read_width, 620.0);
        // Theme toggles, and the theme follows it.
        let was_dark = d.tabs.dark;
        d.press(
            KeyCode::KeyD,
            Key::Character("D"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert_eq!(d.tabs.dark, !was_dark);
        assert_eq!(Theme::is_dark(d.tabs.theme.bg), d.tabs.dark);
        // F11 asks the window for fullscreen.
        assert_eq!(
            d.press(KeyCode::F11, Key::F11, ModifiersState::empty()),
            KeyAction::Fullscreen
        );
        // Prefs round-trip (the page's keys and ranges).
        assert!(d
            .tabs
            .apply_prefs_json("{\"theme\":\"dark\",\"fontScale\":1.5,\"readWidth\":1000}"));
        assert!(d.tabs.dark);
        assert_eq!(d.tabs.font_scale, 1.5);
        assert_eq!(d.tabs.read_width, 1000.0);
        // Out-of-range values are ignored, like the page.
        assert!(!d.tabs.apply_prefs_json("{\"fontScale\":9.0,\"readWidth\":100}"));
        assert_eq!(d.tabs.font_scale, 1.5);
        assert_eq!(d.tabs.read_width, 1000.0);
        // The saved object carries the current values.
        let saved: serde_json::Value = serde_json::from_str(&d.tabs.prefs_json()).unwrap();
        assert_eq!(saved["fontScale"], 1.5);
        assert_eq!(saved["readWidth"], 1000.0);
        assert_eq!(saved["theme"], "dark");
    }

    #[test]
    fn source_view_round_trips_and_owns_its_toggle() {
        let mut d = Driver::new("# Title\n\nbody\n");
        d.store = Some(crate::db::Store::open_in_memory().expect("store"));
        let doc_id = d
            .store
            .as_ref()
            .unwrap()
            .save(None, "doc", "# Title\n\nbody\n", "", "paste", "")
            .expect("save")
            .id;
        d.tabs.saved_id = Some(doc_id);
        let shift_ctrl = ModifiersState::CONTROL | ModifiersState::SHIFT;
        // Ctrl+Shift+E opens the whole-document source view with the source.
        d.press(KeyCode::KeyE, Key::Character("E"), shift_ctrl);
        assert_eq!(d.source_text().as_deref(), Some("# Title\n\nbody\n"));
        // Ctrl+E cannot toggle edit mode underneath it.
        d.shortcut('e');
        assert!(!d.tabs.edit_mode);
        assert!(d.tabs.source_view.is_some());
        // Typing lands at the caret; Ctrl+Enter applies and closes.
        d.press(KeyCode::End, Key::End, ModifiersState::empty());
        d.type_text("!");
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert!(d.tabs.source_view.is_none());
        assert_eq!(d.tabs.text, "# Title!\n\nbody\n");
        // The apply is one patch: Ctrl+Z outside the view restores the
        // document (edit mode first, as the page requires), Ctrl+Y redoes.
        // It also reaches the store (auto-save) and never changes the tab
        // count.
        let row = d.store.as_ref().unwrap().open_document(doc_id).unwrap().unwrap();
        assert_eq!(row.text, "# Title!\n\nbody\n");
        assert_eq!(d.tabs.len(), 1);
        d.shortcut('e');
        d.shortcut('z');
        assert_eq!(d.tabs.text, "# Title\n\nbody\n");
        d.shortcut('y');
        assert_eq!(d.tabs.text, "# Title!\n\nbody\n");
        // Ctrl+Shift+E inside the view applies it and never re-opens it.
        d.press(KeyCode::KeyE, Key::Character("E"), shift_ctrl);
        assert!(d.tabs.source_view.is_some());
        d.type_text("X");
        d.press(KeyCode::KeyE, Key::Character("E"), shift_ctrl);
        assert!(d.tabs.source_view.is_none());
        assert_eq!(d.tabs.text, "X# Title!\n\nbody\n");
        // Ctrl+S applies what is on screen and leaves the view open.
        d.press(KeyCode::KeyE, Key::Character("E"), shift_ctrl);
        d.press(KeyCode::End, Key::End, ModifiersState::empty());
        d.type_text("\nsaved marker");
        assert_eq!(d.shortcut('s'), KeyAction::Save);
        assert!(d.tabs.source_view.is_some());
        let row = d.store.as_ref().unwrap().open_document(doc_id).unwrap().unwrap();
        assert!(row.text.contains("saved marker"));
        // Paste inserts at the caret and never replaces the tab.
        let before = d.tabs.text.clone();
        d.clipboard = "SRCPASTE".into();
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.source_text().unwrap().contains("SRCPASTE"));
        assert_eq!(d.tabs.text, before);
        // Escape with uncommitted text asks first; Keep & apply closes it.
        d.press(KeyCode::Escape, Key::Escape, ModifiersState::empty());
        assert!(d.tabs.confirm.is_some());
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty());
        d.press(KeyCode::Tab, Key::Tab, ModifiersState::empty());
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::empty());
        assert!(d.tabs.source_view.is_none());
        assert!(d.tabs.text.contains("SRCPASTE"));
        // Emptying the source view empties the document.
        d.press(KeyCode::KeyE, Key::Character("E"), shift_ctrl);
        d.shortcut('a');
        d.press(KeyCode::Backspace, Key::Backspace, ModifiersState::empty());
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert!(d.tabs.source_view.is_none());
        assert_eq!(d.tabs.text, "");
    }

    #[test]
    fn opening_a_cell_pushes_later_blocks_down_and_closing_restores_them() {        let mut d = Driver::new("# one\n\nbody two\n");
        d.shortcut('e');
        d.tabs.layout();
        let tops = |d: &Driver| -> Vec<(usize, f32)> {
            d.tabs
                .laid
                .as_ref()
                .unwrap()
                .blocks
                .iter()
                .map(|b| (b.index, b.y0))
                .collect()
        };
        let before = tops(&d);
        assert_eq!(before.len(), 2);
        assert!(d.click_block(0));
        let during = tops(&d);
        // The edited block stays; everything after it moves down by the
        // cell's extra height (never up: the card covers the block).
        assert_eq!(during[0], before[0]);
        assert!(during[1].1 > before[1].1);
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert_eq!(tops(&d), before);
    }

    #[test]
    fn cell_edits_keep_crlf_and_paste_at_the_caret() {
        let mut d = Driver::new("# CRLF doc\r\n\r\nbody\r\n");
        d.shortcut('e');
        assert!(d.click_block(1));
        d.press(KeyCode::End, Key::End, ModifiersState::empty());
        d.type_text("!");
        d.press(KeyCode::Enter, Key::Enter, ModifiersState::CONTROL);
        assert_eq!(d.tabs.text, "# CRLF doc\r\n\r\nbody!\r\n");
        // A paste inside a cell inserts at the caret and never replaces the tab.
        assert!(d.click_block(0));
        let before = d.tabs.text.clone();
        d.clipboard = "PASTE".into();
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.cell_text().unwrap().contains("PASTE"));
        assert_eq!(d.tabs.text, before);
        assert_eq!(d.tabs.len(), 1);
        // Bare [ and ] inside a cell type into it, never resizing the page.
        let width = d.tabs.read_width;
        let draft = d.cell_text().unwrap();
        d.press(KeyCode::BracketLeft, Key::Character("["), ModifiersState::empty());
        d.press(KeyCode::BracketRight, Key::Character("]"), ModifiersState::empty());
        assert_eq!(d.tabs.read_width, width);
        assert!(d.cell_text().unwrap().chars().count() >= draft.chars().count() + 2);
    }
}
