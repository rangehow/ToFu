"""Comprehensive tests for the pure-Rust PyO3 `tofu_harness_db` native extension & async SDK."""

from __future__ import annotations

import asyncio
import secrets
from pathlib import Path

import pytest

from tofu_harness_db import (
    AsyncHarnessDB,
    BranchConflictError,
    HarnessDB,
    HarnessDbError,
    IdempotencyConflictError,
    NativeHarnessDb,
    NotFoundError,
    Scope,
    hash_json,
)


def test_native_sync_crud_multitenant_isolation_and_exceptions(tmp_path: Path) -> None:
    db_path = tmp_path / "crud.tofu"
    scope_a = Scope(tenant_id=1, owner_id=1)
    scope_b = Scope(tenant_id=2, owner_id=1)

    with HarnessDB(db_path, scope=scope_a) as db:
        assert not db.is_closed
        assert len(db.store_uuid) == 36

        s1 = db.create_session("sess-1", title="Tenant 1 Session", metadata={"env": "test"})
        assert s1["session_id"] == "sess-1"
        assert s1["default_branch"] == "main"
        assert db.get_session("sess-1")["title"] == "Tenant 1 Session"
        assert len(db.list_sessions()) == 1

        # Multi-tenant isolation: scope_b MUST NOT see scope_a's session!
        db_b = db.with_scope(scope_b)
        assert db_b.list_sessions() == []
        with pytest.raises(NotFoundError):
            db_b.get_session("sess-1")
        # Closing a non-owning scoped view must NOT close parent handle.
        db_b.close()
        assert not db.is_closed

        # Duplicate session -> BranchConflictError
        with pytest.raises(BranchConflictError):
            db.create_session("sess-1")

        # Commit atomic frame with idempotency command_id & CAS generation fencing
        receipt1 = db.commit_frame(
            "sess-1",
            "main",
            command_id="cmd-1",
            steps=[
                {
                    "step_id": "st-1",
                    "role": "user",
                    "content": "hello rust",
                    "tool_calls": [
                        {
                            "call_id": "tc-1",
                            "tool_name": "lookup",
                            "arguments": {"b": 2, "a": 1},
                        }
                    ],
                }
            ],
            kv_puts={"phase": "init", "count": 1},
        )
        assert receipt1["steps_appended"] == 1
        assert receipt1["step_ids"] == ["st-1"]
        step = db.get_step("sess-1", "main", "st-1")
        assert step["tool_calls"][0]["args_hash"] == hash_json({"a": 1, "b": 2})

        # Exact replay returns cached receipt with zero duplicate steps
        receipt1_replay = db.commit_frame(
            "sess-1",
            "main",
            command_id="cmd-1",
            steps=[
                {
                    "step_id": "st-1",
                    "role": "user",
                    "content": "hello rust",
                    "tool_calls": [
                        {
                            "call_id": "tc-1",
                            "tool_name": "lookup",
                            "arguments": {"a": 1, "b": 2},
                        }
                    ],
                }
            ],
            kv_puts={"phase": "init", "count": 1},
        )
        assert receipt1_replay == receipt1
        assert len(db.list_steps("sess-1", "main")) == 1

        # Conflicting payload with same command_id -> IdempotencyConflictError
        with pytest.raises(IdempotencyConflictError):
            db.commit_frame(
                "sess-1",
                "main",
                command_id="cmd-1",
                steps=[{"role": "user", "content": "mutated payload"}],
            )

        # Stale expected_branch_generation -> BranchConflictError
        with pytest.raises(BranchConflictError):
            db.commit_frame(
                "sess-1",
                "main",
                expected_branch_generation=0,
                kv_puts={"phase": "stale"},
            )

        # KV point read & listing
        assert db.get_kv("sess-1", "main", "phase") == "init"
        assert db.get_kv("sess-1", "main", "missing") is None
        assert db.list_kv("sess-1", "main") == {"count": 1, "phase": "init"}

        # Missing step -> NotFoundError
        with pytest.raises(NotFoundError):
            db.get_step("sess-1", "main", "no-such-step")

        # Delete session cleans up cleanly
        db.delete_session("sess-1")
        with pytest.raises(NotFoundError):
            db.get_session("sess-1")

    assert db.is_closed
    with pytest.raises(HarnessDbError):
        db.list_sessions()


