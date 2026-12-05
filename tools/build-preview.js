// Assemble C:\dev\mdview\preview-theme.html from the real frontend sources,
// mirroring exactly what Rust build_html() injects.
const fs = require("fs");
const root = "C:\\dev\\mdview";
let html = fs.readFileSync(root + "\\frontend\\index.html", "utf8");
const codeCss = fs.readFileSync(root + "\\frontend\\code-highlight.css", "utf8");
html = html.split("__MDVIEW_CODE_CSS__").join(codeCss);
html = html.split("__MDVIEW_BOOT_SCRIPT__").join("");
html = html.split("__MDVIEW_IPC_TOKEN__").join("0123456789abcdef0123456789abcdef");
html = html.split("__MDVIEW_INITIAL_JSON__").join('{"name":"","text":"","base":"","source":""}');
html = html.split("__MDVIEW_PREFS_JSON__").join('{"theme":null,"fontScale":1.0,"readWidth":860}');
fs.writeFileSync(root + "\\preview-theme.html", html);
console.log("preview bytes:", html.length);
