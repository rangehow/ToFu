# HOT_PATH
"""Transport-agnostic core for streaming chat completions.

Both ``lib/llm/stream.py`` (sync, ``requests``) and ``lib/llm/astream.py``
(async, ``httpx``) used to carry a ~480-line copy of the *identical* SSE
chunk-parsing loop: error classification, MiniMax ``<think>`` demux,
tool-call accumulation, premature-close / empty-stop anomaly diagnostics,
and ``usage`` metadata injection. Every fix had to land twice and the two
copies drifted.

This module holds that logic exactly once. The two transport shells keep
only what genuinely differs:

  - opening the stream + iterating raw bytes (``requests`` vs ``httpx``);
  - the retry/backoff loop's sleep call (blocking vs ``await``);
  - mapping ``httpx`` transport exceptions to ``RetryableAPIError``.

Public surface
--------------
  - ``prepare_request(body, *, attempt, log_prefix, api_key, base_url,
    extra_headers, owner_user_id) -> RequestPlan`` — the identical pre-flight (cache
    breakpoints, extended-TTL header, wire-protocol translation, header build,
    URL resolution, RawSSEDumper start).
  - ``classify_status_error(status_code, err_text, *, body, log_prefix,
    raw_dumper)`` — shared non-200 handling (delegates to
    ``_classify_http_error``); the caller reads the error body in its own
    transport-native way and passes the text in.
  - ``SSEAccumulator`` — byte transports use ``SSEByteStream`` to deliver
    complete ``SSEEvent`` objects through ``feed_event(event)`` and close the
    framer at the protocol boundary; then call ``finalize(...)`` for a tuple-compatible
    :class:`ProviderStreamResult`. The historical ``feed_line`` adapter is
    retained only for plugin/test migration. Payload submission raises the
    same exceptions the inline loop did
    (``ModelLimitError`` / ``RateLimitError`` / ``PromptTooLongError`` /
    ``RetryableAPIError`` / ``Exception('SSE error: …')``), so the
    transport shell's retry wrapper handles them unchanged.

The accumulator records normalized progress into one ``StreamProgress`` and
closes one typed ``ProviderStreamResult``. Historical ``usage`` anomaly fields
are compatibility projections of that result/evidence; downstream callers do
not reconstruct completion from an open-ended flag bag.
"""

import json
import re
import time
import uuid
from dataclasses import dataclass, replace
from typing import Any, Optional

import lib as _lib
from lib.llm._rust_bridge import (
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)
from lib.llm._sse_framer import SSEEvent
from lib.llm.llm_errors import ProviderToolCallFloodError as ProviderToolCallFloodError
from lib.llm._transport import StreamProgress, chat_url, headers
from lib.llm.cache import add_cache_breakpoints
from lib.llm.diagnostics import RawSSEDumper
from lib.llm.stream_result import (
    ProviderStreamResult,
    ProviderStreamState,
    classify_provider_stream_state,
    is_gateway_limit_response,
)
from lib.cost import RESPONSES_INPUT_USAGE_KEY, canonicalize_usage_cache_keys, normalize_usage
from lib.context_telemetry import (
    TOOL_SCHEMA_EVIDENCE_KEY,
    record_tool_schema_fingerprint,
    reusable_tool_schema_metrics,
)
from lib.llm.llm_errors import (
    REQUEST_REPAIR_ERRORS,
    BadRequestError,
    ModelLimitError,
    PromptTooLongError,
    ProviderStreamError,
    RateLimitError,
    RetryableAPIError,
    _ERR_BODY_LIMIT,
    _GATEWAY_THROTTLE_STATUS,
    _classify_http_error,
    _has_outbound_credential,
    _is_prompt_too_long,
    provider_error_http_status,
    repair_mojibake,
)
from lib.llm.request_repair import (
    apply_learned_request_facts,
    mark_status_line_refusal,
    merge_required_request_headers,
)
from lib.log import get_logger
from lib.model_info import (
    _learn_model_limit,
    _parse_token_limit_from_error,
    is_claude,
    is_minimax,
)

logger = get_logger(__name__)

_INTERNAL_TOOL_PREFIXES = ('antml:', 'anthropic.', '__')
_MAX_CONSECUTIVE_PARSE_ERRORS = 10

# Recognize foreign model envelopes, not arbitrary SSE event labels. Compatible
# Chat gateways may name their events and share generic ping/error envelopes.
_ANTHROPIC_MODEL_EVENT_TYPES = frozenset({
    'message_start', 'content_block_start', 'content_block_delta',
    'content_block_stop', 'message_delta', 'message_stop',
})


def _foreign_chat_payload_protocol(payload):
    """Bounded protocol evidence for an otherwise unrecognized Chat payload."""
    if not isinstance(payload, dict):
        return ''
    return _rust_call("sse_foreign_chat_payload_protocol", {"payload": payload})


# Tool-call indices are response-local positions, not sparse storage keys. A
# larger value cannot describe a plausible bounded provider batch and must not
# feed arbitrary-precision parsing/log growth on the streaming hot path.
_MAX_TOOL_CALL_INDEX = 4095
_MAX_TOOL_CALL_ID_CHARS = 512
_MAX_TOOL_PROGRESS_KEY_CHARS = 560

# ── Cache byte-probe (diagnostic, default OFF, zero production impact) ──
# When TOFU_CACHE_BYTE_PROBE is set to a conv-id prefix, prepare_request dumps
# the FINAL post-translation body (the exact messages+system+tools bytes handed
# to the transport, AFTER add_cache_breakpoints AND openai_body_to_anthropic)
# for the matching conversation, on each round, to
# ``.tofu_cache_probe/<conv>/round_NNNN_<trace>.json``. A standalone analyzer
# (debug/cache_byte_probe_diff.py) then diffs two consecutive rounds at the RAW
# byte level — deliberately NOT through canonical_messages — to settle whether
# a "PROVEN server-side" cache miss is actually a client-caused prefix mutation
# the canonical fingerprint erased. Unset ⇒ the whole block is skipped.
_CACHE_PROBE_ROUND: dict = {}


def _cache_probe_stable_ttls(body):
    """Collect every ``cache_control`` marker's ttl + a coarse location, so the
    analyzer can tell a stable-block ttl flip (1h↔absent) from a body change.

    Returns a list of ``{loc, ttl}`` in wire order. ``ttl`` is ``''`` for a
    bare ``{'type':'ephemeral'}`` marker (5-minute default). Best-effort.
    """
    out = []

    def _scan(container, loc):
        if isinstance(container, dict):
            cc = container.get('cache_control')
            if isinstance(cc, dict):
                out.append({'loc': loc, 'ttl': cc.get('ttl', '')})
            content = container.get('content')
            if isinstance(content, list):
                for j, blk in enumerate(content):
                    _scan(blk, f'{loc}.content[{j}]')
        # else: str content carries no marker

    # Anthropic path: system + tools live at the top level; messages below.
    sysblk = body.get('system')
    if isinstance(sysblk, list):
        for i, blk in enumerate(sysblk):
            _scan(blk, f'system[{i}]')
    tools = body.get('tools')
    if isinstance(tools, list):
        for i, t in enumerate(tools):
            _scan(t, f'tools[{i}]')
    for i, m in enumerate(body.get('messages') or []):
        _scan(m, f'messages[{i}]')
    return out


def _maybe_dump_cache_probe(body, task_id, log_prefix='', routing=None):
    """Dump the final post-translation body for a targeted conv (diagnostic).

    Gated on ``TOFU_CACHE_BYTE_PROBE`` (a conv-id prefix). Resolves the conv id
    from ``task_id`` via the chat runtime, and only dumps when it matches the
    target. Best-effort: any failure is logged at debug and never blocks a
    request. This does NOT canonicalize — it writes the literal body dict so
    the analyzer sees the exact wire bytes.

    ``routing`` (optional) carries the per-request routing fingerprint — key
    discriminator, endpoint, final ``anthropic-beta`` header — so a raw-byte
    round-over-round diff can distinguish a BODY-byte flip from a cache-NAMESPACE
    change (same bytes routed to a different key/endpoint → different gateway
    cache pool → floor miss on an otherwise byte-identical prefix). This is the
    dimension the mrne3bqe R4 clean-round miss (byte-identical, no retry) needs.
    """
    import os
    target = os.environ.get('TOFU_CACHE_BYTE_PROBE', '').strip()
    if not target:
        return
    try:
        conv_id = ''
        if task_id:
            try:
                from lib.tasks_pkg.manager.runtime import chat_task_runtime
                _t = chat_task_runtime.get(task_id)
                if _t:
                    conv_id = _t.get('convId') or ''
            except Exception as _re:
                logger.debug('%s cache-probe conv resolve failed: %s', log_prefix, _re)
        # Match on conv-id prefix; if the conv is unknown, fall back to task id
        # so a probe can still target a task that isn't in the conv index.
        key = conv_id or task_id
        if not key or not key.startswith(target):
            return

        import json as _json
        import time as _time
        from lib.agent_loop.agent_artifacts import ARTIFACT_PREFIX
        base = os.path.join(os.getcwd(), f'{ARTIFACT_PREFIX}_cache_probe', key)
        os.makedirs(base, exist_ok=True)
        rnd = _CACHE_PROBE_ROUND.get(key, 0)
        _CACHE_PROBE_ROUND[key] = rnd + 1
        # Dump the exact system/messages/tools that go on the wire. Use the
        # SAME serialization the transport uses (ensure_ascii=False) so byte
        # lengths match what is actually sent.
        snapshot = {
            'round': rnd,
            'ts': _time.time(),
            'conv_id': conv_id,
            'task_id': task_id,
            'model': body.get('model', ''),
            # ── Routing fingerprint (cache-NAMESPACE dimension) ──
            # Same body bytes routed to a different key/endpoint land in a
            # different gateway cache pool → floor miss on a byte-identical
            # prefix (the mrne3bqe R4 clean-round hypothesis). The API key is
            # NEVER dumped raw — only a short salted hash as a stable "which
            # key" discriminator (CLAUDE.md §2.6: never log secrets).
            'routing': routing or {},
            # Stable-block cache_control ttl values, in wire order. A 1h↔absent
            # flip here shifts the Anthropic cache key even when body bytes and
            # marker COUNT are unchanged (the detector's historical blind spot).
            'stable_ttls': _cache_probe_stable_ttls(body),
            'system': body.get('system'),
            'tools': body.get('tools'),
            'messages': body.get('messages') or body.get('input') or [],
            'prompt_cache_key': body.get('prompt_cache_key'),
            'context_management': body.get('context_management'),
        }
        path = os.path.join(base, f'round_{rnd:04d}.json')
        with open(path, 'w', encoding='utf-8') as fh:
            _json.dump(snapshot, fh, ensure_ascii=False)
        logger.warning('%s [CacheProbe] dumped round=%d conv=%s → %s',
                       log_prefix, rnd, key[:12], path)
    except Exception as e:
        logger.debug('%s cache byte-probe dump failed: %s', log_prefix, e)


