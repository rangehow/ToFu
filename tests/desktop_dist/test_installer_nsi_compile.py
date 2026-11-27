"""tests/desktop_dist/test_installer_nsi_compile.py — the makensis compile gate.

The template's REAL syntax gate: render the installer with genuine
wrap-time art and a stub payload, then let makensis judge.
A rendered template that does not compile is a broken release pipeline —
and 32-bit Windows apps cannot run on this box's wine (SIGSYS), so the
compiler verdict is the strongest runtime-free gate available.

Skipped (not failed) when makensis is not provisioned — e.g. a minimal
CI runner without the desktop toolchain.

Run:  pytest tests/desktop_dist/test_installer_nsi_compile.py -q
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from lib.desktop_dist import installer_art, winbuilder as wb

pytestmark = pytest.mark.unit

_ROOT = Path(__file__).resolve().parent.parent.parent


def _makensis() -> str | None:
    override = os.environ.get('TOFU_MAKENSIS', '').strip()
    if override and os.path.isfile(override):
        return override
    for cand in (
        shutil.which('makensis'),
        str(_ROOT / 'data' / 'desktop_toolchain' / 'cache' / 'tools'
            / 'bin' / 'makensis'),
    ):
        if cand and os.path.isfile(cand):
            return cand
    return None


def _stub_payload(tmp_path, tgt) -> Path:
    """The payload's shape: exe, _internal/, and the generated app icon
    the wrapper takes from it."""
    from PIL import Image
    payload = tmp_path / 'payload'
    icons = payload / '_internal' / 'static' / 'icons'
    icons.mkdir(parents=True)
    (payload / tgt['exe']).write_bytes(b'MZ stub')
    (payload / '_internal' / 'x.txt').write_text('x')
    Image.new('RGBA', (32, 32), (200, 160, 90, 255)).save(icons / 'tofu.ico')
    return payload


@pytest.fixture(scope='module')
def makensis():
    exe = _makensis()
    if exe is None:
        pytest.skip('makensis not provisioned on this box')
    return exe


def test_rendered_template_compiles(makensis, tmp_path):
    # Exercise the local entry point with real art and compiler, but a stub
    # payload. Spaces must survive both argv and the rendered NSIS script.
    payload = _stub_payload(tmp_path / 'frozen app', wb._TARGETS['full'])
    output = tmp_path / 'local installers'
    proc = subprocess.run(
        [sys.executable, '-m', 'lib.desktop_dist.winbuilder',
         '--payload-dir', str(payload), '--output-dir', str(output)],
        cwd=_ROOT, env=dict(os.environ, TOFU_MAKENSIS=makensis),
        capture_output=True, text=True, timeout=600)
    assert proc.returncode == 0, proc.stderr
    version = (_ROOT / 'VERSION').read_text().strip()
    out_exe = output / f'Tofu-Setup-{version}-win64.exe'
    assert list(output.iterdir()) == [out_exe]
    with out_exe.open('rb') as f:
        assert f.read(2) == b'MZ'
    assert str(out_exe) == proc.stdout.strip()



def test_diag_variant_compiles(makensis, tmp_path):
    """The TOFU_DIAG seam (2026-08-06 measurement build) is dead text to
    the production compile gate above — without compiling WITH the
    define, a syntax error inside the ifdef branches would only surface
    when someone builds the diagnostic installer mid-incident."""
    tgt = wb._TARGETS['full']
    payload = _stub_payload(tmp_path, tgt)
    art_dir = tmp_path / 'art'
    installer_art.render(str(art_dir),
                         wb._NSI_TARGETS['full']['app_name'], '0.16.0')
    out_exe = tmp_path / 'setup-diag.exe'
    nsi = wb._render_nsi('0.16.0', str(payload), str(out_exe), 'full',
                         art_dir=str(art_dir))
    script = tmp_path / 'installer.nsi'
    script.write_text(nsi, encoding='utf-8')
    proc = subprocess.run(
        [makensis, '-V2', '-DTOFU_DIAG=1', str(script)],
        capture_output=True, text=True, timeout=600)
    assert proc.returncode == 0, (
        'DIAG rendering failed to compile:\n'
        f'{proc.stdout[-2000:]}\n{proc.stderr[-2000:]}')
    assert out_exe.is_file() and out_exe.stat().st_size > 0
