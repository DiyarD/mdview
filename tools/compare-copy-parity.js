// Compare the native text index (select-all + copy) with Chromium's copy of
// the same document.
//
//   node tools/compare-copy-parity.js [doc.md]
//
// Both sides render the SAME document:
//   1. Rust `fixture_render` produces the shipping HTML body;
//   2. headless Chrome copies the whole rendered body (real Ctrl+C, real
//      clipboard) - the oracle, taken before enhancement (see below);
//   3. Rust `copy_fixture` lays the same document out natively and writes
//      `LaidOut.text` (what Ctrl+A/Ctrl+C yields);
//   4. the two strings are compared after normalizing CRLF to LF.
//
// The page's math/diagram enhancement is deliberately NOT loaded here: KaTeX
// and Mermaid are presentation-only, and once they run, Chromium's copy is
// their DOM fragments (one line per glyph span, diagram labels) rather than
// the document text. The native index copies the TeX/Mermaid source once,
// which is the text the document model contains - so the oracle is the page
// as rendered from that model, before the JS enhancement rewrites it. This is
// a deliberate divergence from the clipboard after enhancement, not a claim
// that the enhanced clipboard equals this one.
//
// Any difference is printed region by region (a line LCS, so nothing hides
// behind an earlier mismatch): the comparison is exact, character for
// character, including blank lines. `MDVIEW_COPY_DUMP=1` keeps both normalized
// strings in a temp directory. The page's TOC pill is pinned visible (see the
// note at the copy step): it is page chrome, and Blink's block-separator
// emission depends on whether any laid-out node follows the content, so its
// visibility must not decide the oracle text.

const { execFileSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

const {
  ROOT, buildPage, startServer, spawnChrome, newPage, waitForRender, settle,
} = require("./page-harness");

async function main() {
  const mdPath = path.resolve(process.argv[2] || path.join(ROOT, "docs", "demo", "field-notes.md"));
  const mdDir = path.dirname(mdPath);
  const mdText = fs.readFileSync(mdPath, "utf8");
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-copy-"));
  // Both engines read the same source; media still resolve against the
  // original document's folder.
  const fixtureEnv = {
    ...process.env,
    MDVIEW_FIXTURE_MD: mdPath,
    MDVIEW_FIXTURE_BASE: mdDir,
  };
  const bodyFile = path.join(work, "body.html");
  const nativeFile = path.join(work, "native.txt");

  // 1. Shipping HTML from the real Rust renderer.
  execFileSync(
    "cargo",
    ["test", "--bin", "mdview", "fixture_render", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      stdio: "inherit",
      env: { ...fixtureEnv, MDVIEW_FIXTURE_OUT: bodyFile },
    }
  );
  const bodyHtml = fs.readFileSync(bodyFile, "utf8");

  // 2. The app page, with the render IPC answered by the fixture HTML.
  const shim =
    "window.__MDVIEW_FIXTURE_HTML__ = " + JSON.stringify(bodyHtml) + ";\n" +
    "window.ipc = { postMessage: function (raw) {\n" +
    "  var m = JSON.parse(raw);\n" +
    "  var reply = function (ok, data) { setTimeout(function () { window.__mdview_ipc_result(m.id, ok, data); }, 0); };\n" +
    "  if (m.cmd === 'render') reply(true, window.__MDVIEW_FIXTURE_HTML__);\n" +
    "  else if (m.cmd === 'save_prefs') reply(true, true);\n" +
    "  else reply(true, true);\n" +
    "} };\n";
  const page = buildPage(fs.readFileSync(path.join(ROOT, "frontend", "index.html"), "utf8"), {
    initial: { name: path.basename(mdPath), text: mdText, base: mdDir, source: mdPath },
    prefs: { theme: "light", fontScale: 1.0, readWidth: 860, tocPos: "center" },
    bootScript: shim,
  });
  fs.writeFileSync(path.join(work, "index.html"), page);

  const server = startServer({ work, rootForLocal: mdDir });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const port = server.address().port;
  const { chrome, wsUrl } = await spawnChrome({
    userDir: path.join(work, "chrome-profile"),
  });
  const ws = new WebSocket(wsUrl);
  await new Promise((r, j) => { ws.addEventListener("open", r); ws.addEventListener("error", j); });
  const tab = await newPage(ws, "http://127.0.0.1:" + port + "/index.html");
  if (!(await waitForRender(tab.send, 25000))) throw new Error("page never rendered");
  await settle(tab.send, 800);

  await tab.send("Browser.grantPermissions", {
    origin: "http://127.0.0.1:" + port,
    permissions: ["clipboardReadWrite", "clipboardSanitizedWrite"],
  });
  await tab.send("Page.bringToFront");
  await tab.send("Emulation.setFocusEmulationEnabled", { enabled: true });
  // Pin the page chrome to its fully laid-out state. Blink's TextIterator
  // decides whether to emit a block's trailing newline with a forward walk
  // over the whole document (ShouldEmitNewlineAfterNode in
  // text_iterator.cc): if no laid-out node follows the block, the newline is
  // dropped. The app's blocks are wrapped in .md-block{display:contents},
  // which the walk skips, so the TOC pill is the only laid-out node after the
  // content, and hiding it silently drops every paragraph blank line and the
  // final block newline. The pill is page chrome; its visibility must not
  // decide the oracle text, so it is forced visible for both copies. This is
  // the state the app shows for any scrollable document with two headings.
  // Pinned in the same task as the selection so no pending rAF can re-hide it.
  const pinned = await tab.send("Runtime.evaluate", {
    expression: `(() => {
      const t = document.getElementById('toc');
      t.hidden = false;
      const el = document.querySelector('.markdown-body');
      const r = document.createRange();
      r.selectNodeContents(el);
      const s = getSelection();
      s.removeAllRanges();
      s.addRange(r);
      return t.getBoundingClientRect().height;
    })()`,
    returnByValue: true,
  });
  if (!(pinned.result.value > 0)) {
    throw new Error(
      "the TOC pill is still not laid out after the pin: Blink would silently drop the block newlines the index models"
    );
  }
  // A fixed sleep can read the PREVIOUS clipboard contents, which would make
  // this tool compare stale text. Write a unique sentinel, then poll until
  // the copy actually replaces it (bounded).
  const sentinel = `mdview-copy-sentinel-${process.pid}-${Date.now()}`;
  await tab.send("Runtime.evaluate", {
    awaitPromise: true,
    expression: `navigator.clipboard.writeText(${JSON.stringify(sentinel)})`,
  });
  // A real Ctrl+C: the browser's own copy serialization, not a script call.
  await tab.send("Input.dispatchKeyEvent", {
    type: "rawKeyDown", modifiers: 2, key: "c", code: "KeyC",
    windowsVirtualKeyCode: 67, nativeVirtualKeyCode: 67,
  });
  await tab.send("Input.dispatchKeyEvent", {
    type: "keyUp", modifiers: 2, key: "c", code: "KeyC",
    windowsVirtualKeyCode: 67, nativeVirtualKeyCode: 67,
  });
  let web = sentinel;
  for (let attempt = 0; attempt < 100 && web === sentinel; attempt++) {
    await new Promise((r) => setTimeout(r, 20));
    const read = await tab.send("Runtime.evaluate", {
      awaitPromise: true,
      returnByValue: true,
      expression: `navigator.clipboard.readText()`,
    });
    web = read.result.value;
  }
  if (web === sentinel) throw new Error("clipboard never received the copy");
  // An empty clipboard is a real answer for a document whose only content is
  // a replaced element with no alt text (a broken image): the copy happened,
  // it serialized to nothing. The sentinel check above proves it is fresh.
  ws.close();
  chrome.kill();
  server.close();

  // 3. Native index text for the same document.
  execFileSync(
    "cargo",
    ["test", "--features", "native", "--bin", "mdview", "copy_fixture", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      stdio: "inherit",
      env: { ...fixtureEnv, MDVIEW_FIXTURE_OUT: nativeFile },
    }
  );
  const native = fs.readFileSync(nativeFile, "utf8");

  // 4. Compare exactly: the clipboard holds CRLF on Windows; the index is LF.
  const norm = (s) => s.replace(/\r\n/g, "\n");
  const a = norm(web);
  const b = norm(native);
  if (process.env.MDVIEW_COPY_DUMP) {
    const dump = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-copy-dump-"));
    fs.writeFileSync(path.join(dump, "web.txt"), a);
    fs.writeFileSync(path.join(dump, "native.txt"), b);
    console.log(`dumped ${dump}`);
  }
  const blanks = (s) => s.split("\n").filter((l) => l === "").length;
  if (a === b) {
    if (a === "") {
      console.log(
        "PASS  copy text parity (empty on both sides: the document copies no text)"
      );
      return;
    }
    console.log(`PASS  copy text parity (${a.length} chars, ${blanks(a)} blank lines)`);
    return;
  }
  // Longest common subsequence over lines: every difference is shown, not
  // just the first one, so nothing hides behind an earlier mismatch.
  const la = a.split("\n");
  const lb = b.split("\n");
  const lcs = Array.from({ length: la.length + 1 }, () => new Uint32Array(lb.length + 1));
  for (let i = la.length - 1; i >= 0; i--) {
    for (let j = lb.length - 1; j >= 0; j--) {
      lcs[i][j] = la[i] === lb[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);
    }
  }
  const diffs = [];
  for (let i = 0, j = 0; i < la.length || j < lb.length; ) {
    if (i < la.length && j < lb.length && la[i] === lb[j]) { i++; j++; continue; }
    const webLine = [];
    const nativeLine = [];
    while (i < la.length && (j >= lb.length || lcs[i + 1][j] >= lcs[i][j + 1])) webLine.push(la[i++]);
    while (j < lb.length && (i >= la.length || lcs[i][j + 1] >= lcs[i + 1][j])) nativeLine.push(lb[j++]);
    diffs.push({ web: webLine, native: nativeLine });
  }
  console.log(`web ${a.length} chars, native ${b.length} chars, ${diffs.length} differing region(s)`);
  for (const d of diffs.slice(0, 20)) {
    for (const l of d.web) console.log("  web:    " + JSON.stringify(l));
    for (const l of d.native) console.log("  native: " + JSON.stringify(l));
  }
  if (diffs.length > 20) console.log(`  ... ${diffs.length - 20} more`);
  throw new Error("copy text differs");
}

main().catch((e) => { console.error(e.message || e); process.exit(1); });
