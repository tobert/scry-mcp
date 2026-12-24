---
name: svg
description: Draw with code. Python's standard library (math, random, colorsys, itertools, ...) preloaded for generating SVG by hand and publishing it as a board with svg(). The default loadout, and the one whiteboard_write uses.
---

# svg: hand-written SVG from Python

Use this loadout to draw diagrams, generative art, charts you lay out
yourself, icons and anything else you can describe as SVG markup. You write
Python that builds an SVG string and call `svg(markup)`; scry checks that it
is well-formed XML, renders it to PNG, and publishes it as the notebook's
board (shown to you as an image, and in the gallery if there is one).

## Quick start

1. Draw: call `whiteboard_write` with a distinctive `name`, an `alt` text and
   this as `code`:

   ```python
   svg(f'''<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}">
     <rect width="100%" height="100%" fill="#fff"/>
     <circle cx="{WIDTH / 2}" cy="{HEIGHT / 2}" r="80" fill="#48c"/>
   </svg>''')
   ```

2. Look at the PNG that comes back, with any notes about text that doesn't fit.
3. Revise: write to the same `name`. Variables from earlier calls are still there.
4. Look back: `whiteboard_view` with `version: 1` shows the first drawing.
5. Finish: `notebook_close` frees the Python worker and keeps the board. Close
   only notebooks you started.

If the tool descriptions say this instance is shared, others see and can change
everything here, so keep secrets out.

## Preloaded

`math`, `random`, `json`, `re`, `textwrap`, `itertools`, `functools`,
`collections`, `colorsys`, `hashlib`, `string`, `dataclasses`. With the
sandbox on, these are also the only modules `import` accepts.

## How to use it

- `svg(markup)` publishes the board. Call it once per cell, at the end;
  the last call wins. A cell that doesn't call it, or that raises
  an error, leaves the board as it was.
- Set `width` and `height` on the root `<svg>` element and include
  `xmlns="http://www.w3.org/2000/svg"`. Through the `whiteboard_write` tool,
  `WIDTH` and `HEIGHT` hold the size asked for; use them
  for the root element, since the board takes the SVG's own size.
- Escape text you put in markup: `&` must be `&amp;`, `<` must be `&lt;`.
  `--` is not allowed inside `<!-- comments -->`. Malformed XML is
  rejected with the parser's line and column.
- `whiteboard_view` with `source: true` returns the code that drew a board, so
  you can pick a drawing up after a restart. `whiteboard_list` lists boards; `whiteboard_delete` removes one.
- Variables persist between calls to the same notebook, so build helpers
  once (a palette, a `rect()` function) and reuse them.
- `display(obj)` and a bare expression on the last line show values as
  text, which is handy for checking coordinates before drawing.
- DejaVu Sans and DejaVu Sans Mono are built in, and installed fonts work by
  name; generic families (`sans-serif`, `monospace`) are the safe choice. End a list
  with one (`Menlo, monospace`) to choose the fallback; otherwise, if a named
  font isn't installed, scry draws with a similar one and says so in the result.

## Make text fit

`scry.measure(text, size=16, font="sans-serif", weight="normal")` gives the
`(width, height, ascent)` text will have when drawn. Size boxes from it
instead of guessing:

```python
w, h, ascent = scry.measure("whiteboard_write", 16)
box = f'<rect x="{x}" y="{y}" width="{w + 24}" height="{h + 16}" rx="8" fill="#eef"/>'
label = f'<text x="{x + 12}" y="{y + 8 + ascent}" font-size="16" font-family="sans-serif">whiteboard_write</text>'
```

- Put the same `font-size`, `font-family` and `font-weight` in the markup.
  Without a `font-size`, SVG text is 12px.
- `y` on `<text>` is the baseline, not the top: `top + ascent`.
- `"\n"` in the text measures several lines, 1.2 font sizes apart. SVG itself
  ignores newlines, so draw each line as its own `<text>`, or as a `<tspan>`
  with `x` and `dy="1.2em"`.

`scry.inspect(markup)` lists what the markup draws, in order, each with its box
on the canvas after transforms: `{"kind": "shape", "id": "b", "x": 10, "y": 20,
"width": 80, "height": 40}`. `kind` is `text` (with its `text`), `shape`,
`image`, or `group` (only groups with an `id`). Use it to place something next
to a path, a rotated label or a `<use>`.

Every published drawing is also checked. The result notes text that runs past
the canvas, sticks out of the shape it is on, or overlaps other text. Fix those
and draw again.

## Patterns

Build the markup as a list of strings and join it:

```python
parts = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}">']
parts.append('<rect width="100%" height="100%" fill="#111"/>')
for i in range(10):
    parts.append(f'<circle cx="{40 + i * 50}" cy="100" r="20" fill="hsl({i * 36},70%,60%)"/>')
parts.append('</svg>')
svg("".join(parts))
```

Examples: `examples/labelled_boxes.py` (a diagram whose boxes are sized to their
labels) and `examples/seeded_pattern.py` (a generative pattern).
