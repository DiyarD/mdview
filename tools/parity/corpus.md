# Media stress

Inline math in a sentence: $e^{i\pi} + 1 = 0$, a fraction $\frac{a}{b}$, a sum
$\sum_{i=1}^{n} i^2$, Greek $\alpha\beta\gamma$, and blackboard $\mathbb{R}$.

A paragraph that is only math: $x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}$

## Display math

$$
\int_{-\infty}^{\infty} e^{-x^2}\,dx = \sqrt{\pi}
$$

$$
\begin{pmatrix} a & b \\ c & d \end{pmatrix}
\begin{bmatrix} x \\ y \end{bmatrix}
= \begin{pmatrix} ax + by \\ cx + dy \end{pmatrix}
$$

$$
f(x) = \begin{cases}
  1 & x > 0 \\
  0 & x = 0 \\
  -1 & x < 0
\end{cases}
$$

A display equation inside a paragraph: text before $$x + y = z$$ and text after.

## Math in context

### A heading with $E = mc^2$

- a list item with $\sqrt{2}$
- [ ] a task with $\pi$

| formula | value |
|---|---:|
| $a^2$ | 1 |
| $\int_0^1 x\,dx$ | 0.5 |

> A quote with $\lim_{x \to 0} \frac{\sin x}{x} = 1$.

Math with text: $\text{مرحبا} + \text{日本語} = \text{ok}$.

## Wide display math

A formula wider than the reading column (the WebView scrolls it sideways):

$$
\sum_{k=0}^{n} \binom{n}{k} x^k y^{n-k} + \sum_{k=0}^{n} \binom{n}{k} x^{n-k} y^k = (x+y)^n + (x+y)^n = 2(x+y)^n
$$

## Diagrams

```mermaid
graph LR
  A["Ctrl+Shift+M"] --> B["tray helper"]
  B --> C["mdview.exe"]
  C --> D["Ctrl+V"]
  D --> E["render in Rust"]
  E --> F["enhance in page"]
  F --> G["read"]
```

```mermaid
sequenceDiagram
  participant U as User
  participant A as mdview
  participant S as Store
  U->>A: open notes.md
  A->>S: load annotations
  S-->>A: highlights
  A-->>U: rendered page
```

```mermaid
pie title Where the bytes go
  "renderer" : 45
  "fonts" : 25
  "syntax" : 20
  "glue" : 10
```

A mermaid fence with a broken diagram falls back to its code block:

```mermaid
this is not a diagram
```

## Multilingual media

Arabic math and diagram labels:

```mermaid
graph TD
  A["مرحبا"] --> B["שלום"]
  B --> C["日本語"]
```

$$
\text{速度快} = \frac{\text{距离}}{\text{时间}}
$$

## $$x$$

| h1 | h2 |
|---|---|
| $$ $$ | c |

| h1 | h2 | h3 |
|---|---|---|
| $$ $$ | $$ $$ | c |

| h1 | h2 |
|---|---|
| x | $$ $$ |

| h1 | h2 |
|---|---|
| a $$ $$ | c |

![a $$x$$ b](pixel.png)

final breaks<br><br>

