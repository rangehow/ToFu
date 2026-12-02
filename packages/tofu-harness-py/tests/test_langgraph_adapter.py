"""Comprehensive tests for the drop-in LangGraph `TofuHarnessSaver` adapter."""

from __future__ import annotations

import asyncio
from pathlib import Path

from tofu_harness_db import CheckpointTuple, Scope, TofuHarnessSaver


def _make_checkpoint(cp_id: str, step: int, extra: dict | None = None) -> dict:
    values = {"step": step, "messages": [f"msg-{step}"]}
    if extra:
        values.update(extra)
    return {
        "v": 1,
        "id": cp_id,
        "ts": f"2026-12-02T00:00:0{step}Z",
        "channel_values": values,
        "channel_versions": {"step": f"{step:032}.0"},
        "versions_seen": {},
    }


def test_langgraph_put_writes_get_tuple_and_list(tmp_path: Path) -> None:
    scope = Scope("lg-tenant", "graph-user")
    with TofuHarnessSaver(tmp_path / "lg.tofu", scope=scope) as saver:
        # Missing thread returns None
        assert saver.get_tuple({"configurable": {"thread_id": "missing"}}) is None

        cfg0 = {"configurable": {"thread_id": "thread-1", "checkpoint_ns": ""}}
        cfg1 = saver.put(
            cfg0,
            _make_checkpoint(
                "cp-1",
                1,
                extra={"blob": b"\xde\xad\xbe\xef", "coords": (10, 20), "tags": {"a", "b"}},
            ),
            {"source": "input", "step": 1},
            {"step": "1"},
        )
        assert cfg1["configurable"]["checkpoint_id"] == "cp-1"

        # Record pending writes (normal + special __interrupt__ channel)
        saver.put_writes(
            cfg1,
            [
                ("messages", "partial-token"),
                ("draft", (1, b"ok")),
                ("__interrupt__", {"reason": "human_approval"}),
            ],
            task_id="task-a",
            task_path="node_1",
        )
        # Re-putting non-special write with same task_id preserves first value (INSERT OR IGNORE)
        saver.put_writes(
            cfg1,
            [("messages", "should-be-ignored"), ("__interrupt__", {"reason": "updated"})],
            task_id="task-a",
            task_path="node_1",
        )

        tup1 = saver.get_tuple(cfg1)
        assert isinstance(tup1, CheckpointTuple)
        assert tup1.parent_config is None
        assert tup1.checkpoint["channel_values"]["blob"] == b"\xde\xad\xbe\xef"
        assert tup1.checkpoint["channel_values"]["coords"] == (10, 20)
        assert tup1.checkpoint["channel_values"]["tags"] == {"a", "b"}
        assert tup1.metadata == {"source": "input", "step": 1}
        assert tup1.pending_writes == [
            ("task-a", "__interrupt__", {"reason": "updated"}),
            ("task-a", "messages", "partial-token"),
            ("task-a", "draft", (1, b"ok")),
        ]

        # Chain cp-2 -> cp-3 with parent linkage
        cfg2 = saver.put(cfg1, _make_checkpoint("cp-2", 2), {"source": "loop", "step": 2}, {})
        cfg3 = saver.put(cfg2, _make_checkpoint("cp-3", 3), {"source": "loop", "step": 3}, {})

        # Subgraph namespace isolation
        sub_cfg = {"configurable": {"thread_id": "thread-1", "checkpoint_ns": "sub:1"}}
        saver.put(sub_cfg, _make_checkpoint("cp-sub-1", 1), {"source": "subgraph"}, {})

        latest_root = saver.get_tuple({"configurable": {"thread_id": "thread-1", "checkpoint_ns": ""}})
        assert latest_root is not None
        assert latest_root.checkpoint["id"] == "cp-3"
        assert latest_root.parent_config is not None
        assert latest_root.parent_config["configurable"]["checkpoint_id"] == "cp-2"

        latest_sub = saver.get_tuple(sub_cfg)
        assert latest_sub is not None
        assert latest_sub.checkpoint["id"] == "cp-sub-1"

        # list() returns newest-first with filter, before, and limit support
        root_history = list(saver.list({"configurable": {"thread_id": "thread-1", "checkpoint_ns": ""}}))
        assert [t.checkpoint["id"] for t in root_history] == ["cp-3", "cp-2", "cp-1"]

        filtered = list(
            saver.list(
                {"configurable": {"thread_id": "thread-1", "checkpoint_ns": ""}},
                filter={"source": "loop"},
            )
        )
        assert [t.checkpoint["id"] for t in filtered] == ["cp-3", "cp-2"]

        before_cp3 = list(
            saver.list(
                {"configurable": {"thread_id": "thread-1", "checkpoint_ns": ""}},
                before=cfg3,
                limit=1,
            )
        )
        assert [t.checkpoint["id"] for t in before_cp3] == ["cp-2"]

        # Monotonic get_next_version helper
        v1 = saver.get_next_version(None, "messages")
        v2 = saver.get_next_version(v1, "messages")
        assert v2 > v1


