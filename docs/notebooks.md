# Notebooks, loadouts and the scry_cell tool

Each notebook (every board is one) is a persistent Python
namespace running in **its own worker process** (`scry-mcp worker`, an
internal verb the server spawns). The server process itself never starts
Python; it renders SVG, archives, and serves the gallery. Workers are
isolated from each other, so one notebook's imports, crashes, or runaway
loops can't affect another, and notebooks run in parallel. Calls to the same
notebook run one at a time, in the order they arrive, from every client of
the server: each call creates (if needed), runs, renders and publishes
before the next starts, so a board always shows the latest cell's image and
its history is in execution order.

Rendering runs off the async threads. resvg has no complexity budget of its
own: the 8192 px cap bounds the canvas, not the work, so a pathological SVG
(huge path counts, deep filter chains) can still take a long time to render
and holds up later calls to that board meanwhile.

Output written to stdout or stderr, by Python, C extensions, or
subprocesses, is returned with the result (up to 1 MiB per stream; the rest
is counted and reported as truncated). Standard input is `/dev/null`.
Every namespace has `display`, `svg` and `scry` (see below); `whiteboard_write`
cells also get `WIDTH` and `HEIGHT` (from the call, default 800x600). A board
takes its SVG's own size.

## Loadouts

A loadout is a named module set a notebook starts with: what is imported
before the first cell, what else may be imported under the sandbox, and an
optional prelude. A notebook is bound to its loadout when it is created;
naming a different loadout later is an error (never a silent switch), unless
the call also passes `restart: true`, which starts the notebook over on the
new loadout. The cell log records each cell's loadout.

Built in:

| Loadout | Preloaded | Notes |
|---|---|---|
| `svg` (default) | `math`, `random`, `json`, `re`, `textwrap`, `itertools`, `functools`, `collections`, `colorsys`, `hashlib`, `string`, `dataclasses` | the classic whiteboard environment |
| `plot` | `np` (numpy), `matplotlib`, `plt` (pyplot, Agg backend) | open figures are displayed (SVG + PNG) and closed after every cell, like Jupyter's inline backend |
| `science` | `np`, `scipy`, `sp` (sympy), `nx` (networkx), `pd` (pandas) | sympy shows LaTeX, DataFrames show tables |
| `open` | `os`, `sys`, `math`, `json`, `re`, `pathlib`, `subprocess` | `imports = "open"`: refused unless scry runs with `--no-sandbox` |

Each has a `SKILL.md` written for models and runnable `examples/`
([loadouts/](../loadouts/)); the tests run every example.

**Availability.** At startup scry starts one worker per loadout, in
parallel, runs its preload and prelude, and stops it. A loadout whose
modules don't import (or whose prelude fails) stays listed, marked
UNAVAILABLE with the error in the server instructions, and marked in the
`scry_cell` tool's `loadout` parameter; using it is an error that repeats the reason. The `loadout`
parameter's schema lists only the loadouts usable here. An unknown or
unavailable `--default-loadout` stops startup. Probing costs one worker
start per loadout at startup (on our machine, in parallel: about 25 ms for
`svg`, 215 ms for `plot`, 300 ms for `science`), and in exchange a model is
never offered a loadout that can't start. A loadout that breaks after
startup (a package uninstalled) fails at notebook creation with Python's
error.

