// Compare the native renderer's per-block geometry with Chromium's.
//
//   node tools/compare-native-geometry.js [doc.md]
//
// Both sides render the SAME document:
//   1. Rust `fixture_render` produces the shipping HTML body;
//   2. headless Chrome lays that page out with the real app stylesheet;
//   3. Rust `geometry_fixture` lays the same document out natively at the
//      same content width;
//   4. per-block vertical extents are compared and the deltas summarized.
//
// The two engines are not expected to agree pixel for pixel (different
// margin handling and line-height rounding), so the tool reports the
// distribution and fails only on structural divergence (block count, a block
// at the wrong place, or a median height error over the documented bound).

const { execFileSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

const {
  ROOT, VIEW_W, buildPage, startServer, stageWebAssets, waitForEnhancements, spawnChrome,
  newPage, waitForRender, settle, cdp,
} = require("./page-harness");

const CDP_PORT = 9335;
// Analysed divergences: a block whose difference is fully explained, pinned by
// document and index with a bound, so a regression or a new divergence fails.
// Each cause names the evidence (a browser rect dump, a spec rule).
const PINNED = {
  "field-notes.md": [
    {
      index: 31,
      maxRel: 0.12,
      cause:
        "Mermaid vs Merman flowchart metrics for the same graph at 16 px: Mermaid's " +
        "HTML-label SVG is 1284x70, its own SVG-text mode 1287x65, Merman's text-label " +
        "SVG 1320x59. resvg cannot rasterize foreignObject, so the native path uses text " +
        "labels; the residual is Merman's deterministic text measurement (no browser font " +
        "shaping) sizing nodes and rank spacing differently. refactor.md records " +
        "host-dependent Mermaid measurement as a documented Merman delta.",
    },
  ],
  "prose.md": [
    {
      index: 54,
      maxRel: 0.34,
      cause:
        "one wrapped line for a 108-char unbreakable URL: Chromium's " +
        "overflow-wrap:break-word first moves the word to a fresh line and only " +
        "then breaks it (3 lines), while parley's BreakWord fills the current " +
        "line (2 lines). The measured full-width advance is identical " +
        "(879.632 px for the URL in both), so this is line-breaking policy, not " +
        "font metrics; the text and its break opportunities are the same.",
    },
  ],
  "unicode-parity.md": [
    {
      index: 17,
      maxRel: 0.4,
      cause:
        "one-line wrap difference on an unbreakable 96-char URL token: Chromium " +
        "fills the line with an emergency break (line rects 136.7/780.6/99 px, " +
        "leaving a 99 px orphan), while parley breaks at the legitimate '/' " +
        "opportunity (CSS text-4: break-word applies only when no acceptable " +
        "break point exists in the line). Native's wrap is the spec-preferred one.",
    },
  ],
  "corpus.md": [
    {
      index: 9,
      maxRel: 0.25,
      cause:
        "a heading containing inline math: KaTeX gives its formula a 1.2em strut " +
        "at 1.21em, taller than an h3's 1.22 line box, so Chromium's heading line " +
        "grows; native reserves only the formula's advance (a zero-height inline " +
        "box, which is exactly the body-text rule: KaTeX's strut fits a body line " +
        "and does not grow it). The formula overhangs its line in both.",
    },
    {
      index: 18,
      maxRel: 0.12,
      cause:
        "Mermaid vs Merman flowchart metrics, same class as field-notes #31: " +
        "Merman measures labels deterministically instead of shaping them with " +
        "the browser font (documented Merman delta in refactor.md).",
    },
    {
      index: 22,
      maxRel: 0.52,
      cause:
        "the deliberately broken mermaid fence: Mermaid paints its error graphic " +
        "(116 px) in Chromium, while native falls back to the source code block " +
        "(57 px) - the same documented delta the PDF tool records.",
    },
    {
      index: 25,
      maxRel: 0.2,
      cause:
        "Mermaid vs Merman graph-TD metrics with multilingual labels, same class " +
        "as #18: deterministic text measurement without browser shaping.",
    },
  ],
};
// Documented tolerances. The engines differ in margin collapsing and line
// rounding, but a block at the wrong place, doubled or dropped must fail.
// Every block is compared (math and diagrams included); an analysed
// divergence is pinned above with its cause and a bound, so these bounds
// measure unexplained layout error only. The current field-notes run is
// max start drift 7 px, median height error 0 %, worst block 2 %, total
// height 0.1 %.
// Starts allow a line of drift per dozen blocks; the worst block allows 3x
// the largest measured real error.
const MAX_START_DRIFT_REL = 0.01;
const MAX_START_DRIFT_MIN = 48;
const MEDIAN_BOUND = 0.05;
const WORST_BOUND = 0.25;
const TOTAL_HEIGHT_BOUND = 0.05;

async function main() {
  const mdPath = path.resolve(
    process.argv[2] || path.join(ROOT, "docs", "demo", "field-notes.md")
  );
  const mdDir = path.dirname(mdPath);
  const mdText = fs.readFileSync(mdPath, "utf8");
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-geometry-"));
  stageWebAssets(work);
  const bodyFile = path.join(work, "body.html");
  const nativeFile = path.join(work, "native.json");

  // 1. Shipping HTML from the real Rust renderer.
  execFileSync(
    "cargo",
    ["test", "--bin", "mdview", "fixture_render", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      stdio: "inherit",
      env: { ...process.env, MDVIEW_FIXTURE_MD: mdPath, MDVIEW_FIXTURE_OUT: bodyFile },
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
    userDir: path.join(ROOT, "target", "chrome-geometry-profile"),
    cdpPort: CDP_PORT,
  });
  if (!wsUrl) {
    chrome.kill();
    server.close();
    throw new Error("could not reach Chrome DevTools");
  }
  const ws = new WebSocket(wsUrl);
  await new Promise((r, j) => {
    ws.addEventListener("open", r);
    ws.addEventListener("error", j);
  });

  const tab = await newPage(ws, "http://127.0.0.1:" + port + "/index.html");
  if (!(await waitForRender(tab.send, 25000))) {
    throw new Error("page never rendered");
  }
  await settle(tab.send, 1500);
  await waitForEnhancements(tab.send);

  const { result } = await tab.send("Runtime.evaluate", {
    returnByValue: true,
    expression: `(() => {
      const body = document.querySelector('.markdown-body');
      const top = body.getBoundingClientRect().top;
      const cs = getComputedStyle(body);
      const contentWidth = body.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight);
      const union = (el) => {
        // .md-block{ display:contents } has no box of its own. A block whose
        // content is only a text node (raw HTML) is measured as the block box
        // it would have: temporarily give it one. Blocks with element
        // children union those children instead, which also covers content
        // that overflows the block (a wide table).
        if (!el.children.length) {
          const prev = el.style.display;
          el.style.display = "block";
          const r = el.getBoundingClientRect();
          el.style.display = prev;
          return r;
        }
        const kids = [...el.children].map((c) => c.getBoundingClientRect());
        const left = Math.min(...kids.map((k) => k.left));
        const right = Math.max(...kids.map((k) => k.right));
        const t = Math.min(...kids.map((k) => k.top));
        const b = Math.max(...kids.map((k) => k.bottom));
        return { left, right, top: t, bottom: b };
      };
      const blocks = [...document.querySelectorAll('.md-block')].map((el, i) => {
        const r = union(el);
        return {
          index: i,
          y0: r.top - top,
          y1: r.bottom - top,
          text: (el.textContent || '').trim().slice(0, 40),
        };
      });
      return { width: contentWidth, height: body.scrollHeight, blocks };
    })()`,
  });
  const web = result.value;

  // 3. Native geometry at the same content width.
  execFileSync(
    "cargo",
    ["test", "--features", "native", "--bin", "mdview", "geometry_fixture", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      stdio: "inherit",
      env: {
        ...process.env,
        MDVIEW_FIXTURE_MD: mdPath,
        MDVIEW_FIXTURE_OUT: nativeFile,
        MDVIEW_FIXTURE_WIDTH: String(Math.round(web.width)),
      },
    }
  );
  const native = JSON.parse(fs.readFileSync(nativeFile, "utf8"));

  ws.close();
  chrome.kill();
  server.close();

  // 4. Compare.
  console.log(
    `content width ${web.width}px, web height ${web.height}px, native height ${native.height.toFixed(0)}px`
  );
  if (web.blocks.length !== native.blocks.length) {
    throw new Error(
      `block count differs: web ${web.blocks.length}, native ${native.blocks.length}`
    );
  }
  const errors = [];
  let pinned = 0;
  const pins = PINNED[path.basename(mdPath)] || [];
  // A block after a pinned height difference is expected to start exactly
  // that much earlier or later: the pin explains its start shift too. A pin
  // that drifts past its bound fails in the height check first.
  let explained = 0;
  for (let i = 0; i < web.blocks.length; i++) {
    const w = web.blocks[i];
    const n = native.blocks[i];
    const wh = Math.max(1, w.y1 - w.y0);
    const nh = Math.max(1, n.y1 - n.y0);
    const rel = (nh - wh) / wh;
    const pin = pins.find((p) => p.index === i);
    if (pin && Math.abs(rel) <= pin.maxRel) {
      pinned++;
      console.log(
        `pinned #${i}: ${(rel * 100).toFixed(0)}% (bound ${(pin.maxRel * 100).toFixed(0)}%) - ${pin.cause}`
      );
      explained += nh - wh;
      continue;
    }
    errors.push({
      index: i,
      start: n.y0 - w.y0 - explained,
      rel,
      label: w.text,
      web: wh,
      native: nh,
    });
  }
  const byAbs = [...errors].sort((a, b) => Math.abs(b.rel) - Math.abs(a.rel));
  console.log(`pinned ${pinned}`);
  console.log("worst blocks (index, start delta px, height error %):");
  for (const e of byAbs.slice(0, 8)) {
    console.log(
      `  #${String(e.index).padStart(3)}  ${e.start >= 0 ? "+" : ""}${e.start.toFixed(1)}px  ${(e.rel * 100).toFixed(0)}%  web ${e.web.toFixed(0)} native ${e.native.toFixed(0)}  ${JSON.stringify(e.label)}`
    );
  }
  // Every block that is more than a rounding error away, for root-causing:
  // each one is a real disagreement to explain, not a tolerance to absorb.
  const notable = errors.filter((e) => Math.abs(e.rel) > 0.05 || Math.abs(e.start) > 8);
  if (notable.length) {
    console.log(`notable blocks (${notable.length}): index, start delta, height error`);
    for (const e of notable) {
      console.log(
        `  #${String(e.index).padStart(3)}  ${e.start >= 0 ? "+" : ""}${e.start.toFixed(1)}px  ${(e.rel * 100).toFixed(0)}%  web ${e.web.toFixed(0)} native ${e.native.toFixed(0)}  ${JSON.stringify(e.label)}`
      );
    }
  }
  const rels = errors.map((e) => Math.abs(e.rel)).sort((a, b) => a - b);
  const median = rels[Math.floor(rels.length / 2)];
  const worst = rels[rels.length - 1];
  const maxStart = errors.reduce((m, e) => Math.max(m, Math.abs(e.start)), 0);
  const totalError = Math.abs(native.height - web.height) / Math.max(1, web.height);
  console.log(
    `median height error ${(median * 100).toFixed(1)}%, worst ${(worst * 100).toFixed(0)}%, max start drift ${maxStart.toFixed(0)}px, total height error ${(totalError * 100).toFixed(1)}%`
  );
  if (maxStart > Math.max(MAX_START_DRIFT_MIN, web.height * MAX_START_DRIFT_REL)) {
    throw new Error(
      `a block is ${maxStart.toFixed(0)}px from where Chromium puts it (max ${Math.max(MAX_START_DRIFT_MIN, web.height * MAX_START_DRIFT_REL).toFixed(0)})`
    );
  }
  if (median > MEDIAN_BOUND || worst > WORST_BOUND) {
    throw new Error(
      `geometry diverged: median ${(median * 100).toFixed(1)}% > ${MEDIAN_BOUND * 100}% or worst ${(worst * 100).toFixed(0)}% > ${WORST_BOUND * 100}%`
    );
  }
  if (totalError > TOTAL_HEIGHT_BOUND) {
    throw new Error(
      `total height diverged: ${native.height.toFixed(0)} vs ${web.height} (${(totalError * 100).toFixed(1)}%)`
    );
  }
  console.log("PASS  geometry parity: starts and heights within the documented bounds");
}

main().catch((e) => {
  console.error("FAIL  " + e.message);
  process.exit(1);
});
