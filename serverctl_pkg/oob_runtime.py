"""Out-of-band repair runtime adapter (SELF-REPAIR O4)."""
from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
import subprocess
from typing import Any

from serverctl_pkg import oob_relay
from serverctl_pkg._rust_bridge import call as _rust_call

CREATORS = {
    'kimi-k3': 'moonshot',
    'kimi-k3.1-pro': 'moonshot',
    'kimi-k3.1-pro-m17': 'moonshot',
    'glm-5.3': 'zhipu',
    'glm-5.3-flash': 'zhipu',
    'deepseek-v4.1-flash': 'deepseek',
    'deepseek-v4.1-flash-m17': 'deepseek',
}
DEFAULT_MODEL = 'kimi-k3.1-pro-m17'
REPAIR_TOOL_SPECS = ('project', 'read_files', 'background', 'todo')


def routing_envelope(
    *,
    base_url: str = oob_relay.SANDBOX_BASE_URL,
    model: str = DEFAULT_MODEL,
    key_hint: str = 'configured',
    protocol: str = 'openai',
) -> dict[str, Any]:
    return _rust_call(
        'serverctl_oob_runtime_routing_envelope',
        {'base_url': base_url, 'model': model, 'key_hint': key_hint, 'protocol': protocol},
    )


@dataclass
class PinnedRuntime:
    """The pinned installed Tofu runtime (a wheel/venv from a gate-passed commit)."""

    root: Path
    commit: str

    @property
    def python(self) -> Path:
        return self.root / 'venv' / 'bin' / 'python3'

    def argv(self, *, prompt: Path, output: Path, workspace: Path, routing: Path) -> list[str]:
        return list(
            _rust_call(
                'serverctl_oob_runtime_pinned_argv',
                {
                    'python': str(self.python),
                    'prompt': str(prompt),
                    'output': str(output),
                    'workspace': str(workspace),
                    'routing': str(routing),
                },
            )
        )

    def doctor(self) -> tuple[bool, str]:
        if not self.python.exists():
            return False, f'pinned runtime missing: {self.python}'
        result = subprocess.run(
            [str(self.python), '-I', '-m', 'tofu_agent', 'doctor'],
            capture_output=True, text=True, timeout=60,
        )
        return result.returncode == 0, (result.stdout + result.stderr).strip()[:200]


@dataclass
class OpenCodeRuntime:
    """The installed opencode harness with the fixed recovery agent."""

    binary: Path

    def argv(self, *, prompt: Path, output: Path, workspace: Path) -> list[str]:
        return list(
            _rust_call(
                'serverctl_oob_runtime_opencode_argv',
                {'binary': str(self.binary), 'prompt': str(prompt), 'output': str(output)},
            )
        )

    def doctor(self) -> tuple[bool, str]:
        if not self.binary.exists():
            return False, f'opencode missing: {self.binary}'
        result = subprocess.run(
            [str(self.binary), '--version'], capture_output=True, text=True, timeout=30,
        )
        return result.returncode == 0, result.stdout.strip()[:200]


def select_runtime(primary, fallback):
    """The pinned Tofu runtime when its doctor passes; otherwise opencode."""
    ok, _detail = primary.doctor()
    return primary if ok else fallback


__all__ = ['CREATORS', 'DEFAULT_MODEL', 'OpenCodeRuntime', 'PinnedRuntime',
           'REPAIR_TOOL_SPECS', 'routing_envelope', 'select_runtime']
