"""Single-path Rust vertical cutover tests for `tofu-conversation-sync-cli`."""
from __future__ import annotations

import json
import subprocess

import pytest

from lib.conversation_sync import (
    _rust_bridge,
    cursor,
    snapshot_admission,
    tool_results,
    workspace,
)

pytestmark = pytest.mark.unit


def test_cli_single_shot_subcommand_roundtrips_cursor():
    cli = _rust_bridge.resolve_cli_bin()
    payload = json.dumps({
        "action": "encode_cursor",
        "conversation_id": "conv-cli",
        "user_id": "7",
        "sequence": 42,
        "epoch": "0123456789abcdef",
        "digest": "fedcba9876543210",
    })
    proc = subprocess.run(
        [cli, "cursor", "--json", payload],
        capture_output=True, text=True, check=True,
    )
    encoded = json.loads(proc.stdout)
    assert isinstance(encoded, str) and encoded.startswith("c2.")
    decoded = cursor.decode_cursor("conv-cli", 7, encoded)
    assert decoded == cursor.ReplayPosition(42, "0123456789abcdef", "fedcba9876543210")


def test_rust_bridge_fails_closed_when_cli_missing():
    original_bin = _rust_bridge._explicit_bin
    try:
        _rust_bridge.set_cli_bin("/nonexistent/tofu-conversation-sync-cli-missing")
        with pytest.raises(RuntimeError, match="not executable"):
            _rust_bridge.call("cursor", {"action": "is_lineage_value", "value": "0123456789abcdef"})
    finally:
        _rust_bridge.set_cli_bin(original_bin or None)


def test_rust_domain_engines_snapshot_admission_tool_results_and_workspace():
    adm = snapshot_admission.ConversationSnapshotAdmission(max_active=2)
    first = adm.enter(user_id=1, conversation_id="c-1", page_id="p-1", representation="full")
    assert first.allowed is True and first.lease is not None
    assert adm.active_count() == 1
    overlap = adm.enter(user_id=1, conversation_id="c-1", page_id="p-1", representation="full")
    assert overlap.allowed is False and overlap.lease is None
    adm.release(first.lease)
    assert adm.active_count() == 0

    big = "a" * 5000
    lazy = tool_results.turns_with_lazy_tool_results(
        [
            {
                "turnId": "t1",
                "conversationId": "c-1",
                "status": "completed",
                "projectionRevision": 3,
                "projection": {
                    "segments": [{"type": "tool_use", "id": "call-1", "roundRef": "call-1"}],
                    "toolRounds": [
                        {
                            "toolName": "read_files",
                            "toolCallId": "call-1",
                            "status": "done",
                            "toolContent": big,
                            "result": {"content": big, "ok": True},
                        }
                    ],
                },
            }
        ],
        conversation_id="c-1",
        owner_scope="owner-1",
    )
    tr = lazy[0]["projection"]["toolRounds"][0]
    assert "toolContent" not in tr
    assert tr["_snapshotToolResult"]["roundIndex"] == 0
    assert tr["_snapshotToolResult"]["projectionRevision"] == 3
    assert tr["_snapshotToolResult"]["chars"] == 5000

    path = workspace._workspace_path("conv-1", 7)
    assert workspace.is_conversation_workspace(str(path), "conv-1", 7) is True
    assert workspace.is_conversation_workspace("/etc/passwd", "conv-1", 7) is False
