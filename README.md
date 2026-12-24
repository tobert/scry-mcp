<p align="center">
  <img src="images/banner.png" alt="scry — computational scrying glass" width="800">
</p>

scry gives a model a whiteboard. It draws by writing a little Python that
produces SVG, sees the rendered PNG in the tool result, and revises. You can
watch the boards in a live web gallery.

Python is there because drawing with code works well: loops, math and named
helpers beat typing coordinates. Variables persist between calls, so a board is
also a scratch space where a model can compute something and then draw it. When
a sketch needs charts or real math, *loadouts* add matplotlib or the scientific
stack.

<img src="images/example-dataviz.png" alt="A bar chart drawn on a scry whiteboard" width="800">

## Install

You need Linux, Rust 1.89 or newer, Python 3 with its development headers
(`sudo apt install python3-dev` on Debian and Ubuntu), and nothing else:
DejaVu Sans and Sans Mono are built in. Install more fonts if you want to use them by
name, or need scripts DejaVu lacks, such as Japanese.

```sh
cargo install --git https://github.com/tobert/scry-mcp
```

The 0.1.0 release on crates.io is older than this README: it has no `stdio` or
`serve` verb and only the whiteboard tools. Install from git until the next
release.

Add it to Claude Code:

```sh
claude mcp add -s user scry -- scry-mcp stdio --gallery tcp:127.0.0.1:3333
```

Or to any client that takes an MCP JSON config:

```json
{
  "mcpServers": {
    "scry": {
      "command": "scry-mcp",
      "args": ["stdio", "--gallery", "tcp:127.0.0.1:3333"]
    }
  }
}
```

**Upgrading from 0.1.0:** add `stdio` as the first argument, and replace
`--address`/`--port` with `--gallery tcp:HOST:PORT`. `--output-dir` is gone; use
`--state-dir PATH`, which keeps every version.

## Use it

Ask for a picture:

> Sketch how a request moves through our three services on the whiteboard.

> Use scry's plot loadout to chart the first 20 Fibonacci numbers on a log scale.

The model calls `whiteboard_write` with code like this:

```python
parts = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}">']
for i in range(10):
    parts.append(f'<circle cx="{60 + i * 70}" cy="300" r="28" fill="hsl({i * 36},70%,60%)"/>')
parts.append("</svg>")
svg("".join(parts))
```

The board appears in the tool result and at <http://localhost:3333/gallery/>,
which refreshes itself as boards change.

## Tools

| Tool | What it does |
|---|---|
| `whiteboard_write` `{name, code, width?, height?, alt?}` | Run Python that calls `svg(markup)`, and publish the result on board `name`. `WIDTH` and `HEIGHT` are 800x600 unless given; the board takes the SVG's own size. |
| `whiteboard_view` `{name, version?, source?}` | Look at a board without running anything: its image and details, an older version if asked, and with `source` the Python that drew it. |
| `whiteboard_list` | One line per board, most recently updated first. |
| `whiteboard_delete` `{name}` | Hide a board from the list and gallery. With an archive its versions and permalinks are kept, and drawing on the name brings it back; without one its images are lost. |
| `scry_cell` `{notebook, code, loadout?, timeout_s?, restart?}` | Run a cell, Jupyter-style: the last expression is shown, `display(obj)` shows rich output, and `svg(markup)` publishes the notebook's board. Returns structured content too. |
| `notebook_close` `{notebook}` | Stop a notebook's Python worker and free its slot. Its board and archive stay. |

A board and a notebook with the same name share one Python namespace, so a model
can compute with `scry_cell` and draw with `whiteboard_write`.

Only `svg()` publishes to a board. A matplotlib figure comes back as an image in
the tool result, and doesn't appear in the gallery.

## Loadouts

A new notebook starts with a named set of preloaded modules:

| Loadout | For | Preloaded |
|---|---|---|
| `svg` (default) | Drawing | Standard library: `math`, `random`, `colorsys`, `itertools` and others |
| `plot` | Charts | `np`, `matplotlib`, `plt`; open figures are shown after each cell |
| `science` | Computing | `np`, `scipy`, `sp` (sympy), `nx` (networkx), `pd` (pandas) |
| `open` | Anything | Unrestricted Python; only with `--no-sandbox` |

`plot` and `science` use the packages installed for the Python scry was built
against. If they are missing, scry still starts and lists the loadout as
unavailable, with the reason. You can also
[write your own](docs/notebooks.md#writing-your-own-loadout).

## Before you rely on it

- **The sandbox prevents mistakes, not attacks.** It is on by default, limits
  imports and disables `open()`, `exec()` and similar. Python still runs as your
  user. For isolation, [run scry in a container](docs/containers.md); a
  `Containerfile` is included.
- **`stdio` keeps nothing unless you ask.** Pass `--state-dir PATH` to archive
  every cell and board version. `serve` archives by default. Boards come back
  after a restart; Python variables don't.
- **A cell gets 30 seconds** by default (`--exec-timeout`), and scry runs at most
  16 notebooks at once (`--max-workers`).

## Sharing one scry between agents

`scry-mcp serve` listens on a Unix socket, by default
`$XDG_RUNTIME_DIR/scry/mcp.sock`. Every client of that socket shares the same
boards and Python state, so keep secrets off it. To keep work apart, run another
`serve` on another socket. There is no TCP listener for MCP, by design; see
[why](docs/serving.md#why-there-is-no-tcp-listener-for-mcp).

The gallery can be shared with other people on your tailnet, including permanent
links to archived versions: see
[Sharing the gallery over Tailscale](docs/gallery.md#sharing-the-gallery-over-tailscale).

## How it fits together

<img src="images/example-architecture.png" alt="An MCP client connects to the scry server over stdio or a Unix socket. The server sends code to one Python worker process per notebook, renders the SVG they return, writes to an optional archive, and feeds a read-only gallery that browsers open." width="800">

## More

- [Notebooks, loadouts and the `scry_cell` tool](docs/notebooks.md): display rules,
  result format, sandbox, timeouts, writing a loadout
- [Containers](docs/containers.md): the image, a Podman service, what cells can
  reach
- [Serving](docs/serving.md): every flag, socket safety, protocol versions,
  shutdown
- [Gallery](docs/gallery.md): hardening, permalinks, Tailscale
- [Archive](docs/archive.md): layout, durability, pruning
- [Porting beyond Linux](docs/porting.md)
- [AGENTS.md](AGENTS.md): for people and agents changing scry

## Examples

Claude drew these with the `whiteboard_write` tool (then named `whiteboard`).

<img src="images/example-generative.png" alt="A golden-ratio spirograph" width="800">

<img src="images/example-gameoflife.png" alt="Generations of Conway's Game of Life" width="800">

## License

MIT. The embedded DejaVu fonts have their own permissive license, in
[fonts/LICENSE](fonts/LICENSE).
