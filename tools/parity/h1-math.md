# H $x$

This fixture pins the heading inline-math line box: KaTeX's `.base` is an
inline-block whose height is the line box of KaTeX's own fonts, while RaTeX's
inline box is the formula's glyph extent. The surrounding text keeps the
document's total height within the tool's overall bound so the pinned block is
what the comparison measures.

A paragraph with **bold**, *emphasis*, `code`, a [link](https://example.com)
and enough words to wrap onto a second line at the default reading width, so
the plain text layout is exercised as well.

- a list item
- another list item
- a third one

> A quote with its own line height.

| h | h2 |
|---|---|
| a | b |
| c | d |

```rust
fn main() {
    println!("hello");
}
```
