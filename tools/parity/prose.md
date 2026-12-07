# Heading one

## Heading two

### Heading three

#### Heading four

##### Heading five

###### Heading six

A paragraph with **strong**, *emphasis*, ***both***, `inline code`, ~~struck~~,
H~2~O, x^2^, [a link](https://example.com), [a titled link](https://example.com "the title"),
<https://example.com/auto>, <mail@example.com>, [a reference][ref], and a
footnote reference.[^note]

A soft
break and a hard break  
after it.

[ref]: https://example.com/reference

## Quoting

> A quote with **bold**, a [link](https://example.com) and `code`.
>
> > A nested quote.
>
> - a list inside a quote
> - second item

> [!NOTE]
> A note alert.

> [!TIP]
> A tip alert.

> [!IMPORTANT]
> An important alert.

> [!WARNING]
> A warning alert.

> [!CAUTION]
> A caution alert.

## Lists

- tight one
- tight two
  - nested a
  - nested b
    1. deep ordered
    2. second
- tight three

- loose one

  a second paragraph of item one

- loose two

1. ordered one
2. ordered two
4. ordered four

3. an ordered list starting at three
4. second item

- [x] a done task
- [ ] an open task

## Tables

| left | center | right |
|:-----|:------:|------:|
| a    | b      | 1     |
| `code` | **bold** | 1,234 |
| عربي | 日本語 | 42 |

## Code

```rust
// Rust: highlighted.
fn main() {
    let greeting = "مرحبا";
    println!("{greeting}");
}
```

```python
def bell(x, mu=0.0, sigma=1.0):
    """Unnormalised density."""
    return exp(-0.5 * ((x - mu) / sigma) ** 2)
```

```json
{"name": "mdview", "scripts": ["日本語", "العربية"], "n": 1}
```

```not-a-real-language
plain text in an unknown fence
with a second line
```

```
no language at all
```

    indented code block
    second line

## Raw HTML

<div class="raw">A raw block element.</div>

<details>
<summary>A summary</summary>

Detail body with **markdown** inside.

</details>

Inline <kbd>Ctrl</kbd>+<kbd>V</kbd>, a forced<br>break, an <a href="https://example.com">anchor</a>
and an <img src="assets/testpattern.png" alt="inline html image" width="40">.

## Media

![A generated test pattern](assets/testpattern.png)

![An animated loop](assets/render-loop.gif "a title")

## Languages

Arabic (RTL): مرحبا بالعالم، هذه فقرة عربية طويلة بعض الشيء حتى تلتف على أكثر من سطر واحد في العمود.

Hebrew (RTL): שלום עולם, זו פסקה בעברית שנועדה להישבר לכמה שורות כדי לבדוק את כיוון הטקסט.

Kurdish (Sorani): سڵاو جیهان، ئەمە دەقێکی کوردییە بە نووسینی عەرەبی کە دەبێت بە دروستی بە ئاراستەی ڕاست بۆ چەپ دەربکەوێت.

Persian: سلام دنیا، این یک متن فارسی است که باید درست نمایش داده شود.

Mixed bidi: English then العربية ثم עברית then 123 and (parentheses) end.

Japanese: 日本語のテキストはここにあります。ひらがな、カタカナ、漢字が混ざっています。

Chinese: 中文文本在这里，包含标点符号：，。！？以及全角字符。

Korean: 한국어 텍스트입니다. 한글 자모가 결합되어 음절을 만듭니다.

Thai (no spaces between words): ภาษาไทยไม่มีช่องว่างระหว่างคำดังนั้นการตัดบรรทัดต้องอาศัยการแบ่งคำที่ถูกต้อง

Devanagari: नमस्ते दुनिया, यह देवनागरी में लिखा गया पाठ है जिसमें मात्राएँ जुड़ती हैं।

Tamil: வணக்கம் உலகம், இது தமிழில் எழுதப்பட்ட உரை.

Khmer: សួស្តី​ពិភពលោក នេះជាអត្ថបទខ្មែរ។

Combining marks: שָׁלוֹם (niqqud), नमस्ते (matras), and the ZWJ family 👨‍👩‍👧‍👦.

Emoji: 😀 🎉 👨‍👩‍👧‍👦 🇯🇵 👍🏽 1️⃣ ❤️‍🔥

Symbols: → ← ↔ ⇒ ∀∃∈∑∏√∞ ≠≤≥ ⌘⇧⌥ ⑀ ┌─┐ │ └─┘

Zero width: the joiner in 👩‍💻 and the flag's regional indicators 🇯🇵.

Long unbreakable: https://example.com/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

RTL list:

- عنصر أول
- عنصر ثاني

RTL table:

| اسم | قيمة |
|---|---|
| الأول | ١ |
| الثاني | ٢ |

## The end

---

[^note]: A footnote with **bold**, a second paragraph.

    And a second paragraph inside the footnote.