@dataclass
class RequestPlan:
    """Everything a transport shell needs to open the stream."""
    url: str
    hdrs: dict
    body: Any  # AdmittedRequest in production; dict-compatible test plans.
    trace_id: str
    raw_dumper: RawSSEDumper
    wire_translator: Any
    t0: float
    # Optional public Responses WebSocket transport metadata.  Kept off the
    # request body so generic providers never see Tofu control fields.
    network_scope: str | None = None
    responses_transport: str = 'sse'
    responses_state_key: str = ''
    responses_profile: str = ''
    responses_conversation_key: str = ''
    tool_search_backend: str = ''
    programmatic_backend: str = ''
    multi_agent_backend: str = ''
    native_compaction_mode: str = ''
    # Boolean evidence only; credential values never cross the transport
    # boundary into error classification or diagnostics.
    credential_present: bool = False
    # Internal route identity is retained beside the wire body because every
    # protocol strips Tofu control fields before serialization.
    route_output_limit_key: str = ''
    # Optional bounded durable Request Inspector capture. The transport shells
    # feed raw response bytes and commit it best-effort on every exit path.
    raw_archive_capture: Any = None
    # Injected execution policy, retained outside serialized provider JSON.
    model_budget_lease: Any = None
    on_model_request_dispatching: Any = None
    on_model_request_dispatched: Any = None
    # Frozen at preparation: the header-open carrier may run on another thread.
    physical_model_dispatch_guard: Any = None
    # Exact bytes this plan's SSE transport sends, hashed at preparation. A
    # content-encoded body is framed at the send boundary instead (encoded
    # once there); WebSocket frames replace this with their own socket bytes.
    sent_frame: Any = None


def activate_native_orchestration_fallback(
    status_code: int,
    error_text: str,
    *,
    plan: RequestPlan,
    canonical_body: dict,
) -> bool:
    """Retry an explicitly rejected native orchestration field locally.

    This is deliberately narrower than a generic HTTP fallback: only request-
    shape statuses and unmistakable PTC/Multi-agent field names qualify. A bad
    model, prompt, token limit, or unrelated schema therefore keeps its normal
    error classification instead of being hidden by a local retry.
    """
    if status_code not in (400, 404, 422):
        return False
    lower = str(error_text or '').casefold()
    changed: list[str] = []

    ptc_signals = (
        'programmatic_tool_calling', 'programmatic tool calling',
        'allowed_callers',
    )
    if (plan.programmatic_backend == 'native_openai'
            and any(signal in lower for signal in ptc_signals)
            and bool(canonical_body.get('_programmatic_eligible_tools'))):
        canonical_body['_force_local_programmatic'] = True
        changed.append('PTC')

    multi_agent_signals = (
        'multi_agent', 'multi-agent', 'max_concurrent_subagents',
        'responses_multi_agent',
    )
    if (plan.multi_agent_backend == 'native_openai'
            and any(signal in lower for signal in multi_agent_signals)):
        from lib.swarm.routing import catalog_has_spawn_agents
        authority = canonical_body.get('_executable_tool_catalog')
        if catalog_has_spawn_agents(authority):
            canonical_body['_force_local_multi_agent'] = True
            changed.append('Multi-agent')

    if not changed:
        return False
    logger.warning(
        'Native %s rejected by provider (HTTP %d); retrying with local '
        'orchestration', ' + '.join(changed), status_code)
    return True


#: Bounded same-route absorption of transient 404s from subscription-OAuth
#: upstreams. chatgpt.com's codex backend flapped per-request 404s for
#: minutes on 2026-09-02 while the endpoint, token, and payload were all
#: healthy (live probe: identical requests returned 200 minutes later);
#: the plain RequestScopedError classification killed the turn on the
#: first spike. Keyed gateways keep the deterministic 404 classification
#: — there a 404 really means the wire model ID is unknown.
SUBSCRIPTION_404_MAX_RETRIES = 2


def _cache_probe_routing(*, url, base_url, api_key, hdrs, trace_id, attempt,
                         api_protocol, log_prefix):
    """Bounded routing evidence for the default-OFF cache byte probe."""
    try:
        import hashlib as _hashlib
        _key_hash = ''
        if api_key:
            _key_hash = _hashlib.sha256(
                ('tofu-cache-probe:' + str(api_key)).encode('utf-8')
            ).hexdigest()[:12]
        _sticky = {}
        try:
            from lib.llm_dispatch.conv_affinity import get_pick_decision
            _sticky = get_pick_decision() or {}
        except Exception as _se:
            logger.debug('%s cache-probe sticky capture failed: %s', log_prefix, _se)
        return {
            'url': url,
            'base_url': base_url or '',
            'key_hash': _key_hash,           # salted, truncated — NOT the secret
            'anthropic_beta': (hdrs.get('anthropic-beta', '')
                               if isinstance(hdrs, dict) else ''),
            'trace_id': trace_id,
            'attempt': attempt,
            'api_protocol': api_protocol,
            # Sticky-routing decision (WHY the key is what it is): distinguishes
            # a soft-fallback-under-cooldown flip (affinity_fell_back=True) from
            # affinity never engaging. {preferred_key_hash, chosen_key_hash,
            # affinity_fell_back, cooldown_remaining_s}.
            'sticky': _sticky,
        }
    except Exception as _rfe:
        logger.debug('%s cache-probe routing capture failed: %s', log_prefix, _rfe)
        return None


def activate_subscription_transient_retry(
    status_code: int,
    *,
    oauth: str,
    canonical_body: dict,
) -> bool:
    """Absorb a bounded number of transient 404s on subscription routes.

    Returns ``True`` at most :data:`SUBSCRIPTION_404_MAX_RETRIES` times per
    canonical body; afterwards the ordinary 404 classification applies, so
    a genuinely retired model still surfaces as request-scoped. The retry
    rides the transport's existing attempt loop (same route, same body) —
    it is NOT a model switch and consumes no fallback budget.
    """
    if status_code != 404 or not oauth:
        return False
    absorbed = int(canonical_body.get('_subscription_404_absorbed') or 0)
    if absorbed >= SUBSCRIPTION_404_MAX_RETRIES:
        return False
    canonical_body['_subscription_404_absorbed'] = absorbed + 1
    logger.warning('Subscription upstream returned a transient 404 '
                   '(absorb %d/%d); retrying the same route',
                   absorbed + 1, SUBSCRIPTION_404_MAX_RETRIES)
    return True


