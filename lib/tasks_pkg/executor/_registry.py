# HOT_PATH
"""ToolRegistry — formal registry pattern for tool dispatch (Rust-backed provenance)."""

from __future__ import annotations

from collections.abc import Iterable
from contextlib import contextmanager
from threading import RLock
from typing import Any

from lib.log import get_logger
from lib.logging_pkg.log_record_values import text_value
from lib.protocols import ToolHandler
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _content_summary(value: Any) -> dict[str, Any]:
    text = value if isinstance(value, str) else text_value(value)
    return dict(
        _rust_bridge.call(
            'executor.content_summary',
            {
                'text': text,
                'items_len': len(value) if isinstance(value, (list, tuple)) else None,
            },
            sanitize=True,
        )
    )


class RegistryFrozenError(RuntimeError):
    """A handler registration was attempted after the registry froze."""


class ToolRegistry:
    """Central registry for tool handlers with metadata."""

    def __init__(self) -> None:
        self._lock = RLock()
        self._exact: dict[str, ToolHandler] = {}
        self._sets: list[tuple[frozenset, ToolHandler]] = []
        self._metadata: dict[str, dict[str, Any]] = {}
        self._special: dict[str, ToolHandler] = {}
        self._provenance: dict[str, tuple[str, str]] = {}
        self._special_provenance: dict[str, tuple[str, str]] = {}
        self._frozen = False

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            snap: dict[str, Any] = {}
            for attr, value in self.__dict__.items():
                if isinstance(value, dict):
                    snap[attr] = dict(value)
                elif isinstance(value, list):
                    snap[attr] = list(value)
                elif isinstance(value, set):
                    snap[attr] = set(value)
                else:
                    snap[attr] = value
            return snap

    def restore(self, snap: dict[str, Any]) -> None:
        with self._lock:
            for attr, saved in snap.items():
                current = getattr(self, attr, None)
                if isinstance(current, dict) and isinstance(saved, dict):
                    current.clear()
                    current.update(saved)
                elif isinstance(current, list) and isinstance(saved, list):
                    current[:] = saved
                elif isinstance(current, set) and isinstance(saved, set):
                    current.clear()
                    current.update(saved)
                else:
                    setattr(self, attr, saved)
            for attr, value in list(self.__dict__.items()):
                if attr in snap:
                    continue
                if isinstance(value, (dict, list, set)):
                    value.clear()

    def _evict_binding(self, name: str) -> None:
        self._exact.pop(name, None)
        retained: list[tuple[frozenset, ToolHandler]] = []
        for names, handler in self._sets:
            if name not in names:
                retained.append((names, handler))
                continue
            remaining = names - {name}
            if remaining:
                retained.append((frozenset(remaining), handler))
        self._sets[:] = retained

    def _claim_owner(
        self,
        name: str,
        source: str,
        plugin_name: str,
        provenance: dict[str, tuple[str, str]],
        *,
        kind: str,
    ) -> bool:
        prev = provenance.get(name)
        decision = _rust_bridge.call(
            'executor.claim_owner_decision',
            {
                'name': name,
                'source': source,
                'plugin_name': plugin_name,
                'prev_source': prev[0] if prev is not None else None,
                'prev_plugin': prev[1] if prev is not None else None,
                'kind': kind,
            },
            sanitize=True,
        )
        if decision.get('warning'):
            logger.warning('%s', decision['warning'])
        if decision.get('newOwner') is not None:
            owner = decision['newOwner']
            provenance[name] = (owner[0], owner[1])
        return bool(decision.get('allowed'))

    def _claim_name(self, name: str, source: str, plugin_name: str) -> bool:
        return self._claim_owner(name, source, plugin_name, self._provenance, kind='tool name')

    def _claim_special(self, key: str, source: str, plugin_name: str) -> bool:
        return self._claim_owner(
            key, source, plugin_name, self._special_provenance, kind='special dispatch key'
        )

    @property
    def frozen(self) -> bool:
        return self._frozen

    def freeze(self) -> None:
        with self._lock:
            self._frozen = True

    @contextmanager
    def registration_window(self, *, reason: str = ''):
        with self._lock:
            previous = self._frozen
            self._frozen = False
        if reason:
            logger.info('[ToolRegistry] registration window opened: %s', reason)
        try:
            yield
        finally:
            with self._lock:
                self._frozen = previous

    def _require_window(self, name: str) -> None:
        if self._frozen:
            raise RegistryFrozenError(
                f'tool handler registration for {name!r} refused: the '
                'dispatch registry is frozen outside explicit registration '
                'windows'
            )

    def register(
        self,
        names,
        handler: ToolHandler,
        *,
        category: str = '',
        description: str = '',
        content_args: Iterable[str] = (),
        source: str = 'builtin',
        plugin_name: str = '',
    ) -> int:
        if isinstance(names, str):
            names = {names}
        for name in names:
            self._require_window(str(name))
        bound = 0
        with self._lock:
            for name in names:
                if not self._claim_name(name, source, plugin_name):
                    continue
                self._evict_binding(name)
                self._exact[name] = handler
                self._metadata[name] = {
                    'category': category,
                    'description': description,
                    'contentArgs': frozenset(content_args),
                }
                bound += 1
        return bound

    def register_set(
        self,
        name_set,
        handler: ToolHandler,
        *,
        category: str = '',
        description: str = '',
        content_args: Iterable[str] = (),
        source: str = 'builtin',
        plugin_name: str = '',
    ) -> int:
        for name in name_set:
            self._require_window(str(name))
        with self._lock:
            allowed = frozenset(n for n in name_set if self._claim_name(n, source, plugin_name))
            if not allowed:
                return 0
            for name in allowed:
                self._evict_binding(name)
            self._sets.append((allowed, handler))
            meta = {
                'category': category,
                'description': description,
                'contentArgs': frozenset(content_args),
            }
            for name in allowed:
                self._metadata[name] = meta
            return len(allowed)

    def register_special(
        self,
        key: str,
        handler: ToolHandler,
        *,
        category: str = '',
        description: str = '',
        source: str = 'builtin',
        plugin_name: str = '',
    ) -> bool:
        self._require_window(key)
        with self._lock:
            if not self._claim_special(key, source, plugin_name):
                return False
            self._special[key] = handler
            self._metadata[key] = {'category': category, 'description': description}
            return True

    def _drop_metadata_if_unbound(self, name: str) -> None:
        if name in self._exact or name in self._special:
            return
        if any(name in names for names, _handler in self._sets):
            return
        self._metadata.pop(name, None)

    def unregister(self, names, *, source: str = 'builtin', plugin_name: str = '') -> int:
        if isinstance(names, str):
            names = {names}
        owner = (source, plugin_name)
        for name in names:
            self._require_window(str(name))
        removed = 0
        with self._lock:
            for name in names:
                if self._provenance.get(name) != owner:
                    continue
                self._evict_binding(name)
                self._provenance.pop(name, None)
                self._drop_metadata_if_unbound(name)
                removed += 1
        return removed

    def unregister_special(
        self, key: str, *, source: str = 'builtin', plugin_name: str = ''
    ) -> bool:
        owner = (source, plugin_name)
        self._require_window(key)
        with self._lock:
            if self._special_provenance.get(key) != owner:
                return False
            self._special.pop(key, None)
            self._special_provenance.pop(key, None)
            self._drop_metadata_if_unbound(key)
            return True

    def handler(self, names, *, category='', description='', content_args=()):
        def decorator(fn):
            self.register(
                names, fn, category=category, description=description, content_args=content_args
            )
            return fn
        return decorator

    def tool(self, name: str, *, category: str = '', description: str = '', content_args=()):
        def decorator(fn):
            self.register(
                name, fn, category=category, description=description, content_args=content_args
            )
            return fn
        return decorator

    def special(self, key: str, *, category: str = '', description: str = ''):
        def decorator(fn):
            self.register_special(key, fn, category=category, description=description)
            return fn
        return decorator

    def tool_set(self, name_set, *, category: str = '', description: str = '', content_args=()):
        def decorator(fn):
            self.register_set(
                name_set, fn, category=category, description=description, content_args=content_args
            )
            return fn
        return decorator

    def lookup(
        self, fn_name: str, round_entry: dict[str, Any] | None = None
    ) -> ToolHandler | None:
        with self._lock:
            h = self._exact.get(fn_name)
            if h is not None:
                return h
            if round_entry and round_entry.get('toolName') == 'code_exec':
                h = self._special.get('__code_exec__')
                if h is not None:
                    return h
            for name_set, handler in self._sets:
                if fn_name in name_set:
                    return handler
        return None

    def log_arguments(self, fn_name: str, fn_args: Any) -> Any:
        with self._lock:
            content = (self._metadata.get(fn_name) or {}).get('contentArgs') or frozenset()
        if not content or not isinstance(fn_args, dict):
            return fn_args
        return {
            key: _content_summary(value) if key in content else value
            for key, value in fn_args.items()
        }

    def list_tools(self):
        with self._lock:
            seen = set()
            result = []
            for name in self._exact:
                if name not in seen:
                    meta = self._metadata.get(name, {})
                    result.append((name, meta.get('category', ''), meta.get('description', '')))
                    seen.add(name)
            for key in self._special:
                if key not in seen:
                    meta = self._metadata.get(key, {})
                    result.append((key, meta.get('category', ''), meta.get('description', '')))
                    seen.add(key)
            for name_set, _ in self._sets:
                for name in sorted(name_set):
                    if name not in seen:
                        meta = self._metadata.get(name, {})
                        result.append((name, meta.get('category', ''), meta.get('description', '')))
                        seen.add(name)
            return result

    def __contains__(self, fn_name):
        return self.lookup(fn_name) is not None

    def __repr__(self):
        with self._lock:
            n_exact = len(self._exact)
            n_sets = sum(len(s) for s, _ in self._sets)
            n_special = len(self._special)
            return f'<ToolRegistry exact={n_exact} set_names={n_sets} special={n_special}>'


tool_registry = ToolRegistry()
