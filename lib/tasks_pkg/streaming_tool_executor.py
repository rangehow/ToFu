"""Streaming Tool Executor — start executing read-only tools while the model streams.

When the model emits multiple tool calls in one response, read-only tools
(``read_files``, ``search_files``, ``find_files``, ``list_dir``, ``web_search``,
``fetch_url``) begin executing as soon as their arguments
finish streaming, rather than waiting for the complete response.

Write tools and approval-gated tools are NOT pre-executed — they are deferred
to ``tool_dispatch``, which starts every call concurrently only once the
response is final: a stream that may still be retried or discarded never
produces side effects. The one exception is a tool declared with a
``ToolSpec.stream_start_by_name`` port (idempotent by key, effect owned by the
issuing attempt): it starts through that port as soon as its arguments are
complete, the ordinary dispatch of the same call adopts the effect, and the
port's ``settle`` withdraws what no dispatch adopted.

Architecture
------------
1. The orchestrator creates a ``StreamingToolAccumulator`` before each LLM call.
2. The ``on_tool_call_ready`` callback is passed through
   ``stream_llm_response`` → ``dispatch_stream`` → ``stream_chat`` →
   ``_stream_chat_once``.
3. Each time a tool call's arguments finish during SSE streaming, the callback
   fires immediately.
4. **NEW**: The callback also immediately emits ``tool_start`` SSE events so
   the frontend can show "Searching…" / "Running…" UI without waiting for the
   entire LLM response to finish streaming.
5. If the tool is read-only and concurrency-safe, it is submitted to a thread
   pool for immediate execution — **while the model is still generating the
   next tool call**.
6. After the stream completes, the orchestrator calls ``inject_into_cache()``
   to harvest results.  Already-done results are collected immediately;
   still-running futures are **waited on** (not cancelled), since they are
   already in-progress and would be executed serially otherwise — waiting
   is strictly faster than cancelling + re-executing from scratch.
7. Reusable results are stored in the task's ``_tool_result_cache`` dict, keyed
   like ``tool_dispatch._make_cache_key``. Completed non-cacheable source results
   use a distinct one-use occurrence receipt in the same bounded owner.
   ``execute_tool_pipeline`` delivers reusable hits directly; occurrence
   receipts pass ordinary admission and are consumed by the domain handler.
"""

import json
import threading
import time
from collections.abc import Mapping
from concurrent.futures import Future
from concurrent.futures import wait as futures_wait
from lib.observability import InstrumentedThreadPoolExecutor
# See _pipeline.py: futures-TimeoutError is a distinct class on 3.10.
from concurrent.futures import TimeoutError as _FuturesTimeoutError

from lib.log import get_logger, task_log_tag
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tool_results.tool_call_identity import ensure_unique_tool_call_ids
from lib.tool_results.tool_caller_identity import (
    MAX_TOOL_CALLER_ID_CHARS,
    normalize_tool_caller,
    tool_caller_authority,
)
from lib.tool_results.tool_round_replay import SUPERSEDED_PROVIDER_ATTEMPT_FIELD
from lib.tools.contracts import (
    ToolContractError,
    validate_tool_arguments_from_documents,
)
from lib.turn_verdict import stopped_tool_result

logger = get_logger(__name__)


def _carry_trusted_result(instance, content):
    """Carry the result-value owner's host-only capture through string wrappers."""
    from lib.tools.result_value import CapturedToolResult
    canonical = getattr(content, 'canonical', None)
    if isinstance(canonical, CapturedToolResult):
        instance.canonical = canonical
        instance.envelope = getattr(content, 'envelope', False)
    return instance


class _ContentWithDisplayResults(str):
    """String subclass that carries display_results metadata.

    Used by ``_execute_one`` for web_search to pass both the formatted
    LLM content (as a string) and the display results for the frontend,
    through the existing cache pipeline that expects string content.

    Attributes:
        display_results: List of result dicts for frontend rendering.
        search_diag: Optional diagnostic dict when search returns 0 results.
        engine_breakdown: Optional dict mapping engine tag → list of raw URLs.

    ``display_results`` MUST be optional: ``str`` subclasses are reconstructed
    by copy/deepcopy/pickle via ``cls.__new__(cls, <str value>)`` — a single
    positional arg (``str.__getnewargs__`` returns a 1-tuple). If it were
    required, ``copy.deepcopy(body['messages'])`` in the dispatch path
    (lib/llm_dispatch/api.py) would raise ``__new__() missing 1 required
    positional argument: 'display_results'`` the moment a web_search/fetch_url
    result reaches the model call, killing the whole turn. deepcopy/pickle
    restore the instance ``__dict__`` after ``__new__``, so the real metadata
    is preserved regardless of this default.
    """
    def __new__(cls, content: str, display_results: list | None = None,
                *, cacheable: bool = True):
        instance = super().__new__(cls, content)
        instance.display_results = display_results if display_results is not None else []
        instance.search_diag = None
        instance.engine_breakdown = None
        instance.vertical = None
        # Outcome policy, independent of the tool's contract-level
        # idempotency. Completed failures may satisfy only their exact
        # occurrence through the ordinary handler, never another cached read.
        instance.cacheable = bool(cacheable)
        return _carry_trusted_result(instance, content)


class _ContentWithResultProjection(str):
    """String result carrying bounded, request-local result sidecars.

    Batched ``read_files`` still returns its legacy plain-text representation,
    but the V2 result budget needs the producer's per-file boundaries to avoid
    spending the entire preview budget on the first file.  A ``str`` subclass
    keeps every existing read/freshness caller compatible while transporting
    the sidecar through the streaming future into the dedup cache.
    """

    def __new__(cls, content: str, projection_items: list | None = None,
                *, producer_metadata: dict | None = None):
        instance = super().__new__(cls, content)
        instance.result_projection_items = (
            projection_items if projection_items is not None else [])
        instance.result_producer_metadata = producer_metadata
        return _carry_trusted_result(instance, content)


# ── Read-only tools safe to pre-execute during streaming ──
# These must have NO side effects (idempotent) and be concurrency-safe.
_STREAMABLE_TOOLS = frozenset({
    'read_files', 'search_files', 'grep_search', 'find_files', 'list_dir',
    'web_search', 'fetch_url',
})
def _stream_prefetch_worker_limit(
    environment: Mapping[str, str] | None = None,
) -> int:
    """Resolve the legacy idle-reuse hint; it cannot cap active prefetch."""
    from runtime_guards import resolve_resource_budget
    return min(4, resolve_resource_budget(
        'TOOL_MAX_PARALLEL_WORKERS',
        environment,
        minimum=1,
        maximum=32,
    ))


_stream_prefetch_workers_cache: int | None = None


def _stream_prefetch_workers() -> int:
    """Return the prefetch pool size, resolved lazily on first use.

    The launch probe was previously evaluated at import time, so a probe
    failure could raise while importing an unrelated module and the value was
    frozen before any operator override could be read. Resolve once at first
    use instead; a probe failure falls back to the lean single-worker floor (a
    speculative latency optimization must never take down streaming).
    """
    global _stream_prefetch_workers_cache
    if _stream_prefetch_workers_cache is None:
        try:
            _stream_prefetch_workers_cache = _stream_prefetch_worker_limit()
        except Exception as error:
            logger.warning(
                '[StreamingToolExec] prefetch worker probe failed; '
                'falling back to 1 worker: %s', error)
            _stream_prefetch_workers_cache = 1
    return _stream_prefetch_workers_cache


_shared_prefetch_pool_instance: InstrumentedThreadPoolExecutor | None = None
_shared_prefetch_pool_lock = threading.Lock()


def _shared_prefetch_pool() -> InstrumentedThreadPoolExecutor:
    """The process's one prefetch executor, shared by every round's accumulator.

    A pool per accumulator started a new carrier thread on every round's first
    prefetch and retired it at the round's close. Each accumulator still owns
    exactly its futures: close() cancels the ones not yet entered and, when
    asked to wait, waits for those alone.
    """
    global _shared_prefetch_pool_instance
    with _shared_prefetch_pool_lock:
        if (_shared_prefetch_pool_instance is None
                or getattr(_shared_prefetch_pool_instance, '_shutdown', False)):
            _shared_prefetch_pool_instance = InstrumentedThreadPoolExecutor(
                max_workers=_stream_prefetch_workers(), metric_pool='tool-prefetch',
                thread_name_prefix='stream-tool')
        return _shared_prefetch_pool_instance


