"""One live consumption account for an invocation tree, with optional caps (Rust-backed).

All consumption accounting, allowance/continuity snapshots, model/tool admission,
restoration/observer validation, limit narrowing, and deadline bounds execute
exclusively in pure-Rust `tofu-agent-core`.
"""

from __future__ import annotations

import threading
import time
import weakref

from lib.agent_core.terminal_delivery import TERMINAL_STATUSES
from lib.cost import observed_usage_totals
from lib.llm.llm_errors import AbortedError
from lib.log import get_logger

logger = get_logger(__name__)


def tokens(usage: dict | None) -> int:
    return observed_usage_totals(usage)[0]


_LIVE_ACCOUNTS: weakref.WeakSet[ExecutionBudget] = weakref.WeakSet()
_LIVE_ACCOUNTS_LOCK = threading.Lock()


def model_lease_open(root_task_id: str, ordinal: int) -> bool:
    """Whether this process still holds the exact model lease."""
    with _LIVE_ACCOUNTS_LOCK:
        accounts = [a for a in _LIVE_ACCOUNTS if a.root_id == root_task_id]
    for account in accounts:
        with account._lock:
            if ordinal in account._model_leases:
                return True
    return False


class ExecutionBudget:
    @staticmethod
    def _bridge():
        try:
            from lib.agent_core import _rust_bridge
        except ModuleNotFoundError:
            from pathlib import Path
            import sys
            root = str(Path.cwd())
            if root not in sys.path:
                sys.path.insert(0, root)
            from lib.agent_core import _rust_bridge
        return _rust_bridge

    def _call(self, op: str, payload: dict, *, sanitize: bool = False):
        try:
            return self._bridge().call(op, payload, sanitize=sanitize)
        except Exception as exc:
            if type(exc).__name__ == 'ModelBudgetExceeded':
                raise ModelBudgetExceeded(getattr(exc, 'reason', str(exc))) from None
            raise

    def __init__(self, root: dict):
        limits = (root.get('config') or {}).get('executionLimits')
        from lib.agent_core.execution_limits import validate_execution_limits
        validate_execution_limits(limits)
        self.limits = (
            dict(limits) if limits is not None else {'max_tokens': None, 'max_tool_calls': None, 'deadline': None}
        )
        self.root_id = root['id']
        self._lock = threading.RLock()
        self._condition = threading.Condition(self._lock)
        self._active = {root['id']: root}
        self._attachment_parents: dict[str, str] = {}
        self._settled_tokens = tokens(root.get('_swarmChildUsage'))
        self._tool_calls = int(root.get('_executionToolsAdmitted') or 0)
        self._control_tool_calls = {root['id']: self._tool_calls}
        self._model_leases: dict[int, dict] = {}
        self._model_ordinal = 0
        self._actor_model_ordinals = {root['id']: 0}
        self._actor_tool_ordinals = {root['id']: 0}
        self._model_account_restored = False
        self._restored_descendant_tokens = 0
        self._invoice_prefix_restored: tuple[int, int] | None = None
        self._model_tokens = {root['id']: tokens(root.get('usage'))}
        self._unknown_usage = root.get('_executionActualsComplete') is False
        policy = root.get('_unknownUsagePolicy') or (root.get('config') or {}).get('_unknownUsagePolicy')
        self._unknown_usage_policy = policy if policy in ('continue', 'fence') else 'fence'
        self._model_attempt_observer = root.get('_executionModelAttemptObserver')
        self._model_dispatch_authority = root.get('_executionModelDispatchAuthority')
        if self._model_dispatch_authority is not None and not callable(self._model_dispatch_authority):
            raise TypeError('model dispatch authority must be callable')
        self._child_observer = root.get('_executionChildObserver')
        self._child_ordinal = 0
        self._child_records: dict[str, tuple[int, str]] = {}
        self._tool_observer = root.get('_executionToolObserver')
        self._tool_ordinal = 0
        self._tool_attempts: dict[int, dict] = {}
        self._unwritten_tool_completions: dict[int, dict] = {}
        self._observe_repeatable_tools = True
        self._repeatable_tool_admission = None
        self._tool_reservation_observer = None
        self._tool_reservation_ordinal = 0
        self._tool_account_restored = False
        self._model_allowance_provider = None
        self._replayed_account: dict | None = None
        self._replayed_actor_frontier = None
        self._pending_actor_prefixes: dict | None = None
        self._rebound_actor_sources = None
        self._account_frontier_observer = None
        self._actor_rebind_observer = None
        self._actor_rebind_bytes: int | None = None
        self._account_frontier_version = 0
        self._account_frontier_failed = False
        self._account_frontier_publishing = False
        live, live_lock = globals().get('_LIVE_ACCOUNTS'), globals().get('_LIVE_ACCOUNTS_LOCK')
        if live is not None and live_lock is not None:
            with live_lock:
                live.add(self)

    def _rust_state(self) -> dict:
        usage_t, act_c, ckpt_c, statuses, aborted, uids, lims = {}, {}, {}, {}, {}, {}, {}
        for tid, t in self._active.items():
            usage_t[tid] = tokens(t.get('usage'))
            act_c[tid] = t.get('_executionActualsComplete') is not False
            ckpt_c[tid] = t.get('_checkpointUsageComplete') is not False
            statuses[tid] = str(t.get('status') or '')
            ev = t.get('abort_event')
            aborted[tid] = bool(t.get('aborted') or (ev and ev.is_set()))
            uid = t.get('_userId')
            uids[tid] = uid if type(uid) is int else None
            tlim = (t.get('config') or {}).get('executionLimits')
            if isinstance(tlim, dict):
                lims[tid] = tlim
        return {
            'root_id': self.root_id, 'limits': self.limits,
            'settled_tokens': self._settled_tokens, 'tool_calls': self._tool_calls,
            'model_ordinal': self._model_ordinal, 'tool_ordinal': self._tool_ordinal,
            'child_ordinal': self._child_ordinal, 'tool_reservation_ordinal': self._tool_reservation_ordinal,
            'restored_descendant_tokens': self._restored_descendant_tokens,
            'unknown_usage': self._unknown_usage, 'unknown_usage_policy': self._unknown_usage_policy,
            'model_account_restored': self._model_account_restored,
            'tool_account_restored': self._tool_account_restored,
            'has_replayed_account': self._replayed_account is not None,
            'has_replayed_actor_frontier': self._replayed_actor_frontier is not None,
            'has_pending_actor_prefixes': bool(self._pending_actor_prefixes),
            'has_account_frontier_observer': self._account_frontier_observer is not None,
            'has_actor_rebind_observer': self._actor_rebind_observer is not None,
            'has_model_allowance_provider': self._model_allowance_provider is not None,
            'has_tool_observer': callable(self._tool_observer),
            'account_frontier_failed': self._account_frontier_failed,
            'account_frontier_publishing': self._account_frontier_publishing,
            'active_ids': list(self._active.keys()), 'active_usage_tokens': usage_t,
            'active_actuals_complete': act_c, 'active_checkpoint_complete': ckpt_c,
            'active_statuses': statuses, 'active_aborted': aborted,
            'active_user_ids': uids, 'active_limits': lims,
            'attachment_parents': self._attachment_parents, 'model_tokens': self._model_tokens,
            'control_tool_calls': self._control_tool_calls,
            'actor_model_ordinals': self._actor_model_ordinals,
            'actor_tool_ordinals': self._actor_tool_ordinals,
            'model_leases': [
                {'ordinal': o, 'task_id': r['task']['id'], 'reserved': r['reserved'], 'dispatched': bool(r['dispatched'])}
                for o, r in self._model_leases.items()
            ],
            'tool_attempts_count': len(self._tool_attempts),
            'tool_attempt_control_ids': [str(v.get('control_task_id', v['task_id'])) for v in self._tool_attempts.values()],
        }

    def bind_account_frontier_observer(self, observer, *, actor_rebind_observer=None, actor_rebind_bytes=None):
        with self._lock:
            self._call(
                'budget_validate_bind_frontier_observer',
                {
                    'budget': self._rust_state(),
                    'observer_callable': callable(observer),
                    'has_rebind_observer': actor_rebind_observer is not None,
                    'rebind_observer_callable': callable(actor_rebind_observer),
                    'rebind_bytes': actor_rebind_bytes,
                },
                sanitize=True,
            )
            self._account_frontier_observer = observer
            self._actor_rebind_observer = actor_rebind_observer
            self._actor_rebind_bytes = actor_rebind_bytes
            self._publish_account_frontier('bound')

    def _publish_account_frontier(self, reason, *, actor_rebinding=None):
        if self._account_frontier_observer is None:
            return
        if self._account_frontier_failed or self._account_frontier_publishing:
            raise ValueError('Execution account frontier durability is unavailable')
        from lib.agent_core.account_frontier import capture_frontier
        self._account_frontier_version += 1
        try:
            frontier = capture_frontier(
                self, version=self._account_frontier_version, reason=reason, actor_rebinding=actor_rebinding,
            )
            self._account_frontier_publishing = True
            self._account_frontier_observer(frontier)
        except BaseException:
            self._account_frontier_failed = True
            self._mark_observation_incomplete()
            raise
        finally:
            self._account_frontier_publishing = False

    def capture_replay_snapshot(self, task: dict, *, owner: int) -> dict:
        with self._lock:
            root = self._active.get(self.root_id)
            if (
                task.get('_executionBudget') is not self
                or not isinstance(root, dict)
                or type(owner) is not int or owner < 1
                or any(type(v.get('_userId')) is not int or v['_userId'] != owner for v in (task, root))
            ):
                raise ValueError('Execution budget snapshot requires its owned account')
            return self._call(
                'budget_build_replay_snapshot',
                {'budget': self._rust_state(), 'owner': owner, 'participant_known': task.get('_executionActualsComplete') is not False},
            )

    def restore_replay_snapshot(self, task: dict, snapshot: dict, *, owner: int) -> None:
        with self._lock:
            displayed, known = observed_usage_totals(task.get('usage'))
            is_owned = (
                task.get('id') == self.root_id
                and self._active.get(self.root_id) is task
                and task.get('_executionBudget') is self
                and self.authorizes_model_owner(task, owner)
            )
            res = self._call(
                'budget_validate_restore_replay_snapshot',
                {
                    'budget': self._rust_state(),
                    'snapshot': snapshot,
                    'existing_replayed': self._replayed_account,
                    'owner': owner if type(owner) is int and owner > 0 else None,
                    'is_owned_root': is_owned,
                    'displayed': displayed,
                    'known': known,
                    'usage_matches_ckpt': task.get('usage') == task.get('_checkpointUsage'),
                },
                sanitize=True,
            )
            if not res['already_restored']:
                self._apply_spent_prefix(res, res['snapshot'])

    def _apply_spent_prefix(self, res: dict, frozen_snapshot: dict) -> None:
        self._model_tokens[self.root_id] = int(res['root_model_tokens'])
        self._restored_descendant_tokens = int(res['restored_descendant_tokens'])
        self._tool_calls = int(res['tool_calls'])
        self._control_tool_calls[self.root_id] = int(res['tool_calls'])
        self._model_ordinal = int(res['model_ordinal'])
        self._tool_ordinal = int(res['tool_ordinal'])
        self._model_account_restored = True
        self._replayed_account = frozen_snapshot

    def _restore_spent_prefix(self, task, snapshot):
        from copy import deepcopy
        displayed, known = observed_usage_totals(task.get('usage'))
        res = self._call(
            'budget_validate_restore_spent_prefix',
            {
                'budget': self._rust_state(),
                'snapshot': snapshot,
                'existing_replayed': self._replayed_account,
                'displayed': displayed,
                'known': known,
                'usage_matches_ckpt': task.get('usage') == task.get('_checkpointUsage'),
            },
            sanitize=True,
        )
        if not res['already_restored']:
            self._apply_spent_prefix(res, deepcopy(snapshot))

    def restore_pending_frontier(self, task, frontier, *, owner):
        from lib.agent_core.account_recovery import restore_pending_frontier
        restore_pending_frontier(self, task, frontier, owner=owner)

    def rebind_actor_prefix(self, task, *, source_task_id, owner):
        from lib.agent_core.account_recovery import rebind_actor_prefix
        rebind_actor_prefix(self, task, source_task_id=source_task_id, owner=owner)

    def validate_actor_recipients(self, bindings, *, owner, expected_observer):
        from lib.agent_core.account_recovery_batch import validate_actor_recipients
        validate_actor_recipients(self, bindings, owner=owner, expected_observer=expected_observer)

    def rebind_all_actor_prefixes(self, bindings, *, owner, expected_observer=None):
        from lib.agent_core.account_recovery_batch import rebind_all_actor_prefixes
        rebind_all_actor_prefixes(self, bindings, owner=owner, expected_observer=expected_observer)

    def verify_recovered_actor_account(self, state, *, owner, task, counter_policy):
        self._call('frontier_validate_shared_account', {'value': state}, sanitize=True)
        with self._lock:
            original = self.recovered_actor_prefix_tokens(task, owner=owner)
            if original is None or state != self.capture_actor_account(owner=owner, task=task, counter_policy=counter_policy):
                raise ValueError('Recovered actor checkpoint differs from its acknowledged account')

    def recovered_actor_source(self, task, *, owner):
        with self._lock:
            if self.recovered_actor_prefix_tokens(task, owner=owner) is None:
                raise ValueError('Recovered actor has no acknowledged account source')
            sources = self._rebound_actor_sources
            frontier = self._replayed_actor_frontier
            if not isinstance(sources, dict) or not isinstance(frontier, dict):
                raise ValueError('Recovered actor has no acknowledged account source')
            return {
                'task_id': sources[task['id']],
                'parent_task_id': frontier['snapshot']['root_task_id'],
            }

    def verify_recovered_actor_pending_tools(self, state, *, owner, task, source_task_id, count, counter_policy):
        from lib.agent_core.account_recovery import pending_actor_tools
        self._call('frontier_validate_shared_account', {'value': state}, sanitize=True)
        with self._lock:
            return pending_actor_tools(
                self, state, task=task, owner=owner, source_task_id=source_task_id,
                count=count, counter_policy=counter_policy,
            )

    def reconcile_recovered_actor_tools(self, state, *, owner, task, source_task_id, count):
        from lib.agent_core.account_recovery import reconcile_actor_tools
        self._call('frontier_validate_shared_account', {'value': state}, sanitize=True)
        with self._lock:
            reconcile_actor_tools(self, state, task=task, owner=owner, source_task_id=source_task_id, count=count)

    def refuse_recovered_actor_tools(self, *, owner, task):
        with self._lock:
            if self.recovered_actor_prefix_tokens(task, owner=owner) is None:
                raise ValueError('Pending actor refusal requires an acknowledged source')
            self._mark_observation_incomplete(task)
            self._account_frontier_failed = True

    def narrow_limits(self, limits):
        from lib.agent_core.execution_limits import validate_execution_limits
        validate_execution_limits(limits)
        with self._lock:
            self._call('budget_validate_narrow_limits_pristine', {'budget': self._rust_state()})
            self.limits = self._call('limits_narrow', {'current': self.limits, 'incoming': limits})

    def bind_model_attempt_observer(
        self, observer, *, child_observer=None, tool_observer=None,
        tool_reservation_observer=None, model_allowance_provider=None,
        observe_repeatable_tools=True, repeatable_tool_admission=None,
    ):
        with self._lock:
            self._call(
                'budget_validate_bind_attempt_observer',
                {
                    'budget': self._rust_state(),
                    'observer_callable': callable(observer),
                    'observe_repeatable_tools': observe_repeatable_tools,
                    'has_repeatable_admission': repeatable_tool_admission is not None,
                    'repeatable_admission_callable': callable(repeatable_tool_admission),
                    'has_existing_attempt_observer': self._model_attempt_observer is not None,
                    'has_child_observer': child_observer is not None,
                    'child_observer_callable': callable(child_observer),
                    'has_existing_child_observer': self._child_observer is not None,
                    'has_tool_observer': tool_observer is not None,
                    'tool_observer_callable': callable(tool_observer),
                    'has_tool_res_observer': tool_reservation_observer is not None,
                    'tool_res_observer_callable': callable(tool_reservation_observer),
                    'has_existing_tool_res_observer': self._tool_reservation_observer is not None,
                    'has_allowance_provider': model_allowance_provider is not None,
                    'allowance_provider_callable': callable(model_allowance_provider),
                },
                sanitize=True,
            )
            self._model_attempt_observer = observer
            if child_observer is not None:
                self._child_observer = child_observer
            if tool_observer is not None:
                self._tool_observer = tool_observer
                self._observe_repeatable_tools = observe_repeatable_tools
                self._repeatable_tool_admission = repeatable_tool_admission
            self._tool_reservation_observer = tool_reservation_observer
            self._model_allowance_provider = model_allowance_provider

    def restore_model_account(self, *, root_task_id, consumed_tokens, last_attempt_ordinal, usage_complete):
        with self._lock:
            res = self._call(
                'budget_validate_restore_model_account',
                {
                    'budget': self._rust_state(),
                    'root_task_id': root_task_id if isinstance(root_task_id, str) else '\x00',
                    'consumed_tokens': consumed_tokens,
                    'last_attempt_ordinal': last_attempt_ordinal,
                    'usage_complete': usage_complete,
                },
                sanitize=True,
            )
            self._model_tokens[self.root_id] = int(res['consumed_tokens'])
            self._model_ordinal = int(res['last_attempt_ordinal'])
            self._unknown_usage = not res['usage_complete']
            self._model_account_restored = True
            if not res['usage_complete']:
                self._mark_observation_incomplete(self._active[self.root_id])

    def restore_tool_account(self, *, root_task_id, last_tool_ordinal, last_reservation_ordinal):
        with self._lock:
            res = self._call(
                'budget_validate_restore_tool_account',
                {
                    'budget': self._rust_state(),
                    'root_task_id': root_task_id if isinstance(root_task_id, str) else '\x00',
                    'last_tool_ordinal': last_tool_ordinal,
                    'last_reservation_ordinal': last_reservation_ordinal,
                    'has_tool_res_observer': self._tool_reservation_observer is not None,
                },
                sanitize=True,
            )
            self._tool_ordinal = int(res['last_tool_ordinal'])
            self._tool_reservation_ordinal = int(res['last_reservation_ordinal'])
            self._tool_account_restored = True

    def capture_shared_account(self, *, owner: int, task: dict, counter_policy: dict) -> dict:
        with self._lock:
            if (
                task.get('id') != self.root_id or not self.authorizes_model_owner(task, owner)
                or set(self._active) != {self.root_id} or self._model_leases or self._tool_attempts
            ):
                raise ValueError('shared account checkpoint requires a quiescent owned root')
            return self._call(
                'budget_build_shared_account',
                {'budget': self._rust_state(), 'owner': owner, 'task_usage_tokens': tokens(task.get('usage')), 'counter_policy': dict(counter_policy)},
            )

    def capture_actor_account(self, *, owner: int, task: dict, counter_policy: dict) -> dict:
        with self._lock:
            root = self._active.get(self.root_id)
            if (
                task.get('id') == self.root_id or not isinstance(root, dict)
                or task.get('_executionBudget') is not self or self._active.get(task.get('id')) is not task
                or not self.authorizes_model_owner(task, owner) or not self._is_live_descendant(task, root)
                or not self.participant_actuals_complete(task)
            ):
                raise ValueError('actor checkpoint requires an owned settled participant')
            return self._call(
                'budget_build_actor_account',
                {'budget': self._rust_state(), 'owner': owner, 'actor_task_id': task['id'],
                 'caller_usage_tokens': tokens(task.get('usage')), 'counter_policy': dict(counter_policy)},
            )

    def validate_pending_tool_checkpoint(self, snapshot: dict, *, owner: int, task: dict) -> None:
        with self._lock:
            capture = self.capture_actor_account if 'actor_task_id' in snapshot else self.capture_shared_account
            if callable(self._tool_observer) or capture(owner=owner, task=task, counter_policy=snapshot['counter_policy']) != snapshot:
                raise ValueError('pending tools require the exact unobserved quiescent account')

    def reconcile_pending_tools(self, snapshot: dict, *, owner: int, task: dict, count: int) -> None:
        with self._lock:
            self.validate_pending_tool_checkpoint(snapshot, owner=owner, task=task)
            if type(count) is not int or count <= 0 or not self._model_account_restored:
                raise ValueError('tool reconciliation requires the exact restored quiescent account')
            cap = self.limits['max_tool_calls']
            if cap is not None and snapshot['tool_calls'] + count > cap:
                raise ValueError('reconciled tools exceed the original tool budget')
            self._tool_calls += count
            self._control_tool_calls[self.root_id] += count
            task['_executionToolsAdmitted'] = self._control_tool_calls[self.root_id]

    def refuse_pending_tool_recovery(self, snapshot: dict, *, owner: int, task: dict) -> None:
        with self._lock:
            self.validate_pending_tool_checkpoint(snapshot, owner=owner, task=task)
            if not self._model_account_restored:
                raise ValueError('pending tool refusal requires the restored account')
            self._mark_observation_incomplete(task)

    def restore_completed_invoice_consumption(self, task: dict, *, root_tokens: int, total_tokens: int) -> None:
        with self._lock:
            observed, complete = observed_usage_totals(task.get('_checkpointUsage'))
            is_owned = (
                self._active.get(self.root_id) is task
                and task.get('_executionBudget') is self
                and self.authorizes_model_owner(task, task.get('_userId'))
            )
            res = self._call(
                'budget_validate_restore_invoice',
                {
                    'budget': self._rust_state(),
                    'root_tokens': root_tokens,
                    'total_tokens': total_tokens,
                    'is_owned_root': is_owned,
                    'usage_matches_ckpt': task.get('usage') == task.get('_checkpointUsage'),
                    'observed': observed,
                    'complete': complete,
                    'existing_invoice': list(self._invoice_prefix_restored) if self._invoice_prefix_restored is not None else None,
                },
                sanitize=True,
            )
            if not res['already_restored']:
                self._model_tokens[self.root_id] = int(res['root_model_tokens'])
                self._restored_descendant_tokens = int(res['restored_descendant_tokens'])
                self._model_account_restored = True
                self._invoice_prefix_restored = (root_tokens, total_tokens)

    def validate_restored_shared_account(self, *, owner: int, task: dict, snapshot: dict) -> None:
        with self._lock:
            if (
                not self._model_account_restored or self._active.get(self.root_id) is not task
                or self.capture_shared_account(owner=owner, task=task, counter_policy=snapshot['counter_policy']) != snapshot
            ):
                raise ValueError('retained fees require the exact restored shared account')

    def restore_shared_account(self, snapshot: dict, *, owner: int, task: dict, counter_policy: dict) -> None:
        with self._lock:
            display_tokens, display_complete = observed_usage_totals(task.get('usage'))
            ckpt = task.get('_checkpointUsage')
            res = self._call(
                'budget_validate_restore_shared_account',
                {
                    'budget': self._rust_state(),
                    'snapshot': snapshot,
                    'owner': owner if type(owner) is int and owner > 0 else None,
                    'is_owned_root': task.get('id') == self.root_id and self.authorizes_model_owner(task, owner),
                    'counter_policy': counter_policy,
                    'display_tokens': display_tokens,
                    'display_complete': display_complete,
                    'has_checkpoint_usage': ckpt is not None,
                    'checkpoint_usage_is_dict': isinstance(ckpt, dict),
                    'usage_matches_ckpt': task.get('usage') == ckpt,
                },
                sanitize=True,
            )
            self._model_tokens[self.root_id] = int(res['root_model_tokens'])
            self._restored_descendant_tokens = int(res['restored_descendant_tokens'])
            self._model_ordinal = int(res['model_ordinal'])
            self._tool_calls = int(res['tool_calls'])
            self._control_tool_calls[self.root_id] = int(res['control_tool_calls'])
            self._tool_ordinal = int(res['tool_ordinal'])
            self._unknown_usage = bool(res['unknown_usage'])
            self._model_account_restored = True
            if self._unknown_usage:
                self._mark_observation_incomplete(self._active[self.root_id])

    def _observe_model_attempt(self, ordinal, row, phase, reported_tokens, usage_complete):
        if callable(self._model_attempt_observer):
            self._model_attempt_observer({
                'root_task_id': self.root_id, 'attempt_ordinal': ordinal, 'attempt_task_id': row['task']['id'],
                'reserved_tokens': row['reserved'], 'phase': phase, 'reported_tokens': reported_tokens,
                'usage_complete': usage_complete, 'account_observed_tokens': self.consumption()[0],
            })

    def _observe_child(self, ordinal, parent_id, child_id, phase):
        if callable(self._child_observer):
            self._child_observer({
                'root_task_id': self.root_id, 'child_ordinal': ordinal, 'parent_task_id': parent_id,
                'child_task_id': child_id, 'phase': phase,
                'pending_model_requests': sum(row['task']['id'] == child_id for row in self._model_leases.values()),
                'pending_tool_attempts': sum(v.get('control_task_id', v['task_id']) == child_id for v in self._tool_attempts.values()),
            })

    def _validate_child_parent(self, parent_id):
        self._call('budget_validate_child_parent', {'budget': self._rust_state(), 'parent_id': parent_id, 'now_s': time.time()})

    def _mark_observation_incomplete(self, task=None):
        self._unknown_usage = True
        if task is not None:
            task['_executionActualsComplete'] = False
        if self.root_id in self._active:
            self._active[self.root_id]['_executionActualsComplete'] = False

    def attach(self, child: dict, *, parent_task_id=None) -> None:
        with self._lock:
            if self._replayed_actor_frontier is not None and child['id'] in self._replayed_actor_frontier['actors']:
                raise ValueError('Recovered actors require fresh recipient identities')
            if child['id'] in self._active:
                raise ValueError('execution budget identity already active')
            parent_id = parent_task_id or self.root_id
            if (self._active.get(parent_id) or {}).get('status') in TERMINAL_STATUSES:
                raise ModelBudgetExceeded('execution_owner_cancelled')
            if callable(self._child_observer):
                self._validate_child_parent(parent_id)
            self._child_ordinal += 1
            ordinal = self._child_ordinal
            try:
                self._observe_child(ordinal, parent_id, child['id'], 'attach_intent')
                if callable(self._child_observer):
                    self._validate_child_parent(parent_id)
            except BaseException:
                try:
                    self._observe_child(ordinal, parent_id, child['id'], 'attachment_voided')
                except Exception:
                    self._mark_observation_incomplete()
                raise
            cid = child['id']
            self._active[cid] = child
            self._attachment_parents[cid] = parent_id
            self._model_tokens[cid] = tokens(child.get('usage'))
            self._actor_model_ordinals[cid] = 0
            self._actor_tool_ordinals[cid] = 0
            admitted = int(child.get('_executionToolsAdmitted') or 0)
            self._control_tool_calls[cid] = admitted
            if callable(self._child_observer):
                self._child_records[cid] = (ordinal, parent_id)
            self._tool_calls += admitted
            if child.get('_executionActualsComplete') is False:
                self._unknown_usage = True
            self._publish_account_frontier('attached')

    def records_membership(self) -> bool:
        with self._lock:
            return callable(self._child_observer) or self._account_frontier_observer is not None

    def close(self, child: dict) -> None:
        with self._lock:
            cid = child['id']
            if cid == self.root_id and self._unwritten_tool_completions:
                if not self._retry_tool_completions(required=False):
                    logger.warning('[ExecutionBudget] root=%s settled with %d tool completion(s) not durably recorded',
                                   self.root_id, len(self._unwritten_tool_completions))
            value = self._active.pop(cid, None)
            if value is not None:
                if self._rebound_actor_sources is not None:
                    self._rebound_actor_sources.pop(cid, None)
                self._attachment_parents.pop(cid, None)
                self._actor_model_ordinals.pop(cid, None)
                self._actor_tool_ordinals.pop(cid, None)
                self._control_tool_calls.pop(cid, None)
                self._settled_tokens += max(tokens(value.get('usage')), self._model_tokens.pop(cid, 0))
                record = self._child_records.pop(cid, None)
                if record:
                    try:
                        self._observe_child(record[0], record[1], cid, 'detached')
                    except Exception:
                        self._mark_observation_incomplete(child)
                try:
                    self._publish_account_frontier('detached')
                except Exception:
                    self._mark_observation_incomplete(child)
            self._condition.notify_all()

    def participant_actuals_complete(self, task: dict) -> bool:
        with self._lock:
            tid = task.get('id')
            return (
                self._active.get(tid) is task and task.get('_executionActualsComplete') is not False
                and not any(r['task'] is task for r in self._model_leases.values())
                and not any(r.get('control_task_id', r['task_id']) == tid for r in self._tool_attempts.values())
            )

    def child_invoice_projection(self, parent: dict, child: dict):
        from contextlib import contextmanager as _cm
        @_cm
        def _scope():
            with self._lock:
                if parent.get('_executionBudget') is not self or child.get('_executionBudget') is not self:
                    raise ValueError('native child invoice account differs')
                yield
        return _scope()

    def _is_live_descendant(self, child: dict, root: dict) -> bool:
        if root.get('id') == self.root_id:
            return bool(self._call('budget_is_live_descendant', {'budget': self._rust_state(), 'child_id': str(child.get('id') or '')}))
        return False

    def validate_child_invoice_receiver(self, root: dict, parent: dict) -> None:
        with self._lock:
            if (
                root.get('id') != self.root_id or self._active.get(self.root_id) is not root
                or self._active.get(parent.get('id')) is not parent
                or root.get('_executionBudget') is not self or parent.get('_executionBudget') is not self
                or not self.authorizes_model_owner(parent, root.get('_userId'))
                or (parent is not root and not self._is_live_descendant(parent, root))
            ):
                raise ValueError('native child fee receiver is not the owned execution root')

    def owned_execution_root(self, participant: dict, *, owner: int) -> dict:
        with self._lock:
            root = self._active.get(self.root_id)
            if root is None or type(owner) is not int or root.get('_userId') != owner or participant.get('_userId') != owner:
                raise ValueError('Execution policy requires its owned live root')
            self.validate_child_invoice_receiver(root, participant)
            self._validate_child_parent(self.root_id)
            self._validate_child_parent(participant['id'])
            return root

    def recovered_actor_prefix_tokens(self, participant: dict, *, owner: int) -> int | None:
        with self._lock:
            if (
                type(owner) is not int or participant.get('_userId') != owner
                or participant.get('_executionBudget') is not self
                or self._active.get(participant.get('id')) is not participant
                or not self.authorizes_model_owner(participant, owner)
                or self._account_frontier_failed or self._account_frontier_publishing
            ):
                raise ValueError('Recovered actor fees require their exact owned participant')
            source = (self._rebound_actor_sources or {}).get(participant['id'])
            frontier = self._replayed_actor_frontier
            return None if source is None or not isinstance(frontier, dict) else frontier['actors'][source]['tokens']

    def settled_child_invoice_tokens(self, parent: dict, child: dict) -> int:
        with self._lock:
            cid = child.get('id')
            if (
                parent.get('_executionBudget') is not self or child.get('_executionBudget') is not self
                or self._active.get(parent.get('id')) is not parent or self._active.get(cid) is not child
                or parent.get('id') != self.root_id or not isinstance(cid, str)
                or child.get('_parentTaskId') != self._attachment_parents.get(cid)
                or not self._is_live_descendant(child, parent)
                or not self.authorizes_model_owner(child, parent.get('_userId'))
                or child.get('status') not in {'done', 'error', 'aborted'}
                or child.get('_executionActualsComplete') is False or child.get('_terminalPersistencePending')
            ):
                raise ValueError('native child fees require an owned settled participant')
            return max(tokens(child.get('usage')), self._model_tokens.get(cid, 0))

    def consumption(self) -> tuple[int, int]:
        with self._lock:
            res = self._call('budget_consumption', {'budget': self._rust_state()})
            return int(res['tokens']), int(res['tool_calls'])

    def actuals_complete(self) -> bool:
        with self._lock:
            return bool(self._call('budget_consumption', {'budget': self._rust_state()})['complete'])

    def validate_child_model_parent(self, task: dict, owner: int) -> None:
        with self._lock:
            root = self._active.get(self.root_id)
            if (
                not isinstance(root, dict) or self._active.get(task.get('id')) is not task
                or task.get('_executionBudget') is not self or not self.authorizes_model_owner(task, owner)
                or (task is not root and not self._is_live_descendant(task, root))
            ):
                raise ValueError('native child model parent is not an owned live actor')

    def authorizes_model_owner(self, task: dict, owner) -> bool:
        with self._lock:
            parts = (task, self._active.get(self.root_id), self._active.get(task.get('id')))
            return type(owner) is int and owner > 0 and all(
                isinstance(v, dict) and type(v.get('_userId')) is int and v['_userId'] == owner for v in parts
            )

    def consumption_snapshot(self) -> tuple[int, int, bool]:
        with self._lock:
            res = self._call('budget_consumption', {'budget': self._rust_state()})
            return int(res['tokens']), int(res['tool_calls']), bool(res['complete'])

    def continuity_snapshot(self) -> dict:
        with self._lock:
            snap = self._call('budget_continuity_snapshot', {'budget': self._rust_state()})
            snap['pending_tool_attempts'] = [dict(v) for _, v in sorted(self._tool_attempts.items())]
            return snap

    def _model_actor_tokens(self, task):
        owner = self._active.get(task['id']) or task
        return max(tokens(task.get('usage')), tokens(owner.get('usage')), self._model_tokens.get(task['id'], 0))

    def allowance_snapshot(self, task: dict) -> dict:
        from lib.agent_core.execution_limits import validate_execution_limits
        limits = (task.get('config') or {}).get('executionLimits')
        validate_execution_limits(limits)
        with self._lock:
            return self._call(
                'budget_allowance_snapshot',
                {
                    'budget': self._rust_state(), 'task_id': task['id'], 'task_limits': limits,
                    'caller_usage_tokens': tokens(task.get('usage')),
                    'caller_actuals_complete': task.get('_executionActualsComplete') is not False,
                    'control_tool_calls_for_task': self.tool_calls_for_control(task), 'now_s': time.time(),
                },
            )

    def reason(self, *, pending_tools: int = 0) -> str | None:
        with self._lock:
            return self._call('budget_reason', {'budget': self._rust_state(), 'pending_tools': int(pending_tools), 'now_s': time.time()})

    def tool_calls_for_control(self, task):
        with self._lock:
            cid = task.get('_executionBudgetControlTaskId', task['id'])
            return max(int(task.get('_executionToolsAdmitted') or 0), self._control_tool_calls.get(cid, 0))

    def reserve_tool(self, task=None) -> str | None:
        with self._lock:
            actor = task if task is not None else self._active.get(self.root_id)
            cid = (actor or {}).get('_executionBudgetControlTaskId', (actor or {}).get('id'))
            reason = self._call('budget_evaluate_reserve_tool', {'budget': self._rust_state(), 'control_id': cid, 'now_s': time.time()})
            if reason is None:
                charged = self._control_tool_calls.get(cid, 0)
                if self._tool_reservation_observer is not None:
                    ordinal = self._tool_reservation_ordinal + 1
                    try:
                        self._tool_reservation_observer({
                            'root_task_id': self.root_id, 'task_id': cid,
                            'reservation_ordinal': ordinal, 'account_tool_calls': self._tool_calls + 1,
                        })
                    except ModelBudgetExceeded as error:
                        return error.reason
                    except BaseException:
                        self._mark_observation_incomplete(actor)
                        raise
                    self._tool_reservation_ordinal = ordinal
                self._tool_calls += 1
                self._control_tool_calls[cid] = charged + 1
                self._publish_account_frontier('tool_reserved')
            return reason

    def _validate_tool_actor(self, task):
        self._validate_child_parent(task.get('_executionBudgetControlTaskId', task['id']))
        if task.get('status') in TERMINAL_STATUSES or task.get('aborted') or (task.get('abort_event') and task['abort_event'].is_set()):
            raise ModelBudgetExceeded('execution_owner_cancelled')
        deadline = ((task.get('config') or {}).get('executionLimits') or {}).get('deadline')
        if deadline is not None and time.time() >= deadline:
            raise ModelBudgetExceeded('execution_deadline_exceeded')

    def _retry_tool_completions(self, *, required):
        observer = self._tool_observer
        for ordinal in sorted(self._unwritten_tool_completions):
            p = self._unwritten_tool_completions[ordinal]
            try:
                if not callable(observer):
                    raise RuntimeError('tool observer unavailable')
                observer(p)
            except Exception as error:
                if not required:
                    return False
                raise AbortedError(
                    'Prior tool completion remains unconfirmed: %s #%d %s phase=%s could not be '
                    'durably recorded (%s: %s); no further effect is admitted until it is, and '
                    'continuing the Turn settles it as interrupted with an unknown effect'
                    % (p['tool_name'], ordinal, p['tool_call_id'], p['phase'], type(error).__name__, error)
                ) from error
            del self._unwritten_tool_completions[ordinal]
        return True

    def begin_tool_attempt(self, task, tool_call_id, tool_name, round_num, *, scope='executor', effect_recovery='reconcile'):
        if not callable(self._tool_observer):
            return None
        if effect_recovery not in ('read_only', 'idempotent', 'reconcile'):
            raise ValueError('invalid tool effect recovery class')
        if effect_recovery != 'reconcile' and not self._observe_repeatable_tools:
            with self._lock:
                self._validate_tool_actor(task)
                self._retry_tool_completions(required=False)
                admission = self._repeatable_tool_admission
            if admission is not None:
                admission(task)
            return None
        with self._lock:
            self._validate_tool_actor(task)
            self._retry_tool_completions(required=True)
            self._tool_ordinal += 1
            cid = task.get('_executionBudgetControlTaskId', task['id'])
            self._actor_tool_ordinals[cid] = self._tool_ordinal
            event = {
                'tool_ordinal': self._tool_ordinal, 'task_id': task['id'], 'control_task_id': cid,
                'scope': scope, 'tool_call_id': tool_call_id, 'tool_name': tool_name, 'round': round_num,
            }
            try:
                self._tool_observer({'root_task_id': self.root_id, **event, 'phase': 'intent', 'account_tool_calls': self._tool_calls})
                self._validate_tool_actor(task)
            except BaseException:
                try:
                    self._tool_observer({'root_task_id': self.root_id, **event, 'phase': 'not_entered', 'account_tool_calls': self._tool_calls})
                except Exception:
                    self._mark_observation_incomplete(task)
                raise
            self._tool_attempts[event['tool_ordinal']] = event
            return event

    def finish_tool_attempt(self, event, *, phase, result_sha256=None, hook_errors=None):
        if event is None:
            return
        with self._condition:
            value = self._tool_attempts.pop(event['tool_ordinal'], None)
            if value is None:
                return
            payload = {
                'root_task_id': self.root_id, **value, 'phase': phase, 'account_tool_calls': self._tool_calls,
                **({'hook_errors': hook_errors} if hook_errors is not None else {}),
                **({'result_sha256': result_sha256} if result_sha256 is not None else {}),
            }
            try:
                observer = self._tool_observer
                if not callable(observer):
                    raise RuntimeError('tool observer unavailable')
                observer(payload)
            except Exception:
                self._unwritten_tool_completions[value['tool_ordinal']] = payload
                self._mark_observation_incomplete()
            self._condition.notify_all()

    def reserve_model(self, task, *, input_tokens, max_output_tokens, minimum_output_tokens=1, cancelled=lambda: False):
        for value in (input_tokens, max_output_tokens, minimum_output_tokens):
            if type(value) is not int or value < 0:
                raise ValueError('model admission requires nonnegative integer counts')
        if minimum_output_tokens < 1:
            raise ValueError('model output minimum must be positive')
        with self._condition:
            while True:
                tlim = (task.get('config') or {}).get('executionLimits')
                is_cancelled = bool(cancelled())
                ext = None
                if (
                    self._model_allowance_provider is not None and not is_cancelled
                    and task['id'] in self._active and task.get('status') not in TERMINAL_STATUSES
                    and self._active[task['id']].get('status') not in TERMINAL_STATUSES and self.reason() is None
                ):
                    ext = self._model_allowance_provider()
                    if type(ext) is not int or ext < 0:
                        raise ValueError('Composed model allowance must be a nonnegative token count')
                decision = self._call(
                    'budget_evaluate_reserve_model',
                    {
                        'budget': self._rust_state(), 'task_id': task['id'], 'task_status': str(task.get('status') or ''),
                        'task_limits': tlim if isinstance(tlim, dict) else None,
                        'task_usage_tokens': tokens(task.get('usage')),
                        'task_actuals_complete': task.get('_executionActualsComplete') is not False,
                        'task_checkpoint_complete': task.get('_checkpointUsageComplete') is not False,
                        'cancelled': is_cancelled, 'input_tokens': input_tokens,
                        'max_output_tokens': max_output_tokens, 'minimum_output_tokens': minimum_output_tokens,
                        'external_allowance': ext, 'now_s': time.time(),
                    },
                )
                if decision['action'] == 'admit':
                    self._model_ordinal += 1
                    ordinal = self._model_ordinal
                    self._actor_model_ordinals[task['id']] = ordinal
                    self._model_leases[ordinal] = {
                        'task': task, 'reserved': int(decision['reserved']), 'dispatched': False, 'cancelled': cancelled,
                    }
                    return ModelBudgetLease(self, ordinal, int(decision['output']), task=task)
                self._condition.wait(timeout=0.1)

    def mark_model_dispatched(self, ordinal):
        with self._lock:
            row = self._model_leases.get(ordinal)
            if row is None:
                raise ModelBudgetExceeded('execution_owner_cancelled')
            self._validate_model_dispatch(row)
            if row['dispatched']:
                return
            if callable(self._model_attempt_observer):
                self._observe_model_attempt(ordinal, row, 'dispatch_intent', 0, False)
                self._validate_model_dispatch(row)
            if self._model_dispatch_authority is not None:
                self._model_dispatch_authority(row['task'])
                self._validate_model_dispatch(row)
            row['dispatched'] = True
            self._publish_account_frontier('model_dispatched')

    def _validate_model_dispatch(self, row):
        task = row['task']
        tlim = (task.get('config') or {}).get('executionLimits')
        try:
            self._call(
                'budget_validate_model_dispatch',
                {
                    'budget': self._rust_state(), 'task_id': task['id'], 'task_status': str(task.get('status') or ''),
                    'task_limits': tlim if isinstance(tlim, dict) else None,
                    'task_usage_tokens': tokens(task.get('usage')),
                    'task_actuals_complete': task.get('_executionActualsComplete') is not False,
                    'task_checkpoint_complete': task.get('_checkpointUsageComplete') is not False,
                    'cancelled': bool(row['cancelled']()), 'now_s': time.time(),
                },
            )
        except ModelBudgetExceeded as exc:
            if exc.reason != 'execution_owner_cancelled':
                task['_executionLimitReason'] = exc.reason
            raise

    def settle_model(self, ordinal, usage=None, *, unsent=False, refused=False):
        with self._condition:
            row = self._model_leases.pop(ordinal, None)
            if row is None:
                return
            task = row['task']
            observed, complete = 0, True
            if not unsent or row['dispatched']:
                observed, complete = observed_usage_totals(usage)
                if refused and usage is None:
                    observed, complete = 0, True
                if observed:
                    if task['id'] in self._active:
                        self._model_tokens[task['id']] += observed
                        total = self._model_tokens[task['id']]
                    else:
                        self._settled_tokens += observed
                        total = int(task.get('_executionModelActualTokens') or 0) + observed
                    task['_executionModelActualTokens'] = total
                if not complete:
                    self._mark_observation_incomplete(task)
            try:
                self._observe_model_attempt(
                    ordinal, row, 'voided' if unsent and not row['dispatched'] else 'settled', observed, complete,
                )
                self._publish_account_frontier('model_settled')
            except Exception as error:
                logger.warning('[ExecutionBudget] model settlement observation lost root=%s ordinal=%s task=%s: %s: %s',
                               self.root_id, ordinal, task['id'], type(error).__name__, error)
                self._mark_observation_incomplete(task)
            self._condition.notify_all()


