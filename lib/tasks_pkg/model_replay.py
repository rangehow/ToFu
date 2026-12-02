"""Recover a validated, previously sent model view across task boundaries.

Turn rows remain the sole transcript authority. Validated completed chat
continuations are durable derived state, one bounded checkpoint per lane.
Edits and incompatible permissions/sources force an observable cold rebuild;
process restarts and disposable cache eviction do not erase compaction work.
Preparation happens before Turn settlement; Sidecar publishes in its transaction.
"""
from __future__ import annotations

import json

from lib.log import get_logger
from lib.agent_core.model_context_revision import model_context_revision
from lib.conversation_sync.model_context_limits import MAX_TURN_WITNESSES
from lib.storage.model_continuation import ModelContinuationStore, settled_witness
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tasks_pkg.inbox_delivery import UNVERIFIED_INBOX_DELIVERY

logger = get_logger(__name__)
VERSION = 1
_POLICY_FIELDS = (
    'model', 'provider_id', 'providerId', 'preset', 'thinkingDepth',

    'modelRef', 'preferredProviderId', 'routing', 'autopilot',
    'systemPrompt', 'systemPromptMode', 'systemPromptBlocks', 'responseFormat',
    'projectPath', 'projectEnabled', 'memoryEnabled', 'searchEnabled',
    'grantedToolPermissions', 'tools', 'enabledTools', 'disabledTools',
    'mcpServers', 'programmaticTools', 'multiAgent', 'contextExperimentFlags',
    'chatMode', 'interactionMode', 'thinkingEnabled', 'defaultThinkingDepth',
    'searchMode', 'fetchEnabled', 'codeExecEnabled', 'browserEnabled',
    'desktopEnabled', 'imageGenEnabled', 'humanGuidanceEnabled', 'schedulerEnabled',
    '_explicitToolSchemas', '_principalContext',
)


def _digest(value):
    return _bridge.call('model_and_replay.digest', {'value': value})


def turn_witness(row):
    return settled_witness(row)


def _interaction_mode(config):
    """The interaction radio as one witness value; Standard keeps the legacy one."""
    subset = {k: config.get(k) for k in ('planMode', 'delegateMode', 'interactionMode') if k in config}
    return _bridge.call('model_and_replay.interaction_mode', {'config': subset}, sanitize=True)


def _policy_fields(config):
    from lib.context_experiment_flags import normalize_context_experiment_flags
    from lib.tool_results.tool_round_replay import TOOL_REPLAY_PROJECTION_VERSION
    subset = {k: config.get(k) for k in (*_POLICY_FIELDS, 'planMode', 'delegateMode') if k in config}
    return _bridge.call(
        'model_and_replay.policy_fields',
        {
            'config': subset,
            'tool_replay_projection_version': TOOL_REPLAY_PROJECTION_VERSION,
            'normalized_context_flags': normalize_context_experiment_flags(config),
        },
        sanitize=True,
    )


def policy_witness(config):
    return _digest(_policy_fields(config))


def _effective_policy_fields(fields):
    """Witnessed values as every runtime consumer resolves them."""
    from lib.context_experiment_flags import normalize_context_experiment_flags
    from lib.tasks_pkg.context_composer import disabled_context_blocks
    tools = fields.get('tools')
    norm_tools = (
        normalize_context_experiment_flags({'tools': tools})['tools']
        if tools is None or isinstance(tools, dict) else None
    )
    return _bridge.call(
        'model_and_replay.effective_policy_fields',
        {
            'fields': dict(fields),
            'disabled_context_blocks': sorted(disabled_context_blocks(fields)),
            'normalized_tools_flags': norm_tools,
        },
        sanitize=True,
    )


