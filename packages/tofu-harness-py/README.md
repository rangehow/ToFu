# `tofu-harness-db` (Python Native PyO3 Extension & Adapters)

Pure-Rust native Python extension (`PyO3` ABI3 `>=3.10`), synchronous & async SDKs, and drop-in **LangGraph** and **Agent SDK** adapters for [`tofu-harness-db`](../tofu-harness-db) — **zero subprocess overhead, zero HTTP hops, zero C-SQLite**.

## Why `tofu-harness-db` for Python AI Agents?

- **True GIL-Releasing Native Rust**: every blocking storage/index call detaches from the CPython GIL via `py.detach(...)`, so `AsyncHarnessDB` (`asyncio.to_thread` + `asyncio.gather`) achieves genuine multi-threaded native throughput with zero event-loop stalls.
- **O(1) Writable COW Branches & 3-Way Semantic Merge**: fork sessions (steps, KV, tool ledgers, checkpoints, AND BM25+HNSW hybrid memory indices) into dozens or hundreds of parallel exploration branches in O(1).
- **Certified O(delta) Context Continuation**: BLAKE3 Merkle-chain verified incremental reads scan strictly `ordinal > cursor` with zero prefix scans and fail-closed full rebuild on compaction or branch switch.
- **Zero-Rework Crash Recovery & Idempotent Tool Execution**: durable `Intent -> Completed` tool receipts guarantee side-effect tools run at most once across crashes/restarts while flagging mid-crash calls as `OutcomeUnknown`.
- **Unified Branch-Isolated Hybrid Memory**: transactional Okapi BM25 + pure-Rust HNSW vector ANN + Reciprocal Rank Fusion isolated per branch.
- **Explicit Multi-Tenant Scope**: single-user ergonomics with `Scope("default", "local")`, enterprise multi-tenant isolation with `Scope(tenant_id=..., owner_id=...)` everywhere.

## One-Line Local Build (Offline-Friendly)

From `packages/tofu-harness-py/`:

```bash
python3 build_ext.py --offline
```

Or directly via Cargo + stage:

```bash
PYO3_PYTHON=$(which python3) cargo build --offline --release --manifest-path Cargo.toml \
  && cp target/release/libtofu_harness_py.so python/tofu_harness_db/_native.so
```

Or with `maturin`:

```bash
maturin develop --release
```

## Quickstart: `HarnessDB` & `AsyncHarnessDB`

```python
import asyncio
from tofu_harness_db import AsyncHarnessDB, HarnessDB, Scope

scope = Scope(tenant_id="acme", owner_id="alice")

with HarnessDB("./agent.tofu", scope=scope) as db:
    sess = db.create_session(title="research-run")
    receipt = db.commit_frame(
        sess["session_id"],
        branch="main",
        command_id="turn-1",
        steps=[{"role": "user", "content": "Analyze COW B+Tree merge semantics"}],
        kv_puts={"stage": "planning"},
    )
    db.fork_branch(sess["session_id"], "main", "experiment-a")
    db.upsert_memory(
        sess["session_id"],
        "experiment-a",
        "mem-1",
        "COW subtree skipping makes branch diff O(changed pages)",
        embedding=[0.9, 0.1, 0.0],
    )
    hits = db.search_memory(
        sess["session_id"],
        "experiment-a",
        text="COW subtree diff",
        embedding=[0.92, 0.08, 0.0],
    )
    print(hits[0]["doc_id"])
```

## Drop-In LangGraph Checkpointer (`TofuHarnessSaver`)

Works out of the box with zero required dependencies — and automatically subclasses `langgraph.checkpoint.base.BaseCheckpointSaver` when `langgraph` is installed:

```python
from tofu_harness_db import Scope, TofuHarnessSaver

with TofuHarnessSaver("./langgraph.tofu", scope=Scope("acme", "alice")) as checkpointer:
    # Drop directly into LangGraph: graph = builder.compile(checkpointer=checkpointer)
    cfg = {"configurable": {"thread_id": "thread-1", "checkpoint_ns": ""}}
    cfg = checkpointer.put(cfg, {"id": "cp-1", "v": 1, "channel_values": {"step": 1}}, {"source": "loop"}, {})

    # Superpowers PostgresSaver / SqliteSaver don't have:
    checkpointer.fork_thread("thread-1", from_checkpoint_id="cp-1", new_thread_branch="alt-branch")
    hits = checkpointer.search_thread_memory("thread-1", query="rollback plan", branch="alt-branch")
    report = checkpointer.merge_branch("thread-1", src="alt-branch", dst="main", policy="abort")
```

## Drop-In Agent SDK Session (`TofuAgentSession`)

```python
from tofu_harness_db import HarnessDB, Scope, TofuAgentSession

with HarnessDB("./session.tofu", scope=Scope(1, 1)) as db:
    session = TofuAgentSession(db, session_id="run-001")
    session.record_turn("user", "Charge invoice #42")

    # Executes at most once across process crashes & DB reopens:
    charge = session.execute_tool_idempotent(
        call_id="call_charge_42",
        tool_name="stripe_charge",
        args={"invoice_id": 42, "amount_cents": 1999},
        fn=lambda args: {"status": "paid", "invoice_id": args["invoice_id"]},
    )

    alt = session.fork("what-if-refund")
    alt.remember("note-1", "Customer asked about partial refund", embedding=[0.1, 0.9, 0.0])
    recovery = session.recover()
    print(recovery.completed_tool_calls.keys())
```

## Running Tests & Verification

```bash
python3 build_ext.py --offline
PYTHONPATH=python pytest -v
cargo clippy --offline --manifest-path Cargo.toml --all-targets -- -D warnings
```

## License

Dual-licensed under `MIT OR Apache-2.0`.
