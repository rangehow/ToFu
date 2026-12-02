"""Settled Turn-projection rows: deep-immutable history shared by reference.

Responsibility: one representation for projection history rows that never
change again — completed tool rounds, priced API rounds, closed timing status
entries and folded activity entries. ``settle`` returns a deep-immutable twin
of a JSON tree. ``SettledDict`` / ``SettledList`` serialize byte-identically to
``dict`` / ``list``, but every in-place mutator raises ``SettledRowMutation``.
Projection capture therefore shares settled rows instead of copying them, and
pure projection steps memoize per row identity in the row's own memo slot
(``memo_get`` / ``memo_put``), so a memo entry lives exactly as long as its row.
A pure fold over a list's leading run of settled rows memoizes in the run's
first row (``run_memo_get`` / ``run_memo_put``) and answers only while a list
starts with the identical rows, so a growing list folds only its new rows.
A fold that keeps its state after every row (``store_settled_prefix``)
resumes at the first row that differs from the held run (``settled_prefix``),
so an edit, a compaction or a moved marker recomputes only from that row on.

Copy semantics stay those of plain containers: ``dict(row)`` / ``copy.copy``
give a mutable shallow copy whose nested values remain settled;
``copy.deepcopy``, pickling and generic rebuilders that construct through the
row's own type (``dataclasses.asdict``, ``type(row)(items)``) return mutable
plain containers. A writer that
legitimately changes a settled row replaces it copy-on-write.

A long row list is derived once per row: ``derive_rows`` keeps each settled
row's derived output while the row keeps its identity, and a detached copy
shares those outputs and charges them from that memo without visiting them.
An event frame is copied and charged in one visit
(``detach_frame_sharing_settled``); its root and atoms are measured when it is
enqueued.

Entry points: ``settle``, ``is_settled``, ``settled_retained_bytes``,
``detach_sharing_settled``, ``detach_frame_sharing_settled``, ``derive_rows``,
``is_exact_json``,
``memo_get`` / ``memo_put``, ``run_memo_get`` / ``run_memo_put``, ``rows_memo``,
``settled_prefix`` / ``store_settled_prefix``, ``settled_run_length``.

Dependencies: standard library only. This is a sidecar-shared contract module
(``scripts/check_architecture.py``): the storage sidecar imports projection
helpers that recognize settled rows, although it never receives one.
"""

from __future__ import annotations

import atexit
import copy
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
import json
import math
import operator
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from itertools import islice
from typing import Any

_PKG_DIR = Path(__file__).resolve().parent
_RUST_DIR = _PKG_DIR.parents[1] / "packages" / "tofu-conversation-sync"
_DERIVE_LOCK = threading.Lock()
_DERIVE_PROC: subprocess.Popen | None = None
_DERIVE_BIN = ""
_DERIVE_REQ_ID = 0
_BIN_NAME = "tofu-conversation-sync-cli.exe" if sys.platform == "win32" else "tofu-conversation-sync-cli"


def _rust_sources_mtime() -> float:
    latest = 0.0
    for candidate in (_RUST_DIR / "Cargo.toml", _RUST_DIR / "Cargo.lock"):
        if candidate.is_file():
            latest = max(latest, candidate.stat().st_mtime)
    src_dir = _RUST_DIR / "src"
    if src_dir.is_dir():
        for path in src_dir.rglob("*.rs"):
            latest = max(latest, path.stat().st_mtime)
    return latest


def _is_fresh_exec(path: Path, sources_mtime: float) -> bool:
    if not (path.is_file() and os.access(path, os.X_OK)):
        return False
    if sources_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


try:
    import tofu_conversation_sync as _imported_native
except ImportError:
    _imported_native = None

if _imported_native is not None and hasattr(_imported_native, "derive_rows"):
    _src_mtime = _rust_sources_mtime()
    _ext_file = getattr(_imported_native, "__file__", None)
    if (
        _src_mtime > 0.0
        and shutil.which("cargo") is not None
        and _ext_file
        and Path(_ext_file).is_file()
        and Path(_ext_file).stat().st_mtime < _src_mtime
    ):
        _native = None
    else:
        _native = _imported_native
else:
    _native = None