**Sandbox.** With the sandbox on, a loadout's import allowlist is its
`allow` list plus the top-level packages of its `preload`, and the
restricted builtins stay restricted (in the prelude too). A loadout with
`imports = "open"` is refused under the sandbox ("start scry with
--no-sandbox"). With `--no-sandbox`, every loadout is unrestricted Python;
the loadout only decides what is preloaded.

### Writing your own loadout

Loadouts are directories in `$XDG_CONFIG_HOME/scry/loadouts/` (default
`~/.config/scry/loadouts/`) and in each `--loadouts DIR`. Later sources
replace earlier loadouts of the same name, built-ins included; scry logs
each replacement. The format is also a valid
[Agent Skill](https://agentskills.io/specification), and scry serves each one that
can run as `skill://scry/<name>/SKILL.md` with its examples, as an MCP skill and as
plain resources. `resources/list` lists only the guides, so name your examples in
them.

```
mystack/
  SKILL.md        YAML front matter (name, description) + docs for the model
  loadout.toml
  prelude.py      optional: runs in the namespace before the first cell
  examples/*.py   optional: runnable examples
```

`SKILL.md` front matter follows the Agent Skills rules: `name` is 1-64
characters of `a-z`, `0-9` and `-` (no leading, trailing or double `-`) and
must equal the directory name; `description` (1-1024 characters) says what
the loadout is for; its first sentence appears in the loadout list. Optional
fields: `license`, `compatibility`, `metadata`, `allowed-tools`. The body is
documentation for the model: what's preloaded, idioms, pitfalls.

```toml
# loadout.toml
preload = ["numpy as np", "shapely", "shapely.geometry as geo"]  # import X / import X as Y
imports = "allowlist"          # or "open" (refused under the sandbox)
allow = ["math", "itertools"]  # more top-level modules cells may import
prelude = "prelude.py"         # optional
[env]                          # optional: set in the worker's environment
SOME_VAR = "value"
[rlimits]                      # optional
address_space_mib = 4096       # RLIMIT_AS
cpu_seconds = 600              # RLIMIT_CPU: total CPU for the worker's life
```

Validation is strict: an unknown key, a malformed preload, a duplicate
binding, a preload that binds a dunder name (`builtins as __builtins__` would
replace the sandboxed builtins), a missing prelude, a bad name, or a
`SKILL.md` without front matter stops startup with an error naming the file.
The executor refuses dunder bindings in any notebook spec too, and under the
sandbox a worker whose preload or prelude replaced `__builtins__` refuses to
start (the loadout is listed unavailable). A loadout directory with
neither file is an error too; stray non-directories are skipped with a
warning.

## Boards

Four tools work on boards.

- `whiteboard_write {name, code, width?, height?, alt?}` is a cell on notebook
  `name` whose `svg()` output becomes the board.
- `whiteboard_view {name, version?, source?}` returns a board's image, version,
  size, alt text, update time and links. It runs nothing, starts no worker and
  doesn't wait for a running cell. An older `version` comes from memory, or
  from the archive. `source: true` adds the Python of the cell that drew that
  version (from the cell log after a restart, or says why it can't). A cell may
  rely on names that earlier cells defined.
- `whiteboard_list` gives one line of text per board, most recently updated
  first, without images.
- `whiteboard_delete {name}` removes a board from the list, the gallery index
  and its live page. It waits for a running cell on the notebook, and leaves
  the worker and its Python state alone. With an archive, every version and
  permalink is kept and stays viewable by number (see
  [archive.md](archive.md)); without one the images are gone. Writing to the
  name again continues from the next version number.

## The scry_cell tool

A `scry_cell` call runs `code` in notebook `notebook` (created on first use,
on `loadout` or the default). Like a Jupyter cell, if the last statement is
an expression its value is displayed (and stored in `_`); end it with `;` to
hide it. `None` is not displayed. `timeout_s` (1-3600) replaces
`--exec-timeout` for this cell. `restart: true` stops the notebook's worker
first and runs the cell in a fresh namespace (the archive is kept, and the
result says the namespace is new and why).

This tool used to be called `python`. A call by that name still works, but it
is no longer listed: in a shell that offers MCP tools as commands, `python`
runs the host's interpreter instead.

**Display protocol.** `display(*objs)` shows objects in order. Each object
is rendered through, in order:

1. a formatter registered for its type (`scry.register_formatter(type, fn)`,
   where `fn(obj)` returns `{mime: data}`),
2. `_repr_mimebundle_()`,
3. the IPython repr methods: `_repr_svg_` (image/svg+xml), `_repr_png_`
   (image/png, bytes or base64), `_repr_jpeg_` (image/jpeg),
   `_repr_markdown_`, `_repr_latex_`, `_repr_json_`, `_repr_html_`,
4. `repr()` as text/plain, always.

So sympy, pandas, PIL images and most rich objects work as-is. A repr
method that raises is skipped with a notice in the result. SVG outputs are
checked as well-formed XML and rendered to PNG by the server; PNG and JPEG
pass through untouched. Text is shown by preference Markdown, LaTeX (as
source), JSON, then plain text. HTML is archived and listed but never
shown or rendered. MIME types outside that list are dropped with a
notice. `svg(markup)` publishes the notebook's board
(named after the notebook, sized to the SVG's own width and height).

**Guides.** `scry.guide()` returns the guide of the notebook's
loadout (the body of its `SKILL.md`) as Markdown, and `scry.guide("plot")` another's. Each ends with the calls
that show its examples and the other guides, if any. `SKILL.md` and each example
can be at most 256 KiB. It works in every client, including
those that show models neither the server's instructions nor its skills.

**Measuring.** Every notebook has `scry.measure(text, size=16,
font="sans-serif", weight="normal")`, which returns `(width, height, ascent)` as
scry will draw it, and `scry.inspect(markup)`, which lists each drawn element
with its box on the canvas. Both use the renderer's own layout, in the notebook's
worker. Boxes leave out strokes and aren't cut by clip paths. The `svg` loadout's guide shows how to use them.

**Fit check.** A drawing's result notes text that runs past the canvas by more
than 2px or is outside it, sticks out of the box, ellipse or diamond it is on, or
overlaps other text, up to five notes and a count. Slanted text is only checked
against the canvas, and clipped or masked text not at all. Doubtful cases get no
note. Beyond the canvas check, only the first 2,000 labels and 5,000 shapes are
compared. Notes never stop a drawing from being published.

**SVG rules.** A DOCTYPE is fine, but SVG that declares XML entities is refused,
embedded SVG images included, because expanding them can exhaust memory. Embedded
gzipped SVG is refused too. A cell that raises an error doesn't publish its board.
SVG source is never repeated in `structuredContent`. DejaVu Sans and DejaVu Sans
Mono (regular and bold) are built in and serve as `sans-serif`, `monospace` and
the default. System fonts can be used by name, stand in for `serif`, and supply
characters DejaVu lacks, such as Japanese, in the nearest weight installed. A named font that isn't installed is
replaced: Arial, Helvetica, Times and Courier by a font of the same widths
(Liberation, for example) if present, other names by their kind, and anything
unrecognized by sans-serif. The result says so. If the `font-family` list has a
generic family, that decides instead, without a note; a same-width font of that
kind is still preferred. Characters no font has are reported too.

**Loadout hooks.** A loadout's prelude can define `__scry_post_cell__()` in
the namespace; it runs after every cell that wasn't interrupted (errors in
it become notices). The `plot` loadout uses it to display and close open
figures. `scry.displayed(obj)` tells whether an object was already shown in
this cell, and `scry.notice(text)` adds a notice to the result.

**Inline images.** Every image is archived at full size, but a result
carries at most 8 images, at most 5 MiB each (kaijutsu's per-image limit)
and 12 MiB in all (the board image first). An image over 5 MiB is
downscaled to fit; images beyond the count or total are left out. Either
way the output gets a note saying what happened and where the full image is
archived (or that there is no archive). `whiteboard_view`'s image fits the
same budget. At most 100 displayed objects per cell are
kept (each may carry several MIME types), and text over 64 KiB is cut in the
result (whole in the archive). Notices are bounded too: at most 100 per cell,
each cut to 64 KiB and 1 MiB in all, with one more saying what was dropped.

**Result.** Text content (cell id, loadout, notices, stdout, stderr, each
output, the board, the error last) and image content, plus
`structuredContent` matching the `outputSchema` declared on the tool:

```
{ cell: {id, notebook, n, status, loadout}, new_namespace,
  stdout, stderr, truncated: {stdout_bytes, stderr_bytes},
  result?,            # text of the last expression's value
  outputs: [{index, kind, mime, text?, bytes, archive_path?, width?, height?,
             rendered, inline, note?}],
  board?: {name, version, width, height, svg_path?, png_path?, gallery?, permalink?,
           inline, note?},
  error?, notices: [...], duration_ms }
```

An output's `index` numbers what the cell displayed (1, 2, ...); one
object can appear as several MIME types under the same index. An SVG's
rendering is `rendered: true`.

## Sandbox

The sandbox is **on by default** and **advisory**: it prevents mistakes, not
attacks. Python always runs with the server's user privileges; use a VM or
container for real isolation.

- **On** (default): `import` accepts only the notebook's loadout allowlist
  (for `svg`: `import math` and `from collections import Counter` work;
  `import os` fails with an `ImportError` naming the allowlist). `open`, `exec`, `eval`, `compile`, `input`
  and `breakpoint` raise `PermissionError`. The import check applies only to the
  notebook's own code, so libraries keep importing what they need internally,
  and allowed libraries can still write files and reach the network (numpy
  and pandas file and URL I/O, for example).
- **Off** (`--no-sandbox`): normal Python in every loadout. Any installed
  module can be imported, and files, network, and subprocesses are
  available.

Either way the `scry_cell` and `whiteboard_write` tools are annotated
`destructiveHint` and `openWorldHint`: the sandbox doesn't stop a cell from
changing files or contacting other systems.

The server instructions state which mode is active, so models aren't told
something untrue.

## Timeouts, interrupts, and restarts

A cell that runs longer than `--exec-timeout` seconds (default 30) gets SIGINT,
which raises `KeyboardInterrupt`. The board survives with its state. A cell that
ignores the interrupt for 3 more seconds has its worker's whole process group
(including subprocesses it started) killed. That board's Python state is lost.
The next call to it starts a fresh interpreter, and its result says plainly that
the board was restarted (and, with an archive, where its earlier cells are). The same applies if a worker crashes, even while idle
between calls. The board's last rendered image is kept either way. When a client
cancels a call, that call's cell gets the same treatment: it is skipped if it was
still queued, and otherwise interrupted, then killed if it ignores the interrupt.
A call cancelled while its board's worker is still starting doesn't run; the
worker finishes starting and the next call uses it. (A replacement for a dead
worker, started for the cancelled call, is given up instead; the next call
starts another and says why the first one died.) A cancelled cell is
logged once it has been skipped, interrupted or killed, and a call that is
dropped (its client went away) is treated as cancelled. If the namespace
changed during a call whose result was never returned (a cancelled cell
started a new one, or ran in a replacement for a dead worker, or the call was
cancelled or dropped after its cell ran), the next result still says so, and since which cell; an interrupted cell keeps what it
did, so that namespace isn't called empty.

An interrupted cell's result says an interrupt was requested and whether the
cell stopped (with its traceback) or caught the interrupt and returned. Either
way its `svg()` output is discarded and the board keeps its Python state.

The default of 30 s keeps the deadline plus the grace period under the common
60 s client request timeout. That way the model gets scry's explanation rather
than a bare client timeout while the cell keeps spinning.