def policy_witness_drift(cached, config):
    """Name the policy fields that differ between checkpoint and request."""
    if not isinstance(cached, dict):
        return []
    fields = cached.get('policyFields')
    if not isinstance(fields, list) or len(fields) != 4:
        return _bridge.call(
            'model_and_replay.policy_witness_drift',
            {
                'cached': {'policy': cached.get('policy'), 'policyFields': fields},
                'current_fields': None,
                'current_digest': policy_witness(config),
                'old_effective': None,
                'new_effective': None,
            },
            sanitize=True,
        )
    current = _policy_fields(config)
    old_map, new_map = fields[2], current[2]
    old_eff = _effective_policy_fields(old_map) if isinstance(old_map, dict) and isinstance(new_map, dict) else None
    new_eff = _effective_policy_fields(new_map) if old_eff is not None else None
    return _bridge.call(
        'model_and_replay.policy_witness_drift',
        {
            'cached': {'policy': cached.get('policy'), 'policyFields': fields},
            'current_fields': current,
            'current_digest': '',
            'old_effective': old_eff,
            'new_effective': new_eff,
        },
        sanitize=True,
    )


_ROUTE_FIELDS = frozenset({
    'model', 'provider_id', 'providerId', 'preset', 'thinkingDepth',
    'modelRef', 'preferredProviderId', 'routing',
})
PORTABLE_DRIFT_FIELDS = _ROUTE_FIELDS | {'thinkingEnabled', 'defaultThinkingDepth'}


def portable_drift(drift):
    """True when every named drifted field is a route/effort field."""
    if not drift:
        return False
    return bool(_bridge.call('model_and_replay.portable_drift', {'drift': list(drift)}))


def portable_policy_witness(config):
    """Route identity may change; policy, permissions and source scope may not."""
    return policy_witness({key: value for key, value in config.items()
                           if key not in _ROUTE_FIELDS})


def effort_policy_witness(config):
    """Same adaptive Opus and requested policy; only enabled effort may differ."""
    from lib.model_info import is_claude_opus_47
    if (not is_claude_opus_47(config.get('model') or '')
            or config.get('thinkingEnabled') is False
            or (config.get('thinkingDepth') or config.get('defaultThinkingDepth')) == 'off'):
        return ''
    return policy_witness({key: value for key, value in config.items()
                           if key not in ('thinkingDepth', 'defaultThinkingDepth')})


_MODEL_IDENTITY_FIELDS = frozenset({'model', 'modelRef'})
_MODE_FLAG_KEYS = (
    'checkpointToolRounds', 'contentPrefix', 'resumePrefill', '_resumeSource',
    'flowId', 'flowBuiltin', 'flowDefinition', 'toolHistory', 'autopilot',
)


def _mode_flags(config, *, has_validated_context=False):
    subset = {k: config.get(k) for k in _MODE_FLAG_KEYS if k in config}
    return _bridge.call('lifecycle_and_delivery.replay_mode_flags', {
        'config': subset,
        'has_validated_context': bool(has_validated_context),
    }, sanitize=True)


def _portable_projection(messages, *, keep_media=False, keep_historical_context=False):
    """``(projected, None)`` or ``(None, refusal)`` naming the first refused message."""
    res = _bridge.call(
        'model_and_replay.portable_projection',
        {
            'messages': list(messages),
            'keep_media': bool(keep_media),
            'keep_historical_context': bool(keep_historical_context),
        },
    )
    return res['projected'], res['refusal']


def _portable_messages(messages, *, keep_media=False, keep_historical_context=False):
    """The portable projection (``_portable_projection``), or None when refused."""
    return _portable_projection(
        messages, keep_media=keep_media,
        keep_historical_context=keep_historical_context)[0]


def _portable_drift_values(cached, config, drift):
    """``{field: [checkpoint, request]}`` for drifted route/effort fields."""
    fields = cached.get('policyFields') if isinstance(cached, dict) else None
    cur_map = (_policy_fields(config)[2]
               if isinstance(fields, list) and len(fields) == 4 and isinstance(fields[2], dict)
               else None)
    return _bridge.call('lifecycle_and_delivery.replay_portable_drift_values', {
        'cached': {'policyFields': fields} if isinstance(cached, dict) else None,
        'current_fields_map': cur_map,
        'drift': list(drift or ()),
    }, sanitize=True)


