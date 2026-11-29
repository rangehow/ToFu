"""A Chinese Windows must decode Tofu's own UTF-8 state, not the ANSI code page.

Owner report: startup **phase 5/9 Storage recovery** died with
``UnicodeDecodeError: 'gbk' codec can't decode byte 0x94 in position 24637``.
Every Tofu writer stores UTF-8; the failing reader used the process default
encoding, which on a Chinese Windows is cp936. ``PYTHONUTF8`` cannot help: the
PyInstaller bootloader pins ``utf8_mode=0`` and ignores the variable in the
shipped exe (verified by freezing a probe and running it under a cp936 locale).

The fix lives at the process boundary — the executable manifest declares
``activeCodePage=UTF-8`` (Windows 10 1903+), so ``GetACP()`` returns 65001 and
every locale-defaulted text open in the frozen server decodes UTF-8. Readers of
user project files already pass ``errors='replace'``, so a legacy GBK file
degrades to mojibake rather than raising.
"""

from __future__ import annotations

import os
import xml.etree.ElementTree as ET

import pytest

pytestmark = pytest.mark.unit

_REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
_WS2019 = 'http://schemas.microsoft.com/SMI/2019/WindowsSettings'


def _manifest_root():
    return ET.parse(os.path.join(_REPO, 'desktop', 'windows.manifest')).getroot()


def _windows_settings():
    root = _manifest_root()
    settings = root.find(
        '{urn:schemas-microsoft-com:asm.v3}application/'
        '{urn:schemas-microsoft-com:asm.v3}windowsSettings')
    assert settings is not None, 'manifest lost its windowsSettings block'
    return settings


def test_the_executable_declares_the_utf8_active_code_page():
    value = _windows_settings().findtext(f'{{{_WS2019}}}activeCodePage')
    assert value == 'UTF-8', (
        'without activeCodePage=UTF-8 a cp936 Windows decodes every '
        'locale-defaulted read of Tofu-owned UTF-8 state as GBK')


def test_the_utf8_code_page_keeps_the_dpi_and_long_path_settings():
    """Supplying one windowsSettings child must not silently drop the others."""
    settings = _windows_settings()
    assert settings.findtext('{http://schemas.microsoft.com/SMI/2016/WindowsSettings}'
                             'dpiAwareness')
    assert settings.findtext('{http://schemas.microsoft.com/SMI/2016/WindowsSettings}'
                             'longPathAware') == 'true'


def test_the_spec_embeds_the_manifest_in_the_windows_exe():
    with open(os.path.join(_REPO, 'tofu.spec'), encoding='utf-8') as source:
        spec = source.read()
    assert "os.path.join(ROOT, 'desktop', 'windows.manifest')" in spec
    assert 'manifest=_exe_manifest' in spec