class ModelBudgetExceeded(RuntimeError):
    """Finite model authorization was refused, or owner wait was cancelled."""

    def __init__(self, reason):
        self.reason = reason
        super().__init__(reason)


class ModelBudgetAdmissionDenied(AbortedError):
    """A reserve_model refusal, before this request receives a dispatch lease."""

    def __init__(self, reason, budget):
        self.budget = budget
        super().__init__(reason)

    def proves_complete_usage_for(self, task):
        return self.budget is task.get('_executionBudget') and self.budget.consumption_snapshot()[2]


class ModelBudgetLease:
    """An idempotent per-request settlement port; no transcript is retained."""

    def __init__(self, budget, ordinal, max_output_tokens, *, task=None):
        self.budget, self.ordinal, self.max_output_tokens = budget, ordinal, max_output_tokens
        self.dispatched, self.task, self._input_confirmations, self._refused = False, task, [], False

    def prepare_input(self, wire_body):
        if self.task is not None:
            from lib.tools.registry._spec import prepare_model_input_observers
            self._input_confirmations = prepare_model_input_observers(self.task, wire_body)

    def confirm_input(self, *, successful=False):
        confirmations, self._input_confirmations = self._input_confirmations, []
        if successful and self.dispatched:
            for confirm in confirmations:
                try:
                    confirm()
                except Exception as err:
                    logger.debug('confirm_input failure handled: %s', type(err).__name__)

    def mark_dispatched(self):
        try:
            self.budget.mark_model_dispatched(self.ordinal)
        except ModelBudgetExceeded as error:
            from lib.llm.llm_errors import AbortedError
            raise AbortedError(error.reason) from error
        self.dispatched = True

    def note_provider_refusal(self):
        self._refused = True

    def settle(self, usage=None, *, unsent=False):
        refused, self._refused = self._refused, False
        self.budget.settle_model(self.ordinal, usage, unsent=unsent, refused=refused)