def prepare_request(body, *, attempt=0, log_prefix='', api_key=None,
                    base_url=None, extra_headers=None,
                    api_protocol='openai', oauth='',
                    codex_account_fingerprints=(), owner_user_id=None) -> RequestPlan:
    """Identical pre-flight for both transports.

    Copies and transforms ``body`` (cache breakpoints, internal-key stripping,
    wire-protocol translation), then returns the plan. ``owner_user_id`` is
    preserved through OAuth token refresh and desktop-agent routing; it is
    deliberately not inferred in this transport layer.
    """
    from lib.llm.request import current_physical_model_dispatch_guard, require_wire_protocol
    api_protocol = require_wire_protocol(api_protocol)
    if body.get('_reasoning_pending'):
        from lib.llm.reasoning import ReasoningContractError
        raise ReasoningContractError('unbound_reasoning', 'reasoning requires a selected destination')
    # Keep the canonical task body intact across transport retries and
    # provider failover.  The tool-wire projection below trims this copy;
    # reusing an already-trimmed wire body would silently lose the immutable
    # executable catalog on the next attempt.
    body = dict(body)
    # Route/conversation evidence, applied to this copy before any protocol
    # translation reads the canonical fields. The returned required headers
    # ride the final header map even though private body fields are stripped.
    _required_headers = apply_learned_request_facts(body)
    _route_output_limit_key = str(
        body.get('_route_output_limit_key') or '')
    _raw_archive_context = body.get('_raw_archive_context')
    _request_activity_sink = body.get('_request_activity_sink')
    _model_budget_admit = body.get('_model_budget_admit')
    _on_model_request_dispatching = body.get('_on_model_request_dispatching')
    _on_model_request_dispatched = body.get('_on_model_request_dispatched')
    if not callable(_request_activity_sink):
        _request_activity_sink = None
    _tool_schema_evidence = body.get(TOOL_SCHEMA_EVIDENCE_KEY)

    from lib.llm.tool_wire import provider_tool_name as _provider_tool_name

    # Read the latch key NON-destructively and keep it on the body for the
    # WHOLE task life. The streaming retry loop re-feeds the SAME body dict to
    # this function on every 429/503 attempt (see lib/llm/stream.py:62); popping
    # _task_id on attempt 1 made attempt 2+ fall back to the live global
    # CACHE_EXTENDED_TTL, flipping the cache_control ttl AND the beta header
    # below → a different Anthropic cache key → full prefix miss. _task_id must
    # NOT reach the gateway on the OpenAI path (raw body is serialized), so it
    # is stripped at that serialization boundary instead (see below). The
    # Anthropic path rebuilds the body from an allowlist, so it never leaks.
    _task_id_for_latch = body.get('_task_id', '')
    _responses_transport_requested = str(
        body.get('_responses_transport') or 'sse').strip().lower()
    # Only a task-round body (the sync tool loop, which owns a socket's
    # lifetime) carries the transport intent; async relays never do.
    _responses_transport_owned = '_responses_transport' in body
    _responses_feature_profile = str(
        body.get('_responses_feature_profile')
        or 'compatible').strip().lower()
    _responses_state_key = str(body.get('_task_id') or '')
    _responses_conversation_key = str(body.get('_conv_id') or '')

    from lib.llm.route_features import body_route_profile, route_feature
    _route_inference_profile = body_route_profile(body)
    from lib.llm.cache_affinity import (
        cache_affinity_evidence, cache_affinity_key,
        merge_cache_affinity_headers)
    _cache_affinity_key = cache_affinity_key(body)

    # All routes use the local verified continuation owner. Legacy native
    # compaction items remain readable, but new server rewrites bypass its
    # evidence/admission checks and are never requested.
    _native_compaction_mode = ''

    from lib.llm.tool_wire import project_tool_wire
    # The admission evidence was built from this pre-projection list. Keep it
    # so an unchanged final projection can still reuse the sealed count.
    _original_tools = body.get('tools')
    projection = project_tool_wire(body, api_protocol=api_protocol, base_url=base_url,
        oauth=oauth, log_prefix=log_prefix, responses_profile=_responses_feature_profile,
        inference_profile=_route_inference_profile, activity_sink=_request_activity_sink)
    _budget_compacted_names = projection.budget_compacted_names
    _budget_dropped_names = projection.budget_dropped_names
    _tool_name_budget_bytes = projection.tool_name_budget_bytes
    _executable_catalog = projection.executable_catalog
    _final_schema_budget = projection.final_schema_budget
    _multi_agent_backend = projection.multi_agent_backend
    _ptc_backend = projection.ptc_backend
    _tool_search_backend = projection.tool_search_backend
    add_cache_breakpoints(body, log_prefix, api_protocol=api_protocol)

    # Auto-inject extended cache TTL beta header for Claude
    if is_claude(body.get('model', '')):
        if _task_id_for_latch:
            from lib.tasks_pkg.cache_tracking._ttl import latch_extended_ttl
            _use_ext_ttl = latch_extended_ttl(_task_id_for_latch)
        else:
            _use_ext_ttl = getattr(_lib, 'CACHE_EXTENDED_TTL', False)
        if _use_ext_ttl:
            if extra_headers is None:
                extra_headers = {}
            _existing_beta = extra_headers.get('anthropic-beta', '')
            _ttl_beta = 'extended-cache-ttl-2025-04-11'
            if _ttl_beta not in _existing_beta:
                if _existing_beta:
                    extra_headers['anthropic-beta'] = f'{_existing_beta},{_ttl_beta}'
                else:
                    extra_headers['anthropic-beta'] = _ttl_beta

    # Subscription-OAuth slot: swap in a live token + client-identity headers,
    # and (for Claude) prepend the mandatory identity system block — all BEFORE
    # the body translation below reads messages / builds headers.
    from lib.oauth.account_dispatch import current_account_dispatch
    scoped_account = current_account_dispatch()
    dispatch_guard = current_physical_model_dispatch_guard()
    account_options = {}
    if scoped_account is not None:
        from lib.oauth.account_dispatch import require_codex_destination, revalidate_codex_account
        from lib.llm.responses_outbound import responses_url
        require_codex_destination(responses_url(base_url))
        binding, repository = scoped_account
        account_options = {'account_binding': binding, 'account_repository': repository}
        previous_guard = dispatch_guard

        def dispatch_guard():
            if previous_guard is not None:
                previous_guard()
            revalidate_codex_account(binding, repository)

    if (codex_account_fingerprints or scoped_account is not None) and (oauth != 'codex' or api_protocol != 'responses'):
        from lib.llm.llm_errors import SubscriptionCredentialUnavailableError
        raise SubscriptionCredentialUnavailableError(
            reason='credential_source_binding', credential_source='tofu_oauth', transient=False)
    if oauth:
        from lib.oauth.outbound import resolve_oauth_request
        from lib.llm._transport import transport_owner_scope
        owner_scope = transport_owner_scope(owner_user_id)
        api_key, extra_headers, body = resolve_oauth_request(
            oauth, body, extra_headers, user_id=owner_scope,
            **account_options,
            **({'codex_account_fingerprints': codex_account_fingerprints}
               if codex_account_fingerprints else {}))

    # Wire-protocol translation at the HTTP boundary. SINGLE GATE:
    # ``api_protocol`` (provider config; the dispatcher coerces
    # oauth='codex' slots to 'responses' — the Codex backend speaks ONLY
    # Responses). The canonical OpenAI body is converted per protocol and
    # a stateful translator rides the plan to convert the SSE stream back.
    wire_translator = None
    _responses_profile = ''
    from lib.llm.body._admission import enforce_body_input_limit
    from lib.llm.request import (
        canonical_admission_evidence, detach_input, semantic_request_id,
        seal_request, strip_internal_request_fields,
    )
    from lib.llm.sent_frame import full_sent_frame
    from lib.token_counter.evidence import TEXT_COUNT_VIEW_KEY
    # detach_input deep-copies the count-bearing containers; keep both sides
    # so the request-local schema-evidence identity check can still match when
    # no projection replaces the tools array downstream.
    _pre_detach_tools = _original_tools
    detach_input(body)
    # Its encode also proves the detached input is valid JSON before counting.
    _semantic_id = semantic_request_id(body)
    _detached_tools = body.get('tools')
    _detached_tools_snapshot = (
        list(_detached_tools) if isinstance(_detached_tools, list) else None)
    _admission_provider = str(body.get('_admission_provider_id') or '')
    _admission_logical_model = str(body.get('_admission_logical_model') or body.get('model') or '')
    # Protocol translation drops private fields; the recount keeps the view.
    _text_count_view = body.get(TEXT_COUNT_VIEW_KEY)
    _input_tokens = enforce_body_input_limit(
        body, model=body.get('model') or '', provider_id=_admission_provider)
    _admitted_units, _local_tokens = canonical_admission_evidence(body)
    # Capture selected-slot compilation before translation strips private fields.
    _reasoning_resolution = dict(body.get('_reasoning_resolution') or {})
    _responses_transport = 'sse'
    if api_protocol == 'responses':
        from lib.llm.responses_outbound import (
            ResponsesSSETranslator,
            openai_body_to_responses,
            responses_reasoning_replay,
            responses_url,
        )
        # oauth='codex' selects the Codex dialect (instructions/include/
        # dropped sampling params); every other Responses provider gets
        # the generic profile.
        _profile = 'codex' if oauth == 'codex' else 'default'
        _responses_profile = _profile
        # The reply keeps exactly the encrypted reasoning this request asks
        # for and replays; ``body`` is still the canonical request here.
        _reasoning_replay = responses_reasoning_replay(body, profile=_profile)
        body, _resp_reverse = openai_body_to_responses(
            body, profile=_profile, stream=True)
        wire_translator = ResponsesSSETranslator(
            model=body.get('model', ''), reasoning_replay=_reasoning_replay,
            allowed_custom_names={tool['name'] for tool in body.get('tools') or ()
                                  if isinstance(tool, dict) and tool.get('type') == 'custom'
                                  and isinstance(tool.get('name'), str)})
        # Truncated (64-char) tool names echo back from the model — the
        # per-request reverse map restores them before tool dispatch.
        wire_translator.tool_name_reverse = _resp_reverse
        url = responses_url(base_url)
        _responses_model = str(body.get('model') or '').lower()
        from lib.model_info._openai_gpt56 import is_official_gpt56_model
        _declared_websocket = route_feature(
            _route_inference_profile, 'responses_websocket',
            protocol=api_protocol, oauth=oauth or '')
        _supports_websocket = (
            _declared_websocket if _declared_websocket is not None else
            _responses_feature_profile == 'openai'
            and is_official_gpt56_model(_responses_model))
        if (_profile == 'default' and _supports_websocket
                and _responses_transport_requested == 'websocket'
                and _responses_state_key):
            _responses_transport = 'websocket'
        elif (_profile == 'codex' and _responses_transport_owned
              and _responses_state_key):
            # Codex CLI's built-in provider defaults to the Responses
            # WebSocket (supports_websockets) and keeps HTTP SSE as its
            # fallback; the public ``responses.transport`` flag does not
            # govern this first-party subscription contract.
            _responses_transport = 'websocket'
        logger.debug('%s [Responses] Translated request for Responses API '
                     '(profile=%s)', log_prefix, _profile)
    elif api_protocol == 'anthropic':
        from lib.llm.anthropic_outbound import (
            AnthropicSSETranslator, anthropic_messages_url,
            openai_body_to_anthropic,
        )
        from lib.llm.gateway_shape import apply_gateway_anthropic_shape
        _model_name = body.get('model', '')
        body = openai_body_to_anthropic(body)
        wire_translator = AnthropicSSETranslator(model=_model_name)
        url = anthropic_messages_url(base_url)
        if oauth == 'claude':
            from lib.oauth.outbound import apply_claude_cloak, claude_oauth_url
            url = claude_oauth_url(url)
            # 2026 cloaking (billing header / static prompt / tool rename) at
            # the Anthropic-body boundary; the per-request reverse map rides
            # the translator so response tool names are restored.
            body, _cloak_reverse = apply_claude_cloak(body)
            wire_translator.tool_name_reverse = _cloak_reverse
        else:
            body = apply_gateway_anthropic_shape(body, base_url)
        logger.debug('%s [Anthropic] Translated request for Messages API', log_prefix)
    else:
        from lib.llm.openai_outbound import openai_body_to_chat
        body = openai_body_to_chat(body)
        url = f'{base_url.rstrip("/")}/chat/completions' if base_url else chat_url()

    if api_protocol == 'anthropic':
        from lib.llm.request import recount_anthropic_input
        _input_tokens = recount_anthropic_input(
            body, model=body.get('model') or '', provider_id=_admission_provider,
            text_count_view=_text_count_view,
            logical_model=_admission_logical_model, admitted=_admitted_units)
    # The request-local schema-evidence check accepts identity or exact
    # structural equality; keep the pre-projection list so an unchanged final
    # projection can reuse the sealed count.
    _pre_seal_tools = body.get('tools')
    # When the tools array is provably untouched since detach (same list,
    # same elements), its content still equals the caller's pre-detach
    # source the evidence was built from; validate against those originals.
    if (_detached_tools_snapshot is not None
            and _pre_seal_tools is _detached_tools
            and _pre_seal_tools == _pre_detach_tools
            and len(_pre_seal_tools) == len(_detached_tools_snapshot)
            and all(current is snapshot for current, snapshot in
                    zip(_pre_seal_tools, _detached_tools_snapshot))):
        _schema_evidence_tools = _pre_detach_tools
    else:
        _schema_evidence_tools = _pre_seal_tools
    _model_budget_lease = None
    if callable(_model_budget_admit):
        limit_key = next((key for key in
            ('max_output_tokens', 'max_completion_tokens', 'max_tokens')
            if key in body), 'max_tokens')
        output_limit = body.get(limit_key)
        if type(output_limit) is not int or output_limit <= 0:
            output_limit = 0
        thinking = body.get('thinking') or {}
        thinking_budget = thinking.get('budget_tokens', 0) if isinstance(thinking, dict) else 0
        minimum_output = thinking_budget + 1 if type(thinking_budget) is int and thinking_budget > 0 else 1
        _model_budget_lease = _model_budget_admit(
            input_tokens=_input_tokens, max_output_tokens=output_limit,
            minimum_output_tokens=minimum_output)
        if output_limit:
            body[limit_key] = _model_budget_lease.max_output_tokens
    # Codex CLI zstd-compresses every ChatGPT-backend /responses body
    # (http-client/src/request.rs, level 3); the transport encodes the sealed
    # JSON at send time, so diagnostics and WebSocket frames stay plain JSON.
    _request_content_encoding = ''
    if oauth == 'codex' and api_protocol == 'responses':
        from lib.llm.request_encoding import ZSTD, zstd_available
        if zstd_available():
            _request_content_encoding = ZSTD
    _admitted_request = seal_request(
        body, model=body.get('model') or '', provider_id=_admission_provider,
        protocol=api_protocol, endpoint=url, input_tokens=_input_tokens,
        local_tokens=_local_tokens,
        semantic_id=_semantic_id, logical_model=_admission_logical_model,
        content_encoding=_request_content_encoding)
    # Exact sent-frame evidence for this SSE attempt. A content-encoded body is
    # left to the send boundary, which compresses once and hashes those very
    # bytes; hashing here would compress the same request twice (codex zstd).
    _sent_frame = (None if _admitted_request.content_encoding
                   else full_sent_frame(_admitted_request, transport='sse'))
    # Diagnostics read the request-owned projection whose encode is the sealed
    # payload; decoding those bytes again would only copy every prompt string.
    body = strip_internal_request_fields(body)

    attempt_tag = f' (attempt {attempt+1})' if attempt > 0 else ''
    if log_prefix:
        _wire_item_count = len(body.get('messages') or body.get('input') or [])
        logger.debug('%s%s POST %s msgs=%d tools=%s', log_prefix, attempt_tag, url,
                     _wire_item_count, 'yes' if body.get('tools') else 'no')

    trace_id = uuid.uuid4().hex
    _context_lineage = _admitted_request.context_diagnostics()
    if _context_lineage:
        _context_lineage['traceId'] = trace_id
    if api_protocol == 'anthropic':
        from lib.llm.anthropic_outbound import anthropic_headers
        hdrs = anthropic_headers(api_key, extra_headers)
        if oauth == 'claude':
            # Subscription tokens are rejected on Authorization: Bearer
            # (401 since 2026); the token must ride x-api-key only.
            hdrs.pop('Authorization', None)
        else:
            from lib.llm.gateway_shape import gateway_anthropic_headers
            hdrs.update(gateway_anthropic_headers(base_url))
    else:
        hdrs = headers()
        if api_key:
            hdrs['Authorization'] = f'Bearer {api_key}'
        if extra_headers:
            hdrs.update(extra_headers)
    merge_cache_affinity_headers(
        hdrs, _route_inference_profile, protocol=api_protocol, oauth=oauth,
        key=_cache_affinity_key)
    merge_required_request_headers(hdrs, _required_headers)
    if oauth != 'codex':
        # Gateway trace correlation. chatgpt.com has no consumer for it, and
        # first-party Codex requests never carry it; plan.trace_id still
        # correlates local logs and archives.
        hdrs['M-TraceId'] = trace_id
    if _admitted_request.content_encoding:
        hdrs['Content-Encoding'] = _admitted_request.content_encoding
    if (api_protocol == 'responses'
            and isinstance(body.get('multi_agent'), dict)
            and body['multi_agent'].get('enabled')):
        beta_key = next((key for key in hdrs
                         if key.lower() == 'openai-beta'), 'OpenAI-Beta')
        beta = str(hdrs.get(beta_key) or '')
        marker = 'responses_multi_agent=v1'
        if marker not in beta:
            hdrs[beta_key] = f'{beta},{marker}' if beta else marker

    if _request_activity_sink is not None:
        try:
            from lib.llm.tool_wire import tool_name_bytes as _tool_name_bytes
            from lib.tools.gateway import (
                tool_schema_fingerprint, tool_schema_tokens)
            _provider_tools = (
                body.get('tools') if isinstance(body.get('tools'), list) else [])
            _schema_tokens, _schema_fingerprint = reusable_tool_schema_metrics(
                _tool_schema_evidence,
                _schema_evidence_tools,
                model=body.get('model') or '',
            )
            if _schema_tokens is None:
                _schema_tokens = tool_schema_tokens(
                    _provider_tools, model=body.get('model') or '')
            if _schema_fingerprint is None:
                _schema_fingerprint = tool_schema_fingerprint(_provider_tools)
                record_tool_schema_fingerprint(
                    _tool_schema_evidence,
                    _schema_evidence_tools,
                    _schema_fingerprint,
                )
            _request_activity_sink({
                'kind': 'wire_projection',
                **({'contextLineage': _context_lineage} if _context_lineage else {}),
                'model': body.get('model') or '',
                'backend': _tool_search_backend,
                'toolNames': [
                    name for name in map(_provider_tool_name, _provider_tools)
                    if name
                ],
                'toolCount': len(_provider_tools),
                'schemaTokens': _schema_tokens,
                # Exact, cache-relevant provider projection fingerprint.  Names
                # and token counts can stay unchanged while a description or
                # parameter byte changes; this bounded digest makes that drift
                # visible without persisting the full schema.
                'schemaFingerprint': _schema_fingerprint,
                'schemaBudgetTokens': _final_schema_budget,
                'budgetDroppedNames': _budget_dropped_names,
                'compactedNames': _budget_compacted_names,
                'toolNameBytes': _tool_name_bytes(_provider_tools),
                'toolNameBudgetBytes': _tool_name_budget_bytes,
                'executableToolCount': (
                    len(_executable_catalog)
                    if isinstance(_executable_catalog, list) else len(_provider_tools)),
            })
        except Exception:
            logger.warning('%s provider wire projection diagnostic failed',
                           log_prefix, exc_info=True)

    if log_prefix:
        logger.debug('%s M-TraceId=%s', log_prefix, trace_id)

    # This is the one request-attempt boundary used by transport, semantic
    # progress and final evidence. Wall time remains for logs only.
    t0 = time.monotonic()
    raw_dumper = RawSSEDumper(body.get('model', ''), trace_id, body)
    raw_dumper.start()

    # ── Wire fingerprint (cache-miss traceability) ──
    # This is the ONLY point that sees the FINAL, post-translation messages
    # exactly as they go on the wire (after add_cache_breakpoints AND, on the
    # anthropic path, openai_body_to_anthropic). Canonicalise them into an
    # envelope-agnostic fingerprint and stash it on the RawSSEDumper (which
    # travels into SSEAccumulator → finalize, where it is relayed into `usage`
    # like trace_id). Stashing it on the dumper — NOT on `body` — keeps the
    # ephemeral fingerprint OFF the wire (body is what requests/httpx serialise).
    # detect_cache_break then PROVES a server-side miss (bytes identical) vs.
    # names a client-caused culprit. Best-effort: never block a request.
    raw_dumper.wire_fp = None
    raw_dumper.wire_static = ''
    raw_dumper.wire_system = None
    raw_dumper.wire_markers = None
    raw_dumper.wire_bytes = None
    raw_dumper.wire_field_bytes = None
    raw_dumper.wire_region = None
    raw_dumper.wire_controls = None
    # The provider-visible tool surface as sent. A gateway may key cache reuse
    # on it (Sankuai Claude: joined names over ~492 bytes never reuse), so the
    # per-round record carries it next to the logical catalog size, plus the
    # route's budget so an over-budget miss is attributed to the request.
    from lib.llm.tool_wire import tool_name_bytes
    _sent_tools = body.get('tools')
    raw_dumper.wire_tool_surface = {
        'count': len(_sent_tools) if isinstance(_sent_tools, list) else 0,
        'name_bytes': tool_name_bytes(_sent_tools),
    }
    if _tool_name_budget_bytes:
        raw_dumper.wire_tool_surface['name_budget_bytes'] = _tool_name_budget_bytes
    try:
        from lib.tasks_pkg.wire_fingerprint import (
            cache_relevant_controls, capture_wire_message_evidence,
            marker_signature, static_prefix_hash, system_fingerprint,
            wire_byte_region,
        )
        from lib.llm.request_prefix import request_history_field
        _wire_key = request_history_field(_admitted_request.protocol)
        _wire_items = body.get(_wire_key) or []
        # Byte views hash the sealed per-message slices: no second encode.
        _sealed_items = _admitted_request.sealed_items(_wire_key)
        _message_evidence = capture_wire_message_evidence(
            _wire_items, sealed=(None if _sealed_items is None else
                                 (_admitted_request.payload, _sealed_items)))
        raw_dumper.wire_fp = _message_evidence.canonical
        raw_dumper.wire_static = static_prefix_hash(_wire_items)
        # TRUE-byte prefix: hash the ACTUAL serialized bytes per message (only
        # cache_control stripped). canonical_messages is lossy (drops
        # reasoning_details, collapses str↔block, canonicalises arg order), so
        # "canonical identical" does NOT prove "wire bytes identical". This lets
        # detect_cache_break REFUSE a false "byte-identical eviction" claim when
        # the real bytes diverged (reasoning_details rebuild / same-role merge /
        # protocol switch) — see wire_byte_prefix's docstring.
        raw_dumper.wire_bytes = _message_evidence.message_bytes
        # FIELD-GRANULAR true bytes: names the EXACT top-level field that
        # flipped on a canonical-invisible <bytes> divergence (reasoning_details
        # rebuild / tool_calls arg re-serialization / content / field-order),
        # so detect_cache_break can log the proven field instead of only the
        # message. See wire_byte_field_prefix.
        raw_dumper.wire_field_bytes = _message_evidence.field_bytes
        # TRUE-byte hash of the HOISTED system + tools region. system_fingerprint
        # is ITSELF lossy (runs _text_of + sort_keys on params), so a system
        # BLOCK REORDER / wrapping flip / per-turn re-serialization — the
        # highest-probability suspect on the Anthropic path, where charter /
        # board / peer-status / relevant_memories are injected fresh each turn —
        # is invisible to it. This hashes the real serialized bytes so that
        # divergence can't be laundered into "eviction". See wire_byte_region.
        # The control values (already extracted for the hash) let the
        # detector name which control changed.
        raw_dumper.wire_controls = cache_relevant_controls(body)
        raw_dumper.wire_region = wire_byte_region(
            body.get('system'), body.get('tools'),
            raw_dumper.wire_controls)
        # Capture WHERE the cache_control breakpoints sit — canonical_messages
        # deliberately strips them, so a miss caused purely by a breakpoint
        # being LOST in translation (byte-identical content) would otherwise be
        # mislabeled "server-side PROVEN". detect_cache_break folds this in.
        raw_dumper.wire_markers = marker_signature(body)
        # Also fingerprint the HOISTED system block + tools. On the Anthropic
        # path these live OUTSIDE body['messages'] (openai_body_to_anthropic
        # lifts system to the top-level field), so canonical_messages is blind
        # to them — a per-turn system change (digest/charter/board) was
        # laundered into a false "server-side PROVEN" verdict. This closes that
        # blind spot.
        raw_dumper.wire_system = system_fingerprint(
            body.get('system'), body.get('tools'))
    except Exception as _wfe:
        logger.debug('%s wire fingerprint capture failed: %s', log_prefix, _wfe)

    # Diagnostic byte-probe (default OFF): dump the exact post-translation body
    # for a targeted conv so a raw-byte round-over-round diff can settle whether
    # a "server-side PROVEN" miss is actually a client-caused prefix mutation.
    # Also capture the ROUTING fingerprint — key discriminator / endpoint /
    # final anthropic-beta — so the diff can tell a body-byte flip from a
    # cache-namespace (key/endpoint) change on a byte-identical prefix.
    _routing = _cache_probe_routing(
        url=url, base_url=base_url, api_key=api_key, hdrs=hdrs,
        trace_id=trace_id, attempt=attempt, api_protocol=api_protocol,
        log_prefix=log_prefix)

    # ── ALWAYS-ON cache-namespace routing fingerprint (relayed into usage) ──
    # The byte-probe above is default-OFF, so historically the routing captured
    # here reached NOTHING at runtime and the cache-miss verdict was blind to a
    # key/beta/endpoint flip — mislabeling a client cache-namespace switch as a
    # server-side miss. Distil _routing down to the three attributes that
    # DETERMINE the gateway cache namespace and stash them on the dumper so
    # SSEAccumulator.finalize relays them into `usage['_wire_routing']` UNCONDI-
    # TIONALLY (like _wire_fp). detect_cache_break diffs it round-over-round and
    # NAMES a namespace switch instead of blaming the gateway. Best-effort: a
    # capture failure leaves wire_routing=None → the detector's diff is inert.
    raw_dumper.wire_routing = None
    if _routing is not None:
        try:
            from lib.tasks_pkg.wire_fingerprint import routing_fingerprint
            raw_dumper.wire_routing = routing_fingerprint(
                key_hash=_routing.get('key_hash', ''),
                anthropic_beta=_routing.get('anthropic_beta', ''),
                endpoint=_routing.get('url', ''),
                affinity=cache_affinity_evidence(
                    _cache_affinity_key, hdrs, body),
                affinity_scope=(body.get('_cache_affinity_scope') or body.get('_conv_id')
                                or body.get('_task_id') or ''))
        except Exception as _rfpe:
            logger.debug('%s routing fingerprint build failed: %s',
                         log_prefix, _rfpe)

    _maybe_dump_cache_probe(body, _task_id_for_latch, log_prefix, routing=_routing)

    _raw_archive_capture = None
    try:
        from lib.raw_archive import RawArchiveCapture

        _raw_archive_capture = RawArchiveCapture.create(
            _raw_archive_context,
            body,
            transport_attempt=attempt,
            trace_id=trace_id,
        )
    except Exception as exc:
        logger.debug('%s raw archive initialization failed: %s',
                     log_prefix, exc)

    if _raw_archive_capture is not None:
        raw_dumper.raw_archive_ref = {
            'archiveId': _raw_archive_capture.archive_id,
            'traceId': trace_id,
            **{key: _raw_archive_context[key] for key in (
                'taskId', 'turnId', 'attemptId', 'roundNum')
               if key in _raw_archive_context},
        }
    raw_dumper.request_identity = _admitted_request.diagnostics()
    raw_dumper.context_lineage = _context_lineage

    raw_dumper.reasoning_resolution = _reasoning_resolution
    return RequestPlan(url=url, hdrs=hdrs, body=_admitted_request, trace_id=trace_id,
                       raw_dumper=raw_dumper, wire_translator=wire_translator,
                       network_scope='subscription' if oauth else None,
                       t0=t0, responses_transport=_responses_transport,
                       responses_state_key=_responses_state_key,
                       responses_profile=_responses_profile,
                       responses_conversation_key=_responses_conversation_key,
                       tool_search_backend=_tool_search_backend,
                       programmatic_backend=_ptc_backend,
                       multi_agent_backend=_multi_agent_backend,
                       native_compaction_mode=_native_compaction_mode,
                       credential_present=_has_outbound_credential(hdrs),
                       route_output_limit_key=_route_output_limit_key,
                       raw_archive_capture=_raw_archive_capture,
                       model_budget_lease=_model_budget_lease,
                       on_model_request_dispatching=_on_model_request_dispatching,
                       on_model_request_dispatched=_on_model_request_dispatched,
                       physical_model_dispatch_guard=dispatch_guard,
                       sent_frame=_sent_frame)


