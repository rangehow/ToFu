"""Tier 2 tiktoken backend with Rust-owned encoding selection and digest cache."""

from __future__ import annotations

import json
import threading
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from itertools import islice
from typing import Any, Optional

from runtime_guards import resolve_resource_budget

from lib.conversation_sync.settled_rows import (
    SettledDict, memo_get, memo_put, settled_prefix, settled_run_length, store_settled_prefix,
)
from lib.log import get_logger
from lib.tool_results import _rust_bridge
from lib.utils import sha256_holding_gil, update_holding_gil

from .base import (
    PER_MESSAGE_TOKENS,
    REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY,
    REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_MAX,
    TokenCounter,
    count_images,
    iter_message_texts,
    replays_opaque_reasoning,
    _IMAGE_TOKENS_DEFAULT,
    _STRUCTURAL_OVERHEAD_TOKENS,
)
from . import tiktoken_vocabulary
from .heuristic import cheap_estimate_text as _cheap_estimate_text

logger = get_logger(__name__)

_encoders: dict[str, Any] = {}
_available: Optional[bool] = None
_failed_encodings: dict[str, str] = {}
_load_locks = {name: threading.Lock() for name in tiktoken_vocabulary.VOCABULARIES}

_TEXT_COUNT_CACHE_MIN_CHARS = 4_096
_TEXT_COUNT_REUSABLE_MIN_CHARS = 512
_TEXT_COUNT_CACHE_CAPACITY = resolve_resource_budget(
    'TOFU_TOKEN_COUNT_CACHE_CAPACITY', maximum=4_096)
_HEURISTIC_CACHE_SCOPE = 'entropy-heuristic/v1'
_TOKENIZER_CACHE_SCOPES = ('o200k_base', 'cl100k_base')


@dataclass(frozen=True, slots=True)
class _TextCountCacheEntry:
    exact_tokens: int | None = None
    heuristic_tokens: int | None = None


class _RustTextCountCacheView:
    """Content-free view over the pure-Rust LRU text-count digest cache."""

    def _keys(self) -> list[tuple[str, int, bytes]]:
        rows = _rust_bridge.call('tc_text_cache_keys')
        return [(str(s), int(n), bytes.fromhex(h)) for s, n, h in rows]

    def __len__(self) -> int:
        return len(self._keys())

    def __bool__(self) -> bool:
        return len(self) > 0

    def __iter__(self):
        return iter(self._keys())

    def __repr__(self) -> str:
        return f'_RustTextCountCacheView({self._keys()!r})'


_text_count_cache = _RustTextCountCacheView()


def _get_encoder(name: str):
    """Return a loaded encoder, or None if tiktoken is missing or ``name`` failed to load."""
    global _available
    from .native import scoped_native_encoder
    native = scoped_native_encoder(name)
    if native is not None:
        return native
    encoder = _encoders.get(name)
    if encoder is not None:
        return encoder
    if _available is False or name in _failed_encodings:
        return None
    with _load_locks[name]:
        encoder = _encoders.get(name)
        if encoder is not None:
            return encoder
        if _available is False or name in _failed_encodings:
            return None
        try:
            encoder = tiktoken_vocabulary.load_encoding(name)
        except ImportError:
            logger.info('[TokenCounter] tiktoken not installed — Tier 2 unavailable')
            _available = False
            return None
        except Exception as e:
            _failed_encodings[name] = f'{type(e).__name__}: {e}'
            logger.warning('[TokenCounter] loading the shipped %s vocabulary failed; '
                           'not retried until restart: %s', name, e)
            return None
        _encoders[name] = encoder
        _available = True
        return encoder


def encoding_for_model(model: str) -> str:
    """Pick the best tiktoken encoding for a model id."""
    return str(_rust_bridge.call('tc_encoding_for_model', {'model': model or ''}))


def _text_digest(text: str) -> bytes:
    return sha256_holding_gil(text.encode('utf-8', errors='surrogatepass')).digest()