def execution_usage_evidence(task: dict) -> dict:
    budget = task.get('_executionBudget')
    if not isinstance(budget, ExecutionBudget):
        return {
            'complete': False if task.get('_executionActualsComplete') is False else None,
            'observedTokens': None, 'scope': 'unobserved', 'rootTaskId': '',
        }
    consumed, _, complete = budget.consumption_snapshot()
    return {
        'complete': complete and task.get('_executionActualsComplete') is not False,
        'observedTokens': consumed, 'scope': 'execution_tree', 'rootTaskId': budget.root_id,
    }


def _ensure_execution_budget(task):
    limits = (task.get('config') or {}).get('executionLimits')
    from lib.agent_core.execution_limits import validate_execution_limits
    validate_execution_limits(limits)
    lock = task.setdefault('_executionBudgetLock', threading.Lock())
    with lock:
        budget = task.get('_executionBudget')
        if budget is None:
            budget = ExecutionBudget(task)
            task['_executionBudget'] = budget
    return budget


def execution_deadline_unix_ms(task: dict) -> int | None:
    from lib.agent_core import _rust_bridge
    limits = (task.get('config') or {}).get('executionLimits')
    budget = task.get('_executionBudget')
    if budget is not None and not isinstance(budget, ExecutionBudget):
        raise ValueError('execution deadline requires the canonical account')
    return _rust_bridge.call('limits_deadline_unix_ms', {'task_limits': limits, 'tree_limits': budget.limits if budget is not None else None})


