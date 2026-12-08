// Compare the native PDF export with Chromium's print-to-PDF of the same page.
//
//   node tools/compare-pdf-parity.js [doc.md ...]
//
// Without arguments every fixture below runs. For each document:
//   1. Rust `fixture_render` produces the shipping HTML body;
//   2. the real app page is loaded in headless Chrome, math and diagrams
//      enhance exactly as in the app, and the page is printed with
//      `Page.printToPDF` (the app's own print CSS decides the paper);
//   3. Rust `pdf_fixture` exports the same markdown natively;
//   4. the two PDFs are compared with pdfinfo/pdftotext: page count always,
//      and the extracted text - exactly per page for prose documents, and as
//      "native text is contained in Chromium's" for documents with math or
//      diagrams (Chromium prints those as text, native as images).
//
// A comparison only counts when both sides actually contain the content:
// every document must extract text on both sides, sentinel strings from the
// source must appear in BOTH PDFs, and a document with media must embed image
// XObjects natively. A silent empty PDF fails instead of matching an empty
// one.
const { execFileSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");
const {
  ROOT, sleep,
  buildPage, startServer, stageWebAssets,
  cdp, newPage, waitForRender, waitForEnhancements, spawnChrome,
} = require("./page-harness");

// `exact`: the PDF text must match Chromium page for page. Documents with
// math or diagrams are compared as a containment instead, because Chromium
// prints their rendered text while the native PDF embeds images.
const FIXTURES = [
  { file: "docs/demo/field-notes.md" },
  { file: "tools/unicode-parity.md" },
  { file: "tools/parity/prose.md" },
  { file: "tools/parity/corpus.md" },
];

// Strings that must survive into BOTH PDFs: prose in several scripts, code and
// table content. Math/Mermaid sources are deliberately absent - their native
// rendering is an image, so a label inside a diagram cannot be text on the
// native side. Script coverage lives in unicode-parity.md, where the scripts
// are prose.
const SENTINELS = {
  "field-notes.md": ["Typography", "fn main", "Diagrams", "Benchmark"],
  "unicode-parity.md": ["مرحبا", "日本語", "한국어", "ภาษาไทย", "नमस्ते", "שלום"],
  "prose.md": ["Heading one", "مرحبا", "日本語", "fn main", "left"],
  "corpus.md": ["Media stress", "Display math", "Wide display math", "Multilingual media"],
};

// Page counts pinned for documents whose pagination is decided by media the
// two sides render with different engines. Both numbers are asserted: a
// change on either side fails until it is re-measured and explained. This is
// not a tolerance for a text-layout difference - prose documents must match
// exactly.
const PINNED_PAGES = {
  // 46 media blocks: KaTeX and Mermaid boxes are not the same height as
  // RaTeX's and Merman's, so the same content needs 4 Chromium sheets and 3
  // native ones. The text itself is compared by the containment checks.
  "corpus.md": { chrome: 4, native: 3 },
};

// Bound on the 90th percentile vertical word error, per fixture. The median
// (2 pt) checks the global text flow; the p90 catches a whole block displaced
// by a line, which is a minority of the words and leaves the median at zero.
// It is not one uniform bound because replaced media engines (Mermaid vs
// Merman, KaTeX vs RaTeX) shift every word after them on a page by their
// box-height delta - the same deltas compare-native-geometry.js pins per
// block. Measured: field-notes 17.4 pt (regions behind Mermaid diagrams on
// pages 3-5), prose 3.6, unicode 3.6. Documents without replaced media get
// the default 8 pt.
const POSITION_P90 = {
  "field-notes.md": 18,
  "prose.md": 8,
  "unicode-parity.md": 8,
};

// A single word two lines away from its Chromium position is a real
// displacement (a line is ~15-17 pt), not the ascender difference between two
// fonts' glyph boxes.
const MAX_WORD_SHIFT = 30;

const CDP_PORT = 9417;

const read = (p) => fs.readFileSync(p, "utf8");
const squash = (text) => text.replace(/\s+/g, "");

// Root-caused differences between the two text layers, removed once from
// each side before an exact comparison. Every entry must apply exactly once
// on both sides: if either PDF changes, the comparison fails rather than
// silently skipping a delta that no longer exists.
const DELTAS = {
  // The <details> block. `summary` is not in the raw-HTML allow-list, so the
  // page renders it as literal text inside a details element Chrome gives its
  // generated "Details" label. Chrome's print keeps the element collapsed and
  // shows only the label; the native renderer has no interactivity and always
  // expands it (recorded in refactor.md as the details gap).
  "prose.md": [["Details", "<summary>Asummary</summary>"]],
  // A mermaid fence Mermaid itself rejects: the page keeps Mermaid's error
  // graphic (no text layer for the source), while the native renderer falls
  // back to the code block and prints the source (recorded in refactor.md).
  "corpus.md": [["\uE000", "thisisnotadiagram"]],
};

// Extraction sees native's unordered list marker but not Chromium's: both
// paint the dot (verified in rendered pixels), Chromium's has no text layer.
// Applied to the native side only - a marker in Chromium's text must still
// fail - and not at all when the source itself contains a literal bullet,
// which is content on both sides.
const stripMarkers = (text, source) => (source.includes("•") ? text : text.replace(/•/g, ""));

// poppler inserts bidi format controls into its UTF-8 output to make the
// text reorderable; they are the extractor's, not the document's (the
// sources contain none), and their placement follows run positions, which
// differ whenever a page boundary moves.
const stripBidiControls = (text) => text.replace(/[\u202a-\u202e\u2066-\u2069]/g, "");

const normalizeChrome = (text) => stripBidiControls(text);
const normalizeNative = (text, source) => stripBidiControls(stripMarkers(text, source));

function pdftotext(file) {
  // `-raw`: the text in content-stream order. The default mode re-sorts text
  // by poppler's layout heuristic, which is driven by glyph bounding boxes -
  // a font with tall metrics (the emoji face) makes it reorder whole lines
  // that are drawn in the right place. Content order is what the PDF says.
  const out = execFileSync("pdftotext", ["-raw", "-enc", "UTF-8", file, "-"], {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  // pdftotext separates pages with a form feed.
  const pages = out.split("\f");
  if (pages.length && pages[pages.length - 1].trim() === "") pages.pop();
  return pages;
}

function pdfinfo(file) {
  const out = execFileSync("pdfinfo", [file], { encoding: "utf8" });
  const pages = out.match(/^Pages:\s+(\d+)/m);
  const size = out.match(/^Page size:\s+([\d.]+) x ([\d.]+) pts/m);
  return {
    pages: pages ? Number(pages[1]) : NaN,
    size: size ? [Number(size[1]), Number(size[2])] : null,
  };
}

function imageXObjects(file) {
  const hay = read(file);
  return (hay.match(/\/Subtype\/Image/g) || []).length;
}

// Per-word boxes with pdftotext's -bbox mode: one list of words per page.
function wordBoxes(file) {
  const out = execFileSync("pdftotext", ["-bbox", "-enc", "UTF-8", file, "-"], {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  const pages = [];
  let page = null;
  const re =
    /<page width="([\d.]+)" height="([\d.]+)">|<word xMin="([\d.]+)" yMin="([\d.]+)" xMax="([\d.]+)" yMax="([\d.]+)">([^<]*)<\/word>/g;
  for (const m of out.matchAll(re)) {
    if (m[1]) {
      page = { words: [] };
      pages.push(page);
    } else if (page) {
      page.words.push({ x: +m[3], y: +m[4], x2: +m[5], y2: +m[6], t: m[7] });
    }
  }
  return pages;
}

// Vertical and horizontal disagreement between the two PDFs' word positions:
// words are aligned by their text on each page (a page count mismatch is
// already a failure), with a two-pointer walk that follows the nearer next
// match so a repeated word cannot skip a whole stretch.
function positionDelta(chromeFile, nativeFile) {
  const chrome = wordBoxes(chromeFile);
  const native = wordBoxes(nativeFile);
  const dy = [];
  const dx = [];
  // Pairs too far apart to be the same word placed slightly differently: a
  // same-page pair 500 pt apart is a misalignment (repeated word text) or a
  // gross error. Counted, never silently dropped.
  let dropped = 0;
  // Emoji glyph boxes are not comparable by their top edge: poppler computes
  // a word box from the font's descriptor, and the native PDF draws color
  // emoji from a Type 3 bitmap font whose bbox is 63 pt tall at an 11 pt size
  // (pdftotext reports 👩‍💻 at y 522..586 while the line is at 567). The
  // bottom edge is comparable (the baseline plus the font descent: measured
  // 3.1 pt apart on both sides) and PyMuPDF, which uses the glyph's real
  // metrics, extracts both emoji within 1 pt of Chromium's line. So emoji
  // pairs are gated on x (1 pt) and on the box bottom (5 pt), never on the
  // top.
  const emoji = [];
  const isEmoji = (t) => /[\u{1F000}-\u{1FAFF}]/u.test(t);
  // The worst pairs, for a useful failure message: a word paired with its
  // neighbour a line away is an alignment artefact, a whole block offset is
  // a real layout difference.
  const pairs = [];
  const note = (p, a, b) => {
    pairs.push({ p, t: b.t, cy: a.y, ny: b.y, d: b.y - a.y });
  };
  for (let p = 0; p < Math.min(chrome.length, native.length); p++) {
    const a = chrome[p].words;
    const b = native[p].words;
    let i = 0;
    let j = 0;
    while (i < a.length && j < b.length) {
      if (a[i].t === b[j].t) {
        const d = b[j].y - a[i].y;
        // Both words are on the same page (the walk is per page), so the
        // distance is a position difference, not pagination drift.
        if (isEmoji(a[i].t)) {
          emoji.push({ t: a[i].t, dx: b[j].x - a[i].x, dyBottom: b[j].y2 - a[i].y2 });
        } else if (Math.abs(d) < 500) {
          dy.push(d);
          dx.push(b[j].x - a[i].x);
        } else {
          dropped++;
        }
        note(p, a[i], b[j]);
        i++;
        j++;
        continue;
      }
      // Next occurrence of each side's current word in the other list.
      const ahead = (list, from, t) => {
        for (let k = from; k < Math.min(list.length, from + 40); k++) {
          if (list[k].t === t) return k - from;
        }
        return Infinity;
      };
      const ka = ahead(b, j, a[i].t);
      const kb = ahead(a, i, b[j].t);
      if (ka < kb) j += ka;
      else if (kb < ka) i += kb;
      else {
        i++;
        j++;
      }
    }
  }
  const nativeWords = native.reduce((n, p) => n + p.words.length, 0);
  const stat = (list) => {
    const s = [...list].map(Math.abs).sort((x, y) => x - y);
    return s.length
      ? {
          n: s.length,
          med: s[s.length >> 1],
          p90: s[Math.floor(s.length * 0.9)],
          max: s[s.length - 1],
        }
      : { n: 0, med: NaN, p90: NaN, max: NaN };
  };
  const worst = pairs.sort((x, y) => Math.abs(y.d) - Math.abs(x.d)).slice(0, 5);
  return { aligned: dy.length / Math.max(1, nativeWords), dy: stat(dy), dx: stat(dx), worst, dropped, emoji };
}

// Is `needle` a subsequence of `hay`? Returns null or the index where it
// diverges, for a useful failure message.
function subsequenceAt(hay, needle) {
  let i = 0;
  for (const ch of needle) {
    const at = hay.indexOf(ch, i);
    if (at < 0) return { missing: ch, context: hay.slice(Math.max(0, i - 40), i + 40), at: i };
    i = at + 1;
  }
  return null;
}

async function chromePdf(mdPath, mdText, mdDir, work) {
  const bodyFile = path.join(work, "body.html");
  execFileSync(
    "cargo",
    ["test", "--bin", "mdview", "fixture_render", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      stdio: "inherit",
      env: { ...process.env, MDVIEW_FIXTURE_MD: mdPath, MDVIEW_FIXTURE_OUT: bodyFile },
    }
  );
  const bodyHtml = read(bodyFile);
  const shim =
    "window.__MDVIEW_FIXTURE_HTML__ = " + JSON.stringify(bodyHtml) + ";\n" +
    "window.ipc = { postMessage: function (raw) {\n" +
    "  var m = JSON.parse(raw);\n" +
    "  var reply = function (ok, data) { setTimeout(function () { window.__mdview_ipc_result(m.id, ok, data); }, 0); };\n" +
    "  if (m.cmd === 'render') reply(true, window.__MDVIEW_FIXTURE_HTML__);\n" +
    "  else reply(true, true);\n" +
    "} };\n";
  const page = buildPage(read(path.join(ROOT, "frontend", "index.html")), {
    initial: { name: path.basename(mdPath), text: mdText, base: mdDir, source: mdPath },
    prefs: { theme: "light", fontScale: 1.0, readWidth: 860, tocPos: "center" },
    bootScript: shim,
  });
  fs.writeFileSync(path.join(work, "index.html"), page);
  stageWebAssets(work);

  const server = startServer({ work, rootForLocal: mdDir });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const port = server.address().port;
  const { chrome, wsUrl } = await spawnChrome({
    userDir: path.join(work, "chrome-profile"),
    cdpPort: CDP_PORT,
  });
  try {
    if (!wsUrl) throw new Error("could not reach Chrome DevTools");
    const ws = new WebSocket(wsUrl);
    await new Promise((r, j) => {
      ws.addEventListener("open", r);
      ws.addEventListener("error", j);
    });
    try {
      const tab = await newPage(ws, "http://127.0.0.1:" + port + "/index.html");
      if (!(await waitForRender(tab.send, 25000))) throw new Error("page never rendered");
      await sleep(1500);
      await waitForEnhancements(tab.send);
      // The prose Chromium actually laid out, with math and diagrams marked:
      // after enhancement their text is KaTeX/Mermaid output, which the
      // native PDF replaces with images. The NUL separates the prose runs on
      // either side of an inline formula, so each run can be required
      // verbatim in BOTH PDFs (see the containment check).
      const { result } = await tab.send("Runtime.evaluate", {
        returnByValue: true,
        expression: `(() => {
          const body = document.querySelector('.markdown-body').cloneNode(true);
          body.querySelectorAll('.math, .katex, .katex-display').forEach((n) => n.replaceWith('\\uE000'));
          // A mermaid block that rendered is an SVG; one that failed keeps
          // its source text, which the native side prints as a code block.
          body.querySelectorAll('.mermaid').forEach((n) => n.querySelector('svg') && n.replaceWith('\\uE000'));
          return body.innerText;
        })()`,
      });
      const { data } = await tab.send("Page.printToPDF", {
        printBackground: true,
        preferCSSPageSize: true,
        displayHeaderFooter: false,
      });
      const file = path.join(work, "chrome.pdf");
      fs.writeFileSync(file, Buffer.from(data, "base64"));
      return { file, prose: result.value };
    } finally {
      ws.close();
    }
  } finally {
    chrome.kill();
    server.close();
  }
}

function nativePdf(mdPath, work) {
  const file = path.join(work, "native.pdf");
  execFileSync(
    "cargo",
    ["test", "--features", "native", "--bin", "mdview", "pdf_fixture", "--", "--ignored", "--nocapture"],
    {
      cwd: ROOT,
      stdio: "inherit",
      env: { ...process.env, MDVIEW_FIXTURE_MD: mdPath, MDVIEW_FIXTURE_OUT: file },
    }
  );
  return file;
}

async function compare(fixture) {
  const mdPath = path.join(ROOT, fixture.file);
  const mdDir = path.dirname(mdPath);
  const mdText = read(mdPath);
  const name = path.basename(mdPath);
  // Inline math is text on both sides, but its glyph text differs; display
  // math and diagrams are images natively. Any `$` or mermaid fence means the
  // text comparison must be a containment, not an equality.
  const hasMedia = /\$|```mermaid/.test(mdText);
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "mdview-pdf-"));
  console.log(`\n=== ${name} (${hasMedia ? "containment" : "exact"} text) ===`);

  const chromeFile = await chromePdf(mdPath, mdText, mdDir, work);
  const chromeProse = chromeFile.prose;
  if (process.env.MDVIEW_PDF_DEBUG) fs.writeFileSync(path.join(work, "prose.txt"), chromeProse);
  const chromePdfFile = chromeFile.file;
  const nativeFile = nativePdf(mdPath, work);
  const chromeInfo = pdfinfo(chromePdfFile);
  const nativeInfo = pdfinfo(nativeFile);
  const chromePages = pdftotext(chromePdfFile);
  const nativePages = pdftotext(nativeFile);

  const problems = [];
  console.log(
    `chrome ${chromeInfo.pages} pages ${chromeInfo.size && chromeInfo.size.map((n) => n.toFixed(1)).join("x")} pt, ` +
      `native ${nativeInfo.pages} pages ${nativeInfo.size && nativeInfo.size.map((n) => n.toFixed(1)).join("x")} pt`
  );
  if (chromeInfo.pages !== nativeInfo.pages) {
    const pinned = PINNED_PAGES[name];
    if (
      pinned &&
      chromeInfo.pages === pinned.chrome &&
      nativeInfo.pages === pinned.native
    ) {
      console.log(
        `note page count: chrome ${pinned.chrome}, native ${pinned.native} (pinned: media engines paginate differently)`
      );
    } else {
      problems.push(`page count: chrome ${chromeInfo.pages}, native ${nativeInfo.pages}`);
    }
  }
  // A4 is 210 x 297 mm = 595.276 x 841.89 pt. The native export is asserted
  // exactly; Chromium's paper is its own conversion.
  const A4 = [595.276, 841.89];
  if (nativeInfo.size) {
    const [nw, nh] = nativeInfo.size;
    if (Math.abs(nw - A4[0]) > 0.05 || Math.abs(nh - A4[1]) > 0.05) {
      problems.push(`native page is not A4: ${nw}x${nh} pt`);
    }
  }
  if (chromeInfo.size) {
    const [cw, ch] = chromeInfo.size;
    // Measured: Chrome snaps the paper to whole 1/300-inch units - 594.96 pt
    // is 2479 and 841.92 pt is 3508 of them, where exact A4 would be
    // 2480.3 x 3507.9. That rounding is Chrome's print pipeline, not the
    // document's, so it is bounded rather than matched.
    if (Math.abs(cw - A4[0]) > 0.5 || Math.abs(ch - A4[1]) > 0.5) {
      problems.push(`chrome page is not ~A4: ${cw}x${ch} pt`);
    }
  }

  // Non-vacuity: both sides must have real text.
  const chromeChars = chromePages.reduce((n, p) => n + squash(p).length, 0);
  const nativeChars = nativePages.reduce((n, p) => n + squash(p).length, 0);
  console.log(`text: chrome ${chromeChars} chars, native ${nativeChars} chars`);
  if (chromeChars < 100 || nativeChars < 100) {
    problems.push(`text extraction is nearly empty (chrome ${chromeChars}, native ${nativeChars})`);
  }
  const chromeAll = squash(chromePages.join(""));
  const nativeAll = squash(nativePages.join(""));
  // Sentinels prove extraction is not vacuous, so they ignore case: the
  // document's own CSS uppercases some - the table header - and a sentinel
  // must survive that, not be a hidden exact-case assertion.
  for (const sentinel of SENTINELS[name] || []) {
    const s = squash(sentinel).toLowerCase();
    if (!chromeAll.toLowerCase().includes(s))
      problems.push(`chrome PDF lacks the sentinel ${JSON.stringify(sentinel)}`);
    if (!nativeAll.toLowerCase().includes(s))
      problems.push(`native PDF lacks the sentinel ${JSON.stringify(sentinel)}`);
  }
  if (hasMedia) {
    const images = imageXObjects(nativeFile);
    console.log(`native image XObjects: ${images}`);
    if (images === 0) problems.push("media document has no image XObject in the native PDF");
  }

  if (hasMedia) {
    // Native text (prose, code, tables; math/diagrams are images) must be a
    // subsequence of the PROSE Chromium laid out - not of Chromium's whole
    // text, which also carries the KaTeX/Mermaid text that native replaces
    // with images. Same normalizations as the prose comparison: the marker
    // delta and poppler's bidi controls are extraction artifacts.
    const proseNorm = squash(normalizeChrome(chromeProse)).toLowerCase();
    const nativeText = (DELTAS[name] || [])
      .reduce((t, [, inNative]) => t.split(inNative).join(""), normalizeNative(nativeAll, mdText))
      .toLowerCase();
    const miss = subsequenceAt(proseNorm, nativeText);
    if (miss) {
      problems.push(
        `native text diverges from the document's prose at ${JSON.stringify(miss.missing)} ` +
          `(offset ${miss.at}); context: ${JSON.stringify(miss.context)}`
      );
    }
    // Every prose run Chromium laid out (the text between formulas, split by
    // the marker above) must appear in BOTH PDFs. A plain subsequence check
    // would accept a document that silently dropped a whole section, and a
    // plain containment fails because a PDF's content stream is painting
    // order, not document order: Chromium draws some formula text between two
    // halves of one prose run. So each run is aligned allowing insertions in
    // the PDF text only: every 24-character stretch of a run must be found
    // contiguously, in order, and no run text may be skipped. Runs are
    // matched squashed and case-insensitively (the stylesheet uppercases
    // table headers), and the fixture's documented deltas are applied to the
    // native side.
    const deltas = DELTAS[name] || [];
    const nativeLine = (line) =>
      deltas.reduce((t, [inChrome, inNative]) => t.split(inChrome).join(inNative), line);
    const runs = chromeProse
      .split("\uE000")
      .map((line) => squash(line).toLowerCase())
      .filter((line) => line.length >= 4);
    // The first stretch of `run` that cannot be placed in `hay`, or null.
    // Insertions in the hay are allowed (a PDF's content stream is painting
    // order, not document order: Chromium draws formula text between two
    // halves of one prose run) but bounded - no run text may be skipped, and
    // a run cannot be assembled from unrelated parts of the document.
    const unplaced = (hay, run, skip = 4096) => {
      let at = 0;
      let n = 0;
      while (n < run.length) {
        if (at >= hay.length) return run.slice(n, n + 24);
        if (hay[at] === run[n]) {
          at++;
          n++;
        } else {
          at++;
          if (--skip < 0) return run.slice(n, n + 24);
        }
      }
      return null;
    };
    const chromeNorm = normalizeChrome(chromeAll).toLowerCase();
    const nativeNorm = normalizeNative(nativeAll, mdText).toLowerCase();
    for (const [side, hay, pieces] of [
      ["chrome", chromeNorm, runs],
      ["native", nativeNorm, runs.map((r) => squash(nativeLine(r)).toLowerCase())],
    ]) {
      for (const run of pieces) {
        const miss = unplaced(hay, run);
        if (miss !== null) {
          problems.push(
            `prose missing from the ${side} PDF at ${JSON.stringify(miss)} in run ` +
              JSON.stringify(run.slice(0, 60))
          );
          break;
        }
      }
    }
  } else {
    // Prose: the whole document must carry exactly the same characters.
    // Comparing squashed text ignores line-break and glyph-spacing
    // differences; comparing the document rather than each page allows the
    // page boundary to drift (it follows font metrics, which differ between
    // the two engines' fallback faces), while page count and total content
    // stay exact. A per-page shift is reported, not silently accepted.
    let chromeText = normalizeChrome(chromeAll);
    let nativeText = normalizeNative(nativeAll, mdText);
    for (const [inChrome, inNative] of DELTAS[name] || []) {
      for (const [side, s] of [["chrome", inChrome], ["native", inNative]]) {
        const text = side === "chrome" ? chromeText : nativeText;
        const at = text.indexOf(s);
        if (at < 0 || text.indexOf(s, at + 1) >= 0) {
          problems.push(`expected delta ${JSON.stringify(s)} is not in the ${side} text exactly once`);
        }
      }
      chromeText = chromeText.split(inChrome).join("");
      nativeText = nativeText.split(inNative).join("");
    }
    if (chromeText !== nativeText) {
      let k = 0;
      while (k < Math.min(chromeText.length, nativeText.length) && chromeText[k] === nativeText[k]) k++;
      problems.push(
        `document text differs at ${k} (chrome ${chromeText.length} chars, native ${nativeText.length}):\n` +
          `    chrome …${JSON.stringify(chromeText.slice(Math.max(0, k - 50), k + 70))}\n` +
          `    native …${JSON.stringify(nativeText.slice(Math.max(0, k - 50), k + 70))}`
      );
    } else if (chromePages.length === nativePages.length) {
      // Same content, different page assignment: report every page that
      // differs and the running offset between the two paginations.
      const deltas = (DELTAS[name] || []).flat();
      const perPage = (page, native) => {
        let t = native ? normalizeNative(page, mdText) : normalizeChrome(page);
        for (const s of deltas) t = t.split(s).join("");
        return squash(t);
      };
      let offset = 0;
      for (let i = 0; i < chromePages.length; i++) {
        const c = perPage(chromePages[i], false);
        const n = perPage(nativePages[i], true);
        offset += n.length - c.length;
        if (c !== n) {
          console.log(
            `  note page ${i + 1}: chrome ${c.length} chars, native ${n.length} ` +
              `(cumulative native offset ${offset >= 0 ? "+" : ""}${offset})`
          );
        }
      }
    }
  }

  // Word positions, not just text: a PDF can carry every character and still
  // draw it in the wrong place. The median bounds the text-flow drift left
  // after the block-box fixes (absolute CSS lengths, rule heights, parley's
  // half-leading - see refactor.md); what remains is Chromium's platform
  // font-metric selection, which parley cannot match from the same font
  // files without copying Chromium's heuristic. The max and p90 are
  // reported, not gated: pdftotext's word y is the top of a glyph box, not
  // the baseline, so words on one line disagree by ascender and font; and a
  // replaced media engine (Mermaid vs Merman, KaTeX vs RaTeX) or a different
  // fallback font shifts whole runs by a block height. Both are documented
  // engine differences, not misplaced text - the per-block geometry tool is
  // the oracle for block positions.
  const pos = positionDelta(chromePdfFile, nativeFile);
  console.log(
    `positions: ${(pos.aligned * 100).toFixed(0)}% of words aligned, ` +
      `dy median ${pos.dy.med.toFixed(2)} pt (p90 ${pos.dy.p90.toFixed(2)}, ` +
      `max ${pos.dy.max.toFixed(2)}), dx median ${pos.dx.med.toFixed(2)} pt`
  );
  // Pairing is a prerequisite for the measurement: when media replaces most
  // of the text, most native words have no counterpart and the statistics say
  // nothing about positions. They are reported, not gated.
  if (pos.aligned >= 0.8) {
    if (!(pos.dy.med <= 2.0)) {
      problems.push(`vertical position median ${pos.dy.med.toFixed(2)} pt off Chromium`);
    }
    if (!(pos.dx.med <= 0.5)) {
      problems.push(`horizontal position median ${pos.dx.med.toFixed(2)} pt off Chromium`);
    }
    const p90Bound = POSITION_P90[name] ?? 8;
    if (!(pos.dy.p90 <= p90Bound)) {
      problems.push(`vertical position p90 ${pos.dy.p90.toFixed(2)} pt off Chromium (bound ${p90Bound})`);
    }
    if (!(pos.dy.max <= MAX_WORD_SHIFT)) {
      problems.push(`a word is ${pos.dy.max.toFixed(2)} pt off Chromium`);
    }
    if (pos.dropped > 0) {
      problems.push(`${pos.dropped} same-page word pairs are over 500 pt apart`);
    }
    if (pos.emoji.length) {
      const bad = pos.emoji.filter((e) => Math.abs(e.dx) > 1 || Math.abs(e.dyBottom) > 5);
      if (bad.length) {
        problems.push(
          `emoji word(s) shifted: ${bad
            .map((e) => `"${e.t}" x ${e.dx.toFixed(1)} pt, bottom ${e.dyBottom.toFixed(1)} pt`)
            .join(", ")}`
        );
      }
      console.log(
        `  note ${pos.emoji.length} emoji words: top edge skipped (Type 3 glyph box), x within 1 pt and bottom within 5 pt`
      );
    }
    if (problems.length) {
      for (const w of pos.worst) {
        console.log(
          `  page ${w.p + 1} "${w.t}": chrome ${w.cy.toFixed(2)} native ${w.ny.toFixed(2)} (${w.d.toFixed(2)} pt)`
        );
      }
    }
  } else {
    console.log("  note positions not comparable: media text is replaced by images natively");
  }

  if (problems.length) {
    for (const p of problems) console.log(`  FAIL ${p}`);
    return false;
  }
  console.log("  PASS");
  return true;
}

(async () => {
  const docs = process.argv.slice(2);
  const fixtures = docs.length
    ? docs.map((file) => ({ file }))
    : FIXTURES;
  let ok = true;
  for (const fixture of fixtures) {
    ok = (await compare(fixture)) && ok;
  }
  console.log(ok ? "\nPDF PARITY PASS" : "\nPDF PARITY FAIL");
  process.exit(ok ? 0 : 1);
})();
