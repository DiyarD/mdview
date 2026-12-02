// Behavioral test of the real mdview page: the same browser-runnable assembly
// the README screenshots use (page-harness.js), with the IPC boundary shimmed
// stateful — a fake "Rust side" document store — so the genuine
// boot -> paste -> render -> save -> rename -> search -> open pipeline runs end
// to end. No reimplemented logic: assertions are made against the DOM and the
// IPC messages the page actually sends.
//
//   node tools/test-ui.js
//
// Exits non-zero if any behavior the user depends on is broken.

const fs = require("fs");
const path = require("path");
const {
  ROOT, hljsBundle, buildPage, startServer, waitFor, sleep, spawnChrome, newPage,
} = require("./page-harness");

const CDP_PORT = 9334;
// Fixture renderer: a deliberately small stand-in for the Rust side, good for
// the simple documents this suite pastes (headings, paragraphs, lists, code
// fences and quotes are all it distinguishes). It emits wrapped blocks that
// match the "blocks" command it also answers, so the app's edit flow runs
// end-to-end. Rust has its own thorough span tests for real markdown.
const shimBlocks =
  "function __mdBlocks(text) {\n" +
  "  var lines = text.split('\\n');\n" +
  "  var blocks = [], cur = null, i;\n" +
  "  var inFence = false;\n" +
  "  for (i = 0; i < lines.length; i++) {\n" +
  "    var ln = lines[i];\n" +
  "    var fence = /^```/.test(ln);\n" +
  "    if (!ln.trim() && !inFence) { if (cur) { blocks.push(cur); cur = null; } continue; }\n" +
  "    var kind = 'paragraph';\n" +
  "    if (inFence) kind = 'code';\n" +
  "    else if (/^#{1,6}\\s/.test(ln)) kind = 'heading';\n" +
  "    else if (/^(-|\\*|\\d+\\.)\\s/.test(ln)) kind = 'list';\n" +
  "    else if (/^>/.test(ln)) kind = 'quote';\n" +
  "    else if (/^```/.test(ln)) kind = 'code';\n" +
  "    if (!cur) cur = { index: blocks.length, kind: kind, start_line: i, end_line: i + 1 };\n" +
  "    else cur.end_line = i + 1;\n" +
  "    if (fence) inFence = !inFence;\n" +
  "  }\n" +
  "  if (cur) blocks.push(cur);\n" +
  "  return blocks;\n" +
  "}\n" +
  "function __mdRender(text) {\n" +
  "  var escH = function (s) { return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;'); };\n" +
  "  var lines = text.split('\\n');\n" +
  "  var bl = __mdBlocks(text);\n" +
  "  return bl.map(function (b) {\n" +
  "    var src = lines.slice(b.start_line, b.end_line).join('\\n');\n" +
  "    var inner;\n" +
  "    var h = src.match(/^#{1,6}\\s+(.+)/);\n" +
  "    if (h) inner = '<h1>' + escH(h[1]) + '</h1>';\n" +
  "    else if (b.kind === 'code') inner = '<pre><code>' + escH(src) + '</code></pre>';\n" +
  "    else if (b.kind === 'list') inner = '<ul><li>' + escH(src.replace(/^(-|\\*|\\d+\\.)\\s+/, '')) + '</li></ul>';\n" +
  "    else if (b.kind === 'quote') inner = '<blockquote><p>' + escH(src.replace(/^>\\s?/, '')) + '</p></blockquote>';\n" +
  "    else inner = '<p>' + escH(src) + '</p>';\n" +
  "    return '<div class=\"md-block\" data-blk=\"' + b.index + '\">' + inner + '</div>';\n" +
  "  }).join('\\n');\n" +
  "}\n";

// A faithful stand-in for the Rust document store: in-memory, byte-exact
// round-trip, same commands and payloads the real IPC layer answers.
const shim =
  "var __store = [];\n" +
  "var __nextId = 1;\n" +
  "var __annotations = [];\n" +
  "var __annNextId = 1;\n" +
  "function __now() { return Math.floor(Date.now() / 1000); }\n" +
  shimBlocks +
  "window.__UI_TEST_SENT__ = [];\n" +
  "window.ipc = { postMessage: function (raw) {\n" +
  "  var m = JSON.parse(raw);\n" +
  "  window.__UI_TEST_SENT__.push(m);\n" +
  "  var reply = function (ok, data) {\n" +
  "    if (typeof window.__UI_TEST_SLOW_ADD__ !== 'boolean') window.__UI_TEST_SLOW_ADD__ = false;\n" +
  "    setTimeout(function () { window.__mdview_ipc_result(m.id, ok, data); }, window.__UI_TEST_SLOW_ADD__ ? 350 : 0);\n" +
  "  };\n" +
  "  if (m.cmd === 'render') reply(true, __mdRender(String(m.text || '')));\n" +
  "  else if (m.cmd === 'blocks') reply(true, JSON.stringify(__mdBlocks(String(m.text || ''))));\n" +
  "  else if (m.cmd === 'save_prefs') reply(true, true);\n" +
  "  else if (m.cmd === 'set_title') reply(true, 'true');\n" +
  "  else if (m.cmd === 'clipboard_files') reply(true, '[]');\n" +
  "  else if (m.cmd === 'clipboard_text') reply(true, '# Button paste doc\\n\\nbutton paste body');\n" +
  "  else if (m.cmd === 'read_file') reply(true, '# Path doc\\n\\nfrom disk\\n');\n" +
  "  else if (m.cmd === 'release_asset') reply(true, true);\n" +
  "  else if (m.cmd === 'recent_documents') {\n" +
  "    reply(true, JSON.stringify(__store.slice().sort(function (a, b) { return b.updated_at - a.updated_at; }).map(function (d) {\n" +
  "      return { id: d.id, title: d.title, preview: d.preview, updated_at: d.updated_at };\n" +
  "    })));\n" +
  "  }\n" +
  "  else if (m.cmd === 'search_documents') {\n" +
  "    var q = String(m.query || '').toLowerCase();\n" +
  "    reply(true, JSON.stringify(__store.filter(function (d) {\n" +
  "      return d.title.toLowerCase().indexOf(q) >= 0 || d.text.toLowerCase().indexOf(q) >= 0;\n" +
  "    }).map(function (d) { return { id: d.id, title: d.title, snippet: d.text.slice(0, 120), updated_at: d.updated_at, score: 0 }; })));\n" +
  "  }\n" +
  "  else if (m.cmd === 'save_document' || m.cmd === 'auto_save_document') {\n" +
  "    var existing = null;\n" +
  "    if (m.doc_id != null) existing = __store.find(function (d) { return d.id === m.doc_id; }) || null;\n" +
  "    else if (m.source_ref) existing = __store.find(function (d) { return d.source_ref === m.source_ref && d.source_kind === m.source_kind; }) || null;\n" +
  "    if (existing) {\n" +
  "      existing.title = m.title; existing.text = m.text; existing.updated_at = __now();\n" +
  "      reply(true, JSON.stringify({ id: existing.id, title: existing.title, updated_at: existing.updated_at }));\n" +
  "    } else {\n" +
  "      var d = { id: __nextId++, title: m.title, text: m.text, base: m.base || '', source_kind: m.source_kind || 'paste',\n" +
  "                 source_ref: m.source_ref || '', preview: m.text.slice(0, 200), updated_at: __now() };\n" +
  "      __store.push(d);\n" +
  "      reply(true, JSON.stringify({ id: d.id, title: d.title, updated_at: d.updated_at }));\n" +
  "    }\n" +
  "  }\n" +
  "  else if (m.cmd === 'open_document') {\n" +
  "    var d = __store.find(function (x) { return x.id === m.doc_id; });\n" +
  "    if (!d) { reply(false, 'no such document'); return; }\n" +
  "    reply(true, JSON.stringify({ id: d.id, title: d.title, text: d.text, base: d.base,\n" +
  "      source_kind: d.source_kind, source_ref: d.source_ref, created_at: 0, updated_at: d.updated_at, open_count: 1 }));\n" +
  "  }\n" +
  "  else if (m.cmd === 'rename_document') {\n" +
  "    var d = __store.find(function (x) { return x.id === m.doc_id; });\n" +
  "    if (d) d.title = m.title;\n" +
  "    reply(true, 'true');\n" +
  "  }\n" +
  "  else if (m.cmd === 'delete_document') {\n" +
  "    var i = __store.findIndex(function (x) { return x.id === m.doc_id; });\n" +
  "    if (i >= 0) {\n" +
  "      __store.splice(i, 1);\n" +
  "      for (var j = __annotations.length - 1; j >= 0; j--) { if (__annotations[j].document_id === m.doc_id) __annotations.splice(j, 1); }\n" +
  "      reply(true, 'true');\n" +
  "    } else reply(true, 'false');\n" +
  "  }\n" +
  "  else if (m.cmd === 'annotation_add') {\n" +
  "    var doc = __store.find(function (d) { return d.id === m.doc_id; });\n" +
  "    if (!doc) { reply(false, 'document not found'); return; }\n" +
  "    if (!String(m.exact || '').trim()) { reply(false, 'annotation has no selected text'); return; }\n" +
  "    if (!(m.start >= 0) || !(m.end > m.start)) { reply(false, 'annotation offsets are out of range'); return; }\n" +
  "    if (['yellow', 'green', 'blue', 'pink', 'purple'].indexOf(String(m.color || '')) < 0) { reply(false, 'unsupported annotation color'); return; }\n" +
  "    var a = { id: __annNextId++, document_id: m.doc_id, exact: m.exact, prefix: m.prefix || '', suffix: m.suffix || '',\n" +
  "              start: m.start, end: m.end, color: m.color, note: m.note || '', state: 'active', created_at: __now(), updated_at: __now() };\n" +
  "    __annotations.push(a);\n" +
  "    reply(true, JSON.stringify(a));\n" +
  "  }\n" +
  "  else if (m.cmd === 'annotation_list') {\n" +
  "    reply(true, JSON.stringify(__annotations.filter(function (a) { return a.document_id === m.doc_id; })\n" +
  "      .sort(function (a, b) { return a.start - b.start || a.id - b.id; })));\n" +
  "  }\n" +
  "  else if (m.cmd === 'annotation_update') {\n" +
  "    var u1 = __annotations.find(function (a) { return a.id === m.annotation_id; });\n" +
  "    if (!u1) { reply(true, 'false'); return; }\n" +
  "    u1.color = m.color; u1.note = m.note || ''; u1.updated_at = __now();\n" +
  "    reply(true, 'true');\n" +
  "  }\n" +
  "  else if (m.cmd === 'annotation_refresh_anchor') {\n" +
  "    var u2 = __annotations.find(function (a) { return a.id === m.annotation_id; });\n" +
  "    if (!u2) { reply(true, 'false'); return; }\n" +
  "    var changed = u2.prefix !== m.prefix || u2.suffix !== m.suffix || u2.start !== m.start || u2.end !== m.end || u2.state !== m.state;\n" +
  "    if (changed) { u2.prefix = m.prefix; u2.suffix = m.suffix; u2.start = m.start; u2.end = m.end; u2.state = m.state; u2.updated_at = __now(); }\n" +
  "    reply(true, changed ? 'true' : 'false');\n" +
  "  }\n" +
  "  else if (m.cmd === 'annotation_delete') {\n" +
  "    var k = __annotations.findIndex(function (a) { return a.id === m.annotation_id; });\n" +
  "    if (k >= 0) { __annotations.splice(k, 1); reply(true, 'true'); } else reply(true, 'false');\n" +
  "  }\n" +
  "  else if (m.cmd === 'find_similar') {\n" +
  "    if (String(m.text || '').indexOf('sim-target-marker') >= 0 && __store.length) {\n" +
  "      var t = __store[__store.length - 1];\n" +
  "      reply(true, JSON.stringify({ id: t.id, title: t.title, updated_at: t.updated_at, source_kind: t.source_kind,\n" +
  "        source_ref: t.source_ref, score: 0.9, exact: false }));\n" +
  "    } else reply(true, 'null');\n" +
  "  }\n" +
  "  else reply(true, true);\n" +
  "} };\n";