def _resolve_derive_bin() -> str:
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which("tofu-conversation-sync-cli")
    if on_path and _is_fresh_exec(Path(on_path), sources_mtime):
        return on_path
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode("utf-8")).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f"tofu-conversation-sync-cli-rust-cache-{repo_hash}"
    bundled = _PKG_DIR / "_bin" / _BIN_NAME
    for cand in (
        bundled,
        _RUST_DIR / "target" / "release" / _BIN_NAME,
        _RUST_DIR / "target" / "debug" / _BIN_NAME,
        cache_dir / "release" / _BIN_NAME,
        cache_dir / "debug" / _BIN_NAME,
    ):
        if _is_fresh_exec(cand, sources_mtime):
            return str(cand)
    cargo = shutil.which("cargo")
    if cargo and (_RUST_DIR / "Cargo.toml").is_file():
        cache_dir.mkdir(parents=True, exist_ok=True)
        lock_path = cache_dir / ".tofu-conversation-sync-cli-build.lock"
        built = cache_dir / "debug" / _BIN_NAME
        with lock_path.open("a+", encoding="utf-8") as lock_file:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
            try:
                for profile in ("release", "debug"):
                    cached = cache_dir / profile / _BIN_NAME
                    if _is_fresh_exec(cached, sources_mtime):
                        return str(cached)
                subprocess.run(
                    [
                        cargo, "build", "--locked", "--offline", "--no-default-features",
                        "--target-dir", str(cache_dir),
                        "--bin", "tofu-conversation-sync-cli",
                    ],
                    cwd=str(_RUST_DIR),
                    capture_output=True, text=True, check=False,
                )
                if built.is_file() and os.access(built, os.X_OK):
                    return str(built)
            finally:
                if fcntl is not None:
                    fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
    if cargo is None:
        if on_path and os.access(on_path, os.X_OK):
            return on_path
        if bundled.is_file() and os.access(bundled, os.X_OK):
            return str(bundled)
    raise RuntimeError("Rust tofu-conversation-sync-cli binary not found")


def _close_derive_proc() -> None:
    global _DERIVE_PROC, _DERIVE_BIN
    proc, _DERIVE_PROC, _DERIVE_BIN = _DERIVE_PROC, None, ""
    if proc is not None:
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


atexit.register(_close_derive_proc)


