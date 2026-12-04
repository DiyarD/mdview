I studied `frontend/index.html`, `src/main.rs`, `src/db.rs`, `Cargo.toml`, and `tools/vendor-cm6-entry.mjs`. Every symptom you described traces directly to concrete event, state, and async-race bugs—mostly in `frontend/index.html`, plus one window-close gap in `src/main.rs`.

Here is the full breakdown of what is causing each issue and how to fix it.

---

### 1. Intermittent / unpredictable entering & exiting (`Ctrl+Shift+E` and `Ctrl+E`)

#### A. `Ctrl+Shift+E` inside Source View closes and immediately re-opens it
In `toggleSourceView()`, CodeMirror binds `Shift-Mod-e`:
```js
const keys = [
  { key: "Mod-Enter", run: () => { closeSourceView(true); return true; } },
  { key: "Shift-Mod-e", run: () => { closeSourceView(true); return true; } },
];
```
And the global `document` `keydown` listener **also** binds `Ctrl+Shift+E`:
```js
if(mod && e.shiftKey && (e.key==="e"||e.key==="E")){ e.preventDefault(); void toggleSourceView(); }
```
CodeMirror 6 calls `preventDefault()` when a keymap command returns `true`, **not** `stopPropagation()`. And in DOM dispatch, removing `.srcview` from the DOM during bubbling does not stop the event from continuing up to `document`. So when focus is inside the CodeMirror editor and you press `Ctrl+Shift+E`:
1. CodeMirror's `Shift-Mod-e` runs `closeSourceView(true)` (`sourceView` becomes `null`).
2. The *same* `keydown` event bubbles up to `document`.
3. `toggleSourceView()` sees `sourceView === null` and **immediately re-opens `sourceView`**.
4. Whenever focus happens *not* to be inside `.cm-content` (e.g., you clicked `.srcview-bar` or focus hadn't settled), CodeMirror's keymap doesn't fire and `document` closes it cleanly—making it feel completely random.

**Fix:** Remove `{ key: "Shift-Mod-e", ... }` from `toggleSourceView()`'s CodeMirror `keys` array so `document`'s global `keydown` handler is the single owner of `Ctrl+Shift+E` for both opening and closing. (Keep `Mod-Enter` in CodeMirror's `keys`.)

#### B. Async `ensureCM()` races & `Ctrl+E` colliding with `sourceView`
1. **Double-open race:** `toggleSourceView()` awaits `ensureCM()` before assigning `sourceView`. Pressing `Ctrl+Shift+E` twice while CodeMirror is loading opens **two** stacked `.srcview` overlays (the first becomes orphaned and unclosable). Similarly, `setEditMode(true)` uses `void ensureCM().then(...)` with no tab/cancellation check—switching to an empty Home tab or pressing `Ctrl+E` twice while loading still activates `editMode` unexpectedly.
2. **`Ctrl+E` / `#editBtn` active while `sourceView` is open:** `.srcview` starts below `#bar` (`inset: var(--bar-h) 0 0 0`), so `#editBtn` remains clickable and `Ctrl+E` isn't blocked. Pressing `Ctrl+E` while `sourceView` is open sets `editMode = true` *underneath* `.srcview`; pressing it a second time calls `setEditMode(false)`, which hits `if(sourceView) closeSourceView(false)`—**silently discarding all your edits in `sourceView`**.
3. **AltGr / tab-switch state leaks:**
   - The `keydown` handler checks `mod` (`ctrlKey || metaKey`) without `!e.altKey`, so `AltGr+E` on international layouts triggers `setEditMode`.
   - `switchTab()` doesn't exit `editMode` when switching to an unrendered Home tab (`#editBtn` ends up both `disabled` and `aria-pressed="true"`).
   - `setMarkdown()` / `openSavedDocument(..., replaceTab)` doesn't clear `activeCell` before replacing `page.innerHTML`, stranding `activeCell` on detached DOM nodes.
   - `focusBlock()` doesn't serialize clicks during `await commitCell("blur")`, so rapid block-to-block clicks can have the earlier `renderTab()` wipe out the newly opened `.md-cell`.

---

### 2. Selecting text inside the edit box and releasing outside exits the edit box

Look at the edit-mode `click` listener on `document`:
```js
if(target.closest(".md-cell")) return; // the editor handles its own clicks
const blk = target.closest(".md-block[data-blk]");
if(!blk){ if(activeCell) void commitCell("blur"); return; }
```
When you `pointerdown` inside `.md-cell`, drag to select text, move your cursor outside `.md-cell` (into the `.page` margin, over another block, or onto `#bar`), and release (`pointerup`), the browser dispatches the resulting `click` event on the **nearest common ancestor** of the press and release targets (e.g., `.markdown-body`, `.page`, or `document.body`).

Because that common ancestor is *outside* `.md-cell`, `target.closest(".md-cell")` is `null` and `target.closest(".md-block[data-blk]")` is `null`, so the handler runs `commitCell("blur")` and closes your edit box.

**Fix:** Track where the pointer gesture started in a capture-phase `pointerdown` listener:
```js
let cellPointerDown = false;
document.addEventListener("pointerdown", e => {
  cellPointerDown = !!(e.target instanceof Element && e.target.closest(".md-cell"));
}, true);
document.addEventListener("pointerup", () => {
  setTimeout(() => { cellPointerDown = false; }, 0);
}, true);
document.addEventListener("pointercancel", () => { cellPointerDown = false; }, true);
window.addEventListener("blur", () => { cellPointerDown = false; });
```
Then at the top of the edit-mode `click` handler:
```js
if(e.isTrusted && cellPointerDown){ cellPointerDown = false; return; }
```
*(Checking `e.isTrusted` also ensures synthetic `click` events in automated tests without a preceding `pointerdown` continue to work.)*

Additionally, if you are in `editMode` with no cell open and drag-select text across a rendered block to copy it, `click` fires on release and opens that block in `.md-cell`. Guarding `if(e.isTrusted && !activeCell){ const sel = window.getSelection(); if(sel && !sel.isCollapsed) return; }` avoids hijacking drag-selections on rendered text too.

---

### 3. Saving & Autosaving bugs

There are several overlapping issues here:

1. **`Ctrl+S` (`saveCurrent()`) ignores `sourceView` completely:**
   `saveCurrent()` only checks `if(activeCell) commitCell("stay");`—it never reads `sourceView.view.state.sliceDoc()`. Pressing `Ctrl+S` while in `sourceView` saves the **old** `t.md`.

2. **`Ctrl+S` inside an active `.md-cell` (`commitCell("stay")`) causes four bugs:**
   - **Duplicate racing saves:** `commitCell("stay")` fires `void mdviewAutoSaveDocument(t, true)` (`auto_save_document`) *and then* `saveCurrent()` immediately fires `dbCall("save_document", ...)` without waiting for the first to resolve. If `t.savedId == null`, both send `doc_id: null`.
   - **Stale DOM never re-renders:** `commitCell("stay")` sets `c.orig = src` without calling `renderTab(t, true)`. When you later close the cell (`Ctrl+Enter` or blur), `src === c.orig`, so `changed` is `false` and `renderTab` **is skipped**—the page keeps displaying the pre-edit HTML even though `t.md` was modified and saved.
   - **Duplicate paragraphs on insert cells:** If `c.isInsert` is `true` (`Alt+Enter` new paragraph), `commitCell("stay")` splices the new paragraph into `t.md` but leaves `c.isInsert = true` and doesn't advance `c.start`/`c.end`. The next commit inserts a **second** copy of the paragraph.
   - **Annotation corruption while a cell is open:** `flushAutoSave()` calls `mdvAnnotationsRefresh(t.id)`. However, `ANN_SKIP` does **not** exclude `.md-cell` or `.md-block-hidden`. If `mdvAnnotationsRefresh` runs while `.md-cell` is open (such as during `Ctrl+S`), `annFlat()` walks straight into CodeMirror's raw markdown and the `.cell-bar` UI text, and can mark valid annotations as `"orphan"` in SQLite.

3. **`flushAutoSave()` is not serialized and races with `renderTab()`:**
   - `flushAutoSave()` has no in-flight lock. Two overlapping flushes when `t.savedId == null` can both read `t.savedId == null` and insert duplicate rows in `documents.db`.
   - `autoSaveJobs` pushes entries into an array without deduplicating per tab, so a burst can fire redundant IPC writes.
   - Calling `mdvAnnotationsRefresh(t.id)` inside `flushAutoSave()` races with `renderTab()`'s own `mdvAnnotationsRefresh(t.id)`—if `auto_save_document` finishes before `rust("render")`, annotations are re-resolved against the **old** DOM.

4. **No live debounced autosave while typing:**
   `mdviewAutoSaveDocument` is only triggered when committing a cell or closing `sourceView`. Long edits inside `.md-cell` or `.srcview` are never autosaved while typing. Adding an `EditorView.updateListener` (`if (u.docChanged) ...`) to schedule a debounced DB save of the current draft fixes this.

5. **Window close (`CloseRequested`) exits without flushing or confirming:**
   In `src/main.rs`:
   ```rust
   WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,
   ```
   Closing the window (`Alt+F4` or `×`) while mid-edit in `activeCell` or `sourceView` (or while a debounced autosave is pending) exits the process immediately without flushing or prompting.

6. **Edge cases in empty docs / insert cells / pasted paths:**
   - **Empty doc lock-out:** Deleting all text in `sourceView` sets `t.md = ""`, which disables `#editBtn` (`!t.md`) and makes `saveCurrent()` / `mdviewAutoSaveDocument()` exit early (`if(!t || !t.md)`). (Only the unrendered Home tab `!t.rendered` should be uneditable/unsavable.)
   - **Insert cell (`Alt+Enter`) at EOF without trailing newline:** `chunk = sep + body + sep` only inserts a single newline after a block that lacked a trailing `\n`, which CommonMark merges into the previous paragraph as a soft line break instead of a new paragraph.
   - **Path paste `source_ref` collision (`ingestText`):** Pasting a file path calls `openDocs([{ text, name, base: parentDir(p) }])` without `source: p`, so `sourceInfo()` sets `sourceRef` to the parent folder rather than the file path—causing different files pasted by path from the same folder to overwrite each other's row in SQLite.

---

### Concrete Frontend Fixes (`frontend/index.html`)

Here are drop-in replacements for the affected sections in `frontend/index.html` that resolve the JS bugs together:

#### 1. Add `.md-cell, .md-block-hidden` to `ANN_SKIP`
```js
const ANN_SKIP = "svg, .mermaid, .katex-mathml, script, style, noscript, [aria-hidden='true'], #annPanel, #annEditor, .ann-note-marker, .md-cell, .md-block-hidden";
```

#### 2. Serialize `flushAutoSave` & coalesce per tab (and remove premature annotation refresh)
```js
const autoSavePending = new Map(); // tab -> { resolvers: [] }
let autoSaveTimer = 0;
let autoSaveInFlight = null;

window.mdviewAutoSaveDocument = function(t, immediate, overrideText){
  return new Promise(resolve=>{
    if(!useIpc() || !t || !t.rendered){ resolve(null); return; }
    let entry = autoSavePending.get(t);
    if(!entry){ entry = { resolvers: [], text: undefined }; autoSavePending.set(t, entry); }
    if(typeof overrideText === "string") entry.text = overrideText;
    entry.resolvers.push(resolve);
    if(immediate){ clearTimeout(autoSaveTimer); void runAutoSave(); return; }
    clearTimeout(autoSaveTimer);
    autoSaveTimer = setTimeout(() => { void runAutoSave(); }, 500);
  });
};

function runAutoSave(){
  if(autoSaveInFlight) return autoSaveInFlight;
  autoSaveInFlight = (async ()=>{
    try{
      while(autoSavePending.size){
        const batch = Array.from(autoSavePending.entries());
        autoSavePending.clear();
        for(const [t, { resolvers, text }] of batch){
          const body = typeof text === "string" ? text : t.md;
          try{
            const d = await dbCall("auto_save_document", {
              doc_id: t.savedId == null ? null : t.savedId,
              title: t.name, text: body, base: t.base||"",
              source_kind: t.sourceKind, source_ref: t.sourceRef
            });
            if(d && d.id != null){
              const wasNew = t.savedId == null;
              t.savedId = d.id;
              updateSaveState();
              if(wasNew && !activeCell && !sourceView) mdvAnnotationsRefresh(t.id);
            }
            for(const r of resolvers) r(d);
          }catch(e){
            showErr(t, "Could not auto-save the document: " + (e.message||e));
            for(const r of resolvers) r(null);
          }
        }
      }
    }finally{
      autoSaveInFlight = null;
    }
  })();
  return autoSaveInFlight;
}
```

#### 3. Fix `saveCurrent()` for both `activeCell` and `sourceView`
```js
async function saveCurrent(){
  const t = cur(); if(!t || !t.rendered) return;
  if(!useIpc()){ showErr(t, "Saving needs the mdview app."); return; }

  // Wait for any in-flight autosave so t.savedId is up-to-date before save_document.
  clearTimeout(autoSaveTimer);
  if(autoSavePending.size || autoSaveInFlight){
    if(activeCell || sourceView) autoSavePending.delete(t);
    if(autoSaveInFlight) await autoSaveInFlight;
  }

  if(sourceView && sourceView.tab === t){
    const src = sourceView.view.state.sliceDoc();
    if(src !== t.md){
      pushFullDocPatch(t, sourceView.orig, src);
      t.md = src; t.dirty = true; t.edited = true;
      sourceView.orig = src;
    }
  } else if(activeCell && activeCell.tab === t){
    await commitCell("stay", /* skipAutoSave */ true);
  }

  try{
    const d = await dbCall("save_document", {
      doc_id: t.savedId, title: t.name, text: t.md,
      base: t.base||"", source_kind: t.sourceKind, source_ref: t.sourceRef
    });
    if(!d || typeof d !== "object" || d.id == null) throw new Error("bad response");
    const wasNew = t.savedId == null;
    t.savedId = d.id;
    if(d.title) t.name = d.title;
    if(wasNew && !activeCell && !sourceView) mdvAnnotationsRefresh(t.id);
    paintTabs();
    updateSaveState();
    updateWindowTitle();
    const b = $("#save");
    if(b){ b.classList.add("flash"); setTimeout(()=> b.classList.remove("flash"), 600); }
  }catch(e){
    showErr(t, "Could not save: " + (e.message||e));
  }
}
```

#### 4. Fix `setEditMode`, `toggleSourceView`, `cmExtensions`, `commitCell`, `focusBlock`, and pointer-drag handling
- Add live debounced autosave inside `cmExtensions` via `CM.EditorView.updateListener.of(u => { if(u.docChanged) ... })`.
- Fix `commitCell("stay")` (`isInsert` conversion + `c.needsRender = true`).
- Guard `setEditMode(true)` and `toggleSourceView()` against concurrent `ensureCM()` loads and against `Ctrl+E` firing while `sourceView` is open.
- Remove `Shift-Mod-e` from `toggleSourceView()`'s CodeMirror keymap.
- Track `cellPointerDown` so dragging selection outside `.md-cell` never triggers `commitCell("blur")`.
- Check `!e.altKey` on `mod` shortcuts in `keydown`.

---

### Want me to also check `editing_plan.md` and `tools/test-ui.js`?
If you upload `editing_plan.md`, `tools/test-ui.js`, and `tools/page-harness.js`, I can make sure these fixes match every requirement in your plan and don't break any existing UI test assumptions (and we can also wire up a clean `CloseRequested` flush/prompt in `src/main.rs` if you want window close protection too).

besides what you mentioned i wonder if we can add support for Esc cleanly too.
idk if it should cancel the edit or keep but exit the cell's edit mode (or
global edit mode in ctrl shift e) or may be prompt user on first use of esc and
save preference just like we save other preferences reusing the pop up box that
my ui already handles eg saying how do you want esc to behave? the first time
its used in edit mode.
Reading `editing_plan.md` and `tools/test-ui.js` makes the whole picture click—especially two critical constraints:

1. **Why `Ctrl+Shift+E` exit slipped past your tests:** `tools/test-ui.js` only tests exiting `.srcview` with `Ctrl+Enter`, never `Ctrl+Shift+E`!
2. **Why we must NOT auto-save uncommitted keystrokes directly over the DB row:** `editing_plan.md` explicitly requires `closeTab` (and `Esc` if set to discard) to let the user **Discard** uncommitted text without persisting it (`test-ui.js` specifically asserts that Discard drops uncommitted text). So saving should stay tied to explicit commits (`Ctrl+Enter`, `Shift+Enter`, `Alt+Enter`, click-outside commit, `Ctrl+S`, `Ctrl+Shift+E` apply, and confirmed close)—and the reason saving/autosaving has been flaky is the **races and gaps in those commit/save paths**, not a lack of keystroke-level DB writes.

---

### Root causes & fixes for everything you're hitting (plus `Esc`)

#### 1. `Ctrl+Shift+E` / `Ctrl+E` unpredictable entry & exit (`frontend/index.html`)
* **Bug:** `toggleSourceView()` binds `Shift-Mod-e` in CodeMirror's `keymap`, **and** `document`'s global `keydown` handler also binds `Ctrl+Shift+E`. CodeMirror calls `preventDefault()`, not `stopPropagation()`, and removing `.srcview` from the DOM during bubbling does not stop the event from reaching `document`. When CM6 has focus, `Shift-Mod-e` closes `sourceView` (`sourceView = null`), and the *same* event bubbles to `document`, which immediately re-opens `sourceView`. When CM6 doesn't have focus, `document` closes it cleanly—hence the "intermittent" behavior.
* **Bug:** Both `setEditMode(true)` and `toggleSourceView()` are `async` (`ensureCM()`) with no in-flight guard—double-tapping while CM6 loads can stack two `.srcview` overlays or toggle `editMode` after switching tabs.
* **Bug:** `#editBtn` and `Ctrl+E` aren't blocked while `sourceView` is open. Pressing `Ctrl+E` inside `sourceView` toggles `editMode` underneath `.srcview`, and pressing it again hits `if(sourceView) closeSourceView(false)`—silently discarding your `sourceView` edits.
* **Bug:** `keydown` checks `mod` without `!e.altKey` (so `AltGr+E` fires `Ctrl+E`), `switchTab()` leaves `editMode` on when switching to an empty Home tab, `setMarkdown()`/`openSavedDocument()` don't clear `activeCell` before replacing DOM, and `focusBlock()` doesn't serialize rapid block-to-block clicks (or adjust index when the previous block split/deleted).

#### 2. Dragging text selection outside the edit box closes it (`frontend/index.html`)
* **Bug:** When `pointerdown` starts inside `.md-cell` and `pointerup` ends outside `.md-cell`, the browser dispatches `click` on their **nearest common ancestor** (`.markdown-body`, `.page`, or `document.body`). Because that ancestor is outside `.md-cell`, `target.closest(".md-cell")` is `null` and `target.closest(".md-block[data-blk]")` is `null`, so the `click` handler executes `commitCell("blur")`.
* **Fix:** Track `cellPointerDown` in a capture-phase `pointerdown` listener and ignore `e.isTrusted && cellPointerDown` in the `click` handler (leaving synthetic `click` events in `tools/test-ui.js` unaffected). Also ignore trusted non-collapsed drag selections on rendered blocks when `!activeCell` so copying text in `editMode` doesn't unintentionally open a cell.

#### 3. Saving & autosaving bugs (`frontend/index.html` & `src/main.rs`)
* **Bug:** `saveCurrent()` (`Ctrl+S`) completely ignores `sourceView`'s buffer and saves stale `t.md`.
* **Bug:** `saveCurrent()` inside `.md-cell` calls `commitCell("stay")` (which triggers `auto_save_document`) **and** immediately calls `save_document`—two racing IPC writes (`doc_id: null` race if unsaved). Worse, `commitCell("stay")` updates `c.orig = src` *without* re-rendering, so when you later close the cell, `src === c.orig` skips `renderTab()` and leaves stale HTML on screen; and on an `isInsert` cell (`Alt+Enter`), `commitCell("stay")` leaves `c.isInsert = true`, duplicating the paragraph on the next commit.
* **Bug:** `flushAutoSave()` is not serialized (concurrent calls can both send `doc_id: null` and fork duplicate rows) and calls `mdvAnnotationsRefresh(t.id)` unconditionally—racing `renderTab()`'s refresh and corrupting annotation offsets if `.md-cell` is open (because `ANN_SKIP` didn't exclude `.md-cell, .md-block-hidden`).
* **Bug:** Deleting all text in `sourceView` leaves `t.md === ""`, which breaks `!t.md` guards on `#editBtn`, `saveCurrent()`, and `mdviewAutoSaveDocument()`. Check `!t.rendered` instead.
* **Bug:** `WindowEvent::CloseRequested` in `src/main.rs` exits immediately without flushing pending autosaves or prompting if `activeCell`/`sourceView` is dirty.
* **Bug:** `save_prefs_json` in `src/main.rs` strips `annColors` (and would strip `escAction`) when rewriting `prefs.json`.