def _publication_status(task, reason):
    task['_modelReplayPublishStatus'] = reason
    logger.info('[ModelReplay] conv=%s checkpoint=%s',
                str(task.get('convId') or ''), reason)


def _has_resume_data(config):
    return bool(_mode_flags(config)['has_resume_data'])


def _supports_completed_publication(config):
    return bool(_mode_flags(config)['supports_completed_publication'])


def publishes_completed_checkpoint(config):
    """Whether a completed task of this mode can publish its model view."""
    return bool(_mode_flags(config)['publishes_completed_checkpoint'])


def _supports_prefix_restore(config, validated_context=None):
    return bool(_mode_flags(config, has_validated_context=validated_context is not None)['supports_prefix_restore'])


def _remember_context_activity(rows, config, *, cached=None, conversation_id='', user_id=None):
    """Keep only activity time from this owner's model-history boundary.

    New human messages/empty reply targets are not prior model activity. Legacy
    checkpoints read their final witnessed Turn once; new checkpoints need no
    extra query. Turn enrichment may delay trimming, never trigger it early.
    """
    from lib.tasks_pkg.compaction._idle import activity_timestamp_ms
    activity = activity_timestamp_ms(config.get('_contextLastModelActivityAtMs'))
    for index, row in enumerate(rows):
        if row.get('actor') != 'assistant':
            continue
        projection = row.get('projection') or {}
        if index == len(rows) - 1 and not any(
                projection.get(key) for key in ('content', 'toolRounds', 'apiRounds')):
            continue
        activity = max(activity, activity_timestamp_ms(row.get('updatedAt')))
    if isinstance(cached, dict):
        stamp = activity_timestamp_ms(cached.get('lastModelActivityAtMs'))
        # Uncovered model turns are newer than a retained checkpoint. Their
        # activity already gives a sufficient conservative bound.
        if not stamp and not activity:
            witnesses = cached.get('turns') or []
            last = witnesses[-1] if witnesses else None
            if isinstance(last, list) and len(last) == 2 and isinstance(last[0], str):
                try:
                    from lib.turn_lifecycle import get_turn
                    row = get_turn(conversation_id, last[0], user_id=user_id)
                    if isinstance(row, dict) and row.get('actor') == 'assistant':
                        stamp = activity_timestamp_ms(row.get('updatedAt'))
                except Exception as exc:
                    logger.debug('[ModelReplay] legacy activity unavailable: %s', type(exc).__name__)
        activity = max(activity, stamp)
    if activity:
        config['_contextLastModelActivityAtMs'] = activity


def _history_header(row):
    """The fields a history proof digests for one Turn (storage ``_header_bytes``)."""
    return [row.get('turnId'), row.get('parentTurnId'), row.get('status'),
            row.get('currentAttemptId'), model_context_revision(row)]


def _remember_history_headers(rows, config, validated_context, cached):
    """Keep the headers this attempt's proof covers, for a later refusal's diagnosis."""
    headers = _bridge.call('lifecycle_and_delivery.replay_build_history_headers', {
        'row_headers': [_history_header(row) for row in rows[:-1]],
        'covered': validated_context.get('covered') or 0,
        'cached_headers': cached.get('historyHeaders') if isinstance(cached, dict) else None,
        'cached_publisher_header': cached.get('publisherHeader') if isinstance(cached, dict) else None,
        'expected_count': (validated_context.get('historyProof') or {}).get('count'),
    }, sanitize=True)
    if headers is not None:
        config['_modelReplayHistoryHeaders'] = headers


def _first_changed_header(recorded, current):
    """``(index, recorded, current)`` of the first differing header; None fields are unrecorded."""
    res = _bridge.call(
        'model_and_replay.first_changed_header',
        {'recorded': list(recorded), 'current': list(current)},
    )
    return tuple(res) if res is not None else None