def _cache_params(text: str, *, reusable: bool, digest: bytes | None = None) -> tuple[int, str] | None:
    min_chars = _TEXT_COUNT_REUSABLE_MIN_CHARS if reusable else _TEXT_COUNT_CACHE_MIN_CHARS
    if len(text) < min_chars:
        return None
    d = _text_digest(text) if digest is None else digest
    return len(text), d.hex()


def count_text(text: str, model: str = '', *, reusable: bool = False) -> int:
    if not text:
        return 0
    encoding = encoding_for_model(model)
    params = _cache_params(text, reusable=reusable)
    if params is not None:
        cached = _rust_bridge.call(
            'tc_text_cache_lookup_exact',
            {'scope': encoding, 'char_len': params[0], 'digest_hex': params[1]},
        )
        if cached is not None:
            return int(cached)
    enc = _get_encoder(encoding)
    if enc is None:
        return 0
    try:
        from .native import NativeTextEncoder
        result = (enc.count_text(text) if isinstance(enc, NativeTextEncoder)
                  else len(enc.encode(text, disallowed_special=())))
    except Exception as e:
        logger.debug('[TokenCounter] tiktoken encode failed: %s', e)
        return 0
    if params is not None:
        _rust_bridge.call(
            'tc_text_cache_put_exact',
            {
                'scope': encoding,
                'char_len': params[0],
                'digest_hex': params[1],
                'exact_tokens': result,
                'capacity': max(1, int(_TEXT_COUNT_CACHE_CAPACITY)),
            },
        )
    return result


def cached_cheap_estimate_text(text: str, *, reusable: bool = False) -> int:
    if not text:
        return 0
    view = _ACTIVE_ESTIMATE_VIEW.get()
    if view is not None and isinstance(text, str):
        return view.cheap_estimate_text(text, reusable=reusable)
    return _shared_cheap_estimate_text(text, reusable=reusable)


def _shared_cheap_estimate_text(text: str, *, reusable: bool,
                                digest: bytes | None = None) -> int:
    if not text:
        return 0
    params = _cache_params(text, reusable=reusable, digest=digest)
    if params is None:
        return _cheap_estimate_text(text)
    cached = _rust_bridge.call(
        'tc_text_cache_lookup_heuristic',
        {'char_len': params[0], 'digest_hex': params[1]},
    )
    if cached is not None:
        return int(cached)
    result = _cheap_estimate_text(text)
    return int(
        _rust_bridge.call(
            'tc_text_cache_put_heuristic',
            {
                'char_len': params[0],
                'digest_hex': params[1],
                'heuristic_tokens': result,
                'capacity': max(1, int(_TEXT_COUNT_CACHE_CAPACITY)),
            },
        )
    )


REQUEST_TEXT_VIEW = 'request'
_SETTLED_TEXT_TOKENS_KEY = 'token-counter.text-tokens'
_SETTLED_TEXT_ESTIMATES_KEY = ('token-counter.text-estimates',)
_SETTLED_LEDGER_ENTRY_KEY = 'token-counter.ledger-entry'
_COUNT_PREFIX_KEY = 'token-counter.count-prefix'
_BATCH_SEPARATOR = '<|endoftext|>'
_ACTIVE_ESTIMATE_VIEW: ContextVar['RequestTextCountView | None'] = ContextVar(
    'tofu_request_text_estimate_view', default=None)


@dataclass(frozen=True, slots=True)
class _ToolSchemaText:
    schemas: tuple[Any, ...]
    text: str
    digest: bytes

    def matches(self, tools: Any) -> bool:
        schemas = self.schemas
        return len(schemas) == len(tools) and all(held is tool for held, tool in zip(schemas, tools))


@dataclass(frozen=True, slots=True)
class _ViewSnapshot:
    encoding: str
    entries: dict[bytes, tuple[int | None, int | None]]
    tool_schema_text: _ToolSchemaText | None = None


