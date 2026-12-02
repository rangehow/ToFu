"""Research production actions and deterministic workspace compilation.

The workflow reuses Tofu's guarded Paper agent loop and shared tool dispatcher.
Its authority is narrower than an ordinary report: native tools are selected
per action, while MCP writes exist only when the owner saved an exact
capability binding and explicitly confirmed that action.  Model output is a
proposal; deterministic code derives run and publication receipts. Compilation
uses the shared paper-build service without a model or arbitrary tool binding.
"""

from __future__ import annotations

from lib.research.observation_audit import decode_observation_json

import copy
import hashlib
import json
import time
from contextlib import ExitStack
from collections.abc import Mapping
from typing import Any

import lib as _lib
from lib.agent_loop.agent_loop import AbortSignal
from lib.agent_core.events import Phase, build_phase
from lib.identity import require_user_id
from lib.error_envelope import BadRequest
from lib.turn_lifecycle import LifecycleConflict
from lib.llm.llm_json import extract_json
from lib.llm.llm_errors import AbortedError
from lib.log import audit_log, get_logger
from lib.mcp.types import parse_namespaced_name
from lib.paper.agent_loop_policy import run_guarded_paper_agent_loop
from lib.paper.agent_usage import PaperAgentUsageMeter
from lib.paper.tools import (
    PaperToolEpochV2,
    PaperToolResultBudgetV2,
    build_paper_full_tool_epoch,
    execute_paper_tool,
    make_paper_exec_shim,
    paper_effective_tool_name,
)
from lib.tool_input_repair import parse_and_repair_tool_args

from .capabilities import build_capability_catalog, validate_bindings
from . import _rust_bridge as _rb
from .manuscript import scaffold_source_files
from .program import (
    MAX_RUNS,
    normalize_program_fields,
    run_result_identity,
    normalize_run_evidence,
    dependency_digests,
    claim_evidence_digest,
    normalize_source_path,
    readiness,
    source_tree_digest,
)
from lib.tools.contracts import tool_schema_name

logger = get_logger(__name__)

ACTIONS = frozenset({'experiment', 'analyze', 'manuscript', 'compile', 'publish'})
WRITE_ACTIONS = frozenset({'experiment', 'analyze', 'compile', 'publish'})

_NATIVE_TOOLS = {
    'experiment': frozenset({
        'web_search', 'fetch_url', 'run_command',
        'read_tool_artifact', 'search_tool_artifact',
    }),
    'analyze': frozenset({
        'web_search', 'fetch_url', 'run_command',
        'read_tool_artifact', 'search_tool_artifact',
    }),
    'manuscript': frozenset({
        'web_search', 'fetch_url', 'read_tool_artifact',
        'search_tool_artifact',
    }),
    'publish': frozenset(),
}

_CAPABILITY_PREFIXES = {
    'experiment': ('experiment.', 'compute.', 'evaluation.', 'literature.'),
    'analyze': ('experiment.status', 'experiment.artifacts', 'evaluation.',
                'figure.', 'literature.'),
    'manuscript': ('literature.',),
    'publish': ('publication.push',),
}


def _binding_applies(action: str, capability: str) -> bool:
    return bool(_rb.call('research_binding_applies', {'action': action, 'capability': capability}))


def build_action_tool_epoch(
    *,
    action: str,
    user_id: int,
    workspace: Mapping[str, Any],
    confirm_external_writes: bool,
    model: str = '',
    cfg: Mapping[str, Any] | None = None,
    catalog: Mapping[str, Any] | None = None,
) -> tuple[PaperToolEpochV2, list[dict[str, Any]], list[dict[str, Any]]]:
    """Freeze one least-authority epoch and return bindings/problems."""
    if action not in ACTIONS:
        raise ValueError(f'unsupported research action: {action!r}')
    if action == 'compile':
        raise ValueError('Research compilation is owned by the paper build service, not an agent tool epoch')
    if action in WRITE_ACTIONS and not confirm_external_writes:
        raise ValueError(
            f'action={action!r} requires confirm_external_writes=true')
    caller_catalog = catalog is not None
    live_catalog = dict(catalog or build_capability_catalog(user_id=user_id))
    validation = validate_bindings(
        workspace.get('capability_bindings') or [], catalog=live_catalog)
    relevant = [
        row for row in validation['resolved']
        if _binding_applies(action, row['capability'])
    ]
    if action == 'publish' and not any(
            row['capability'] == 'publication.push' for row in relevant):
        raise ValueError('publish requires an enabled publication.push binding')
    if not confirm_external_writes:
        relevant = [row for row in relevant if not row['write']]

    allowed_names = set(_NATIVE_TOOLS[action])
    allowed_names.update(row['tool'] for row in relevant)
    full = build_paper_full_tool_epoch(
        owner_user_id=user_id, model=model, cfg=dict(cfg or {}))
    if not caller_catalog:
        post_epoch_catalog = build_capability_catalog(user_id=user_id)
        post_validation = validate_bindings(
            workspace.get('capability_bindings') or [],
            catalog=post_epoch_catalog)
        post_relevant = [
            row for row in post_validation['resolved']
            if _binding_applies(action, row['capability'])
        ]
        before_fingerprint = sorted(
            (row['capability'], row['tool'], row['schema_hash'])
            for row in relevant)
        after_fingerprint = sorted(
            (row['capability'], row['tool'], row['schema_hash'])
            for row in post_relevant)
        if before_fingerprint != after_fingerprint:
            raise ValueError(
                'research capability catalog changed while freezing the tool epoch; '
                'review bindings and retry')
    executable = tuple(
        copy.deepcopy(schema) for schema in full.executable_schemas
        if tool_schema_name(schema) in allowed_names
    )
    found_names = {tool_schema_name(schema) for schema in executable}
    missing = sorted(allowed_names - found_names)
    if action == 'publish' and missing:
        raise ValueError('bound tool is unavailable in the executable epoch: '
                         + ', '.join(missing))
    documents = {
        name: copy.deepcopy(document)
        for name, document in full.contract_documents_by_name.items()
        if name in found_names
    }
    epoch_payload = json.dumps({
        'action': action,
        'tools': sorted(found_names),
        'contracts': {
            name: str(documents[name].get('schema_hash') or '')
            for name in sorted(documents)
        },
        'confirmed': bool(confirm_external_writes),
    }, ensure_ascii=False, sort_keys=True, separators=(',', ':'))
    epoch = PaperToolEpochV2(
        wire_schemas=executable,
        executable_schemas=executable,
        contract_documents_by_name=documents,
        discovery_policy_by_name={name: 'eager' for name in found_names},
        namespace_by_name={
            name: full.namespace_by_name.get(name, 'research')
            for name in found_names
        },
        search_text_by_name={
            name: full.search_text_by_name.get(name, '') for name in found_names
        },
        script_safe_by_name={
            name: bool(full.script_safe_by_name.get(name)) for name in found_names
        },
        schema_tokens=0,
        gateway_schema_tokens=0,
        schema_budget_tokens=full.schema_budget_tokens,
        result_envelope=full.result_envelope,
        epoch_hash=hashlib.sha256(epoch_payload.encode('utf-8')).hexdigest(),
        degraded_reason=full.degraded_reason,
    )
    return epoch, relevant, validation['problems']