# Speculative prefetch ceiling: at most 8 read-only calls per stream are
# submitted early. Calls beyond this still execute through ordinary post-stream
# dispatch, so the bound never drops a model occurrence.

# ── Internal tool prefixes to skip (proxy artifacts, not real tools) ──
_INTERNAL_TOOL_PREFIXES = ('antml:', 'anthropic.', '__')

def _stream_occurrence_signature(tool_call: dict) -> tuple | None:
    """Return a strict identity for one callback-visible response position."""
    if not isinstance(tool_call, dict):
        return None
    caller, caller_error = normalize_tool_caller(
        tool_call.get('caller') if 'caller' in tool_call else None,
        require_program_identity=False,
    )
    authority = list(
        tool_caller_authority(caller) if caller is not None else ('root', '')
    )
    res = _bridge.call('runtime_and_workspace.stream_occurrence_signature', {
        'tool_call': tool_call,
        'caller_authority': authority,
        'caller_error': bool(caller_error),
    })
    if res is None:
        return None
    return res[0], res[1], tuple(res[2])


def _has_executable_target(fn_name: str, fn_args: dict) -> bool:
    """True if a streamable read-only call has a usable target to pre-execute."""
    local_file_fetch = False
    rewrite_filter = False
    if fn_name == 'fetch_url':
        from lib.tool_input_repair import local_file_fetch_paths
        local_file_fetch = local_file_fetch_paths(fn_args) is not None
        if not local_file_fetch and not fn_args.get('extract'):
            from tofu_search.config import get_config
            cfg = get_config()
            rewrite_filter = bool(cfg.filter_enabled and cfg.filter_mode == 'rewrite')
    return bool(_bridge.call('runtime_and_workspace.has_executable_target', {
        'fn_name': fn_name,
        'fn_args': fn_args if isinstance(fn_args, dict) else {},
        'local_file_fetch': local_file_fetch,
        'rewrite_filter': rewrite_filter,
    }))