def _rust_derive_call(payload: dict[str, Any]) -> Any:
    global _DERIVE_PROC, _DERIVE_BIN, _DERIVE_REQ_ID
    with _DERIVE_LOCK:
        _DERIVE_REQ_ID += 1
        line = json.dumps({"id": _DERIVE_REQ_ID, "op": "derived_rows", "payload": payload})
        for attempt in range(2):
            binary = _resolve_derive_bin()
            if _DERIVE_PROC is None or _DERIVE_PROC.poll() is not None or _DERIVE_BIN != binary:
                _close_derive_proc()
                _DERIVE_PROC = subprocess.Popen(
                    [binary, "jsonl"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL, text=True, encoding="utf-8", bufsize=1,
                )
                _DERIVE_BIN = binary
            assert _DERIVE_PROC.stdin is not None and _DERIVE_PROC.stdout is not None
            try:
                _DERIVE_PROC.stdin.write(line + "\n")
                _DERIVE_PROC.stdin.flush()
                raw = _DERIVE_PROC.stdout.readline()
            except (BrokenPipeError, OSError):
                _close_derive_proc()
                if attempt == 0:
                    continue
                raise
            if not raw:
                _close_derive_proc()
                if attempt == 0:
                    continue
                raise RuntimeError("tofu-conversation-sync-cli exited during derived_rows")
            resp = json.loads(raw)
            if not resp.get("ok"):
                raise ValueError(resp.get("error") or "derived_rows failed")
            return resp["result"]
    raise RuntimeError("tofu-conversation-sync-cli failed for derived_rows")

__all__ = [
    'DerivedRows', 'FrameCharge', 'SettledDict', 'SettledList', 'SettledRowMutation',
    'UnsettleableValue', 'compact_json_bytes', 'derive_rows',
    'is_exact_json',
    'detach_frame_sharing_settled', 'detach_sharing_settled', 'interchangeable',
    'is_settled', 'json_array_text', 'memo_get',
    'memo_put', 'rows_memo', 'run_memo_get', 'run_memo_put', 'settle', 'settle_items',
    'settle_or_none', 'settle_unless_same', 'settled_prefix', 'settled_retained_bytes',
    'settled_run_length', 'SettledPrefix', 'store_settled_prefix',
]

# Exactly the atomic types ``lib.utils.fast_deepcopy`` shares without copying.
_ATOMIC_TYPES = frozenset({type(None), bool, int, float, complex, str, bytes})
# Value subclasses (for example a canonical tool-result ``str``) are immutable
# values too; their runtime attributes never reach JSON.
_IMMUTABLE_VALUE_BASES = (str, int, float, complex, bytes)
# The detached-graph owner allowance charged by ``lib.utils`` accounting.
_DETACHED_GRAPH_OVERHEAD_BYTES = 1024
_MISSING = object()


class SettledRowMutation(TypeError):
    """A settled row was changed in place; replace it copy-on-write instead."""


class UnsettleableValue(TypeError):
    """The value holds a mutable non-JSON object, so it cannot settle."""


def _refuse(self, *_args, **_kwargs):
    raise SettledRowMutation(
        f'settled {type(self).__name__} rows are immutable; replace the row '
        'copy-on-write (dict(row) / list(row)) instead of editing it in place')


class SettledDict(dict):
    """A ``dict`` that serializes like one and refuses every mutation."""

    __slots__ = ('_memo',)

    def __new__(cls, *args, **kwargs):
        if args or kwargs:
            # Generic rebuilders (dataclasses.asdict, type(row)(items)) copy
            # through the row's type; a copy is a plain mutable container.
            return dict(*args, **kwargs)
        return dict.__new__(cls)

    def __init__(self, *args, **kwargs):
        if args or kwargs:
            _refuse(self)
        self._memo = None

    __setitem__ = __delitem__ = __ior__ = _refuse
    clear = pop = popitem = setdefault = update = _refuse

    def __copy__(self):
        return dict(self)

    def __deepcopy__(self, memo):
        result: dict = {}
        memo[id(self)] = result
        for key, value in dict.items(self):
            result[copy.deepcopy(key, memo)] = copy.deepcopy(value, memo)
        return result

    def __reduce_ex__(self, _protocol):
        return dict, (dict(self),)


class SettledList(list):
    """A ``list`` that serializes like one and refuses every mutation."""

    __slots__ = ('_memo',)

    def __new__(cls, *args):
        if args:
            return list(*args)
        return list.__new__(cls)

    def __init__(self, *args):
        if args:
            _refuse(self)
        self._memo = None

    __setitem__ = __delitem__ = __iadd__ = __imul__ = _refuse
    append = extend = insert = pop = remove = clear = sort = reverse = _refuse

    def __copy__(self):
        return list(self)

    def __deepcopy__(self, memo):
        result: list = []
        memo[id(self)] = result
        for value in self:
            result.append(copy.deepcopy(value, memo))
        return result

    def __reduce_ex__(self, _protocol):
        return list, (list(self),)


_SETTLED_TYPES = (SettledDict, SettledList)
_dict_setitem = dict.__setitem__
_list_append = list.append


def is_settled(value: Any) -> bool:
    """True for a settled container (exact type check, no subclass magic)."""
    kind = type(value)
    return kind is SettledDict or kind is SettledList


_SHARED_KINDS = _ATOMIC_TYPES | {SettledDict, SettledList}


def _settle(value, memo):
    kind = type(value)
    if kind in _ATOMIC_TYPES or kind is SettledDict or kind is SettledList:
        return value
    identity = id(value)
    settled = memo.get(identity)
    if settled is not None:
        return settled
    if kind is dict:
        # Incremental insertion gives the same table allocation as the
        # incremental detached copies this twin replaces.
        result = SettledDict()
        memo[identity] = result
        for key, child in value.items():
            if type(key) not in _ATOMIC_TYPES and not isinstance(
                    key, _IMMUTABLE_VALUE_BASES):
                raise UnsettleableValue(f'unsettleable key {type(key).__name__}')
            # Atoms and settled subtrees are shared without a call.
            _dict_setitem(result, key, child if type(child) in _SHARED_KINDS
                          else _settle(child, memo))
        return result
    if kind is list:
        result = SettledList()
        memo[identity] = result
        for child in value:
            _list_append(result, child if type(child) in _SHARED_KINDS
                         else _settle(child, memo))
        return result
    if kind is tuple:
        children = tuple(_settle(child, memo) for child in value)
        result = value if all(
            new is old for new, old in zip(children, value)) else children
        memo[identity] = result
        return result
    if isinstance(value, _IMMUTABLE_VALUE_BASES):
        return value
    raise UnsettleableValue(f'unsettleable value {kind.__name__}')


def settle(value: Any) -> Any:
    """Return a deep-immutable twin; settled subtrees and atoms are shared.

    Raises ``UnsettleableValue`` when the tree holds a mutable object that is
    not a builtin JSON container (a custom mapping, a set, an arbitrary
    object): such a row cannot be proven immutable and stays live.
    """
    return _settle(value, {})


def settle_or_none(value: Any) -> Any:
    """``settle`` for opportunistic producers: ``None`` when unsettleable."""
    try:
        return settle(value)
    except UnsettleableValue:
        return None


def settle_items(values: Any, *, previous: Any = ()) -> Any:
    """Return a new plain list of settled items (unsettleable items stay live).

    A rebuilt list reuses the settled item at the same position of
    ``previous`` when it is interchangeable with the new item, so unchanged
    rows keep their identity (and their memoized results) across rebuilds.
    """
    if not isinstance(values, list):
        return values
    if not isinstance(previous, list):
        previous = ()
    settled_items = []
    for index, item in enumerate(values):
        prior = previous[index] if index < len(previous) else None
        if is_settled(prior) and interchangeable(prior, item):
            settled_items.append(prior)
            continue
        settled = settle_or_none(item)
        settled_items.append(item if settled is None else settled)
    return settled_items


_DICT_KINDS = (dict, SettledDict)
_LIST_KINDS = (list, SettledList)


def interchangeable(left: Any, right: Any) -> bool:
    """True when either value can replace the other with no observable change.

    Settled and plain containers are interchangeable when their keys (in
    order) and items are; atoms must have the same exact type and value, and
    floats the same sign and NaN-ness. Anything else must be the same object.
    """
    if left is right:
        return True
    kind = type(left)
    other = type(right)
    if kind in _DICT_KINDS and other in _DICT_KINDS:
        if len(left) != len(right):
            return False
        for (left_key, left_value), (right_key, right_value) in zip(
                dict.items(left), dict.items(right)):
            if not (left_key is right_key or interchangeable(left_key, right_key)):
                return False
            if left_value is right_value:
                continue
            # The common leaves decided inline: an equal str/int/bool of the
            # same exact type, as the atom rule below requires.
            value_kind = type(left_value)
            if value_kind is str or value_kind is int or value_kind is bool:
                if value_kind is type(right_value) and left_value == right_value:
                    continue
                return False
            if not interchangeable(left_value, right_value):
                return False
        return True
    if (kind in _LIST_KINDS and other in _LIST_KINDS) or (
            kind is tuple and other is tuple):
        return len(left) == len(right) and all(
            a is b or interchangeable(a, b) for a, b in zip(left, right))
    if kind is not other or kind not in _ATOMIC_TYPES:
        return False
    if kind is float:
        return repr(left) == repr(right)
    return left == right


def settle_unless_same(row: Any, result: Any) -> Any:
    """Return ``row`` when a pure step left it interchangeable, else settle."""
    return row if interchangeable(result, row) else settle(result)


def memo_get(row: Any, key: Any, default: Any = None) -> Any:
    """Return a memoized pure result for a settled row, or ``default``."""
    memo = row._memo
    if memo is None:
        return default
    value = memo.get(key, _MISSING)
    if value is _MISSING:
        return default
    return row if value is _SAME else value


def memo_put(row: Any, key: Any, value: Any) -> Any:
    """Memoize ``value`` for ``row``; deterministic values make races benign."""
    memo = row._memo
    if memo is None:
        memo = {}
        row._memo = memo
    memo[key] = _SAME if value is row else value
    return value


# A memo result equal to its own row is stored by marker, not as a cycle.
_SAME = object()


class _RunMemo:
    """A pure result over a run of rows, kept in the run's first row."""

    __slots__ = ('rest', 'value')

    def __init__(self, rest, value):
        # The run's other rows, held so that their identities stay valid.
        self.rest = rest
        self.value = value


def run_memo_get(rows: Any, key: Any) -> tuple[int, Any]:
    """Return ``(length, value)`` memoized for the leading run ``rows[:length]``.

    ``rows`` is a list or tuple. The memo answers only while ``rows`` starts
    with exactly the run's rows, which one C-level identity scan of the run
    checks; otherwise ``(0, None)``. Fold a snapshot (``tuple(rows)``) when
    another thread may replace items of the list meanwhile.
    """
    if not rows:
        return 0, None
    first = rows[0]
    if type(first) is not SettledDict and type(first) is not SettledList:
        return 0, None
    run = memo_get(first, key)
    if run is None:
        return 0, None
    rest = run.rest
    if len(rows) <= len(rest) or not all(map(operator.is_, rest, islice(rows, 1, None))):
        return 0, None
    return len(rest) + 1, run.value


def run_memo_put(rows: Any, length: int, key: Any, value: Any) -> Any:
    """Memoize ``value``, a pure result of the settled rows ``rows[:length]``.

    Every one of those rows must be settled; anything else the value depends
    on is the caller's to record in it and check. The memo replaces the first
    row's previous one under ``key``. A one-row run is not stored: that row's
    own memo (``memo_put``) already answers it.
    """
    if length > 1:
        memo_put(rows[0], key, _RunMemo(tuple(islice(rows, 1, length)), value))
    return value


class SettledPrefix:
    """A fold's per-position states over a list's leading run of settled rows.

    ``rest`` holds the run's rows after the first (the first row's memo holds
    this object), ``states[i]`` the fold state after row ``i``, ``settings``
    every other input of the fold, and ``payload`` the fold's own outputs.
    """

    __slots__ = ('rest', 'states', 'settings', 'payload')

    def __init__(self, rest, states, settings=None, payload=None):
        self.rest = rest
        self.states = states
        self.settings = settings
        self.payload = payload

    def __reduce_ex__(self, _protocol):
        # Identities do not survive copying or pickling; neither does the memo.
        return type(None), ()


def settled_prefix(rows: Any, key: Any) -> tuple[SettledPrefix | None, int]:
    """Return ``(held, length)`` for the last ``SettledPrefix`` stored under ``key``.

    ``length`` counts the leading rows of ``rows`` that are exactly the held
    run's rows, found by one C-level identity scan; the fold states up to
    that position still describe ``rows``. A replaced row (an edit, a moved
    cache marker, compaction) ends the match: settled rows are immutable, so
    identity is content and no digest is needed. ``(None, 0)`` when nothing
    is held for this list's first row.
    """
    if type(rows) not in _LIST_KINDS and type(rows) is not tuple or not rows:
        return None, 0
    first = rows[0]
    if type(first) is not SettledDict and type(first) is not SettledList:
        return None, 0
    held = memo_get(first, key)
    if held is None:
        return None, 0
    rest = held.rest
    width = min(len(rows) - 1, len(rest))
    same = list(map(operator.is_, islice(rows, 1, width + 1), rest))
    try:
        return held, same.index(False) + 1
    except ValueError:
        return held, width + 1


def settled_run_length(rows: Any, start: int = 0) -> int:
    """End of the run of settled rows that ``rows[start:]`` begins with."""
    for index in range(start, len(rows)):
        kind = type(rows[index])
        if kind is not SettledDict and kind is not SettledList:
            return index
    return len(rows)


def store_settled_prefix(rows: Any, key: Any, states: tuple, *,
                         settings: Any = None, payload: Any = None) -> None:
    """Hold ``states`` (one per row of the settled run ``rows[:len(states)]``).

    Replaces the first row's previous fold under ``key``; nothing is held for
    an empty run. Every one of those rows must be settled.
    """
    if states:
        memo_put(rows[0], key, SettledPrefix(
            tuple(islice(rows, 1, len(states))), states, settings, payload))


def rows_memo(rows: Any, key: Any, compute: Any) -> Any:
    """``compute()``, memoized while ``rows`` holds exactly the same settled rows.

    ``compute`` must be a pure function of those rows; anything else it reads
    belongs in ``key``. Rows that are not all settled are never memoized.
    """
    rows = tuple(rows)
    if not rows or not all(map(is_settled, rows)):
        return compute()
    if len(rows) == 1:
        held = memo_get(rows[0], (key, 'single'))
        if held is None:
            held = memo_put(rows[0], (key, 'single'), (compute(),))
        return held[0]
    # One run per length: surfaces of different sizes that share their leading
    # rows (a catalog and its projected wire subset) keep their own runs
    # instead of replacing each other's every round.
    run_key = (key, len(rows))
    length, held = run_memo_get(rows, run_key)
    if length != len(rows):
        held = run_memo_put(rows, len(rows), run_key, (compute(),))
    return held[0]


_EXACT_JSON_KEY = ('settled-rows', 'exact-json')


def is_exact_json(row: Any) -> bool:
    """Whether a settled tree equals its JSON round trip; memoized on the row.

    Exact means string keys and JSON atoms only (finite floats, no tuples or
    value subclasses), so the row is its own detached JSON value and any JSON
    projection of it may share it.
    """
    exact = memo_get(row, _EXACT_JSON_KEY)
    if exact is None:
        try:
            exact = _is_exact_json(row)
        except RecursionError:
            return False
        memo_put(row, _EXACT_JSON_KEY, exact)
    return exact


_EXACT_JSON_ATOMS = frozenset({str, int, bool, type(None)})


def _is_exact_json(value: Any) -> bool:
    kind = type(value)
    if kind is SettledDict:
        return all(type(key) is str and _is_exact_json(item)
                   for key, item in dict.items(value))
    if kind is SettledList:
        return all(map(_is_exact_json, value))
    return kind in _EXACT_JSON_ATOMS or (kind is float and math.isfinite(value))


def settled_retained_bytes(row: Any) -> int:
    """Charge every object reachable from ``row`` once, computed once per row.

    This is the identity walk of ``lib.utils.retained_graph_bytes`` restricted
    to one settled row and without the per-graph owner allowance.
    """
    charge = memo_get(row, _RETAINED_KEY)
    if charge is not None:
        return charge
    pending = [row]
    seen = set()
    charge = 0
    while pending:
        value = pending.pop()
        identity = id(value)
        if identity in seen:
            continue
        seen.add(identity)
        charge += sys.getsizeof(value)
        if isinstance(value, dict):
            pending.extend(value.keys())
            pending.extend(value.values())
        elif isinstance(value, (list, tuple)):
            pending.extend(value)
    return memo_put(row, _RETAINED_KEY, charge)


_RETAINED_KEY = ('retained-bytes',)
_JSON_BYTES_KEY = ('compact-json-bytes',)


def _encoded_bytes(value) -> int:
    return len(json.dumps(
        value, ensure_ascii=False, separators=(',', ':'),
    ).encode('utf-8'))


def compact_json_bytes(document: Any, *, row_fields: tuple = ()) -> int:
    """Exact compact UTF-8 JSON size of ``document``, reusing settled rows.

    Equals ``len(json.dumps(document, ensure_ascii=False,
    separators=(',', ':')).encode('utf-8'))``. JSON composes by
    concatenation: a row list encodes as ``[`` + rows joined by ``,`` + ``]``.
    Settled rows of the named top-level lists are measured once each; the
    document is encoded once with only its other rows, and every settled row
    adds its size plus the separator it needs. Without settled rows this is
    one encoding of the whole document.
    """
    settled_by_field = {}
    for field in row_fields:
        rows = document.get(field)
        if type(rows) in _LIST_KINDS:
            settled = [row for row in rows if type(row) is SettledDict]
            if settled:
                settled_by_field[field] = settled
    if not settled_by_field:
        return _encoded_bytes(document)
    reduced = dict(document)
    total = 0
    for field, settled in settled_by_field.items():
        plain = [row for row in document[field] if type(row) is not SettledDict]
        reduced[field] = plain
        total += len(settled) if plain else len(settled) - 1
        for row in settled:
            size = memo_get(row, _JSON_BYTES_KEY)
            if size is None:
                size = memo_put(row, _JSON_BYTES_KEY, _encoded_bytes(row))
            total += size
    return total + _encoded_bytes(reduced)


class DerivedRows:
    """One row list's derived rows, reused while its settled inputs keep their identity.

    ``inputs`` are the rows of the last derivation, held so their identities
    stay valid, and ``outputs`` their derived rows. A position whose input and
    output are both settled is reused by the next derivation and shared by
    detached copies; ``live`` lists every other position (a row that can still
    change in place), which is derived and copied again each time. ``shared``
    holds the reused outputs' ids, ``charge`` the standalone retained size of
    each distinct one and ``weight`` the caller's per-row measure summed over
    reused positions. ``distinct`` is false when one output fills several
    reused positions; removing such a position then rebuilds the memo.
    """

    __slots__ = ('inputs', 'outputs', 'live', 'shared', 'charge', 'weight', 'distinct')

    def __init__(self, inputs, outputs, live, shared, charge, weight, distinct):
        self.inputs = inputs
        self.outputs = outputs
        self.live = live
        self.shared = shared
        self.charge = charge
        self.weight = weight
        self.distinct = distinct

    def __reduce_ex__(self, _protocol):
        # Identities do not survive copying or pickling; neither does the memo.
        return type(None), ()


def derive_rows(rows, derive, previous: DerivedRows | None = None, *, weigh=None):
    """Return ``(derived, memo)``; ``derived`` is a new list equal to ``derive(rows)``.

    ``derive(items)`` returns the derived rows of a list, position by
    position, and must be pure for settled rows. Rebase planning and memo
    folding execute in `packages/tofu-conversation-sync`.
    """
    if _native is not None:
        return _native.derive_rows(
            rows, derive, previous, weigh, is_settled, settled_retained_bytes)
    rows = list(rows)
    plan = _rust_derive_call({
        "action": "plan",
        "input_ids": [id(row) for row in rows],
        "prev_input_ids": [id(row) for row in previous.inputs] if previous is not None else None,
        "prev_live": list(previous.live) if previous is not None else [],
        "prev_distinct": bool(previous.distinct) if previous is not None else True,
    })
    mode = plan["mode"]
    positions = plan["positions"]
    if mode == "noop":
        derived = list(previous.outputs)
        if positions:
            for position, output in zip(positions, derive([rows[index] for index in positions])):
                derived[position] = output
        return derived, previous
    if mode == "full":
        derived = list(derive(rows))
        removed_ids: list[int] = []
        removed_bytes: list[int] = []
        initial_shared: list[int] = []
        initial_charge = 0
        initial_distinct = True
        weight = 0
    else:
        offset = plan["offset"]
        kept = plan["kept"]
        removed = [previous.outputs[idx] for idx in plan["removed_output_indices"]]
        removed_ids = [id(item) for item in removed]
        removed_bytes = [settled_retained_bytes(item) for item in removed]
        initial_shared = list(previous.shared)
        initial_charge = previous.charge
        initial_distinct = bool(previous.distinct)
        weight = previous.weight
        if weigh is not None and removed:
            weight -= sum(map(weigh, removed))
        derived = list(islice(previous.outputs, offset, None)) + rows[kept:]
        for position, output in zip(positions, derive([rows[index] for index in positions])):
            derived[position] = output
    output_settled = [is_settled(derived[p]) for p in positions]
    input_settled = [is_settled(rows[p]) for p in positions]
    folded = _rust_derive_call({
        "action": "fold",
        "positions": positions,
        "output_ids": [id(derived[p]) for p in positions],
        "input_settled": input_settled,
        "output_settled": output_settled,
        "output_bytes": [
            settled_retained_bytes(derived[p]) if (output_settled[i] and input_settled[i]) else 0
            for i, p in enumerate(positions)
        ],
        "removed_output_ids": removed_ids,
        "removed_output_bytes": removed_bytes,
        "initial_shared": initial_shared,
        "initial_charge": initial_charge,
        "initial_distinct": initial_distinct,
    })
    if weigh is not None:
        for p in folded["weighed_positions"]:
            weight += weigh(derived[p])
    return derived, DerivedRows(
        tuple(rows),
        tuple(derived),
        tuple(folded["live"]),
        frozenset(folded["shared"]),
        folded["charge"],
        weight,
        folded["distinct"],
    )


_JSON_TEXT_KEY = ('json-text',)


def json_array_text(rows: Any) -> str:
    """``json.dumps(rows, ensure_ascii=False)``, encoding each settled row once.

    With the default separators a JSON array is ``[`` + the items' own
    encodings joined by ``, `` + ``]``. A settled row keeps its text in its
    memo slot, so a growing row list re-encodes only its live rows.
    """
    if type(rows) not in _LIST_KINDS:
        return json.dumps(rows, ensure_ascii=False)
    parts = []
    for row in rows:
        if type(row) is SettledDict:
            text = memo_get(row, _JSON_TEXT_KEY)
            if text is None:
                text = memo_put(row, _JSON_TEXT_KEY, json.dumps(row, ensure_ascii=False))
        else:
            text = json.dumps(row, ensure_ascii=False)
        parts.append(text)
    return '[' + ', '.join(parts) + ']'


def _keep_alive_during_copy(value, memo):
    try:
        memo[id(memo)].append(value)
    except KeyError:
        memo[id(memo)] = [value]


class _SharingCopy:
    """Detach a graph, sharing settled rows and charging each one once.

    For graphs without settled rows the JSON and charge are exactly those of
    ``lib.utils.fast_deepcopy_with_retained_bytes``: builtin dicts/lists are
    copied inline, atoms and immutable value subclasses are shared and
    charged once by identity, and any other type falls back to
    ``copy.deepcopy`` followed by a re-measure of the reachable result. A
    settled row is a shared leaf whose standalone charge
    (``settled_retained_bytes``) is added once per graph. A ``derive_rows``
    list named in ``derived_rows`` shares its reused outputs and adds their
    memoized charge without visiting them.
    """

    def __init__(self, measure: bool, derived_rows=None, *, defer_atoms=False):
        self.measure = measure
        self.memo: dict = {}
        self.seen: set = set()
        self.retained_bytes = _DETACHED_GRAPH_OVERHEAD_BYTES
        self.used_fallback = False
        self.derived_rows = derived_rows
        # Atoms whose size is read later: serializing a frame (orjson) before
        # it is enqueued attaches a cached UTF-8 form to non-ASCII text.
        self.atoms = [] if defer_atoms else None

    def _charge_atom(self, value):
        if self.atoms is None:
            self.retained_bytes += sys.getsizeof(value)
        else:
            self.atoms.append(value)

    def copy_frame(self, frame):
        """Copy a dict root; its own size and direct items are charged later."""
        result = {}
        memo = self.memo
        memo[id(frame)] = result
        _keep_alive_during_copy(frame, memo)
        copy_value = self.copy
        for key, child in frame.items():
            if type(key) not in _ATOMIC_TYPES:
                key = copy_value(key)
            kind = type(child)
            if not (kind in _ATOMIC_TYPES or kind is SettledDict or kind is SettledList
                    or isinstance(child, _IMMUTABLE_VALUE_BASES)):
                child = copy_value(child)
            result[key] = child
        return result

    def _copy_derived_rows(self, value, derived):
        memo = self.memo
        # Appending item by item allocates exactly as the row-by-row copy does.
        result = [row for row in value]
        memo[id(value)] = result
        _keep_alive_during_copy(value, memo)
        if self.measure:
            self.seen.add(id(result))
            self.seen |= derived.shared
            self.retained_bytes += derived.charge + sys.getsizeof(result)
        for position in derived.live:
            result[position] = self.copy(value[position])
        return result

    def copy(self, value):
        kind = type(value)
        identity = id(value)
        seen = self.seen
        if kind in _ATOMIC_TYPES:
            if self.measure and identity not in seen:
                seen.add(identity)
                self._charge_atom(value)
            return value
        if kind is SettledDict or kind is SettledList:
            if self.measure and identity not in seen:
                seen.add(identity)
                self.retained_bytes += settled_retained_bytes(value)
            return value
        if isinstance(value, _IMMUTABLE_VALUE_BASES):
            # A value subclass (canonical tool-result text) is immutable and
            # serializes as its base value. A generic deepcopy would charge an
            # equal-sized twin and then re-walk the whole graph.
            if self.measure and identity not in seen:
                seen.add(identity)
                self._charge_atom(value)
            return value
        memo = self.memo
        if identity in memo:
            return memo[identity]
        getsize = sys.getsizeof
        charge = 0
        measure = self.measure
        atoms = self.atoms
        if kind is dict:
            result = {}
            memo[identity] = result
            _keep_alive_during_copy(value, memo)
            if measure:
                seen.add(id(result))
            for key, child in value.items():
                if type(key) not in _ATOMIC_TYPES:
                    key = self.copy(key)
                elif measure and id(key) not in seen:
                    seen.add(id(key))
                    if atoms is None:
                        charge += getsize(key)
                    else:
                        atoms.append(key)
                if type(child) not in _ATOMIC_TYPES:
                    child = self.copy(child)
                elif measure and id(child) not in seen:
                    seen.add(id(child))
                    if atoms is None:
                        charge += getsize(child)
                    else:
                        atoms.append(child)
                result[key] = child
            if measure:
                self.retained_bytes += charge + getsize(result)
            return result
        if kind is list:
            derived = self.derived_rows.get(identity) if self.derived_rows else None
            if derived is not None and (not measure or seen.isdisjoint(derived.shared)):
                return self._copy_derived_rows(value, derived)
            result = []
            memo[identity] = result
            _keep_alive_during_copy(value, memo)
            if measure:
                seen.add(id(result))
            append = result.append
            for child in value:
                child_kind = type(child)
                if child_kind is SettledDict:
                    # Shared settled rows dominate long histories.
                    if measure and id(child) not in seen:
                        seen.add(id(child))
                        charge += settled_retained_bytes(child)
                elif child_kind not in _ATOMIC_TYPES:
                    child = self.copy(child)
                elif measure and id(child) not in seen:
                    seen.add(id(child))
                    if atoms is None:
                        charge += getsize(child)
                    else:
                        atoms.append(child)
                append(child)
            if measure:
                self.retained_bytes += charge + getsize(result)
            return result
        self.used_fallback = True
        return copy.deepcopy(value, memo)


def _charge_unseen(values, seen) -> int:
    """Charge what ``values`` reach and ``seen`` lacks, adding it to ``seen``.

    The identity walk of ``retained_graph_bytes``, stopping at settled rows,
    which count their standalone size once.
    """
    pending = list(values)
    total = 0
    while pending:
        item = pending.pop()
        identity = id(item)
        if identity in seen:
            continue
        seen.add(identity)
        kind = type(item)
        if kind is SettledDict or kind is SettledList:
            total += settled_retained_bytes(item)
            continue
        total += sys.getsizeof(item)
        if isinstance(item, dict):
            pending.extend(item.keys())
            pending.extend(item.values())
        elif isinstance(item, (list, tuple)):
            pending.extend(item)
    return total


def _retained_bytes_sharing_settled(value) -> int:
    """``retained_graph_bytes`` that stops at settled rows (charged once)."""
    return _DETACHED_GRAPH_OVERHEAD_BYTES + _charge_unseen((value,), set())


def detach_sharing_settled(value: Any, *, measure: bool = True, derived_rows=None):
    """Return ``(detached, retained_bytes)`` sharing settled rows by reference.

    Unsettled structure is copied exactly as ``fast_deepcopy`` copies it.
    ``retained_bytes`` is zero when ``measure`` is false. ``derived_rows``
    maps ``id(rows)`` of ``derive_rows`` lists inside ``value`` to their memo;
    their reused outputs are shared and charged without being visited, with
    the charge the row-by-row copy computes.
    """
    owner = _SharingCopy(measure, derived_rows)
    result = owner.copy(value)
    if not measure:
        return result, 0
    if owner.used_fallback:
        return result, _retained_bytes_sharing_settled(result)
    return result, owner.retained_bytes


class FrameCharge:
    """The retained charge of one detached event frame, completed at enqueue.

    The copy charges the containers below the frame root while visiting them
    and keeps the atoms it met. ``complete`` measures those atoms, then the
    root and its direct keys and values as they are at that point, so fields
    the producer stamps on the root after detachment (event sequence,
    envelope identity, execution clock) and text that serialization grew are
    charged exactly as a fresh walk of the final frame charges them, without
    walking it again.
    """

    __slots__ = ('_frame', '_owner')

    def __init__(self, frame, owner):
        self._frame = frame
        self._owner = owner

    def complete(self, *beside) -> tuple[int, int]:
        """Return ``(frame_bytes, total_bytes)``; call once, when enqueuing.

        ``frame_bytes`` charges the frame alone. ``total_bytes`` also charges
        ``beside`` once by identity against it, as ``retained_graph_bytes(
        frame, *beside)`` does; settled rows count their standalone size once.
        """
        owner, self._owner = self._owner, None
        if owner.used_fallback:
            # A generic deepcopy hook may merge keys or alias arbitrary
            # objects: charge the final reachable frame instead.
            owner.seen = set()
            owner.retained_bytes = _DETACHED_GRAPH_OVERHEAD_BYTES
            owner.atoms = ()
        frame_bytes = (owner.retained_bytes + sum(map(sys.getsizeof, owner.atoms))
                       + _charge_unseen((self._frame,), owner.seen))
        return frame_bytes, frame_bytes + _charge_unseen(beside, owner.seen)


def detach_frame_sharing_settled(frame: dict) -> tuple[dict, FrameCharge]:
    """Detach an event frame like ``detach_sharing_settled`` in one measured visit.

    Returns ``(detached, charge)``; ``charge.complete(*beside)`` yields its
    retained bytes once the producer has finished stamping the frame root.
    """
    owner = _SharingCopy(True, defer_atoms=True)
    detached = owner.copy_frame(frame)
    return detached, FrameCharge(detached, owner)
