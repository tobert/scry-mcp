# The archive

scry archives; agents recall; scry never restores. With an archive, every
board version and every cell is written to disk as it happens, and loaded
again when scry starts. The gallery and `whiteboard_list` show archived
boards (except deleted ones) right away, even before their notebooks are used. **Python state is
never brought back.** After a restart, a board's next call runs in a new,
empty namespace, and its result says so: it names the board's cell log and
how many earlier cells it holds, so the agent can re-run what it needs. The
same notice appears when a worker dies and is restarted.

Where:

- `serve` archives by default in
  `$XDG_STATE_HOME/scry/<socket-stem>-<hash8>/`, where `hash8` is the first 8
  hex digits of the SHA-256 of the socket's canonical path, so two sockets
  named `mcp.sock` in different directories get different archives. If
  `XDG_STATE_HOME` is unset, the XDG default `$HOME/.local/state` is used; if
  `HOME` is unset too, scry exits and asks for `--state-dir`.
- `stdio` doesn't archive unless you pass `--state-dir PATH`.
- `--state-dir` gets the same path checks as the socket directory (no
  symlinks or `..`; every directory above it owned by root or you and not
  writable by others unless sticky; the directory itself yours, not
  group/world-writable). Missing directories are created 0700 and fsynced
  into their parents. An existing directory must be empty or already a scry
  archive.
- One process per archive: scry holds an exclusive lock on `STATE/lock`
  while it runs. A second scry on the same state dir exits with an error
  naming it.

Layout:

```
STATE/
  format                      "scry-archive 1"
  lock
  boards/<name>/v000001.svg   the SVG as published (with <desc> for alt text)
  boards/<name>/v000001.png   its rendering
  boards/<name>/v000001.json  board name, version, size, alt, timestamps,
                              and the notebook and cell that produced it
  boards/<name>/deleted       present once the board has been deleted
  notebooks/<name>/cells.jsonl  one JSON object per cell
  notebooks/<name>/outputs/<cell>-<k>.<ext>
                              what cell <cell> displayed, output <k>: .png
                              .jpg .svg .md .tex .json .html .txt; an SVG's
                              rendering is <cell>-<k>.svg.png
```

`<name>` is the board or notebook name, percent-encoded (bytes other than
`A-Z a-z 0-9 _ . -`, and a leading `.`, become `%XX`). Names that would encode
to more than 200 bytes are cut and get a hash suffix (`~` and 32 hex digits).
The real name is kept in the JSON. Every version is kept on disk; memory holds
the latest 50 per board.

Each cell log entry has the cell number and id (`board#n`, numbered from 1
and continuing across restarts), the code, stdout and stderr as captured
(with truncated byte counts), a status (`ok`, `error`, `interrupted`,
`killed`, `not_delivered`, `crashed`, `worker_failed`, `not_run`,
`cancelled`), the error or traceback, any SVG or archive error, the board
version it published (or wrote without a final sync), whether it was the first cell to run in its namespace
(and why the previous worker died, if that namespace replaced one), the sandbox setting, start and
finish times, and duration, plus the tool (`scry_cell` or `whiteboard_write`;
older logs say `python` or `whiteboard`), the notebook's loadout, and a reference for every display output (index, kind
`display` or `result`, MIME type, file under `outputs/`, size, image
dimensions, and up to 4 KiB of the plain-text form). A cancelled cell's
output isn't captured. Entries written before loadouts (without those
fields) still load.

**Deleted boards.** `whiteboard_delete` removes nothing from disk. It writes
`boards/<name>/deleted` (temporary file, fsync, rename, directory fsync),
holding the board name, the highest version number reserved so far and the
time. The board is hidden while its latest committed version is no higher than
that number. Writing to the board again needs no second step: the new
version's JSON commits it and the board is back, so a crash at any point either
leaves it deleted or shows the rewrite. Numbering continues past the marker.
Permalinks and `whiteboard_view` with a version number still read every
version. To undelete by hand, stop scry and remove the `deleted` file. An
older scry ignores the marker (with a warning) and shows the board.

Two known gaps with cell ids: an id is `board#n`, and board names may
contain `#`, so read the notebook and number from `_meta` (`scry/cell`) or
the log rather than splitting the id. And if a cell's log entry fails to
save (the result says so) and scry restarts before another entry is saved
for that notebook, its number is given out again. Archived display outputs
are never replaced: if a reused number would overwrite one, that cell's
outputs are not saved and its result says so.

Durability: every file is written to a temporary name, fsynced, renamed into
place, and its directory fsynced. A board version's SVG and PNG are durable
before its JSON, which commits it, is written. Each cell entry is a single
append followed by `fdatasync`. If a write fails, the tool call fails and
says what was not saved. If a version can't be saved, the board isn't
updated, so the board never shows something the archive doesn't have. At
startup, a log whose last line was torn by a crash is repaired: a whole
entry missing only its newline gets the newline and is kept; anything else is
cut back to the last complete entry, with the torn bytes kept in
`cells.jsonl.torn-<offset>-<time>`. Either way the log reports an error. Leftover temporary files are removed, and a
version without its JSON is ignored. Anything else that can't be read stops
startup with an error naming the file, rather than appending to a log scry
doesn't understand.

**Retention: everything, forever.** scry never deletes anything from the
archive. To prune, stop scry and delete files yourself: whole
`boards/<name>/` or `notebooks/<name>/` directories, or a version's three
`vNNNNNN.*` files together. The directory is in the log line `Archive: ...`
at startup and in the server instructions. Good luck. Deleting a board's
newest version lets the next one reuse its number, and gallery permalinks are
cached as immutable, so a link shared before the prune can show the old image
from a browser cache; prune whole boards, or older versions only, if links are
out there.

**The archive keeps whatever cells print**, and on a shared instance every
client's cells. Don't put private material (secrets, credentials, personal
data) on a shared instance.
