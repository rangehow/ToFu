"""Comprehensive tests for `TofuAgentSession` (Agent SDK durable session & tool-receipt adapter)."""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

from tofu_harness_db import (
    FrontierRecoveryReport,
    HarnessDB,
    IdempotencyConflictError,
    Scope,
    TofuAgentSession,
)


def test_agent_session_idempotent_tool_execution_across_crash_and_reopen(
    tmp_path: Path,
) -> None:
    db_path = tmp_path / "agent_crash.tofu"
    scope = Scope(tenant_id=1, owner_id=42)
    execution_log: list[dict] = []

    def charge_card(args: dict) -> dict:
        execution_log.append(args)
        return {"tx_id": f"tx_{len(execution_log)}", "charged_cents": args["amount_cents"]}

    # Run 1: record user turn + execute side-effecting tool + commit completed receipt
    with HarnessDB(db_path, scope=scope) as db1:
        sess1 = TofuAgentSession(db1, session_id="order-session-1", title="Checkout Agent")
        r1 = sess1.record_turn(
            "user",
            "Please charge my card $42.00 for invoice #101",
            command_id="turn-user-1",
        )
        assert r1["steps_appended"] == 1

        res1 = sess1.execute_tool_idempotent(
            call_id="call_charge_101",
            tool_name="charge_card",
            args={"invoice_id": 101, "amount_cents": 4200},
            fn=charge_card,
            idempotency_key="idem-invoice-101",
            record_step=True,
        )
        assert res1 == {"tx_id": "tx_1", "charged_cents": 4200}
        assert len(execution_log) == 1

    # Simulated crash & process restart: reopen fresh DB handle from disk!
    with HarnessDB(db_path, scope=scope) as db2:
        sess2 = TofuAgentSession(db2, session_id="order-session-1")

        # Inspect durable frontier recovery report first
        report = sess2.recover()
        assert isinstance(report, FrontierRecoveryReport)
        assert "call_charge_101" in report.completed_tool_calls
        assert report.completed_tool_calls["call_charge_101"]["output"] == res1
        assert report.unresolved_tool_calls == []
        assert report["total_steps"] == 2  # user turn + tool step

        # Replay exact same tool call -> MUST skip `charge_card` and return cached result!
        res2 = sess2.execute_tool_idempotent(
            call_id="call_charge_101",
            tool_name="charge_card",
            args={"amount_cents": 4200, "invoice_id": 101},  # reordered keys -> same canonical BLAKE3!
            fn=charge_card,
            idempotency_key="idem-invoice-101",
        )
        assert res2 == res1
        assert len(execution_log) == 1  # CRITICAL: tool ran ONCE, NEVER twice!

        # Replaying same call_id with tampered args fails closed!
        with pytest.raises(IdempotencyConflictError):
            sess2.execute_tool_idempotent(
                call_id="call_charge_101",
                tool_name="charge_card",
                args={"invoice_id": 101, "amount_cents": 9999},
                fn=charge_card,
            )
        assert len(execution_log) == 1


def test_agent_session_mid_tool_crash_surfaces_outcome_unknown(tmp_path: Path) -> None:
    db_path = tmp_path / "mid_crash.tofu"
    scope = Scope("acme", "reconcile-bot")

    def crashing_external_api(_args: dict) -> dict:
        raise RuntimeError("Simulated hard crash after external network call")

    with HarnessDB(db_path, scope=scope) as db1:
        sess1 = TofuAgentSession(db1, session_id="crash-mid-tool")
        with pytest.raises(RuntimeError, match="Simulated hard crash"):
            sess1.execute_tool_idempotent(
                call_id="call_wire_transfer",
                tool_name="wire_transfer",
                args={"to": "acct-9", "usd": 500},
                fn=crashing_external_api,
            )

    # Reopen after crash: durable Intent MUST be surfaced as OutcomeUnknown!
    with HarnessDB(db_path, scope=scope) as db2:
        sess2 = TofuAgentSession(db2, session_id="crash-mid-tool")
        report = sess2.recover()
        assert len(report.unresolved_tool_calls) == 1
        unresolved = report.unresolved_tool_calls[0]
        assert unresolved["record"]["call_id"] == "call_wire_transfer"
        assert unresolved["record"]["state"]["kind"] == "intent"
        assert unresolved["disposition"] == "outcome_unknown"

        # Explicit reconciliation clears the unresolved call into completed_tool_calls
        sess2.record_tool_completion(
            "call_wire_transfer",
            "wire_transfer",
            {"to": "acct-9", "usd": 500},
            {"confirmed": True, "bank_ref": "BR-77"},
        )
        reconciled = sess2.recover()
        assert reconciled.unresolved_tool_calls == []
        assert reconciled.completed_tool_calls["call_wire_transfer"]["output"]["bank_ref"] == "BR-77"