def _log_history_change(rows, *, conversation_id, user_id, lane_id):
    """Name the first Turn whose header no longer matches the refused checkpoint."""
    try:
        cached = ModelContinuationStore().get(
            user_id=user_id, conversation_id=conversation_id, lane_id=lane_id)
        recorded = cached.get('historyHeaders') if isinstance(cached, dict) else None
        if not isinstance(recorded, list):
            logger.warning('[ModelReplay] conv=%s restore=history_changed first_changed=unrecorded '
                           '(the checkpoint predates header records)', str(conversation_id))
            return
        change = _first_changed_header(recorded, [_history_header(row) for row in rows[:-1]])
        if change is None:
            logger.warning('[ModelReplay] conv=%s restore=history_changed first_changed=none '
                           '(recorded headers match; only an unrecorded publisher revision differs)',
                           str(conversation_id))
            return
        index, old, new = change
        logger.warning('[ModelReplay] conv=%s restore=history_changed first_changed_index=%d '
                       'turn=%s checkpoint=%s current=%s', str(conversation_id), index,
                       (new or old or [None])[0], old, new)
    except Exception as exc:
        logger.warning('[ModelReplay] history change diagnosis unavailable: %s', type(exc).__name__)


def restore_prefix(rows, config, *, conversation_id, user_id, validated_context=None,
                   prospective_resume=False, detached=False):
    """Return (retained model messages, number of covered Turn rows)."""
    config.pop('_goalWorkerState', None)
    config.pop('_modelReplayBase', None)
    config.pop('_modelReplayHistoryProof', None)
    config.pop('_modelReplayProofEligible', None)
    config.pop('_modelReplayProofPin', None)
    config.pop('_modelReplayToolLatch', None)
    config.pop('_modelReplayProtectedCount', None)
    config.pop('_modelReplayPolicyFields', None)
    config.pop('_modelReplayPolicyDrift', None)
    config.pop('_modelReplayHistoryHeaders', None)
    config.pop('_contextLastModelActivityAtMs', None)
    config['_modelReplayStatus'] = 'cold'
    if not rows:
        config['_modelReplayStatus'] = 'empty_history'
        return [], 0
    if not detached:
        _remember_context_activity(rows, config)
    if validated_context is None and len(rows) > MAX_TURN_WITNESSES:
        config['_modelReplayStatus'] = 'over_budget'
        return [], 0
    witnesses = ([turn_witness(row) for row in rows[:-1]]
                 if validated_context is None else [])
    config['_modelReplayBase'] = witnesses
    if validated_context is not None:
        config['_modelReplayHistoryProof'] = validated_context['historyProof']
        config['_modelReplayProofEligible'] = bool(validated_context.get('proofEligible'))
        pin = _proof_pin(validated_context)
        if pin is not None:
            config['_modelReplayProofPin'] = pin
    # Pin ingress policy even when this target cannot replay a completed prefix.
    # A successful resumed turn can publish a continuation after runtime defaults
    # or task-workspace rebinding have mutated its configuration.
    config['_modelReplayPolicy'] = policy_witness(config)
    config['_modelReplayPolicyFields'] = _policy_fields(config)
    config['_modelReplayPortablePolicy'] = portable_policy_witness(config)
    config['_modelReplayEffortPolicy'] = effort_policy_witness(config)
    # Resume never reuses a completed-turn prefix blindly, and it always needs
    # fresh history witnesses to validate a checkpointed working view.
    if not _supports_prefix_restore(config, validated_context):
        config['_modelReplayStatus'] = 'unsupported_mode'
        return [], 0
    target = rows[-1]
    resume = prospective_resume or _has_resume_data(config)
    # A resume target carries its interrupted attempt; the resume path, not
    # the completed prefix, owns that projection.
    if not resume and (target.get('projection', {}).get('content')
                       or target.get('projection', {}).get('toolRounds')):
        config['_modelReplayStatus'] = 'resume_target'
        return [], 0
    if detached and validated_context is None:
        return [], 0
    try:
        cached = (validated_context.get('continuation') if validated_context is not None
                  else ModelContinuationStore().get(user_id=user_id, conversation_id=conversation_id,
                                                   lane_id=target.get('laneId') or 'main'))
        if validated_context is not None and not detached:
            _remember_history_headers(rows, config, validated_context, cached)
        cur_policy = policy_witness(config)
        effort_policy = config['_modelReplayEffortPolicy']
        same_fast = (isinstance(cached, dict) and (
            cached.get('policy') == cur_policy
            or bool(effort_policy and cached.get('effortPolicy') == effort_policy)))
        drift = [] if (same_fast or not isinstance(cached, dict)) else policy_witness_drift(cached, config)
        prior = (cached.get('turns') or []) if isinstance(cached, dict) else []
        legacy_prefix = validated_context is not None and isinstance(cached, dict) and 'historyProof' not in cached
        rows_prefix_witnesses = [turn_witness(row) for row in rows[:len(prior)]] if legacy_prefix else []
        ev = _bridge.call('lifecycle_and_delivery.replay_evaluate_restore_checkpoint', {
            'cached': cached if isinstance(cached, dict) else None,
            'validated_context_status': (validated_context or {}).get('continuationStatus'),
            'has_validated_context': validated_context is not None,
            'detached': bool(detached),
            'resume': bool(resume),
            'target_turn_id': target.get('turnId'),
            'policy_digest': cur_policy,
            'effort_policy': effort_policy,
            'portable_policy': portable_policy_witness(config),
            'drift': drift,
            'witnesses': witnesses,
            'rows_prefix_witnesses': rows_prefix_witnesses,
        }, sanitize=True)
        if ev.get('log_history_change'):
            _log_history_change(rows, conversation_id=conversation_id, user_id=user_id,
                                lane_id=target.get('laneId') or 'main')
        if (isinstance(cached, dict) and not detached
                and ev.get('status') != 'checkpoint_not_before_target'):
            _remember_context_activity([], config, cached=cached,
                                       conversation_id=conversation_id, user_id=user_id)
        if ev.get('policy_equivalent') and not detached:
            logger.info('[ModelReplay] conv=%s policy=equivalent (witness spellings differ)',
                        str(conversation_id))
        if ev.get('drift'):
            config['_modelReplayPolicyDrift'] = ev['drift']
        if not ev['ok']:
            config['_modelReplayStatus'] = ev['status']
            if ev['status'] == 'policy_changed' and ev.get('drift') and not detached:
                logger.warning('[ModelReplay] conv=%s restore=policy_changed drift=%s — '
                               'authority-bearing fields differ between the checkpoint and '
                               'this request', str(conversation_id), ','.join(ev['drift']))
            elif ev['status'] == 'nonportable_checkpoint' and not detached:
                logger.warning('[ModelReplay] conv=%s restore=nonportable_checkpoint drift=%s '
                               'first_nonportable=%s keep_media=%s', str(conversation_id),
                               json.dumps(_portable_drift_values(cached, config, ev.get('drift') or []),
                                          ensure_ascii=False, sort_keys=True, default=str),
                               json.dumps(ev.get('refusal'), sort_keys=True), bool(ev.get('keep_media')))
            return [], 0
        messages = ev['messages']
        if ev.get('portable') and not detached:
            logger.info('[ModelReplay] conv=%s restore=portable drift=%s',
                        str(conversation_id), ','.join(ev.get('drift') or []) or 'route')
        if detached:
            return messages, 0
        from lib.knowledge import read_source_path
        for message in messages:
            for source in message.get('_modelImageSources') or []:
                if source.startswith('tofu-media:') and read_source_path(
                        source[len('tofu-media:'):], user_id=user_id) is None:
                    config['_modelReplayStatus'] = 'media_unavailable'
                    return [], 0
        from lib.media_attachments import resolve_client_refs
        for row in rows[:ev['prior_len']]:
            refs = (row.get('projection') or {}).get('attachments') or []
            if refs and resolve_client_refs(refs, user_id=user_id) != refs:
                config['_modelReplayStatus'] = 'media_changed'
                return [], 0
        same_prefix_policy = bool(ev.get('same_prefix_policy'))
        if same_prefix_policy and isinstance(cached.get('toolLatch'), dict):
            config['_modelReplayToolLatch'] = cached['toolLatch']
        if config.get('autopilot') and same_prefix_policy and isinstance(cached.get('goalState'), dict):
            from copy import deepcopy
            config['_goalWorkerState'] = deepcopy(cached['goalState'])
        config['_modelReplayStatus'] = ev['status']
        from lib.tasks_pkg.message_input_receipts import historical_swarm_context
        messages = historical_swarm_context(messages)
        if same_prefix_policy:
            config['_modelReplayProtectedCount'] = len(messages)
        return messages, int(ev['covered'])
    except Exception as exc:
        config['_modelReplayStatus'] = 'unavailable'
        if not detached:
            logger.warning('[ModelReplay] cold rebuild: %s', type(exc).__name__)
        return [], 0


