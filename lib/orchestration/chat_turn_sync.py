"""Persist flow-visible phases as authoritative conversation turns."""

from lib.conversation_sync.attempt_identity import is_conversation_attempt


def sync_flow_turns_to_conversation(task, flow_turns):
    if not flow_turns or not is_conversation_attempt(task):
        return None
    from lib.turn_lifecycle import sync_visible_run_turns
    result = sync_visible_run_turns(task, flow_turns)
    if task.get('_goalWorkerCheckpoint'):
        from lib.goal_runs.context_recovery import publish_worker_context
        try:
            publish_worker_context(task)
        except Exception as exc:
            from lib.log import get_logger
            get_logger(__name__).warning('Goal context checkpoint unavailable: %s', exc)
            task['_goalContextRecoveryStatus'] = 'unavailable'
    return result


def store_flow_turns_on_task(task, flow_turns):
    task['_flow_turns'] = list(flow_turns or [])


__all__ = ['store_flow_turns_on_task', 'sync_flow_turns_to_conversation']