def test_64_branch_cow_fork_isolated_hybrid_search_and_3way_merge(tmp_path: Path) -> None:
    db_path = tmp_path / "cow64.tofu"
    scope = Scope("enterprise", "agent-fleet")

    with HarnessDB(db_path, scope=scope, durability="normal") as db:
        db.create_session("fleet-1", title="64-branch parallel exploration")
        db.commit_frame(
            "fleet-1",
            "main",
            steps=[{"role": "system", "content": "Root prompt for exploration"}],
            kv_puts={"shared_key": "base_value", "winner": "undecided"},
            memory_upserts=[
                {
                    "id": "mem_base",
                    "namespace": "facts",
                    "text": "Copy-on-write B+Tree root sharing gives instant branch forks",
                    "embedding": [1.0, 0.0, 0.0, 0.0],
                    "metadata": {"origin": "main"},
                }
            ],
        )

        # Fork 64 parallel COW branches in O(1)
        for idx in range(64):
            info = db.fork_branch("fleet-1", "main", f"exp_{idx:02d}", metadata={"idx": idx})
            assert info["branch"] == f"exp_{idx:02d}"
            assert info["parent_branch"] == "main"
            assert info["step_count"] == 1

        branches = db.list_branches("fleet-1")
        assert len(branches) == 65  # main + 64 forks

        # Mutate branch exp_07 and exp_42 independently (steps + KV + hybrid BM25+Vector memory)
        db.commit_frame(
            "fleet-1",
            "exp_07",
            steps=[{"role": "assistant", "content": "Branch 07 discovered Rust SIMD path"}],
            kv_puts={"branch_07_flag": True, "winner": "exp_07"},
        )
        db.upsert_memory(
            "fleet-1",
            "exp_07",
            "mem_07",
            "Pure Rust HNSW vector retrieval with cosine distance on branch 07",
            namespace="facts",
            embedding=[0.0, 1.0, 0.0, 0.0],
            metadata={"branch": "exp_07"},
        )

        db.commit_frame(
            "fleet-1",
            "exp_42",
            steps=[{"role": "assistant", "content": "Branch 42 discovered Merkle cursor speedup"}],
            kv_puts={"branch_42_flag": True, "winner": "exp_42"},
        )
        db.upsert_memory(
            "fleet-1",
            "exp_42",
            "mem_42",
            "BLAKE3 Merkle context cursor eliminates prefix scans on branch 42",
            namespace="facts",
            embedding=[0.0, 0.0, 1.0, 0.0],
            metadata={"branch": "exp_42"},
        )

        # Verify strict branch isolation across BM25 + HNSW hybrid search!
        hits_07 = db.search_memory(
            "fleet-1", "exp_07", text="HNSW vector cosine", embedding=[0.0, 0.99, 0.01, 0.0]
        )
        assert hits_07[0]["doc_id"] == "mem_07"
        assert all(h["doc_id"] != "mem_42" for h in hits_07)

        hits_42 = db.search_memory(
            "fleet-1", "exp_42", text="BLAKE3 Merkle cursor", embedding=[0.0, 0.01, 0.99, 0.0]
        )
        assert hits_42[0]["doc_id"] == "mem_42"
        assert all(h["doc_id"] != "mem_07" for h in hits_42)

        hits_main = db.search_memory("fleet-1", "main", text="BLAKE3 HNSW")
        assert all(h["doc_id"] not in ("mem_07", "mem_42") for h in hits_main)

        # Structural COW diff proves exact delta
        diff_07 = db.diff_branches("fleet-1", "main", "exp_07")
        assert len(diff_07["steps_added"]) == 1
        assert [m["id"] for m in diff_07["memories_added"]] == ["mem_07"]
        assert diff_07["kv_added"] == {"branch_07_flag": True}
        assert diff_07["kv_modified"]["winner"] == {
            "old_value": "undecided",
            "new_value": "exp_07",
        }

        # 1. Fast-forward merge exp_07 -> main
        merge1 = db.merge_branch("fleet-1", "exp_07", "main", policy="abort")
        assert merge1["merged"] is True
        assert merge1["fast_forward"] is True
        assert db.get_kv("fleet-1", "main", "winner") == "exp_07"

        # 2. Divergent 3-way merge exp_42 -> main with abort policy detects KV conflict on "winner"
        merge_abort = db.merge_branch("fleet-1", "exp_42", "main", policy="abort")
        assert merge_abort["merged"] is False
        assert any(
            c["domain"] == "kv" and c["key"] == "winner" for c in merge_abort["conflicts"]
        )

        # 3. Divergent 3-way merge exp_42 -> main with source_wins succeeds and merges BOTH
        #    steps, KV, AND transactional BM25+HNSW hybrid memories cleanly!
        merge_win = db.merge_branch("fleet-1", "exp_42", "main", policy="source_wins")
        assert merge_win["merged"] is True
        assert merge_win["fast_forward"] is False
        assert db.get_kv("fleet-1", "main", "winner") == "exp_42"
        assert db.get_kv("fleet-1", "main", "branch_07_flag") is True
        assert db.get_kv("fleet-1", "main", "branch_42_flag") is True

        # Both exp_07 and exp_42 memories are now live & searchable in main's hybrid index!
        main_07 = db.search_memory("fleet-1", "main", text="HNSW vector cosine", embedding=[0.0, 1.0, 0.0, 0.0])
        main_42 = db.search_memory("fleet-1", "main", text="BLAKE3 Merkle cursor", embedding=[0.0, 0.0, 1.0, 0.0])
        assert main_07[0]["doc_id"] == "mem_07"
        assert main_42[0]["doc_id"] == "mem_42"

        # Delete a non-default branch with CAS generation check
        b0 = db.get_branch("fleet-1", "exp_00")
        with pytest.raises(BranchConflictError):
            db.delete_branch("fleet-1", "exp_00", expected_generation=b0["generation"] + 99)
        db.delete_branch("fleet-1", "exp_00", expected_generation=b0["generation"])
        with pytest.raises(NotFoundError):
            db.get_branch("fleet-1", "exp_00")

        # Memory deletion works cleanly
        assert db.delete_memory("fleet-1", "main", "mem_07") is True
        assert db.delete_memory("fleet-1", "main", "mem_07") is False
        db.sync()


