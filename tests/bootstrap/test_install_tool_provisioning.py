#!/usr/bin/env python3
"""install.sh provisions the search + text CLI set into the launch env.

The uv fast path used to only DETECT ripgrep/fd and warn (the conda path
installed them in its own step), so a uv install launched Tofu without `rg`
or `fd`: search_files/find_files silently fell back to grep/Python and the
model-facing run_command guidance named binaries that did not exist. These
specs pin the single shared provisioning step and exercise its release-tool
installer against a local archive — no network, no real tool download.
"""
from __future__ import annotations

import os
import re
import shlex
import shutil
import subprocess
import tarfile
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit

_ROOT = Path(__file__).resolve().parents[2]
_INSTALL_SH = _ROOT / 'install.sh'


def _installer_text() -> str:
    return _INSTALL_SH.read_text(encoding='utf-8')


def _function(text: str, name: str) -> str:
    """Extract one top-level bash function by name (closing brace at column 0)."""
    match = re.search(rf'^{re.escape(name)}\(\) \{{.*?^\}}$', text, re.M | re.S)
    assert match, f'{name}() not found in install.sh'
    return match.group(0)


def _step_845(text: str) -> str:
    head, sep, tail = text.partition('Step 8.45: Search + text CLI set')
    assert sep, 'install.sh lost the shared search + text tool step'
    return tail.partition('Step 8.47')[0]


def test_installer_provisions_required_search_tools_on_both_paths():
    step = _step_845(_installer_text())
    assert 'BurntSushi/ripgrep/releases/download/${_RG_VER}' in step
    assert '"ripgrep" "rg"' in step
    assert 'sharkdp/fd/releases/download/v${_FD_VER}' in step
    assert '"fd" "fd"' in step
    # Missing rg/fd is an install failure, not a degradation notice.
    assert 'Required search tool(s) missing' in step
    assert "fail \"Required search tool(s) missing" in step


def test_uv_path_no_longer_treats_search_tools_as_optional():
    text = _installer_text()
    assert 'search falls back to grep/Python' not in text
    assert 'rg / fd are performance optimizations' not in text
    assert 'Optional: apt install fd-find' not in text


def test_release_tool_installs_from_a_local_archive(tmp_path):
    """The shipped helper downloads, extracts, smoke-tests and installs into
    the env bin — the mechanism rg/fd now share with sd/goawk/miller."""
    package = tmp_path / 'probe-1.0'
    package.mkdir()
    probe = package / 'tofuprobe'
    probe.write_text(
        '#!/bin/sh\n'
        '[ "$1" = "--version" ] && { echo "tofuprobe 1.0"; exit 0; }\n'
        'exit 1\n',
        encoding='utf-8')
    probe.chmod(0o755)
    archive = tmp_path / 'probe.tar.gz'
    with tarfile.open(archive, 'w:gz') as handle:
        handle.add(package, arcname='probe-1.0')

    bin_dir = tmp_path / 'env bin'
    text = _installer_text()
    functions = '\n\n'.join(
        _function(text, name)
        for name in ('_tofu_dl', '_tofu_install_release_tool'))
    script = (
        'set -euo pipefail\n'
        "ok() { printf 'OK %s\\n' \"$*\"; }\n"
        "info() { printf 'INFO %s\\n' \"$*\"; }\n"
        "warn() { printf 'WARN %s\\n' \"$*\"; }\n"
        f'_TOOL_BIN_DIR={shlex.quote(str(bin_dir))}\n'
        f'{functions}\n'
        f'_tofu_install_release_tool probe tofuprobe '
        f'{shlex.quote(f"file://{archive}")}\n'
        f'{shlex.quote(str(bin_dir / "tofuprobe"))} --version\n'
    )
    completed = subprocess.run(
        ['bash', '-c', script], capture_output=True, text=True,
        timeout=120, env=os.environ.copy())

    assert completed.returncode == 0, completed.stderr
    installed = bin_dir / 'tofuprobe'
    assert installed.is_file() and os.access(installed, os.X_OK)
    assert 'installed' in completed.stdout


def test_release_tool_reports_failure_when_no_source_and_no_system_copy(tmp_path):
    """The helper must return non-zero so the required-tool gate can name the
    remedy; a warn-only return is what let uv installs ship without rg."""
    text = _installer_text()
    functions = '\n\n'.join(
        _function(text, name)
        for name in ('_tofu_dl', '_tofu_install_release_tool'))
    script = (
        'set -euo pipefail\n'
        "ok() { :; }\n"
        "info() { :; }\n"
        "warn() { :; }\n"
        f'_TOOL_BIN_DIR={shlex.quote(str(tmp_path / "bin"))}\n'
        f'{functions}\n'
        '_tofu_install_release_tool missing tofu-absent-probe '
        '\"file:///nonexistent/tofu-absent-probe.tar.gz\" || echo "RC=$?"\n'
    )
    completed = subprocess.run(
        ['bash', '-c', script], capture_output=True, text=True,
        timeout=120, env=os.environ.copy())

    assert completed.returncode == 0, completed.stderr
    assert 'RC=1' in completed.stdout


def test_release_tool_accepts_the_debian_fdfind_name(tmp_path):
    """Debian ships fd as `fdfind`; a blocked download must still satisfy the
    required-tool gate when the OS package is installed."""
    fake_bin = tmp_path / 'fake-bin'
    fake_bin.mkdir()
    fdfind = fake_bin / 'fdfind'
    fdfind.write_text('#!/bin/sh\necho "fdfind 10.5.2"\n', encoding='utf-8')
    fdfind.chmod(0o755)

    text = _installer_text()
    functions = '\n\n'.join(
        _function(text, name)
        for name in ('_tofu_dl', '_tofu_install_release_tool'))
    script = (
        'set -euo pipefail\n'
        "ok() { printf 'OK %s\\n' \"$*\"; }\n"
        "info() { :; }\n"
        "warn() { :; }\n"
        f'_TOOL_BIN_DIR={shlex.quote(str(tmp_path / "bin"))}\n'
        f'{functions}\n'
        '_tofu_install_release_tool fd fd '
        '"file:///nonexistent/fd.tar.gz"\n'
    )
    env = dict(os.environ)
    # Keep system utilities available (curl/mktemp/find/tar) but never the
    # developer's env bin, where a real `fd` would shadow the fixture.
    if shutil.which('fd', path=f'/usr/bin{os.pathsep}/bin'):
        pytest.skip('host has a system fd; the fdfind-only shape is unavailable')
    env['PATH'] = f'{fake_bin}{os.pathsep}/usr/bin{os.pathsep}/bin'
    completed = subprocess.run(
        ['bash', '-c', script], capture_output=True, text=True,
        timeout=120, env=env)

    assert completed.returncode == 0, completed.stderr
    assert 'using the system copy' in completed.stdout
    assert 'fdfind' in completed.stdout