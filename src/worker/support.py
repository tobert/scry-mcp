"""scry's worker-side support module (compiled into the worker; never
importable by cells).

It provides the notebook namespace's helpers (`display`, `svg`, `scry`),
the advisory sandbox's builtins, loadout setup (preloads and prelude), and
cell execution with Jupyter-style display of the last expression.

The sandbox works on the notebook namespace only: its `__builtins__` is a
copy of the builtins dict whose `__import__` checks the allowlist and then
delegates to the real importer. Library code keeps its own module globals
and the real builtins, so imports *inside* libraries are never filtered,
and nothing process-wide (like `sys.modules`) is touched. This module's own
functions use the real builtins too.
"""

import collections
import ast
import base64
import builtins as _builtins
import importlib
import io
import json as _json
import linecache
import sys
import tokenize
import traceback

_THIS_FILE = __file__

# The representations scry understands, in the order they are looked for.
_REPRS = (
    ("_repr_svg_", "image/svg+xml"),
    ("_repr_png_", "image/png"),
    ("_repr_jpeg_", "image/jpeg"),
    ("_repr_markdown_", "text/markdown"),
    ("_repr_latex_", "text/latex"),
    ("_repr_json_", "application/json"),
    ("_repr_html_", "text/html"),
)
KNOWN_MIMES = frozenset(m for _, m in _REPRS) | {"text/plain"}
_BINARY = frozenset({"image/png", "image/jpeg"})

# More display() calls than this in one cell are counted and dropped.
MAX_OUTPUTS = 100
# More notices than this in one cell are counted and dropped. (Their total
# size is bounded again when the result is encoded.)
MAX_NOTICES = 100


def make_sandbox_builtins(allowed, blocked):
    allowed = frozenset(allowed)
    allowed_list = ", ".join(sorted(allowed))
    real_import = _builtins.__import__

    def __import__(name, globals=None, locals=None, fromlist=(), level=0):
        if level != 0:
            raise ImportError("relative imports are not available in the scry sandbox")
        if name.partition(".")[0] not in allowed:
            raise ImportError(
                f"import of '{name}' is blocked by the scry sandbox. "
                f"Allowed modules: {allowed_list}. "
                "(The sandbox is advisory; the server operator can start scry with --no-sandbox.)",
                name=name,
            )
        return real_import(name, globals, locals, fromlist, level)

    def disabled(fname):
        def stub(*args, **kwargs):
            raise PermissionError(
                f"{fname}() is disabled by the scry sandbox. "
                "(The sandbox is advisory; the server operator can start scry with --no-sandbox.)"
            )

        stub.__name__ = fname
        return stub

    ns = dict(_builtins.__dict__)
    for fname in blocked:
        ns[fname] = disabled(fname)
    ns["__import__"] = __import__
    return ns


class _Cell:
    """What the running cell has produced so far."""

    def __init__(self):
        self.outputs = []
        self.notices = []
        self.shown = []  # objects displayed this cell (kept alive, compared by identity)
        self.dropped = 0
        self.dropped_notices = 0
        self.svg = None


_cell = _Cell()
_formatters = []  # (class, function), most recently registered first


def begin_cell():
    global _cell
    _cell = _Cell()


def end_cell():
    """The cell's outputs, notices and svg; resets the per-cell state."""
    cell = _cell
    begin_cell()
    if cell.dropped:
        cell.notices.append(
            f"{cell.dropped} more display() output(s) were dropped: a cell shows at most "
            f"{MAX_OUTPUTS}."
        )
    if cell.dropped_notices:
        cell.notices.append(
            f"{cell.dropped_notices} more notice(s) were dropped: a cell keeps at most "
            f"{MAX_NOTICES}."
        )
    return cell.outputs, cell.notices, cell.svg


def _notice(text):
    if len(_cell.notices) >= MAX_NOTICES:
        _cell.dropped_notices += 1
        return
    _cell.notices.append(str(text))


def _normalize(mime, value):
    """A representation as str (text types) or bytes (images); None to skip."""
    if isinstance(value, tuple) and len(value) == 2:  # (data, metadata)
        value = value[0]
    if value is None:
        return None
    if mime in _BINARY:
        if isinstance(value, str):  # the protocol allows base64 text
            return base64.b64decode(value, validate=True)
        if isinstance(value, (bytes, bytearray, memoryview)):
            return bytes(value)
        raise TypeError(f"expected bytes for {mime}, got {type(value).__name__}")
    if mime == "application/json":
        if isinstance(value, (bytes, bytearray)):
            value = bytes(value).decode("utf-8")
        if isinstance(value, str):
            _json.loads(value)  # must already be JSON
            return value
        return _json.dumps(value)
    if isinstance(value, (bytes, bytearray)):
        value = bytes(value).decode("utf-8")
    if not isinstance(value, str):
        raise TypeError(f"expected str for {mime}, got {type(value).__name__}")
    return value


