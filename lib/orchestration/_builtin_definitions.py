"""Canonical server-authored orchestration definitions (Rust-backed)."""

from __future__ import annotations

from lib.goal_runs.contract import DEFAULT_GOAL_MAX_ITERATIONS
from lib.orchestration._role_axes import DEFAULT_ROLE_TIER
from lib.orchestration._role_personas import role_persona
from lib.orchestration._rust_bridge import call as _rust_call


def _tier(role: str) -> str:
    return role_persona(role).get('tier') or DEFAULT_ROLE_TIER


def build_blank_definition(*, name: str = 'Untitled Flow') -> dict:
    """Build an empty Studio draft through the server-owned interface."""
    return _rust_call('specs.build_blank_definition', {'name': name})


def build_autopilot_definition(*, name: str = 'Autopilot',
                               max_iterations: int = DEFAULT_GOAL_MAX_ITERATIONS,
                               worker: str = 'worker') -> dict:
    """Build the canonical Worker ⇄ Virtual User autopilot loop."""
    return _rust_call('specs.build_autopilot_definition', {
        'name': name,
        'max_iterations': int(max_iterations),
        'worker': worker,
        'worker_tier': _tier(worker),
        'vu_tier': _tier('virtual_user'),
    })


def build_fanout_definition(*, name: str = 'Fan-out → Synthesize') -> dict:
    """Build the canonical parallel research and synthesis flow."""
    return _rust_call('specs.build_fanout_definition', {
        'name': name,
        'researcher_tier': _tier('researcher'),
        'synth_tier': _tier('synthesizer'),
    })


def build_adversarial_definition(*, name: str = 'Adversarial Verify') -> dict:
    """Build the canonical produce, challenge and synthesize flow."""
    return _rust_call('specs.build_adversarial_definition', {
        'name': name,
        'coder_tier': _tier('coder'),
        'reviewer_tier': _tier('reviewer'),
        'synth_tier': _tier('synthesizer'),
    })


__all__ = [
    'build_blank_definition',
    'build_autopilot_definition',
    'build_fanout_definition',
    'build_adversarial_definition',
]
