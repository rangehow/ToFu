"""Coordinate cache diagnosis under one invocation-scoped state lock (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
import time
from typing import Any

from lib.cost import (
    is_responses_usage, normalize_usage, observed_cache_read,
    reported_responses_input_usage, responses_input_usage_evidence, split_input_tokens,
)
from lib.log import get_logger
from lib.model_info import is_claude
from lib.tasks_pkg.cache_tracking._state import (
    CacheState,
    _cache_lock,
    _cache_states,
    _state_key,
    _current_invocation,
    get_prev_turn_cache_read,
)
from lib.tasks_pkg.cache_tracking._hashing import (
    _diff_prefix_fields,
    _diff_tool_hashes,
    _first_changed_prefix_index,
    _hash_prefix_fields,
    _hash_system_prompt,
    _hash_tools,
    _hash_tools_per_tool,
    _is_current_prefix_field_snapshot,
)
from lib.tasks_pkg.cache_tracking._roi import _emit_l2_roi
from lib.tasks_pkg.cache_tracking._policy import (
    _MIN_CACHE_MISS_TOKENS as _MIN_CACHE_MISS_TOKENS,
    EDITABLE_TAIL_COUNT as EDITABLE_TAIL_COUNT,
    _MIN_NO_REUSE_TOKENS as _MIN_NO_REUSE_TOKENS,
    BUCKET_NAMESPACE as BUCKET_NAMESPACE,
    BUCKET_TURN_BOUNDARY as BUCKET_TURN_BOUNDARY,
    BUCKET_TTL_FLIP as BUCKET_TTL_FLIP,
    BUCKET_TTL_EXPIRY as BUCKET_TTL_EXPIRY,
    _TTL_EXPIRY_CAUSE as _TTL_EXPIRY_CAUSE,
    BUCKET_BREAKPOINT_LOST as BUCKET_BREAKPOINT_LOST,
    BUCKET_MID_WINDOW as BUCKET_MID_WINDOW,
    BUCKET_WRITE_UNSETTLED as BUCKET_WRITE_UNSETTLED,
    BUCKET_TOOL_NAME_BUDGET as BUCKET_TOOL_NAME_BUDGET,
    BUCKET_UPSTREAM as BUCKET_UPSTREAM,
    BUCKET_BODY_CHANGE as BUCKET_BODY_CHANGE,
    BUCKET_NO_BREAK as BUCKET_NO_BREAK,
    BUCKET_INDETERMINATE as BUCKET_INDETERMINATE,
    BUCKET_UNCACHED as BUCKET_UNCACHED,
    BUCKET_OTHER as BUCKET_OTHER,
    _classify_break as _classify_break,
    _resolve_break_cause as _resolve_break_cause,
    classify_verdict as classify_verdict,
    uncached_round,
)
from lib.tasks_pkg.cache_tracking._wire import (
    _wire_evidence_from_usage, _detect_namespace_switch,
    compare_durable_baseline, compare_wire_evidence,
)
from lib.tasks_pkg.cache_tracking import _health
from lib.tasks_pkg.cache_tracking._advance import advance_cache_observation
from lib.tasks_pkg.cache_tracking._report import BreakReport, report_confirmed_break
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)


@dataclass(frozen=True)
class _ClientChangeEvidence:
    """Fallback hashes and named client changes for one cache round."""

    system_hash: str
    message_count: int
    tools_hash: str
    per_tool_hashes: dict
    prefix_field_hashes: list
    client_changes: dict
    prefix_mutated: bool
    prefix_culprits: list
    first_changed_prefix_index: int


def _validated_wire_region_hash(region: Any, field: str) -> str:
    return str(_rust_call('cache.validated_wire_region_hash', {
        'region': region, 'field': field,
    }))


def _region_hash_changed(previous: Any, current: Any, field: str) -> bool:
    return bool(_rust_call('cache.region_hash_changed', {
        'previous': previous, 'current': current, 'field': field,
    }))


def _prefix_mutation_content_fingerprints(
        messages: list, culprits: list, max_report: int = 3) -> str:
    try:
        return str(_rust_call('cache.prefix_mutation_fingerprints', {
            'messages': messages,
            'culprits': [str(c) for c in culprits],
            'max_report': int(max_report),
        }))
    except Exception as _e:
        logger.debug('[CacheTrack] prefix-mutation fingerprint failed: %s', _e)
        return ''


def _detect_client_changes(prev, messages, tools, model, wire_evidence, *,
                           conv_id):
    """Compute source-level change evidence once, outside break policy."""
    system_hash = _hash_system_prompt(messages)
    message_count = len(messages)
    current_wire_tools_hash = _validated_wire_region_hash(
        wire_evidence.region, 'tools')
    previous_wire_tools_hash = _validated_wire_region_hash(
        prev.wire_region, 'tools')
    wire_tools_comparable = bool(
        current_wire_tools_hash and previous_wire_tools_hash)
    wire_tools_changed = (
        wire_tools_comparable
        and current_wire_tools_hash != previous_wire_tools_hash)
    if prev.call_count == 0 or not wire_tools_comparable or wire_tools_changed:
        tools_hash = _hash_tools(tools)
        per_tool_hashes = _hash_tools_per_tool(tools)
    else:
        tools_hash = prev.tools_hash
        per_tool_hashes = prev.per_tool_hashes

    previous_prefix_count = (
        prev.prefix_field_count if prev.call_count > 0 else 0)
    new_prefix_count = max(0, message_count - EDITABLE_TAIL_COUNT)
    hash_count = max(previous_prefix_count, new_prefix_count)
    all_prefix_hashes = _hash_prefix_fields(messages, hash_count)
    current_previous_range = (
        all_prefix_hashes if previous_prefix_count == hash_count
        else all_prefix_hashes[:previous_prefix_count])
    prefix_field_hashes = (
        all_prefix_hashes if new_prefix_count == hash_count
        else all_prefix_hashes[:new_prefix_count])

    client_changes = {}
    prefix_mutated = False
    prefix_culprits = []
    first_changed_prefix_index = -1
    if prev.call_count > 0:
        first_changed_prefix_index = _first_changed_prefix_index(
            prev.prefix_field_hashes, current_previous_range)
        if system_hash != prev.system_hash:
            client_changes['system_prompt'] = 'changed'
        if tools_hash != prev.tools_hash:
            tool_diffs = _diff_tool_hashes(
                prev.per_tool_hashes, per_tool_hashes)
            client_changes['tools'] = (
                f'changed: [{", ".join(tool_diffs)}]' if tool_diffs
                else 'changed (ordering or meta)')
        if model != prev.model:
            client_changes['model'] = f'{prev.model} → {model}'
        if message_count < prev.message_count:
            client_changes['message_count'] = (
                f'{prev.message_count} → {message_count} (compacted)')
        if (previous_prefix_count > 0
                and prev.prefix_field_hashes
                and _is_current_prefix_field_snapshot(
                    prev.prefix_field_hashes)
                and current_previous_range != prev.prefix_field_hashes
                and not prev.compaction_pending):
            prefix_mutated = True
            prefix_culprits = _diff_prefix_fields(
                prev.prefix_field_hashes, current_previous_range)
            try:
                _intended_idx = int(getattr(
                    prev, 'expected_rewrite_index', -1))
            except (TypeError, ValueError):
                _intended_idx = -1
            if (_intended_idx >= 0
                    and first_changed_prefix_index >= _intended_idx):
                logger.debug(
                    '[CacheTrack] conv=%s call=%d expected prefix rewrite '
                    'at api-form index %d (intended %d)',
                    conv_id, prev.call_count + 1,
                    first_changed_prefix_index, _intended_idx)
            else:
                logger.warning(
                    '[CacheTrack] conv=%s call=%d ⚠ PREFIX MUTATION DETECTED: '
                    'messages[0:%d] content hash changed without compaction. '
                    'This will cause a cache miss. changed=[%s]%s',
                    conv_id, prev.call_count + 1, previous_prefix_count,
                    ', '.join(prefix_culprits) or '?',
                    _prefix_mutation_content_fingerprints(
                        messages, prefix_culprits))

    return _ClientChangeEvidence(
        system_hash=system_hash,
        message_count=message_count,
        tools_hash=tools_hash,
        per_tool_hashes=per_tool_hashes,
        prefix_field_hashes=prefix_field_hashes,
        client_changes=client_changes,
        prefix_mutated=prefix_mutated,
        prefix_culprits=prefix_culprits,
        first_changed_prefix_index=first_changed_prefix_index,
    )


def _emit_round_record(conv_id, call_num, verdict, *, ns_switch, ttl_flip,
                       breakpoint_lost, body_identical, namespace_verified,
                       cache_read, cache_write, elapsed, culprits=None,
                       model='', wire_available=False, wire_changed=False,
                       read_collapsed=False, lane='', tool_count=None,
                       wire_tool_count=None, wire_tool_name_bytes=None,
                       wire_tool_name_budget_bytes=None,
                       cold_group='', affinity='', request_identity=None, trace_id='',
                       peer='', baseline='none', responses_usage=None, cache_exchange=None):
    """Emit ONE machine-readable per-round cache-verdict record."""
    try:
        from lib.llm.cache_exchange import loggable_cache_exchange
        exchange = loggable_cache_exchange(cache_exchange)
        built = _rust_call('cache.build_round_record', {
            'conv_id': conv_id or '',
            'call_num': int(call_num),
            'verdict': verdict if isinstance(verdict, dict) else None,
            'ns_switch': list(ns_switch or []),
            'ttl_flip': bool(ttl_flip),
            'breakpoint_lost': bool(breakpoint_lost),
            'body_identical': bool(body_identical),
            'wire_available': bool(wire_available),
            'wire_changed': bool(wire_changed),
            'read_collapsed': bool(read_collapsed),
            'namespace_verified': bool(namespace_verified),
            'cache_read': int(cache_read) if cache_read is not None else None,
            'cache_write': int(cache_write or 0),
            'elapsed': float(elapsed or 0.0),
            'baseline': baseline,
            'exchange': exchange,
            'responses_usage': responses_usage,
            'model': str(model) if model else '',
            'lane': lane or '',
            'tool_count': int(tool_count) if tool_count is not None else None,
            'wire_tool_count': int(wire_tool_count) if wire_tool_count is not None else None,
            'wire_tool_name_bytes': int(wire_tool_name_bytes) if wire_tool_name_bytes is not None else None,
            'wire_tool_name_budget_bytes': int(wire_tool_name_budget_bytes) if wire_tool_name_budget_bytes else None,
            'cold_group': str(cold_group) if cold_group else '',
            'affinity': str(affinity) if affinity else '',
            'peer': str(peer) if peer else '',
            'request_identity': request_identity if isinstance(request_identity, dict) else None,
            'trace_id': trace_id if isinstance(trace_id, str) else '',
            'culprits': [str(c) for c in list(culprits or [])[:8]],
        })
        logger.info('[CacheRoundRecord] %s', built['json_line'])
        _health.read_share_monitor.observe(built['record'])
    except Exception as _rre:
        logger.debug('[CacheTrack] round-record emit failed: %s', _rre)


def _emit_pending_l2_roi(prev, conv_id, cache_write, cache_read, usage, *,
                         user_id, model, now, responses_usage):
    _roi = prev.pending_l2_roi
    prev.pending_l2_roi = None
    _uncached_next = None
    _input_next = None
    if responses_usage is not None:
        _input_next = responses_usage['input_tokens']
        cache_write = responses_usage['cache_write']
        if _input_next is not None and cache_read is not None:
            _uncached_next = _input_next - cache_read
    elif usage:
        try:
            _uncached_next, _input_next = split_input_tokens(usage)
        except Exception as _e:
            logger.debug('[CacheTrack] L2 ROI cost split failed: %s', _e)
    _emit_l2_roi(conv_id, _roi, user_id=user_id, following_round=True,
                 cache_write_rebilled=cache_write,
                 cache_read_next=cache_read,
                 cache_uncached_next=_uncached_next,
                 input_next=_input_next,
                 turn_boundary=(prev.call_count == 0),
                 model=model or '', now=now)


def _cache_observation_elapsed(prev, now, scope, key, user_id, conv_id,
                               durable_time=0.0):
    if prev.last_update_time:
        return now - prev.last_update_time
    _latest_sib = float(durable_time or 0.0)
    for _sk, _sst in _cache_states.items():
        if (scope is None and _sk[0] == user_id
                and _sk[1] == conv_id and _sk != key
                and _sst.last_update_time > _latest_sib):
            _latest_sib = _sst.last_update_time
    return now - _latest_sib if _latest_sib else 0


@dataclass(frozen=True)
class _RoundBaseline:
    kind: str
    elapsed: float
    culprits: tuple = ()
    routing_diff: tuple = ()


def _round_baseline(prev, now, scope, key, user_id, conv_id, wire_evidence,
                    model, cache_read) -> _RoundBaseline:
    durable = (scope.durable_baseline
               if scope is not None and prev.call_count == 0
               and scope.rounds_seen == 0 else None)
    elapsed = _cache_observation_elapsed(
        prev, now, scope, key, user_id, conv_id,
        durable_time=(durable or {}).get('updated_at', 0.0))
    if not durable:
        return _RoundBaseline('live' if prev.call_count > 0 else 'none', elapsed)
    comparison = compare_durable_baseline(
        durable, wire_evidence, conv_id=conv_id, model=model,
        cache_read=cache_read)
    return _RoundBaseline('durable', elapsed, tuple(comparison.culprits),
                          tuple(comparison.routing_diff))


def _round_record_context(scope, tools, model, call_count, wire_evidence, usage) -> dict:
    lane = ('unscoped' if scope is None
            else 'conversation' if scope.lane == 'conversation'
            else 'isolated')
    tool_count = len(tools) if isinstance(tools, (list, tuple)) else None
    cold_group = _health.read_share_monitor.cold_group({
        'call': call_count, 'model': model, 'lane': lane, 'tools': tool_count,
        'wire_tool_name_bytes': wire_evidence.tool_name_bytes})
    routing = wire_evidence.routing if isinstance(wire_evidence.routing, dict) else {}
    network_route = (usage or {}).get('_network_route')
    return {
        'lane': lane, 'tool_count': tool_count,
        'peer': (network_route.get('peer') or ''
                 if isinstance(network_route, dict) else ''),
        'request_identity': (usage or {}).get('_request_identity'),
        'cache_exchange': (usage or {}).get('_cache_exchange'),
        'trace_id': (usage or {}).get('trace_id', ''),
        'wire_tool_count': wire_evidence.tool_count,
        'wire_tool_name_bytes': wire_evidence.tool_name_bytes,
        'wire_tool_name_budget_bytes': wire_evidence.tool_name_budget_bytes,
        'cold_group': cold_group,
        'affinity': str(routing.get('affinity') or '').split('@', 1)[0],
    }


def _cache_verdict_finisher(
    conv_id, prev, _ns_switch, _ttl_flip,
    _breakpoint_lost, _wire_proven_identical, _ns_verified_same, cache_read,
    cache_write, elapsed, _wire_culprits, model,
    _wire_available, _wire_prefix_changed, _read_collapsed, client_changes,
    prefix_mutation_break, _prefix_culprits, _wire_tools_verified, _wire_system_verified,
    turn_boundary_break, _cross_turn_prev_read, prev_cache_read, lane='',
    tool_count=None, wire_tool_count=None, wire_tool_name_bytes=None,
    wire_tool_name_budget_bytes=None,
    cold_group='', affinity='', request_identity=None, trace_id='', peer='',
    round_baseline=None, responses_usage=None, cache_exchange=None,
):
    def _finish(v, record_as=None):
        _emit_round_record(
            conv_id, prev.call_count,
            record_as if record_as is not None else v,
            ns_switch=_ns_switch or list(round_baseline.routing_diff),
            ttl_flip=_ttl_flip,
            breakpoint_lost=_breakpoint_lost,
            body_identical=_wire_proven_identical,
            namespace_verified=_ns_verified_same,
            cache_read=cache_read, cache_write=cache_write,
            elapsed=elapsed,
            culprits=[*_wire_culprits, *(c for c in round_baseline.culprits
                                         if c not in _wire_culprits)],
            model=model,
            wire_available=_wire_available,
            wire_changed=_wire_prefix_changed,
            read_collapsed=_read_collapsed, lane=lane, tool_count=tool_count,
            wire_tool_count=wire_tool_count,
            wire_tool_name_bytes=wire_tool_name_bytes,
            wire_tool_name_budget_bytes=wire_tool_name_budget_bytes, cold_group=cold_group,
            affinity=affinity, request_identity=request_identity, trace_id=trace_id,
            peer=peer, baseline=round_baseline.kind, responses_usage=responses_usage,
            cache_exchange=cache_exchange)
        if v:
            return _rust_call('cache.enrich_verdict_reasons', {
                'verdict': dict(v),
                'client_changes': dict(client_changes or {}),
                'prefix_mutation_break': bool(prefix_mutation_break),
                'wire_available': bool(_wire_available),
                'wire_culprits': list(_wire_culprits or []),
                'prefix_culprits': list(_prefix_culprits or []),
                'ns_switch': list(_ns_switch or []),
                'ttl_flip': bool(_ttl_flip),
                'breakpoint_lost': bool(_breakpoint_lost),
                'wire_tools_verified': bool(_wire_tools_verified),
                'wire_system_verified': bool(_wire_system_verified),
                'wire_prefix_changed': bool(_wire_prefix_changed),
                'turn_boundary_break': bool(turn_boundary_break),
                'cross_turn_prev_read': int(_cross_turn_prev_read),
                'prev_cache_read': int(prev_cache_read),
                'cache_read': int(cache_read),
            })
        return v
    return _finish


def _unconfirmed_round_record(conv_id, prev, *, model, usage, cache_read,
                              cache_write, elapsed, was_compaction,
                              advertised_rewrite, expected_rewrite_index,
                              markers) -> dict | None:
    is_resp = is_responses_usage(usage)
    prompt_tokens = 0 if (is_resp or cache_read is None) else split_input_tokens(usage)[1]
    res = _rust_call('cache.unconfirmed_round_record', {
        'conv_id': conv_id or '',
        'call_count': int(prev.call_count),
        'cache_read': cache_read,
        'cache_write': int(cache_write or 0),
        'elapsed': float(elapsed or 0.0),
        'was_compaction': bool(was_compaction),
        'advertised_rewrite': bool(advertised_rewrite),
        'expected_rewrite_index': int(expected_rewrite_index),
        'is_responses': bool(is_resp),
        'claude': bool(is_claude(model)),
        'prompt_tokens': int(prompt_tokens),
        'markers': markers if isinstance(markers, dict) else None,
    })
    if res.get('log_message'):
        if res.get('log_level') == 'warning':
            logger.warning('%s', res['log_message'])
        else:
            logger.info('%s', res['log_message'])
    return res.get('record')


def _metering_for_comparison(usage, responses_usage, observed_read, previous: CacheState):
    input_tokens = None
    if responses_usage is not None:
        input_tokens = responses_usage['input_tokens']
        cache_read = observed_read
        cache_write = responses_usage['cache_write'] or 0
    else:
        normalized = normalize_usage(usage)
        cache_read, cache_write = normalized['cache_read'], normalized['cache_write']
    comparable_read = cache_read
    if (previous.last_cache_read_unobserved
            or (responses_usage is not None and previous.call_count == 0)):
        comparable_read = None
    return input_tokens, cache_read, cache_write, comparable_read


def detect_cache_break(
    conv_id: str,
    messages: list,
    tools: list | None,
    model: str,
    usage: dict | None = None,
    *,
    user_id: int,
    durable: bool = True,
    prev_turn_cache_read: int | None = None,
    cache_prefix_hwm_sink: Callable[[int], None] | None = None,
    last_turn_cache_read_sink: Callable[[int], None] | None = None,
) -> dict[str, Any] | None:
    """Two-phase cache break detection (pure domain powered by Rust)."""
    if not conv_id:
        return None
    responses_usage = None
    if is_responses_usage(usage):
        responses_usage = (reported_responses_input_usage(usage)
                           or responses_input_usage_evidence(None))
    now = time.time()
    _key = _state_key(conv_id, user_id=user_id)
    with _cache_lock:
        _current = _cache_states.get(_key)
        _needs_cross_turn_read = (
            _current is None
            or (_current.call_count == 0 and not _current.compaction_pending)
        )
    _scope = _current_invocation(conv_id, user_id)
    durable = durable and (_scope is None or _scope.lane == 'conversation')
    _observed_read = (responses_usage['cache_read'] if responses_usage is not None
                      else observed_cache_read(usage))
    _is_turn_start = _scope is not None and _scope.rounds_seen == 0
    _cross_turn_prev_read = (
        (prev_turn_cache_read if prev_turn_cache_read is not None
         else get_prev_turn_cache_read(conv_id, user_id=user_id))
        if _needs_cross_turn_read or _is_turn_start else 0
    )

    with _cache_lock:
        prev = _cache_states.get(_key)
        if prev is None:
            prev = CacheState()
            _cache_states[_key] = prev

        _wire_evidence = _wire_evidence_from_usage(usage)
        client_evidence = _detect_client_changes(
            prev, messages, tools, model, _wire_evidence, conv_id=conv_id)
        msg_count = client_evidence.message_count
        client_changes = client_evidence.client_changes
        _api_first_changed = client_evidence.first_changed_prefix_index

        input_tokens, cache_read, cache_write, comparable_read = _metering_for_comparison(
            usage, responses_usage, _observed_read, prev)
        prev_cache_read = prev.last_cache_read_tokens
        prev_cache_write = prev.last_cache_write_tokens
        prev_call_count = prev.call_count

        _baseline = _round_baseline(prev, now, _scope, _key, user_id, conv_id,
                                    _wire_evidence, model, comparable_read)
        elapsed = _baseline.elapsed

        _was_compaction = prev.compaction_pending
        try:
            _expected_rewrite_index = int(getattr(prev, 'expected_rewrite_index', -1))
        except (TypeError, ValueError):
            _expected_rewrite_index = -1
        if prev.compaction_pending:
            prev.compaction_pending = False
            if comparable_read is not None and comparable_read < prev_cache_read:
                logger.debug(
                    '[CacheTrack] conv=%s Expected cache drop after compaction: '
                    '%d → %d tokens',
                    conv_id, prev_cache_read, cache_read)
        if _expected_rewrite_index >= 0:
            prev.expected_rewrite_index = -1
        _expected_covers = (
            _expected_rewrite_index >= 0
            and _api_first_changed >= _expected_rewrite_index
        )
        if prev.pending_l2_roi is not None:
            _emit_pending_l2_roi(
                prev, conv_id, cache_write, cache_read, usage,
                user_id=user_id, model=model, now=now, responses_usage=responses_usage)

        wire_comparison = compare_wire_evidence(
            prev, _wire_evidence, conv_id=conv_id,
            was_compaction=_was_compaction, expected_covers=_expected_covers,
            expected_rewrite_index=_expected_rewrite_index,
            api_first_changed=_api_first_changed, client_changes=client_changes,
            message_count=msg_count, cache_read=comparable_read,
        )
        _wire_available = _wire_evidence.fingerprint is not None
        _ns_switch, _ns_verified_same = _detect_namespace_switch(
            current_routing=_wire_evidence.routing,
            previous_state=prev,
            was_compaction=_was_compaction,
            conv_id=conv_id,
        )
        _wire_tools_verified = _region_hash_changed(
            prev.wire_region, _wire_evidence.region, 'tools')
        _wire_system_verified = _region_hash_changed(
            prev.wire_region, _wire_evidence.region, 'system')

        gates = _rust_call('cache.evaluate_break_gates', {
            'call_count': int(prev_call_count),
            'was_compaction': bool(_was_compaction),
            'expected_covers': bool(_expected_covers),
            'expected_rewrite_index': int(_expected_rewrite_index),
            'prev_cache_read': int(prev_cache_read),
            'prev_cache_write': int(prev_cache_write),
            'cache_write': int(cache_write),
            'comparable_read': comparable_read,
            'is_turn_start': bool(_is_turn_start),
            'cross_turn_prev_read': int(_cross_turn_prev_read),
            'wire_available': bool(_wire_available),
            'wire_comparable': bool(wire_comparison.comparable),
            'wire_bytes_comparable': bool(wire_comparison.bytes_comparable),
            'wire_prefix_changed': bool(wire_comparison.prefix_changed),
            'client_prefix_mutated': bool(client_evidence.prefix_mutated),
            'first_changed_idx': int(wire_comparison.first_changed_index),
            'mutation_inside_prior_prefix': bool(wire_comparison.mutation_inside_prior_prefix),
        })

        advance_cache_observation(
            prev, client_evidence, _wire_evidence, scope=_scope,
            observed_read=_observed_read, conv_id=conv_id, user_id=user_id,
            model=model, usage=usage, now=now, cache_read=cache_read,
            cache_write=cache_write, input_tokens=input_tokens, durable=durable,
            cache_prefix_hwm_sink=cache_prefix_hwm_sink,
            last_turn_cache_read_sink=last_turn_cache_read_sink,
        )

        _prefix_culprits = (
            wire_comparison.culprits if _wire_available else client_evidence.prefix_culprits
        )
        if gates['confirmed']:
            prev.total_breaks += 1

        _ttl_flip = '<ttl-flip>' in (wire_comparison.culprits or [])
        _breakpoint_lost = '<breakpoint-lost>' in (wire_comparison.culprits or [])
        _groups = _round_record_context(
            _scope, tools, model, prev.call_count, _wire_evidence, usage)

        _finish = _cache_verdict_finisher(
            conv_id, prev, _ns_switch, _ttl_flip,
            _breakpoint_lost, gates['wire_proven_identical'], _ns_verified_same, cache_read,
            cache_write, elapsed, wire_comparison.culprits, model,
            _wire_available, wire_comparison.prefix_changed, gates['read_collapsed'],
            client_changes, gates['prefix_mutation_break'], _prefix_culprits,
            _wire_tools_verified, _wire_system_verified,
            gates['turn_boundary_break'], _cross_turn_prev_read, prev_cache_read,
            **_groups, round_baseline=_baseline, responses_usage=responses_usage,
        )

        if gates['confirmed']:
            report = BreakReport(
                call_count=prev.call_count,
                conv_id=conv_id,
                cache_read=cache_read,
                cache_write=cache_write,
                previous_read=prev_cache_read,
                previous_write=prev_cache_write,
                elapsed=elapsed,
                ttl_window_s=wire_comparison.ttl_window_s,
                usage=usage,
                client_changes=client_changes,
                prefix_mutation_break=gates['prefix_mutation_break'],
                turn_boundary_break=gates['turn_boundary_break'],
                previous_turn_read=_cross_turn_prev_read,
                prefix_mutated=gates['prefix_mutated'],
                prefix_culprits=_prefix_culprits,
                wire_proven_identical=gates['wire_proven_identical'],
                namespace_switch=_ns_switch,
                namespace_verified_same=_ns_verified_same,
                wire_culprits=wire_comparison.culprits,
                no_reuse=gates['no_reuse'],
                api_break=gates['api_break'],
                partial_no_reuse=gates['partial_no_reuse'],
                previous_prefix_tokens=gates['prev_prefix_tokens'],
                cold_group=_groups['cold_group'],
                round_baseline=_baseline,
            )
            return _finish(report_confirmed_break(report))

        if client_changes:
            logger.debug(
                '[CacheTrack] conv=%s call=%d client changes: %s '
                '(cache_read: %d → %s, no confirmed break)',
                conv_id, prev.call_count,
                ', '.join(f'{k}={v}' for k, v in client_changes.items()),
                prev_cache_read, cache_read,
            )

        _finish(None, record_as=_unconfirmed_round_record(
            conv_id, prev, model=model, usage=usage, cache_read=cache_read,
            cache_write=cache_write, elapsed=elapsed,
            was_compaction=_was_compaction,
            advertised_rewrite=wire_comparison.advertised_rewrite,
            expected_rewrite_index=_expected_rewrite_index,
            markers=_wire_evidence.markers))

    return None