def _describe(obj):
    return type(obj).__name__


def _bundle(obj):
    """Every representation `obj` offers: {mime: str | bytes}."""
    data = {}
    for cls, fn in _formatters:
        if isinstance(obj, cls):
            try:
                produced = fn(obj)
                if not isinstance(produced, dict):
                    raise TypeError(f"returned {type(produced).__name__}, not a dict")
                for mime, value in produced.items():
                    if mime not in KNOWN_MIMES:
                        _notice(f"formatter for {_describe(obj)}: skipped unsupported type {mime!r}")
                        continue
                    value = _normalize(mime, value)
                    if value is not None:
                        data[mime] = value
            except Exception as e:
                _notice(
                    f"the formatter registered for {cls.__name__} raised "
                    f"{type(e).__name__}: {e}; fell back to the object's own representations"
                )
                data = {}
            break
    if not data and not isinstance(obj, type):
        try:
            mimebundle = getattr(obj, "_repr_mimebundle_", None)
        except Exception:
            mimebundle = None
        if callable(mimebundle):
            try:
                produced = mimebundle(include=None, exclude=None)
                if isinstance(produced, tuple):
                    produced = produced[0]
                bundle = {}
                skipped = []
                for mime, value in (produced or {}).items():
                    if mime not in KNOWN_MIMES:
                        skipped.append(mime)
                        continue
                    value = _normalize(mime, value)
                    if value is not None:
                        bundle[mime] = value
                if skipped:
                    _notice(
                        f"{_describe(obj)}._repr_mimebundle_(): skipped unsupported "
                        f"type(s) {', '.join(map(repr, skipped))}"
                    )
                data = bundle
            except Exception as e:
                _notice(f"{_describe(obj)}._repr_mimebundle_() raised {type(e).__name__}: {e}; skipped")
        for method, mime in _REPRS:
            if mime in data:
                continue
            try:
                fn = getattr(obj, method, None)
            except Exception:
                continue
            if not callable(fn):
                continue
            try:
                value = _normalize(mime, fn())
            except Exception as e:
                _notice(
                    f"{_describe(obj)}.{method}() raised {type(e).__name__}: {e}; "
                    "that representation was skipped"
                )
                continue
            if value is not None:
                data[mime] = value
    if "text/plain" not in data:
        try:
            data["text/plain"] = repr(obj)
        except Exception as e:
            data["text/plain"] = f"<repr() of {_describe(obj)} raised {type(e).__name__}: {e}>"
    return data


def _emit(obj, kind):
    if len(_cell.outputs) >= MAX_OUTPUTS:
        _cell.dropped += 1
        return
    _cell.shown.append(obj)
    _cell.outputs.append((kind, _bundle(obj)))


def display(*objs):
    """Show each object as cell output, in its richest form: an image
    (_repr_png_, _repr_svg_, ...), Markdown, LaTeX, JSON, or its repr()."""
    for obj in objs:
        _emit(obj, "display")


def svg(content):
    """Publish SVG markup as this notebook's board: validated, rendered to
    PNG, shown in the result and the gallery. The last call in a cell wins."""
    if not isinstance(content, str):
        raise TypeError(f"svg() takes the SVG markup as a str, not {type(content).__name__}")
    _cell.svg = content


Size = collections.namedtuple("Size", "width height ascent")


class Guide(str):
    """A guide's text. As a cell's value it shows as Markdown."""

    __slots__ = ("_name",)

    def __new__(cls, name, text):
        self = super().__new__(cls, text)
        self._name = name
        return self

    def _repr_markdown_(self):
        return str(self)

    def __repr__(self):
        return f"<scry guide {self._name}>"


_guides = {}
_loadout = None


def set_guides(loadout, guides):
    global _loadout
    _loadout = loadout
    _guides.update(guides)


