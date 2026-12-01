"""Shared Rust ``tofu-channel-stdio-link`` fixture for channel conformance tests.

Resolves the binary from ``TOFU_CHANNEL_STDIO_LINK_BIN``, the repository's
release output, or ``PATH``; otherwise builds it offline with Cargo into
pytest's temporary root so all stdio conformance tests run against Rust with
zero Python fallback.
"""
from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import pytest

from lib.channels.protocol import rust_stdio
from lib.channels.protocol.rust_stdio import LINK_BIN_ENV

_ROOT = Path(__file__).resolve().parents[3]
_CRATE = _ROOT / 'packages' / 'tofu-channel-stdio'


def _cargo() -> str | None:
    found = shutil.which('cargo')
    if found:
        return found
    for home in (os.environ.get('CARGO_HOME'), str(Path.home() / '.cargo')):
        if home and (Path(home) / 'bin' / 'cargo').is_file():
            return str(Path(home) / 'bin' / 'cargo')
    return None


@pytest.fixture(scope='session')
def compiled_link_binary(tmp_path_factory) -> Path:
    given = os.environ.get(LINK_BIN_ENV)
    if given and os.path.isfile(given) and os.access(given, os.X_OK):
        return Path(given).resolve()
    release = rust_stdio._RELEASE_BINARY
    if release.is_file() and os.access(release, os.X_OK):
        return release.resolve()
    packaged = shutil.which('tofu-channel-stdio-link')
    if packaged and os.path.isfile(packaged) and os.access(packaged, os.X_OK):
        return Path(packaged).resolve()
    cargo = _cargo()
    if cargo is None:
        pytest.skip(f'{LINK_BIN_ENV} is unset and cargo is unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-channel-stdio-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '--bin', 'tofu-channel-stdio-link'],
        cwd=_CRATE,
        check=True,
        env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    return (target / 'debug' / 'tofu-channel-stdio-link').resolve()


@pytest.fixture
def rust_stdio_link(compiled_link_binary, monkeypatch) -> str:
    binary = str(compiled_link_binary)
    monkeypatch.setenv(LINK_BIN_ENV, binary)
    return binary