_EMPTY_VIEW = _ViewSnapshot('', {})


class RequestTextCounts:
    """Content-free per-text counts of one owner's latest counted requests."""

    __slots__ = ('_views', '_round_ledger')

    def __init__(self) -> None:
        self._views: dict[str, _ViewSnapshot] = {}
        self._round_ledger: dict[int, tuple[str, bytes]] | None = None

    @contextmanager
    def shared_text_identities(self):
        if self._round_ledger is not None:
            yield self
            return
        ledger: dict[int, tuple[str, bytes]] = {}
        self._round_ledger = ledger
        try:
            yield self
        finally:
            if self._round_ledger is ledger:
                self._round_ledger = None

    def view(self, label: str = REQUEST_TEXT_VIEW, *,
             reuse_tool_schema_identity: bool = False) -> 'RequestTextCountView':
        return RequestTextCountView(
            self, label, reuse_tool_schema_identity=reuse_tool_schema_identity,
            ledger=self._round_ledger)

    @property
    def encoding(self) -> str:
        return self._views.get(REQUEST_TEXT_VIEW, _EMPTY_VIEW).encoding

    @property
    def counts(self) -> dict[bytes, int]:
        entries = self._views.get(REQUEST_TEXT_VIEW, _EMPTY_VIEW).entries
        return {d: tok for d, (tok, _est) in entries.items() if tok is not None}

    def __copy__(self) -> 'RequestTextCounts':
        return self

    def __deepcopy__(self, _memo: Any) -> 'RequestTextCounts':
        return self


def _dump_tool_schemas(tools: Any) -> str | None:
    try:
        if isinstance(tools, list):
            from lib.conversation_sync.settled_rows import rows_memo
            return rows_memo(tools, ('token-counter', 'tool-schema-text'),
                             lambda: json.dumps(tools, ensure_ascii=False))
        return json.dumps(tools, ensure_ascii=False)
    except (TypeError, ValueError) as e:
        logger.debug('[TokenCounter] tool schema json.dumps failed: %s', e)
        return None


