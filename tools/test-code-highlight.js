// End-to-end proof that fenced code is highlighted by Rust with the intended
// palette in both themes.
//
//   node tools/test-code-highlight.js
//
// Renders a multi-language fixture through the real Rust renderer (the ignored
// `fixture_render` test), then loads the fragment in headless Chrome together
// with the shipping `frontend/code-highlight.css`. It reads the *computed*
// colour of real highlighted tokens in light and dark, and checks that the
// allow-listed span output contains no element or attribute that could escape
// the code block. Exits non-zero on any failure.

const { spawnSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

const ROOT = path.resolve(__dirname, "..");
const work = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-highlight-"));

const FIXTURE = [
  "```rust",
  "fn main() {",
  "    let x: u32 = 42; // note",
  '    println!("hi <b> & stuff");',
  "}",
  "```",
  "",
  "```python",
  "def f(x=1):",
  '    return "s" + str(x)',
  "```",
  "",
  "```",
  "untagged <not-markup>",
  "```",
  "",
  "```not-a-language",
  "unknown <tag>",
  "```",
  "",
  "```html",
  "</code></pre><script>window.__nope=1</script>",
  "```",
  "",
  "```diff",
  "--- a/f",
  "+++ b/f",
  "@@ -1 +1 @@",
  "-old",
  "+new",
  "```",
  "",
].join("\n");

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
  const md = path.join(work, "code.md");
  const out = path.join(work, "code.html");
  fs.writeFileSync(md, FIXTURE);
  const r = spawnSync(
    "cargo",
    ["test", "--bin", "mdview", "fixture_render", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      env: { ...process.env, MDVIEW_FIXTURE_MD: md, MDVIEW_FIXTURE_OUT: out },
      encoding: "utf8",
    }
  );
  if (r.status !== 0) throw new Error("fixture_render failed:\n" + (r.stdout || "") + (r.stderr || ""));
  return fs.readFileSync(out, "utf8");
}

function proofPage(fragment) {
  const css = fs.readFileSync(path.join(ROOT, "frontend", "code-highlight.css"), "utf8");
  const file = path.join(work, "proof.html");
  // Probe the computed colour of the first element matching each selector,
  // in light then dark, and stash the results as data attributes for dump-dom.
  const probe = `
    const fragment = ${JSON.stringify(fragment)};
    const css = ${JSON.stringify(css)};
    const style = document.createElement("style");
    style.textContent = css;
    document.head.appendChild(style);
    const body = document.createElement("div");
    body.className = "markdown-body";
    body.innerHTML = fragment;
    document.body.appendChild(body);
    function col(sel) {
      const el = body.querySelector(sel);
      return el ? getComputedStyle(el).color : "MISSING";
    }
    const set = (k, v) => document.documentElement.setAttribute("data-" + k, v);
    function snapshot(tag) {
      const map = {
        keyword: "pre code .hl-keyword",
        string: "pre code .hl-string",
        comment: "pre code .hl-comment",
        fn: "pre code .hl-entity.hl-function",
        number: "pre code .hl-numeric",
        inserted: "pre code .hl-inserted",
        deleted: "pre code .hl-deleted"
      };
      for (const [k, sel] of Object.entries(map)) set(tag + k, col(sel));
    }
    document.documentElement.classList.remove("dark");
    snapshot("light");
    document.documentElement.classList.add("dark");
    snapshot("dark");
    // Code text must survive verbatim; hostile fence must not create elements.
    set("scriptcount", String(body.querySelectorAll("script").length));
    set("rusttext", (body.querySelector("code.language-rust") || {}).textContent || "MISSING");
    set("plainhighlighted", String(!!body.querySelector("code:not([class*='language-']) .hl-keyword")));
  `;
  fs.writeFileSync(
    file,
    '<!doctype html><html><head><meta charset="utf-8"></head><body><script>' +
      probe +
      "</script></body></html>"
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

function attrs(dom) {
  const out = {};
  for (const m of dom.matchAll(/data-([a-z]+)="([^"]*)"/gi)) out[m[1].toLowerCase()] = m[2];
  return out;
}

// hex -> "rgb(r, g, b)" exactly as getComputedStyle reports.
function rgb(hex) {
  const n = parseInt(hex.slice(1), 16);
  return `rgb(${(n >> 16) & 255}, ${(n >> 8) & 255}, ${n & 255})`;
}

function eq(actual, hex, label) {
  const want = rgb(hex);
  if (actual !== want) throw new Error(`${label}: expected ${want} (${hex}), got ${actual}`);
}

function main() {
  const chrome = findChrome();
  const fragment = renderFixture();

  // Structural: the renderer must never emit an executable element or handler.
  const low = fragment.toLowerCase();
  for (const bad of ["<script", "onerror=", "onload=", "onclick="]) {
    if (low.includes(bad)) throw new Error("renderer leaked " + bad + ":\n" + fragment);
  }
  // Untagged/unknown fences stay plain: no spans inside them.
  if (/<code>(?:(?!<\/code>)[\s\S])*hl-/.test(fragment)) {
    throw new Error("an untagged fence was highlighted:\n" + fragment);
  }

  const dom = dump(chrome, proofPage(fragment));
  const a = attrs(dom);

  if (a.lightkeyword === undefined) throw new Error("probe did not run:\n" + dom.slice(0, 600));

  // Warm editorial palette, light then dark (the source of truth is the CSS).
  eq(a.lightkeyword, "#9a5b2e", "light keyword");
  eq(a.lightstring, "#4e7a52", "light string");
  eq(a.lightcomment, "#9c8f74", "light comment");
  eq(a.lightfn, "#3f5a78", "light function");
  eq(a.lightnumber, "#8a6414", "light number");
  eq(a.lightinserted, "#4e7a52", "light diff insertion");
  eq(a.lightdeleted, "#9a5b2e", "light diff deletion");
  eq(a.darkkeyword, "#d69a63", "dark keyword");
  eq(a.darkstring, "#a4c08a", "dark string");
  eq(a.darkcomment, "#8f8069", "dark comment");
  eq(a.darkfn, "#a9c0d4", "dark function");
  eq(a.darknumber, "#d9b36a", "dark number");
  eq(a.darkinserted, "#a4c08a", "dark diff insertion");
  eq(a.darkdeleted, "#d69a63", "dark diff deletion");

  if (a.scriptcount !== "0") throw new Error("highlighted fence created a <script> element");
  if (!/main/.test(a.rusttext || "")) throw new Error("rust code text was lost: " + a.rusttext);
  if (a.plainhighlighted !== "false") throw new Error("untagged fence was highlighted");

  console.log("PASS  Rust emits syntect spans inside <pre><code>");
  console.log("PASS  light palette resolves (#9a5b2e keyword, #4e7a52 string, #3f5a78 function, …)");
  console.log("PASS  dark palette resolves (#d69a63 keyword, #a4c08a string, #a9c0d4 function, …)");
  console.log("PASS  diff insertions/deletions carry their own light/dark ink");
  console.log("PASS  hostile/untagged/unknown fences stay inert plain text");
  console.log("work dir: " + work);
}

try {
  main();
} catch (e) {
  console.error("FAIL  " + e.message);
  process.exit(1);
}