def _bounded_workspace_context(workspace: Mapping[str, Any], action: str) -> dict:
    from .context import project_workspace
    return project_workspace(workspace, action)


def _research_context(direction: str, lang: str, user_id: int, workspace=None) -> dict:
    source_task_id = (workspace or {}).get('selected_idea_source_task_id', '')
    idea_id = (workspace or {}).get('selected_idea_id', '')
    if source_task_id:
        from .records import load_idea_source
        artifacts = load_idea_source(source_task_id, user_id=user_id,
            direction=direction, lang=lang, idea_id=idea_id)
    else:
        try:
            from .persistence import load_research_artifacts
            artifacts = load_research_artifacts(direction, lang, user_id=user_id)
        except AbortedError:
            raise
        except Exception as exc:
            logger.warning('[ResearchAction] artifact context unavailable: %s', exc)
            return {}
    return _rb.call(
        'research_project_research_context',
        {'artifacts': artifacts, 'source_task_id': source_task_id, 'idea_id': idea_id},
        sanitize=True,
    )


def _action_instructions(action: str) -> str:
    return str(_rb.call('research_action_instructions', {'action': action}))


def _messages(task: Mapping[str, Any], workspace: Mapping[str, Any],
              bindings: list[dict[str, Any]]) -> list[dict[str, str]]:
    action = str(task['action'])
    artifacts = _research_context(
        task['direction'], task['lang'], int(task['user_id']), workspace)
    base_schema = None
    if action in {'experiment', 'analyze'}:
        from .observation_audit import _observation_schema
        base_schema = _observation_schema()
    return _rb.call(
        'research_build_action_messages',
        {
            'action': action,
            'direction': task['direction'],
            'lang': task['lang'],
            'workspace': workspace,
            'research_artifacts': artifacts,
            'bindings': bindings,
            'observation_base_schema': base_schema,
        },
        sanitize=True,
    )


def _command_envelope_meta(row: Mapping[str, Any], content: str, effective_run_cmd: str):
    if row.get('toolName') in {'run_command', effective_run_cmd} and content.startswith('$ '):
        from lib.background_command_projection import command_result_status
        outcome = command_result_status(content)
        display_cmd = None
        arguments = row.get('toolArgs')
        if isinstance(arguments, str):
            try:
                arguments = json.loads(arguments)
            except (TypeError, ValueError):
                arguments = None
        if isinstance(arguments, Mapping) and isinstance(arguments.get('command'), str):
            from lib.project_mod.run_command import _display_command
            display_cmd = _display_command(arguments['command'])
        return outcome, display_cmd
    return None, None


def _observed_tool_payload(row: Mapping[str, Any], content: str):
    """Decode complete JSON evidence, respecting the command producer envelope."""
    effective_run_cmd = paper_effective_tool_name('run_command')
    outcome, display_cmd = _command_envelope_meta(row, content, effective_run_cmd)
    obs, state = _rb.call(
        'research_observed_tool_payload',
        {
            'row': row,
            'content': content,
            'effective_run_cmd': effective_run_cmd,
            'command_outcome': outcome,
            'display_command': display_cmd,
        },
        sanitize=True,
    )
    return obs, state


def _tool_receipts(rounds: list[dict[str, Any]]) -> list[dict[str, Any]]:
    effective_run_cmd = paper_effective_tool_name('run_command')
    outcomes, displays = [], []
    for row in rounds:
        if isinstance(row.get('_researchReceipt'), Mapping):
            outcomes.append(None)
            displays.append(None)
        else:
            outcome, disp = _command_envelope_meta(row, str(row.get('toolContent') or ''), effective_run_cmd)
            outcomes.append(outcome)
            displays.append(disp)
    return _rb.call(
        'research_build_tool_receipts',
        {
            'rounds': rounds,
            'observed_at': int(time.time()),
            'effective_run_cmd': effective_run_cmd,
            'command_outcomes': outcomes,
            'display_commands': displays,
        },
        sanitize=True,
    )


def capture_research_result(round_entry: dict, result: Any) -> None:
    """Freeze observed evidence before model-visible result budgets rewrite text."""
    raw = dict(round_entry, toolContent=str(result))
    raw.pop('_researchReceipt', None)
    receipt = _tool_receipts([raw])[0]
    round_entry['_researchReceipt'] = receipt
    round_entry['toolContent'] = receipt['result_excerpt']


def _merge_by_id(existing: Any, proposed: Any, *, prefix: str) -> list[dict]:
    return _rb.call(
        'research_merge_by_id',
        {'existing': existing, 'proposed': proposed, 'prefix': prefix},
        sanitize=True,
    )


def _merge_bound_arguments(
    name: str,
    arguments: Mapping[str, Any],
    bindings: list[dict[str, Any]],
) -> dict[str, Any]:
    """Apply owner-saved provider defaults before schema validation."""
    return _rb.call(
        'research_merge_bound_arguments',
        {
            'name': name,
            'effective_name': paper_effective_tool_name(name),
            'arguments': dict(arguments),
            'bindings': bindings,
        },
        sanitize=True,
    )


def _observed_reference(
    value: Any,
    receipts: list[dict[str, Any]],
    allowed_refs: set[str] | None = None,
) -> str:
    """Keep a model-proposed reference only when a receipt or ledger saw it."""
    return str(_rb.call(
        'research_observed_reference',
        {
            'value': value,
            'receipts': receipts,
            'allowed_refs': list(allowed_refs) if allowed_refs is not None else None,
        },
        sanitize=True,
    ))


