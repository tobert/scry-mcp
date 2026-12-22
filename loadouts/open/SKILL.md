---
name: open
description: Unrestricted Python with the server's user privileges - any installed module, files, network and subprocesses. Only offered when scry runs with --no-sandbox.
---

# open: unrestricted Python

Use this loadout when a task needs the machine: reading and writing files,
running programs (`subprocess`, `ffmpeg`), network access, or packages no
other loadout preloads. It runs with the full privileges of the user who
started scry, so treat it like a shell.

This loadout is refused when scry runs with the sandbox on; the operator
must start scry with `--no-sandbox` to offer it.

## Preloaded

`os`, `sys`, `math`, `json`, `re`, `pathlib`, `subprocess`. Anything
installed can be imported.

## How to use it

- A bare expression on the last line is displayed; `display(obj)` shows
  rich output (anything with `_repr_png_`, `_repr_svg_`,
  `_repr_markdown_`, ...); `svg(markup)` publishes the notebook's board.
- Subprocesses a cell starts are killed with the notebook's worker if a
  cell is interrupted and doesn't stop, but processes that start their own
  session (daemons) survive it. Don't leave things running.
- Notebooks may be shared with other clients of this scry instance, and
  every cell is archived. Don't put secrets in code or output.

## Pattern

```python
out = subprocess.run(["uname", "-sr"], capture_output=True, text=True, check=True)
out.stdout.strip()
```

Examples: `examples/environment.py`.