class RequestTextCountView:
    """One projection of an owner memo plus its live text identities."""

    __slots__ = ('memo', 'label', 'reuse_tool_schema_identity', '_ledger',
                 '_estimates', '_tool_schema_text', '_depth', '_snapshot_cache')

    def __init__(self, memo: RequestTextCounts, label: str, *,
                 reuse_tool_schema_identity: bool = False,
                 ledger: dict[int, tuple[str, bytes]] | None = None) -> None:
        self.memo = memo
        self.label = label
        self.reuse_tool_schema_identity = reuse_tool_schema_identity
        self._ledger: dict[int, tuple[str, bytes]] = {} if ledger is None else ledger
        self._estimates: dict[bytes, int] = {}
        self._tool_schema_text: _ToolSchemaText | None = None
        self._depth = 0
        self._snapshot_cache: tuple[dict, tuple[_ViewSnapshot, ...]] | None = None

    def sibling(self, label: str) -> 'RequestTextCountView':
        return RequestTextCountView(
            self.memo, label,
            reuse_tool_schema_identity=self.reuse_tool_schema_identity,
            ledger=self._ledger)

    def __copy__(self) -> 'RequestTextCountView':
        return self

    def __deepcopy__(self, _memo: Any) -> 'RequestTextCountView':
        return self

    def _snapshots(self) -> tuple[_ViewSnapshot, ...]:
        views = self.memo._views
        cached = self._snapshot_cache
        if cached is not None and cached[0] is views:
            return cached[1]
        own = views.get(self.label)
        others = tuple(s for lbl, s in views.items() if lbl != self.label)
        snapshots = others if own is None else (own, *others)
        self._snapshot_cache = (views, snapshots)
        return snapshots

    def _publish(self, snapshot: _ViewSnapshot) -> None:
        self.memo._views = {**self.memo._views, self.label: snapshot}

    def text_digest(self, text: str) -> bytes:
        held = self._ledger.get(id(text))
        if held is not None and held[0] is text:
            return held[1]
        digest = _text_digest(text)
        self._ledger[id(text)] = (text, digest)
        return digest

    def hold_text_digest(self, text: str, digest: bytes) -> None:
        self._ledger[id(text)] = (text, digest)

    def tool_schema_text(self, tools: Any) -> str | None:
        if not tools:
            return None
        reuse = self.reuse_tool_schema_identity and isinstance(tools, (list, tuple))
        if reuse:
            held = self._tool_schema_text
            if held is None or not held.matches(tools):
                held = next((s.tool_schema_text for s in self._snapshots()
                             if s.tool_schema_text is not None and s.tool_schema_text.matches(tools)), None)
            if held is not None:
                self._tool_schema_text = held
                self._ledger[id(held.text)] = (held.text, held.digest)
                return held.text
        text = _dump_tool_schemas(tools)
        if reuse and text is not None:
            self._tool_schema_text = _ToolSchemaText(tuple(tools), text, self.text_digest(text))
        return text

    def head_texts(self, system: Any, tools: Any) -> list[str]:
        texts = list(iter_message_texts(None, system, None))
        tools_text = self.tool_schema_text(tools)
        if tools_text is not None:
            texts.append(tools_text)
        return texts

    @contextmanager
    def estimating(self):
        token = _ACTIVE_ESTIMATE_VIEW.set(self)
        self._depth += 1
        try:
            yield self
        finally:
            self._depth -= 1
            _ACTIVE_ESTIMATE_VIEW.reset(token)
            if not self._depth:
                self._publish_estimates()

    def cheap_estimate_text(self, text: str, *, reusable: bool = True) -> int:
        if not text:
            return 0
        digest = self.text_digest(text)
        estimate = self._estimates.get(digest)
        if estimate is not None:
            return estimate
        for snapshot in self._snapshots():
            entry = snapshot.entries.get(digest)
            if entry is not None and entry[1] is not None:
                estimate = entry[1]
                break
        else:
            estimate = _shared_cheap_estimate_text(text, reusable=reusable, digest=digest)
        self._estimates[digest] = estimate
        return estimate

    def cheap_estimate(self, messages: list, system: Any = None, tools: Any = None) -> int:
        with self.estimating():
            text_tokens = sum(self.cheap_estimate_text(t) for t in self.head_texts(system, tools))
            for message in messages or ():
                texts = iter_message_texts((message,))
                if type(message) is not SettledDict:
                    text_tokens += sum(self.cheap_estimate_text(t) for t in texts)
                    continue
                estimates = memo_get(message, _SETTLED_TEXT_ESTIMATES_KEY)
                if estimates is None:
                    estimates = memo_put(
                        message, _SETTLED_TEXT_ESTIMATES_KEY,
                        tuple(self.cheap_estimate_text(t) for t in texts))
                text_tokens += sum(estimates)
        return text_tokens + count_images(messages) * _IMAGE_TOKENS_DEFAULT + _STRUCTURAL_OVERHEAD_TOKENS

    def _publish_estimates(self) -> None:
        estimates, self._estimates = self._estimates, {}
        if not estimates:
            return
        own = self.memo._views.get(self.label, _EMPTY_VIEW)
        entries = {d: e for d, e in own.entries.items() if e[0] is not None}
        for digest, estimate in estimates.items():
            entry = entries.get(digest)
            entries[digest] = (None if entry is None else entry[0], estimate)
        self._publish(_ViewSnapshot(
            own.encoding, entries, self._tool_schema_text or own.tool_schema_text))

    def _publish_counts(self, encoding: str, entries: dict[bytes, tuple[int | None, int | None]]) -> None:
        for digest, estimate in self._estimates.items():
            entry = entries.get(digest)
            if entry is not None:
                entries[digest] = (entry[0], estimate)
        self._publish(_ViewSnapshot(encoding, entries, self._tool_schema_text))


