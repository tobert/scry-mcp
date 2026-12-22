---
name: science
description: Numerical and symbolic work with numpy, scipy, sympy, networkx and pandas preloaded. Sympy results display as LaTeX, DataFrames as tables. No plotting; use the plot loadout for charts.
---

# science: numbers, symbols, graphs and tables

Use this loadout to compute: linear algebra, statistics, optimization and
integration (numpy, scipy), exact algebra and calculus (sympy), graph
algorithms (networkx) and tabular data (pandas).

## Preloaded

`np` (numpy), `scipy`, `sp` (sympy), `nx` (networkx), `pd` (pandas).
Import scipy's subpackages as you need them: `import scipy.optimize`,
`from scipy import stats`. With the sandbox on, `import` accepts these
packages plus `math`, `cmath`, `random`, `statistics`, `fractions`,
`decimal`, `json`, `re`, `itertools`, `functools`, `collections`,
`datetime`, `io`, `string`, `textwrap`, `dataclasses`, `operator`.

## How results are shown

- A bare expression on the last line is displayed. A sympy expression
  shows as LaTeX (`text/latex`) plus its plain form; a DataFrame shows as
  plain text (its HTML form is archived, not shown); numpy arrays as
  their repr.
- `display(a, b, c)` shows several values from one cell.
- `print` goes to stdout as usual.
- Put `;` at the end of the last line to show nothing.
- Variables persist between calls, so build a model or load a table once
  and explore it over several cells.

## Patterns

```python
x = sp.symbols("x")
sp.integrate(sp.sin(x) ** 2, (x, 0, sp.pi))      # shown as LaTeX: \frac{\pi}{2}
```

```python
from scipy import optimize
optimize.minimize_scalar(lambda t: (t - 3) ** 2 + 1).x
```

```python
G = nx.karate_club_graph()
nx.shortest_path(G, 0, 33)
```

Examples: `examples/fit_and_table.py`, `examples/graph_paths.py` and
`examples/symbolic_calculus.py`.
