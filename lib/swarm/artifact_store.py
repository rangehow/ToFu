# HOT_PATH — functions in this module are called per-request.
# Do NOT use logger.info() here; use logger.debug() instead.
"""lib/swarm/artifact_store.py — Pluggable artifact storage (Rust-backed engine)."""

from __future__ import annotations

from abc import ABC, abstractmethod
import threading
import time

from lib.log import get_logger
from lib.swarm._rust_bridge import (
    daemon_epoch as _daemon_epoch,
    defer_drop as _defer_drop,
    op as _rust_op,
)

logger = get_logger(__name__)
_art = _rust_op("artifact_store")


class ArtifactBackend(ABC):
    """Abstract interface for custom artifact storage backends."""

    @abstractmethod
    def put(self, key: str, entry: dict) -> dict | None: ...

    @abstractmethod
    def get(self, key: str) -> dict | None: ...

    @abstractmethod
    def delete(self, key: str) -> dict | None: ...

    @abstractmethod
    def keys(self) -> list[str]: ...

    @abstractmethod
    def items(self) -> list[tuple[str, dict]]: ...

    @abstractmethod
    def clear(self) -> None: ...

    @abstractmethod
    def __len__(self) -> int: ...


class InMemoryBackend(ArtifactBackend):
    """Default in-memory backend (used when instantiated directly)."""

    def __init__(self) -> None:
        self._store: dict[str, dict] = {}

    def put(self, key: str, entry: dict) -> dict | None:
        old = self._store.get(key)
        self._store[key] = entry
        return old

    def get(self, key: str) -> dict | None:
        return self._store.get(key)

    def delete(self, key: str) -> dict | None:
        return self._store.pop(key, None)

    def keys(self) -> list[str]:
        return list(self._store.keys())

    def items(self) -> list[tuple[str, dict]]:
        return list(self._store.items())

    def clear(self) -> None:
        self._store.clear()

    def __len__(self) -> int:
        return len(self._store)


class ArtifactStore:
    """Thread-safe shared storage for inter-agent data sharing (single-path Rust engine)."""

    def __init__(
        self,
        max_total_chars: int = 10_000_000,
        max_age_seconds: float = 3600,
        backend: ArtifactBackend | None = None,
        max_items: int = 500,
    ) -> None:
        self._lock = threading.Lock()
        self._max_total_chars = int(max_total_chars)
        self._max_age = float(max_age_seconds)
        self._handle: int | None = None
        self._epoch: int = 0

    def _rust_handle_locked(self) -> int:
        ep = _daemon_epoch()
        if self._handle is None or self._epoch != ep:
            res = _art(
                "create",
                max_total_chars=self._max_total_chars,
                max_age_seconds=self._max_age,
            )
            self._handle = int(res["handle"])
            self._epoch = ep
        return self._handle

    def __del__(self, _defer=_defer_drop) -> None:
        handle = getattr(self, "_handle", None)
        if handle is not None and _defer is not None:
            _defer("artifact_store", {"action": "drop", "handle": handle}, self._epoch)

    def put(self, key: str, content: str, writer_id: str = '',
            tags: list | None = None, agent_id: str = '') -> None:
        """Write or overwrite an artifact."""
        writer = writer_id or agent_id
        now = time.time()
        with self._lock:
            _art(
                "put",
                handle=self._rust_handle_locked(),
                key=key,
                content=content,
                writer=writer,
                tags=list(tags or []),
                now=now,
            )

    def get(self, key: str) -> str | None:
        """Read an artifact. Returns ``None`` if not found or expired."""
        now = time.time()
        with self._lock:
            return _art("get", handle=self._rust_handle_locked(), key=key, now=now)

    def has(self, key: str) -> bool:
        """Check if an artifact exists (and is not expired)."""
        return self.get(key) is not None

    def list_keys(self, tag: str | None = None) -> list:
        """List artifact keys, optionally filtered by tag."""
        now = time.time()
        with self._lock:
            return _art(
                "list_keys",
                handle=self._rust_handle_locked(),
                tag=tag or None,
                now=now,
            )

    def summary(self, max_preview: int = 120) -> str:
        """Human-readable summary of all artifacts."""
        now = time.time()
        with self._lock:
            return _art(
                "summary",
                handle=self._rust_handle_locked(),
                max_preview=int(max_preview),
                now=now,
            )

    def clear(self) -> None:
        """Remove all artifacts."""
        with self._lock:
            if self._handle is not None and self._epoch == _daemon_epoch():
                _art("clear", handle=self._handle)

    def cleanup(self) -> None:
        """Manually evict expired entries."""
        now = time.time()
        with self._lock:
            _art("evict_expired", handle=self._rust_handle_locked(), now=now)

    @property
    def total_chars(self) -> int:
        with self._lock:
            if self._handle is None or self._epoch != _daemon_epoch():
                return 0
            return int(_art("stats", handle=self._handle)["total_chars"])

    @property
    def size(self) -> int:
        return len(self)

    def __len__(self) -> int:
        with self._lock:
            if self._handle is None or self._epoch != _daemon_epoch():
                return 0
            return int(_art("stats", handle=self._handle)["count"])

    def __repr__(self) -> str:
        return f'ArtifactStore({len(self)} artifacts, {self.total_chars:,} chars, RustArtifactStoreEngine)'