def request_text_count_view(value: Any) -> RequestTextCountView | None:
    if isinstance(value, RequestTextCountView):
        return value
    if isinstance(value, RequestTextCounts):
        return value.view()
    return None


def _encode_batch_counts(encoder: Any, texts: list[str]) -> list[int]:
    from .native import NativeTextEncoder
    if isinstance(encoder, NativeTextEncoder):
        return encoder.count_batch(texts)
    separator_token = getattr(encoder, 'eot_token', None)
    if separator_token is None or _BATCH_SEPARATOR not in getattr(encoder, 'special_tokens_set', ()):
        return [len(tokens) for tokens in encoder.encode_batch(texts, disallowed_special=())]
    counts = [0] * len(texts)
    joined = [i for i, t in enumerate(texts) if _BATCH_SEPARATOR not in t]
    if joined:
        tokens = encoder.encode(
            _BATCH_SEPARATOR.join(texts[i] for i in joined),
            allowed_special={_BATCH_SEPARATOR}, disallowed_special=())
        start = 0
        for index in joined[:-1]:
            end = tokens.index(separator_token, start)
            counts[index] = end - start
            start = end + 1
        counts[joined[-1]] = len(tokens) - start
    for i, t in enumerate(texts):
        if _BATCH_SEPARATOR in t:
            counts[i] = len(encoder.encode(t, disallowed_special=()))
    return counts


def _count_request_texts_with_cache(
    texts: list[str],
    *,
    model: str,
    encoder: Any,
    selected_text_token_counts: dict[int, int | None] | None = None,
    request_memo: RequestTextCounts | RequestTextCountView | None = None,
) -> int:
    encoding = encoding_for_model(model)
    view = request_text_count_view(request_memo)
    if view is not None:
        return _count_texts_with_view(
            texts, encoding=encoding, encoder=encoder,
            selected_text_token_counts=selected_text_token_counts, view=view,
        )[0]

    short_texts: list[str] = []
    cacheable_indices: list[int] = []
    cacheable_items: list[list[Any]] = []
    for idx, text in enumerate(texts):
        params = _cache_params(text, reusable=True)
        if params is None:
            short_texts.append(text)
        else:
            cacheable_indices.append(idx)
            cacheable_items.append([params[0], params[1]])

    total = 0
    miss_slots: list[tuple[int, list[Any], list[int]]] = []
    slot_by_cidx: dict[int, int] = {}
    if cacheable_items:
        lookup = _rust_bridge.call(
            'tc_text_cache_batch_lookup',
            {'scope': encoding, 'items': cacheable_items, 'dedup_misses': True},
        )
        for cidx, res in enumerate(lookup):
            tidx = cacheable_indices[cidx]
            tid = id(texts[tidx])
            sel = tid if (selected_text_token_counts is not None and tid in selected_text_token_counts) else None
            if isinstance(res, dict) and 'hit' in res:
                cnt = int(res['hit'])
                total += cnt
                if sel is not None:
                    selected_text_token_counts[sel] = cnt
            elif isinstance(res, dict) and 'dup_of' in res:
                first_slot = slot_by_cidx[int(res['dup_of'])]
                occ, item_info, sel_ids = miss_slots[first_slot]
                if sel is not None:
                    sel_ids.append(sel)
                miss_slots[first_slot] = (occ + 1, item_info, sel_ids)
            else:
                slot_by_cidx[cidx] = len(miss_slots)
                miss_slots.append((1, [tidx, cacheable_items[cidx][0], cacheable_items[cidx][1]],
                                   [sel] if sel is not None else []))

    batch_texts = [*short_texts, *(texts[info[0]] for _, info, _ in miss_slots)]
    if not batch_texts:
        return total
    counts = _encode_batch_counts(encoder, batch_texts)
    short_n = len(short_texts)
    for text, count in zip(short_texts, counts[:short_n]):
        total += count
        tid = id(text)
        if selected_text_token_counts is not None and tid in selected_text_token_counts:
            selected_text_token_counts[tid] = count

    to_put: list[list[Any]] = []
    for (occ, info, sel_ids), count in zip(miss_slots, counts[short_n:]):
        total += count * occ
        if selected_text_token_counts is not None:
            for tid in sel_ids:
                selected_text_token_counts[tid] = count
        to_put.append([info[1], info[2], int(count)])
    if to_put:
        _rust_bridge.call(
            'tc_text_cache_batch_put',
            {
                'scope': encoding,
                'items': to_put,
                'capacity': max(1, int(_TEXT_COUNT_CACHE_CAPACITY)),
            },
        )
    return total