def execution_allowance_snapshot(task: dict) -> dict | None:
    budget = task.get('_executionBudget')
    limits = (task.get('config') or {}).get('executionLimits')
    from lib.agent_core.execution_limits import validate_execution_limits
    validate_execution_limits(limits)
    tree_limits = budget.limits if budget is not None else {}
    if not any(v is not None for src in (limits or {}, tree_limits) for k, v in src.items() if k in ('max_tokens', 'max_tool_calls', 'deadline')):
        return None
    return _ensure_execution_budget(task).allowance_snapshot(task)


def model_budget_admission(task, *, cancelled=None):
    budget = _ensure_execution_budget(task)

    def admit(**counts):
        try:
            return budget.reserve_model(
                task, **counts,
                cancelled=cancelled or (lambda: bool(task.get('aborted') or (task.get('abort_event') and task['abort_event'].is_set()))),
            )
        except ModelBudgetExceeded as error:
            if error.reason != 'execution_owner_cancelled':
                task['_executionLimitReason'] = error.reason
                raise ModelBudgetAdmissionDenied(error.reason, budget) from error
            raise AbortedError(error.reason) from error

    return admit


def share_execution_budget(parent: dict, carrier: dict) -> None:
    limits = (parent.get('config') or {}).get('executionLimits')
    budget = parent.get('_executionBudget')
    if budget is None and limits is None:
        return
    budget = _ensure_execution_budget(parent)
    carrier['config']['executionLimits'] = dict(limits or budget.limits)
    carrier['_executionBudget'] = budget
    carrier['_executionBudgetControlTaskId'] = parent.get('_executionBudgetControlTaskId', parent['id'])


def inherit_execution_budget(parent: dict, child: dict) -> None:
    share_execution_budget(parent, child)
    budget = child.get('_executionBudget')
    if budget is not None:
        budget.attach(child, parent_task_id=parent.get('_executionBudgetControlTaskId', parent['id']))
        child['_executionBudgetControlTaskId'] = child['id']


def close_execution_budget(child: dict) -> None:
    budget = child.get('_executionBudget')
    if budget is not None:
        budget.close(child)