def classify_status_error(status_code, err_text, *, body, log_prefix, raw_dumper,
                          credential_present=False, route_limit_key=''):
    """Shared non-200 handling. Caller reads the body text per-transport.

    Always raises (via ``_classify_http_error``) — never returns normally
    when ``status_code != 200``.
    """
    # _ERR_BODY_LIMIT (not 800): the 800-char cap amputated the JSON envelope
    # mid-way, so summarize_error_body (called inside _classify_http_error)
    # failed to parse and leaked the raw envelope into the retry HUD, and the
    # gateway's tail diagnostics (ext.error.source/service/stage + request id)
    # were lost from error.log. repair_mojibake is NOT applied here: both
    # callers hand in already-decoded text (stream.py via decode_error_body,
    # astream.py via its own repair wrap), so the repair boundary stays single.
    err_msg = f'API HTTP {status_code}: {err_text[:_ERR_BODY_LIMIT]}'
    if raw_dumper.enabled:
        raw_dumper.line(f'[HTTP-{status_code}] {err_text[:_ERR_BODY_LIMIT]}')
    try:
        _classify_http_error(status_code, err_msg, body.get('model', ''),
                             log_prefix, max_tokens=body.get('max_tokens', 0),
                             credential_present=credential_present,
                             route_limit_key=str(route_limit_key or ''))
    except BaseException as error:
        # The status line precedes every body byte, so a non-200 answer proves
        # the provider never ran this prompt. Budget settlement needs that
        # proof to account the attempt at zero instead of leaving it unknown.
        raise mark_status_line_refusal(error)


