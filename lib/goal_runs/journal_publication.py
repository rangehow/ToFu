"""Publish ordinary and atomic native Goal events through one sequence owner (pure-Rust checks)."""

from lib.billing import _rust_bridge
from lib.goal_runs.journal_codec import encode_event
from lib.orchestration.execution_journal import RecoveryRefused
from lib.tasks_pkg.persistence_wait import wait_for_persistence


class GoalJournalPublisher:
    def __init__(self, task, runs, metadata, *, cursor):
        self.task, self.runs = task, runs
        self.run_id, self.task_id = metadata['run_id'], metadata['task_id']
        self.owner, self.launch_id = metadata['owner_user_id'], metadata['launch_id']
        self.tenant_id = str(metadata.get('tenant_id') or '')
        self.cursor = cursor
        self.launch_sequence = self.account_sequence = None
        self.account_version = 0

    def __call__(self, event):
        launch_id = (
            event.get('launch_metadata', {}).get('launch_id')
            if event['type'] == 'execution_journal_start'
            else event.get('launch_id')
        )
        if event['type'] in {'execution_journal_start', 'execution_account_frontier'} and launch_id != self.launch_id:
            raise RecoveryRefused('Goal journal launch binding changed')
        for packet in encode_event(event):
            accepted = wait_for_persistence(
                self.task,
                lambda: self.runs.project_event(self.run_id, self.cursor, packet),
                cancellable=event['type'] not in {
                    'execution_effect_completed', 'execution_account_frontier',
                },
                label=f'Goal execution event {self.run_id}/{self.cursor}',
            )
            if not accepted:
                raise RecoveryRefused('Goal execution event was not durably accepted')
            self.cursor += 1
        if event['type'] == 'execution_journal_start':
            self.launch_sequence = self.cursor - 1
        elif event['type'] == 'execution_account_frontier':
            self.account_sequence = self.cursor - 1
            self.account_version = event['frontier']['version']

    def commit_account_handoff(self, frontiers, commit, *, tenant_id=''):
        if (
            self.task.get('id') != self.task_id
            or type(self.task.get('_userId')) is not int
            or self.task.get('_userId') != self.owner
            or self.task.get('_goalRunId') != self.run_id
            or str(self.task.get('_tenant_id') or '') != self.tenant_id
            or str(tenant_id or '') != self.tenant_id
            or self.launch_sequence is None
            or self.account_sequence is None
            or not isinstance(frontiers, (list, tuple))
            or not frontiers
        ):
            raise RecoveryRefused('Goal native handoff has no matching journal binding')
        res = _rust_bridge.call(
            'goal_journal_publisher_validate_handoff',
            {
                'task_id': self.task_id,
                'owner': self.owner,
                'account_version': self.account_version,
                'frontiers': list(frontiers),
            },
            strict=False,
        )
        count = int(res['count'])
        commit({
            'target_launch_sequence': self.launch_sequence,
            'target_account_sequence': self.account_sequence,
            'target_cursor': self.cursor,
        })
        self.account_sequence = self.cursor + count - 1
        self.account_version += count
        self.cursor += count + 1