def _sanitize_claims(
    proposed: Any,
    *,
    receipts: list[dict[str, Any]],
    allowed_refs: set[str],
) -> list[dict[str, Any]]:
    return _rb.call(
        'research_sanitize_claims',
        {'proposed': proposed, 'receipts': receipts, 'allowed_refs': list(allowed_refs)},
        sanitize=True,
    )


def _sanitize_visuals(
    proposed: Any,
    *,
    receipts: list[dict[str, Any]],
    allowed_refs: set[str],
) -> list[dict[str, Any]]:
    return _rb.call(
        'research_sanitize_visuals',
        {'proposed': proposed, 'receipts': receipts, 'allowed_refs': list(allowed_refs)},
        sanitize=True,
    )


def _retain_completed_run(workspace: Mapping[str, Any], run: dict) -> dict:
    """Model-proposed IDs never replace a different completed observation."""
    return _rb.call(
        'research_retain_completed_run',
        {'workspace': workspace, 'run': run},
        sanitize=True,
    )


def _receipt_facts(row):
    return {key: value for key, value in row.items() if key != 'observed_at'}


def _completed_receipt_replay(runs, receipts):
    """Recognize consumed explicit sources independently of model-proposed IDs."""
    return bool(_rb.call(
        'research_completed_receipt_replay',
        {'runs': list(runs), 'receipts': list(receipts)},
        sanitize=True,
    ))


def _continue_pending_receipts(prior, receipts, workspace, history_reader=None, history_observer=None, indexed_progress=None):
    """Carry immutable unfinished-run observations across action boundaries."""
    if prior is None or prior.get('execution_status') not in {'planned', 'queued', 'running'}:
        return receipts
    paged = prior.get('receipt_history', {}).get('head')
    if not paged:
        return _rb.call(
            'research_continue_pending_receipts_inline',
            {'prior': prior, 'receipts': list(receipts), 'workspace': workspace},
            sanitize=True,
        )
    if history_reader is None and indexed_progress is None:
        raise ValueError('Research paged receipt continuation requires a complete streamed evidence reducer')
    basis = dependency_digests(workspace)
    if any(prior.get(key) and prior[key] != value for key, value in basis.items()):
        raise ValueError('Research pending run cannot be rebound to a different scientific basis')
    from .program import _normalize_tool_receipts
    receipts = _normalize_tool_receipts(receipts)
    wanted = {}
    for row in receipts:
        if row.get('source_task_id') and row.get('call_id'):
            wanted.setdefault((row['source_task_id'], row['call_id']), []).append(row)
    seen = set()
    if indexed_progress is not None:
        from .source_index import receipt_digest
        repository, checkpoint = indexed_progress
        for identity, incoming_rows in wanted.items():
            found = repository.indexes.lookup_source(checkpoint['index'], incoming_rows[0])
            if found is not None:
                if any(receipt_digest(row) != found for row in incoming_rows):
                    raise ValueError('Research receipt source identity conflicts with retained observation')
                seen.add(identity)
    else:
        with history_reader(prior) as historical:
            for old in historical:
                identity = (old.get('source_task_id'), old.get('call_id'))
                matches = wanted.get(identity, [])
                if matches:
                    if any(_receipt_facts(old) != _receipt_facts(incoming) for incoming in matches):
                        raise ValueError('Research receipt source identity conflicts with retained observation')
                    seen.add(identity)
                if history_observer is not None:
                    history_observer(old)
    return _rb.call(
        'research_normalize_and_dedup_pending_receipts',
        {
            'prior': prior,
            'receipts': receipts,
            'seen_identities': [[a, b] for a, b in seen],
        },
        sanitize=True,
    )


def apply_action_result(
    *,
    action: str,
    workspace: Mapping[str, Any],
    payload: Mapping[str, Any],
    receipts: list[dict[str, Any]],
    task_id: str,
    bindings: list[dict[str, Any]],
    consumed_source_lookup=None,
    pending_receipt_reader=None,
    pending_progress_reader=None,
) -> dict[str, Any]:
    """Apply model proposals under deterministic evidence gates."""
    now = int(time.time())
    effective_run_cmd = paper_effective_tool_name('run_command')
    consumed_replay = False
    pre_continued_receipts = None
    pre_execution_status = None
    parsed_publish_provider = None

    if action == 'experiment':
        runs = normalize_run_evidence(workspace.get('runs'))
        proposed = payload.get('run') if isinstance(payload.get('run'), Mapping) else {}
        run_id = str(proposed.get('id') or (
            'run-' + hashlib.sha256(str(task_id).encode('utf-8')).hexdigest()[:40]))[:96]
        stamped = _rb.call(
            'research_stamp_experiment_receipts',
            {'receipts': receipts, 'task_id': task_id, 'bindings': bindings},
            sanitize=True,
        )
        prior = next((row for row in runs if row['id'] == run_id), None)
        paged_pending = bool(prior and prior.get('receipt_history', {}).get('head')
                             and prior.get('execution_status') in {'planned', 'queued', 'running'})
        if _completed_receipt_replay(runs, stamped) or (
                consumed_source_lookup is not None and consumed_source_lookup(stamped)):
            consumed_replay = True
        elif paged_pending:
            from .execution_observation import (
                ExecutionStateReducer, execution_state_parser, iter_execution_states,
            )
            indexed_progress = (
                pending_progress_reader(prior)
                if prior.get('receipt_progress') and pending_progress_reader else None
            )
            historical_state = ExecutionStateReducer()
            parse_history = execution_state_parser(bindings)

            def observe_history(row):
                state = parse_history(row)
                if state is not None:
                    historical_state.observe(row, state)

            pre_continued_receipts = _continue_pending_receipts(
                prior, stamped, workspace, pending_receipt_reader,
                history_observer=observe_history, indexed_progress=indexed_progress,
            )
            if indexed_progress is not None:
                repository, checkpoint = indexed_progress
                pre_execution_status = repository.indexes.preview_status(
                    checkpoint['index'], pre_continued_receipts, bindings,
                )
            else:
                for row, state in iter_execution_states(pre_continued_receipts, bindings):
                    historical_state.observe(row, state)
                pre_execution_status = historical_state.status
    elif action == 'publish':
        publish_binding = next((
            binding for binding in bindings
            if binding.get('capability') == 'publication.push'), {})
        parsed_provider = parse_namespaced_name(str(publish_binding.get('tool') or ''))
        parsed_publish_provider = parsed_provider[0] if parsed_provider else None

    return _rb.call(
        'research_apply_action_result_core',
        {
            'action': action,
            'workspace': workspace,
            'payload': payload,
            'receipts': receipts,
            'task_id': task_id,
            'bindings': bindings,
            'now': now,
            'consumed_replay': consumed_replay,
            'pre_continued_receipts': pre_continued_receipts,
            'pre_execution_status': pre_execution_status,
            'parsed_publish_provider': parsed_publish_provider,
            'effective_run_cmd': effective_run_cmd,
        },
        sanitize=True,
    )