def select_retained_text_continuation(rows, config, context, *, conversation_id, user_id):
    """Observe the normal prefix owner on detached, storage-validated text only."""
    cached = context.get('continuation')
    covered = context.get('covered')
    from lib.storage.model_continuation import encode_projection
    from lib.tasks_pkg.message_semantics import has_nested_model_media
    valid_bounds = type(covered) is int and 0 < covered < len(rows)
    res = _bridge.call('lifecycle_and_delivery.replay_validate_retained_text', {
        'context_status': context.get('continuationStatus'),
        'has_continuation_key': 'continuation' in context,
        'cached': cached if isinstance(cached, dict) else None,
        'covered': covered if type(covered) is int else None,
        'rows_len': len(rows),
        'encode_ok': bool(isinstance(cached, dict) and valid_bounds and encode_projection(cached) is not None),
        'covered_witness': settled_witness(rows[covered - 1]) if valid_bounds else None,
        'has_nested_media': bool(isinstance(cached, dict) and isinstance(cached.get('messages'), list)
                                 and has_nested_model_media(cached['messages'])),
    }, sanitize=True)
    if res['verdict'] != 'candidate':
        return res['verdict'], None
    projected, _ = restore_prefix(rows[covered:], dict(config), conversation_id=conversation_id,
                                  user_id=user_id, validated_context=context, prospective_resume=True,
                                  detached=True)
    return ('selected', cached) if projected else ('indeterminate', None)