def _count_texts_with_view(
    texts: list[str],
    *,
    encoding: str,
    encoder: Any,
    selected_text_token_counts: dict[int, int | None] | None,
    view: RequestTextCountView,
) -> tuple[int, dict[bytes, tuple[int | None, int | None]]]:
    remembered = [s.entries for s in view._snapshots() if s.encoding == encoding]
    digests = [view.text_digest(text) for text in texts]
    entries: dict[bytes, tuple[int | None, int | None]] = {}
    pending: dict[bytes, str] = {}
    for text, digest in zip(texts, digests):
        if digest in entries or digest in pending:
            continue
        for known in remembered:
            entry = known.get(digest)
            if entry is not None and entry[0] is not None:
                entries[digest] = entry
                break
        else:
            pending[digest] = text
    if pending:
        for digest, count in _count_new_request_texts(pending, encoding=encoding, encoder=encoder).items():
            entries[digest] = (count, None)
    total = 0
    for text, digest in zip(texts, digests):
        count = entries[digest][0]
        total += count
        if selected_text_token_counts is not None and id(text) in selected_text_token_counts:
            selected_text_token_counts[id(text)] = count
    view._publish_counts(encoding, entries)
    return total, entries


def _count_request_with_view(
    messages: list,
    system: Any,
    tools: Any,
    *,
    encoding: str,
    encoder: Any,
    selected_text_token_counts: dict[int, int | None] | None,
    view: RequestTextCountView,
) -> tuple[int, int]:
    messages = messages or ()
    texts = view.head_texts(system, tools)
    prefix_key = (_COUNT_PREFIX_KEY, encoding)
    start = settled_tokens = images = 0
    held = None
    if selected_text_token_counts is None:
        held, start = settled_prefix(messages, prefix_key)
        if start:
            settled_tokens, images = held.states[start - 1]
    unslotted: list[tuple[SettledDict, list[str]]] = []
    slot_key = (_SETTLED_TEXT_TOKENS_KEY, encoding)
    for message in islice(messages, start, None):
        images += count_images((message,))
        if type(message) is SettledDict:
            slotted = memo_get(message, slot_key)
            if slotted is not None:
                settled_tokens += sum(slotted)
                if selected_text_token_counts is not None:
                    for text, count in zip(iter_message_texts((message,)), slotted):
                        if id(text) in selected_text_token_counts:
                            selected_text_token_counts[id(text)] = count
                continue
            message_texts = list(iter_message_texts((message,)))
            unslotted.append((message, message_texts))
        else:
            message_texts = list(iter_message_texts((message,)))
        texts.extend(message_texts)
    total, counts = 0, {}
    if texts:
        total, counts = _count_texts_with_view(
            texts, encoding=encoding, encoder=encoder,
            selected_text_token_counts=selected_text_token_counts, view=view)
    for message, message_texts in unslotted:
        memo_put(message, slot_key, tuple(counts[view.text_digest(t)][0] for t in message_texts))
    if selected_text_token_counts is None:
        _hold_count_prefix(messages, start, held, prefix_key, slot_key)
    return settled_tokens + total, images