def _run_agent(task: dict, workspace: Mapping[str, Any], epoch: PaperToolEpochV2,
               bindings: list[dict[str, Any]], *, continuation=None) -> tuple[dict, list[dict]]:
    from lib.llm_dispatch.api import dispatch_stream
    from lib.llm.stream_result import ensure_provider_stream_result
    from lib.research.action_runtime import append_action_event
    from lib.storage.errors import StorageError
    from lib.storage.retry import DEFAULT_TRANSIENT_DELAYS_S, TRANSIENT_STORAGE_CODES

    if continuation is not None:
        continuation.validate_task(task)
        if epoch.epoch_hash != continuation.epoch.epoch_hash:
            raise StorageError('database_conflict', 'Research continuation tool epoch changed')
        from .loop_checkpoint import LoopCheckpoints, NAMESPACE as CHECKPOINT_NAMESPACE
        checkpoints = LoopCheckpoints.open(continuation.claim.repository.client,
            user_id=task['user_id'], task_id=task['task_id'])
        restored, restored_meter = checkpoints.restore_checkpoint(continuation.ordinal,
            fallback_model=continuation.model_name)
        manifest = checkpoints._get(CHECKPOINT_NAMESPACE,
            checkpoints.prefix + str(continuation.ordinal), 'loopCheckpoint')
        if manifest['material_digest'] != continuation.checkpoint_digest:
            raise StorageError('database_integrity', 'Research continuation checkpoint changed')
        task['tool_rounds'][:] = restored['tool_rounds']
        messages = restored['messages']
    else:
        messages = _messages(task, workspace, bindings)
    abort = AbortSignal.from_event(task['abort_event'])
    model_name = continuation.model_name if continuation is not None else str(task.get('model') or _lib.LLM_MODEL)
    rounds: list[dict[str, Any]] = task['tool_rounds']
    terminal = {'content': ''}
    result_budget = PaperToolResultBudgetV2(
        owner_user_id=int(task['user_id']), model=model_name,
        result_envelope=epoch.result_envelope, conv_id=task['task_id'])
    shim = make_paper_exec_shim(
        task_id=task['task_id'], conv_id=task['task_id'], abort=abort.is_set,
        owner_user_id=int(task['user_id']), tool_epoch=epoch, model=model_name)
    from .action_budget import normalize_action_logical_budget
    budget = normalize_action_logical_budget(task.get('logical_budget'))
    meter = restored_meter if continuation is not None else PaperAgentUsageMeter(
        'research-action', token_budget=budget['token_budget'],
        dispatch_budget=budget['dispatch_budget'], fallback_model=model_name)
    model_admissions = {}
    if continuation is not None:
        task['agentUsageV1'] = meter.snapshot()
    execution_claim = continuation.claim if continuation is not None else None
    messages_prepared = continuation is not None
    latest_checkpoint_ordinal = continuation.ordinal if continuation is not None else 0
    recovery_frontier = 0
    recovery_attempt = 0
    recovery_pending = continuation is not None
    before_admission = False
    resume_chassis = restored['chassis'] if continuation is not None else None
    if continuation is not None:
        del restored

    def dispatch(round_index, tools):
        nonlocal execution_claim, messages_prepared, before_admission, recovery_pending
        before_admission = True
        from .context import output_budget, prepare_action_messages
        max_output = output_budget(model_name)
        if not messages_prepared:
            messages[:] = prepare_action_messages(messages, model=model_name,
                tools=tools, user_id=int(task['user_id']))
            messages_prepared = True
        else:
            from .history_context import prepare_history_messages
            def load_acknowledged_history(ordinal):
                execution_claim.assert_current()
                from .loop_checkpoint import LoopCheckpoints
                checkpoints = LoopCheckpoints.open(execution_claim.repository.client,
                    user_id=task['user_id'], task_id=task['task_id'])
                if checkpoints is None:
                    raise ValueError('research history frozen basis is unavailable')
                return checkpoints.load_checkpoint(ordinal)
            messages[:] = prepare_history_messages(messages, model=model_name, tools=tools,
                max_output=max_output, user_id=task['user_id'], task_id=task['task_id'],
                checkpoint_ordinal=meter.agent_dispatches - 1, load_checkpoint=load_acknowledged_history)
        from .action_observations import freeze_action_observation_basis
        from .model_accounting import ModelCalls
        from .request_context import RequestContexts
        frozen = freeze_action_observation_basis(task, workspace)
        if execution_claim is None:
            from .execution_owner import ActionExecutionOwners
            owners = ActionExecutionOwners.open(frozen.client, user_id=task['user_id'], task_id=task['task_id'])
            execution_claim = owners.claim_initial()
        execution_claim.assert_current()
        repository = ModelCalls.open(frozen.client, user_id=task['user_id'], task_id=task['task_id'])
        contexts = RequestContexts.open(frozen.client, user_id=task['user_id'], task_id=task['task_id'])
        definition = {'direction':task['direction'], 'lang':task.get('lang', frozen.binding['lang']),
            'action':task['action'], 'expected_revision':task.get('expected_revision', frozen.binding['revision']),
            'confirm_external_writes':task.get('confirm_external_writes', False),
            'model_override':str(task.get('model') or ''), 'logical_budget':copy.deepcopy(budget),
            'tool_epoch_hash':str(getattr(epoch, 'epoch_hash', ''))}
        request_digest = contexts.save_request({'messages': messages, 'tools': tools,
            'max_output': max_output, 'action_definition':definition})
        intent = repository.admit_model_call(ordinal=meter.agent_dispatches, round_index=round_index,
            requested_model=model_name, max_output=max_output, usage_before=meter.snapshot(),
            request_digest=request_digest, request_snapshot_version=1, response_snapshot_version=1, loop_checkpoint_version=1)
        before_admission = False
        if recovery_pending:
            recovery_pending = False
            append_action_event(task, build_phase(Phase.AGENT, action=task['action'],
                roundNum=round_index + 1,
                detail='Continuing from the saved step after a temporary interruption.'))
        model_admissions[round_index] = (repository, intent)
        execution_claim.assert_current()
        return ensure_provider_stream_result(dispatch_stream(
            messages,
            on_content=lambda text: append_action_event(task, {
                'type': 'delta', 'delta': text, 'llmRound': round_index}),
            on_thinking=lambda text: append_action_event(task, {
                'type': 'thinking', 'delta': text, 'llmRound': round_index}),
            abort_check=abort.is_set,
            prefer_model=model_name,
            strict_model=bool(definition['model_override']),
            tools=tools, max_tokens=max_output, temperature=0,
            thinking_enabled=False, log_prefix='[ResearchAction]',
        ))

    def on_result(_round, message, _finish, _usage):
        if isinstance(message, Mapping) and not message.get('tool_calls'):
            terminal['content'] = str(message.get('content') or '')
        task['agentUsageV1'] = meter.snapshot()
        if _round in model_admissions:
            repository, intent = model_admissions[_round]
            from .model_response import ModelResponses
            responses = ModelResponses.open(repository.client, user_id=task['user_id'], task_id=task['task_id'])
            response_digest = responses.save_response(intent, message, _finish)
            repository.record_model_usage(intent, task['agentUsageV1'],
                usage_mapping_received=isinstance(_usage, Mapping), response_digest=response_digest)

    def on_checkpoint(chassis):
        nonlocal latest_checkpoint_ordinal
        if execution_claim is not None:
            execution_claim.assert_current()
        from .loop_checkpoint import LoopCheckpoints
        repository, intent = model_admissions[chassis['next_round'] - 1]
        checkpoints = LoopCheckpoints.open(repository.client, user_id=task['user_id'], task_id=task['task_id'])
        checkpoints.save_checkpoint(intent, {'messages': messages, 'tool_rounds': rounds,
            'usage_snapshot': meter.snapshot(), 'chassis': chassis})
        latest_checkpoint_ordinal = intent['ordinal']
        # The acknowledged journal owns completed admissions. Keep only the
        # current in-flight call in memory; recovery reads the durable checkpoint.
        del model_admissions[chassis['next_round'] - 1]

    def on_tool_round(_round, message):
        messages.append(message)

    def execute_tool(round_index, tool_call):
        if execution_claim is not None:
            execution_claim.assert_current()
        function = tool_call.get('function') or {}
        name = str(function.get('name') or '')
        raw_args = function.get('arguments') or '{}'
        call_id = str(tool_call.get('id') or '')
        args, _repair = parse_and_repair_tool_args(name, raw_args)
        args = _merge_bound_arguments(name, args, bindings)
        from lib.tasks_pkg.tool_display import tool_round_label
        round_entry = {
            'query': tool_round_label(name, args),
            'roundNum': len(rounds) + 1,
            'llmRound': round_index,
            'toolName': paper_effective_tool_name(name),
            'toolCallId': call_id,
            'toolArgs': json.dumps(args, ensure_ascii=False),
            'status': 'searching',
            'results': None,
        }
        rounds.append(round_entry)
        append_action_event(task, {'type': 'tool_start', **round_entry})
        observation_repository = None
        if task['action'] == 'experiment':
            from .action_observations import freeze_action_observation_basis
            observation_repository = freeze_action_observation_basis(task, workspace)
            observation_repository.record_intent(ordinal=round_entry['roundNum'],
                call_id=round_entry['toolCallId'], tool=round_entry['toolName'], arguments=args)
        started = time.time()
        if name in {'read_tool_artifact', 'search_tool_artifact'}:
            from .context import restore_source_reference
            from .history_context import restore_history_reference
            def load_history_checkpoint(ordinal):
                if abort.is_set():
                    raise AbortedError('research action aborted during history restoration')
                execution_claim.assert_current()
                from .loop_checkpoint import LoopCheckpoints
                checkpoints = LoopCheckpoints.open(execution_claim.repository.client,
                    user_id=task['user_id'], task_id=task['task_id'])
                if checkpoints is None:
                    raise ValueError('research history frozen basis is unavailable')
                return checkpoints.load_checkpoint(ordinal)
            restored = restore_history_reference(messages, user_id=int(task['user_id']),
                task_id=task['task_id'], artifact_ref=args.get('artifact_ref'),
                load_checkpoint=load_history_checkpoint)
            if not restored:
                restored = restore_source_reference(messages, user_id=int(task['user_id']),
                    artifact_ref=args.get('artifact_ref'), load_source=lambda: _research_context(
                        task['direction'], task['lang'], int(task['user_id']), workspace))
            if restored:
                round_entry['sourceReferenceRestored'] = True
                note = ('Research source cache was restored from its digest-checked durable original. '
                        'Previous continuation cursors were not renewed. If an old cursor is rejected, '
                        'start read_tool_artifact again at cursor 0 with the same artifact_ref and follow '
                        'the new cursors. This does not rerun the source producer or verify its scientific claims.')
                if note not in messages[0]['content']:
                    messages[0]['content'] += '\n' + note
            if execution_claim is not None:
                execution_claim.assert_current()
        result, display, _diag, _engines, _verticals = execute_paper_tool(
            name, json.dumps(args, ensure_ascii=False),
            user_question=str(task['direction'])[:300], abort=abort.is_set,
            exec_shim=shim, round_entry=round_entry,
            contract_documents_by_name=epoch.contract_documents_by_name,
        )
        elapsed = time.time() - started
        if round_entry.get('status') != 'rejected':
            round_entry['status'] = 'done'
        round_entry['results'] = display
        capture_research_result(round_entry, result)
        if observation_repository is not None:
            observation_repository.capture(ordinal=round_entry['roundNum'],
                call_id=round_entry['toolCallId'], tool=round_entry['toolName'],
                content=str(result), receipt=round_entry['_researchReceipt'])
        round_entry['_elapsed'] = f'{elapsed:.1f}s'
        visible_result = result_budget.append(
            messages, round_index=round_index, tool_name=name,
            tool_call_id=call_id, content=result, round_entry=round_entry,
            tool_arguments=args)
        append_action_event(task, {
            'type': 'tool_done',
            'roundNum': round_entry['roundNum'], 'llmRound': round_index,
            'toolName': round_entry['toolName'], 'toolCallId': call_id,
            'status': round_entry['status'], 'elapsed': round(elapsed, 1),
            'toolContent': round_entry.get('toolContent', ''),
        })
        return visible_result

    try:
        while True:
            try:
                outcome = run_guarded_paper_agent_loop(
                    context=f'Research {task["action"]} agent', usage_meter=meter,
                    abort=abort, round_tools=list(epoch.wire_schemas), dispatch=dispatch,
                    execute_tool=execute_tool, on_round_result=on_result,
                    on_tool_round=on_tool_round, on_round_end=result_budget.finish_round,
                    on_checkpoint=on_checkpoint, resume_checkpoint=resume_chassis,
                )
                break
            except StorageError as exc:
                # Only this caller's unpaid frontier can be retried. Every paid
                # admission, tool and checkpoint failure retains its original error.
                if (not before_admission or not exc.retryable
                        or exc.code not in TRANSIENT_STORAGE_CODES
                        or not latest_checkpoint_ordinal
                        or execution_claim is None or execution_claim.value['process'] is None):
                    raise
                if abort.is_set():
                    raise AbortedError('research action aborted during checkpoint recovery') from exc
                if recovery_frontier != latest_checkpoint_ordinal:
                    recovery_frontier = latest_checkpoint_ordinal
                    recovery_attempt = 0
                    append_action_event(task, build_phase(Phase.AGENT, action=task['action'],
                        detail='Waiting for storage before continuing from the saved step.'))
                recovery_error = exc
                while True:
                    material = None
                    recovery_attempt += 1
                    delay = DEFAULT_TRANSIENT_DELAYS_S[min(recovery_attempt - 1, len(DEFAULT_TRANSIENT_DELAYS_S) - 1)]
                    if type(recovery_error.retry_after_ms) is int:
                        delay = max(delay, recovery_error.retry_after_ms / 1000)
                    if task['abort_event'].wait(delay):
                        raise AbortedError('research action aborted during checkpoint recovery') from exc
                    try:
                        from lib.storage import get_storage_client
                        from .execution_owner import ActionExecutionOwners, ExecutionClaim
                        from .loop_checkpoint import LoopCheckpoints
                        client = get_storage_client(write=True)
                        owners = ActionExecutionOwners.open(client, user_id=task['user_id'], task_id=task['task_id'])
                        if owners is None:
                            raise StorageError('database_integrity', 'Research recovery binding is missing')
                        current_claim = ExecutionClaim(owners, execution_claim.value)
                        current_claim.assert_current()
                        checkpoints = LoopCheckpoints.open(client, user_id=task['user_id'], task_id=task['task_id'])
                        if checkpoints is None:
                            raise StorageError('database_integrity', 'Research recovery checkpoint binding is missing')
                        material, restored_meter = checkpoints.restore_checkpoint(
                            latest_checkpoint_ordinal, fallback_model=model_name)
                        saved_usage = restored_meter.snapshot()
                        if (material['tool_rounds'] != rounds
                                or saved_usage['agent_token_budget'] != budget['token_budget']
                                or saved_usage['agent_dispatch_budget'] != budget['dispatch_budget']):
                            raise StorageError('database_integrity', 'Research recovery differs from the live execution')
                        current_claim.assert_current()
                    except StorageError as probe_error:
                        if probe_error.retryable and probe_error.code in TRANSIENT_STORAGE_CODES:
                            recovery_error = probe_error
                            continue
                        raise exc
                    except ValueError:
                        raise exc
                    break
                # The restore port returns detached material; retain only the
                # resumed history/chassis, not a second full checkpoint copy.
                messages[:] = material['messages']
                meter = restored_meter
                execution_claim = current_claim
                resume_chassis = material['chassis']
                del material
                recovery_pending = True
                messages_prepared = True
    finally:
        task['_researchUsageSnapshot'] = meter.snapshot()
    if not outcome.completed:
        raise RuntimeError(f'research action did not complete: {outcome.exit_reason}')
    payload = extract_json(terminal['content'], repair=True)
    if not isinstance(payload, Mapping):
        raise ValueError('research action returned no valid JSON object')
    return dict(payload), _tool_receipts(rounds)


