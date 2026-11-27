"""Positive control for the local-capacity refusal source guard."""

import pytest

from tests.meta import test_hardware_never_limits_work as hardware_guard


pytestmark = pytest.mark.unit


def test_local_capacity_refusal_still_trips_the_guard(monkeypatch):
    path = 'lib/example_local_admission.py'
    monkeypatch.setattr(hardware_guard, 'RUNTIME_SOURCES', [path])
    monkeypatch.setattr(
        hardware_guard, '_runtime_text',
        lambda _path: 'raise RuntimeError("too many concurrent local tasks")',
    )
    with pytest.raises(AssertionError, match=path):
        hardware_guard.test_no_local_capacity_refusal_messages()