def test_langgraph_time_travel_fork_hybrid_memory_and_merge(tmp_path: Path) -> None:
    scope = Scope("lg-time-travel", "alice")
    with TofuHarnessSaver(tmp_path / "tt.tofu", scope=scope) as saver:
        cfg = {"configurable": {"thread_id": "research-thread", "checkpoint_ns": ""}}
        cfg = saver.put(cfg, _make_checkpoint("cp-1", 1), {"stage": "gather"}, {})
        saver.add_thread_memory(
            "research-thread",
            "m-base",
            "Baseline literature review on COW storage engines",
            embedding=[1.0, 0.0, 0.0],
        )
        cfg = saver.put(cfg, _make_checkpoint("cp-2", 2), {"stage": "pivot"}, {})
        # Advance main past cp-2
        cfg = saver.put(cfg, _make_checkpoint("cp-3-main", 3), {"stage": "main-end"}, {})
        saver.add_thread_memory(
            "research-thread",
            "m-main-only",
            "Main branch selected expensive full table scan strategy",
            embedding=[0.0, 1.0, 0.0],
        )

        # O(1) COW Time-travel fork from cp-2!
        fork_info = saver.fork_thread(
            "research-thread", from_checkpoint_id="cp-2", new_thread_branch="alt-plan"
        )
        assert fork_info["branch"] == "alt-plan"

        alt_cfg = {
            "configurable": {
                "thread_id": "research-thread",
                "checkpoint_ns": "",
                "branch": "alt-plan",
            }
        }
        # alt-plan starts at exact cp-2 state (never sees cp-3-main or m-main-only!)
        alt_latest = saver.get_tuple(alt_cfg)
        assert alt_latest is not None
        assert alt_latest.checkpoint["id"] == "cp-2"
        assert (
            saver.search_thread_memory(
                "research-thread", query="full table scan", branch="alt-plan"
            )
            == []
        )

        # Continue alt-plan independently
        alt_cfg = saver.put(
            alt_latest.config,
            _make_checkpoint("cp-3-alt", 3, extra={"strategy": "cow-hnsw"}),
            {"stage": "alt-end"},
            {},
        )
        saver.add_thread_memory(
            "research-thread",
            "m-alt-only",
            "Alternative branch verified O(1) COW snapshot + HNSW hybrid index",
            embedding=[0.0, 0.0, 1.0],
            branch="alt-plan",
        )

        # Verify branch-isolated hybrid search
        alt_hits = saver.search_thread_memory(
            "research-thread",
            query="HNSW hybrid index",
            embedding=[0.0, 0.0, 1.0],
            branch="alt-plan",
        )
        assert alt_hits[0]["doc_id"] == "m-alt-only"
        assert all(h["doc_id"] != "m-main-only" for h in alt_hits)

        # Diff & 3-way merge alt-plan into main
        diff = saver.diff_branches("research-thread", "main", "alt-plan")
        assert [m["id"] for m in diff["memories_added"]] == ["m-alt-only"]
        assert "m-main-only" in diff["memories_removed"]

        merge = saver.merge_branch("research-thread", "alt-plan", "main", policy="abort")
        assert merge["merged"] is True
        merged_hits = saver.search_thread_memory(
            "research-thread", query="HNSW hybrid index", embedding=[0.0, 0.0, 1.0], branch="main"
        )
        assert merged_hits[0]["doc_id"] == "m-alt-only"


