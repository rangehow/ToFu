"""SQL Swarm runtime adapter: exact durable evidence before scheduler admission (Rust-checked)."""
from lib.storage.errors import StorageError
from lib.swarm import persistence
from lib.swarm._rust_bridge import op as _rust_op

_rec = _rust_op("recovery")


def require_current_attempt(task, *, owner, allow_completion=False):
    """Check the existing Turn owner, not the tool receipt or task registry alone."""
    config = task.get('config') or {}
    attempt, turn_id = config.get('_attemptId'), config.get('_turnId')
    task_id = task['id']
    if task.get('aborted'):
        raise StorageError('database_conflict', 'Swarm caller stopped')
    if not attempt and not turn_id and not task_id.startswith('conversation-attempt:'):
        return
    from lib.turn_lifecycle import get_attempt, get_turn
    conv = task.get('convId')
    if attempt and turn_id and conv:
        accepted = get_attempt(attempt, user_id=owner)
        current = get_turn(conv, turn_id, user_id=owner, include_projection=False)
        if _rec(
            "check_sql_current_attempt",
            attempt=str(attempt), turn_id=str(turn_id), task_id=str(task_id),
            conv_id=str(conv), aborted=bool(task.get('aborted')),
            allow_completion=bool(allow_completion), accepted=accepted, current=current,
        ):
            return
    raise StorageError('database_conflict', 'Swarm caller is not the current accepted attempt')


def matches_scope(identity, task, project_path, *, owner):
    from lib.conversations.project_identity import normalize_project_path
    config = task.get('config') or {}
    tenant = task.get('_tenant_id', config.get('_tenant_id'))
    return (identity is not None and identity['owner_id'] == owner
            and identity['tenant_id'] == (tenant or '')
            and identity['conversation_id'] == (task.get('convId') or '')
            and identity['project_path'] == normalize_project_path(
                config.get('canonicalProjectPath') or config.get('projectPath') or project_path))


def require_current_run(identity, *, managed=True, checkpoint_writer_epoch=None):
    """Read current scope; a successful command replay alone is never admission."""
    row = persistence.load_session(identity['swarm_key'], required=True, include_agents=False,
                                   identity=identity)
    receipt = persistence.read_lifecycle(identity)
    if not _rec(
        "check_sql_current_run",
        row=row, receipt=receipt, identity=identity,
        managed=bool(managed), checkpoint_writer_epoch=checkpoint_writer_epoch,
    ):
        raise StorageError('database_conflict', 'Swarm run is not current and runnable')
    return row


def _admit_wave(session, task):
    """Bind this wave's caller once; the spawning task is not a later caller."""
    identity = session._sql_run_identity
    config = task.get('config') or {}
    caller = dict(caller_task_id=task['id'], turn_id=config.get('_turnId') or None,
                  attempt_id=config.get('_attemptId') or None,
                  checkpoint_writer_epoch=getattr(session, '_checkpoint_writer_epoch', 0))

    def admit(stage):
        if session._aborted or session.abort_check() or task.get('aborted'):
            raise StorageError('database_conflict', 'Swarm caller or run stopped')
        persistence.admit_handoff(identity, **caller, stage=stage)
        if session._aborted or session.abort_check() or task.get('aborted'):
            raise StorageError('database_conflict', 'Swarm caller or run stopped')

    def worker_start():
        try:
            admit('worker_start')
        except StorageError as exc:
            if exc.code != 'database_conflict':
                raise
            from lib.llm.llm_errors import AbortedError
            raise AbortedError(str(exc)) from exc

    admit('enqueue')
    return worker_start


def persist_launch(session, task, config, specs):
    from ._state import retire_previous_run_rows
    identity = session._sql_run_identity
    require_current_attempt(task, owner=session.user_id)
    if not retire_previous_run_rows(session.inbox_key, session.task_id, identity=identity):
        raise StorageError('database_conflict', 'Prior swarm run was not retired')
    if session._aborted or task.get('aborted'):
        raise StorageError('database_conflict', 'Swarm launch stopped before persistence')
    persistence.save_session(session.inbox_key, conv_id=session.conv_id,
        task_id=session.task_id, specs=[spec.to_dict() for spec in specs],
        config=config, required=True, save_mode='launch', task=task)
    return _admit_wave(session, task)


def persist_roster(session, task, specs):
    require_current_attempt(task, owner=session.user_id)
    row = require_current_run(session._sql_run_identity, managed=False)
    persistence.save_session(session.inbox_key, conv_id=session.conv_id,
        task_id=session.task_id, specs=[spec.to_dict() for spec in specs],
        config=row['config'], required=True, save_mode='roster', task=task,
        checkpoint_writer_epoch=getattr(session, '_checkpoint_writer_epoch', 0))
    return _admit_wave(session, task)


def continue_source_snapshot(snapshot, task):
    """Recover the same predecessor proof after an acknowledged-or-lost rebind."""
    if not isinstance(snapshot, persistence.SqlSessionSnapshot):
        return snapshot
    identity = persistence.run_identity(snapshot['swarm_key'], snapshot)
    receipt = persistence.read_lifecycle(identity) or {}
    attempt = (task.get('config') or {}).get('_attemptId')
    res = _rec(
        "project_continue_source_snapshot",
        snapshot=dict(snapshot), receipt=receipt, attempt=attempt, observed_status=None,
    )
    if res["action"] == "need_attempt":
        from lib.turn_lifecycle import get_attempt
        observed = get_attempt(res["attempt_id"], user_id=identity['owner_id'])
        res = _rec(
            "project_continue_source_snapshot",
            snapshot=dict(snapshot), receipt=receipt, attempt=attempt,
            observed_status=str(observed.get('status') or ''),
        )
    return res["snapshot"] if res["action"] == "replace" else snapshot


def admit_continue(identity, task, stage, epoch):
    """A fresh SQL decision, distinct from an idempotent rebind response."""
    from lib.llm.llm_errors import AbortedError
    config = task['config']
    if task.get('aborted'):
        raise AbortedError('Swarm Continue stopped')
    persistence.admit_handoff(identity, caller_task_id=task['id'], turn_id=config['_turnId'],
        attempt_id=config['_attemptId'], stage=stage, continue_binding=True,
        checkpoint_writer_epoch=epoch)
    if task.get('aborted'):
        raise AbortedError('Swarm Continue stopped')
