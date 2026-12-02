"""`tofu_harness_db` — Pure-Rust native Python SDK & Drop-In AI Agent Adapters.

Zero-subprocess, zero-C-SQLite embedded Agent Harness Database powered by
`tofu-harness-db` via PyO3 (ABI3 >= 3.10):
  - O(1) writable Copy-on-Write branches, structural diff & 3-way semantic merge
  - Atomic execution frames with idempotent command receipts & CAS fencing
  - Certified O(delta) Merkle-verified context continuation
  - Zero-rework crash frontier recovery & idempotent tool execution
  - Branch-isolated transactional Okapi BM25 + HNSW vector hybrid memory
  - Drop-in LangGraph checkpointer (`TofuHarnessSaver`) & Agent SDK session
    (`TofuAgentSession`)
"""

from __future__ import annotations

from ._loader import native
from .adapters import CheckpointTuple, TofuAgentSession, TofuHarnessSaver
from .client import AsyncHarnessDB, HarnessDB, hash_json
from .exceptions import (
    BranchConflictError,
    HarnessDbError,
    IdempotencyConflictError,
    NotFoundError,
    SqlAuthorizerDeniedError,
)
from .types import (
    DEFAULT_BRANCH,
    FrontierRecoveryReport,
    Scope,
)

NativeHarnessDb = native.NativeHarnessDb

__version__ = "0.1.0"

__all__ = [
    "AsyncHarnessDB",
    "BranchConflictError",
    "CheckpointTuple",
    "DEFAULT_BRANCH",
    "FrontierRecoveryReport",
    "HarnessDB",
    "HarnessDbError",
    "IdempotencyConflictError",
    "NativeHarnessDb",
    "NotFoundError",
    "Scope",
    "SqlAuthorizerDeniedError",
    "TofuAgentSession",
    "TofuHarnessSaver",
    "__version__",
    "hash_json",
]
