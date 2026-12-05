//! Code-fence highlighting in Rust (Phase 2).
//!
//! The markdown parser already tells us the fence's language token, so there
//! is nothing to guess: a tagged fence with a known grammar is highlighted,
//! and anything else stays plain escaped text. That removes highlight.js from
//! the page entirely (no JS, no CDN, no boot-time shell to inflate).
//!
//! Output is a sequence of `<span class="hl-…">` elements with no wrapper:
//! the caller keeps pulldown-cmark's `<pre><code class="language-…">` around
//! it. Classes are prefixed so they cannot collide with app CSS, and
//! `frontend/code-highlight.css` is the single source of the palette.

use std::sync::OnceLock;

use syntect::html::{ClassStyle, ClassedHTMLGenerator};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

/// A single fence larger than this is not worth tokenizing: pathological input
/// (minified JS, a giant data dump) can make a grammar backtrack, and the
/// reader gains nothing from colour on 300 KB of text. Kept plainly readable.
pub const MAX_HIGHLIGHT_BYTES: usize = 256 * 1024;

/// Class prefix shared with `frontend/code-highlight.css`.
const PREFIX: &str = "hl-";

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    // two-face's set is syntect's defaults plus bat's extras (TypeScript, TOML,
    // INI, Dockerfile, …), binary-dumped at compile time — no runtime I/O.
    SET.get_or_init(two_face::syntax::extra_newlines)
}

/// Result of trying to highlight one fence.
pub enum Highlighted {
    /// Render the original text escaped by the HTML writer.
    Plain,
    /// Render this already-escaped HTML inside the existing `<code>`.
    Html(String),
}

/// Normalize a fence info string: lowercase, drop a leading `language-`, and
/// keep only the token before a `,`, `;`, space, or `{` annotation. So
/// `rust,ignore`, `js {focus}`, and `language-python` all reduce to a bare
/// token, matching how GitHub and highlight.js read fence info strings.
fn normalize(lang: &str) -> String {
    let lower = lang.trim().to_ascii_lowercase();
    let base = lower.strip_prefix("language-").unwrap_or(&lower);
    let end = base.find([',', ';', ' ', '{']).unwrap_or(base.len());
    base[..end].to_string()
}

/// Map the spellings people actually write in fences onto the token the bundled
/// grammar set understands. `find_syntax_by_token` already matches extensions
/// and syntax names, so this only covers alternate names, dialects that share a
/// grammar, and template languages that sit on top of HTML.
fn canonical(lang: &str) -> &str {
    match lang {
        // C family and CLR alternate spellings.
        "c++" => "cpp",
        "c#" | "csharp" => "cs",
        "objectivec" | "objective-c" | "obj-c" | "objc" => "objective-c",
        "objective-c++" | "objcpp" => "mm",
        "f#" | "fsharp" | "fs" => "f#",
        // A bare `h` is a C header far more often than an Objective-C one; the
        // C grammar parses headers fine, Objective-C owns the `h` extension.
        "h" => "c",
        // Shells.
        "shell" | "sh" | "zsh" => "bash",
        "batch" => "bat",
        // Web: the Sublime JavaScript grammar embeds JSX, and template
        // languages are HTML with embedded tags.
        "js" => "javascript",
        "jsx" | "javascriptreact" => "javascript",
        "ts" => "typescript",
        "hbs" | "handlebars" | "mustache" | "liquid" | "ejs" | "razor" | "cshtml" => "html",
        // No Pug/Jade grammar is bundled; the Ruby Slim grammar is a different
        // language, so those fences stay honest plain text.
        "php-template" => "php",
        "python-repl" | "pycon" => "python",
        // Data and configuration.
        "yml" => "yaml",
        "md" => "markdown",
        "rb" => "ruby",
        "kt" => "kotlin",
        "docker" => "dockerfile",
        "terraform" | "tfvars" => "tf",
        "starlark" => "python",
        // SQL dialects share one grammar.
        "pgsql" | "postgres" | "postgresql" | "plsql" | "mysql" => "sql",
        // Miscellaneous.
        "golang" => "go",
        "scheme" => "scm",
        "assembly" | "assembler" => "asm",
        "fortran" => "f90",
        "delphi" => "pas",
        "regex" | "regexp" => "re",
        "cython" => "pyx",
        "elisp" | "emacs" | "emacs-lisp" => "el",
        "apache" | "apacheconf" => "apache conf",
        "viml" | "nvim" => "vim",
        "caddy" => "caddyfile",
        other => other,
    }
}

