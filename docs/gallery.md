# The gallery

`--gallery tcp:HOST:PORT` or `--gallery unix:PATH` serves a live, read-only web
view of the boards on its own listener, apart from MCP. It is available on both
verbs. Port 0 picks a free port, and tool results report the actual address.
Tool results say where to view each board: an `http://` URL for TCP, or the
socket path and URL path for `unix:` (e.g. `curl --unix-socket PATH
http://localhost/gallery/`).

The gallery has no access to the Python executor. Its handlers get a read-only
view of the board store. Hardening:

- GET and HEAD only; every other method gets 405.
- There must be exactly one `Host` header, naming `localhost`, `127.0.0.1`,
  `[::1]`, the configured bind host, a `--gallery-host` name or the
  `--gallery-url` host, with an optional port (0 to 65535); an absolute-form
  request target must name the same host and port. Anything else gets 403.
  This blocks DNS rebinding. (The same rules as the MCP endpoint, with a
  different list of names.)
- Pages carry a Content-Security-Policy with no inline script (`script-src
  'self'`; the live-reload script is `/gallery/app.js`), plus
  `X-Content-Type-Options: nosniff` and `Referrer-Policy: no-referrer`.
- Raw SVG (`/gallery/board/NAME/svg`) is model-generated and can contain
  `<script>`. It is served with `Content-Security-Policy: default-src 'none';
  style-src 'unsafe-inline'; img-src data:; sandbox`, so it can't run script on
  the gallery's origin.
- A `unix:` gallery follows the same socket rules as the MCP socket, on its own
  path.
- It shares a process with MCP, so it is bounded: at most 64 connections (past
  that it stops accepting until one closes), at most 32 live-reload (SSE)
  streams (past that `/gallery/events` answers 503), and 10 seconds to send a
  request head or, on an idle keep-alive connection, the next one. Pages are
  built after copying what they need out of the board store, so a slow reader
  never holds up a cell.

With an archive, every version has a permalink:
`/gallery/board/NAME/v/N` (a page), `/gallery/board/NAME/v/N/png` and
`/gallery/board/NAME/v/N/svg`. They are read from the archive on disk and
never change, so they are what to share; the board page
(`/gallery/board/NAME`) always shows the latest version and links to its
permalink. Tool results that publish an archived version carry it (a
`Permalink:` line, and `board.permalink` in the `scry_cell` tool's
`structuredContent`). A name is looked up only through the archive's own name
encoding, never as a path, and only versions whose metadata is written are
served; anything else is 404, as are all permalinks when there is no archive.

A board removed with `whiteboard_delete` leaves the index, and its live page
and raw files answer 404; open pages reload. Its permalinks keep working.

The gallery shows every board to anyone who can reach it. Bind TCP galleries to
loopback (scry logs a warning otherwise).

## Sharing the gallery over Tailscale

[`tailscale serve`](https://tailscale.com/kb/1247/funnel-serve-use-cases) can put the gallery on
your tailnet over HTTPS, with a certificate for the machine's MagicDNS name. MCP
stays on its local socket; only the gallery is exposed. Give the gallery a
loopback TCP listener and tell scry its public URL:

```sh
scry-mcp serve --gallery tcp:127.0.0.1:3333 \
  --gallery-url https://box.tailnet-1234.ts.net:8443/
tailscale serve --bg --https=8443 http://127.0.0.1:3333
```

`box.tailnet-1234.ts.net` is the machine's MagicDNS name (`tailscale status
--json` shows it as `Self.DNSName`; leave off its trailing dot). Tool results
then link to `https://box.tailnet-1234.ts.net:8443/gallery/board/NAME` (the
latest version) and to the permalink of the version just saved, which is the
link to paste into Slack. `tailscale serve status` shows what is shared, and
`tailscale serve --https=8443 off` stops it.

How the pieces fit (checked against tailscale 1.104's source,
`ipn/ipnlocal/serve.go`):

- For a TCP target, `tailscale serve` passes the browser's `Host`
  (`box.tailnet-1234.ts.net:8443`) through to scry, which refuses names that
  aren't on its list. The `--gallery-url` host is put on the list (scry logs
  it). Add any other name browsers will use with `--gallery-host NAME`.
- The gallery needs a port of its own. Its pages link to `/gallery/...` from
  the root, so mounting it under a path (`--set-path`) would break them, and
  scry refuses a `--gallery-url` with a path other than `/`.
- `tailscale serve` also accepts `unix:/path` targets, but a `unix:` gallery
  doesn't work behind it: tailscaled runs as root, and scry's sockets admit
  only connections from scry's own uid, so tailscaled gets 403. (It would send
  `Host: localhost`, so no `--gallery-host` would be needed.) A loopback TCP
  listener can be reached by every local user of the machine; on a shared
  machine, keep that in mind.

Before you share a link:

- **`serve` only, never Funnel.** `tailscale funnel` would put the gallery,
  and with it the whole archive, on the public internet.
- **Anyone the tailnet's access rules let reach this machine on that port sees
  everything**: every board, and every archived version of every board. There
  is no per-board sharing. Machines shared into other tailnets count too.
- **Slack link previews can't fetch it.** Slack's servers aren't on your
  tailnet, so links won't unfurl; the person you send one to needs tailnet
  access to open it.

A possible later step (not built): `tailscale serve` sets
`Tailscale-User-Login` on proxied requests (and strips any value a client
sends), so the gallery could admit only listed tailnet users. The header is
absent for requests from tagged machines and from the machine itself, so such
a check would have to decide what those get.
