"""Settled Turn-projection rows: deep-immutable history shared by reference (stdlib-only)."""

from __future__ import annotations

import atexit
import copy
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
from itertools import count, islice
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
from typing import Any

_json_dumps, _json_loads = json.dumps, json.loads
_PKG_DIR = Path(__file__).resolve().parent
_RUST_DIR = _PKG_DIR.parents[1] / "packages" / "tofu-conversation-sync"
_BIN_NAME = "tofu-conversation-sync-cli.exe" if sys.platform == "win32" else "tofu-conversation-sync-cli"
_DERIVE_LOCK = threading.Lock()
_DERIVE_PROC: subprocess.Popen | None = None
_DERIVE_BIN = ""
_DERIVE_PID = 0
_DERIVE_REQ = count(1)


def _rust_sources_mtime() -> float:
    files = [p for p in (_RUST_DIR / "Cargo.toml", _RUST_DIR / "Cargo.lock") if p.is_file()]
    src = _RUST_DIR / "src"
    if src.is_dir():
        files.extend(src.rglob("*.rs"))
    return max((p.stat().st_mtime for p in files), default=0.0)


def _is_fresh_exec(path: Path, sources_mtime: float) -> bool:
    if not (path.is_file() and os.access(path, os.X_OK)):
        return False
    try:
        return sources_mtime <= 0.0 or path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


try:
    import tofu_conversation_sync as _imported_native
except ImportError:
    _imported_native = None

_ext_file = getattr(_imported_native, "__file__", None) if _imported_native is not None else None
_src_mtime = _rust_sources_mtime() if _ext_file else 0.0
_native = (
    None
    if _imported_native is None or not hasattr(_imported_native, "derive_rows") or (
        _src_mtime > 0.0 and shutil.which("cargo") is not None and _ext_file
        and Path(_ext_file).is_file() and Path(_ext_file).stat().st_mtime < _src_mtime
    )
    else _imported_native
)


def _resolve_derive_bin() -> str:
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which("tofu-conversation-sync-cli")
    if on_path and _is_fresh_exec(Path(on_path), sources_mtime):
        return on_path
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode("utf-8")).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f"tofu-conversation-sync-cli-rust-cache-{repo_hash}"
    bundled = _PKG_DIR / "_bin" / _BIN_NAME
    for cand in (bundled, _RUST_DIR / "target" / "release" / _BIN_NAME, _RUST_DIR / "target" / "debug" / _BIN_NAME,
                 cache_dir / "release" / _BIN_NAME, cache_dir / "debug" / _BIN_NAME):
        if _is_fresh_exec(cand, sources_mtime):
            return str(cand)
    cargo = shutil.which("cargo")
    if cargo and (_RUST_DIR / "Cargo.toml").is_file():
        cache_dir.mkdir(parents=True, exist_ok=True)
        built = cache_dir / "debug" / _BIN_NAME
        with (cache_dir / ".tofu-conversation-sync-cli-build.lock").open("a+", encoding="utf-8") as lock_file:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
            try:
                for profile in ("release", "debug"):
                    if _is_fresh_exec(cache_dir / profile / _BIN_NAME, sources_mtime):
                        return str(cache_dir / profile / _BIN_NAME)
                subprocess.run(
                    [cargo, "build", "--locked", "--offline", "--no-default-features",
                     "--target-dir", str(cache_dir), "--bin", "tofu-conversation-sync-cli"],
                    cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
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
    global _DERIVE_PROC, _DERIVE_BIN, _DERIVE_PID
    proc, _DERIVE_PROC, _DERIVE_BIN, _DERIVE_PID = _DERIVE_PROC, None, "", 0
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


def _reset_derive_after_fork() -> None:
    global _DERIVE_LOCK, _DERIVE_PROC, _DERIVE_BIN, _DERIVE_PID
    _DERIVE_LOCK, _DERIVE_PROC, _DERIVE_BIN, _DERIVE_PID = threading.Lock(), None, "", 0


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_derive_after_fork)
atexit.register(_close_derive_proc)