def _frozen_basis_identity(value, *, kind="protocol"):
    try:
        return str(_rb.call(
            'research_frozen_basis_identity',
            {'value': value, 'kind': kind},
            strict=True,
        ))
    except (TypeError, ValueError) as exc:
        raise ValueError(f'research_{kind}_nonportable') from exc


def _frozen_hypothesis_identity(workspace):
    return str(_rb.call(
        'research_frozen_hypothesis_identity',
        {'workspace': workspace},
        sanitize=True,
    ))


def require_experiment_decision_rule(workspace: Mapping[str, Any]) -> None:
    """Admission before effects; existing observations remain readable."""
    _rb.call(
        'research_require_experiment_decision_rule',
        {'workspace': workspace},
        sanitize=True,
    )


def run_research_action(task: dict, *, continuation=None) -> None:
    from lib.research.action_runtime import (
        _research_action_runtime,
        append_action_event,
    )
    from lib.research.workspace import load_workspace, save_workspace

    task_id = task['task_id']
    try:
        if continuation is not None:
            continuation.validate_task(task)
        _research_action_runtime.mark_running(task_id)
        append_action_event(
            task, build_phase(Phase.START, action=task['action']))
        workspace = load_workspace(
            task['direction'], task['lang'], user_id=int(task['user_id']))
        if int(workspace.get('revision') or 0) != int(task['expected_revision']):
            raise ValueError('research_workspace_stale')
        if task['action'] == 'experiment':
            if task['abort_event'].is_set():
                raise AbortedError('research action aborted before experiment admission')
            from .workspace import validate_selection_source
            validate_selection_source(workspace, user_id=int(task['user_id']))
            require_experiment_decision_rule(workspace)
            frozen_protocol=_frozen_basis_identity(workspace['protocol'])
            frozen_hypothesis=_frozen_hypothesis_identity(workspace)
            from .history import compact_observations
            _, archive_candidates = compact_observations(workspace)
            if archive_candidates and continuation is None:
                if task['abort_event'].is_set():
                    raise AbortedError('research action aborted before history preparation')
                workspace = save_workspace(task['direction'], task['lang'], workspace,
                    expected_revision=int(task['expected_revision']), user_id=int(task['user_id']))
                task['expected_revision'] = workspace['revision']
            if (len(workspace.get('runs') or []) >= MAX_RUNS
                    and all(row.get('execution_status') == 'completed' for row in workspace['runs'])):
                raise ValueError('The current completed evidence basis is fully cited; revise current claims before dispatching another experiment')
        if task['abort_event'].is_set():
            raise AbortedError('research action aborted after history preparation')
        if task['action'] in {'compile', 'publish'} and not workspace.get('source_files'):
            raise ValueError(f'action={task["action"]!r} requires manuscript source files')
        with ExitStack() as resources:
            compilation_result = None
            if task['action'] == 'compile':
                from .compilation import compile_workspace
                compilation_result = resources.enter_context(compile_workspace(
                    workspace, direction=task['direction'], lang=task['lang'],
                    owner_user_id=int(task['user_id']), task_id=task_id,
                    cancel=task['abort_event']))
                updated = copy.deepcopy(workspace)
                updated['stage'] = 'writing'
                payload = {'summary': compilation_result.projection['detail'] or 'Compiled manuscript PDF'}
                receipts, binding_problems = [], []
            else:
                if continuation is not None:
                    epoch, bindings, binding_problems = (
                        continuation.epoch, continuation.bindings, continuation.binding_problems)
                else:
                    epoch, bindings, binding_problems = build_action_tool_epoch(
                        action=task['action'], user_id=int(task['user_id']),
                        workspace=workspace,
                        confirm_external_writes=bool(task['confirm_external_writes']),
                        model=str(task.get('model') or ''),
                    )
                if task['abort_event'].is_set():
                    raise AbortedError('research action aborted before agent dispatch')
                if task['action']=='experiment' and _frozen_basis_identity(workspace.get('protocol'))!=frozen_protocol:
                    raise ValueError('research_protocol_changed_during_execution')
                if task['action']=='experiment' and _frozen_hypothesis_identity(workspace)!=frozen_hypothesis:
                    raise ValueError('research_hypothesis_changed_during_execution')
                task['toolEpochV2'] = epoch.telemetry()
                task['bindingProblems'] = binding_problems
                append_action_event(
                    task, build_phase(Phase.AGENT, action=task['action'],
                                      toolCount=len(epoch.executable_schemas)))
                if continuation is None:
                    payload, receipts = _run_agent(task, workspace, epoch, bindings)
                else:
                    payload, receipts = _run_agent(task, workspace, epoch, bindings, continuation=continuation)
                if task['abort_event'].is_set():
                    raise AbortedError('research action aborted before applying result')
                if task['action']=='experiment' and _frozen_basis_identity(workspace.get('protocol'))!=frozen_protocol:
                    raise ValueError('research_protocol_changed_during_execution')
                if task['action']=='experiment' and _frozen_hypothesis_identity(workspace)!=frozen_hypothesis:
                    raise ValueError('research_hypothesis_changed_during_execution')
                from .source_index import ReceiptSourceIndex, empty_reference, legacy_archive_replay
                source_reference = workspace.get('history', {}).get('source_index', empty_reference(0))
                lookup = None
                if task['action'] == 'experiment' and (source_reference['root'] or
                        (source_reference['version'] == 0 and workspace.get('history', {}).get('head'))):
                    from .workspace import _storage
                    from .persistence import research_direction_hash
                    from .history import ResearchHistoryRepository
                    arguments = {'user_id': int(task['user_id']),
                                 'paper_hash': research_direction_hash(task['direction']), 'lang': task['lang']}
                    if source_reference['version'] == 1:
                        source_index = ReceiptSourceIndex(_storage(), **arguments)
                        lookup = lambda rows: source_index.replay(source_reference, rows)
                    else:
                        from .receipt_pages import receipt_reader
                        archive = ResearchHistoryRepository(_storage(), **arguments)
                        complete_reader = receipt_reader(_storage(), **arguments)
                        lookup = lambda rows: legacy_archive_replay(archive, workspace['history'], rows,
                                                                   receipt_reader=complete_reader)
                def pending_reader(run):
                    from .workspace import _storage
                    from .receipt_pages import ReceiptPages
                    from .persistence import research_direction_hash
                    return ReceiptPages(_storage(), user_id=int(task['user_id']),
                        paper_hash=research_direction_hash(task['direction']), lang=task['lang'],
                        run_id=run['id'], hypothesis_digest=run['hypothesis_digest'],
                        protocol_digest=run['protocol_digest']).open_receipts(run['receipt_history'])
                def pending_progress(run):
                    from .workspace import _storage
                    from .progress_checkpoint import ProgressCheckpointRepository
                    from .persistence import research_direction_hash
                    repository = ProgressCheckpointRepository(_storage(), user_id=int(task['user_id']),
                        paper_hash=research_direction_hash(task['direction']),lang=task['lang'],run=run)
                    return repository, repository.read(run)
                updated = apply_action_result(
                    action=task['action'], workspace=workspace, payload=payload,
                    receipts=receipts, task_id=task_id, bindings=bindings, consumed_source_lookup=lookup,
                    pending_receipt_reader=pending_reader if task['action'] == 'experiment' else None,
                    pending_progress_reader=pending_progress if task['action'] == 'experiment' else None)
            if task['abort_event'].is_set():
                raise AbortedError('research action aborted before saving workspace')
            if task['action']=='experiment' and _frozen_basis_identity(updated.get('protocol'))!=frozen_protocol:
                raise ValueError('research_protocol_changed_before_commit')
            if task['action']=='experiment' and _frozen_hypothesis_identity(updated)!=frozen_hypothesis:
                raise ValueError('research_hypothesis_changed_before_commit')
            success_settlement = None
            completed_run = next((run for run in updated.get('runs', [])
                if task['action'] == 'experiment' and run.get('task_id') == task_id
                and run.get('execution_status') == 'completed'
                and run.get('receipt_history', {}).get('head')), None)
            if completed_run is not None:
                from .receipt_settlement import prepare_success_settlement
                from .workspace import _storage
                from .persistence import research_direction_hash
                success_settlement = prepare_success_settlement(_storage(), updated, workspace,
                    user_id=int(task['user_id']), paper_hash=research_direction_hash(task['direction']),
                    lang=task['lang'], run_id=completed_run['id'], revision=int(task['expected_revision']))
            failure_settlement = None
            failed_run = next((run for run in updated.get('runs', [])
                if task['action'] == 'experiment' and run.get('task_id') == task_id
                and run.get('execution_status') == 'failed'
                and run.get('receipt_history', {}).get('head')), None)
            if failed_run is not None:
                from .receipt_settlement import prepare_failure_settlement
                from .workspace import _storage
                from .persistence import research_direction_hash
                failure_settlement = prepare_failure_settlement(_storage(), updated, workspace,
                    user_id=int(task['user_id']), paper_hash=research_direction_hash(task['direction']),
                    lang=task['lang'], run_id=failed_run['id'], revision=int(task['expected_revision']))
            saved = save_workspace(
                task['direction'], task['lang'], updated,
                expected_revision=int(task['expected_revision']),
                user_id=int(task['user_id']), compilation_result=compilation_result,
                failure_settlement=failure_settlement, success_settlement=success_settlement,
                paginate_pending_run_id=next((run['id'] for run in updated.get('runs', [])
                    if task['action'] == 'experiment' and run.get('task_id') == task_id
                    and run.get('execution_status') in {'planned', 'queued', 'running'}), None),
            )
            task['_committedWorkspaceRevision'] = saved['revision']
        result = {
            'action': task['action'], 'summary': str(payload.get('summary') or ''),
            'workspace': saved, 'readiness': readiness(saved),
            'tool_receipts': receipts, 'binding_problems': binding_problems,
            **({'usage_snapshot': copy.deepcopy(task['_researchUsageSnapshot'])}
               if '_researchUsageSnapshot' in task else {}),
        }
        append_action_event(task, {
            'type': 'final', 'action': task['action'],
            'revision': saved['revision'], 'readiness': result['readiness']})
        _research_action_runtime.finish(task_id, result=result)
    except AbortedError:
        logger.info('[ResearchAction] task %s aborted by owner', task_id)
        _research_action_runtime.abort(task_id)
        _research_action_runtime.finish(
            task_id, terminal_event_fields={
                'type': 'aborted', 'action': task.get('action', ''),
            })
    except Exception as exc:
        logger.error('[ResearchAction] task %s failed: %s',
                     task_id, exc, exc_info=True)
        _research_action_runtime.finish(
            task_id, error=exc, error_context='research:action')