def _history_fingerprint(context, input_turn_id):
    """Digest what a context proof covers, leaving out one input's revision."""
    continuation = context.get('continuation')
    return _bridge.call('lifecycle_and_delivery.replay_proof_pin', {
        'covered': context.get('covered'),
        'has_continuation': isinstance(continuation, dict),
        'continuation_proof': continuation.get('historyProof') if isinstance(continuation, dict) else None,
        'continuation_turns': continuation.get('turns') if isinstance(continuation, dict) else None,
        'turn_headers': [_history_header(row) for row in (context.get('turns') or [])[:-1]],
        'input_turn_id': input_turn_id,
        'build_pin': False,
    }, sanitize=True)['fingerprint']


def _proof_pin(context):
    rows = context.get('turns') or []
    if len(rows) < 2:
        return None
    target = rows[-1]
    input_row = next((row for row in rows[:-1]
                      if row.get('turnId') == target.get('parentTurnId')), None)
    if input_row is None:
        return None
    continuation = context.get('continuation')
    return _bridge.call('lifecycle_and_delivery.replay_proof_pin', {
        'covered': context.get('covered'),
        'has_continuation': isinstance(continuation, dict),
        'continuation_proof': continuation.get('historyProof') if isinstance(continuation, dict) else None,
        'continuation_turns': continuation.get('turns') if isinstance(continuation, dict) else None,
        'turn_headers': [_history_header(row) for row in rows[:-1]],
        'input_turn_id': input_row['turnId'],
        'target_turn_id': target.get('turnId'),
        'input_revision': input_row.get('projectionRevision'),
        'build_pin': True,
    }, sanitize=True)['pin']