const work = path.join(ROOT, "target", "ui-test");
const userDir = path.join(ROOT, "target", "chrome-ui-test-profile");
const results = [];
function report(name, ok, detail) {
  results.push({ name, ok, detail });
  console.log((ok ? "  PASS" : "  FAIL") + "  " + name + (ok || !detail ? "" : " — " + detail));
}

async function evalValue(send, expression) {
  const { result } = await send("Runtime.evaluate", {
    expression: `(() => { try { return (${expression}); } catch (e) { return { __error: String(e && e.message || e) }; } })()`,
    returnByValue: true,
  });
  // A page-side exception must fail the run, never read as a truthy value:
  // otherwise a check on a missing element passes by throwing.
  if (result.value && typeof result.value === "object" && "__error" in result.value) {
    throw new Error("page expression threw: " + result.value.__error + "  <-  " + expression);
  }
  return result.value;
}

async function main() {
  fs.rmSync(work, { recursive: true, force: true });
  fs.mkdirSync(work, { recursive: true });
  const html = fs.readFileSync(path.join(ROOT, "frontend", "index.html"), "utf8");
  const hljsJs = hljsBundle();
  fs.writeFileSync(path.join(work, "index.html"), buildPage(html, {
    initial: { name: "", text: "", base: "", source: "" },
    prefs: { theme: "light", fontScale: 1.0, readWidth: 860, tocPos: "center" },
    hljsJs: shim + "\n" + hljsJs,
  }));

  const server = startServer({ work, rootForLocal: work });
  // The app loads the editor bundle over the same loopback HTTP surface the
  // binary uses for /asset/ (buildPage re-points the prefixes at this server).
  fs.mkdirSync(path.join(work, "codemirror"), { recursive: true });
  fs.copyFileSync(path.join(ROOT, "frontend", "vendor", "codemirror.min.js"), path.join(work, "codemirror", "codemirror.min.js"));
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const port = server.address().port;

  const { chrome, wsUrl } = await spawnChrome({ userDir, cdpPort: CDP_PORT });
  if (!wsUrl) { console.error("could not reach Chrome DevTools"); chrome.kill(); server.close(); process.exit(1); }
  const ws = new WebSocket(wsUrl);
  await new Promise((r, j) => { ws.addEventListener("open", r); ws.addEventListener("error", j); });

  const page = await newPage(ws, "http://127.0.0.1:" + port + "/index.html");
  const { send } = page;

  try {
    // 1. Boot: one empty tab, saved-documents section shows the empty state.
    report("boot creates a tab", await waitFor(send, "document.querySelectorAll('.tab').length === 1", 10000));
    report("welcome shows empty saved state", await waitFor(send,
      "!!document.querySelector('.view.active .saved-empty') && document.querySelector('.view.active .saved-empty').textContent.indexOf('No saved documents') >= 0", 5000));

    // 1b. Paste now reads the clipboard natively (Win32 via Rust), not the
    //     permission-blocked browser API.
    report("Paste now renders the clipboard document", await (async () => {
      await evalValue(send, "document.querySelector('[data-act=\"paste\"]').click()");
      return waitFor(send, "!!document.querySelector('.markdown-body')", 10000);
    })());
    const buttonPasteTitle = await evalValue(send, "(document.querySelector('.tab.active .t') || {}).textContent || ''");
    report("Paste now titles the tab from the document", buttonPasteTitle === "Button paste doc", "got: " + buttonPasteTitle);

    // 1c. Paste-replace on an already-rendered tab is inert — it is now a
    //     Home-page-only flow (paste never hijacks regular tabs).
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "# UI test doc\\n\\nalpha bravo charlie"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    report("paste on a rendered tab does not replace its document",
      await evalValue(send, "(cur()||{}).md === '# Button paste doc\\n\\nbutton paste body' && document.querySelectorAll('.tab').length === 1"));

    // 2. Paste a document — the Home-page path (fresh empty tab).
    await evalValue(send, "document.querySelector('#newtab').click()");
    report("paste renders a tab on Home", await (async () => {
      await evalValue(send, `(() => {
        const dt = new DataTransfer();
        dt.setData("text/plain", "# UI test doc\\n\\nalpha bravo charlie");
        document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
        return true;
      })()`);
      return waitFor(send, "!!document.querySelector('.markdown-body')", 10000);
    })());
    const tabTitle = await evalValue(send, "(document.querySelector('.tab.active .t') || {}).textContent || ''");
    report("tab is titled from the markdown heading", tabTitle === "UI test doc", "got: " + tabTitle);

    // 3. Save (Ctrl+S button). The exact regression that made this dead: the
    //    document id must not clobber the bridge's request id. The saved class
    //    must not resize/shift the button (class-collision regression).
    const size0 = await evalValue(send, "(() => { const r = document.querySelector('#save').getBoundingClientRect(); return [Math.round(r.height), Math.round(r.top)]; })()");
    await evalValue(send, "document.querySelector('#save').click()");
    report("save marks the button saved", await waitFor(send, "document.querySelector('#save').classList.contains('saved')", 5000));
    const size1 = await evalValue(send, "(() => { const r = document.querySelector('#save').getBoundingClientRect(); return [Math.round(r.height), Math.round(r.top)]; })()");
    report("saved state keeps the button size and position",
      Array.isArray(size0) && Array.isArray(size1) && size0[0] === size1[0] && size0[1] === size1[1],
      "before: " + JSON.stringify(size0) + " after: " + JSON.stringify(size1));
    const sentSave = await evalValue(send, "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'save_document'; })");
    report("save_document carries doc_id (never the bridge id)",
      Array.isArray(sentSave) && sentSave.length === 1 && sentSave[0].doc_id === null,
      JSON.stringify(sentSave));

    // 4. Double-click the tab to rename → Enter commits.
    await evalValue(send, "(() => { const t = document.querySelector('.tab.active'); t.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return true; })()");
    report("dblclick opens the inline rename input", await waitFor(send, "!!document.querySelector('input.tab-input')", 5000));
    await evalValue(send, "(() => { const i = document.querySelector('input.tab-input'); i.value = 'Renamed doc'; i.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); return true; })()");
    report("Enter commits the rename", await waitFor(send, "document.querySelector('.tab.active .t') && document.querySelector('.tab.active .t').textContent === 'Renamed doc'", 5000));
    const sentRename = await evalValue(send, "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'rename_document'; })");
    report("rename_document goes to the saved document",
      Array.isArray(sentRename) && sentRename.length === 1 && sentRename[0].doc_id === 1 && sentRename[0].title === "Renamed doc",
      JSON.stringify(sentRename));
    const sentTitle = await evalValue(send, "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'set_title'; })");
    report("window title follows the rename", Array.isArray(sentTitle) && sentTitle.some((m) => m.title === "Renamed doc"));

    // 5. New tab: the welcome screen shows the saved document.
    await evalValue(send, "document.querySelector('#newtab').click()");
    report("welcome lists the saved document", await waitFor(send,
      "document.querySelector('.view.active .saved-item .saved-title') && document.querySelector('.view.active .saved-item .saved-title').textContent === 'Renamed doc'", 5000));

    // 6. Search it — one query box for title and content, with debounce.
    await evalValue(send, "(() => { const s = document.querySelector('.saved-search'); s.value = 'renamed'; s.dispatchEvent(new Event('input', { bubbles: true })); return true; })()");
    report("search fires after the debounce", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'search_documents' && m.query === 'renamed'; })", 5000));
    const itemAfterSearch = await evalValue(send, "!!document.querySelector('.view.active .saved-item')");
    report("matching result stays visible", itemAfterSearch);

    // 7. Click it — it must open.
    const beforeTabs = await evalValue(send, "document.querySelectorAll('.tab').length");
    await evalValue(send, "document.querySelector('.view.active .saved-item .saved-main').click()");
    report("open_document fires for the clicked result", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'open_document' && m.doc_id === 1; })", 5000));
    report("the saved document opens in a new tab", await waitFor(send, "document.querySelectorAll('.tab').length > " + beforeTabs, 5000));
    report("the opened tab renders the saved content", await waitFor(send,
      "document.querySelector('.view.active .markdown-body') && document.querySelector('.view.active .markdown-body').textContent.indexOf('alpha bravo') >= 0", 5000));

    // 8. Similarity offer: a doc that "matches" the saved one must offer it, not swap silently.
    //    (Fresh Home tab — paste-replace is inert on rendered tabs.)
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, `(() => {
      const dt = new DataTransfer();
      dt.setData("text/plain", "# Sim doc\\n\\nsim-target-marker alpha bravo charlie");
      document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
      return true;
    })()`);
    report("similarity banner appears", await waitFor(send, "!!document.querySelector('.similar')", 8000));
    const banner = await evalValue(send, "document.querySelector('.similar') ? document.querySelector('.similar').textContent : ''");
    report("banner names the saved document", banner.indexOf("Renamed doc") >= 0, "banner: " + banner);

    // 7b. Selecting text reveals a proposal button just below the caret.
    //     One click stores a default-colored highlight — no dialog. Clicking
    //     the highlight reopens the collapsed palette. Auto-save comes first.
    const selectText = `(() => {
      const p = document.querySelector('.view.active .markdown-body p');
      const tn = p && p.firstChild;
      if (!tn) return false;
      const r = document.createRange();
      r.selectNodeContents(tn);
      const s = window.getSelection();
      s.removeAllRanges();
      s.addRange(r);
      document.dispatchEvent(new PointerEvent('pointerup', { button: 0, bubbles: true, clientX: 40, clientY: 40 }));
      return true;
    })()`;
    const clickOnHighlight = `(() => {
      const p = document.querySelector('.view.active .markdown-body p');
      const r = p.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 30, clientY: r.top + r.height / 2, bubbles: true }));
      return true;
    })()`;
    await evalValue(send, selectText);
    report("selection reveals the propose button (not the editor)", await waitFor(send,
      "!document.querySelector('#annPropose').hidden && !!document.querySelector('#annEditor') && document.querySelector('#annEditor').hidden", 5000));
    await evalValue(send, "(() => { document.dispatchEvent(new PointerEvent('pointerdown', { button: 0, bubbles: true, clientX: 5, clientY: 5 })); return true; })()");
    report("clicking away dismisses the propose button", await waitFor(send,
      "document.querySelector('#annPropose').hidden", 5000));
    await evalValue(send, selectText);
    await waitFor(send, "!document.querySelector('#annPropose').hidden", 5000);
    await evalValue(send, "document.querySelector('#annPropose').click()");
    report("clicking propose stores the highlight (default color)", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'annotation_add'; })", 8000));
    report("storing does not open any dialog", (await evalValue(send, "document.querySelector('#annEditor').hidden")) === true);
    const annFirst = await evalValue(send, "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'annotation_add'; }).pop()");
    const expectedQuote = await evalValue(send, "(document.querySelector('.view.active .markdown-body p') || {}).textContent || ''");
    report("default highlight is yellow, note-free, verbatim quote",
      annFirst && annFirst.color === 'yellow' && annFirst.note === '' && annFirst.exact === expectedQuote,
      JSON.stringify(annFirst));
    report("annotation auto-saves the unsaved document first", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'auto_save_document'; })", 8000));
    report("auto-save happens before the annotation is stored", await evalValue(send, `(() => {
      const cmds = window.__UI_TEST_SENT__.map(function (m) { return m.cmd; });
      const ai = cmds.lastIndexOf('annotation_add'), si = cmds.lastIndexOf('auto_save_document');
      return si !== -1 && ai !== -1 && si < ai;
    })()`));
    // Clicking the highlight reopens the collapsed palette; click-away dismisses it.
    await evalValue(send, clickOnHighlight);
    report("clicking the highlight opens the collapsed palette", await waitFor(send,
      "!document.querySelector('#annEditor').hidden && (document.querySelector('#annEditor .ann-note-wrap') || {}).hidden", 5000));
    await evalValue(send, "(() => { document.dispatchEvent(new MouseEvent('click', { clientX: 5, clientY: 5, bubbles: true })); return true; })()");
    report("clicking away dismisses the palette", await waitFor(send,
      "document.querySelector('#annEditor').hidden", 5000));
    await evalValue(send, clickOnHighlight);
    await waitFor(send, "!document.querySelector('#annEditor').hidden", 5000);
    await evalValue(send, "(() => { const b = document.querySelector('#annEditor .ann-color[data-color=\"blue\"]'); if (b) b.click(); return true; })()");
    report("switching color applies immediately", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'annotation_update' && m.color === 'blue'; })", 5000));
    // Pencil expands the note; typing saves itself, debounced — no button.
    await evalValue(send, clickOnHighlight);
    await waitFor(send, "!document.querySelector('#annEditor').hidden", 5000);
    await evalValue(send, "(() => { const b = document.querySelector('#annEditor .ann-pencil'); if (b) b.click(); return true; })()");
    report("pencil expands the note area", (await evalValue(send,
      "(document.querySelector('#annEditor .ann-note-wrap') || {}).hidden")) === false);
    await evalValue(send, "(() => { const ta = document.querySelector('#annEditor .ann-textarea'); ta.value = 'typed note'; ta.dispatchEvent(new Event('input', { bubbles: true })); return true; })()");
    report("typing auto-saves the note (no button)", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'annotation_update' && m.note === 'typed note'; })", 3000));
    report("a note shows a marker on the highlight", await waitFor(send,
      "!!document.querySelector('.ann-note-marker')", 5000));
    await evalValue(send, "document.querySelector('#annToggle').click()");
    report("badge counts the highlight", (await evalValue(send, "document.querySelector('#annCount').textContent")) === "1");
    report("panel lists it with the note", (await evalValue(send, "document.querySelectorAll('.ann-item').length")) === 1);
    await evalValue(send, "document.querySelector('#annToggle').click()"); // panel closed
    // Layering: a sub-chunk stacks inside the outer highlight; clicking the
    // overlapping region must open the INNER (most specific) annotation.
    const clickAtChar = (needle) => `(() => {
      const p = document.querySelector('.view.active .markdown-body p');
      const tn = p && p.firstChild;
      const ix = tn.nodeValue.indexOf(${JSON.stringify(needle)});
      const r = document.createRange();
      r.setStart(tn, ix);
      r.collapse(true);
      const rect = r.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: rect.left + 2, clientY: rect.top + 2, bubbles: true }));
      return true;
    })()`;
    const selectBravo = `(() => {
      const p = document.querySelector('.view.active .markdown-body p');
      const tn = p && p.firstChild;
      const ix = tn ? tn.nodeValue.indexOf('bravo') : -1;
      if (ix < 0) return false;
      const r = document.createRange();
      r.setStart(tn, ix);
      r.setEnd(tn, ix + 5);
      const s = window.getSelection();
      s.removeAllRanges();
      s.addRange(r);
      document.dispatchEvent(new PointerEvent('pointerup', { button: 0, bubbles: true, clientX: 40, clientY: 40 }));
      return true;
    })()`;
    await evalValue(send, selectBravo);
    await waitFor(send, "!document.querySelector('#annPropose').hidden", 5000);
    await evalValue(send, clickAtChar('bravo')); // the click that ends the drag
    const dragRelease = await evalValue(send, "!document.querySelector('#annPropose').hidden && document.querySelector('#annEditor').hidden");
    report("clicking away after a selection keeps only the propose button", dragRelease === true);
    await evalValue(send, "document.querySelector('#annPropose').click()");
    report("proposing with a fresh selection deselects it (highlight must be visible)", await waitFor(send,
      "window.getSelection().rangeCount === 0 || window.getSelection().isCollapsed", 3000));
    report("a sub-chunk highlight is stored over the existing one", await waitFor(send, `(() => {
      const adds = window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'annotation_add'; });
      return adds.length >= 2 && adds[adds.length - 1].exact === 'bravo';
    })()`, 8000));
    report("same-color layers stack in one paint group", await waitFor(send,
      "window.CSS && CSS.highlights && CSS.highlights.get('mdv-ann-blue').size >= 2", 8000));
    await evalValue(send, clickAtChar('bravo'));
    report("clicking the sub-chunk opens ITS editor (innermost wins)", await waitFor(send,
      "!document.querySelector('#annEditor').hidden && (document.querySelector('#annEditor .ann-note-wrap') || {}).hidden", 5000));
    await evalValue(send, "(() => { document.dispatchEvent(new MouseEvent('click', { clientX: 5, clientY: 5, bubbles: true })); return true; })()");
    await evalValue(send, clickAtChar('charlie'));
    report("clicking the noted outer highlight expands its note", await waitFor(send,
      "!document.querySelector('#annEditor').hidden && document.querySelector('#annEditor .ann-textarea').value === 'typed note'", 5000));
    await evalValue(send, "(() => { document.dispatchEvent(new MouseEvent('click', { clientX: 5, clientY: 5, bubbles: true })); return true; })()");

    // 7c. Responsiveness: the paint must land *before* the store write does.
    //     With the fake IPC slowed to 350ms, an optimistic highlight shows
    //     within milliseconds of the click.
    await evalValue(send, "window.__UI_TEST_SLOW_ADD__ = true;");
    await evalValue(send, selectBravo);
    await waitFor(send, "!document.querySelector('#annPropose').hidden", 5000);
    await evalValue(send, "document.querySelector('#annPropose').click()");
    await evalValue(send, "(() => new Promise(r => setTimeout(r, 80)))()");
    const optimistic = await evalValue(send, "window.CSS && CSS.highlights && CSS.highlights.get('mdv-ann-blue') ? CSS.highlights.get('mdv-ann-blue').size : 0");
    report("optimistic highlight paints before the store write lands", optimistic >= 3);
    report("the optimistic highlight settles after the store confirms", await waitFor(send,
      "document.querySelector('#annCount').textContent === '3'", 3000));
    await evalValue(send, clickAtChar('bravo'));
    await waitFor(send, "!document.querySelector('#annEditor').hidden", 5000);
    await evalValue(send, "(() => { const b = document.querySelector('#annEditor .ann-color[data-color=\"pink\"]'); if (b) b.click(); return true; })()");
    // The recolor hides the palette in its own handler; the same click must
    // NOT also reach the highlight underneath it and reopen its palette.
    report("recolor click does not leak through to the underlying highlight", (await evalValue(send,
      "document.querySelector('#annEditor').hidden")) === true);
    await evalValue(send, "(() => new Promise(r => setTimeout(r, 80)))()");
    const optimisticPink = await evalValue(send, "window.CSS && CSS.highlights && CSS.highlights.get('mdv-ann-pink') ? CSS.highlights.get('mdv-ann-pink').size : 0");
    report("optimistic recolor paints before the store write lands", optimisticPink >= 1);
    report("recolor settles after the store confirms", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'annotation_update' && m.color === 'pink'; })", 3000));
    await evalValue(send, "window.__UI_TEST_SLOW_ADD__ = false;");
    await waitFor(send, "document.querySelector('#annCount').textContent === '3'", 5000);
    // Three highlights now; the badge must end empty.
    const clickFirstItem = `(() => { const item = document.querySelector('.ann-item'); if (item) item.click(); return true; })()`;
    const clickTrash = `(() => { const b = document.querySelector('#annEditor .ann-trash'); if (b) b.click(); return true; })()`;
    const deleteOne = async () => {
      await evalValue(send, clickFirstItem);
      await evalValue(send, clickTrash);
      await evalValue(send, clickTrash);
    };
    await evalValue(send, "document.querySelector('#annToggle').click()");
    await evalValue(send, clickFirstItem);
    await evalValue(send, clickTrash);
    report("first click arms the icon delete", (await evalValue(send,
      "(document.querySelector('#annEditor .ann-trash') || {}).classList.contains('armed')")) === true);
    await evalValue(send, clickTrash);
    report("confirming fires annotation_delete", await waitFor(send,
      "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'annotation_delete'; }).length >= 1", 5000));
    await deleteOne();
    await deleteOne();
    report("deleting the last highlight clears the badge", await waitFor(send,
      "document.querySelector('#annCount').textContent === ''", 5000));
    await evalValue(send, "document.querySelector('#annToggle').click()"); // panel closed for the rest of the flow

    await evalValue(send, "(() => { const b = Array.from(document.querySelectorAll('.similar .btn')).find(function (x) { return x.textContent === 'Open saved'; }); if (b) b.click(); return true; })()");
    report("clicking Open saved swaps in the saved document", await waitFor(send,
      "document.querySelector('.view.active .markdown-body') && document.querySelector('.view.active .markdown-body').textContent.indexOf('alpha bravo') >= 0", 8000));
    report("banner is dismissed after opening", (await evalValue(send, "!document.querySelector('.similar')")) === true);

    // 9. Ctrl+W: closing a tab must remove its button from the strip.
    const pressW = async () => {
      await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'w', ctrlKey: true, bubbles: true }))");
      await sleep(80);
    };
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, "document.querySelector('#newtab').click()");
    const beforeClose = await evalValue(send, "document.querySelectorAll('.tab').length");
    await pressW();
    report("Ctrl+W removes the closed tab from the strip",
      (await evalValue(send, "document.querySelectorAll('.tab').length")) === beforeClose - 1 &&
      (await evalValue(send, "document.querySelectorAll('.view').length")) === beforeClose - 1);
    await pressW();
    report("Ctrl+W again: strip still matches the tab array",
      (await evalValue(send, "document.querySelectorAll('.tab').length")) === beforeClose - 2);
    // Close everything down; the last close must spawn one fresh empty tab.
    while (await evalValue(send, "document.querySelectorAll('.tab').length") > 1) {
      await pressW();
    }
    await pressW();
    report("closing the last tab creates a fresh empty tab",
      (await evalValue(send, "document.querySelectorAll('.tab').length")) === 1 &&
      (await evalValue(send, "!!document.querySelector('.drop')")) === true);

    // 10. Anchor resolver: the edge cases that decide whether an annotation
    //     survives an edit — or is honestly marked needs review.
    const resolveCase = async (name, text, anchor, expected) => {
      const got = await evalValue(send,
        "window.mdviewAnnotationsResolve(" + JSON.stringify(text) + ", " + JSON.stringify(anchor) + ")");
      report(name, JSON.stringify(got) === JSON.stringify(expected), "got: " + JSON.stringify(got));
    };
    await resolveCase("resolver: unchanged position verifies", "hello brave world",
      { exact: "brave", prefix: "hello ", suffix: " world", start: 6, end: 11 }, { start: 6, end: 11 });
    report("resolver: inserted text before the quote re-anchors by content", await evalValue(send, `(() => {
      const t = "INSERTED\\nhello brave world";
      const s = t.indexOf("brave");
      const r = window.mdviewAnnotationsResolve(t, { exact: "brave", prefix: "hello ", suffix: " world", start: 6, end: 11 });
      return !!r && r.start === s && r.end === s + 5;
    })()`));
    await resolveCase("resolver: deleted passage orphans instead of guessing", "hello world",
      { exact: "brave", prefix: "hello ", suffix: " world", start: 6, end: 11 }, null);
    await resolveCase("resolver: duplicated passage with distinguishing context resolves to the right one", "aa BB cc BB dd",
      { exact: "BB", prefix: "aa BB cc ", suffix: " dd", start: 0, end: 2 }, { start: 9, end: 11 });
    await resolveCase("resolver: stale duplicate with identical context refuses to guess", "x BB y x BB y",
      { exact: "BB", prefix: "x ", suffix: " y", start: 5, end: 7 }, null);
    await resolveCase("resolver: unique quote re-anchors even with zero context match", "preface brave epilogue",
      { exact: "brave", prefix: "zzz", suffix: "zzz", start: 3, end: 8 }, { start: 8, end: 13 });
    await resolveCase("resolver: emoji offsets stay consistent", "a\u{1F600}b",
      { exact: "\u{1F600}b", prefix: "a", suffix: "", start: 1, end: 4 }, { start: 1, end: 4 });
    await resolveCase("resolver: quote at the very start of the document", "first line",
      { exact: "first", prefix: "", suffix: " line", start: 0, end: 5 }, { start: 0, end: 5 });
    await resolveCase("resolver: quote at the very end of the document", "one two three",
      { exact: "three", prefix: "two ", suffix: "", start: 8, end: 13 }, { start: 8, end: 13 });
    await resolveCase("resolver: empty selection is unusable", "abc",
      { exact: "   ", prefix: "", suffix: "", start: 0, end: 3 }, null);

    // 9. Editing: modal mode, click-to-edit blocks, commit path, undo,
    //    auto-save, close-confirmation, whole-document source view.
    const pasteForEdit = `(() => {
      const dt = new DataTransfer();
      dt.setData("text/plain", "# Edit me\\n\\nfirst body\\n\\nsecond body\\n\\n- item a\\n- item b\\n");
      document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
      return true;
    })()`;
    // Key events CM actually receives: dispatched on the editor's content
    // element itself (this is the path real keypresses take). CDP
    // Input.dispatchKeyEvent does not reach CM in headless Chrome.
    const keyInCell = (key, mods) => {
      const opts = Object.assign({ key, bubbles: true, cancelable: true }, mods || {});
      return evalValue(send, `(() => {
        const root = document.querySelector('.view.active .md-cell');
        const elt = root && (root.querySelector('.cm-content') || root);
        if (!elt) return false;
        elt.dispatchEvent(new KeyboardEvent('keydown', ${JSON.stringify(opts)}));
        return true;
      })()`);
    };
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, pasteForEdit);
    report("edit fixture renders", await waitFor(send,
      "!!document.querySelector('.view.active .markdown-body') && !!document.querySelector('.view.active .md-block[data-blk=\"0\"]')", 10000));
    report("edit button enabled with a document open",
      await evalValue(send, "!document.querySelector('#editBtn').disabled"));
    report("edit button shows a visible (non-empty) icon", await evalValue(send,
      "(() => { const r = document.querySelector('#editBtn svg').getBoundingClientRect(); return r.width > 0 && r.height > 0 && getComputedStyle(document.querySelector('#editBtn svg')).display !== 'none'; })()"));
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'e', ctrlKey: true, bubbles: true }))");
    report("Ctrl+E enables edit mode (body class + button)", await waitFor(send,
      "document.body.classList.contains('editing') && document.querySelector('#editBtn').getAttribute('aria-pressed') === 'true'", 5000));
    await evalValue(send, `(() => {
      const h = document.querySelector('.view.active .markdown-body h1');
      const r = h.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true }));
      return true;
    })()`);
    report("clicking a block opens a cell with its raw source", await waitFor(send,
      "!!document.querySelector('.view.active .md-cell') && document.querySelector('.view.active .md-cell .cm-content').textContent === '# Edit me'", 8000));
    report("the rendered block is hidden while its cell is open",
      await evalValue(send, "!!document.querySelector('.view.active .md-block-hidden')"));
    await keyInCell("End");
    await send("Input.insertText", { text: " (edited)" });
    report("typing lands in the cell", await waitFor(send,
      "document.querySelector('.view.active .md-cell .cm-content').textContent === '# Edit me (edited)'", 5000));
    await keyInCell("Enter", { ctrlKey: true });
    report("Ctrl+Enter applies and closes the cell", await waitFor(send,
      "!document.querySelector('.view.active .md-cell') && document.querySelector('.view.active .markdown-body h1').textContent.indexOf('(edited)') >= 0", 5000));
    report("commit auto-saves the document with the new source", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'auto_save_document' && String(m.text || '').indexOf('# Edit me (edited)') >= 0; })", 8000));
    // Re-open the block and exercise Shift+Enter's apply-and-advance.
    await evalValue(send, `(() => {
      const h = document.querySelector('.view.active .markdown-body h1');
      const r = h.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true }));
      return true;
    })()`);
    await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    await keyInCell("Enter", { shiftKey: true });
    report("Shift+Enter commits and moves to the next block", await waitFor(send,
      "document.querySelector('.view.active .md-cell .cm-content').textContent === 'first body'", 5000));
    report("the previous block renders again (not hidden)", await waitFor(send,
      "!!document.querySelector('.view.active .markdown-body h1') && !document.querySelector('.view.active .markdown-body h1').parentElement.classList.contains('md-block-hidden')", 5000));
    report("annotation creation is inert in edit mode (no proposal button)", await (async () => {
      await evalValue(send, `(() => {
        const p = document.querySelector('.view.active .markdown-body p');
        const tn = p && p.firstChild; if (!tn) return false;
        const r = document.createRange(); r.selectNodeContents(tn);
        const s = window.getSelection(); s.removeAllRanges(); s.addRange(r);
        document.dispatchEvent(new PointerEvent('pointerup', { button: 0, bubbles: true, clientX: 40, clientY: 40 }));
        return true;
      })()`);
      await new Promise(r => setTimeout(r, 300));
      return evalValue(send, "document.querySelector('#annPropose').hidden");
    })());
    // Ctrl+Enter applies and closes the next cell.
    await keyInCell("Enter", { ctrlKey: true });
    report("Ctrl+Enter applies and closes the back-to-reading-view cell", await waitFor(send,
      "!document.querySelector('.view.active .md-cell')", 5000));
    // Document-level undo reverts the committed edit.
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'z', ctrlKey: true, bubbles: true }))");
    report("Ctrl+Z outside the cell undoes the last committed edit", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'auto_save_document' && String(m.text || '').indexOf('# Edit me') >= 0 && String(m.text || '').indexOf('(edited)') < 0; })", 8000));
    // Alt+Enter opens a virtual "new paragraph" cell below the current block.
    await evalValue(send, `(() => {
      const target = Array.from(document.querySelectorAll('.view.active .markdown-body p')).find(p => p.textContent === 'first body');
      if (!target) return false;
      const r = target.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true }));
      return true;
    })()`);
    await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    await keyInCell("Enter", { altKey: true });
    report("Alt+Enter opens a new-paragraph cell below the block", await waitFor(send,
      "!!document.querySelector('.view.active .md-cell-insert')", 5000));
    await send("Input.insertText", { text: "inserted para" });
    await keyInCell("Enter", { shiftKey: true });
    report("Shift+Enter on the new cell creates the paragraph", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'auto_save_document' && String(m.text || '').indexOf('inserted para') >= 0; })", 8000));
    const asIds = await evalValue(send,
      "window.__UI_TEST_SENT__.filter(m => m.cmd === 'auto_save_document' && String(m.text || '').indexOf('# Edit me') >= 0).map(m => m.doc_id)");
    report("repeat auto-saves anchor to the same document row",
      asIds.length >= 2 && asIds[0] == null && asIds.slice(1).every(id => id === asIds[asIds.length - 1]),
      JSON.stringify(asIds));
    report("the inserted paragraph renders", await waitFor(send,
      "Array.from(document.querySelectorAll('.view.active .markdown-body p')).some(function (p) { return p.textContent === 'inserted para'; })", 5000));
    // Empty an existing cell: the block is deleted on commit.
    await evalValue(send, `(() => {
      const target = Array.from(document.querySelectorAll('.view.active .markdown-body p')).find(p => p.textContent === 'inserted para');
      if (!target) return false;
      const r = target.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true }));
      return true;
    })()`);
    await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    await keyInCell("a", { ctrlKey: true });
    await keyInCell("Backspace");
    report("emptying the cell empties its source", await waitFor(send,
      "document.querySelector('.view.active .md-cell .cm-content').textContent === ''", 3000));
    await keyInCell("Enter", { shiftKey: true });
    report("committing an empty cell deletes the block", await waitFor(send,
      "!Array.from(document.querySelectorAll('.view.active .markdown-body p')).some(function (p) { return p.textContent === 'inserted para'; })", 5000));
    // Shift+Enter advanced the cell into the next block; close it first.
    await keyInCell("Enter", { ctrlKey: true });
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'z', ctrlKey: true, bubbles: true }))");
    report("Ctrl+Z restores the deleted block", await waitFor(send,
      "Array.from(document.querySelectorAll('.view.active .markdown-body p')).some(function (p) { return p.textContent === 'inserted para'; })", 5000));
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'y', ctrlKey: true, bubbles: true }))");
    report("Ctrl+Y redoes the block deletion", await waitFor(send,
      "!Array.from(document.querySelectorAll('.view.active .markdown-body p')).some(function (p) { return p.textContent === 'inserted para'; })", 5000));
    // A typed (insert-type) edit round-trips through undo and redo.
    await evalValue(send, `(() => { const h = document.querySelector('.view.active .markdown-body h1'); const r = h.getBoundingClientRect(); document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true })); return true; })()`);
    await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    await send("Input.dispatchKeyEvent", { type: "rawKeyDown", key: "End", code: "End", windowsVirtualKeyCode: 35, nativeVirtualKeyCode: 35 });
    await send("Input.insertText", { text: "XYZ" });
    await keyInCell("Enter", { ctrlKey: true });
    await waitFor(send, "document.querySelector('.view.active .markdown-body h1').textContent.indexOf('XYZ') >= 0", 5000);
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'z', ctrlKey: true, bubbles: true }))");
    report("Ctrl+Z undoes the typed edit", await waitFor(send,
      "document.querySelector('.view.active .markdown-body h1').textContent.indexOf('XYZ') < 0", 5000));
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'y', ctrlKey: true, bubbles: true }))");
    report("Ctrl+Y redoes the typed edit", await waitFor(send,
      "document.querySelector('.view.active .markdown-body h1').textContent.indexOf('XYZ') >= 0", 5000));
    // CRLF documents keep their line endings through an edit round trip.
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "# CRLF doc\\r\\n\\r\\nbody\\r\\n"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    await waitFor(send, "!!document.querySelector('.view.active .markdown-body')", 10000);
    // edit mode is already on from the earlier toggles
    if (!(await evalValue(send, "document.body.classList.contains('editing')"))) {
      await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'e', ctrlKey: true, bubbles: true }))");
    }
    await evalValue(send, `(() => { const p = document.querySelector('.view.active .markdown-body p'); if (!p) return false; const r = p.getBoundingClientRect(); document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true })); return true; })()`);
    await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    await keyInCell("End");
    await send("Input.insertText", { text: "!" });
    await keyInCell("Enter", { ctrlKey: true });
    report("CRLF survives an edit round trip", await waitFor(send,
      "cur() && cur().md === '# CRLF doc\\r\\n\\r\\nbody!\\r\\n'", 5000));
    // Paste inside a cell inserts at the caret — it never replaces the tab.
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "# Cell paste doc\\n\\nbody line\\n"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    await waitFor(send, "!!document.querySelector('.view.active .markdown-body')", 10000);
    if (!(await evalValue(send, "document.body.classList.contains('editing')"))) {
      await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'e', ctrlKey: true, bubbles: true }))");
    }
    await evalValue(send, `(() => { const h = document.querySelector('.view.active .markdown-body h1'); const r = h.getBoundingClientRect(); document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true })); return true; })()`);
    await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    await send("Input.dispatchKeyEvent", { type: "rawKeyDown", key: "End", code: "End", windowsVirtualKeyCode: 35, nativeVirtualKeyCode: 35 });
    await evalValue(send, `(() => {
      const c = document.querySelector('.view.active .md-cell .cm-content');
      const dt = new DataTransfer();
      dt.setData("text/plain", "CELLPASTE");
      c.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
      return true;
    })()`);
    report("paste inside a cell inserts there, never replaces the tab", await waitFor(send,
      "document.querySelector('.view.active .md-cell .cm-content').textContent.indexOf('CELLPASTE') >= 0 && cur().md === '# Cell paste doc\\n\\nbody line\\n'", 5000));
    // Bare [ and ] keys must not resize the page while typing in a cell.
    const widthBefore = await evalValue(send, "document.getElementById('width').value");
    await evalValue(send, `(() => {
      const c = document.querySelector('.view.active .md-cell .cm-content');
      c.dispatchEvent(new KeyboardEvent('keydown', { key: '[', bubbles: true, cancelable: true }));
      c.dispatchEvent(new KeyboardEvent('keydown', { key: ']', bubbles: true, cancelable: true }));
      return true;
    })()`);
    report("bare [ and ] in a cell do not resize the reading width",
      await evalValue(send, "document.getElementById('width').value === " + JSON.stringify(widthBefore)));
    await keyInCell("Enter", { ctrlKey: true });
    // Edit mode off.
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'e', ctrlKey: true, bubbles: true }))");
    report("Ctrl+E disables edit mode", await waitFor(send,
      "!document.body.classList.contains('editing') && document.querySelector('#editBtn').getAttribute('aria-pressed') === 'false'", 5000));
    // Close-confirmation path: open a cell, type, request close of the tab.
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'e', ctrlKey: true, bubbles: true }))");
    await evalValue(send, `(() => {
      const h = document.querySelector('.view.active .markdown-body h1');
      const r = h.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true }));
      return true;
    })()`);
    report("the h1 click opens a cell", await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000));
    await send("Input.insertText", { text: "XYZ" });
    await evalValue(send, `(() => {
      const tabs = Array.from(document.querySelectorAll('.tab'));
      const active = tabs.find(t => t.classList.contains('active'));
      const x = active && active.querySelector('.x');
      if (x) x.click();
      return true;
    })()`);
    report("closing a tab with a mid-edit cell asks first (no silent loss)", await waitFor(send,
      "!document.querySelector('#confirmSave').hidden", 5000));
    const tabCountAtAsk = await evalValue(send, "document.querySelectorAll('.tab').length");
    await evalValue(send, "document.querySelector('#confirmCancel').click()");
    report("Cancel keeps the tab and the cell", await waitFor(send,
      "!!document.querySelector('.view.active .md-cell') && document.querySelectorAll('.tab').length === " + tabCountAtAsk, 3000));
    await evalValue(send, `(() => {
      const tabs = Array.from(document.querySelectorAll('.tab'));
      const active = tabs.find(t => t.classList.contains('active'));
      const x = active && active.querySelector('.x');
      if (x) x.click();
      return true;
    })()`);
    await waitFor(send, "!document.querySelector('#confirmSave').hidden", 5000);
    await evalValue(send, "document.querySelector('#confirmDiscard').click()");
    report("Discard closes the tab and drops the uncommitted text", await waitFor(send,
      "document.querySelectorAll('.tab').length === " + (tabCountAtAsk - 1), 5000));
    // "Save & close" (Apply) commits the pending text and closes the tab.
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "# Apply doc\\n\\nbody\\n"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    await waitFor(send, "!!document.querySelector('.view.active .markdown-body')", 10000);
    await evalValue(send, "if (!document.body.classList.contains('editing')) document.dispatchEvent(new KeyboardEvent('keydown', { key: 'e', ctrlKey: true, bubbles: true }));");
    await evalValue(send, `(() => {
      const h = document.querySelector('.view.active .markdown-body h1');
      const r = h.getBoundingClientRect();
      document.dispatchEvent(new MouseEvent('click', { clientX: r.left + 5, clientY: r.top + r.height / 2, bubbles: true }));
      return true;
    })()`);
    await waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    await send("Input.insertText", { text: "APPLIED-TEXT " });
    await evalValue(send, `(() => { const tabs = Array.from(document.querySelectorAll('.tab')); const active = tabs.find(t => t.classList.contains('active')); const x = active && active.querySelector('.x'); if (x) x.click(); return true; })()`);
    await waitFor(send, "!document.querySelector('#confirmSave').hidden", 5000);
    await evalValue(send, "document.querySelector('#confirmApply').click()");
    report("Save & close commits the pending text and closes the tab", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'auto_save_document' && String(m.text || '').indexOf('APPLIED-TEXT') >= 0; })", 8000));
    // A fresh document on whatever tab remains: the source-view test needs one.
    const tabCountBeforeSrc = await evalValue(send, "document.querySelectorAll('.tab').length");
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "# Src doc\\n\\nbody line\\n"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    await waitFor(send, "!!document.querySelector('.view.active .markdown-body')", 10000);
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'E', ctrlKey: true, shiftKey: true, bubbles: true }))");
    report("Ctrl+Shift+E opens the whole-document source view", await waitFor(send,
      "!!document.querySelector('.srcview .cm-content')", 8000));
    const srcText = await evalValue(send, "document.querySelector('.srcview .cm-content').textContent");
    report("source view carries the full markdown source", typeof srcText === "string" && srcText.length > 5, srcText && String(srcText).slice(0, 60));
    const keyInSrc = (key, mods) => {
      const opts = Object.assign({ key, bubbles: true, cancelable: true }, mods || {});
      return evalValue(send, `(() => {
        const root = document.querySelector('.srcview .cm-content');
        if (!root) return false;
        root.dispatchEvent(new KeyboardEvent('keydown', ${JSON.stringify(opts)}));
        return true;
      })()`);
    };
    await send("Input.insertText", { text: "src-edit-marker\n" });
    await keyInSrc("Enter", { ctrlKey: true });
    report("Ctrl+Enter applies the source view and returns to the page", await waitFor(send,
      "!document.querySelector('.srcview')", 5000));
    report("source view edit reaches the store (auto-save)", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'auto_save_document' && String(m.text || '').indexOf('src-edit-marker') >= 0; })", 8000));
    // Doc-level undo walks back across a source-view apply as one step.
    // The source view ends edit mode, so re-enter it first (the sanctioned flow).
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'e', ctrlKey: true, bubbles: true }))");
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'z', ctrlKey: true, bubbles: true }))");
    report("Ctrl+Z undoes the source-view apply", await waitFor(send,
      "cur() && String(cur().md || '').indexOf('src-edit-marker') < 0", 5000));
    await evalValue(send, "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'y', ctrlKey: true, bubbles: true }))");
    report("tab count unchanged by source view round trip", await evalValue(send, "document.querySelectorAll('.tab').length === " + tabCountBeforeSrc));

    // 9b. The editing surfaces' own contracts. Each check states a
    //     user-visible outcome of one path that previously misfired: source
    //     view as the single owner of Ctrl+Shift+E, a pointer drag that ends
    //     outside its cell, Ctrl+S in every surface, the one-time Esc choice,
    //     and the window-close flush.
    const keyOnDoc = (key, mods) => {
      const opts = Object.assign({ key, bubbles: true, cancelable: true }, mods || {});
      return evalValue(send, `(() => { document.dispatchEvent(new KeyboardEvent('keydown', ${JSON.stringify(opts)})); return true; })()`);
    };
    const escOnDoc = () => keyOnDoc("Escape");
    const openSrc = async () => {
      await keyOnDoc("E", { ctrlKey: true, shiftKey: true });
      return waitFor(send, "!!document.querySelector('.srcview .cm-content')", 8000);
    };
    const clickBlock = (text) => evalValue(send, `(() => {
      const el = Array.from(document.querySelectorAll('.view.active .markdown-body .md-block'))
        .find(function (b) { return b.textContent.indexOf(${JSON.stringify(text)}) >= 0; });
      if (!el) return false;
      // .md-block is display:contents, so it has no box of its own; the click
      // a user produces lands on the rendered child inside it.
      const hit = el.firstElementChild || el;
      const r = hit.getBoundingClientRect();
      hit.dispatchEvent(new MouseEvent('click', { clientX: r.left + 4, clientY: r.top + Math.max(4, Math.min(12, r.height / 2)), bubbles: true, cancelable: true }));
      return true;
    })()`);
    const waitCell = () => waitFor(send, "!!document.querySelector('.view.active .md-cell .cm-content')", 8000);
    const closedPrompt = "document.querySelector('#confirmSave').hidden";

    // A dedicated fixture tab: the earlier flows leave the strip in whatever
    // order their closes produced, and these checks need known blocks.
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "# Surface doc\\n\\nfirst body\\n\\nsecond body\\n"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    report("surface fixture renders", await waitFor(send,
      "!!document.querySelector('.view.active .markdown-body h1') && !!document.querySelector('.view.active .md-block[data-blk=\"2\"]')", 10000));

    await openSrc();
    report("source view disables the edit-mode button",
      (await evalValue(send, "document.querySelector('#editBtn').disabled")) === true);
    await keyOnDoc("e", { ctrlKey: true });
    await sleep(150);
    report("Ctrl+E cannot toggle edit mode underneath the source view", await evalValue(send,
      "!!document.querySelector('.srcview') && !document.body.classList.contains('editing')"));
    await keyInSrc("Escape");
    report("clean Esc closes the source view without asking", await waitFor(send,
      "!document.querySelector('.srcview') && " + closedPrompt, 5000));

    // One owner for Ctrl+Shift+E: pressing it inside the editor applies the
    // draft and must not re-open the overlay on the same keystroke.
    await openSrc();
    await send("Input.insertText", { text: "src-exit-marker\n" });
    await keyInSrc("E", { ctrlKey: true, shiftKey: true });
    report("Ctrl+Shift+E inside the source view applies it", await waitFor(send,
      "!document.querySelector('.srcview') && String((cur()||{}).md||'').indexOf('src-exit-marker') >= 0", 5000));
    await sleep(300);
    report("applying from the source view never re-opens it", await evalValue(send, "!document.querySelector('.srcview')"));

    // Ctrl+S in the source view saves what is on screen, not the stale t.md.
    await openSrc();
    await send("Input.insertText", { text: "src-save-marker\n" });
    await keyInSrc("s", { ctrlKey: true });
    report("Ctrl+S in the source view saves the text on screen", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'save_document' && String(m.text || '').indexOf('src-save-marker') >= 0; })", 8000));
    report("Ctrl+S leaves the source view open", await evalValue(send, "!!document.querySelector('.srcview')"));
    await keyInSrc("Enter", { ctrlKey: true });
    report("the saved source view renders once it closes", await waitFor(send,
      "!document.querySelector('.srcview') && document.querySelector('.view.active .markdown-body').textContent.indexOf('src-save-marker') >= 0", 8000));

    // Ctrl+S inside a block cell: save, never drop the editor.
    if (!(await evalValue(send, "document.body.classList.contains('editing')"))) {
      await keyOnDoc("e", { ctrlKey: true });
      await waitFor(send, "document.body.classList.contains('editing')", 5000);
    }
    await clickBlock("first body");
    await waitCell();
    await keyInCell("End");
    await send("Input.insertText", { text: " cell-save-marker" });
    await keyInCell("s", { ctrlKey: true });
    report("Ctrl+S inside a cell saves what was typed", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'save_document' && String(m.text || '').indexOf('cell-save-marker') >= 0; })", 8000));
    report("Ctrl+S keeps the cell open", await evalValue(send,
      "!!document.querySelector('.view.active .md-cell .cm-content') && document.querySelector('.view.active .md-cell .cm-content').textContent.indexOf('cell-save-marker') >= 0"));
    await keyInCell("Enter", { ctrlKey: true });
    report("closing after Ctrl+S renders the saved cell text", await waitFor(send,
      "!document.querySelector('.view.active .md-cell') && document.querySelector('.view.active .markdown-body').textContent.indexOf('cell-save-marker') >= 0", 8000));

    // Ctrl+S in a virtual new-paragraph cell: the first save turns it into a
    // real block, so a second Ctrl+S must not duplicate the paragraph.
    await clickBlock("first body");
    await waitCell();
    await keyInCell("Enter", { altKey: true });
    report("Alt+Enter opens a new-paragraph cell", await waitFor(send,
      "!!document.querySelector('.view.active .md-cell-insert')", 5000));
    await send("Input.insertText", { text: "once-only para" });
    await keyInCell("s", { ctrlKey: true });
    await sleep(150);
    await keyInCell("s", { ctrlKey: true });
    report("Ctrl+S in a new-paragraph cell writes it exactly once", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'save_document' && (String(m.text || '').match(/once-only para/g) || []).length === 1; })", 8000));
    report("the new-paragraph cell is still open after Ctrl+S",
      (await evalValue(send, "!!document.querySelector('.view.active .md-cell-insert')")) === true);
    await keyInCell("Enter", { ctrlKey: true });
    report("the paragraph renders exactly once after closing", await waitFor(send,
      "!document.querySelector('.view.active .md-cell') && Array.from(document.querySelectorAll('.view.active .markdown-body p')).filter(function (p) { return p.textContent === 'once-only para'; }).length === 1", 8000));

    // A re-render must never replace the page under a live cell. The window is
    // narrow but real: the render awaits two IPC round trips, and a click in
    // that window opens a cell against the snapshot on screen. Start the render
    // (theme toggle re-renders the visible tab) and open a cell in the same
    // task, before either reply can land.
    await sleep(300); // no earlier render may still be in flight
    await evalValue(send, `(() => {
      const blk = Array.from(document.querySelectorAll('.view.active .markdown-body .md-block'))
        .find(function (b) { return b.textContent.indexOf('second body') >= 0; });
      const hit = blk.firstElementChild || blk;
      const r = hit.getBoundingClientRect();
      document.querySelector('#theme').click();
      hit.dispatchEvent(new MouseEvent('click', { clientX: r.left + 4, clientY: r.top + Math.min(12, r.height / 2), bubbles: true, cancelable: true }));
      return true;
    })()`);
    report("a click during a re-render still opens the block it landed on", await waitFor(send,
      "!!document.querySelector('.view.active .md-cell .cm-content') && document.querySelector('.view.active .md-cell .cm-content').textContent.indexOf('second body') >= 0", 5000));
    await sleep(400); // the in-flight render's replies have landed by now
    report("the late render does not tear the live cell out of the page", await evalValue(send,
      "!!document.querySelector('.view.active .md-cell .cm-content') && !!activeCell && activeCell.cell.isConnected"));
    await send("Input.insertText", { text: "RACE-SURVIVED " });
    report("typing into that cell still reaches it", await evalValue(send,
      "(() => { const c = document.querySelector('.view.active .md-cell .cm-content'); return !!c && c.textContent.indexOf('RACE-SURVIVED') >= 0; })()"));
    await keyInCell("Enter", { ctrlKey: true });
    report("closing the cell repaints the page with the frozen edit", await waitFor(send,
      "!document.querySelector('.view.active .md-cell') && String((cur()||{}).md||'').indexOf('RACE-SURVIVED second body') >= 0", 8000));
    await evalValue(send, "document.querySelector('#theme').click()"); // leave the palette as found
    await sleep(300);

    // A pointer gesture that starts inside the cell and ends elsewhere makes
    // the browser target `click` outside it: that is not a click-away.
    await clickBlock("first body");
    await waitCell();
    await evalValue(send, `(() => {
      const c = document.querySelector('.view.active .md-cell .cm-content');
      c.dispatchEvent(new PointerEvent('pointerdown', { button: 0, bubbles: true }));
      document.body.dispatchEvent(new PointerEvent('pointerup', { button: 0, bubbles: true }));
      const p = Array.from(document.querySelectorAll('.view.active .markdown-body .md-block'))
        .find(function (b) { return b.textContent.indexOf('src-save-marker') >= 0; });
      const r = p.getBoundingClientRect();
      p.dispatchEvent(new MouseEvent('click', { clientX: r.left + 4, clientY: r.top + 4, bubbles: true }));
      return true;
    })()`);
    report("a drag that starts in a cell and ends outside keeps the cell open",
      (await evalValue(send, "!!document.querySelector('.view.active .md-cell .cm-content')")) === true);
    await sleep(80); // the gesture's click-reset timer has fired by now
    await evalValue(send, `(() => {
      const page = document.querySelector('.view.active .page');
      const r = page.getBoundingClientRect();
      page.dispatchEvent(new MouseEvent('click', { clientX: r.left + r.width - 4, clientY: r.bottom - 4, bubbles: true }));
      return true;
    })()`);
    report("a plain click outside the blocks still commits the cell", await waitFor(send,
      "!document.querySelector('.view.active .md-cell')", 5000));

    // Esc is a taste call the first time: ask once, remember the answer with
    // the other preferences, never ask again.
    await clickBlock("first body");
    await waitCell();
    await keyInCell("End");
    await send("Input.insertText", { text: " esc-keep-marker" });
    await keyInCell("Escape");
    report("Esc on unsaved cell text asks how Esc should behave", await waitFor(send,
      "!document.querySelector('#confirmSave').hidden && document.querySelector('#confirmSaveTitle').textContent === 'How should Esc behave?'", 5000));
    report("the prompt offers keep/discard wording", await evalValue(send,
      "document.querySelector('#confirmApply').textContent === 'Keep & apply' && document.querySelector('#confirmDiscard').textContent === 'Discard changes'"));
    await evalValue(send, "document.querySelector('#confirmCancel').click()");
    report("Cancel keeps the cell (and saves no preference)", await (async () => {
      const kept = await waitFor(send, "document.querySelector('#confirmSave').hidden && !!document.querySelector('.view.active .md-cell .cm-content')", 5000);
      const pref = await evalValue(send, "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'save_prefs' && m.escAction === 'apply'; }).length");
      return kept && pref === 0;
    })());
    await keyInCell("Escape");
    await waitFor(send, "!document.querySelector('#confirmSave').hidden", 5000);
    await evalValue(send, "document.querySelector('#confirmApply').click()");
    report("Keep & apply commits the text and closes the cell", await waitFor(send,
      "!document.querySelector('.view.active .md-cell') && String((cur()||{}).md||'').indexOf('esc-keep-marker') >= 0", 5000));
    report("the Esc choice is persisted like other preferences", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'save_prefs' && m.escAction === 'apply'; })", 5000));
    await clickBlock("first body");
    await waitCell();
    await keyInCell("End");
    await send("Input.insertText", { text: " esc-remember-marker" });
    await keyInCell("Escape");
    report("the remembered Esc choice acts without asking", await waitFor(send,
      "!document.querySelector('.view.active .md-cell') && String((cur()||{}).md||'').indexOf('esc-remember-marker') >= 0", 5000));
    report("the prompt never appeared for the remembered choice",
      (await evalValue(send, closedPrompt)) === true);

    // A saved "discard" preference is honoured on the next run.
    await evalValue(send, "applyPrefsObject({ escAction: 'discard' })");
    await clickBlock("first body");
    await waitCell();
    await keyInCell("End");
    await send("Input.insertText", { text: " esc-discard-marker" });
    await keyInCell("Escape");
    await sleep(200);
    report("a saved discard preference drops the text without asking", await evalValue(send,
      "document.querySelector('#confirmSave').hidden === true && !document.querySelector('.view.active .md-cell') && String((cur()||{}).md||'').indexOf('esc-discard-marker') < 0"));

    await clickBlock("first body");
    await waitCell();
    await keyInCell("Escape");
    report("Esc in a clean cell closes it without asking", await waitFor(send,
      "!document.querySelector('.view.active .md-cell') && " + closedPrompt, 5000));
    await escOnDoc();
    report("Esc with no cell leaves edit mode", await waitFor(send,
      "!document.body.classList.contains('editing')", 5000));

    // Window close: the same Cancel / Discard / Save & close choice, and Rust
    // only exits after the page has committed or dropped the draft.
    await keyOnDoc("e", { ctrlKey: true });
    await waitFor(send, "document.body.classList.contains('editing')", 5000);
    await clickBlock("first body");
    await waitCell();
    await keyInCell("End");
    await send("Input.insertText", { text: " close-marker" });
    await evalValue(send, "(() => { window.__close1 = false; window.__mdview_before_close().then(function () { window.__close1 = true; }, function () { window.__close1 = true; }); return true; })()");
    report("closing the window asks before dropping uncommitted text", await waitFor(send,
      "!document.querySelector('#confirmSave').hidden", 5000));
    await evalValue(send, "document.querySelector('#confirmCancel').click()");
    await waitFor(send, "window.__close1 === true", 5000);
    report("Cancel leaves the window (and the cell) alone", await evalValue(send,
      "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'confirm_close'; }).length === 0 && !!document.querySelector('.view.active .md-cell .cm-content')"));
    await evalValue(send, "(() => { window.__close2 = false; window.__mdview_before_close().then(function () { window.__close2 = true; }, function () { window.__close2 = true; }); return true; })()");
    await waitFor(send, "!document.querySelector('#confirmSave').hidden", 5000);
    await evalValue(send, "document.querySelector('#confirmDiscard').click()");
    await waitFor(send, "window.__close2 === true", 5000);
    report("Discard drops the draft and lets Rust exit", await evalValue(send,
      "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'confirm_close'; }).length === 1 && !document.querySelector('.view.active .md-cell') && String((cur()||{}).md||'').indexOf('close-marker') < 0"));

    // Pasting a path opens that file and stores it under the file itself, so
    // two docs from one folder never collide on the folder as source_ref.
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "C:\\\\notes\\\\alpha.md"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    report("pasting a file path opens the file's contents", await waitFor(send,
      "document.querySelector('.view.active .markdown-body') && document.querySelector('.view.active .markdown-body').textContent.indexOf('from disk') >= 0", 10000));
    await keyOnDoc("s", { ctrlKey: true });
    report("a path-pasted file is stored under the file, not its folder", await waitFor(send,
      "window.__UI_TEST_SENT__.some(function (m) { return m.cmd === 'save_document' && m.source_ref === 'C:\\\\notes\\\\alpha.md' && m.source_kind === 'file'; })", 8000));

    // An empty document is still a document: emptying the source view must
    // not lock the edit button out.
    await openSrc();
    await keyInSrc("a", { ctrlKey: true });
    await keyInSrc("Backspace");
    await keyInSrc("Enter", { ctrlKey: true });
    report("emptying the source view empties the document", await waitFor(send,
      "!document.querySelector('.srcview') && (cur()||{}).md === ''", 5000));
    report("an empty document keeps the edit button enabled",
      (await evalValue(send, "document.querySelector('#editBtn').disabled")) === false);
    await keyOnDoc("e", { ctrlKey: true });
    report("edit mode turns on for an empty document", await waitFor(send,
      "document.body.classList.contains('editing')", 5000));

    // A paragraph appended to a document with no trailing newline needs a
    // blank line of its own; one separator would make it a soft break.
    await evalValue(send, "document.querySelector('#newtab').click()");
    await evalValue(send, `(() => { const dt = new DataTransfer(); dt.setData("text/plain", "# Tail doc\\n\\nlast block"); document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true })); return true; })()`);
    report("the tail fixture renders", await waitFor(send,
      "!!document.querySelector('.view.active .markdown-body p')", 10000));
    if (!(await evalValue(send, "document.body.classList.contains('editing')"))) {
      await keyOnDoc("e", { ctrlKey: true });
      await waitFor(send, "document.body.classList.contains('editing')", 5000);
    }
    await clickBlock("last block");
    await waitCell();
    await keyInCell("Enter", { altKey: true });
    await waitFor(send, "!!document.querySelector('.view.active .md-cell-insert')", 5000);
    await send("Input.insertText", { text: "appended para" });
    await keyInCell("Enter", { ctrlKey: true });
    report("a paragraph appended at EOF becomes its own block", await waitFor(send,
      "String((cur()||{}).md||'') === '# Tail doc\\n\\nlast block\\n\\nappended para\\n'", 5000));
    report("the appended paragraph renders separately",
      (await evalValue(send, "Array.from(document.querySelectorAll('.view.active .markdown-body p')).some(function (p) { return p.textContent === 'appended para'; })")) === true);

    // The Home tab has no document: edit mode cannot survive the move, and
    // the button must say so.
    await evalValue(send, "document.querySelector('#newtab').click()");
    report("switching to an unrendered tab leaves edit mode", await waitFor(send,
      "!document.body.classList.contains('editing') && document.querySelector('#editBtn').disabled === true", 5000));

    // 10. Bridge contract: every request id is the bridge's own string — the
    //    exact regression that hung every DB call.
    const ids = await evalValue(send, "window.__UI_TEST_SENT__.map(function (m) { return m.id; })");
    report("every request id is the bridge's own (rN)",
      Array.isArray(ids) && ids.length > 0 && ids.every((id) => typeof id === "string" && /^r\d+$/.test(id)),
      JSON.stringify(ids));

    // A fresh Home tab: the delete flow needs the welcome screen (it was
    // consumed by the editing section's pastes).
    await evalValue(send, "document.querySelector('#newtab').click()");
    // 10. Delete a saved document from the home screen. The annotation flow
    //     auto-saved the Sim doc earlier, so the list holds several rows —
    //     target the "Renamed doc" row by title.
    const clickRowDelete = `(() => {
      const rows = Array.from(document.querySelectorAll('.view.active .saved-item'));
      const row = rows.find(r => r.querySelector('.saved-title') && r.querySelector('.saved-title').textContent === 'Renamed doc');
      const x = row && row.querySelector('.saved-x');
      if (x) x.click();
      return true;
    })()`;
    report("home lists the saved document with a delete button", await waitFor(send,
      "document.querySelectorAll('.view.active .saved-item .saved-x').length >= 2", 5000));
    await evalValue(send, clickRowDelete);
    report("first click arms the confirm", await evalValue(send, `(() => {
      const rows = Array.from(document.querySelectorAll('.view.active .saved-item'));
      const row = rows.find(r => r.querySelector('.saved-title') && r.querySelector('.saved-title').textContent === 'Renamed doc');
      const x = row && row.querySelector('.saved-x');
      return x && x.textContent;
    })()`) === "Delete?");
    await evalValue(send, clickRowDelete);
    report("second click deletes the row", await waitFor(send,
      "!Array.from(document.querySelectorAll('.view.active .saved-title')).some(function (e) { return e.textContent === 'Renamed doc'; })", 5000));
    report("the other saved document is untouched",
      await evalValue(send, "Array.from(document.querySelectorAll('.view.active .saved-title')).some(function (e) { return e.textContent === 'Sim doc'; })"));
    const sentDelete = await evalValue(send, "window.__UI_TEST_SENT__.filter(function (m) { return m.cmd === 'delete_document'; })");
    report("delete_document targets the saved row",
      Array.isArray(sentDelete) && sentDelete.length === 1 && sentDelete[0].doc_id === 1,
      JSON.stringify(sentDelete));
    // The row must be gone from every open view, not only the one it was
    // deleted from — otherwise a stale home page would resurrect the entry.
    report("deleted row is purged from every view, not just the active one",
      await evalValue(send, "document.querySelectorAll('.saved-item[data-doc-id=\"1\"]').length === 0"));

    const failed = results.filter((r) => !r.ok).length;
    console.log("");
    console.log(failed === 0 ? "ALL " + results.length + " UI BEHAVIOR CHECKS PASSED" : failed + "/" + results.length + " CHECKS FAILED");
    process.exitCode = failed === 0 ? 0 : 1;
  } catch (e) {
    console.error("test-ui failed with:", e);
    process.exitCode = 1;
  } finally {
    try { await send("Browser.close"); } catch (_) {}
    ws.close();
    chrome.kill();
    server.close();
  }
}

main().catch((e) => { console.error(e); process.exit(1); });