def test_agent_session_fork_remember_recall_and_async_tool(tmp_path: Path) -> None:
    db_path = tmp_path / "fork_mem.tofu"
    scope = Scope("acme", "planner")

    with HarnessDB(db_path, scope=scope) as db:
        main = TofuAgentSession(db, session_id="plan-1")
        main.record_turn("user", "Design a zero-SQLite embedded agent database")
        main.remember(
            "core-fact",
            "tofu-engine uses content-addressed COW B+Trees and hash-chained WAL",
            embedding=[1.0, 0.0, 0.0],
            metadata={"topic": "storage"},
        )

        # O(1) COW fork returns a brand-new TofuAgentSession bound to the forked branch
        alt = main.fork("hypothesis-hnsw")
        assert alt.session_id == main.session_id
        assert alt.branch == "hypothesis-hnsw"

        alt.record_turn(
            "assistant",
            "Add transactional HNSW vector index inside the same COW B+Tree",
            tool_calls=[{"call_id": "tc-hnsw", "tool_name": "bench", "arguments": {"dim": 128}}],
        )
        alt.remember(
            "hnsw-fact",
            "HNSW vector postings fork in O(1) alongside BM25 inverted lists",
            embedding=[0.0, 1.0, 0.0],
            metadata={"topic": "index"},
        )

        # Recall is strictly branch-isolated
        alt_hits = alt.recall("HNSW vector", embedding=[0.0, 1.0, 0.0], limit=5)
        assert alt_hits[0]["doc_id"] == "hnsw-fact"
        assert all(h["doc_id"] != "hnsw-fact" for h in main.recall("HNSW vector"))

        # Async idempotent tool execution on forked branch
        async_calls = 0

        async def async_tool(args: dict) -> dict:
            nonlocal async_calls
            async_calls += 1
            await asyncio.sleep(0.005)
            return {"latency_us": 42, "dim": args["dim"]}

        async def _run_async() -> None:
            r_a = await alt.aexecute_tool_idempotent(
                "call_async_bench", "bench_hnsw", {"dim": 128}, async_tool
            )
            r_b = await alt.aexecute_tool_idempotent(
                "call_async_bench", "bench_hnsw", {"dim": 128}, async_tool
            )
            assert r_a == r_b == {"latency_us": 42, "dim": 128}
            assert async_calls == 1

        asyncio.run(_run_async())

        # Merge winning hypothesis back into main
        merge = main.merge_from("hypothesis-hnsw")
        assert merge["merged"] is True
        assert main.recall("HNSW vector", embedding=[0.0, 1.0, 0.0])[0]["doc_id"] == "hnsw-fact"


def test_agent_session_zero_arg_tool_idem_key_dedup_failure_and_time_travel(
    tmp_path: Path,
) -> None:
    db_path = tmp_path / "agent_extra.tofu"
    scope = Scope("acme", "ops")
    runs = 0

    def zero_arg_ping() -> dict:
        nonlocal runs
        runs += 1
        return {"pong": runs}

    def deterministic_fail(_args: dict) -> dict:
        raise ValueError("insufficient_balance")

    with HarnessDB(db_path, scope=scope) as db:
        sess = TofuAgentSession(db, session_id="ops-1")
        out1 = sess.execute_tool_idempotent(
            "call_ping_1", "ping", {"v": 1}, zero_arg_ping, idempotency_key="idem-ping"
        )
        # Retry with a NEW call_id but SAME idempotency_key still reuses durable output!
        out2 = sess.execute_tool_idempotent(
            "call_ping_2", "ping", {"v": 1}, zero_arg_ping, idempotency_key="idem-ping"
        )
        assert out1 == out2 == {"pong": 1}
        assert runs == 1

        # record_failure=True logs deterministic failure instead of unresolved Intent
        with pytest.raises(ValueError, match="insufficient_balance"):
            sess.execute_tool_idempotent(
                "call_fail_1",
                "debit",
                {"usd": 1000},
                deterministic_fail,
                record_failure=True,
            )
        report = sess.recover()
        assert report.unresolved_tool_calls == []
        assert len(report.failed_tool_calls) == 1
        assert "insufficient_balance" in report.failed_tool_calls[0]["state"]["error"]

        # Checkpoint + time_travel_fork + KV + certified context continuation
        sess.record_turn("user", "turn 0")
        sess.set_kv("stage", "before_cp")
        cp = sess.checkpoint(state={"cursor": 1}, checkpoint_id="cp-safe")
        sess.record_turn("assistant", "turn 1 on main")
        sess.set_kv("stage", "after_cp")

        rewound = sess.time_travel_fork(cp["checkpoint_id"], "rewound")
        assert rewound.get_kv("stage") == "before_cp"
        assert len(rewound.list_steps()) == 1
        assert sess.get_kv("stage") == "after_cp"
        assert len(sess.list_steps()) == 2