def test_langgraph_async_api(tmp_path: Path) -> None:
    async def _run() -> None:
        with TofuHarnessSaver(tmp_path / "async_lg.tofu", scope=Scope(10, 20)) as saver:
            cfgs = [
                {"configurable": {"thread_id": f"async-t-{i}", "checkpoint_ns": ""}}
                for i in range(8)
            ]
            out_cfgs = await asyncio.gather(
                *(
                    saver.aput(
                        cfg,
                        _make_checkpoint(f"cp-{i}", 1),
                        {"worker": i},
                        {"step": "1"},
                    )
                    for i, cfg in enumerate(cfgs)
                )
            )
            await asyncio.gather(
                *(
                    saver.aput_writes(out_cfg, [("out", f"val-{i}")], task_id=f"t-{i}")
                    for i, out_cfg in enumerate(out_cfgs)
                )
            )
            tuples = await asyncio.gather(*(saver.aget_tuple(c) for c in out_cfgs))
            for i, tup in enumerate(tuples):
                assert tup is not None
                assert tup.checkpoint["id"] == f"cp-{i}"
                assert tup.pending_writes == [(f"t-{i}", "out", f"val-{i}")]

            listed = [item async for item in saver.alist(out_cfgs[0])]
            assert len(listed) == 1
            assert listed[0].checkpoint["id"] == "cp-0"

    asyncio.run(_run())


def test_langgraph_custom_serde_global_list_and_shared_db_lifecycle(tmp_path: Path) -> None:
    import json
    import pytest
    from tofu_harness_db import HarnessDB, NotFoundError

    class CustomObj:
        def __init__(self, label: str, weight: int) -> None:
            self.label = label
            self.weight = weight

        def __eq__(self, other: object) -> bool:
            return isinstance(other, CustomObj) and (self.label, self.weight) == (
                other.label,
                other.weight,
            )

    class MockLangGraphSerde:
        def dumps_typed(self, obj: object) -> tuple[str, bytes]:
            if isinstance(obj, CustomObj):
                return ("custom_obj", json.dumps({"l": obj.label, "w": obj.weight}).encode())
            raise TypeError(f"unsupported: {type(obj)}")

        def loads_typed(self, data: tuple[str, bytes]) -> object:
            tag, raw = data
            assert tag == "custom_obj"
            d = json.loads(raw.decode())
            return CustomObj(d["l"], d["w"])

    scope = Scope("lg-serde", "owner-1")
    with HarnessDB(tmp_path / "shared.tofu", scope=scope) as db:
        with TofuHarnessSaver(db, serde=MockLangGraphSerde()) as saver:
            c1 = saver.put(
                {"configurable": {"thread_id": "t-a", "checkpoint_ns": ""}},
                _make_checkpoint("cp-a1", 1, extra={"obj": CustomObj("alpha", 7)}),
                {"tag": "a"},
                {},
            )
            saver.put_writes(c1, [("custom_ch", CustomObj("beta", 9))], task_id="tk-1")
            saver.put(
                {"configurable": {"thread_id": "t-b", "checkpoint_ns": ""}},
                _make_checkpoint("cp-b1", 1),
                {"tag": "b"},
                {},
            )

            tup_a = saver.get_tuple(c1)
            assert tup_a is not None
            assert tup_a.checkpoint["channel_values"]["obj"] == CustomObj("alpha", 7)
            assert tup_a.pending_writes == [("tk-1", "custom_ch", CustomObj("beta", 9))]

            # list(None) enumerates checkpoints across ALL threads in scope
            all_tuples = list(saver.list(None))
            assert {t.checkpoint["id"] for t in all_tuples} == {"cp-a1", "cp-b1"}

            # Forking from a missing checkpoint raises NotFoundError
            with pytest.raises(NotFoundError):
                saver.fork_thread("t-a", "no-such-cp", "bad-fork")

        # Exiting a non-owning TofuHarnessSaver MUST keep caller's HarnessDB open!
        assert not db.is_closed
        assert len(db.list_sessions()) == 2