class StreamingToolAccumulator:
    """Accumulates tool calls during streaming and pre-executes read-only ones.

    Also emits ``tool_start`` SSE events immediately as each tool call is
    parsed from the stream, so the frontend shows the tool status without
    waiting for the entire LLM response to finish.

    Usage::

        acc = StreamingToolAccumulator(
            task, project_path,
            tool_round_num=tool_round_num,
            round_num=round_num,
            project_enabled=project_enabled,
        )
        msg, finish, usage = stream_llm_response(
            task, body, tag='R1',
            on_tool_call_ready=acc.on_tool_call_ready,
        )
        # Read back the updated tool_round_num
        tool_round_num = acc.tool_round_num
        # Inject completed results into dedup cache
        hit_count = acc.inject_into_cache(task)
        # Now parse_tool_calls will skip re-emitting for already-announced tools
        parsed_tcs, tool_round_num = parse_tool_calls(
            assistant_msg, task, round_num, tool_round_num, project_enabled,
            early_announced=acc.announced_tc_map,
        )

    Args:
        task: Live task dict.
        project_path: Base path for project tools (may be None).
        tool_round_num: Current tool round counter (will be incremented).
        round_num: Current orchestrator loop round (for llmRound tagging).
        project_enabled: Whether project-mode is active.
    """

    def __init__(self, task: dict, project_path: str | None,
                 tool_round_num: int = 0, round_num: int = 0,
                 project_enabled: bool = False):
        self._task = task
        self._project_path = project_path
        self._tool_round_num = tool_round_num
        self._round_num = round_num
        self._project_enabled = project_enabled
        self._pool = _shared_prefetch_pool()
        self._closed = False
        # tc_id → (future, fn_name, fn_args, submit_time)
        self._futures: dict[str, tuple[Future, str, dict, float]] = {}
        self._submitted_count = 0
        self._tid = task_log_tag(task['id'])
        # tc_id → (rn, round_entry) for tools already announced via tool_start
        self._announced: dict[str, tuple[int, dict]] = {}
        self._announced_signatures: dict[str, tuple] = {}

        # Rows/futures from a provider attempt that was explicitly discarded
        # must remain visible long enough to receive a terminal verdict, but
        # they are never candidates for the adopted response or its cache.
        self._discarded_announced: list[tuple[str, int, dict]] = []
        self._discarded_futures: list[Future] = []
        self._claimed_callback_ids: set[str] = set()
        self._announced_count = 0
        self._first_announced = True  # for assistantContent tagging
        self._retired_occurrences: set[int] = set()
        self._presentation_lock = threading.RLock()

    @property
    def tool_round_num(self) -> int:
        """Current tool_round_num (updated as tools are announced)."""
        return self._tool_round_num

    @property
    def announced_tc_map(self) -> dict[str, tuple[int, dict]]:
        """Active adopted-attempt rows eligible for parser reconciliation."""
        return dict(self._announced)

    @property
    def announced_count(self) -> int:
        """Total rows announced, including rows from discarded attempts."""
        return self._announced_count

    def close(self, *, cancel_futures: bool = True,
              wait: bool = False) -> None:
        """Idempotently release speculative work on every round exit path."""
        if self._task.get('aborted'):
            from lib.tasks_pkg.tool_dispatch._prefetch import discard_prefetch
            for _rn, entry in self._announced.values():
                discard_prefetch(self._task, entry.get('toolName'), entry)
        if self._closed:
            return
        self._closed = True
        if cancel_futures:
            for future, _name, _args, _started in self._futures.values():
                future.cancel()
            for future in self._discarded_futures:
                future.cancel()
        try:
            if wait:
                futures_wait([future for future, _name, _args, _started in self._futures.values()]
                             + list(self._discarded_futures))
        finally:
            self._futures.clear()
            self._discarded_futures.clear()

    def on_provider_attempt_restart(self, *, reason: str = '') -> None:
        """Retire all early work owned by a discarded provider attempt.

        The retry callback fires before the replacement request starts.  Keep
        its rows for an explicit ``aborted`` settlement, clear them from the
        parser's adoption map, and quarantine its read-only futures so their
        results can never satisfy the replacement response by content alone.
        """
        if not self._announced and not self._futures:
            return
        with self._presentation_lock:
            self._retired_occurrences.update(
                id(round_entry) for _rn, round_entry in self._announced.values())
        for tc_id, (round_num, round_entry) in self._announced.items():
            from lib.tasks_pkg.tool_dispatch._prefetch import discard_prefetch
            discard_prefetch(self._task, round_entry.get('toolName'), round_entry)
            self._discarded_announced.append((tc_id, round_num, round_entry))
        self._announced.clear()
        self._announced_signatures.clear()
        for future, _name, _args, _started in self._futures.values():
            future.cancel()
            self._discarded_futures.append(future)
        self._futures.clear()
        logger.info(
            '[%s] StreamingToolExec: retired discarded provider attempt '
            '(rows=%d futures=%d reason=%s)',
            self._tid, len(self._discarded_announced),
            len(self._discarded_futures), reason or 'retry')

    def reconcile_announced_rounds(self, assistant_msg: dict) -> int:
        """Settle orphan early-announced rounds whose tc_id was superseded.

        ``on_tool_call_ready`` fires as each tool call's arguments finish
        streaming; ``_emit_tool_start`` immediately appends a
        ``status='searching'`` round to ``task['toolRounds']`` and emits a
        ``tool_start`` (the live spinner). A round is ORPHANED when its
        ``tc_id`` is NOT present in the FINAL adopted ``assistant_msg`` — the
        dispatch pipeline only settles ids that ARE in that message, so an
        orphan would spin at ``searching`` forever (live AND after reload,
        since it persists into ``conversations.messages``).

        TWO distinct upstream causes produce such an orphan — this method
        handles both, but they are NOT equally common (verified against
        production ``logs/app.log``):

          1. **FloorRetry adoption (the dominant, effectively sole cause).**
             ``stream_llm_response`` resends the IDENTICAL body on a byte-stable
             cache floor-collapse (``TOFU_CACHE_FLOOR_RETRY``, default ON) and
             ADOPTS the recovered resend's response. The resend re-mints tool
             calls under FRESH ``tc_id``s, so the first attempt's already-
             announced rounds are not in the adopted message → orphaned. The
             resend itself no longer announces (Layer-1 passes
             ``on_tool_call_ready=None``), so the orphan is always the FIRST
             attempt's round. ``task['_floor_retry_adopted']`` flags this.
          2. **Transient stream retry.** ``stream_chat`` transparently re-runs
             the SSE stream up to ``MAX_STREAM_RETRIES`` on a mid-stream error
             while reusing the SAME callback; an early attempt that fired the
             callback leaves a fresh-``tc_id`` orphan. In production this path
             fired ZERO times over the sampled window (all observed orphans
             were cause #1) — the original docstring/log wrongly blamed THIS
             cause exclusively, which is why the symptom was repeatedly
             mis-traced across sessions.

        This runs once, right after the LLM call returns, BEFORE
        ``parse_tool_calls``: for every orphaned announced round it stamps a
        terminal ``aborted`` status and emits a ``tool_result``-class event (via
        ``_finalize_tool_round``, ``badge='superseded'``) so the live stream and
        the persisted/reloaded DB state agree — the same discipline as the
        task-end dangling sweep (``orchestrator._finalize_dangling_tool_rounds``),
        applied at the per-round seam where the orphan is created. The husk is
        DROPPED from both render paths and from model-context reconstruction
        (``_isSupersededOrphanRound`` / ``_is_reconstructable_round``), so it is
        never shown nor sent to the model — it exists only to flip the spinner.

        Returns the number of orphan rounds finalized.
        """
        if not self._announced and not self._discarded_announced:
            return 0
        # True cause of any orphan this call settles (see docstring): FloorRetry
        # adoption re-minted tc_ids, vs a transient stream retry. Read the marker
        # stream_llm_response stamps; default to the retry story only when the
        # marker is absent (older call sites / tests).
        _fr_adopted = bool(self._task.get('_floor_retry_adopted'))
        _cause = ('a FloorRetry resend adoption (identical-body cache-floor '
                  'recovery re-minted tc_ids)' if _fr_adopted
                  else 'a discarded stream-retry attempt')
        # A recovered FloorRetry response is dispatched with the callback
        # disabled.  If it is adopted, every row/future announced by the
        # original response is non-authoritative even when the resend happens
        # to recycle the same call id.
        if _fr_adopted:
            self.on_provider_attempt_restart(reason='floor-retry adoption')

        raw_final_calls = assistant_msg.get('tool_calls') if isinstance(assistant_msg, dict) else None
        final_occurrences = [
            [tc.get('id'), list(sig)]
            for tc in (raw_final_calls if isinstance(raw_final_calls, list) else ())
            if isinstance(tc, dict) and isinstance(tc.get('id'), str) and tc.get('id')
            and (sig := _stream_occurrence_signature(tc)) is not None
        ]
        orphan_ids = _bridge.call('lifecycle_and_delivery.streaming_match_announced_orphans', {
            'final_occurrences': final_occurrences,
            'announced': [
                [tc_id, list(sig) if (sig := self._announced_signatures.get(tc_id)) is not None else None]
                for tc_id in self._announced
            ],
        }, sanitize=True)['orphan_ids']
        orphans = list(self._discarded_announced)
        self._discarded_announced.clear()
        for tc_id in orphan_ids:
            rn, entry = self._announced.pop(tc_id)
            orphans.append((tc_id, rn, entry))
            from lib.tasks_pkg.tool_dispatch._prefetch import discard_prefetch
            discard_prefetch(self._task, entry.get('toolName'), entry)
            self._announced_signatures.pop(tc_id, None)
            discarded_future = self._futures.pop(tc_id, None)
            if discarded_future is not None:
                discarded_future[0].cancel()
                self._discarded_futures.append(discarded_future[0])
        if not orphans:
            return 0

        from lib.tasks_pkg.executor import _finalize_tool_round

        finalized = 0
        for tc_id, rn, entry in orphans:
            if not isinstance(entry, dict):
                continue
            entry.pop('_speculativePresentation', None)
            entry.pop('results', None)
            if entry.get('status') not in (
                    None, 'queued', 'searching', 'executing'):
                continue
            tool_name = entry.get('toolName') or 'tool'
            query = entry.get('query') or tool_name
            meta = _bridge.call('runtime_and_workspace.build_superseded_round_meta', {
                'tool_name': str(tool_name),
                'query': str(query),
                'floor_retry_adopted': _fr_adopted,
            })
            # This row is a discarded transport-attempt announcement, not a
            # tool execution.  Stamp the semantic marker before settlement so
            # both the fallback path and every persisted projection retain it.
            entry[SUPERSEDED_PROVIDER_ATTEMPT_FIELD] = True
            try:
                # The verdict goes THROUGH the seam so the emitted tool_result
                # frame and the persisted round agree — a post-hoc downgrade
                # would ship a 'done' frame for an 'aborted' round.
                _finalize_tool_round(
                    self._task, rn, entry, [meta],
                    query_override=query,
                    status='aborted',
                    extra_event_fields={
                        SUPERSEDED_PROVIDER_ATTEMPT_FIELD: True,
                    },
                )
                # Orphan announcements never enter the tool pipeline, which
                # normally publishes the occurrence's completion receipt.
                # Close that occurrence here without inventing model output
                # or a successful tool execution.
                from lib.agent_core.events import EventType, build_event
                from lib.tasks_pkg.manager import append_event
                append_event(self._task, build_event(
                    EventType.TOOL_COMPLETE,
                    roundNum=rn, toolCallId=tc_id, toolName=tool_name,
                    toolContent='', status='aborted',
                    tStart=entry['tStart'], tEnd=entry['tEnd'],
                ))
                finalized += 1
                logger.info(
                    '[%s] StreamingToolExec: settled orphan early-announced '
                    'round %s (tool=%s tc_id=%s) — superseded by %s',
                    self._tid, rn, tool_name, tc_id, _cause)
            except Exception as e:
                entry['status'] = 'aborted'
                finalized += 1
                logger.warning(
                    '[%s] StreamingToolExec: _finalize_tool_round failed for '
                    'orphan round %s (tool=%s): %s — status stamped aborted anyway',
                    self._tid, rn, tool_name, e, exc_info=True)
        if finalized:
            logger.info('[%s] StreamingToolExec: reconciled %d orphan '
                        'early-announced round(s) — cause=%s',
                        self._tid, finalized,
                        'floor_retry_adoption' if _fr_adopted else 'stream_retry')
            try:
                from lib.log import audit_log
                audit_log('tool_round_superseded',
                          task_id=self._task.get('id', '') or '',
                          conv_id=self._task.get('convId', '') or '',
                          count=finalized,
                          cause=('floor_retry_adoption' if _fr_adopted
                                 else 'stream_retry'))
            except Exception as _ae:
                logger.debug('[%s] audit_log(tool_round_superseded) failed: %s',
                             self._tid, _ae)
        return finalized

    def on_tool_call_ready(self, tool_call: dict):
        """Callback fired when a tool call's arguments finish streaming.

        Called from ``_stream_chat_once`` in the SSE delta processing loop.

        1. Emits a ``tool_start`` SSE event for ALL tools immediately. A call
           submitted for pre-execution is announced running (``searching``);
           every other call is announced ``queued`` and becomes running only
           when the dispatcher enters its handler
           (``tool_dispatch._execution``).
        2. Submits read-only, concurrency-safe tools for pre-execution.
        """
        if not isinstance(tool_call, dict) or self._closed or self._task.get('aborted'):
            return
        parsed = _bridge.call('lifecycle_and_delivery.streaming_validate_tool_call_ready', {
            'tool_call': tool_call,
            'max_caller_id_chars': MAX_TOOL_CALLER_ID_CHARS,
        }, sanitize=True)
        if not parsed['accept']:
            return
        fn_name, tc_id, fn_args_raw = parsed['fn_name'], parsed['tc_id'], parsed['fn_args_raw']
        caller, caller_error = normalize_tool_caller(
            tool_call.get('caller'), require_program_identity=False)
        caller_type = caller.get('type') if caller is not None else ''
        if ('caller' in tool_call and tool_call.get('caller') is not None
                and caller_error is not None):
            logger.warning('[%s] StreamingToolExec: deferring invalid attributed call %s (tc_id=%s) to the authority validator',
                           self._tid, fn_name, tc_id)
            return
        if caller is not None:
            tool_call['caller'] = caller
        if caller_type == 'program':
            logger.debug('[%s] StreamingToolExec: deferring program child %s (tc_id=%s caller=%s) until parent reconciliation',
                         self._tid, fn_name, tc_id, caller.get('caller_id', ''))
            return
        fn_args = parsed['fn_args']
        if parsed.get('parse_error'):
            logger.debug('[streaming_tool_executor] on_tool_call_ready caught JSONDecodeError: %s', parsed['parse_error'])
        if parsed.get('non_object_args'):
            logger.warning('[%s] StreamingToolExec: deferring non-object arguments for %s (tc_id=%s) to the typed parser',
                           self._tid, fn_name, tc_id)
        contract_allows_prefetch = bool(parsed['contract_allows_prefetch'])

        # A read-only prefetch still executes real code. Validate it against
        # the same request-owned contract before submitting the future; the
        # post-stream parser will render the typed rejection. ``None`` keeps
        # old standalone/test callers read-compatible, while a present map
        # (including an empty one) fails closed on schema drift.
        try:
            if contract_allows_prefetch:
                fn_args = validate_tool_arguments_from_documents(
                    (self._task.get('_toolContractDocumentsByName')
                     if '_toolContractDocumentsByName' in self._task else None),
                    fn_name, fn_args)
        except ToolContractError as exc:
            contract_allows_prefetch = False
            logger.warning(
                '[%s] StreamingToolExec: contract rejected pre-execution '
                'tool=%s code=%s path=%s',
                self._tid, fn_name, exc.code, exc.path)

        occurrence_signature = _stream_occurrence_signature(tool_call)
        _identity_plan = _bridge.call(
            'lifecycle_and_delivery.streaming_callback_identity_plan',
            {
                'tc_id': tc_id,
                'occurrence_signature': occurrence_signature,
                'announced_signatures': dict(self._announced_signatures),
                'claimed_ids': sorted(self._claimed_callback_ids),
                'round_num': self._round_num,
            },
            sanitize=True,
        )
        _identity_action = str(_identity_plan['action'])
        if _identity_action == 'ignore_duplicate':
            # This may be a retransmitted callback or a distinct exact twin.
            # One early row/prefetch is enough for latency; the final parser
            # still retains and independently settles every response position.
            logger.warning(
                '[%s] StreamingToolExec: duplicate callback call_id=%s '
                'ignored before announcement/prefetch',
                self._tid, tc_id)
            return
        if _identity_action in ('remint_conflict', 'remint_claimed'):
            ensure_unique_tool_call_ids(
                [tool_call], self._claimed_callback_ids,
                id_prefix=str(_identity_plan['id_prefix']))
            tc_id = tool_call['id']
            if _identity_action == 'remint_conflict':
                # Same id, different action in one response: repair the
                # callback object itself. SSE finalization retains this object,
                # so the final assistant protocol and early row share the
                # fresh identity.
                logger.warning(
                    '[%s] StreamingToolExec: conflicting callback call_id '
                    'reminted before announcement (tool=%s id=%s)',
                    self._tid, fn_name, tc_id)
        else:
            self._claimed_callback_ids.add(tc_id)

        # ── Pre-execute read-only tools ──
        # Source-bound reads need the canonical handler's request-owned capture
        # and successful settlement before publishing their FileWitness. The
        # speculative helper returns only content; caching it would bypass that
        # boundary and lose the requested source descriptor. Keep the early
        # presentation row, then let normal dispatch execute this opt-in read.
        # The speculative filesystem helper reads this server's filesystem.
        # Remote roots must execute through the addressed project handler so
        # device containment and read-before-write tokens remain authoritative.
        from lib.tasks_pkg.tool_hooks import speculative_pre_hooks_safe
        from lib.tasks_pkg.tool_dispatch._prefetch import speculative_admission_safe
        _prefetch_flags = {
            'contract_allows_prefetch': bool(contract_allows_prefetch),
            'fn_name': fn_name,
            'has_arguments': bool(fn_args),
            'speculative_pre_hooks_safe': False,
            'speculative_admission_safe': False,
            'bind_sources': bool(fn_args.get('bind_sources') is True),
            'remote_project': bool(
                (self._task.get('config') or {}).get('project_remote')),
            'has_executable_target': False,
        }
        if (_prefetch_flags['contract_allows_prefetch']
                and fn_name in _STREAMABLE_TOOLS and fn_args):
            _prefetch_flags['speculative_pre_hooks_safe'] = bool(
                speculative_pre_hooks_safe(fn_name, fn_args, self._task))
            if _prefetch_flags['speculative_pre_hooks_safe']:
                _prefetch_flags['speculative_admission_safe'] = bool(
                    speculative_admission_safe(
                        self._task, fn_name, tc_id, fn_args))
                if _prefetch_flags['speculative_admission_safe']:
                    _prefetch_flags['has_executable_target'] = bool(
                        _has_executable_target(fn_name, fn_args))
        prefetch = bool(_bridge.call(
            'lifecycle_and_delivery.streaming_prefetch_plan',
            _prefetch_flags,
            sanitize=True,
        )['prefetch'])

        stream_start = (None if prefetch or not contract_allows_prefetch
                        else self._stream_start_port(fn_name, fn_args))

        # ── Emit tool_start SSE event immediately ──
        # The row must exist before the prefetch worker captures it.
        try:
            self._emit_tool_start(
                fn_name, fn_args, tc_id,
                json.dumps(fn_args, ensure_ascii=False, separators=(',', ':')),
                caller=tool_call.get('caller'),
                signature_arguments=fn_args_raw,
                queued=not (prefetch or stream_start))
        except Exception as e:
            logger.debug('[%s] StreamingToolExec: tool_start emission failed '
                         'for %s: %s', self._tid, fn_name, e)

        if stream_start is not None:
            logger.info('[%s] StreamingToolExec: starting %s (tc_id=%s) as its '
                        'arguments completed, while the model streams',
                        self._tid, fn_name, tc_id)
            stream_start.start(self._task, fn_name, fn_args)
            return

        if prefetch:
            self._submitted_count += 1
            t0 = time.monotonic()
            logger.info('[%s] StreamingToolExec: pre-executing %s (tc_id=%s) '
                        'while model streams',
                        self._tid, fn_name, tc_id)

            try:
                future = self._pool.submit(
                    self._execute_one_for_call, fn_name, fn_args, tc_id
                )
            except Exception as error:
                self._submitted_count -= 1
                # Speculative prefetch is an observer/latency optimization.
                # Pool shutdown or an unstarted worker failure must not escape into the provider
                # SSE callback and terminate an otherwise healthy model stream;
                # the ordinary post-stream tool path will execute this call.
                logger.warning(
                    '[%s] StreamingToolExec: prefetch submit failed for %s '
                    '(tc_id=%s); deferring to post-stream execution: %s',
                    self._tid, fn_name, tc_id, error,
                )
                announced = self._announced.get(tc_id)
                if announced is not None and announced[1].get('status') == 'searching':
                    announced[1]['status'] = 'queued'
                return
            self._futures[tc_id] = (future, fn_name, fn_args, t0)

    def _stream_start_port(self, fn_name: str, fn_args: dict):
        """The declared port that starts this side-effecting call now, or None to hold it.

        Only a tool declared ``ToolSpec.stream_start_by_name`` starts before
        its response ends, and only when the ordinary dispatch would run it
        without a human gate: the call is in this request's contract catalog,
        the role policy admits it, no dispatch-grant fence applies, and the
        conversation is not in attended Manual approval. A dispatch-bound
        Coordinator Turn (every lead continuation wake) starts after the same
        dispatch admission its ordinary dispatch runs; a dispatched Worker's
        call keeps its fence until its response ends.
        """
        from lib.tools.registry import stream_start_port
        port = stream_start_port(fn_name)
        if port is None:
            return None
        documents = self._task.get('_toolContractDocumentsByName')
        cfg = self._task.get('config') or {}
        if (not isinstance(documents, Mapping) or fn_name not in documents
                or (self._task.get('_attended') and cfg.get('autoApply') is False)):
            return None
        try:
            from lib.project_dispatch.admission import ROLE_KEY, is_dispatch_task
            from lib.tasks_pkg.coordinator_policy import coordinator_call_rejection
            from lib.tasks_pkg.delegate_mode import delegate_call_rejection
            if is_dispatch_task(self._task):
                if (self._task.get(ROLE_KEY) or {}).get('mode') != 'coordinator':
                    return None
                from lib.project_dispatch import scope
                scope.admit_call(self._task, fn_name, fn_args, project_path=self._project_path)
            if (coordinator_call_rejection(self._task, fn_name, fn_args, self._project_path)
                    or delegate_call_rejection(self._task, fn_name, fn_args)):
                return None
        except Exception as error:
            logger.info('[%s] StreamingToolExec: holding %s for its final response: %s',
                        self._tid, fn_name, error)
            return None
        return port

    def _emit_tool_start(self, fn_name: str, fn_args: dict, tc_id: str,
                         tc_args_str: str, caller=None,
                         signature_arguments: str | None = None,
                         queued: bool = False):
        """Emit a tool_start SSE event + append round entry to task.

        Uses the same ``_build_tool_round_entry`` as ``parse_tool_calls``
        to ensure consistent roundNum assignment and display formatting.

        Requires ``task['toolRounds']`` and ``task['events_lock']`` to exist.
        Silently skips if the task doesn't have these (e.g. in unit tests).
        """
        # Guard: skip if task is not fully initialised (e.g. unit tests)
        if 'toolRounds' not in self._task:
            return

        from lib.tasks_pkg.manager import append_event
        from lib.tasks_pkg.tool_display import _build_tool_round_entry

        self._tool_round_num, round_entry, event_payload = _build_tool_round_entry(
            fn_name, fn_args, tc_id, tc_args_str,
            self._tool_round_num, self._project_enabled,
            conv_id=self._task.get('convId') or self._task.get('id'),
            task=self._task,
        )
        rn = round_entry['roundNum']

        if queued:
            round_entry['status'] = 'queued'
            event_payload['status'] = 'queued'

        # Tag with LLM round (same as parse_tool_calls does)
        round_entry['llmRound'] = self._round_num
        event_payload['llmRound'] = self._round_num
        if isinstance(caller, dict):
            round_entry['caller'] = dict(caller)
            event_payload['caller'] = dict(caller)
            if caller.get('type') == 'program' and caller.get('caller_id'):
                round_entry['_programCallId'] = caller['caller_id']
                event_payload['programCallId'] = caller['caller_id']

        # Append to task's toolRounds and emit SSE event
        self._task['toolRounds'].append(round_entry)
        append_event(self._task, event_payload)

        # Track as announced
        self._announced[tc_id] = (rn, round_entry)
        # The announced identity must derive from the SAME wire bytes the
        # final assembled assistant message carries. ``tc_args_str`` is the
        # validated serialization, and the contract validator fills schema
        # defaults (contracts._validate) — keying on it orphans every call
        # whose model omitted a defaulted arg once reconcile matches against
        # the raw final ``function.arguments``.
        signature_call = {
            'id': tc_id,
            'function': {
                'name': fn_name,
                'arguments': (signature_arguments
                              if isinstance(signature_arguments, str)
                              else tc_args_str),
            },
        }
        if caller is not None:
            signature_call['caller'] = caller
        signature = _stream_occurrence_signature(signature_call)
        if signature is not None:
            self._announced_signatures[tc_id] = signature
        self._announced_count += 1

        logger.info('[%s] StreamingToolExec: early tool_start emitted for '
                    '%s (tc_id=%s, rn=%d) — UI shows activity immediately',
                    self._tid, fn_name, tc_id, rn)

    def _publish_prefetch_presentation(self, fn_name, fn_args, content, tc_id):
        """Show a revocable result preview, never canonical model settlement."""
        if not getattr(content, 'cacheable', True):
            return
        from lib.tools.result_value import tool_result_failure_verdict
        if tool_result_failure_verdict(content):
            return
        with self._presentation_lock:
            announced = self._announced.get(tc_id)
            if (announced is None or id(announced[1]) in self._retired_occurrences
                    or self._task.get('aborted')):
                return
            rn, round_entry = announced
            if (round_entry.get('_toolResultPublicationClosed')
                    or round_entry.get('status') not in (
                        None, 'queued', 'searching', 'executing')):
                return
            from lib.tasks_pkg.executor import _finalize_tool_round
            from lib.tasks_pkg.tool_dispatch._flags import _build_cache_hit_meta
            from lib.tasks_pkg.tool_dispatch._reuse import (
                publish_cached_result_presentation)
            from lib.tasks_pkg.tool_search_projection import (
                cached_tool_search_projection)
            from lib.tools.gateway import SEARCH_TOOLS_NAME
            from lib.tools.result_projection import (
                TOOL_RESULT_PROJECTION_ITEMS_KEY,
                TOOL_RESULT_PRODUCER_METADATA_KEY)
            display = getattr(content, 'display_results', None)
            projection = (cached_tool_search_projection(content)
                          if fn_name == SEARCH_TOOLS_NAME else None)
            try:
                publish_cached_result_presentation(
                    self._task, fn_name, fn_args, rn, round_entry,
                    content=content, is_prefetch=True, display=display,
                    engine_breakdown=getattr(content, 'engine_breakdown', None),
                    vertical=getattr(content, 'vertical', None),
                    search_diag=getattr(content, 'search_diag', None),
                    search_projection=projection,
                    build_hit_meta=_build_cache_hit_meta,
                    finalize=lambda task, round_num, row, results, **kwargs:
                        _finalize_tool_round(
                            task, round_num, row, results, status='executing',
                            extra_event_fields={'speculativePreview': True},
                            **kwargs))
                for key, value in (
                        (TOOL_RESULT_PROJECTION_ITEMS_KEY,
                         getattr(content, 'result_projection_items', None)),
                        (TOOL_RESULT_PRODUCER_METADATA_KEY,
                         getattr(content, 'result_producer_metadata', None))):
                    if value is not None:
                        round_entry[key] = value
                round_entry['_speculativePresentation'] = True
            except Exception as error:
                logger.debug(
                    '[%s] StreamingToolExec: provisional presentation failed '
                    'for %s: %s', self._tid, fn_name, error)

    def _execute_one_for_call(self, fn_name: str, fn_args: dict, tc_id: str) -> str | tuple:
        from lib.tools.execution_timing import tool_execution_timing
        with tool_execution_timing(fn_name, task_id=self._task.get('id'),
                conversation_id=self._task.get('convId'), tool_call_id=tc_id):
            from lib.tasks_pkg.tool_dispatch._flags import (
                _PROJECT_CACHEABLE_TOOLS, _ToolResultCacheReceipt,
            )
            from lib.write_freshness import project_read_cache_generation
            generation = project_read_cache_generation()
            from lib.tasks_pkg.tool_dispatch._prefetch import (
                PrefetchedCacheEntry, PrefetchedExecutionError, capture_prefetch,
            )
            announced = self._announced.get(tc_id)
            receipt = (capture_prefetch(self._task, fn_name, tc_id, fn_args,
                       announced[1], self._project_path) if announced else None)
            from lib import write_freshness
            try:
                with write_freshness.collect_call_observations() as observed:
                    content = self._execute_one(fn_name, fn_args)
            except Exception as error:
                if fn_name == 'web_search' and receipt is not None:
                    return receipt.bind(PrefetchedExecutionError(error.with_traceback(None)))
                raise
            if announced is not None and observed:
                # A served prefetch never reaches the handler that stamps reads.
                with self._presentation_lock:
                    write_freshness.stamp_turn_observations(
                        announced[1], self._task.get('_turnId'), observed)
            self._publish_prefetch_presentation(fn_name, fn_args, content, tc_id)
            payload = getattr(content, 'prefetched_source_result', None)
            if receipt is not None and not getattr(content, 'cacheable', True) and payload is not None:
                return receipt.bind(payload)
            if (fn_name == 'web_search' and receipt is not None
                    and getattr(content, 'cacheable', True)):
                # Search outcomes (including empty/partial observations) belong
                # to this announced occurrence, never an argument-only cache.
                cached_content, _ = self._prepare_cache_value(content, fn_name)
                entry = (cached_content, True, 'prefetch',
                         getattr(content, 'display_results', None),
                         getattr(content, 'engine_breakdown', None),
                         getattr(content, 'vertical', None),
                         getattr(content, 'search_diag', None))
                projection = getattr(content, 'result_projection_items', None)
                metadata = getattr(content, 'result_producer_metadata', None)
                if projection is not None or metadata is not None:
                    entry += (projection,)
                if metadata is not None:
                    entry += (metadata,)
                return receipt.bind(PrefetchedCacheEntry(entry))
            if fn_name in _PROJECT_CACHEABLE_TOOLS:
                return _ToolResultCacheReceipt((content,), generation)
            return content

    def _execute_one(self, fn_name: str, fn_args: dict) -> str:
        """Execute a single read-only tool call in a background thread.

        Uses the same underlying tool functions as the normal pipeline
        but without the event/round_entry overhead.

        Returns:
            Tool result content as string.
        """
        from lib.project_dispatch.admission import is_dispatch_task
        file_scope = admission = None
        if is_dispatch_task(self._task):
            # Same single admission as the serial executor, before any effect;
            # a refusal defers the call to the pipeline, which fails the turn.
            from lib.project_dispatch.scope import admit_call
            file_scope, admission = admit_call(self._task, fn_name, fn_args, self._project_path)
        from lib.tasks_pkg.coordinator_policy import coordinator_call_rejection
        from lib.tasks_pkg.delegate_mode import delegate_call_rejection
        denial = (coordinator_call_rejection(self._task, fn_name, fn_args, self._project_path)
                  or delegate_call_rejection(self._task, fn_name, fn_args))
        if denial:
            return _ContentWithDisplayResults(denial, cacheable=False)

        # Abort check: skip execution if user already clicked Stop
        if self._task.get('aborted'):
            logger.info('[%s] StreamingToolExec: skipping %s — task aborted',
                        self._tid, fn_name)
            return _ContentWithDisplayResults(
                stopped_tool_result(self._task.get('_abort_reason')), cacheable=False)

        try:
            if fn_name in ('read_files', 'search_files', 'grep_search',
                           'find_files', 'list_dir'):
                from lib.project_mod.tools import execute_tool
                # Pass conv_id so namespaced paths resolve against this
                #   conversation's root registry (prevents concurrent-task
                #   clobber — see lib/project_mod/config.py::set_conv_roots).
                from lib.tasks_pkg.workspace_delivery import (
                    ensure_execution_roots, execution_root_key, route_project_tool_args)
                # The handler's admission phases, so a slow prefetched call
                # attributes the same steps as ordinary dispatch.
                from lib.tools.execution_timing import timing_phase
                with timing_phase('project_admission'):
                    _policy = ensure_execution_roots(self._task)
                    _conv_id = execution_root_key(self._task)
                    fn_args = route_project_tool_args(self._task, fn_name, fn_args)
                # This pre-exec path bypasses _handle_project_tool (its result
                #   is served as a prefetch hit), so it acquires the call's
                #   applicable project rules itself, as the handler does: after
                #   routing, before I/O, never inside a confined file grant. A
                #   failure defers the read to the handler, which refuses it
                #   rather than serve it without its rules.
                if file_scope is None:
                    from lib.tasks_pkg.project_guidance import check_project_guidance
                    with timing_phase('project_admission'):
                        check_project_guidance(self._task, fn_name, fn_args)
                _base = ((_policy or {}).get('primaryPath')
                         or self._project_path or '.')
                _projection_items = [] if fn_name == 'read_files' else None

                _read_observations = []
                _execute_kwargs = {'task': self._task}
                if _projection_items is not None:
                    _execute_kwargs['result_projection_items'] = _projection_items

                    _execute_kwargs['read_observations'] = _read_observations
                from contextlib import nullcontext
                from lib.project_dispatch.admission import admitted_call
                # The tool's own dispatch scope decides from this call's admission.
                with admitted_call(admission) if admission is not None else nullcontext():
                    _content = execute_tool(
                        fn_name, fn_args, _base, conv_id=_conv_id,
                        **_execute_kwargs)
                # Write-freshness token — THIS pre-exec path bypasses
                #   _handle_project_tool (its result is cached as authoritative
                #   and the serial pipeline skips re-execution), so the
                #   handler's record_read_paths never runs for streamed reads.
                #   Without the stamp here, a conversation that READ a file is
                #   unprotected on its next write (fail-open clobber), and a
                #   refused write can NEVER recover — the instructed re-read
                #   lands here and refreshes nothing (production refusal loop,
                #   2026-07-25: repeated 'stale' refusals after each re-read).
                if fn_name == 'read_files':
                    try:
                        from lib.tasks_pkg.handlers._write_freshness_gate import (
                            record_read_paths,
                        )
                        record_read_paths(self._task, fn_args,
                                          self._project_path, _content,
                                          observations=_read_observations)
                    except Exception as _fe:
                        logger.debug('[%s] StreamingToolExec: freshness '
                                     'read-token record failed (non-fatal): %s',
                                     self._tid, _fe)
                _producer_metadata = None
                if (fn_name in ('search_files', 'grep_search')
                        and isinstance(_content, str)):
                    from lib.project_mod.read_tools import (
                        grep_result_was_truncated,
                    )
                    if grep_result_was_truncated(_content):
                        _producer_metadata = {
                            'status': 'partial', 'truncated': True}
                if (isinstance(_content, str)
                        and (_projection_items or _producer_metadata)):
                    _content = _ContentWithResultProjection(
                        _content, _projection_items,
                        producer_metadata=_producer_metadata)
                return _content

            elif fn_name == 'web_search':
                # Delegate to the SINGLE SOURCE OF TRUTH for search —
                # handlers.search._web_search_one — so the streaming pre-exec
                # path is byte-identical to the serial handler: the vertical
                # thread-pool is shut down (the old inline copy LEAKED a pool
                # per vertical query), perform_web_search is wrapped in the
                # same try/except safety net (graceful search_diag on failure
                # instead of an escaping exception / raw error string), and the
                # vertical-timeout is the same. Same authoritative-cache
                # hazard as the fetch_url fix: this result is cached and the
                # serial pipeline SKIPS re-execution, so any drift here was
                # silently served. (Lazy import avoids a cycle.)
                from lib.tasks_pkg.handlers.search._presentation import (
                    failed_search_observation, format_search_observations,
                    oversized_query_refusal, search_observation,
                )
                queries = fn_args.get('queries')
                batch_mode = bool(queries and isinstance(queries, list))
                single_refusal = '' if batch_mode else oversized_query_refusal(
                    fn_args.get('query', ''))
                if single_refusal:
                    # A refusal is a completed failure: the serial handler
                    # settles this exact occurrence, never a cached read.
                    return _ContentWithDisplayResults(
                        single_refusal, [], cacheable=False)
                from lib.tasks_pkg.handlers.search._handlers import _load_search_backend
                search_core, format_search_for_tool_response = _load_search_backend()
                from lib.tasks_pkg.handlers.search._display import (
                    _format_search_display_for_results,
                    _vertical_to_sse_payload,
                )
                user_question = self._task.get('lastUserQuery', '')
                task_config = self._task.get('config') or {}
                ui_language = str(task_config.get('uiLang') or '')
                search_context = {'ui_language': ui_language} if ui_language else {}
                from lib.search.browser_scope import select_search_browser
                from lib.site_doctor.ownership import search_knowledge_scope
                configured_client_id = task_config.get('browserClientId') or ''

                # Resolve an unselected browser once, then bind that exact
                # owner/device inside every worker thread. ContextVars do not
                # propagate through ThreadPoolExecutor on their own.
                selected_binding = select_search_browser(
                    task=self._task, client_id=configured_client_id)

                batch_plan = _bridge.call('runtime_and_workspace.extract_web_search_batch_specs', {
                    'fn_args': fn_args,
                })
                batch_depth = batch_plan['batch_depth']
                if batch_mode:
                    from lib.tasks_pkg.handlers._adapter import run_batch_concurrent
                    from threading import Event
                    observed_drift = Event()
                    specs = [tuple(spec) for spec in batch_plan['specs']]

                    def _worker(spec):
                        q, f, v, d = spec
                        call_ctx = dict(search_context)
                        if d != 'standard':
                            call_ctx['depth'] = d
                        with selected_binding.activate(), search_knowledge_scope(
                                self._task, selected_binding) as knowledge:
                            results, search_diag, breakdown, vertical_result = search_core._web_search_one(
                                q, user_question, f, vertical=v, **call_ctx)
                            if knowledge is not None and knowledge.observed_drift:
                                observed_drift.set()
                        return (results, search_diag, breakdown, vertical_result)

                    refusals = [oversized_query_refusal(q) for q, _f, _v, _d in specs]
                    ran = iter(run_batch_concurrent(
                        [spec for spec, refusal in zip(specs, refusals) if not refusal],
                        _worker, max_workers=5, tag='Search',
                        abort=lambda: bool(self._task.get('aborted'))))
                    all_display_results = []
                    verticals = []
                    observations = []
                    diagnostics = []
                    for (q, _f, _v, _d), refusal in zip(specs, refusals):
                        if refusal:
                            observations.append(failed_search_observation(q, refusal))
                            continue
                        item = next(ran)
                        if item is None:
                            observations.append(failed_search_observation(q))
                            continue
                        results, diag, breakdown, vertical_result = item
                        observations.append(search_observation(
                            q, results, diag, breakdown, vertical_result))
                        if diag:
                            diagnostics.append({'query': q, **diag})
                        disp = _format_search_display_for_results(results)
                        for dr in disp:
                            dr['_q'] = q
                        all_display_results.extend(disp)
                        if vertical_result:
                            payload = _vertical_to_sse_payload(vertical_result)
                            if payload:
                                payload = dict(payload)
                                payload['query'] = q
                                verticals.append(payload)
                    formatted = _ContentWithDisplayResults(
                        format_search_observations(
                            observations, format_search_for_tool_response),
                        all_display_results,
                        cacheable=not observed_drift.is_set(),
                    )
                    if diagnostics:
                        formatted.search_diag = {'batch': diagnostics}
                    if verticals:
                        formatted.vertical = {'batch': verticals}
                    return formatted

                # ── Single query ──
                query = fn_args.get('query', '')
                vertical_param = fn_args.get('vertical', 'auto')
                freshness = fn_args.get('freshness', '')
                single_ctx = dict(search_context)
                if batch_depth != 'standard':
                    single_ctx['depth'] = batch_depth
                with selected_binding.activate(), search_knowledge_scope(
                        self._task, selected_binding) as knowledge:
                    results, search_diag, engine_breakdown, vertical_result = search_core._web_search_one(
                        query, user_question, freshness, vertical=vertical_param,
                        **single_ctx)
                formatted_text = format_search_observations([
                    search_observation(query, results, search_diag,
                                       engine_breakdown, vertical_result)],
                    format_search_for_tool_response)
                display_results = _format_search_display_for_results(results)
                formatted = _ContentWithDisplayResults(formatted_text, display_results,
                    cacheable=not (knowledge is not None and knowledge.observed_drift))
                if search_diag:
                    formatted.search_diag = search_diag
                if engine_breakdown:
                    formatted.engine_breakdown = engine_breakdown
                vertical_payload = _vertical_to_sse_payload(vertical_result)
                if vertical_payload:
                    formatted.vertical = vertical_payload
                return formatted

            elif fn_name == 'fetch_url':
                # Delegate to the SINGLE SOURCE OF TRUTH for URL fetching —
                # handlers.search._fetch_url_one — so the streaming pre-exec
                # path handles binary file assets (staged to data/fetched/ for
                # read_files) and text assets (SVG/JSON/source returned raw,
                # skipping the article filter) IDENTICALLY to the serial
                # pipeline. Using the old text-only fetch_page_content here
                # silently returned nothing for those URLs, and because this
                # result is injected into _tool_result_cache as authoritative,
                # the serial pipeline then SKIPPED re-execution — so the loss
                # was invisible. (Lazy import avoids a cycle: search.py imports
                # from executor, which streaming_tool_executor also uses.)
                from lib.tasks_pkg.handlers.search._core import _fetch_url_one
                from lib.tasks_pkg.handlers.search._display import _format_fetch_display
                from lib.tasks_pkg.handlers.search._presentation import (
                    fetch_failure_text, format_focused_fetch_passages,
                    join_fetch_results, retain_fetch_sources,
                )
                from lib.tasks_pkg.tool_display import _short_url
                user_question = self._task.get('lastUserQuery', '')
                from lib.search.browser_scope import select_search_browser
                configured_client_id = (
                    (self._task.get('config') or {}).get('browserClientId') or '')
                selected_binding = select_search_browser(
                    task=self._task, client_id=configured_client_id)

                urls = fn_args.get('urls')
                if urls and isinstance(urls, list):
                    from concurrent.futures import Future, as_completed as _ac
                    from lib.observability import InstrumentedThreadPoolExecutor as _TP
                    url_list = _bridge.call('runtime_and_workspace.extract_fetch_url_targets', {
                        'fn_args': fn_args,
                    })
                    parts = [None] * len(url_list)
                    display_results = [None] * len(url_list)
                    image_groups = [()] * len(url_list)
                    fetched = [False] * len(url_list)
                    source_items = [None] * len(url_list)
                    source_truncated = False
                    browser_unknown = False
                    def _worker(target_url):
                        if self._task.get('aborted'):
                            return {
                                'url': target_url, 'page_content': None,
                                'is_pdf': False, 'raw_chars': 0,
                                'filtered_chars': 0,
                                'error_msg': stopped_tool_result(
                                    self._task.get('_abort_reason')),
                            }
                        with selected_binding.activate():
                            return _fetch_url_one(target_url, user_question)

                    with _TP(max_workers=max(1, len(url_list)), metric_pool='tool-stream-fetch') as pool:
                        futs = {}
                        for i, u in enumerate(url_list):
                            try:
                                future = pool.submit(_worker, u)
                            except Exception as error:
                                future = Future()
                                future.set_exception(error)
                            futs[future] = i
                        for f in _ac(futs):
                            idx = futs[f]
                            u = url_list[idx]
                            try:
                                item = f.result()
                            except Exception as e:
                                logger.debug('[%s] StreamingToolExec: batch fetch %r failed: %s',
                                             self._tid, u, e)
                                item = {
                                    'url': u, 'page_content': None, 'is_pdf': False,
                                    'raw_chars': 0, 'filtered_chars': 0,
                                    'error_msg': f'internal fetch error: {str(e)[:120]}',
                                    'saved_path': None, 'is_asset': False,
                                }
                            source_truncated |= bool(item.get('source_truncated'))
                            browser_unknown |= bool(item.get('browser_status_unknown'))
                            source_items[idx] = item
                            page_content = item.get('page_content')
                            fetched[idx] = bool(page_content)
                            filtered_chars = item.get('filtered_chars', 0)
                            if page_content:
                                parts[idx] = _bridge.call('runtime_and_workspace.format_fetch_content_part', {
                                    'url': u,
                                    'page_content': page_content,
                                    'filtered_chars': int(filtered_chars or 0),
                                    'browser_status_unknown': bool(item.get('browser_status_unknown')),
                                })
                            else:
                                parts[idx] = fetch_failure_text(item, task=self._task)
                            display_results[idx] = _format_fetch_display(item, _short_url)
                            image_groups[idx] = tuple(item.get('image_contents') or ())
                    text = retain_fetch_sources(
                        join_fetch_results([p for p in parts if p]),
                        [(url, item, part) for url, item, part in
                         zip(url_list, source_items, parts)])
                    formatted = _ContentWithDisplayResults(
                        text, [d for d in display_results if d is not None],
                        cacheable=all(fetched),
                    )
                    if not all(fetched):
                        formatted.prefetched_source_result = tuple(source_items)
                    if source_truncated or browser_unknown:
                        metadata = {'truncated': True} if source_truncated else {}
                        if browser_unknown:
                            metadata['browserHttpStatusUnknown'] = True
                        formatted.result_producer_metadata = metadata
                    all_images = tuple(img for group in image_groups for img in group)
                    if all_images:
                        formatted.image_contents = all_images
                    return formatted

                url = fn_args.get('url', '')
                with selected_binding.activate():
                    item = _fetch_url_one(url, user_question)
                page_content = item.get('page_content')
                filtered_chars = item.get('filtered_chars', 0)
                if page_content:
                    note = (' [HTTP status unknown: the browser did not report the '
                            'final document status; content is unverified.]'
                            if item.get('browser_status_unknown') else '')
                    focus_q = str(fn_args.get('query') or '').strip()
                    focused_trimmed = False
                    if focus_q and not str(fn_args.get('extract') or '').strip():
                        raw_source = item.get('fetched_source') or page_content
                        text, focused_trimmed = format_focused_fetch_passages(
                            url, focus_q, raw_source, unknown_note=note)
                        retained = retain_fetch_sources(text, [(url, item, text)], force=True)
                    else:
                        text = (f"Content from {url} "
                                f"({filtered_chars:,} chars):\n\n{page_content}{note}")
                        retained = retain_fetch_sources(text, [(url, item, text)])
                    formatted = _ContentWithDisplayResults(
                        retained,
                        [_format_fetch_display(item, _short_url)],
                    )
                    if (item.get('source_truncated') or focused_trimmed
                            or item.get('browser_status_unknown')):
                        metadata = ({'truncated': True}
                                    if (item.get('source_truncated') or focused_trimmed) else {})
                        if item.get('browser_status_unknown'):
                            metadata['browserHttpStatusUnknown'] = True
                        formatted.result_producer_metadata = metadata
                    images = tuple(item.get('image_contents') or ())
                    if images:
                        formatted.image_contents = images
                    return formatted
                formatted = _ContentWithDisplayResults(
                    fetch_failure_text(item, task=self._task),
                    [_format_fetch_display(item, _short_url)],
                    cacheable=False,
                )
                formatted.prefetched_source_result = (item,)
                return formatted

            return ''

        except Exception as e:
            # UnknownWorkspaceRootError is already logged ONCE as WARNING
            # at the raise site (lib/project_mod/tools.py) and will be
            # re-logged at INFO by executor._execute_tool_one after the
            # normal-pipeline fallback. Keep it at INFO here too so we
            # don't triple-log the same event in error.log.
            try:
                from lib.project_mod.config import UnknownWorkspaceRootError
                if isinstance(e, UnknownWorkspaceRootError):
                    logger.info(
                        '[%s] StreamingToolExec: pre-exec of %s hit '
                        'unknown workspace root (recoverable, returned '
                        'to LLM): %s', self._tid, fn_name, e)
                    raise
            except ImportError as _imp:
                logger.debug('[%s] UnknownWorkspaceRootError import '
                             'failed: %s', self._tid, _imp)
            logger.warning('[%s] StreamingToolExec: pre-exec of %s failed: %s',
                           self._tid, fn_name, e)
            raise

    @staticmethod
    def _normalize_image_result(content):
        """Convert image dict results to __screenshot__ protocol."""
        if not isinstance(content, dict):
            return content
        return _bridge.call('runtime_and_workspace.normalize_image_result', {
            'content': content,
        })

    def _prepare_cache_value(self, content, fn_name):
        """Prepare a tool result for cache storage.

        Handles image dicts by preserving them as-is (not stringifying)
        so the post-phase can detect ``__screenshot__`` and convert to
        ``image_url`` blocks instead of dumping base64 as plain text.

        Returns:
            (cache_content, content_len_for_log)
        """
        # Normalize image results from read_files
        content = self._normalize_image_result(content)
        if isinstance(content, dict) and content.get('__screenshot__'):
            # Log compressed size instead of len(dict) which would be key count
            sz = content.get('compressedSize', 0)
            return content, sz
        # Drop display sidecars already copied into explicit cache slots, but
        # keep host canonical evidence: flattening that into a plain string
        # would make authoritative prefetch silently destroy omitted source.
        content_str = content if type(content) is str else str(content)
        if getattr(content, 'canonical', None) is not None:
            from lib.tools.result_value import TrustedResultText
            content_str = _carry_trusted_result(
                TrustedResultText(content_str), content)
        return content_str, len(content_str)

    def inject_into_cache(self, task: dict) -> int:
        """Publish reusable results and exact completed occurrences to the cache owner.

        Waits for ALL submitted futures to complete (with a timeout),
        since these tools would be executed serially by the normal pipeline
        anyway — waiting for already-running work is strictly faster than
        cancelling and re-executing from scratch.

        Returns:
            Count of published reusable results and occurrence handoffs.
        """
        from lib.tasks_pkg.tool_dispatch._flags import (
            SEARCH_EVIDENCE_TOOLS,
            _ensure_tool_result_cache,
            _make_cache_key,
            _store_tool_result_cache_entry,
            _ToolResultCacheReceipt,
            _project_cache_entry_is_current,
        )
        _ensure_tool_result_cache(task)
        from lib.tasks_pkg.tool_dispatch._prefetch import PrefetchedToolResult, publish_prefetch

        def publish_occurrence(content, tc_id, fn_args):
            announced = self._announced.get(tc_id)
            return bool(announced and task is self._task and publish_prefetch(
                task, content, fn_args, announced[1], self._project_path))

        def _publish_result(content, tc_id, fn_name, fn_args, t0, *, waited=False) -> bool:
            if isinstance(content, PrefetchedToolResult):
                return publish_occurrence(content, tc_id, fn_args)
            generation = getattr(content, 'generation', None)
            if isinstance(content, _ToolResultCacheReceipt):
                if not _project_cache_entry_is_current(fn_name, content):
                    return False
                content = content[0]
            if not getattr(content, 'cacheable', True):
                logger.info('[%s] StreamingToolExec: %s%s outcome is not cacheable; deferring to normal pipeline',
                            self._tid, 'waited ' if waited else '', fn_name)
                return False
            elapsed = time.monotonic() - t0
            cache_key = _make_cache_key(fn_name, fn_args)
            _disp = getattr(content, 'display_results', None)
            _projection = getattr(content, 'result_projection_items', None)
            _producer_metadata = getattr(content, 'result_producer_metadata', None)
            cache_val, content_len = self._prepare_cache_value(content, fn_name)
            cache_entry = (
                cache_val, fn_name in SEARCH_EVIDENCE_TOOLS, 'prefetch', _disp,
                getattr(content, 'engine_breakdown', None),
                getattr(content, 'vertical', None),
                getattr(content, 'search_diag', None),
            )
            if _projection is not None or _producer_metadata is not None:
                cache_entry += (_projection,)
            if _producer_metadata is not None:
                cache_entry += (_producer_metadata,)
            _store_tool_result_cache_entry(task, cache_key, cache_entry, generation=generation)
            if not _project_cache_entry_is_current(fn_name, task['_tool_result_cache'].get(cache_key)):
                return False
            logger.info('[%s] StreamingToolExec: %s%s into dedup cache (%.1fs, %d chars%s)',
                        self._tid, 'waited and injected ' if waited else 'injected ',
                        fn_name, elapsed, content_len,
                        ', %d display_results' % len(_disp) if _disp else '')
            return True

        injected = 0
        pending = []
        for tc_id, (future, fn_name, fn_args, t0) in self._futures.items():
            if future.done() and not future.cancelled():
                try:
                    injected += int(_publish_result(future.result(timeout=0), tc_id, fn_name, fn_args, t0))
                except Exception as e:
                    logger.debug('[%s] StreamingToolExec: %s pre-exec failed, deferring to normal pipeline: %s',
                                 self._tid, fn_name, e)
            elif not future.done() and not future.cancelled():
                pending.append((tc_id, future, fn_name, fn_args, t0))

        _stragglers_timed_out = False
        if pending and task.get('aborted'):
            logger.info('[%s] StreamingToolExec: task aborted — cancelling %d pending tool(s): %s',
                        self._tid, len(pending), ', '.join(fn for _, _, fn, _, _ in pending))
            for _tc, future, *_ in pending:
                future.cancel()
        elif pending:
            logger.info('[%s] StreamingToolExec: waiting for %d still-running tool(s): %s',
                        self._tid, len(pending), ', '.join(fn for _, _, fn, _, _ in pending))
            for tc_id, future, fn_name, fn_args, t0 in pending:
                if task.get('aborted'):
                    logger.info('[%s] StreamingToolExec: abort detected while waiting — cancelling remaining', self._tid)
                    future.cancel()
                    continue
                try:
                    _wait_timeout = 60
                    if fn_name in ('search_files', 'grep_search', 'read_files', 'find_files', 'list_dir'):
                        try:
                            from lib.project_mod.read_tools import _get_io_timeout
                            _wait_timeout = _get_io_timeout(self._project_path or '.', default=60) + 10
                        except Exception as _e:
                            logger.debug('[%s] StreamingToolExec: cross-DC timeout probe unavailable: %s', self._tid, _e)
                    injected += int(_publish_result(future.result(timeout=_wait_timeout), tc_id, fn_name, fn_args, t0, waited=True))
                except (TimeoutError, _FuturesTimeoutError):
                    _stragglers_timed_out = True
                    logger.warning('[%s] StreamingToolExec: %s timed out after %ds, deferring to normal pipeline',
                                   self._tid, fn_name, _wait_timeout)
                except Exception as e:
                    logger.debug('[%s] StreamingToolExec: %s pre-exec failed, deferring to normal pipeline: %s',
                                 self._tid, fn_name, e)

        # Shutdown thread pool — cancel futures on abort, wait otherwise.
        # ``dispatch`` also calls this idempotently from ``finally`` so a
        # provider break/exception cannot strand queued speculative closures.
        # If any future timed out above it is still running; waiting again
        # (wait=True) would re-block the round past its deadline on the same
        # stragglers. Cancel the pending subset and return without waiting,
        # while keeping the normal fast path blocking.
        _aborted = task.get('aborted', False)
        if _stragglers_timed_out:
            self.close(cancel_futures=True, wait=False)
        else:
            self.close(cancel_futures=_aborted, wait=not _aborted)

        _total = self._submitted_count
        if _total > 0:
            logger.info('[%s] StreamingToolExec summary: %d submitted, '
                        '%d pre-computed and injected into cache',
                        self._tid, _total, injected)
        return injected

    @property
    def submitted_count(self) -> int:
        """Number of tools submitted for pre-execution."""
        return self._submitted_count