def _rust_derive_call(payload: dict[str, Any]) -> Any:
    global _DERIVE_PROC, _DERIVE_BIN, _DERIVE_PID
    line = _json_dumps({"id": next(_DERIVE_REQ), "op": "derived_rows", "payload": payload})
    raw = ""
    with _DERIVE_LOCK:
        for attempt in range(2):
            binary, pid = _resolve_derive_bin(), os.getpid()
            if _DERIVE_PROC is None or _DERIVE_PROC.poll() is not None or _DERIVE_BIN != binary or _DERIVE_PID != pid:
                _close_derive_proc()
                _DERIVE_PROC = subprocess.Popen([binary, "jsonl"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                                stderr=subprocess.DEVNULL, text=True, encoding="utf-8", bufsize=1)
                _DERIVE_BIN, _DERIVE_PID = binary, pid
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
            if raw:
                break
            _close_derive_proc()
            if attempt == 1:
                raise RuntimeError("tofu-conversation-sync-cli exited during derived_rows")
        else:
            raise RuntimeError("tofu-conversation-sync-cli failed for derived_rows")
    resp = _json_loads(raw)
    if not resp.get("ok"):
        raise ValueError(resp.get("error") or "derived_rows failed")
    return resp["result"]


__all__ = [
    "DerivedRows", "FrameCharge", "SettledDict", "SettledList", "SettledRowMutation",
    "UnsettleableValue", "compact_json_bytes", "derive_rows", "is_exact_json",
    "detach_frame_sharing_settled", "detach_sharing_settled", "interchangeable",
    "is_settled", "json_array_text", "memo_get", "memo_put", "rows_memo",
    "run_memo_get", "run_memo_put", "settle", "settle_items", "settle_or_none",
    "settle_unless_same", "settled_prefix", "settled_retained_bytes",
    "settled_run_length", "SettledPrefix", "store_settled_prefix",
]

_ATOMIC_TYPES = frozenset({type(None), bool, int, float, complex, str, bytes})
_IMMUTABLE_VALUE_BASES = (str, int, float, complex, bytes)
_EXACT_JSON_ATOMS = frozenset({str, int, bool, type(None)})
_DETACHED_GRAPH_OVERHEAD_BYTES = 1024
_MISSING, _SAME = object(), object()
_EXACT_JSON_KEY, _RETAINED_KEY, _JSON_BYTES_KEY, _JSON_TEXT_KEY = ("settled-rows", "exact-json"), ("retained-bytes",), ("compact-json-bytes",), ("json-text",)


class SettledRowMutation(TypeError):
    """A settled row was changed in place; replace it copy-on-write instead."""


class UnsettleableValue(TypeError):
    """The value holds a mutable non-JSON object, so it cannot settle."""


def _refuse(self, *_args, **_kwargs):
    raise SettledRowMutation(f"settled {type(self).__name__} rows are immutable; replace the row copy-on-write (dict(row) / list(row)) instead of editing it in place")


class SettledDict(dict):
    __slots__ = ("_memo",)

    def __new__(cls, *args, **kwargs):
        return dict(*args, **kwargs) if args or kwargs else dict.__new__(cls)

    def __init__(self, *args, **kwargs):
        if args or kwargs:
            _refuse(self)
        self._memo = None

    __setitem__ = __delitem__ = __ior__ = clear = pop = popitem = setdefault = update = _refuse

    def __copy__(self):
        return dict(self)

    def __deepcopy__(self, memo):
        result: dict = {}
        memo[id(self)] = result
        for k, v in dict.items(self):
            result[copy.deepcopy(k, memo)] = copy.deepcopy(v, memo)
        return result

    def __reduce_ex__(self, _protocol):
        return dict, (dict(self),)


class SettledList(list):
    __slots__ = ("_memo",)

    def __new__(cls, *args):
        return list(*args) if args else list.__new__(cls)

    def __init__(self, *args):
        if args:
            _refuse(self)
        self._memo = None

    __setitem__ = __delitem__ = __iadd__ = __imul__ = append = extend = insert = pop = remove = clear = sort = reverse = _refuse

    def __copy__(self):
        return list(self)

    def __deepcopy__(self, memo):
        result: list = []
        memo[id(self)] = result
        result.extend(copy.deepcopy(v, memo) for v in self)
        return result

    def __reduce_ex__(self, _protocol):
        return list, (list(self),)


_SETTLED_TYPES, _DICT_KINDS, _LIST_KINDS = (SettledDict, SettledList), (dict, SettledDict), (list, SettledList)
_SHARED_KINDS = _ATOMIC_TYPES | {SettledDict, SettledList}
_dict_setitem, _list_append = dict.__setitem__, list.append


def is_settled(value: Any) -> bool:
    kind = type(value)
    return kind is SettledDict or kind is SettledList


def _settle(value, memo):
    kind = type(value)
    if kind in _SHARED_KINDS:
        return value
    identity = id(value)
    if (settled := memo.get(identity)) is not None:
        return settled
    if kind is dict:
        result = memo[identity] = SettledDict()
        for k, child in value.items():
            if type(k) not in _ATOMIC_TYPES and not isinstance(k, _IMMUTABLE_VALUE_BASES):
                raise UnsettleableValue(f"unsettleable key {type(k).__name__}")
            _dict_setitem(result, k, child if type(child) in _SHARED_KINDS else _settle(child, memo))
        return result
    if kind is list:
        result = memo[identity] = SettledList()
        for child in value:
            _list_append(result, child if type(child) in _SHARED_KINDS else _settle(child, memo))
        return result
    if kind is tuple:
        children = tuple(_settle(child, memo) for child in value)
        result = value if all(new is old for new, old in zip(children, value)) else children
        memo[identity] = result
        return result
    if isinstance(value, _IMMUTABLE_VALUE_BASES):
        return value
    raise UnsettleableValue(f"unsettleable value {kind.__name__}")


def settle(value: Any) -> Any:
    return _settle(value, {})


def settle_or_none(value: Any) -> Any:
    try:
        return _settle(value, {})
    except UnsettleableValue:
        return None


def settle_items(values: Any, *, previous: Any = ()) -> Any:
    if not isinstance(values, list):
        return values
    prev = previous if isinstance(previous, list) else ()
    out = []
    for i, item in enumerate(values):
        prior = prev[i] if i < len(prev) else None
        if is_settled(prior) and interchangeable(prior, item):
            out.append(prior)
        else:
            settled = settle_or_none(item)
            out.append(item if settled is None else settled)
    return out


def interchangeable(left: Any, right: Any) -> bool:
    if left is right:
        return True
    kind, other = type(left), type(right)
    if kind in _DICT_KINDS and other in _DICT_KINDS:
        if len(left) != len(right):
            return False
        for (lk, lv), (rk, rv) in zip(dict.items(left), dict.items(right)):
            if not (lk is rk or interchangeable(lk, rk)):
                return False
            if lv is rv:
                continue
            vk = type(lv)
            if vk in (str, int, bool):
                if vk is type(rv) and lv == rv:
                    continue
                return False
            if not interchangeable(lv, rv):
                return False
        return True
    if (kind in _LIST_KINDS and other in _LIST_KINDS) or (kind is tuple and other is tuple):
        return len(left) == len(right) and all(a is b or interchangeable(a, b) for a, b in zip(left, right))
    if kind is not other or kind not in _ATOMIC_TYPES:
        return False
    return repr(left) == repr(right) if kind is float else left == right


def settle_unless_same(row: Any, result: Any) -> Any:
    return row if interchangeable(result, row) else _settle(result, {})


def memo_get(row: Any, key: Any, default: Any = None) -> Any:
    memo = row._memo
    if memo is None or (value := memo.get(key, _MISSING)) is _MISSING:
        return default
    return row if value is _SAME else value


def memo_put(row: Any, key: Any, value: Any) -> Any:
    memo = row._memo
    if memo is None:
        memo = row._memo = {}
    memo[key] = _SAME if value is row else value
    return value


class _RunMemo:
    __slots__ = ("rest", "value")

    def __init__(self, rest, value):
        self.rest, self.value = rest, value


def run_memo_get(rows: Any, key: Any) -> tuple[int, Any]:
    if not rows or not is_settled(first := rows[0]) or (run := memo_get(first, key)) is None:
        return 0, None
    rest = run.rest
    if len(rows) <= len(rest) or not all(map(operator.is_, rest, islice(rows, 1, None))):
        return 0, None
    return len(rest) + 1, run.value


def run_memo_put(rows: Any, length: int, key: Any, value: Any) -> Any:
    if length > 1:
        memo_put(rows[0], key, _RunMemo(tuple(islice(rows, 1, length)), value))
    return value


class SettledPrefix:
    __slots__ = ("rest", "states", "settings", "payload")

    def __init__(self, rest, states, settings=None, payload=None):
        self.rest, self.states, self.settings, self.payload = rest, states, settings, payload

    def __reduce_ex__(self, _protocol):
        return type(None), ()


def settled_prefix(rows: Any, key: Any) -> tuple[SettledPrefix | None, int]:
    if (type(rows) not in _LIST_KINDS and type(rows) is not tuple) or not rows or not is_settled(first := rows[0]):
        return None, 0
    if (held := memo_get(first, key)) is None:
        return None, 0
    rest = held.rest
    width = min(len(rows) - 1, len(rest))
    same = list(map(operator.is_, islice(rows, 1, width + 1), rest))
    try:
        return held, same.index(False) + 1
    except ValueError:
        return held, width + 1


def settled_run_length(rows: Any, start: int = 0) -> int:
    for i in range(start, len(rows)):
        if not is_settled(rows[i]):
            return i
    return len(rows)


def store_settled_prefix(rows: Any, key: Any, states: tuple, *, settings: Any = None, payload: Any = None) -> None:
    if states:
        memo_put(rows[0], key, SettledPrefix(tuple(islice(rows, 1, len(states))), states, settings, payload))


def rows_memo(rows: Any, key: Any, compute: Any) -> Any:
    rows = tuple(rows)
    if not rows or not all(map(is_settled, rows)):
        return compute()
    if len(rows) == 1:
        if (held := memo_get(rows[0], (key, "single"))) is None:
            held = memo_put(rows[0], (key, "single"), (compute(),))
        return held[0]
    run_key = (key, len(rows))
    length, held = run_memo_get(rows, run_key)
    if length != len(rows):
        held = run_memo_put(rows, len(rows), run_key, (compute(),))
    return held[0]


def is_exact_json(row: Any) -> bool:
    if (exact := memo_get(row, _EXACT_JSON_KEY)) is None:
        try:
            exact = _is_exact_json(row)
        except RecursionError:
            return False
        memo_put(row, _EXACT_JSON_KEY, exact)
    return exact


def _is_exact_json(value: Any) -> bool:
    kind = type(value)
    if kind is SettledDict:
        return all(type(k) is str and _is_exact_json(v) for k, v in dict.items(value))
    if kind is SettledList:
        return all(map(_is_exact_json, value))
    return kind in _EXACT_JSON_ATOMS or (kind is float and math.isfinite(value))


def _walk_bytes(values, seen: set[int], *, stop_at_settled: bool) -> int:
    pending, total = list(values), 0
    while pending:
        item = pending.pop()
        identity = id(item)
        if identity in seen:
            continue
        seen.add(identity)
        if stop_at_settled and is_settled(item):
            total += settled_retained_bytes(item)
            continue
        total += sys.getsizeof(item)
        if isinstance(item, dict):
            pending.extend(item.keys())
            pending.extend(item.values())
        elif isinstance(item, (list, tuple)):
            pending.extend(item)
    return total


def settled_retained_bytes(row: Any) -> int:
    if (charge := memo_get(row, _RETAINED_KEY)) is not None:
        return charge
    return memo_put(row, _RETAINED_KEY, _walk_bytes((row,), set(), stop_at_settled=False))


def _encoded_bytes(value) -> int:
    return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


def compact_json_bytes(document: Any, *, row_fields: tuple = ()) -> int:
    settled_by_field = {
        f: settled for f in row_fields
        if type(rows := document.get(f)) in _LIST_KINDS and (settled := [r for r in rows if type(r) is SettledDict])
    }
    if not settled_by_field:
        return _encoded_bytes(document)
    reduced, total = dict(document), 0
    for f, settled in settled_by_field.items():
        plain = [r for r in document[f] if type(r) is not SettledDict]
        reduced[f] = plain
        total += len(settled) if plain else len(settled) - 1
        for row in settled:
            size = memo_get(row, _JSON_BYTES_KEY)
            if size is None:
                size = memo_put(row, _JSON_BYTES_KEY, _encoded_bytes(row))
            total += size
    return total + _encoded_bytes(reduced)


class DerivedRows:
    __slots__ = ("inputs", "outputs", "live", "shared", "charge", "weight", "distinct")

    def __init__(self, inputs, outputs, live, shared, charge, weight, distinct):
        self.inputs, self.outputs, self.live, self.shared = inputs, outputs, live, shared
        self.charge, self.weight, self.distinct = charge, weight, distinct

    def __reduce_ex__(self, _protocol):
        return type(None), ()


def derive_rows(rows, derive, previous: DerivedRows | None = None, *, weigh=None):
    if _native is not None:
        return _native.derive_rows(rows, derive, previous, weigh, is_settled, settled_retained_bytes)
    rows = list(rows)
    plan = _rust_derive_call({
        "action": "plan", "input_ids": [id(r) for r in rows],
        "prev_input_ids": [id(r) for r in previous.inputs] if previous is not None else None,
        "prev_live": list(previous.live) if previous is not None else [],
        "prev_distinct": bool(previous.distinct) if previous is not None else True,
    })
    mode, positions = plan["mode"], plan["positions"]
    if mode == "noop":
        derived = list(previous.outputs)
        for pos, out in zip(positions, derive([rows[i] for i in positions]) if positions else ()):
            derived[pos] = out
        return derived, previous
    if mode == "full":
        derived, removed_ids, removed_bytes, initial_shared, initial_charge, initial_distinct, weight = list(derive(rows)), [], [], [], 0, True, 0
    else:
        removed = [previous.outputs[i] for i in plan["removed_output_indices"]]
        removed_ids, removed_bytes = [id(x) for x in removed], [settled_retained_bytes(x) for x in removed]
        initial_shared, initial_charge, initial_distinct = list(previous.shared), previous.charge, bool(previous.distinct)
        weight = previous.weight - (sum(map(weigh, removed)) if weigh is not None and removed else 0)
        derived = list(islice(previous.outputs, plan["offset"], None)) + rows[plan["kept"]:]
        for pos, out in zip(positions, derive([rows[i] for i in positions])):
            derived[pos] = out
    in_s, out_s = [is_settled(rows[p]) for p in positions], [is_settled(derived[p]) for p in positions]
    folded = _rust_derive_call({
        "action": "fold", "positions": positions, "output_ids": [id(derived[p]) for p in positions],
        "input_settled": in_s, "output_settled": out_s,
        "output_bytes": [settled_retained_bytes(derived[p]) if (out_s[i] and in_s[i]) else 0 for i, p in enumerate(positions)],
        "removed_output_ids": removed_ids, "removed_output_bytes": removed_bytes,
        "initial_shared": initial_shared, "initial_charge": initial_charge, "initial_distinct": initial_distinct,
    })
    if weigh is not None:
        weight += sum(weigh(derived[p]) for p in folded["weighed_positions"])
    return derived, DerivedRows(tuple(rows), tuple(derived), tuple(folded["live"]), frozenset(folded["shared"]), folded["charge"], weight, folded["distinct"])


def json_array_text(rows: Any) -> str:
    if type(rows) not in _LIST_KINDS:
        return json.dumps(rows, ensure_ascii=False)
    parts = []
    for row in rows:
        if type(row) is SettledDict:
            if (text := memo_get(row, _JSON_TEXT_KEY)) is None:
                text = memo_put(row, _JSON_TEXT_KEY, json.dumps(row, ensure_ascii=False))
        else:
            text = json.dumps(row, ensure_ascii=False)
        parts.append(text)
    return "[" + ", ".join(parts) + "]"


def _keep_alive(value, memo):
    memo.setdefault(id(memo), []).append(value)


class _SharingCopy:
    def __init__(self, measure: bool, derived_rows=None, *, defer_atoms: bool = False):
        self.measure, self.memo, self.seen = measure, {}, set()
        self.retained_bytes, self.used_fallback, self.derived_rows = _DETACHED_GRAPH_OVERHEAD_BYTES, False, derived_rows
        self.atoms = [] if defer_atoms else None

    def _charge_atom(self, value) -> None:
        if self.atoms is None:
            self.retained_bytes += sys.getsizeof(value)
        else:
            self.atoms.append(value)

    def copy_frame(self, frame):
        result: dict = {}
        self.memo[id(frame)] = result
        _keep_alive(frame, self.memo)
        for k, child in frame.items():
            if type(k) not in _ATOMIC_TYPES:
                k = self.copy(k)
            if type(child) not in _SHARED_KINDS and not isinstance(child, _IMMUTABLE_VALUE_BASES):
                child = self.copy(child)
            result[k] = child
        return result

    def copy(self, value):
        kind, identity, seen = type(value), id(value), self.seen
        if kind in _ATOMIC_TYPES or isinstance(value, _IMMUTABLE_VALUE_BASES):
            if self.measure and identity not in seen:
                seen.add(identity)
                self._charge_atom(value)
            return value
        if kind is SettledDict or kind is SettledList:
            if self.measure and identity not in seen:
                seen.add(identity)
                self.retained_bytes += settled_retained_bytes(value)
            return value
        memo = self.memo
        if identity in memo:
            return memo[identity]
        measure, atoms, getsize, charge = self.measure, self.atoms, sys.getsizeof, 0
        if kind is dict:
            result: dict = {}
            memo[identity] = result
            _keep_alive(value, memo)
            if measure:
                seen.add(id(result))
            for k, child in value.items():
                if type(k) not in _ATOMIC_TYPES:
                    k = self.copy(k)
                elif measure and id(k) not in seen:
                    seen.add(id(k))
                    if atoms is None:
                        charge += getsize(k)
                    else:
                        atoms.append(k)
                if type(child) not in _ATOMIC_TYPES:
                    child = self.copy(child)
                elif measure and id(child) not in seen:
                    seen.add(id(child))
                    if atoms is None:
                        charge += getsize(child)
                    else:
                        atoms.append(child)
                result[k] = child
            if measure:
                self.retained_bytes += charge + getsize(result)
            return result
        if kind is list:
            derived = self.derived_rows.get(identity) if self.derived_rows else None
            if derived is not None and (not measure or seen.isdisjoint(derived.shared)):
                result_list = [row for row in value]
                memo[identity] = result_list
                _keep_alive(value, memo)
                if measure:
                    seen.add(id(result_list))
                    seen |= derived.shared
                    self.retained_bytes += derived.charge + getsize(result_list)
                for pos in derived.live:
                    result_list[pos] = self.copy(value[pos])
                return result_list
            result_list = []
            memo[identity] = result_list
            _keep_alive(value, memo)
            if measure:
                seen.add(id(result_list))
            for child in value:
                ck = type(child)
                if ck is SettledDict:
                    if measure and id(child) not in seen:
                        seen.add(id(child))
                        charge += settled_retained_bytes(child)
                elif ck not in _ATOMIC_TYPES:
                    child = self.copy(child)
                elif measure and id(child) not in seen:
                    seen.add(id(child))
                    if atoms is None:
                        charge += getsize(child)
                    else:
                        atoms.append(child)
                result_list.append(child)
            if measure:
                self.retained_bytes += charge + getsize(result_list)
            return result_list
        self.used_fallback = True
        return copy.deepcopy(value, memo)


def detach_sharing_settled(value: Any, *, measure: bool = True, derived_rows=None):
    owner = _SharingCopy(measure, derived_rows)
    result = owner.copy(value)
    if not measure:
        return result, 0
    return result, (_DETACHED_GRAPH_OVERHEAD_BYTES + _walk_bytes((result,), set(), stop_at_settled=True)) if owner.used_fallback else owner.retained_bytes


class FrameCharge:
    __slots__ = ("_frame", "_owner")

    def __init__(self, frame, owner):
        self._frame, self._owner = frame, owner

    def complete(self, *beside) -> tuple[int, int]:
        owner, self._owner = self._owner, None
        if owner.used_fallback:
            owner.seen, owner.retained_bytes, owner.atoms = set(), _DETACHED_GRAPH_OVERHEAD_BYTES, ()
        frame_bytes = owner.retained_bytes + sum(map(sys.getsizeof, owner.atoms)) + _walk_bytes((self._frame,), owner.seen, stop_at_settled=True)
        return frame_bytes, frame_bytes + _walk_bytes(beside, owner.seen, stop_at_settled=True)


def detach_frame_sharing_settled(frame: dict) -> tuple[dict, FrameCharge]:
    owner = _SharingCopy(True, defer_atoms=True)
    detached = owner.copy_frame(frame)
    return detached, FrameCharge(detached, owner)