#### 4. Clean `Esc` support with first-use preference prompt
Reusing `#confirmSave` fits the app cleanly:
* **No uncommitted changes** inside `.md-cell` or `.srcview` (`src === orig` and not a non-empty insert cell): `Esc` exits the cell / `sourceView` immediately without prompting.
* **In `editMode` with no cell open** (and no `#annEditor`/`#toc` menu open): `Esc` exits `editMode` back to reading mode.
* **Uncommitted changes inside `.md-cell` or `.srcview`:**
  * If `escAction` pref is `"apply"` → commits and closes the cell / `sourceView`.
  * If `escAction` pref is `"discard"` → discards uncommitted changes in that cell / `sourceView` and closes it.
  * If `escAction == null` (first time) → opens the existing `.confirm` modal (`#confirmSave`) asking *"How should Esc behave?"* with **Cancel** (keep editing, don't save pref), **Discard changes** (saves `"discard"`), and **Keep & apply** (saves `"apply"`).

---

### Ready-to-apply changes

#### A. `frontend/index.html`

1. **Add `escAction` to prefs** (near `fontScale`, `readWidth`, `darkMode` and inside `savePrefs` / `applyPrefsObject`):
```js
let fontScale = 1.0, readWidth = 860, darkMode = null, escAction = null; // "apply" | "discard" | null
```
In `savePrefs()`:
```js
  const p = { theme: darkMode?"dark":"light", fontScale, readWidth, tocPos: toc.pos,
    escAction,
    annColors: { light: { ...annPalette.light }, dark: { ...annPalette.dark } } };
```
In `applyPrefsObject(p)`:
```js
  if(p.escAction==="apply"||p.escAction==="discard"){ escAction = p.escAction; touched = true; }
```

2. **Add `.md-cell, .md-block-hidden` to `ANN_SKIP`**:
```js
const ANN_SKIP = "svg, .mermaid, .katex-mathml, script, style, noscript, [aria-hidden='true'], #annPanel, #annEditor, .ann-note-marker, .md-cell, .md-block-hidden";
```

3. **Replace `saveCurrent()` and `mdviewAutoSaveDocument` / `flushAutoSave`**:
```js
async function saveCurrent(){
  const t = cur(); if(!t || !t.rendered) return;
  if(!useIpc()){ showErr(t, "Saving needs the mdview app."); return; }

  // Wait for any in-flight auto-save so t.savedId is settled before save_document.
  clearTimeout(autoSaveTimer);
  if(autoSavePending.size || autoSaveInFlight){
    if((activeCell && activeCell.tab === t) || (sourceView && sourceView.tab === t)){
      autoSavePending.delete(t);
    }
    if(autoSaveInFlight) await autoSaveInFlight;
  }

  if(sourceView && sourceView.tab === t){
    const src = sourceView.view.state.sliceDoc();
    if(src !== t.md){
      pushFullDocPatch(t, sourceView.orig, src);
      t.md = src; t.dirty = true; t.edited = true;
      sourceView.orig = src;
      sourceView.needsRender = true;
    }
  } else if(activeCell && activeCell.tab === t){
    await commitCell("stay", true);
  }

  try{
    const d = await dbCall("save_document", {
      doc_id: t.savedId, title: t.name, text: t.md,
      base: t.base||"", source_kind: t.sourceKind, source_ref: t.sourceRef
    });
    if(!d || typeof d !== "object" || d.id == null) throw new Error("bad response");
    const wasNew = t.savedId == null;
    t.savedId = d.id;
    if(d.title) t.name = d.title;
    if(wasNew && !activeCell && !sourceView) mdvAnnotationsRefresh(t.id);
    paintTabs();
    updateSaveState();
    updateWindowTitle();
    const b = $("#save");
    if(b){ b.classList.add("flash"); setTimeout(()=> b.classList.remove("flash"), 600); }
  }catch(e){
    showErr(t, "Could not save: " + (e.message||e));
  }
}
```
```js
const autoSavePending = new Map(); // tab -> { resolvers }
let autoSaveTimer = 0;
let autoSaveInFlight = null;

window.mdviewAutoSaveDocument = function(t, immediate){
  return new Promise(resolve=>{
    if(!useIpc() || !t || !t.rendered){ resolve(null); return; }
    let entry = autoSavePending.get(t);
    if(!entry){ entry = { resolvers: [] }; autoSavePending.set(t, entry); }
    entry.resolvers.push(resolve);
    if(immediate){ clearTimeout(autoSaveTimer); void flushAutoSave(); return; }
    clearTimeout(autoSaveTimer);
    autoSaveTimer = setTimeout(() => { void flushAutoSave(); }, 500);
  });
};

function flushAutoSave(){
  if(autoSaveInFlight) return autoSaveInFlight;
  autoSaveInFlight = (async ()=>{
    try{
      while(autoSavePending.size){
        const batch = Array.from(autoSavePending.entries());
        autoSavePending.clear();
        for(const [t, { resolvers }] of batch){
          try{
            const d = await dbCall("auto_save_document", {
              doc_id: t.savedId == null ? null : t.savedId,
              title: t.name, text: t.md, base: t.base||"",
              source_kind: t.sourceKind, source_ref: t.sourceRef
            });
            if(d && d.id != null){
              const wasNew = t.savedId == null;
              t.savedId = d.id;
              updateSaveState();
              if(wasNew && !activeCell && !sourceView && tabs.includes(t)) mdvAnnotationsRefresh(t.id);
            }
            for(const r of resolvers) r(d);
          }catch(e){
            showErr(t, "Could not auto-save the document: " + (e.message||e));
            for(const r of resolvers) r(null);
          }
        }
      }
    }finally{
      autoSaveInFlight = null;
    }
  })();
  return autoSaveInFlight;
}
```

4. **Update `switchTab`, `closeTab`, `setMarkdown`, `openSavedDocument`**:
- In `switchTab(id)`:
  ```js
  if(sourceView && sourceView.tab.id !== id) closeSourceView(true);
  if(activeCell) void commitCell("blur");
  activeId = id;
  ...
  const t = tabs.find(x=>x.id===id);
  if(editMode && (!t || !t.rendered)) setEditMode(false);
  ```
- In `closeTab(id)`: await `mdviewAutoSaveDocument(t, true)` before `actuallyCloseTab(id)` on `"apply"` so `t.savedId` updates cleanly before the tab is removed:
  ```js
  void askConfirm().then(async choice => {
    if(choice === "cancel") return;
    if(choice === "apply"){
      if(cellDirty) await commitCell("blur");
      if(srcDirty) closeSourceView(true);
      if(autoSaveInFlight) await autoSaveInFlight;
    } else {
      if(cellDirty) await discardActiveCell();
      if(srcDirty) closeSourceView(false);
    }
    actuallyCloseTab(id);
  });
  ```
- In `setMarkdown()` and `openSavedDocument(..., replaceTab)`: before overwriting `t.md`, clear any open editor on that tab (`if(activeCell && activeCell.tab === t) await discardActiveCell()` / sync destroy, and if `sourceView && sourceView.tab === t` close it).

5. **Replace the `/* ---------- editing ---------- */` controller & `keydown` shortcut block**:
```js
let editMode = false;
let activeCell = null;   // { tab, index, blkEl, cell, view, start, end, orig, isInsert, needsRender }
let sourceView = null;   // { tab, overlay, view, orig, needsRender }
let cmLoadPromise = null;
let editModeSeq = 0;
let sourceViewOpening = false;
let focusSeq = 0;
let cellPointerDown = false;
const DOC_UNDO_MAX = 200;

document.addEventListener("pointerdown", e => {
  cellPointerDown = !!(e.target instanceof Element && e.target.closest(".md-cell"));
}, true);
document.addEventListener("pointerup", () => {
  setTimeout(() => { cellPointerDown = false; }, 0);
}, true);
document.addEventListener("pointercancel", () => { cellPointerDown = false; }, true);
window.addEventListener("blur", () => { cellPointerDown = false; });

function updateEditButton(){
  const b = $("#editBtn"); if(!b) return;
  const t = cur();
  const ok = !!(t && t.rendered && !sourceView);
  b.disabled = !ok;
  b.setAttribute("aria-pressed", editMode ? "true" : "false");
  b.title = editMode ? "Exit edit mode (Ctrl+E)" : "Edit document (Ctrl+E)";
}

function setEditMode(on){
  const t = cur();
  const seq = ++editModeSeq;
  if(on){
    if(sourceView) return; // source view owns the screen; never toggle editMode underneath it
    if(!useIpc()){ showErr(t || { id: 0 }, "Editing needs the mdview app itself (external renderer unavailable)."); return; }
    if(!t || !t.rendered){ showErr(t || { id: 0 }, "Nothing to edit yet — open or paste a document first."); return; }
    if(editMode) return;
    void ensureCM().then(ok => {
      if(seq !== editModeSeq || sourceView) return;
      const t2 = cur();
      if(!t2 || !t2.rendered || t2 !== t) return;
      if(!ok){ showErr(t2, "The editing component could not be loaded — edit mode stayed off."); return; }
      editMode = true;
      document.body.classList.add("editing");
      annCloseEditor();
      hideAnnPropose();
      updateEditButton();
    });
    return;
  }
  editMode = false;
  document.body.classList.remove("editing");
  updateEditButton();
  if(activeCell) void commitCell("blur");
  maybeReleaseAssets();
  if(useIpc()) rust("release_asset").catch(() => {});
}

async function focusBlock(index){
  const seq = ++focusSeq;
  const t = cur(); if(!t || !editMode || sourceView) return;
  if(activeCell){
    const prevIdx = activeCell.index;
    const prevCount = t.blocks ? t.blocks.length : 0;
    await commitCell("blur");
    if(seq !== focusSeq || !editMode || sourceView || cur() !== t) return;
    const newCount = t.blocks ? t.blocks.length : prevCount;
    if(index > prevIdx) index = Math.max(0, index + (newCount - prevCount));
  }
  openBlockByIndex(t, index);
}

document.addEventListener("click", e => {
  if(!editMode || sourceView) return;
  if(e.isTrusted && cellPointerDown){ cellPointerDown = false; return; }
  const t = cur(); if(!t || !t.rendered) return;
  let target = e.target;
  if(!(target instanceof Element)) target = document.elementFromPoint(e.clientX, e.clientY);
  if(!target){ if(activeCell) void commitCell("blur"); return; }
  if(target.closest("#annPanel, #annEditor, #annPropose, #bar, .confirm, #toc, #newtab")) return;
  if(target.closest(".md-cell")) return;
  if(e.isTrusted && !activeCell){
    const sel = window.getSelection();
    if(sel && !sel.isCollapsed) return; // let users drag-select rendered text to copy
  }
  const blk = target.closest(".md-block[data-blk]");
  if(!blk){ if(activeCell) void commitCell("blur"); return; }
  e.preventDefault(); e.stopPropagation();
  void focusBlock(+blk.getAttribute("data-blk"));
}, false);
```
And in `openBlockByIndex` / `openInsertCell` / `discardActiveCell` / `commitCell`:
```js
  activeCell = { tab: t, index, blkEl, cell, view, start, end, orig: src, isInsert: false, needsRender: false };
```
```js
  activeCell = { tab: t, index: afterIndex + 1, blkEl: null, cell, view, start: insertAt, end: insertAt, orig: "", isInsert: true, needsRender: false };
```
```js
async function discardActiveCell(){
  const c = activeCell; if(!c) return;
  const t = c.tab;
  const blkEl = c.blkEl;
  const needsRender = !!c.needsRender;
  c.view.destroy(); c.cell.remove(); activeCell = null;
  if(blkEl) blkEl.classList.remove("md-block-hidden");
  if(needsRender && tabs.includes(t)) await renderTab(t, true);
}

async function commitCell(reason, skipAutoSave){
  const c = activeCell; if(!c) return null;
  const t = c.tab;
  const src = c.view.state.sliceDoc();
  if(c.isInsert && (reason === "next" || reason === "insert")) reason = "blur";
  if(sourceView) return null;
  const changed = c.isInsert ? src.trim().length > 0 : src !== c.orig;
  if(changed){
    const u = tabUndo(t);
    if(c.isInsert){
      const sep = lineSepOf(t.md);
      const body = src.replace(/^[\r\n]+|[\r\n]+$/g, "");
      const before = t.md.slice(0, c.start);
      const lead = !before.length ? "" : (before.endsWith(sep + sep) ? "" : before.endsWith(sep) ? sep : sep + sep);
      const chunk = lead + body + sep;
      u.undoStack.push({ offset: c.start, removed: "", inserted: chunk });
      if(u.undoStack.length > DOC_UNDO_MAX) u.undoStack.shift();
      u.redoStack.length = 0;
      spliceDoc(t, c.start, 0, chunk);
      if(reason === "stay"){
        c.isInsert = false;
        c.start = c.start + lead.length;
        c.end = c.start + body.length;
        c.orig = src;
      }
    } else {
      const removed = t.md.slice(c.start, c.end);
      u.undoStack.push({ offset: c.start, removed, inserted: src });
      if(u.undoStack.length > DOC_UNDO_MAX) u.undoStack.shift();
      u.redoStack.length = 0;
      spliceDoc(t, c.start, c.end - c.start, src);
      if(reason === "stay"){
        c.orig = src;
        c.end = c.start + src.length;
      }
    }
    t.dirty = true;
    t.edited = true;
    if(reason === "stay") c.needsRender = true;
    if(!skipAutoSave) void mdviewAutoSaveDocument(t, true);
  }
  if(reason === "stay") return t;
  const keepIndex = c.index;
  const blkEl = c.blkEl;
  const needsRender = changed || !!c.needsRender;
  c.view.destroy(); c.cell.remove(); activeCell = null;
  if(blkEl) blkEl.classList.remove("md-block-hidden");
  if(needsRender) await renderTab(t, true);
  if(reason === "next") openBlockByIndex(t, keepIndex + 1);
  else if(reason === "insert") openInsertCell(t, keepIndex);
  return t;
}
```
And in `toggleSourceView` & `closeSourceView` (notice `Shift-Mod-e` is removed from `keys`, and `sourceViewOpening` prevents duplicate overlays):
```js
async function toggleSourceView(){
  if(sourceView){ closeSourceView(true); return; }
  if(sourceViewOpening) return;
  const t = cur();
  if(!t || !t.rendered){ showErr(t || { id: 0 }, "Nothing to edit yet."); return; }
  sourceViewOpening = true;
  let ok = false;
  try{
    ok = await ensureCM();
  }finally{
    sourceViewOpening = false;
  }
  if(!ok){ showErr(t, "The editing component could not be loaded — source view unavailable."); return; }
  if(cur() !== t || !t.rendered || sourceView) return;
  if(activeCell) await commitCell("blur");
  if(editMode) setEditMode(false);
  if(cur() !== t || sourceView) return;

  const overlay = document.createElement("div");
  overlay.className = "srcview";
  overlay.setAttribute("role", "dialog");
  overlay.setAttribute("aria-label", "Source editor for " + t.name);
  overlay.innerHTML = '<div class="srcview-bar"><span>Editing <b>' + esc(t.name) + '</b> as raw markdown</span>'
    + '<span style="margin-left:auto"><kbd>Ctrl</kbd>+<kbd>Enter</kbd> or <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>E</kbd> to apply</span></div>';
  const body = document.createElement("div");
  body.className = "srcview-body";
  overlay.appendChild(body);
  document.body.appendChild(overlay);
  const CM = window.MDViewCM;
  const orig = t.md;
  const keys = [
    { key: "Mod-Enter", run: () => { closeSourceView(true); return true; } },
  ];
  const state = CM.EditorState.create({ doc: t.md, extensions: cmExtensions(CM, keys, lineSepOf(t.md)) });
  const view = new CM.EditorView({ state, parent: body });
  sourceView = { tab: t, overlay, view, orig, needsRender: false };
  updateEditButton();
  view.focus();
}

function closeSourceView(apply){
  const sv = sourceView; if(!sv) return;
  const t = sv.tab;
  const src = sv.view.state.sliceDoc();
  const needsRender = !!sv.needsRender;
  sourceView = null;
  sv.view.destroy(); sv.overlay.remove();
  updateEditButton();
  const changed = src !== sv.orig;
  if(apply && changed && tabs.includes(t)){
    pushFullDocPatch(t, sv.orig, src);
    t.md = src; t.dirty = true; t.edited = true;
    void mdviewAutoSaveDocument(t, true);
    void renderTab(t, true);
  } else if(needsRender && tabs.includes(t)){
    void renderTab(t, true);
  }
}
```
And parameterize `askConfirm(opts)` + handle `Esc` cleanly:
```js
function askConfirm(opts){
  const o = opts || {};
  return new Promise(resolve => {
    const modal = $("#confirmSave");
    if(!modal){ resolve("cancel"); return; }
    const titleEl = $("#confirmSaveTitle"), descEl = $("#confirmSaveDesc");
    const cancelBtn = $("#confirmCancel"), discardBtn = $("#confirmDiscard"), applyBtn = $("#confirmApply");
    titleEl.textContent = o.title || "Unsaved editing?";
    descEl.textContent = o.desc || "You left text mid-edit. It isn’t in the document yet — save it, or discard it and close.";
    cancelBtn.textContent = o.cancelText || "Cancel";
    discardBtn.textContent = o.discardText || "Discard";
    applyBtn.textContent = o.applyText || "Save & close";
    const done = choice => {
      modal.hidden = true;
      document.removeEventListener("keydown", onKey, true);
      modal.removeEventListener("pointerdown", onBackdrop, true);
      cancelBtn.onclick = null; discardBtn.onclick = null; applyBtn.onclick = null;
      resolve(choice);
    };
    const onKey = e => { if(e.key === "Escape"){ e.stopPropagation(); e.preventDefault(); done("cancel"); } };
    const onBackdrop = e => { if(e.target === modal) done("cancel"); };
    cancelBtn.onclick = () => done("cancel");
    discardBtn.onclick = () => done("discard");
    applyBtn.onclick = () => done("apply");
    document.addEventListener("keydown", onKey, true);
    modal.addEventListener("pointerdown", onBackdrop, true);
    modal.hidden = false;
    applyBtn.focus();
  });
}

async function resolveEscBehavior(){
  if(escAction === "apply" || escAction === "discard") return escAction;
  const choice = await askConfirm({
    title: "How should Esc behave?",
    desc: "You have unsaved edits. Choose whether pressing Esc keeps and applies them or discards them (saved to your preferences).",
    cancelText: "Cancel",
    discardText: "Discard changes",
    applyText: "Keep & apply",
  });
  if(choice === "apply" || choice === "discard"){
    escAction = choice;
    savePrefs();
  }
  return choice;
}

async function handleEditEscape(){
  if(sourceView){
    const sv = sourceView;
    const dirty = sv.view.state.sliceDoc() !== sv.orig;
    if(!dirty){ closeSourceView(false); return; }
    const act = await resolveEscBehavior();
    if(act === "apply") closeSourceView(true);
    else if(act === "discard") closeSourceView(false);
    else if(sourceView === sv) sv.view.focus();
    return;
  }
  if(activeCell){
    const c = activeCell;
    const src = c.view.state.sliceDoc();
    const dirty = c.isInsert ? src.trim().length > 0 : src !== c.orig;
    if(!dirty){ await commitCell("blur"); return; }
    const act = await resolveEscBehavior();
    if(act === "apply") await commitCell("blur");
    else if(act === "discard") await discardActiveCell();
    else if(activeCell === c) c.view.focus();
    return;
  }
  if(editMode) setEditMode(false);
}
```
And in the global `document.addEventListener("keydown", ...)`:
```js
document.addEventListener("keydown", e=>{
  if(e.isComposing) return;
  const mod = (e.ctrlKey||e.metaKey) && !e.altKey;
  const textField = isTextTarget(e);
  if(e.key === "Escape" && (sourceView || activeCell || editMode)){
    const annEd = $("#annEditor"), tocBox = $("#tocBox");
    if((annEd && !annEd.hidden) || (tocBox && tocBox.classList.contains("open"))) return;
    e.preventDefault();
    void handleEditEscape();
    return;
  }
  if(mod && e.shiftKey && (e.key==="e"||e.key==="E")){ e.preventDefault(); void toggleSourceView(); return; }
  else if(mod && (e.key==="e"||e.key==="E")){ e.preventDefault(); if(!sourceView) setEditMode(!editMode); return; }
  ...
```
*(Also in `window.__mdview_before_close` for `CloseRequested`:)*
```js
let closingPromptOpen = false;
window.__mdview_before_close = async function(){
  if(closingPromptOpen) return;
  const t = cur();
  const cellDirty = !!(activeCell && activeCell.view.state.sliceDoc() !== activeCell.orig);
  const srcDirty = !!(sourceView && sourceView.view.state.sliceDoc() !== sourceView.orig);
  if(cellDirty || srcDirty){
    closingPromptOpen = true;
    const choice = await askConfirm();
    closingPromptOpen = false;
    if(choice === "cancel") return;
    if(choice === "apply"){
      if(cellDirty) await commitCell("blur");
      if(srcDirty) closeSourceView(true);
    }
  } else {
    if(activeCell) await commitCell("blur");
    if(sourceView) closeSourceView(false);
  }
  clearTimeout(autoSaveTimer);
  if(autoSavePending.size) await flushAutoSave();
  else if(autoSaveInFlight) await autoSaveInFlight;
  if(useIpc()) rust("confirm_close", {}).catch(()=>{});
};
```

---

#### B. `src/main.rs`

1. **Preserve `escAction` and `annColors` in `save_prefs_json()`**:
```rust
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
```

2. **Flush / confirm on `WindowEvent::CloseRequested`**:
Add `ConfirmClose` to `enum UserEvent`, handle `"confirm_close"` in `handle_ipc` (sending `UserEvent::ConfirmClose`), and in the event loop:
```rust
WindowEvent::CloseRequested => {
    let _ = webview.evaluate_script(
        "if(window.__mdview_before_close){window.__mdview_before_close();}else if(window.ipc){window.ipc.postMessage(JSON.stringify({cmd:'confirm_close',id:'close'}));}",
    );
}
```
And on `UserEvent::ConfirmClose => *control_flow = ControlFlow::Exit`.

---

### Recommended tests to add to `tools/test-ui.js`
To lock these fixes in permanently, add behavioral checks in `tools/test-ui.js` for:
1. Pressing `Ctrl+Shift+E` inside `.srcview .cm-content` exits `.srcview` cleanly on the first press (and applies edits).
2. `pointerdown` inside `.md-cell` + `pointerup`/`click` outside `.md-cell` keeps `.md-cell` open.
3. `Ctrl+S` inside `.srcview` and inside `.md-cell` (including an `Alt+Enter` insert cell) sends a single `save_document` with the latest text and re-renders cleanly on later close.
4. `Esc` with dirty `.md-cell` prompts `#confirmSave` (`"How should Esc behave?"`) on first use, saves `escAction`, and applies that preference automatically on the next dirty `Esc`.