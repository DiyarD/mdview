// Shared harness for tools that drive the real mdview page in headless Chrome.
//
// Extracted from docs-screenshots.js so there is exactly one implementation of:
//   - assembling a browser-runnable copy of frontend/index.html (whose
//     __MDVIEW_*__ placeholders Rust fills in the real binary),
//   - serving it over loopback HTTP with an mdview://local/ stand-in,
//   - spawning headless Chrome and talking to it over CDP.
//
// Used by docs-screenshots.js (README screenshots) and test-ui.js (behavior).
const fs = require("fs");
const path = require("path");
const zlib = require("zlib");
const http = require("http");
const net = require("net");
const { spawn, spawnSync } = require("child_process");

const ROOT = path.resolve(__dirname, "..");
const VENDOR = path.join(ROOT, "frontend", "vendor");
const CHROME = "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe";
const VIEW_W = 1400; // CSS px of the emulated viewport
const MIME = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".woff2": "font/woff2", ".png": "image/png", ".gif": "image/gif", ".jpg": "image/jpeg", ".svg": "image/svg+xml" };

const gunzip = (p) => zlib.gunzipSync(fs.readFileSync(p));

// ---- shared page assembly ---------------------------------------------------
// Replaces every placeholder Rust fills in build_html(), then re-points the
// mdview.localhost asset/local prefixes at the loopback fixture server.
function codeHighlightCss() { return fs.readFileSync(path.join(ROOT, "frontend", "code-highlight.css"), "utf8"); }

// A fixed token keeps the harness deterministic; real builds inject random hex.
const HARNESS_IPC_TOKEN = "0123456789abcdef0123456789abcdef";

// A document can contain "</script>": the JSON is embedded in an inline
// script, so '<' is escaped as \u003c (the same string after JSON.parse),
// exactly as the shipped build_html does.
const inlineJson = (value) => JSON.stringify(value).replace(/</g, "\\u003c");

function buildPage(html, { initial, prefs, bootScript = "" }) {
  html = html
    .split("__MDVIEW_INITIAL_JSON__").join(inlineJson(initial))
    .split("__MDVIEW_PREFS_JSON__").join(inlineJson(prefs))
    .split("__MDVIEW_CODE_CSS__").join(codeHighlightCss())
    .split("__MDVIEW_BOOT_SCRIPT__").join(bootScript)
    .split("__MDVIEW_IPC_TOKEN__").join(HARNESS_IPC_TOKEN);
  return html
    .split("http://mdview.localhost/asset/").join("/")
    .split("http://mdview.localhost/local/").join("/local/");
}

// Stage the vendored JS bundles the page loads for math and diagrams, plus
// KaTeX's fonts, into the server's work directory. Without this a harness page
// shows the raw `.math` spans and the mermaid source: the enhancements never
// load, and any geometry or copy comparison against them is meaningless.
function stageWebAssets(work) {
  const katex = path.join(work, "katex");
  fs.mkdirSync(katex, { recursive: true });
  for (const name of ["katex.min.js", "katex.min.css"]) {
    fs.writeFileSync(path.join(katex, name), gunzip(path.join(VENDOR, "katex", name + ".gz")));
  }
  // The page injects the CSS as a <style>, so its relative `fonts/...` URLs
  // resolve against the document root, not /katex/.
  fs.cpSync(path.join(VENDOR, "katex", "fonts"), path.join(work, "fonts"), { recursive: true });
  const mermaid = path.join(work, "mermaid");
  fs.mkdirSync(mermaid, { recursive: true });
  fs.writeFileSync(
    path.join(mermaid, "mermaid.min.js"),
    gunzip(path.join(VENDOR, "mermaid", "mermaid.min.js.gz"))
  );
}

