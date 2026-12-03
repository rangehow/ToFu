"""``lib.lifecycle_approval`` operator-record contracts.

The historical ``serverctl.py`` approval gate was retired into Rust
``tofu ctl`` (``packages/tofu-cli/src/approval.rs``); these tests keep the
durable Python store's own admission rule, which the Rust gate consumes.
"""
from __future__ import annotations

import pytest

pytestmark = pytest.mark.unit


@pytest.fixture
def approvals(tmp_path, monkeypatch):
    from lib import lifecycle_approval as gate
    monkeypatch.setattr(gate, '_APPROVALS_FILE', str(tmp_path / 'lifecycle_approvals.json'))
    monkeypatch.setattr(gate, '_STATE_FILE', str(tmp_path / 'lifecycle_state.json'))
    for name in ('TOFU_RESTART_GATE_PASSED', 'TOFU_LIFECYCLE_GATE_PASSED'):
        monkeypatch.delenv(name, raising=False)
    return gate


def test_operator_records_accept_only_operator_provenance(approvals):
    with pytest.raises(ValueError):
        approvals.record_operator_pass('restart', {'kind': 'human-ui'})
    with pytest.raises(ValueError):
        approvals.record_operator_pass('reboot', {'kind': 'interactive-terminal'})
    assert approvals.list_records() == []
