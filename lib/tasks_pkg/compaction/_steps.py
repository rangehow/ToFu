# HOT_PATH
"""Compaction step framework — extension seam for compression methods (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Callable, Optional

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)

STEP_KIND_TRANSFORM = 'transform'
STEP_KIND_STRUCTURAL = 'structural'
_VALID_KINDS = frozenset({STEP_KIND_TRANSFORM, STEP_KIND_STRUCTURAL})


@dataclass
class CompactionContext:
    """Safe per-pass context handed to every registered compaction step."""

    messages: list
    conv_id: str = ''
    task: Optional[dict] = None
    constants: object = None
    cache_prefix_count: int = 0
    stamp_fn: Optional[Callable[[dict, int, int], None]] = None
    ignore_cache_prefix: bool = False
    keep_refetched_results: bool = False
    dry_run: bool = False
    edit: Optional['MessageEditor'] = None
    summarize_fn: Optional[Callable[..., str]] = None
    scratch: dict = field(default_factory=dict)

    def is_in_cache_prefix(self, idx: int) -> bool:
        """Return True if ``messages[idx]`` is inside the prompt-cache prefix."""
        if self.ignore_cache_prefix:
            return False
        return idx < self.cache_prefix_count

    def stamp(self, msg: dict, before_chars: int, after_chars: int) -> None:
        """Emit request-local evidence for a just-compacted tool result."""
        if self.stamp_fn is not None:
            self.stamp_fn(msg, before_chars, after_chars)

    def summarize(self, text: str, *, instruction: str = '', max_tokens: int = 512) -> str:
        """Summarize ``text`` with a cheap model (only when granted by host)."""
        if self.summarize_fn is None:
            raise RuntimeError(
                'ctx.summarize is not granted: register the step with '
                "needs=('llm',) and run it under the advanced host")
        if self.task and self.task.get('aborted'):
            return ''
        result = self.summarize_fn(text, instruction=instruction, max_tokens=max_tokens)
        return '' if self.task and self.task.get('aborted') else result


CompactionStep = Callable[[CompactionContext], int]


@dataclass
class _Turn:
    """A human request and its execution/runtime context until the next human."""
    start: int
    end: int
    indices: list


class MessageEditor:
    """Turn-level structural editing backed by Rust planning (never orphans tools)."""

    def __init__(self, ctx: CompactionContext):
        self._ctx = ctx
        self.removed_turns = 0
        self.removed_messages = 0

    def turns(self) -> list[_Turn]:
        """All turns in the current message list (system prefix excluded)."""
        spans = _rust_bridge.call('methods_compute_turns', {'messages': self._ctx.messages})
        return [_Turn(int(s), int(e), list(range(int(s), int(e)))) for s, e in spans]

    def _continuation_ids(self) -> set[int]:
        from lib.tasks_pkg.compaction._handoff import latest_continuation_message_ids
        return latest_continuation_message_ids(self._ctx.messages)

    def evictable_turns(self) -> list[_Turn]:
        """Turns safe to drop (excludes in-flight turn and cache prefix)."""
        spans = _rust_bridge.call('methods_evictable_turns', {
            'messages': self._ctx.messages,
            'cache_prefix_count': int(self._ctx.cache_prefix_count),
            'ignore_cache_prefix': bool(self._ctx.ignore_cache_prefix),
        })
        return [_Turn(int(s), int(e), list(range(int(s), int(e)))) for s, e in spans]

    def drop_turns(self, turns: list[_Turn]) -> int:
        """Delete the given turns from ``ctx.messages`` in place."""
        if not turns:
            return 0
        msgs = self._ctx.messages
        plan = _rust_bridge.call('methods_plan_drop_turns', {
            'messages': msgs,
            'turns': [[int(t.start), int(t.end)] for t in turns],
            'cache_prefix_count': int(self._ctx.cache_prefix_count),
            'ignore_cache_prefix': bool(self._ctx.ignore_cache_prefix),
        })
        dropped, removed = int(plan['droppedTurns']), int(plan['removedMessages'])
        if not removed:
            return 0
        saved = int(plan['tokensSaved'])
        msgs[:] = [msgs[int(i)] for i in plan['keptIndices']]
        self.removed_turns += dropped
        self.removed_messages += removed
        logger.info('[Editor] conv=%s  dropped %d turn(s) / %d message(s) (~%d tokens saved)',
                    self._ctx.conv_id if self._ctx.conv_id else '?', dropped, removed, saved)
        return saved


def _estimate_msg_chars(msg: dict) -> int:
    """Cheap char estimate for a message (content + reasoning)."""
    return int(_rust_bridge.call('methods_estimate_msg_chars', {'message': msg}))


class _ConstantsView:
    """Read-only per-call overlay on top of the compaction constants module."""

    __slots__ = ('_base', '_overrides')

    def __init__(self, base, overrides: dict):
        object.__setattr__(self, '_base', base)
        object.__setattr__(self, '_overrides', dict(overrides or {}))

    def __getattr__(self, name):
        ov = object.__getattribute__(self, '_overrides')
        return ov[name] if name in ov else getattr(object.__getattribute__(self, '_base'), name)


def make_constants(base, overrides: Optional[dict]):
    """Return ``base`` unchanged when there are no overrides, else ``_ConstantsView``."""
    return _ConstantsView(base, overrides) if overrides else base


@dataclass
class _StepSpec:
    fn: CompactionStep
    kind: str
    needs: tuple


_STEP_REGISTRY: dict[str, _StepSpec] = {}


def register_step(name: str, *, kind: str = STEP_KIND_TRANSFORM,
                  needs: tuple = ()) -> Callable[[CompactionStep], CompactionStep]:
    """Register a compaction step under ``name`` with its declared form."""
    if kind not in _VALID_KINDS:
        raise ValueError(f'unknown step kind {kind!r}; must be one of {sorted(_VALID_KINDS)}')
    needs_t = tuple(needs or ())

    def _decorator(fn: CompactionStep) -> CompactionStep:
        if name in _STEP_REGISTRY and _STEP_REGISTRY[name].fn is not fn:
            logger.warning('[Steps] Overwriting already-registered step %r', name)
        _STEP_REGISTRY[name] = _StepSpec(fn=fn, kind=kind, needs=needs_t)
        return fn
    return _decorator


def get_step(name: str) -> Optional[CompactionStep]:
    spec = _STEP_REGISTRY.get(name)
    return spec.fn if spec else None


def get_step_spec(name: str) -> Optional[_StepSpec]:
    return _STEP_REGISTRY.get(name)


def list_steps(kind: str | None = None) -> list[str]:
    if kind is None:
        return sorted(_STEP_REGISTRY)
    return sorted(n for n, s in _STEP_REGISTRY.items() if s.kind == kind)


def run_steps(step_names: list[str], ctx: CompactionContext, *,
              allow_kinds: tuple = (STEP_KIND_TRANSFORM,), allow_llm: bool = False) -> int:
    """Run the named steps in order against ``ctx``; return total tokens saved."""
    total = 0
    kinds_list = list(allow_kinds)
    for name in step_names:
        if ctx.task and ctx.task.get('aborted'):
            break
        spec = _STEP_REGISTRY.get(name)
        verdict = _rust_bridge.call('steps_check_grant', {
            'step_exists': spec is not None,
            'step_kind': spec.kind if spec is not None else '',
            'step_needs_llm': ('llm' in spec.needs) if spec is not None else False,
            'allow_kinds': kinds_list,
            'allow_llm': bool(allow_llm),
        })
        if verdict == 'unknown':
            logger.warning('[Steps] Unknown compaction step %r — skipping (registered: %s)',
                           name, list_steps())
            continue
        if verdict == 'disallowed_kind':
            logger.warning('[Steps] step %r is kind=%s but this host allows %s — skipping '
                           '(use the advanced host for structural methods)',
                           name, spec.kind, sorted(allow_kinds))
            continue
        if verdict == 'disallowed_llm':
            logger.warning('[Steps] step %r needs llm but this host is LLM-free — skipping', name)
            continue
        try:
            total += int(spec.fn(ctx) or 0)
        except Exception as e:
            logger.error('[Steps] step %r raised — skipping: %s', name, e, exc_info=True)
    return total