// ---- loopback static server -------------------------------------------------
function startServer({ work, rootForLocal }) {
  return http.createServer((req, res) => {
    const p = decodeURIComponent(req.url.split("?")[0]);
    let file;
    if (p.startsWith("/local/")) {
      // Stand-in for mdview://local/<path>: serve the referenced media from disk.
      // Rust emits an absolute, percent-encoded Windows path here, so honour a
      // drive-letter path as-is instead of joining it onto the markdown's folder.
      const rel = p.slice("/local/".length).replace(/\//g, path.sep);
      file = /^[A-Za-z]:[\\/]/.test(rel) ? rel : path.join(rootForLocal, rel);
    } else {
      file = path.join(work, p === "/" ? "index.html" : p.replace(/^\//, ""));
    }
    fs.readFile(file, (err, buf) => {
      if (err) { res.writeHead(404); res.end("not found: " + file); return; }
      res.writeHead(200, { "Content-Type": MIME[path.extname(file).toLowerCase()] || "application/octet-stream" });
      res.end(buf);
    });
  });
}

// The page enhances math and diagrams asynchronously after the markdown
// render (vendored JS bundles loaded on demand). Wait, bounded, until every
// math span has its KaTeX child and every mermaid div an SVG: a fixed sleep is
// a race on slow machines, and a failed enhancement must not hang the caller.
async function waitForEnhancements(send, timeoutMs = 15000) {
  const { result } = await send("Runtime.evaluate", {
    awaitPromise: true,
    returnByValue: true,
    expression: `new Promise((resolve) => {
      const deadline = Date.now() + ${timeoutMs};
      const enhanced = () =>
        [...document.querySelectorAll('.math')].every((el) => el.firstElementChild) &&
        [...document.querySelectorAll('.mermaid')].every((el) => el.querySelector('svg'));
      // KaTeX's CSS refers to its fonts relatively; if they are not served,
      // Chrome silently substitutes and every glyph comparison is invalid.
      // Require every face to have settled (a face still loading would pass a
      // mere "not error" check), then check the family the base text uses.
      const fonts = () => {
        const settled = [...document.fonts].every(
          (f) => f.status === "loaded" || f.status === "unloaded"
        );
        // An empty formula ('$$ $$') loads no glyphs, and an error is plain
        // text in the page's own font (the katex-error span, no KaTeX faces),
        // so requiring a font for either would wait forever: only a math box
        // whose VISIBLE glyph container paints text needs one.
        const paints = [...document.querySelectorAll('.math .katex-html')].some(
          (v) => v.textContent.replace(/[\u200b\s]/g, "").length > 0
        );
        return settled && (!paints || document.fonts.check('16px KaTeX_Main'));
      };
      const tick = () => {
        if (enhanced() && fonts()) resolve("ok");
        else if (Date.now() > deadline) resolve(enhanced() ? "fonts" : "enhancement");
        else setTimeout(tick, 50);
      };
      tick();
    })`,
  });
  if (result.value !== "ok") {
    throw new Error(
      result.value === "fonts"
        ? "KaTeX fonts are not available: the harness must serve them or glyph comparisons are invalid"
        : `math/diagram enhancement did not finish within ${timeoutMs}ms: ` +
          "a missing or broken vendored bundle must fail loudly, not silently"
    );
  }
}

// ---- minimal CDP client -----------------------------------------------------
let msgId = 0;
function cdp(ws, method, params) {
  return new Promise((resolve, reject) => {
    const id = ++msgId;
    const onMsg = (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id !== id) return;
      ws.removeEventListener("message", onMsg);
      m.error ? reject(new Error(method + ": " + JSON.stringify(m.error))) : resolve(m.result);
    };
    ws.addEventListener("message", onMsg);
    ws.send(JSON.stringify({ id, method, params: params || {} }));
  });
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function newPage(ws, url, height) {
  const { targetId } = await cdp(ws, "Target.createTarget", { url: "about:blank" });
  const { sessionId } = await cdp(ws, "Target.attachToTarget", { targetId, flatten: true });
  const send = (method, params) => new Promise((resolve, reject) => {
    const id = ++msgId;
    const onMsg = (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id !== id || m.sessionId !== sessionId) return;
      ws.removeEventListener("message", onMsg);
      m.error ? reject(new Error(method + ": " + JSON.stringify(m.error))) : resolve(m.result);
    };
    ws.addEventListener("message", onMsg);
    ws.send(JSON.stringify({ id, sessionId, method, params: params || {} }));
  });
  await send("Page.enable");
  await send("Emulation.setDeviceMetricsOverride", { width: VIEW_W, height: height || 900, deviceScaleFactor: 1, mobile: false });
  await send("Page.navigate", { url });
  return { targetId, send };
}

// Generic poll: resolves when the expression evaluates truthy in the page.
async function waitFor(send, expression, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const { result } = await send("Runtime.evaluate", { expression: `(!!(${expression}))`, returnByValue: true });
    if (result.value) return true;
    await sleep(100);
  }
  return false;
}
async function waitForRender(send, timeoutMs) {
  return waitFor(send, "document.querySelector('.markdown-body')", timeoutMs);
}
async function settle(send, ms) { await sleep(ms); }

async function docHeight(send) {
  const { result } = await send("Runtime.evaluate", {
    returnByValue: true,
    expression: `Math.max(
      document.body.scrollHeight,
      document.documentElement.scrollHeight,
      document.querySelector('.view.active').scrollHeight
    )`,
  });
  return result.value;
}

// Spawn headless Chrome and wait for its DevTools endpoint.
// Returns { chrome, wsUrl } — wsUrl may be null if Chrome never came up.
// A free loopback port for Chrome's CDP endpoint: each run gets its own, so
// parallel runs (or a leftover Chrome) cannot collide on a fixed number.
function freePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

async function spawnChrome({ userDir, cdpPort }) {
  cdpPort = cdpPort || (await freePort());
  fs.rmSync(userDir, { recursive: true, force: true });
  const chrome = spawn(CHROME, [
    "--headless=new", "--disable-gpu", "--hide-scrollbars", "--no-first-run",
    "--no-default-browser-check", "--disable-extensions", "--force-device-scale-factor=1",
    "--remote-debugging-port=" + cdpPort, "--user-data-dir=" + userDir, "about:blank",
  ], { stdio: "ignore" });
  let wsUrl = null;
  for (let i = 0; i < 60 && !wsUrl; i++) {
    await sleep(300);
    try {
      const r = spawnSync("powershell", ["-NoProfile", "-Command",
        "(Invoke-RestMethod http://127.0.0.1:" + cdpPort + "/json/version).webSocketDebuggerUrl"],
        { encoding: "utf8" });
      const line = (r.stdout || "").trim().split(/\r?\n/).filter(Boolean).pop();
      if (line && line.startsWith("ws://")) wsUrl = line;
    } catch (_) {}
  }
  return { chrome, wsUrl };
}

module.exports = {
  ROOT, VENDOR, CHROME, VIEW_W, MIME, sleep,
  gunzip, codeHighlightCss, HARNESS_IPC_TOKEN,
  buildPage, startServer, stageWebAssets, waitForEnhancements,
  cdp, newPage, waitFor, waitForRender, settle, docHeight, spawnChrome,
};
