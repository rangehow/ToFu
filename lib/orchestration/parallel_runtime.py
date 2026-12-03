"""Focused fan-out scheduling boundary for orchestration graphs (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from concurrent.futures import Future, as_completed
from typing import Protocol

from lib.error_envelope import make_envelope
from lib.log import get_logger
from lib.observability import InstrumentedThreadPoolExecutor
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.graph import FlowEventDeliveryError

logger = get_logger(__name__)


class OrchestrationParallelAborted(Exception):
    """Translate an injected interpreter abort without importing the engine."""


class OrchestrationParallelNavigatorPort(Protocol):
    def find_common_barrier(self, branches: list[str]) -> str | None: ...
    def single_next(self, node_id: str) -> str | None: ...


class OrchestrationParallelOutcomePort(Protocol):
    def record_node_failure(self, *, node_id: str, role: str | None, error: str) -> None: ...


class OrchestrationParallelRuntime:
    """Run one fan-out and return its merged context plus post-join node."""

    def __init__(
        self, *, navigator: OrchestrationParallelNavigatorPort,
        branches: Callable[[str], list[str]], walk: Callable[..., str],
        outcomes: OrchestrationParallelOutcomePort, emit: Callable[[dict], None],
        max_parallel: int, current_iteration: Callable[[], int],
        abort_errors: tuple[type[Exception], ...] = (),
    ) -> None:
        self._navigator, self._branches, self._walk = navigator, branches, walk
        self._outcomes, self._emit = outcomes, emit
        self._idle_reuse_hint = max(1, int(max_parallel))
        self._current_iteration, self._abort_errors = current_iteration, abort_errors

    def _is_abort(self, error: Exception) -> bool:
        return bool(self._abort_errors) and isinstance(error, self._abort_errors)

    def _branch_failure(self, branch_id: str, error: Exception) -> str:
        logger.error('[FlowParallel] branch %s failed: %s', branch_id, error, exc_info=True)
        info = _rust_call('engine.parallel_branch_failure', {
            'branch_id': branch_id, 'error_type': type(error).__name__, 'error_msg': str(error),
        })
        self._outcomes.record_node_failure(node_id=branch_id, role=None, error=info['detail'])
        args = dict(info['envelope_args'])
        kind = args.pop('kind')
        self._emit({'type': 'error', 'node_id': branch_id, 'error': make_envelope(kind, **args)})
        return info['output_marker']

    @staticmethod
    def _merge(context: str, outputs: list[str]) -> str:
        return _rust_call('engine.parallel_merge', {'context': context or '', 'outputs': list(outputs)})

    def run(self, parallel_id: str, context: str) -> tuple[str, str | None]:
        native_parallel = getattr(self._navigator, 'supports_native_parallel', lambda: False)()
        if native_parallel:
            branches, barrier, next_node = self._navigator.parallel_plan(parallel_id)
        else:
            branches = list(self._branches(parallel_id))
            barrier = self._navigator.find_common_barrier(branches)
        self._emit({'type': 'parallel_start', 'node_id': parallel_id, 'branches': len(branches)})
        _ = max(0, int(self._current_iteration()))

        def run_branch(entry: str) -> str:
            return self._walk(entry, context, stop_at=barrier)

        outputs: list[str] = []
        if len(branches) == 1:
            try:
                outputs.append(run_branch(branches[0]))
            except Exception as error:
                if self._is_abort(error):
                    raise OrchestrationParallelAborted() from error
                raise
        elif branches:
            ordered_outputs: list[str | None] = [None] * len(branches)
            with InstrumentedThreadPoolExecutor(
                max_workers=self._idle_reuse_hint, metric_pool='flow-parallel', thread_name_prefix='flow-par',
            ) as pool:
                futures = {}
                for index, branch in enumerate(branches):
                    try:
                        future = pool.submit(run_branch, branch)
                    except Exception as error:
                        future = Future()
                        future.set_exception(error)
                    futures[future] = (index, branch)
                from lib.orchestration.continuation import FlowSuspended
                suspended = False
                for future in as_completed(futures):
                    index, branch = futures[future]
                    try:
                        ordered_outputs[index] = future.result()
                    except FlowSuspended:
                        suspended = True
                    except FlowEventDeliveryError:
                        raise
                    except Exception as error:
                        if self._is_abort(error):
                            raise OrchestrationParallelAborted() from error
                        ordered_outputs[index] = self._branch_failure(branch, error)
                if suspended:
                    raise FlowSuspended()
            outputs = [output for output in ordered_outputs if output is not None]

        if native_parallel:
            return self._navigator.parallel_merge(parallel_id, context, outputs), next_node
        return self._merge(context, outputs), (self._navigator.single_next(barrier) if barrier else None)


__all__ = [
    'OrchestrationParallelAborted', 'OrchestrationParallelNavigatorPort',
    'OrchestrationParallelOutcomePort', 'OrchestrationParallelRuntime',
]