class Scry:
    """Guides (guide), drawing helpers (measure, inspect), and helpers for
    loadout preludes (register_formatter, displayed, notice)."""

    def guide(self, name=None):
        """The guide to this notebook's loadout, or the guide or example
        called `name`. Each guide ends by naming the others."""
        name = _loadout if name is None else name
        if name not in _guides:
            raise ValueError(f"no guide {name!r}; there are: {', '.join(sorted(_guides))}")
        return Guide(name, _guides[name])

    def measure(self, text, size=16, font="sans-serif", weight="normal"):
        """The Size(width, height, ascent) of `text` as scry will draw it, in
        pixels; "\\n" starts a line, 1.2 font sizes down. `font` and `weight`
        are SVG's font-family and font-weight. `ascent` is from the top to the
        first baseline: for text whose top is at `top`, use y = top + ascent."""
        return Size(*(round(v, 2) for v in _measure(str(text), size, font, str(weight))))

    def inspect(self, markup):
        """Every element that shows in SVG `markup`, in order, as dicts: kind ("text",
        "shape", "image", or "group" if it has an id), id and text if any, and
        its box on the canvas after all transforms: x, y, width, height."""
        return _inspect(markup)

    def register_formatter(self, cls, fn):
        """Display instances of `cls` with `fn(obj) -> {mime: data}`
        (mimes: image/png, image/jpeg, image/svg+xml, text/markdown,
        text/latex, application/json, text/html, text/plain)."""
        if not isinstance(cls, type):
            raise TypeError("register_formatter(cls, fn): cls must be a class")
        if not callable(fn):
            raise TypeError("register_formatter(cls, fn): fn must be callable")
        _formatters.insert(0, (cls, fn))

    def displayed(self, obj):
        """Whether `obj` was already displayed in the running cell."""
        return any(o is obj for o in _cell.shown)

    def notice(self, text):
        """Add a note for the model to this cell's result."""
        _notice(text)

    def __repr__(self):
        return (
            "<scry helpers: guide(name), measure(text, size, font, weight), inspect(markup), "
            "register_formatter(cls, fn), displayed(obj), notice(text)>"
        )


scry = Scry()


def bind_helpers(ns):
    """(Re)bind the helpers, so a cell that shadowed one doesn't break the next."""
    ns["display"] = display
    ns["svg"] = svg
    ns["scry"] = scry


def preload(ns, specs):
    """Import each (module, alias) into ns, like `import module [as alias]`."""
    for module, alias in specs:
        mod = importlib.import_module(module)
        if alias:
            ns[alias] = mod
        else:
            top = module.partition(".")[0]
            ns[top] = sys.modules[top]


def _format(e):
    """Traceback text for `e`, without this module's frames."""
    tb = e.__traceback__
    while tb is not None and tb.tb_frame.f_code.co_filename == _THIS_FILE:
        tb = tb.tb_next
    return "".join(traceback.format_exception(type(e), e, tb))


def _remember_source(code, filename):
    # Tracebacks then show the offending lines, as in Jupyter.
    linecache.cache[filename] = (len(code), None, code.splitlines(True), filename)


def run_prelude(code, ns, filename):
    """Run a loadout prelude. Returns None, or the error's traceback text."""
    _remember_source(code, filename)
    try:
        exec(compile(code, filename, "exec"), ns)
    except BaseException as e:  # noqa: BLE001 - reported, and the worker stops
        return _format(e)
    return None


def _ends_with_semicolon(code):
    try:
        tokens = [
            t
            for t in tokenize.generate_tokens(io.StringIO(code).readline)
            if t.type
            not in (
                tokenize.COMMENT,
                tokenize.NL,
                tokenize.NEWLINE,
                tokenize.INDENT,
                tokenize.DEDENT,
                tokenize.ENDMARKER,
            )
        ]
    except (tokenize.TokenError, SyntaxError):
        return False
    return bool(tokens) and tokens[-1].string == ";"


def run_cell(code, ns, filename):
    """Run a cell in ns. If its last statement is an expression (not ending
    in `;`), display its value. Then call the namespace's
    `__scry_post_cell__` hook, if any (not after an interrupt).

    Returns None, or (traceback text, is_keyboard_interrupt)."""
    _remember_source(code, filename)
    error = None
    try:
        tree = ast.parse(code, filename, "exec")
        last = None
        if tree.body and isinstance(tree.body[-1], ast.Expr) and not _ends_with_semicolon(code):
            last = ast.Expression(tree.body.pop().value)
        exec(compile(tree, filename, "exec"), ns)
        if last is not None:
            value = eval(compile(last, filename, "eval"), ns)
            if value is not None:
                ns["_"] = value
                _emit(value, "result")
    except BaseException as e:  # noqa: BLE001 - this is the cell's error
        error = (_format(e), isinstance(e, KeyboardInterrupt))
    if error is None or not error[1]:
        hook = ns.get("__scry_post_cell__")
        if callable(hook):
            try:
                hook()
            except KeyboardInterrupt:
                raise
            except BaseException as e:  # noqa: BLE001 - reported as a notice
                _notice(f"the loadout's __scry_post_cell__ hook raised:\n{_format(e)}")
    return error