def rebind_history_proof(task, settled_input):
    """Re-pin the replay proof to the input revision this worker settled.

    The context was built while the input still held its authored text; the
    worker then records the translated (or failed) verdict before any model
    request reads it. A fresh proof is adopted only when the re-read history
    equals the pinned one except for that input, which must hold the settled
    revision and the text the model view carries. Never raises.
    """
    config = task.get('config')
    pin = config.pop('_modelReplayProofPin', None) if isinstance(config, dict) else None
    if not isinstance(pin, dict) or not config.get('_modelReplayHistoryProof'):
        return
    input_turn_id, revision = settled_input
    try:
        status = _rebind_proof(task, config, pin, input_turn_id, revision)
    except Exception as exc:
        status = 'unavailable'
        logger.warning('[ModelReplay] proof rebind unavailable: %s', type(exc).__name__)
    logger.info('[ModelReplay] conv=%s proof=%s input=%s',
                str(task.get('convId') or ''), status, str(input_turn_id or '')[:8])


def _rebind_proof(task, config, pin, input_turn_id, revision):
    if input_turn_id is None or revision is None:
        return 'input_unsettled'
    if input_turn_id != pin['inputTurnId']:
        return 'input_not_pinned'
    if revision == pin['inputRevision']:
        return 'unchanged'
    context = ModelContinuationStore().read_context(
        user_id=task.get('_userId'), conversation_id=task.get('convId'),
        turn_id=pin['targetTurnId'])
    if not isinstance(context, dict) or not context.get('supported'):
        return 'unavailable'
    rows = context.get('turns') or []
    input_row = next((row for row in rows[:-1] if row.get('turnId') == input_turn_id), None)
    if (not rows or rows[-1].get('turnId') != pin['targetTurnId'] or input_row is None
            or _history_fingerprint(context, input_turn_id) != pin['history']):
        return 'history_changed'
    if input_row.get('projectionRevision') != revision:
        return 'input_changed'
    from lib.tasks_pkg.input_translation import model_view_carries
    if not model_view_carries(task, (input_row.get('projection') or {}).get('content')):
        return 'view_mismatch'
    config['_modelReplayHistoryProof'] = context['historyProof']
    return 'rebound'


def _clean_finish_closing_message(task, messages):
    """Close a harness-ended tool round with the Turn's answer, as a cold rebuild does."""
    return _bridge.call(
        'model_and_replay.clean_finish_closing_message',
        {
            'task': {
                '_toolLoopCleanFinish': task.get('_toolLoopCleanFinish'),
                'content': task.get('content'),
            },
            'messages': list(messages),
        },
        sanitize=True,
    )