def _hold_count_prefix(messages, start, held, prefix_key, slot_key) -> None:
    end = settled_run_length(messages, start)
    if not end or (start and start == end):
        return
    states = list(held.states[:start]) if start else []
    tokens, images = states[-1] if states else (0, 0)
    for message in islice(messages, start, end):
        tokens += sum(memo_get(message, slot_key))
        images += count_images((message,))
        states.append((tokens, images))
    store_settled_prefix(messages, prefix_key, tuple(states))


def _count_new_request_texts(pending: dict[bytes, str], *, encoding: str, encoder: Any) -> dict[bytes, int]:
    shared_digests: list[bytes] = []
    shared_items: list[list[Any]] = []
    for digest, text in pending.items():
        params = _cache_params(text, reusable=True, digest=digest)
        if params is not None:
            shared_digests.append(digest)
            shared_items.append([params[0], params[1]])
    counts: dict[bytes, int] = {}
    if shared_items:
        lookup = _rust_bridge.call(
            'tc_text_cache_batch_lookup',
            {'scope': encoding, 'items': shared_items, 'dedup_misses': False},
        )
        for digest, res in zip(shared_digests, lookup):
            if isinstance(res, dict) and 'hit' in res:
                counts[digest] = int(res['hit'])
    misses = [d for d in pending if d not in counts]
    if not misses:
        return counts
    encoded = _encode_batch_counts(encoder, [pending[d] for d in misses])
    counts.update(zip(misses, encoded))
    shared_map = dict(zip(shared_digests, shared_items))
    to_put = [[shared_map[d][0], shared_map[d][1], int(c)]
              for d, c in zip(misses, encoded) if d in shared_map]
    if to_put:
        _rust_bridge.call(
            'tc_text_cache_batch_put',
            {
                'scope': encoding,
                'items': to_put,
                'capacity': max(1, int(_TEXT_COUNT_CACHE_CAPACITY)),
            },
        )
    return counts


@dataclass(frozen=True, slots=True)
class RequestLedger:
    encoding: str
    total: int
    entries: tuple[tuple[bytes, int], ...]
    opaque: frozenset[bytes]
    tool_tokens: int = 0


def request_ledger(messages: list, tools: Any, *, model: str, view: Any) -> RequestLedger | None:
    view = request_text_count_view(view)
    if view is None:
        return None
    encoding = encoding_for_model(model)
    known = [s.entries for s in view._snapshots() if s.encoding == encoding]

    def counted(digest: bytes) -> int | None:
        for entries in known:
            entry = entries.get(digest)
            if entry is not None and entry[0] is not None:
                return entry[0]
        return None

    entries: list[tuple[bytes, int]] = []
    opaque: set[bytes] = set()
    total = _STRUCTURAL_OVERHEAD_TOKENS
    tool_tokens = 0
    tools_text = view.tool_schema_text(tools)
    if tools_text is not None:
        digest = view.text_digest(tools_text)
        tool_tokens = counted(digest)
        if tool_tokens is None:
            return None
        entries.append((sha256_holding_gil(b'tools\0' + digest).digest(), tool_tokens))
        total += tool_tokens
    slot_key = (_SETTLED_LEDGER_ENTRY_KEY, encoding)
    for message in messages or ():
        settled = type(message) is SettledDict
        entry = memo_get(message, slot_key) if settled else None
        if entry is None:
            entry = _message_ledger_entry(message, encoding, view, counted)
            if entry is None:
                return None
            if settled:
                memo_put(message, slot_key, entry)
        identity, tokens, replays = entry
        entries.append((identity, tokens))
        total += tokens
        if replays:
            opaque.add(identity)
    return RequestLedger(encoding, total, tuple(entries), frozenset(opaque), tool_tokens)


