---
name: plot
description: Charts with matplotlib (Agg backend) and numpy. Figures a cell creates are shown automatically as images after the cell, like Jupyter's inline backend, and archived as SVG and PNG.
---

# plot: matplotlib charts

Use this loadout for line, bar, scatter and histogram charts, heatmaps,
subplot grids, and anything else matplotlib draws. Every figure a cell
leaves open is shown to you as a PNG when the cell ends (and saved as
SVG and PNG if scry has an archive), then closed, so the next cell starts with no open figures.

## Preloaded

`np` (numpy), `matplotlib`, `plt` (matplotlib.pyplot, Agg backend). With
the sandbox on, `import` accepts these plus `io`, `math`, `random`,
`statistics`, `json`, `re`, `itertools`, `functools`, `collections`,
`datetime`, `decimal`, `fractions`, `colorsys`, `string`, `textwrap`,
`dataclasses`.

## How to use it

- Make a figure and draw: `fig, ax = plt.subplots(figsize=(6, 4))`, then
  `ax.plot(...)`. You don't need `plt.show()`; open figures are displayed
  when the cell ends. `plt.show()` works too: it displays open figures
  right away and closes them.
- `display(fig)` shows a figure mid-cell; it isn't shown a second time
  at the end of the cell.
- End the last line with `;` (e.g. `ax.plot(x, y);`) to hide the
  `[<Line2D ...>]` value that the last expression would otherwise show.
- Keep figures modest (`figsize` up to about 12x8 at the default 100 dpi).
  Big images are downscaled for the inline result; the archive keeps the
  originals.
- `fig.savefig(path)` writes a real file on the server's machine, with the
  sandbox on or off. You rarely need it: figures are shown anyway.
- Variables persist between calls, so load or compute data once and
  re-plot it in later cells.
- `svg(markup)` still publishes hand-written SVG as the notebook's board.

## Pattern

```python
x = np.linspace(0, 2 * np.pi, 200)
fig, ax = plt.subplots(figsize=(6, 3))
ax.plot(x, np.sin(x), label="sin")
ax.plot(x, np.cos(x), label="cos")
ax.set_title("Two waves")
ax.legend();
```

Examples: `examples/two_waves.py` (lines) and `examples/histogram_grid.py`
(subplots).