def start_research_action(
    direction: str,
    *,
    action: str,
    expected_revision: int,
    lang: str = 'en',
    confirm_external_writes: bool = False,
    model: str = '',
    conv_id: str = '',
    logical_budget: dict | None = None,
    user_id: int,
) -> dict[str, Any]:
    """Validate, create, and spawn one explicit research action."""
    del conv_id
    from lib.research.action_runtime import (
        _production,
        _research_action_runtime,
    )

    owner = require_user_id(user_id, context='research action owner')
    clean_direction = str(direction or '').strip()[:2_000]
    clean_action = str(action or '').strip().lower()
    if not clean_direction:
        raise BadRequest('direction is required', field='direction')
    if clean_action not in ACTIONS:
        raise BadRequest(f'action must be one of {sorted(ACTIONS)}', field='action')
    if (isinstance(expected_revision, bool)
            or not isinstance(expected_revision, int)
            or expected_revision < 0):
        raise BadRequest('expected_revision must be a non-negative integer', field='expected_revision')
    if clean_action in WRITE_ACTIONS and confirm_external_writes is not True:
        raise BadRequest(
            f'action={clean_action!r} requires confirm_external_writes=true',
            field='confirm_external_writes')
    from .action_budget import normalize_action_logical_budget
    budget = normalize_action_logical_budget(logical_budget)
    _production.cleanup_stale()
    from .persistence import research_direction_hash
    requested_model = str(model or '')[:240]
    key = (owner, research_direction_hash(clean_direction), 'zh' if lang == 'zh' else 'en',
           clean_action, expected_revision, requested_model if clean_action != 'compile' else '',
           tuple(sorted(budget.items())) if clean_action != 'compile' else ())
    existing = _production.index_get(key)
    if existing:
        return {'task_id': existing, 'deduped': True}
    from .workspace import load_workspace
    workspace = load_workspace(clean_direction, 'zh' if lang == 'zh' else 'en', user_id=owner)
    if workspace['revision'] != expected_revision:
        raise LifecycleConflict(
            'research_workspace_stale',
            f'The saved research workspace is at revision {workspace["revision"]}, '
            f'not expected_revision {expected_revision}; reload it and retry.')
    if clean_action == 'experiment':
        from .workspace import validate_selection_source
        validate_selection_source(workspace, user_id=owner)
        require_experiment_decision_rule(workspace)
    task_id = _production.new_task_id()
    task, existing = _production.claim_task(key, task_id, user_id=owner,
        meta={'direction': clean_direction, 'action': clean_action,
              'lang': 'zh' if lang == 'zh' else 'en'}, fields={
        'direction': clean_direction,
        'lang': 'zh' if lang == 'zh' else 'en',
        'action': clean_action,
        'expected_revision': expected_revision,
        'confirm_external_writes': bool(confirm_external_writes),
        'model': requested_model,
        'logical_budget': budget,
        'tool_rounds': [],
    })
    if existing:
        return {'task_id': existing, 'deduped': True}
    audit_log(
        'research_action_start', task_id=task_id, action=clean_action,
        user_id=owner, revision=expected_revision,
        confirmed=bool(confirm_external_writes))
    try:
        _research_action_runtime.spawn(task_id, run_research_action, task)
    except Exception as exc:
        _research_action_runtime.finish(
            task_id, error=exc, error_context='research:action:start')
        raise
    return {'task_id': task_id, 'deduped': False}


__all__ = [
    'ACTIONS', 'WRITE_ACTIONS', 'apply_action_result',
    'build_action_tool_epoch', 'run_research_action',
    'start_research_action',
]