def _message_ledger_entry(message, encoding, view, counted):
    texts = list(iter_message_texts((message,)))
    digests = [view.text_digest(t) for t in texts]
    slotted = (memo_get(message, (_SETTLED_TEXT_TOKENS_KEY, encoding))
               if type(message) is SettledDict else None)
    if slotted is not None and len(slotted) == len(texts):
        counts = list(slotted)
    else:
        counts = [counted(d) for d in digests]
        if any(c is None for c in counts):
            return None
    images = count_images((message,))
    replays = replays_opaque_reasoning(message)
    hasher = sha256_holding_gil(
        b'message\0' + str(message.get('role') or '').encode('utf-8', errors='surrogatepass') + b'\0')
    for digest in digests:
        update_holding_gil(hasher, digest)
    update_holding_gil(hasher, b'\0%d\0%d' % (images, replays))
    tokens = sum(counts) + PER_MESSAGE_TOKENS + images * _IMAGE_TOKENS_DEFAULT
    return hasher.digest(), tokens, replays


def text_count_cache_snapshot() -> dict[str, int]:
    return dict(
        _rust_bridge.call(
            'tc_text_cache_snapshot',
            {
                'capacity': max(1, int(_TEXT_COUNT_CACHE_CAPACITY)),
                'min_chars': max(0, int(_TEXT_COUNT_CACHE_MIN_CHARS)),
                'reusable_min_chars': max(0, int(_TEXT_COUNT_REUSABLE_MIN_CHARS)),
            },
        )
    )


def _reset_text_count_cache_for_tests() -> None:
    _rust_bridge.call('tc_text_cache_reset')


class TiktokenCounter(TokenCounter):
    name = 'tiktoken'
    confidence = 'good'
    needs_network = False

    def supports(self, model: str) -> bool:
        return _get_encoder(encoding_for_model(model)) is not None

    def count(self, messages: list, *, model: str,
              system: Any = None, tools: Any = None,
              **kwargs) -> Optional[int]:
        encoding = encoding_for_model(model)
        enc = _get_encoder(encoding)
        if enc is None:
            return None
        try:
            total = 0
            view = request_text_count_view(kwargs.get('text_count_memo'))
            texts = None if view is not None else list(iter_message_texts(messages, system, tools))
            measurement_out = kwargs.get('measurement_out')
            selected_text_token_counts = None
            if isinstance(measurement_out, dict):
                selected_text_token_counts = {}
                for message in messages or ():
                    if not isinstance(message, dict) or message.get('role') != 'tool':
                        continue
                    content = message.get('content')
                    if not isinstance(content, str):
                        continue
                    if len(selected_text_token_counts) >= REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_MAX:
                        break
                    selected_text_token_counts[id(content)] = None
            if view is not None:
                text_tokens, images = _count_request_with_view(
                    messages, system, tools, encoding=encoding, encoder=enc,
                    selected_text_token_counts=selected_text_token_counts, view=view)
                total += text_tokens
            else:
                if texts:
                    total += _count_request_texts_with_cache(
                        texts, model=model, encoder=enc,
                        selected_text_token_counts=selected_text_token_counts)
                images = count_images(messages)
            total += PER_MESSAGE_TOKENS * (len(messages) if messages else 0)
            total += images * _IMAGE_TOKENS_DEFAULT
            total += _STRUCTURAL_OVERHEAD_TOKENS
            if (selected_text_token_counts is not None
                    and all(c is not None for c in selected_text_token_counts.values())):
                measurement_out[REUSABLE_TEXT_TOKEN_COUNTS_BY_IDENTITY_KEY] = {
                    identity: int(c) for identity, c in selected_text_token_counts.items() if c is not None
                }
            return total
        except Exception as e:
            logger.warning('[TokenCounter] tiktoken count failed: %s', e)
            return None


__all__ = [
    'REQUEST_TEXT_VIEW', 'RequestLedger', 'RequestTextCountView',
    'RequestTextCounts', 'TiktokenCounter', 'count_text', 'request_ledger',
    'cached_cheap_estimate_text', 'encoding_for_model',
    'request_text_count_view', 'text_count_cache_snapshot',
]