def test_certified_o_delta_context_read_over_200_steps_and_compaction(tmp_path: Path) -> None:
    db_path = tmp_path / "context.tofu"
    scope = Scope("acme", "context-test")

    with HarnessDB(db_path, scope=scope, durability="normal") as db:
        db.create_session("long-run")

        # Commit 200 steps in batches
        for batch in range(10):
            steps = [
                {"role": "assistant", "content": f"Step {batch * 20 + i}"}
                for i in range(20)
            ]
            db.commit_frame("long-run", "main", steps=steps)

        # Initial read without cursor performs verified full rebuild
        full = db.read_context_since("long-run", "main", cursor=None)
        assert full["full_rebuild"] is True
        assert full["steps_scanned"] == 200
        assert len(full["steps"]) == 200
        cursor_200 = full["cursor"]
        assert cursor_200["total_steps"] == 200

        # Append 20 more steps -> O(delta) certified continuation scans ONLY the 20 new steps!
        db.commit_frame(
            "long-run",
            "main",
            steps=[{"role": "assistant", "content": f"Step {200 + i}"} for i in range(20)],
        )
        delta = db.read_context_since("long-run", "main", cursor=cursor_200)
        assert delta["full_rebuild"] is False
        assert delta["steps_scanned"] == 20
        assert len(delta["steps"]) == 20
        assert delta["steps"][0]["ordinal"] == 200
        assert delta["steps"][-1]["ordinal"] == 219

        # Reading again at exact tip scans ZERO steps!
        tip = db.read_context_since("long-run", "main", cursor=delta["cursor"])
        assert tip["full_rebuild"] is False
        assert tip["steps_scanned"] == 0
        assert tip["steps"] == []

        # Compaction rotates epoch_id -> old cursor safely falls back to verified full rebuild!
        comp = db.compact_history("long-run", "main", 180, "Summary of steps 0..180")
        assert comp["role"] == "compaction"
        rebuilt = db.read_context_since("long-run", "main", cursor=delta["cursor"])
        assert rebuilt["full_rebuild"] is True
        assert rebuilt["steps"][0]["role"] == "compaction"
        assert len(rebuilt["steps"]) == 40  # compaction node + ordinals 181..219


def test_async_harness_db_concurrent_asyncio_gather(tmp_path: Path) -> None:
    async def _run() -> None:
        db_path = tmp_path / "async.tofu"
        scope = Scope("async-tenant", "worker")

        async with await AsyncHarnessDB.open(db_path, scope=scope, durability="normal") as db:
            await db.create_session("async-sess")
            await db.commit_frame(
                "async-sess",
                "main",
                steps=[{"role": "system", "content": "seed"}],
            )

            branch_names = [f"worker_{i:02d}" for i in range(16)]
            await asyncio.gather(
                *(db.fork_branch("async-sess", "main", b) for b in branch_names)
            )

            async def _worker(idx: int, branch: str) -> str:
                await db.commit_frame(
                    "async-sess",
                    branch,
                    steps=[{"role": "assistant", "content": f"concurrent turn {idx}"}],
                    kv_puts={"worker_idx": idx},
                )
                await db.upsert_memory(
                    "async-sess",
                    branch,
                    f"doc_{idx}",
                    f"Unique concurrent finding token_{idx} in Rust async worker",
                    embedding=[float(idx == j) for j in range(16)],
                )
                hits = await db.search_memory(
                    "async-sess",
                    branch,
                    text=f"token_{idx}",
                    embedding=[float(idx == j) for j in range(16)],
                    limit=5,
                )
                return hits[0]["doc_id"]

            results = await asyncio.gather(
                *(_worker(i, b) for i, b in enumerate(branch_names))
            )
            assert results == [f"doc_{i}" for i in range(16)]

            await db.sync()

    asyncio.run(_run())


