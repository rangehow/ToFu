"""20-line drop-in LangGraph checkpointer + O(1) COW time-travel + hybrid memory demo."""

from __future__ import annotations

import tempfile
from tofu_harness_db import Scope, TofuHarnessSaver

with tempfile.TemporaryDirectory() as tmpdir, TofuHarnessSaver(
    f"{tmpdir}/agent.tofu", scope=Scope(tenant_id="acme", owner_id="alice")
) as saver:
    cfg = {"configurable": {"thread_id": "research-42", "checkpoint_ns": ""}}
    cfg = saver.put(cfg, {"id": "cp_1", "v": 1, "channel_values": {"plan": "draft"}}, {"step": 1}, {})
    saver.add_thread_memory("research-42", "m1", "PostgreSQL lacks O(1) COW branching", embedding=[1.0, 0.0, 0.0])
    cfg = saver.put(cfg, {"id": "cp_2", "v": 1, "channel_values": {"plan": "risky"}}, {"step": 2}, {})

    # Time-travel back to cp_1 in O(1) without touching main!
    saver.fork_thread("research-42", from_checkpoint_id="cp_1", new_thread_branch="safe_plan")
    alt_cfg = {"configurable": {"thread_id": "research-42", "checkpoint_ns": "", "branch": "safe_plan"}}
    saver.put(alt_cfg, {"id": "cp_2_safe", "v": 1, "channel_values": {"plan": "verified"}}, {"step": 2}, {})
    saver.add_thread_memory("research-42", "m2", "Use COW snapshots for safe rollback", embedding=[0.9, 0.1, 0.0], branch="safe_plan")

    print("main latest:", saver.get_tuple({"configurable": {"thread_id": "research-42"}}).checkpoint["channel_values"])
    print("alt  latest:", saver.get_tuple(alt_cfg).checkpoint["channel_values"])
    print("alt  memory:", [h["doc_id"] for h in saver.search_thread_memory("research-42", "COW rollback", embedding=[0.9, 0.1, 0.0], branch="safe_plan")])
