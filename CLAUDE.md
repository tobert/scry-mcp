# Scry MCP

scry-mcp is an MCP built in rust with two tools: `whiteboard()` and `whiteboard_list()`.
A whiteboard call includes python code for generating SVG. An optional `alt` parameter
is embedded as `<desc>` in the SVG and as an iTXt Description chunk in the PNG.

Run it with a verb: `scry-mcp stdio` serves MCP on stdin/stdout. A bare `scry-mcp`
prints help and exits non-zero. The server negotiates both the 2025-11-25 `initialize`
handshake and the 2026-07-28 stateless `server/discover` lifecycle; don't pin a protocol
version in `get_info()`.

The crate is a library (`src/lib.rs`) plus a thin CLI (`src/main.rs`, verbs in `src/cli.rs`).
Integration tests in `tests/` drive `ScryServer` in-process over `tokio::io::duplex` and the
real binary over stdio. Tests that execute Python in-process must hold the shared test lock
(`PYTHON_LOCK` in tests/common, `with_py` in src/python.rs): the interpreter and its
`sys.stdout` are process-global.

SVGs are validated as well-formed XML before rendering, so model mistakes like
unescaped `&` or `--` inside comments fail with a clear XML parse error rather
than a cryptic renderer error.

The pyO3 python interpreter has advisory sandboxing to prevent mistakes, but is not intended
as a security measure. Use virtual machines or containers to help with that.