def _sent_tool_names(body) -> set[str] | frozenset[str]:
    """Callable names the request offered; a sealed request names them at sealing."""
    from lib.llm.request import AdmittedRequest, wire_tool_names
    if isinstance(body, AdmittedRequest):
        return body.tool_names
    return wire_tool_names(body.get('tools') or [])



def _raise_classified_sse_error(res: dict, *, model: str, max_tokens: int,
                                route_limit_key: str, log_prefix: str) -> None:
    """Instantiate and raise the typed exception decided by pure-Rust `sse_classify_error`."""
    from lib.llm.llm_errors import (
        ContentFilterError,
        InvalidEncryptedContentError,
        InvalidImageError,
        MissingRequestHeaderError,
        ModelRefusalError,
        ModelRouteMissingError,
        ModelRouteUnavailableError,
        PermissionError_,
        ProviderInputPolicyError,
        RequestScopedError,
        StreamOnlyError,
        ThinkingBlockBindingError,
        UnsupportedRequestParameterError,
    )

    exc_class = res["exception_class"]
    display_msg = res.get("display_msg") or ""
    code = int(res.get("status_code") or 0)

    if exc_class == "InvalidEncryptedContentError":
        logger.warning('%s Responses encrypted state rejected — stopping without replay', log_prefix)
        raise InvalidEncryptedContentError(param=res.get("param"))
    if exc_class == "RateLimitError":
        logger.warning('%s SSE rate-limit/quota detected — escalating to dispatch layer: %s',
                       log_prefix, display_msg[:_ERR_BODY_LIMIT])
        raise RateLimitError(
            display_msg,
            is_quota=bool(res.get("is_quota")),
            is_gateway=bool(res.get("is_gateway")),
            reason=res.get("reason") or "",
            status_code=code,
            is_shared_contention=bool(res.get("is_shared_contention")),
            is_subscription_quota=bool(res.get("is_subscription_quota")),
            retry_after_s=res.get("retry_after_s"),
            is_credential_delivery_anomaly=bool(res.get("is_credential_delivery_anomaly")),
        )
    if exc_class == "ContentFilterError":
        raise ContentFilterError(display_msg)
    if exc_class == "PermissionError_":
        raise PermissionError_(display_msg, status_code=code)
    if exc_class == "PromptTooLongError":
        logger.warning('%s Prompt too long detected in SSE error: %s',
                       log_prefix, display_msg[:_ERR_BODY_LIMIT])
        raise PromptTooLongError(display_msg)
    if exc_class == "ProviderInputPolicyError":
        raise ProviderInputPolicyError(display_msg, model=model, status_code=code or 400)
    if exc_class == "ModelRouteMissingError":
        raise ModelRouteMissingError(display_msg, model, status_code=code)
    if exc_class == "ModelLimitError":
        lim = int(res.get("detected_limit") or 0)
        if lim:
            _learn_model_limit(model, lim, route_key=route_limit_key)
        raise ModelLimitError(display_msg, model, lim, max_tokens)
    if exc_class == "ThinkingBlockBindingError":
        raise ThinkingBlockBindingError(display_msg)
    if exc_class == "UnsupportedRequestParameterError":
        raise UnsupportedRequestParameterError(
            display_msg, param=res.get("param") or "", error_code=res.get("error_code") or "",
        )
    if exc_class == "MissingRequestHeaderError":
        raise MissingRequestHeaderError(
            display_msg, header=res.get("header") or "", error_code=res.get("error_code") or "",
        )
    if exc_class == "InvalidImageError":
        raise InvalidImageError(display_msg)
    if exc_class == "StreamOnlyError":
        raise StreamOnlyError(display_msg, model)
    if exc_class == "RetryableAPIError":
        logger.warning('%s SSE server error (retryable): %s',
                       log_prefix, display_msg[:_ERR_BODY_LIMIT])
        raise RetryableAPIError(display_msg, status_code=code)
    if exc_class == "BadRequestError":
        raise BadRequestError(display_msg)
    if exc_class == "ModelRefusalError":
        raise ModelRefusalError(model, {
            'category': res.get("refusal_category"),
            'explanation': res.get("refusal_explanation"),
        })
    if exc_class == "ModelRouteUnavailableError":
        raise ModelRouteUnavailableError(
            display_msg,
            model=model,
            status_code=code or 503,
            error_code=res.get("error_code") or "",
            gateway_message=res.get("gateway_message") or "",
        )
    if exc_class == "RequestScopedError":
        raise RequestScopedError(display_msg, status_code=code)
    if exc_class == "ProviderStreamError":
        raise ProviderStreamError(display_msg)
    raise Exception(display_msg)


