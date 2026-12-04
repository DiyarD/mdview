// End-to-end proof that raw HTML in a markdown document cannot execute.
//
//   node tools/test-sanitizer.js
//
// Renders a hostile markdown fixture through the real Rust renderer
// (`render_markdown_to_html`, via the ignored `fixture_render` test), inserts
// the result with innerHTML exactly as the app does, and runs it in headless
// Chrome. Asserts that no handler ran and that the stub IPC bridge was never
// reached. A control page with unsanitized markup proves the harness detects
// execution (so a green run is not a broken probe).
//
// Exits non-zero on any failure. Requires cargo (the crate must build) and a
// Chrome/Edge binary.

const { spawnSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

const ROOT = path.resolve(__dirname, "..");
const work = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-sanitizer-"));

const PAYLOADS = [
  '<img src=x onerror="window.__pwn=1;window.ipc.postMessage({cmd:\'read_file\',path:\'C:/Windows/win.ini\'})">',
  '<img src=x onload="window.__pwn=2">',
  '<iframe srcdoc="&lt;script&gt;parent.ipc.postMessage({cmd:\'read_file\'});window.__pwn=3&lt;/script&gt;"></iframe>',
  '<a href="java&#x73;cript:window.__pwn=4">click</a>',
  "<script>window.__pwn=5</script>",
  '<svg onload="window.__pwn=6"></svg>',
  '<a href="#x" onclick="window.__pwn=7">x</a>',
  '<object data="javascript:window.__pwn=8"></object>',
  '<details open ontoggle="window.__pwn=9">x</details>',
  '<math><mtext><table><mglyph><style><img src=x onerror="window.__pwn=10">',
];

function findChrome() {
  const candidates = [
    process.env.CHROME_PATH,
    "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
    "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
    path.join(os.homedir(), ".omp", "puppeteer", "chrome", "win64-150.0.7871.24", "chrome-win64", "chrome.exe"),
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  ];
  for (const c of candidates) if (c && fs.existsSync(c)) return c;
  throw new Error("no Chrome/Edge binary found; set CHROME_PATH");
}

function renderFixture() {
  const md = path.join(work, "hostile.md");
  const out = path.join(work, "sanitized.html");
  fs.writeFileSync(md, PAYLOADS.join("\n\n") + "\n");
  const r = spawnSync(
    "cargo",
    ["test", "--bin", "mdview", "fixture_render", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      env: { ...process.env, MDVIEW_FIXTURE_MD: md, MDVIEW_FIXTURE_OUT: out },
      encoding: "utf8",
    }
  );
  if (r.status !== 0) {
    throw new Error("fixture_render failed:\n" + (r.stdout || "") + (r.stderr || ""));
  }
  return fs.readFileSync(out, "utf8");
}

function proofPage(fragment, control) {
  const file = path.join(work, control ? "control.html" : "proof.html");
  const body = control
    ? '<img src=x onerror="window.__pwn=1;window.ipc.postMessage({cmd:\'read_file\'})">'
    : fragment;
  fs.writeFileSync(
    file,
    '<!doctype html><meta charset="utf-8"><body><div id="p"></div><script>\n' +
      "window.__pwn = 0;\n" +
      "window.__ipc = [];\n" +
      "window.ipc = { postMessage: function (m) { window.__ipc.push(String(m)); document.body.dataset.ipc = 'reached'; } };\n" +
      "document.getElementById('p').innerHTML = " + JSON.stringify(body) + ";\n" +
      "setTimeout(function () {\n" +
      "  document.body.dataset.pwn = String(window.__pwn);\n" +
      "  document.body.dataset.ipcReached = window.__ipc.length ? 'yes' : 'no';\n" +
      "  document.body.dataset.ipcPayload = window.__ipc.join('|').slice(0, 200);\n" +
      "}, 1500);\n" +
      "</script>"
  );
  return file;
}

function dump(chrome, file) {
  const url = "file:///" + file.replace(/\\/g, "/").replace(/^\//, "");
  const r = spawnSync(
    chrome,
    ["--headless=new", "--disable-gpu", "--no-sandbox", "--virtual-time-budget=4000", "--dump-dom", url],
    { encoding: "utf8", timeout: 60000 }
  );
  if (r.status !== 0) throw new Error("chrome failed: " + (r.stderr || ""));
  return r.stdout || "";
}

function attr(dom, name) {
  const m = dom.match(new RegExp(name + '="([^"]*)"'));
  return m ? m[1] : null;
}

function main() {
  const chrome = findChrome();
  const fragment = renderFixture();

  // Structural checks on what the renderer actually produced.
  const low = fragment.toLowerCase();
  for (const bad of ["<script", "<iframe", "<object", "<svg", "onerror=\"", "onload=\"", "onclick=\"", "ontoggle=\"", 'srcdoc="', 'href="javascript:', 'src="javascript:']) {
    if (low.includes(bad)) throw new Error("renderer leaked " + bad + ":\n" + fragment);
  }

  const controlDom = dump(chrome, proofPage(fragment, true));
  if (attr(controlDom, "data-pwn") !== "1") {
    throw new Error("control page did not execute; probe is broken:\n" + controlDom.slice(0, 600));
  }
  if (attr(controlDom, "data-ipc-reached") !== "yes") {
    throw new Error("control page did not reach window.ipc; probe is broken");
  }

  const dom = dump(chrome, proofPage(fragment, false));
  const pwn = attr(dom, "data-pwn");
  const ipc = attr(dom, "data-ipc-reached");
  if (pwn !== "0") throw new Error("sanitized document executed a handler (data-pwn=" + pwn + ")");
  if (ipc !== "no") throw new Error("sanitized document reached window.ipc: " + attr(dom, "data-ipc-payload"));

  console.log("PASS  control page executes (probe works)");
  console.log("PASS  10 hostile payloads render with no executable handler");
  console.log("PASS  window.ipc was never reachable from document markup");
  console.log("work dir: " + work);
}

try {
  main();
} catch (e) {
  console.error("FAIL  " + e.message);
  process.exit(1);
}