def test_artifacts_encryption_backup_restore_and_verify_offline(tmp_path: Path) -> None:
    key_hex = secrets.token_hex(32)
    wrong_key_hex = secrets.token_hex(32)
    data_dir = tmp_path / "enc_store"
    backup_dir = tmp_path / "backup"
    restored_dir = tmp_path / "restored"
    scope = Scope("sec", "vault")

    payload = b"\x00\x01\x02BINARY_PDF_CHUNK" * 2048

    with HarnessDB(
        data_dir, scope=scope, durability="strict", encryption_key_hex=key_hex
    ) as db:
        db.create_session("sec-sess")
        db.commit_frame(
            "sec-sess",
            "main",
            steps=[{"role": "user", "content": "classified prompt"}],
        )

        # Raw bytes artifact (zero base64 overhead) + content-addressed dedup
        art1 = db.put_artifact(payload, mime_type="application/pdf", metadata={"page": 1})
        art2 = db.put_artifact(payload, mime_type="application/pdf", metadata={"page": 2})
        assert art1["blob_id"] == art2["blob_id"]
        assert db.get_artifact(art1["artifact_id"]) == payload
        assert db.get_artifact_ref(art1["artifact_id"])["byte_len"] == len(payload)

        cp_rep = db.checkpoint_storage()
        assert cp_rep["durable_sequence"] > 0
        gc_rep = db.collect_garbage()
        assert gc_rep["reachable_blocks"] >= 0
        bkp_rep = db.backup_incremental(backup_dir)
        assert bkp_rep["store_uuid"] == db.store_uuid

    # Wrong key fails closed!
    with pytest.raises(HarnessDbError):
        HarnessDB(data_dir, scope=scope, encryption_key_hex=wrong_key_hex)

    # Invalid hex / durability fail closed with HarnessDbError
    with pytest.raises(HarnessDbError):
        NativeHarnessDb.open(str(tmp_path / "bad_dur"), durability="invalid")
    with pytest.raises(HarnessDbError):
        NativeHarnessDb.open(str(tmp_path / "bad_key"), encryption_key_hex="not-hex")

    # Offline Shadow-VFS verify & restore with correct encryption key
    verify = HarnessDB.verify_offline(data_dir, encryption_key_hex=key_hex)
    assert verify["valid_control_slots"] >= 1
    assert verify["blobs_verified"] >= 1

    restore = HarnessDB.restore_backup(
        backup_dir, restored_dir, encryption_key_hex=key_hex
    )
    assert restore["files_restored"] >= 1

    with HarnessDB(restored_dir, scope=scope, encryption_key_hex=key_hex) as restored:
        assert restored.get_artifact(art1["artifact_id"]) == payload
        steps = restored.list_steps("sec-sess", "main")
        assert len(steps) == 1
        assert steps[0]["content"] == "classified prompt"
        pack_rep = restored.pack_segments()
        assert pack_rep["blocks_packed"] >= 0

    salvage_dir = tmp_path / "salvaged"
    salvage_rep = HarnessDB.salvage_offline(
        restored_dir, salvage_dir, encryption_key_hex=key_hex
    )
    assert salvage_rep["branches_salvaged"] >= 1


def test_scope_validation() -> None:
    s = Scope(tenant_id=1, owner_id=99)
    assert s.tenant_id == "1"
    assert s.owner_id == "99"
    assert s.to_dict() == {"tenant_id": "1", "owner_id": "99"}

    with pytest.raises(ValueError):
        Scope(tenant_id="", owner_id="u1")
    with pytest.raises(ValueError):
        Scope(tenant_id="t1", owner_id="bad\x00id")
    with pytest.raises(TypeError):
        Scope(tenant_id=True, owner_id=1)  # type: ignore[arg-type]