def prepare_completed_task(task):
    """Prepare a bounded candidate; only Sidecar may mint its settled witness."""
    config = task.get('config') or {}
    base = config.get('_modelReplayBase')
    owner, conv_id, turn_id = task.get('_userId'), task.get('convId'), task.get('_turnId')
    try:
        raw_messages = task.get('messages') or []
        closing = _clean_finish_closing_message(task, raw_messages) if isinstance(base, list) else None
        from lib.tasks_pkg.message_semantics import has_model_media
        all_msgs = [*raw_messages, closing] if closing is not None else raw_messages
        history_proof = config.get('_modelReplayHistoryProof')
        has_any_media = bool(history_proof and any(has_model_media(m) for m in all_msgs))
        ev = _bridge.call('lifecycle_and_delivery.replay_prepare_completed_eval', {
            'config': {k: config.get(k) for k in (*_MODE_FLAG_KEYS, 'model') if k in config},
            'base_is_list': isinstance(base, list),
            'owner_present': bool(owner),
            'conv_id': conv_id,
            'turn_id': turn_id,
            'resume_context_hydrated': task.get('_resumeContextHydrated'),
            'task_error': bool(task.get('error')),
            'task_aborted': bool(task.get('aborted')),
            'unverified_inbox_delivery': bool(task.get(UNVERIFIED_INBOX_DELIVERY)),
            'visible_run_turn_ids': bool(task.get('_turnVisibleRunTurnIds')),
            'messages': list(raw_messages),
            'closing_message': closing,
            'task_content': task.get('content', ''),
            'task_model': task.get('model'),
            'base': base if isinstance(base, list) else [],
            'tool_latch': task.get('_toolOrchestrationPromptLatch'),
            'ingress_fields': config.get('_modelReplayPolicyFields') or _policy_fields(config),
            'policy_digest': config.get('_modelReplayPolicy') or policy_witness(config),
            'portable_policy': config.get('_modelReplayPortablePolicy') or portable_policy_witness(config),
            'effort_policy': config.get('_modelReplayEffortPolicy', effort_policy_witness(config)),
            'history_proof': history_proof,
            'proof_eligible': bool(config.get('_modelReplayProofEligible')),
            'has_any_media': has_any_media,
            'history_headers': config.get('_modelReplayHistoryHeaders'),
            'attempt_id': task.get('_attemptId'),
        }, sanitize=True)
        if not ev['ok']:
            _publication_status(task, ev['reason'])
            return
        candidate = ev['candidate']
        if ev.get('needs_full_context'):
            full = ModelContinuationStore().read_context(
                user_id=owner, conversation_id=conv_id, turn_id=turn_id, replay=False)
            if (not isinstance(full, dict) or not full.get('supported')
                    or full.get('historyProof') != history_proof):
                _publication_status(task, 'authority_changed')
                return
            candidate['turns'] = [turn_witness(row) for row in full['turns'][:-1]] + candidate['turns'][-1:]
        from lib.storage.model_continuation import encode_projection
        from lib.tasks_pkg.compaction._idle import record_model_activity
        record_model_activity(task)
        candidate['lastModelActivityAtMs'] = task['_lastModelActivityAtMs']
        encoded = encode_projection(candidate)
        if encoded is None and 'historyHeaders' in candidate:
            candidate.pop('historyHeaders')
            candidate.pop('publisherHeader')
            encoded = encode_projection(candidate)
        if encoded is None:
            _publication_status(task, 'invalid_or_over_budget')
            return
        _publication_status(task, 'prepared_portable' if ev['switched'] else 'prepared')
        return {'projection': json.loads(encoded), 'content': task.get('content', '')}
    except Exception as exc:
        logger.warning('[ModelReplay] checkpoint unavailable: %s', type(exc).__name__)
        _publication_status(task, 'unavailable')


def publish_completed_task(task):
    """Explicit settled import compatibility seam; live lifecycle never calls this."""
    candidate = prepare_completed_task(task)
    if candidate is None:
        return
    try:
        from lib.storage import get_storage_client
        target = get_storage_client().query('turn.get', {
            'conversation_id': task['convId'], 'turn_id': task['_turnId'],
            'user_id': task['_userId']}, deadline=2.0)
        if not target or target.get('status') != 'completed':
            _publication_status(task, 'turn_not_completed')
            return
        if (target.get('projection') or {}).get('content') != candidate['content']:
            _publication_status(task, 'settled_content_changed')
            return
        projection = candidate['projection']
        projection['turns'][-1] = turn_witness(target)
        stored = ModelContinuationStore().put(
            user_id=task['_userId'], conversation_id=task['convId'],
            lane_id=target.get('laneId') or 'main', projection=projection)
        _publication_status(task, 'stored' if stored else 'rejected')
    except Exception:
        _publication_status(task, 'unavailable')