class SSEAccumulator:
    """Transport-agnostic SSE chunk parser + assistant-message builder (Rust-backed)."""

    def __init__(self, body, trace_id, raw_dumper, wire_translator, t0, *,
                 url='', log_prefix='', on_thinking=None, on_content=None,
                 on_tool_call_ready=None, on_reasoning_progress=None,
                 on_actionable_output=None, progress=None,
                 route_output_limit_key='', credential_present=False,
                 sent_frame=None):
        self.body = body
        self.trace_id = trace_id
        from lib.llm.payload_capture import current_payload_capture
        self._payload_capture = current_payload_capture()
        self._payload_capture_stream = None
        if self._payload_capture is not None:
            try:
                self._payload_capture_stream = self._payload_capture.new_stream(body.get('model'), trace_id)
            except Exception:
                self._payload_capture.failed()
        self.raw_dumper = raw_dumper
        self.wire_translator = wire_translator
        self.t0 = t0
        self.url = url
        self.log_prefix = log_prefix
        self.route_output_limit_key = str(route_output_limit_key or '')
        self.credential_present = bool(credential_present)
        self.sent_frame = sent_frame
        self.on_thinking = on_thinking
        self.on_content = on_content
        self.on_tool_call_ready = on_tool_call_ready
        self.on_reasoning_progress = on_reasoning_progress
        self.on_actionable_output = on_actionable_output
        self.progress = progress or StreamProgress(0)
        self.semantic_progress_timeout_s = 0.0
        self.semantic_progress_diagnostics: dict = {}
        self._mm_mode = is_minimax(body.get('model', ''))
        try:
            self._sent_names_cached = set(_sent_tool_names(body))
        except Exception:
            self._sent_names_cached = set()
        res = _rust_call("sse_acc_new", {
            "model": str(body.get('model', '') or ''),
            "trace_id": str(trace_id or ''),
            "mm_mode": bool(self._mm_mode),
            "sent_tool_names": sorted(self._sent_names_cached),
        })
        self._handle: int = int(res["handle"])
        self._gen: int = _daemon_generation()
        self._cached_snapshot: dict | None = None

    def __del__(self) -> None:
        handle = getattr(self, "_handle", 0)
        if handle:
            _queue_drop("sse_acc_drop", handle, getattr(self, "_gen", 0))
            self._handle = 0

    def _snapshot(self) -> dict:
        if self._cached_snapshot is None:
            self._cached_snapshot = _rust_call("sse_acc_snapshot", {"handle": self._handle})
        return self._cached_snapshot

    def _set_flag(self, **kwargs) -> None:
        self._cached_snapshot = None
        payload = {"handle": self._handle}
        payload.update(kwargs)
        _rust_call("sse_acc_set_flags", payload)

    @property
    def content(self) -> str:
        return self._snapshot().get("content", "")

    @content.setter
    def content(self, value: str) -> None:
        self._set_flag(content=str(value or ""))

    @property
    def thinking_text(self) -> str:
        return self._snapshot().get("thinking_text", "")

    @thinking_text.setter
    def thinking_text(self, value: str) -> None:
        self._set_flag(thinking_text=str(value or ""))

    @property
    def thinking_signature(self) -> str:
        return self._snapshot().get("thinking_signature", "")

    @thinking_signature.setter
    def thinking_signature(self, value: str) -> None:
        self._set_flag(thinking_signature=str(value or ""))

    @property
    def tool_calls_acc(self) -> dict:
        raw = self._snapshot().get("tool_calls_acc") or {}
        return {int(k): v for k, v in raw.items()}

    @property
    def finish_reason(self) -> str | None:
        return self._snapshot().get("finish_reason")

    @finish_reason.setter
    def finish_reason(self, value: str | None) -> None:
        self._set_flag(finish_reason=value)

    @property
    def usage(self) -> Optional[dict]:
        return self._snapshot().get("usage")

    @usage.setter
    def usage(self, value: Optional[dict]) -> None:
        self._set_flag(usage=value)

    @property
    def saw_done(self) -> bool:
        return bool(self._snapshot().get("saw_done"))

    @saw_done.setter
    def saw_done(self, value: bool) -> None:
        self._set_flag(saw_done=bool(value))

    @property
    def saw_finish_reason(self) -> bool:
        return bool(self._snapshot().get("saw_finish_reason"))

    @saw_finish_reason.setter
    def saw_finish_reason(self, value: bool) -> None:
        self._set_flag(saw_finish_reason=bool(value))

    @property
    def chunk_count(self) -> int:
        return int(self._snapshot().get("chunk_count", 0))

    @chunk_count.setter
    def chunk_count(self, value: int) -> None:
        self._set_flag(chunk_count=int(value))

    @property
    def aborted_by_client(self) -> bool:
        return bool(self._snapshot().get("aborted_by_client"))

    @aborted_by_client.setter
    def aborted_by_client(self, value: bool) -> None:
        self._set_flag(aborted_by_client=bool(value))

    @property
    def _protocol_mismatch_stop(self) -> bool:
        return bool(self._snapshot().get("protocol_mismatch_stop"))

    @_protocol_mismatch_stop.setter
    def _protocol_mismatch_stop(self, value: bool) -> None:
        self._set_flag(protocol_mismatch_stop=bool(value))

    @property
    def _malformed_frame_count(self) -> int:
        return int(self._snapshot().get("malformed_frame_count", 0))

    @_malformed_frame_count.setter
    def _malformed_frame_count(self, value: int) -> None:
        self._set_flag(malformed_frame_count=int(value))

    @property
    def _tc_obs_index_absent(self) -> int:
        return int(self._snapshot().get("tc_obs_index_absent", 0))

    @property
    def _tc_obs_name_reissue(self) -> int:
        return int(self._snapshot().get("tc_obs_name_reissue", 0))

    @property
    def _tc_obs_slot_split(self) -> int:
        return int(self._snapshot().get("tc_obs_slot_split", 0))

    def produced_output(self) -> bool:
        """Whether this attempt already received model output of any kind."""
        return bool(self._snapshot().get("produced_output"))

    def mark_aborted(self):
        self._set_flag(aborted_by_client=True)
        self.progress.mark_client_aborted()
        logger.debug('%s Stream aborted by client after %d chunks',
                     self.log_prefix, self.chunk_count)

    def mark_semantic_progress_timeout(
            self, timeout_s: float, *, diagnostics=None) -> None:
        """Record a semantic stall and its bounded monotonic diagnostics."""
        try:
            self.semantic_progress_timeout_s = max(0.0, float(timeout_s or 0))
        except (TypeError, ValueError, OverflowError):
            self.semantic_progress_timeout_s = 0.0
        source = diagnostics if isinstance(diagnostics, dict) else {}
        bounded = {}
        for key in ('request_elapsed_s', 'last_progress_age_s', 'reasoning_chars', 'reasoning_chunks'):
            if key not in source:
                continue
            try:
                bounded[key] = max(0.0, float(source.get(key) or 0))
            except (TypeError, ValueError, OverflowError):
                bounded[key] = 0.0
        self.semantic_progress_diagnostics = bounded
        self.progress.mark_semantic_timeout()

    mark_no_actionable_timeout = mark_semantic_progress_timeout

    def record_malformed_frames(self, count=1, diagnostics=()) -> None:
        """Record malformed wire evidence without retaining provider data."""
        try:
            normalized_count = max(0, int(count or 0))
        except (TypeError, ValueError, OverflowError):
            normalized_count = 1
        self._set_flag(add_malformed_frames=normalized_count)
        self.progress.mark_malformed(normalized_count, diagnostics)

    def _notify_reasoning_progress(self, text) -> None:
        if not isinstance(text, str) or not text.strip():
            return
        self.progress.mark_reasoning(text)
        if self.on_reasoning_progress is None:
            return
        try:
            self.on_reasoning_progress(text)
        except Exception as error:
            logger.debug('%s reasoning-progress callback error: %s', self.log_prefix, error)

    def _notify_actionable_output(self) -> None:
        if self.on_actionable_output is None:
            return
        try:
            self.on_actionable_output()
        except Exception as error:
            logger.debug('%s actionable-output callback error: %s', self.log_prefix, error)

    def _apply_effects(self, eff: dict) -> bool:
        self._cached_snapshot = None
        for entry in eff.get("malformed") or ():
            self.progress.mark_malformed(
                int(entry.get("count", 1)),
                tuple(entry.get("diagnostics") or ()),
            )
        for anom in eff.get("anomalies") or ():
            reason = str(anom.get("reason") or "anomaly")
            extra = {k: v for k, v in anom.items() if k != "reason"}
            if reason == "protocol_mismatch":
                extra["diagnostics"] = self.progress.evidence().diagnostics
            self.raw_dumper.dump_anomaly(reason, **extra)
        if eff.get("parse_error_abort"):
            raise RetryableAPIError(str(eff["parse_error_abort"]))
        for text in eff.get("thinking_deltas") or ():
            self._notify_reasoning_progress(text)
            if self.on_thinking:
                self.on_thinking(text)
        for text in eff.get("content_deltas") or ():
            if self.progress.mark_content(text):
                self._notify_actionable_output()
            if self.on_content:
                self.on_content(text)
        for ev in eff.get("tool_progress_events") or ():
            if self.progress.mark_tool_delta(
                recognized=bool(ev.get("recognized")),
                argument_delta=ev.get("argument_delta") or "",
                name=ev.get("name"),
                call_id=ev.get("call_id"),
            ):
                self._notify_actionable_output()
        for call in eff.get("ready_tool_calls") or ():
            if self.on_tool_call_ready and (call.get("function") or {}).get("name"):
                try:
                    self.on_tool_call_ready(call)
                except Exception as error:
                    logger.debug('%s on_tool_call_ready callback error: %s', self.log_prefix, error)
        if eff.get("provider_finish"):
            self.progress.mark_provider_finish()
        if eff.get("done"):
            self.progress.mark_done()
        if eff.get("sse_error") is not None:
            self._handle_sse_error(eff["sse_error"])
        return bool(eff.get("stop"))

    def feed_line(self, line) -> bool:
        """Process one raw SSE line. Returns True when the stream should stop."""
        self.raw_dumper.line(line if line is not None else '')
        if not line or not line.startswith('data:'):
            return False
        data_str = line[5:]
        if data_str.startswith(' '):
            data_str = data_str[1:]
        return self.feed_payload(data_str, count_event=True, dump_raw=False)

    def feed_event(self, event: SSEEvent) -> bool:
        """Consume one complete event produced by the shared byte framer."""
        if not isinstance(event, SSEEvent):
            raise TypeError('feed_event requires SSEEvent')
        self.raw_dumper.line(f'event: {event.event}' if event.event else 'event: message')
        return self.feed_payload(event.data, count_event=True, dump_raw=True)

    def _can_fast_translate(self) -> str:
        tr = self.wire_translator
        kind = getattr(tr, '_RUST_TRANSLATOR_KIND', '')
        if not kind or not getattr(tr, '_handle', 0):
            return ''
        if kind == 'anthropic':
            from lib.llm.anthropic_outbound._sse import AnthropicSSETranslator
            if type(tr).translate is AnthropicSSETranslator.translate:
                return 'anthropic'
        elif kind == 'responses':
            from lib.llm.responses_outbound._sse import ResponsesSSETranslator
            if type(tr).translate is ResponsesSSETranslator.translate:
                return 'responses'
        return ''

    def feed_payload(
            self, data_str: str, *, count_event: bool = True,
            dump_raw: bool = True) -> bool:
        """Consume one already-decoded provider payload."""
        if self._protocol_mismatch_stop:
            return True
        if not isinstance(data_str, str):
            self.record_malformed_frames(
                1, ('invalid_payload: provider payload was not text',))
            return False
        if self._payload_capture is not None:
            try:
                self._payload_capture.record(self._payload_capture_stream, data_str)
            except Exception:
                self._payload_capture.failed()
        if dump_raw:
            self.raw_dumper.payload(data_str)
        if count_event:
            self.progress.mark_sse_event()

        if self.wire_translator is None:
            eff = _rust_call("sse_acc_feed_openai", {
                "handle": self._handle,
                "data_str": data_str,
            })
            return self._apply_effects(eff)

        fast_kind = self._can_fast_translate()
        if fast_kind == 'anthropic':
            self.wire_translator._sync_reverse()
            eff = _rust_call("sse_acc_feed_anthropic_handle", {
                "acc_handle": self._handle,
                "translator_handle": self.wire_translator._handle,
                "data_str": data_str,
            })
            return self._apply_effects(eff)
        if fast_kind == 'responses':
            self.wire_translator._sync_reverse()
            self.wire_translator._invalidate_snapshot()
            eff = _rust_call("sse_acc_feed_responses_handle", {
                "acc_handle": self._handle,
                "translator_handle": self.wire_translator._handle,
                "data_str": data_str,
            })
            return self._apply_effects(eff)

        if data_str == '[DONE]':
            self._set_flag(saw_done=True)
            self.progress.mark_done()
            return True
        if not data_str.strip():
            return False
        return self._feed_translated(data_str)

    def _process_openai_chunk(self, chunk):
        """Accumulate one OpenAI-shaped chat.completion chunk dict."""
        eff = _rust_call("sse_acc_process_chunk", {
            "handle": self._handle,
            "chunk": chunk,
        })
        self._apply_effects(eff)

    def _feed_translated(self, data_str) -> bool:
        """Translate one non-OpenAI SSE payload via a custom Python translator."""
        self._set_flag(inc_chunk_count=True)
        try:
            provider_event = json.loads(data_str)
        except (json.JSONDecodeError, TypeError) as error:
            self.record_malformed_frames(
                1, (f'invalid_json: translated provider event error={type(error).__name__}',))
            return False
        if not isinstance(provider_event, dict):
            self.record_malformed_frames(
                1, ('invalid_json_shape: translated provider event was not an object',))
            return False
        items = list(self.wire_translator.translate(data_str))
        eff = _rust_call("sse_acc_process_translated", {
            "handle": self._handle,
            "items": items,
        })
        return self._apply_effects(eff)

    def _handle_sse_error(self, eo):
        """Classify an SSE-embedded error object in pure-Rust; always raises."""
        model_id = str(self.body.get('model', '') or '')
        max_tokens = int(self.body.get('max_tokens', 0) or 0)
        raw_text = (
            repair_mojibake(json.dumps({'error': eo}, ensure_ascii=False))
            if isinstance(eo, dict)
            else repair_mojibake(str(eo))
        )
        detected_limit = _parse_token_limit_from_error(raw_text, model_id)
        res = _rust_call("sse_classify_error", {
            "eo": eo,
            "model": model_id,
            "max_tokens": max_tokens,
            "credential_present": self.credential_present,
            "produced_output": self.produced_output(),
            "detected_token_limit": int(detected_limit) if detected_limit else None,
            "trace_id": str(self.trace_id or ''),
            "now": time.time(),
        })
        _raise_classified_sse_error(
            res,
            model=model_id,
            max_tokens=max_tokens,
            route_limit_key=self.route_output_limit_key,
            log_prefix=self.log_prefix,
        )

    def fire_final_tool_callback(self):
        """Fire on_tool_call_ready for the LAST accumulated tool call."""
        if not self.on_tool_call_ready:
            return
        call = _rust_call("sse_acc_last_tool_call", {"handle": self._handle})
        if isinstance(call, dict) and (call.get("function") or {}).get("name"):
            try:
                self.on_tool_call_ready(call)
            except Exception as error:
                logger.debug('%s on_tool_call_ready callback error: %s', self.log_prefix, error)

    def finalize(self, *, resp_trace='', websocket_frame=None, sent_frame=None):
        """Flush buffers, build the assistant msg, emit diagnostics + usage."""
        self._cached_snapshot = None
        fin = _rust_call("sse_acc_finalize_core", {
            "handle": self._handle,
            "semantic_progress_timeout_s": float(self.semantic_progress_timeout_s),
        })
        for chunk in fin.get("flush_thinking") or ():
            self._notify_reasoning_progress(chunk)
            if self.on_thinking:
                self.on_thinking(chunk)
        for chunk in fin.get("flush_content") or ():
            if self.progress.mark_content(chunk):
                self._notify_actionable_output()
            if self.on_content:
                self.on_content(chunk)

        tool_calls_count = int(fin.get("tool_calls_count", 0))
        tool_calls_seen = int(fin.get("tool_calls_seen", 0))
        if tool_calls_count:
            if self._sent_names_cached:
                for anom in fin.get("unknown_tool_anomalies") or ():
                    logger.warning(
                        '%s [tool_calls-shape] final tool name NOT in dispatched toolset: '
                        'name=%r slot=%s tc_id=%r slots=%d args_valid_json=%s args_len=%d '
                        'obs_name_reissue=%d obs_index_absent=%d tools_sent=%d model=%s trace=%s',
                        self.log_prefix, anom["name"], anom["slot"], anom.get("tc_id"),
                        tool_calls_count, anom["args_valid_json"], anom["args_len"],
                        anom["obs_name_reissue"], anom["obs_index_absent"],
                        len(self._sent_names_cached), self.body.get('model', ''), self.trace_id,
                    )
                    self.raw_dumper.dump_anomaly(
                        'tool_name_unknown',
                        model=self.body.get('model', ''),
                        trace=self.trace_id,
                        name=anom["name"],
                        slot=anom["slot"],
                        args_valid_json=anom["args_valid_json"],
                        obs_name_reissue=anom["obs_name_reissue"],
                        obs_index_absent=anom["obs_index_absent"],
                    )
            else:
                logger.warning(
                    '%s [tool_calls-shape] %d tool call(s) returned but the dispatched '
                    'toolset could not be resolved — name check SKIPPED: tools_raw_len=%d '
                    'model=%s trace=%s',
                    self.log_prefix, tool_calls_count,
                    len(self.body.get('tools') or []),
                    self.body.get('model', ''), self.trace_id,
                )

        msg = dict(fin["message"])
        _responses_items = getattr(self.wire_translator, 'response_items', None)
        if _responses_items:
            msg['_responses_items'] = [dict(item) for item in _responses_items if isinstance(item, dict)]
        _anthropic_blocks = getattr(self.wire_translator, 'anthropic_content_blocks', None)
        if _anthropic_blocks:
            msg['_anthropic_content_blocks'] = [dict(b) for b in _anthropic_blocks if isinstance(b, dict)]
        finalize_native_items = getattr(self.wire_translator, 'finalized_response_items', None)
        if callable(finalize_native_items):
            finalized_items = finalize_native_items(msg)
            if finalized_items:
                msg['_responses_items'] = finalized_items

        provider_finish_reason = fin.get("provider_finish_reason")
        finish_reason = fin.get("finish_reason") or "stop"
        usage = fin.get("usage")
        saw_done = bool(fin.get("saw_done"))
        saw_finish_reason = bool(fin.get("saw_finish_reason"))
        malformed_count = int(fin.get("malformed_frame_count", 0))
        chunk_count = int(fin.get("chunk_count", 0))
        content_len = int(fin.get("content_len", 0))
        thinking_len = int(fin.get("thinking_len", 0))
        aborted = self.aborted_by_client

        cache_info = ''
        if usage:
            canonicalize_usage_cache_keys(usage)
            _nu = normalize_usage(usage)
            cw, cr = _nu['cache_write'], _nu['cache_read']
            if cw or cr:
                cache_info = f' cache_w={cw} cache_r={cr}'
                if cr > 0:
                    inp = usage.get('prompt_tokens', usage.get('input_tokens', 0))
                    cache_info += f' (saved ~{round(cr / max(inp, 1) * 100)}%)'
        if self.log_prefix:
            logger.debug('%s Done: finish=%s content=%d think=%d%s', self.log_prefix,
                         finish_reason, content_len, thinking_len, cache_info)

        _stream_evidence = self.progress.evidence()
        _stream_elapsed_s = _stream_evidence.request_elapsed_ms / 1000

        if not aborted and not saw_done and not saw_finish_reason:
            logger.warning(
                '%s ⚠ PREMATURE STREAM CLOSE: M-TraceId=%s resp_trace=%s elapsed=%.1fs '
                'chunks=%d finish_reason=%s content_len=%d thinking_len=%d tool_calls=%d model=%s',
                self.log_prefix, self.trace_id, resp_trace or 'none', _stream_elapsed_s,
                chunk_count, finish_reason, content_len, thinking_len,
                tool_calls_count, self.body.get('model', '?'),
            )
            if self.semantic_progress_timeout_s > 0:
                _sd = self.semantic_progress_diagnostics
                self.raw_dumper.dump_anomaly(
                    'semantic_progress_timeout',
                    diagnostics=_stream_evidence.diagnostics,
                    timeout_s=round(self.semantic_progress_timeout_s, 2),
                    elapsed_s=round(_stream_elapsed_s, 2),
                    request_elapsed_s=round(_sd.get('request_elapsed_s', _stream_elapsed_s), 2),
                    last_progress_age_s=round(_sd.get('last_progress_age_s', self.semantic_progress_timeout_s), 2),
                    chunks=chunk_count,
                    reasoning_chunks=int(_sd.get('reasoning_chunks', 0)),
                    saw_finish_reason=saw_finish_reason,
                    finish_reason=finish_reason,
                    content_len=content_len,
                    thinking_len=thinking_len,
                    tool_calls=tool_calls_count,
                    resp_trace=resp_trace or 'none',
                    model=self.body.get('model', ''),
                )
            else:
                self.raw_dumper.dump_anomaly(
                    'missing_done',
                    diagnostics=_stream_evidence.diagnostics,
                    elapsed_s=round(_stream_elapsed_s, 2),
                    chunks=chunk_count,
                    saw_finish_reason=saw_finish_reason,
                    finish_reason=finish_reason,
                    content_len=content_len,
                    thinking_len=thinking_len,
                    tool_calls=tool_calls_count,
                    resp_trace=resp_trace or 'none',
                )
        elif not aborted and not saw_finish_reason:
            logger.warning('%s ⚠ MISSING FINISH_REASON: M-TraceId=%s chunks=%d model=%s',
                           self.log_prefix, self.trace_id, chunk_count, self.body.get('model', '?'))
            self.raw_dumper.dump_anomaly(
                'missing_finish_reason',
                diagnostics=_stream_evidence.diagnostics,
                elapsed_s=round(_stream_elapsed_s, 2),
                chunks=chunk_count,
                content_len=content_len,
                thinking_len=thinking_len,
                tool_calls=tool_calls_count,
            )

        _empty_response = bool(fin.get("empty_response"))
        if _empty_response:
            logger.warning('%s ⚠ EMPTY STOP RESPONSE: M-TraceId=%s chunks=%d model=%s',
                           self.log_prefix, self.trace_id, chunk_count, self.body.get('model', '?'))
            self.raw_dumper.dump_anomaly(
                'empty_stop',
                diagnostics=_stream_evidence.diagnostics,
                elapsed_s=round(_stream_elapsed_s, 2),
                chunks=chunk_count,
                thinking_len=thinking_len,
                finish_reason=finish_reason,
                resp_trace=resp_trace or 'none',
            )

        _gateway_limit_response = bool(fin.get("gateway_limit_response"))
        if _gateway_limit_response:
            logger.warning('%s ⚠ GATEWAY LIMIT RESPONSE: M-TraceId=%s model=%s',
                           self.log_prefix, self.trace_id, self.body.get('model', '?'))
            self.raw_dumper.dump_anomaly(
                'gateway_limit_response',
                diagnostics=_stream_evidence.diagnostics,
                elapsed_s=round(_stream_elapsed_s, 2),
                chunks=chunk_count,
                content_len=content_len,
                finish_reason=provider_finish_reason,
                model=self.body.get('model', ''),
            )

        _tool_calls_void = fin.get("tool_calls_void")
        if _tool_calls_void:
            logger.warning('%s ⚠ TOOL_CALLS FINISH WITHOUT PAYLOAD: cause=%s pre_filter=%d model=%s',
                           self.log_prefix, _tool_calls_void, tool_calls_seen, self.body.get('model', '?'))
            self.raw_dumper.dump_anomaly(
                'tool_calls_no_payload',
                diagnostics=_stream_evidence.diagnostics,
                cause=_tool_calls_void,
                pre_filter_count=tool_calls_seen,
                elapsed_s=round(_stream_elapsed_s, 2),
                chunks=chunk_count,
                content_len=content_len,
                thinking_len=thinking_len,
                finish_reason=finish_reason,
                mm_mode=self._mm_mode,
                resp_trace=resp_trace or 'none',
            )

        if not aborted and malformed_count:
            logger.warning('%s ⚠ MALFORMED STREAM: %d frame(s) M-TraceId=%s model=%s',
                           self.log_prefix, malformed_count, self.trace_id, self.body.get('model', '?'))
            self.raw_dumper.dump_anomaly(
                'malformed_stream',
                malformed_frames=malformed_count,
                chunks=chunk_count,
                diagnostics=_stream_evidence.diagnostics,
                saw_done=saw_done,
                saw_finish_reason=saw_finish_reason,
                finish_reason=provider_finish_reason,
                model=self.body.get('model', ''),
            )

        stream_state = classify_provider_stream_state(
            aborted=aborted,
            saw_finish_reason=saw_finish_reason,
            malformed_frame_count=malformed_count,
            empty_response=_empty_response,
            tool_payload_missing=bool(_tool_calls_void),
            semantic_progress_timeout=(self.semantic_progress_timeout_s > 0),
            gateway_limit_response=_gateway_limit_response,
        )
        if usage is None:
            usage = {}
        if _gateway_limit_response:
            usage['_gateway_limit_response'] = True
        _stream_evidence = replace(
            _stream_evidence,
            empty_response=_empty_response,
            tool_payload_missing=bool(_tool_calls_void),
            tool_payload_missing_cause=_tool_calls_void or '',
        )

        from lib.llm.request_receipt import request_parameter_receipt
        usage['_request_parameters'] = request_parameter_receipt(self.body)
        usage['trace_id'] = self.trace_id
        if resp_trace and resp_trace != self.trace_id:
            usage['resp_trace_id'] = resp_trace
        _model_refusal = getattr(self.wire_translator, 'model_refusal', None)
        if isinstance(_model_refusal, dict):
            usage['_model_refusal'] = dict(_model_refusal)
        _responses_input_usage = getattr(self.wire_translator, 'responses_input_usage', None)
        if isinstance(_responses_input_usage, dict):
            usage[RESPONSES_INPUT_USAGE_KEY] = dict(_responses_input_usage)
        from lib.llm.cache_exchange import CACHE_EXCHANGE_KEY, cache_exchange_receipt
        _frame = sent_frame if sent_frame is not None else self.sent_frame
        exchange = cache_exchange_receipt(
            self.body, usage,
            transport='websocket' if websocket_frame is not None else 'sse',
            verified=stream_state is ProviderStreamState.PROVIDER_FINISHED,
            frame=_frame, **(websocket_frame or {}))
        if exchange is not None:
            usage[CACHE_EXCHANGE_KEY] = exchange

        for attr, key in (
            ('reasoning_resolution', '_reasoning_resolution'),
            ('request_identity', '_request_identity'),
        ):
            val = getattr(self.raw_dumper, attr, None)
            if val:
                usage[key] = dict(val)
        _context_lineage = getattr(self.raw_dumper, 'context_lineage', None)
        if _context_lineage:
            usage['_wire_context_lineage'] = _context_lineage
        _wfp = getattr(self.raw_dumper, 'wire_fp', None)
        if _wfp is not None:
            usage['_wire_fp'] = _wfp
            usage['_wire_static'] = getattr(self.raw_dumper, 'wire_static', '')
            for attr, key in (
                ('wire_system', '_wire_system'),
                ('wire_markers', '_wire_markers'),
                ('wire_bytes', '_wire_bytes'),
                ('wire_field_bytes', '_wire_field_bytes'),
                ('wire_region', '_wire_region'),
                ('wire_controls', '_wire_controls'),
            ):
                val = getattr(self.raw_dumper, attr, None)
                if val is not None:
                    usage[key] = val
        for attr, key in (
            ('wire_routing', '_wire_routing'),
            ('wire_tool_surface', '_wire_tool_surface'),
        ):
            val = getattr(self.raw_dumper, attr, None)
            if val is not None:
                usage[key] = val

        self.raw_dumper.line(
            'terminal: ' + json.dumps({
                'state': stream_state.value,
                'finish_reason': provider_finish_reason,
                'saw_finish_reason': saw_finish_reason,
                'saw_done': saw_done,
                'malformed_frames': malformed_count,
                'content_chars': content_len,
                'reasoning_chars': thinking_len,
                'tool_calls': tool_calls_count,
            }))
        self.raw_dumper.finish(
            finish_reason=finish_reason,
            content_len=content_len,
            thinking_len=thinking_len,
            tool_calls=tool_calls_count,
            saw_done=saw_done,
            saw_finish_reason=saw_finish_reason,
        )

        result = ProviderStreamResult(
            message=msg,
            compatibility_finish_reason=finish_reason,
            usage=usage,
            state=stream_state,
            provider_finish_reason=provider_finish_reason,
            saw_done=saw_done,
            saw_finish_reason=saw_finish_reason,
            malformed_frame_count=malformed_count,
            evidence=_stream_evidence,
        )
        if self._payload_capture is not None:
            try:
                self._payload_capture.finish(self._payload_capture_stream, stream_state.value,
                                             malformed_count)
            except Exception:
                self._payload_capture.failed()
        return result.with_usage(usage)
