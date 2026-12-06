// Compare the native text index (select-all + copy) with Chromium's copy of
// the same document.
//
//   node tools/compare-copy-parity.js [doc.md]
//
// Both sides render the SAME document:
//   1. Rust `fixture_render` produces the shipping HTML body;
//   2. headless Chrome copies the whole rendered body (real Ctrl+C, real
//      clipboard) - that is the user-level oracle;
//   3. Rust `copy_fixture` lays the same document out natively and writes
//      `LaidOut.text` (what Ctrl+A/Ctrl+C yields);
//   4. the two strings are compared after normalizing CRLF to LF.
//
// Any difference is printed as a context window around the first mismatch.

const { execFileSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

const {
  ROOT, buildPage, startServer, spawnChrome, newPage, waitForRender, settle,
} = require("./page-harness");

const CDP_PORT = 9343;

// Math and diagrams are rendered by JS engines in the WebView path and are
// placeholders in the native renderer until Phase 7. Rather than tolerating
// their differences in the comparison (which could hide real bugs), they are
// removed from the INPUT: both engines then render the same reduced document
// and every remaining difference is a genuine parity bug. When Phase 7 lands,
// delete this and the math/diagram text must match too.
function stripPhase7(md) {
  let out = "";
  let i = 0;
  while (i < md.length) {
    // Fenced code block (``` or ~~~): keep unless it is a mermaid fence.
    const fence = md.slice(i).match(/^(\s*)(`{3,}|~{3,})([^\n]*)\n/);
    if (i === 0 || md[i - 1] === "\n") {
      if (fence) {
        const marker = fence[2];
        const info = fence[3].trim().toLowerCase();
        const end = md.indexOf("\n" + fence[1] + marker, i + fence[0].length);
        const blockEnd = end === -1 ? md.length : md.indexOf("\n", end + 1) + 1 || md.length;
        const body = md.slice(i, blockEnd);
        if (info.startsWith("mermaid")) {
          i = blockEnd;
          continue;
        }
        out += body;
        i = blockEnd;
        continue;
      }
    }
    // Inline code span: keep verbatim (a `$` inside backticks is not math).
    if (md[i] === "`") {
      const ticks = md.slice(i).match(/^`+/)[0];
      const close = md.indexOf(ticks, i + ticks.length);
      const end = close === -1 ? md.length : close + ticks.length;
      out += md.slice(i, end);
      i = end;
      continue;
    }
    // Escaped dollar: not math.
    if (md[i] === "\\" && md[i + 1] === "$") {
      out += "\\$";
      i += 2;
      continue;
    }
    // Display math $$...$$ then inline math $...$ (no blank line inside).
    if (md[i] === "$") {
      const display = md.startsWith("$$", i);
      const delim = display ? "$$" : "$";
      const close = md.indexOf(delim, i + delim.length);
      if (close !== -1 && !/\n\s*\n/.test(md.slice(i, close))) {
        i = close + delim.length;
        continue;
      }
    }
    out += md[i];
    i++;
  }
  return out;
}

async function main() {
  const mdPath = path.resolve(process.argv[2] || path.join(ROOT, "docs", "demo", "field-notes.md"));
  const mdDir = path.dirname(mdPath);
  const mdText = stripPhase7(fs.readFileSync(mdPath, "utf8"));
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-copy-"));
  // Both engines read the same stripped source; media still resolve against
  // the original document's folder.
  const strippedPath = path.join(work, "document.md");
  fs.writeFileSync(strippedPath, mdText);
  const fixtureEnv = {
    ...process.env,
    MDVIEW_FIXTURE_MD: strippedPath,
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
    cdpPort: CDP_PORT,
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
  await tab.send("Runtime.evaluate", {
    expression: `(() => {
      const el = document.querySelector('.markdown-body');
      const r = document.createRange();
      r.selectNodeContents(el);
      const s = getSelection();
      s.removeAllRanges();
      s.addRange(r);
    })()`,
  });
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
  if (web !== sentinel && web === "") throw new Error("empty clipboard after copy");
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

  // 4. Compare: the clipboard holds CRLF on Windows; the index is LF.
  const norm = (s) => s.replace(/\r\n/g, "\n");
  const a = norm(web);
  const b = norm(native);
  // Blank-line runs are the one thing Chromium does not serialize
  // consistently: Blink's TextIterator emits block newlines from layout-state
  // internals its own source marks as wrong (FIXMEs in text_iterator.cc), while
  // the HTML innerText algorithm it cites mandates two line breaks after a <p>
  // -- which is what the index does. The number of blank lines is therefore
  // normalized (and reported), but every line of text, its order and every tab
  // must still match exactly.
  const blanks = (s) => s.split("\n").filter((l) => l === "").length;
  const collapse = (s) => s.replace(/\n{2,}/g, "\n");
  if (collapse(a) === collapse(b)) {
    console.log(
      `PASS  copy text parity (${collapse(a).length} chars); blank lines differ: web ${blanks(a)}, native ${blanks(b)}`
    );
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
  if (process.env.MDVIEW_COPY_DUMP) {
    const dump = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-copy-dump-"));
    fs.writeFileSync(path.join(dump, "web.txt"), a);
    fs.writeFileSync(path.join(dump, "native.txt"), b);
    console.log(`dumped ${dump}`);
  }
  for (const d of diffs.slice(0, 20)) {
    for (const l of d.web) console.log("  web:    " + JSON.stringify(l));
    for (const l of d.native) console.log("  native: " + JSON.stringify(l));
  }
  if (diffs.length > 20) console.log(`  ... ${diffs.length - 20} more`);
  throw new Error("copy text differs");
}

main().catch((e) => { console.error(e.message || e); process.exit(1); });