fn resolve<'a>(set: &'a SyntaxSet, lang: &str) -> Option<&'a SyntaxReference> {
    let lang = normalize(lang);
    let key = canonical(&lang);
    // `find_syntax_by_token` matches file extensions and lowercase syntax names,
    // which covers the whole bundled set; the fallback is belt and braces.
    set.find_syntax_by_token(key)
        .or_else(|| set.syntaxes().iter().find(|s| s.name.eq_ignore_ascii_case(key)))
}

/// `true` for fence info strings that explicitly ask for no highlighting.
pub fn is_plain_language(lang: &str) -> bool {
    matches!(
        normalize(lang).as_str(),
        "plaintext" | "text" | "txt" | "nohighlight" | "none" | "plain" | "plain text"
    )
}

/// Highlight `code` as `lang`. `lang` is the fence's first info word (lowercase,
/// already trimmed by the caller). Returns `Plain` for an unknown language, an
/// explicit opt-out, an empty fence, or a fence above `MAX_HIGHLIGHT_BYTES`.
pub fn highlight(code: &str, lang: &str) -> Highlighted {
    if code.is_empty() || code.len() > MAX_HIGHLIGHT_BYTES || is_plain_language(lang) {
        return Highlighted::Plain;
    }
    let set = syntaxes();
    let Some(syntax) = resolve(set, lang) else {
        return Highlighted::Plain;
    };
    let mut gen = ClassedHTMLGenerator::new_with_class_style(
        syntax,
        set,
        ClassStyle::SpacedPrefixed { prefix: PREFIX },
    );
    for line in LinesWithEndings::from(code) {
        if gen.parse_html_for_line_which_includes_newline(line).is_err() {
            // A grammar failure must never cost the reader the code.
            return Highlighted::Plain;
        }
    }
    Highlighted::Html(gen.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_languages_are_supported() {
        // Lock in the grammars behind the warm palette: if the bundled syntax
        // set regresses, a language silently drops to plain text (a legibility
        // loss, not a crash), so every common fence token is pinned here.
        let corpus = [
            ("rust", "use std::io;\nfn main() -> Result<()> {\n    let x: u32 = 42; // note\n    println!(\"hi {}\", x);\n    Ok(())\n}\n"),
            ("python", "import os\n\nclass A:\n    def f(self, x=1):\n        return \"s\" + str(x)\n\n# comment\n"),
            ("javascript", "const x = (a) => a + 1;\nfunction foo() { return /re/g; }\n// note\n"),
            ("json", "{\n  \"a\": 1,\n  \"b\": true,\n  \"c\": null\n}\n"),
            ("bash", "#!/bin/bash\nset -e\nfor f in *.md; do echo \"$f\"; done\n"),
            ("css", ".a { color: #fff; margin: 0; }\n"),
            ("html", "<div class=\"x\">text</div>\n"),
            ("c", "int main(void) { return 0; }\n"),
            ("cpp", "#include <vector>\nstd::vector<int> v;\n"),
            ("csharp", "public class A { public int X { get; set; } }\n"),
            ("java", "public class A { public static void main(String[] a) {} }\n"),
            ("go", "package main\nfunc main() { x := 1 }\n"),
            ("sql", "SELECT a, b FROM t WHERE a = 1;\n"),
            ("markdown", "# Title\n\n**bold** `code`\n"),
            ("ini", "[s]\nk = v\n"),
            ("diff", "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n"),
            ("yaml", "a: 1\nb:\n  - x\n"),
            ("typescript", "let x: number = 1;\n"),
            ("xml", "<a b=\"c\">t</a>\n"),
        ];
        for (lang, code) in corpus {
            assert!(
                matches!(highlight(code, lang), Highlighted::Html(_)),
                "{lang} fell back to plain text"
            );
        }
    }

    #[test]
    fn known_language_emits_spans() {
        let out = highlight("fn main() {\n    let x = 1; // hi\n}\n", "rust");
        let Highlighted::Html(html) = out else { panic!("rust must highlight") };
        assert!(html.contains("hl-"), "{html}");
        assert!(html.contains("fn"), "{html}");
        assert!(html.contains("main"), "{html}");
        // No wrapper: the caller owns <pre><code>.
        assert!(!html.starts_with("<pre"), "{html}");
        assert!(!html.contains("<code"), "{html}");
    }

    #[test]
    fn aliases_resolve() {
        for (code, lang) in [
            ("const x = 1;\n", "js"),
            ("let x: number = 1;\n", "ts"),
            ("const el = <div>hi</div>;\n", "jsx"),
            ("echo hi\n", "sh"),
            ("echo hi\n", "shell"),
            ("key: value\n", "yml"),
            ("public class A {}\n", "csharp"),
            ("@interface A : NSObject\n@end\n", "objc"),
            ("package main\nfunc main() {}\n", "golang"),
            ("module Main where\nx = 1\n", "hs"),
            ("fn main() { }\n", "rust,ignore"),
            ("fn main() { }\n", "language-rust"),
            ("fn main() { }\n", "Rust"),
        ] {
            assert!(
                matches!(highlight(code, lang), Highlighted::Html(_)),
                "{lang} fell back to plain text"
            );
        }
    }

    #[test]
    fn info_string_annotations_are_stripped() {
        assert_eq!(normalize("  Rust,ignore"), "rust");
        assert_eq!(normalize("language-Python"), "python");
        assert_eq!(normalize("js {focus}"), "js");
        assert_eq!(normalize("ts;title=x"), "ts");
    }

    #[test]
    fn broad_fence_token_coverage() {
        // Every token here must resolve to a bundled grammar. This is the
        // guard against a "small subset" regression: two-face ships 221
        // grammars, and this pins the spellings a README or LLM actually emits.
        let tokens = [
            // C family
            "c", "h", "cpp", "c++", "cc", "cxx", "csharp", "c#", "cs", "objc",
            "objective-c", "objectivec", "mm", "objective-c++", "d",
            // JVM / CLR / systems
            "java", "kotlin", "kt", "kts", "scala", "groovy", "gradle", "clojure",
            "clj", "fsharp", "f#", "fs", "go", "golang", "rust", "rs", "zig",
            "nim", "crystal", "ada", "pascal", "pas", "delphi", "fortran", "f90",
            "cobol", "dart", "haskell", "hs", "ocaml", "ml", "elm", "purescript",
            "idris", "lean", "odin", "sml", "racket", "scheme", "scm", "lisp",
            // Web
            "javascript", "js", "jsx", "typescript", "ts", "tsx", "json", "html",
            "htm", "xhtml", "xml", "svg", "css", "scss", "sass", "less", "stylus",
            "styl", "vue", "svelte", "graphql", "gql", "handlebars", "hbs",
            "mustache", "liquid", "ejs", "razor", "twig", "jinja",
            "jinja2", "erb", "actionscript", "as", "qml",
            // Scripting
            "python", "py", "python-repl", "ruby", "rb", "perl", "pl", "php",
            "php-template", "lua", "julia", "r", "matlab", "tcl", "awk", "elixir",
            "ex", "erlang", "erl", "coffee", "coffeescript", "vim", "viml",
            "elisp", "emacs", "assembly", "asm", "nasm",
            // Shells
            "bash", "sh", "shell", "zsh", "fish", "batch", "bat", "cmd",
            // Data / config / markup
            "yaml", "yml", "toml", "ini", "properties", "dotenv", "env", "diff",
            "patch", "markdown", "md", "rst", "asciidoc", "adoc", "org", "tex",
            "latex", "bibtex", "bib", "makefile", "make", "cmake", "docker",
            "dockerfile", "terraform", "tf", "hcl", "nix", "jsonnet", "starlark",
            "protobuf", "proto", "regex", "regexp", "sql", "pgsql", "postgresql",
            "mysql", "nginx", "apache", "http", "glsl", "wgsl", "verilog",
            "systemverilog", "vhdl", "solidity", "sol", "typst", "rego", "vyper",
            "gitignore", "gitconfig", "caddy", "puppet",
        ];
        let mut missing = Vec::new();
        for lang in tokens {
            if matches!(highlight("x\n", lang), Highlighted::Plain) {
                missing.push(lang);
            }
        }
        assert!(missing.is_empty(), "unresolved fence tokens: {missing:?}");
    }

    #[test]
    fn aliases_pick_the_right_grammar() {
        // "Something highlighted" is too weak an oracle: an alias can resolve
        // to the wrong language (F# once landed on GLSL because both own `fs`).
        let set = syntaxes();
        for (lang, want) in [
            ("fsharp", "F#"),
            ("f#", "F#"),
            ("fs", "F#"),
            ("csharp", "C#"),
            ("objc", "Objective-C"),
            ("golang", "Go"),
            ("shell", "Bourne Again Shell (bash)"),
            ("yml", "YAML"),
            ("jsx", "JavaScript"),
            ("pgsql", "SQL"),
            ("docker", "Dockerfile"),
            ("terraform", "Terraform"),
            ("h", "C"),
            ("rust", "Rust"),
            ("python", "Python"),
            ("typescript", "TypeScript"),
        ] {
            assert_eq!(
                resolve(set, lang).map(|s| s.name.as_str()),
                Some(want),
                "{lang} resolved to the wrong grammar"
            );
        }
        // No bundled grammar: these must stay honest plain text, not be
        // coloured by an unrelated language.
        for lang in ["pug", "jade", "powershell", "wasm"] {
            assert!(resolve(set, lang).is_none(), "{lang} should not resolve");
        }
    }

    #[test]
    fn unknown_or_opt_out_is_plain() {
        assert!(matches!(highlight("whatever\n", "not-a-language"), Highlighted::Plain));
        assert!(matches!(highlight("whatever\n", "text"), Highlighted::Plain));
        assert!(matches!(highlight("", "rust"), Highlighted::Plain));
    }

    #[test]
    fn oversized_fence_is_plain() {
        let big = "a".repeat(MAX_HIGHLIGHT_BYTES + 1);
        assert!(matches!(highlight(&big, "rust"), Highlighted::Plain));
    }

    #[test]
    fn dangerous_content_cannot_break_out() {
        // Whatever the grammar does, the text is escaped, not pasted through.
        for lang in ["rust", "html", "javascript", "bash"] {
            let src = "x = \"</code></pre><script>alert(1)</script>\"\n";
            let Highlighted::Html(html) = highlight(src, lang) else { continue };
            assert!(!html.contains("<script"), "{lang}: {html}");
            assert!(!html.contains("</code>"), "{lang}: {html}");
            assert!(!html.contains("</pre>"), "{lang}: {html}");
        }
        // And the tags that do appear are only our own span elements.
        let Highlighted::Html(html) = highlight("a < b && c > d\n", "rust") else {
            panic!("rust must highlight")
        };
        assert!(!html.contains("<b"), "{html}");
    }

    #[test]
    fn text_survives_highlighting() {
        // Removing our spans and unescaping must return the original text.
        let src = "fn main() {\n    println!(\"a < b & c\");\n}\n";
        let Highlighted::Html(html) = highlight(src, "rust") else { panic!("must highlight") };
        let mut text = String::new();
        let mut i = 0;
        let b = html.as_bytes();
        while i < b.len() {
            if b[i..].starts_with(b"<span") {
                let end = html[i..].find('>').map(|n| i + n + 1).unwrap_or(b.len());
                i = end;
            } else if b[i..].starts_with(b"</span>") {
                i += 7;
            } else {
                let ch = html[i..].chars().next().unwrap();
                text.push(ch);
                i += ch.len_utf8();
            }
        }
        let text = text
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&");
        assert_eq!(text, src);
    }
}
