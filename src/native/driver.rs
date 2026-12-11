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
        let tabs = Tabs::new(NativeView::new(markdown, String::new(), bg), bg);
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
                self.tabs.close(i);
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
        d.clipboard = "# pasted\n\nbody".into();
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.visible(Visible::Tabs(1)));
        assert!(matches!(d.tabs.document.blocks.first(), Some(Block::Heading(_))));
        assert_eq!(d.shortcut('v'), KeyAction::Paste);
        assert!(d.visible(Visible::Tabs(2)));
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
}
