"""Explicit application owner for native repository scans."""
import os
from threading import RLock

from lib.identity import require_user_id
from .outline import _call
from ._native_limits import StreamLimits


class NativeRepositoryRuntime:
    def __init__(self, grammar_directory, limits, *, timeout=60.0):
        self.grammar_directory = os.path.abspath(os.fsdecode(grammar_directory)) if grammar_directory is not None else None
        self.limits = limits if isinstance(limits, StreamLimits) else StreamLimits(*limits)
        self.timeout, self._binding_lock, self._runtime_image, self._closed = timeout, RLock(), None, False

    def retained_image_bytes(self):
        with self._binding_lock:
            image = self._runtime_image
        return image.retained_image_bytes() if image is not None else 0

    def scanner_for_task(self, task, root):
        from lib.agent_core.execution_session import bind_repository_scanner, execution_session_for_task
        from lib.tasks_pkg.manager import task_user_id
        owner, session, root = require_user_id(task_user_id(task), context='native repository task'), execution_session_for_task(task), os.path.abspath(os.fsdecode(root))
        with self._binding_lock:
            prev = task.get('_repository_scanner_binding')
            if _call('rm_validate_runtime_binding', {'session_matches': session.owner_user_id == owner and session.execution_id == task.get('id'), 'closed': bool(self._closed or task.get('_repository_scanner_closed') or session.is_terminal), 'has_previous': prev is not None, 'previous_matches': prev is not None and prev.runtime is self and prev.owner == owner and prev.root == root})['reuse']:
                return prev
            from ._native_owned import OwnedStreamScope, RuntimeStreamImage
            self._runtime_image = self._runtime_image or RuntimeStreamImage.installed()
            scope = OwnedStreamScope(root, owner, None, self.grammar_directory, expected_sha256=None, limits=self.limits, cancellation=task['abort_event'], runtime_image=self._runtime_image, strict=False)
            task['_repository_scanner_binding'] = scanner = _TaskScanner(self, scope, owner, root)
            def release():
                try:
                    scope.close(owner)
                finally:
                    if scope._closed:
                        task['_repository_scanner_closed'] = True
                        if task.get('_repository_scanner_binding') is scanner:
                            task.pop('_repository_scanner_binding', None)
            bind_repository_scanner(session, release)
            return scanner

    def close(self):
        with self._binding_lock:
            self._closed, image = True, self._runtime_image
        if image is not None:
            image.close()


class _TaskScanner:
    def __init__(self, runtime, scope, owner, root):
        self.runtime, self.scope, self.owner, self.root = runtime, scope, owner, root

    def __call__(self, root, **options):
        if os.path.abspath(os.fsdecode(root)) != self.root:
            raise PermissionError('native repository scanner belongs to another project root')
        return self.scope.scan(self.owner, timeout=self.runtime.timeout, **options)


def scanner_for_task(task, root):
    if (runtime := task.get('_repository_runtime')) is None:
        return None
    if not isinstance(runtime, NativeRepositoryRuntime):
        raise TypeError('native repository runtime must be server composed')
    return runtime.scanner_for_task(task, root)
