"""tests/desktop/test_desktop_windows_dpi.py — crisp Windows UI at 125/150/200%.

Owner report: the Windows desktop surface looked "resolution blurry" under
display scaling. A DPI-unaware process is bitmap-stretched by Windows, which
softens every glyph and image; a per-monitor-v2 process renders at the
monitor's device scale. This suite pins the two halves of the fix:

* **The executable manifest** — `desktop/windows.manifest` declares
  `PerMonitorV2, PerMonitor` plus the legacy `true/pm` fallback, and
  `tofu.spec` embeds it in the Windows EXE. The manifest is the only
  declaration that exists before the PyInstaller bootloader/Python starts.
* **The tk scale anchor** — `_tk_theme.apply_dpi_scale()` reads the window's
  real monitor DPI (`GetDpiForWindow`) and sets `tk scaling` before widgets
  are built, so fonts, `px()` geometry and generated bitmaps all use the
  same scale. Off Windows it must be a no-op: other platforms keep their
  current rendering.
* **The fallback ladder** — PMv2 → per-monitor → system, with each result
  checked. The old code returned unconditionally after a failed
  `SetProcessDpiAwareness`, skipping the last-resort `SetProcessDPIAware`.

The real Windows render (a screenshot at 125/150/200%) cannot run on the
headless Linux CI host; the executable-manifest gate in
`.github/workflows/build-desktop.yml` and the runtime `dpi:` log line are how
a real Windows build/run proves it.
"""

from __future__ import annotations

import ast
import os
import sys
import types
import unittest
import xml.etree.ElementTree as ET
from unittest import mock

import pytest

_REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
if _REPO not in sys.path:
    sys.path.insert(0, _REPO)

pytestmark = pytest.mark.unit

_NS = {
    'asm': 'urn:schemas-microsoft-com:asm.v1',
    'asm3': 'urn:schemas-microsoft-com:asm.v3',
    'compat': 'urn:schemas-microsoft-com:compatibility.v1',
    'ws2005': 'http://schemas.microsoft.com/SMI/2005/WindowsSettings',
    'ws2016': 'http://schemas.microsoft.com/SMI/2016/WindowsSettings',
}


def _src(rel):
    with open(os.path.join(_REPO, rel), encoding='utf-8') as source:
        return source.read()


def _theme():
    import desktop._tk_theme as theme
    return theme


class WindowsManifestTest(unittest.TestCase):
    """The PE manifest is the declaration Windows honors before any code."""

    def _manifest(self):
        return ET.parse(os.path.join(_REPO, 'desktop', 'windows.manifest')).getroot()

    def test_declares_per_monitor_v2_with_a_per_monitor_fallback(self):
        value = self._manifest().find('.//ws2016:dpiAwareness', _NS)
        self.assertIsNotNone(value, 'dpiAwareness is absent — Windows treats '
                                    'the process as DPI-unaware')
        self.assertEqual(value.text.strip(), 'PerMonitorV2, PerMonitor')

    def test_declares_the_legacy_per_monitor_setting(self):
        value = self._manifest().find('.//ws2005:dpiAware', _NS)
        self.assertIsNotNone(value, 'the legacy Windows 7/8.1 dpiAware setting '
                                    'is absent')
        self.assertEqual(value.text.strip(), 'true/pm')

    def test_keeps_common_controls_and_supported_os(self):
        """Replacing PyInstaller's default manifest must not drop its two
        other jobs: visual styles and the supportedOS compatibility list."""
        root = self._manifest()
        controls = [
            node for node in root.findall('.//asm:assemblyIdentity', _NS)
            if node.get('name') == 'Microsoft.Windows.Common-Controls'
        ]
        self.assertEqual(len(controls), 1,
                         'Common Controls v6 dependency was dropped')
        supported = root.findall('.//compat:supportedOS', _NS)
        self.assertGreaterEqual(len(supported), 1,
                                'supportedOS declarations were dropped')

    def test_tofu_spec_embeds_the_manifest(self):
        source = _src('tofu.spec')
        self.assertIn("_exe_manifest = None\nif sys.platform == 'win32':",
                      source, 'the manifest must stay Windows-only')
        self.assertIn("os.path.join(ROOT, 'desktop', 'windows.manifest')",
                      source)
        tree = ast.parse(source)
        calls = [
            node for node in ast.walk(tree)
            if isinstance(node, ast.Call)
            and getattr(node.func, 'id', None) == 'EXE'
        ]
        self.assertTrue(calls, 'tofu.spec no longer constructs the EXE')
        keywords = {kw.arg for kw in calls[0].keywords}
        self.assertIn('manifest', keywords,
                      'the Windows EXE no longer receives the DPI manifest')


class _Call:
    """A fake DLL function that records calls and can fail."""

    def __init__(self, result=0, error=None):
        self.result = result
        self.error = error
        self.calls = []

    def __call__(self, *args, **kwargs):
        self.calls.append((args, kwargs))
        if self.error is not None:
            raise self.error
        return self.result


class _Dll:
    def __init__(self, **members):
        self.__dict__.update(members)


class _Api:
    def __init__(self, *, pm=(0, None), shcore=(0, None), legacy=(1, None),
                 dpi_window=(0, None), dpi_system=(0, None), getdc=0,
                 device_caps=(0, None), thread_context=(None, None),
                 contexts_equal=0, process_level=(0, None)):
        self.user32 = _Dll(
            SetProcessDpiAwarenessContext=_Call(*pm),
            SetProcessDPIAware=_Call(*legacy),
            GetDpiForWindow=_Call(*dpi_window),
            GetDpiForSystem=_Call(*dpi_system),
            GetThreadDpiAwarenessContext=_Call(*thread_context),
            AreDpiAwarenessContextsEqual=_Call(contexts_equal),
            GetProcessDPIAware=_Call(1),
            GetDC=_Call(getdc),
            ReleaseDC=_Call(1),
        )
        self.shcore = _Dll(
            SetProcessDpiAwareness=_Call(*shcore),
            GetProcessDpiAwareness=(
                process_level if callable(process_level)
                else _Call(*process_level)),
        )
        self.gdi32 = _Dll(GetDeviceCaps=_Call(*device_caps))


class EnsureDpiAwarenessFallbackTest(unittest.TestCase):
    """PMv2 → per-monitor → system, checking every HRESULT/BOOL."""

    def _run(self, api):
        theme = _theme()
        logs = []
        with mock.patch.object(theme.sys, 'platform', 'win32'), \
                mock.patch.object(theme, '_windows_api', return_value=api):
            theme.ensure_dpi_awareness(logs.append)
        return api, logs

    def test_pm_v2_success_does_not_touch_the_fallbacks(self):
        api, _ = self._run(_Api(pm=(1, None)))
        self.assertEqual(len(api.user32.SetProcessDpiAwarenessContext.calls), 1)
        self.assertEqual(api.shcore.SetProcessDpiAwareness.calls, [])
        self.assertEqual(api.user32.SetProcessDPIAware.calls, [])

    def test_per_monitor_success_stops_there(self):
        api, _ = self._run(_Api(pm=(0, None), shcore=(0, None)))
        self.assertEqual(len(api.shcore.SetProcessDpiAwareness.calls), 1)
        self.assertEqual(api.user32.SetProcessDPIAware.calls, [])

    def test_failed_per_monitor_falls_through_to_system(self):
        """The old unconditional return after SetProcessDpiAwareness left the
        process DPI-unaware when that call returned E_ACCESSDENIED."""
        api, _ = self._run(_Api(
            pm=(0, None),
            shcore=(-2147024891, None),  # E_ACCESSDENIED
            legacy=(1, None),
        ))
        self.assertEqual(len(api.user32.SetProcessDPIAware.calls), 1,
                         'a failed per-monitor call must reach the last resort')

    def test_every_level_failing_is_logged_not_raised(self):
        api, logs = self._run(_Api(
            pm=(0, RuntimeError('no PMv2')),
            shcore=(0, OSError('no shcore')),
            legacy=(0, OSError('no user32')),
        ))
        self.assertTrue(any('Could not set DPI awareness' in line
                            for line in logs), logs)

    def test_off_windows_is_a_noop(self):
        theme = _theme()
        logs = []
        probe = mock.Mock()
        with mock.patch.object(theme.sys, 'platform', 'linux'), \
                mock.patch.object(theme, '_windows_api', probe):
            theme.ensure_dpi_awareness(logs.append)
        probe.assert_not_called()
        self.assertEqual(logs, [])


class ProcessDpiAwarenessLabelTest(unittest.TestCase):
    """The desktop.log line must name the effective context."""

    def _run(self, api):
        theme = _theme()
        with mock.patch.object(theme.sys, 'platform', 'win32'), \
                mock.patch.object(theme, '_windows_api', return_value=api):
            return theme.process_dpi_awareness()

    def test_per_monitor_v2_from_the_thread_context(self):
        self.assertEqual(self._run(_Api(
            thread_context=(-4, None), contexts_equal=1)), 'per-monitor-v2')

    def test_per_monitor_from_the_process_level_fallback(self):
        def _process_level(_process, target):
            target._obj.value = 2
            return 0

        self.assertEqual(self._run(_Api(
            thread_context=(None, RuntimeError('missing')),
            process_level=_process_level)), 'per-monitor')

    def test_off_windows_is_not_applicable(self):
        theme = _theme()
        with mock.patch.object(theme.sys, 'platform', 'linux'):
            self.assertEqual(theme.process_dpi_awareness(), 'n/a')


class _Tk:
    def __init__(self, root=None):
        self.calls = []
        self.root = root

    def call(self, *args):
        self.calls.append(args)
        if self.root is not None and args[:2] == ('tk', 'scaling'):
            self.root.fpixels = args[2] * 72


class _ScaleRoot:
    def __init__(self, dpi, initial_fpixels=96):
        self.dpi = dpi
        self.fpixels = initial_fpixels
        self.tk = _Tk(self)

    def winfo_id(self):
        return 1234

    def winfo_fpixels(self, _unit):
        return self.fpixels


class ApplyDpiScaleTest(unittest.TestCase):
    """At every Windows scale, tk's point→pixel factor follows the monitor."""

    def _run(self, dpi, platform='win32'):
        theme = _theme()
        root = _ScaleRoot(dpi)
        logs = []
        with mock.patch.object(theme.sys, 'platform', platform), \
                mock.patch.object(theme, '_win_dpi_for_window',
                                  return_value=dpi), \
                mock.patch.object(theme, 'process_dpi_awareness',
                                  return_value='per-monitor-v2'):
            scale = theme.apply_dpi_scale(root, logs.append)
        return root, scale, logs

    def test_125_percent(self):
        root, scale, _ = self._run(120)
        self.assertEqual(root.tk.calls, [('tk', 'scaling', 120 / 72.0)])
        self.assertAlmostEqual(scale, 1.25, places=3)

    def test_150_percent(self):
        root, scale, logs = self._run(144)
        self.assertEqual(root.tk.calls, [('tk', 'scaling', 2.0)])
        self.assertAlmostEqual(scale, 1.5, places=3)
        self.assertTrue(any(
            'awareness=per-monitor-v2 monitor_dpi=144 tk_dpi_before=96 '
            'tk_dpi=144 scale=1.50' in line for line in logs), logs)

    def test_200_percent(self):
        root, scale, _ = self._run(192)
        self.assertEqual(root.tk.calls, [('tk', 'scaling', 192 / 72.0)])
        self.assertAlmostEqual(scale, 2.0, places=3)

    def test_off_windows_keeps_existing_scale_and_sets_nothing(self):
        theme = _theme()
        root = _ScaleRoot(96)
        probe = mock.Mock()
        with mock.patch.object(theme.sys, 'platform', 'linux'), \
                mock.patch.object(theme, '_win_dpi_for_window', probe):
            scale = theme.apply_dpi_scale(root, lambda _msg: None)
        probe.assert_not_called()
        self.assertEqual(root.tk.calls, [])
        self.assertAlmostEqual(scale, 1.0, places=3)


class MonitorDpiLadderTest(unittest.TestCase):
    """GetDpiForWindow → GetDpiForSystem → GetDeviceCaps, never raises."""

    def _run(self, api):
        theme = _theme()
        with mock.patch.object(theme.sys, 'platform', 'win32'), \
                mock.patch.object(theme, '_windows_api', return_value=api):
            return theme._win_dpi_for_window(_ScaleRoot(96))

    def test_get_dpi_for_window_wins(self):
        self.assertEqual(self._run(_Api(dpi_window=(144, None))), 144)

    def test_system_dpi_fallback(self):
        self.assertEqual(self._run(_Api(
            dpi_window=(0, None), dpi_system=(120, None))), 120)

    def test_device_caps_fallback(self):
        self.assertEqual(self._run(_Api(
            dpi_window=(0, None), dpi_system=(0, None),
            getdc=99, device_caps=(192, None))), 192)

    def test_unknown_dpi_is_zero_not_an_exception(self):
        self.assertEqual(self._run(_Api(
            dpi_window=(0, RuntimeError('missing')),
            dpi_system=(0, RuntimeError('missing')),
            getdc=0)), 0)


class _FakeLogoImage:
    def __init__(self):
        self.size = None

    def convert(self, _mode):
        return self

    def resize(self, size, _resample):
        self.size = size
        return self


class LogoDeviceScaleTest(unittest.TestCase):
    """The logo is a logical size; Windows gets a device-resolution bitmap."""

    def _load(self, platform, scale):
        theme = _theme()
        image = _FakeLogoImage()
        fake_pil = types.ModuleType('PIL')
        fake_pil.Image = types.SimpleNamespace(
            open=lambda _path: image, LANCZOS=1)
        fake_pil.ImageTk = types.SimpleNamespace(
            PhotoImage=lambda img, master=None: img)
        root = types.SimpleNamespace()
        with mock.patch.dict(sys.modules, {
                'PIL': fake_pil,
                'PIL.Image': fake_pil.Image,
                'PIL.ImageTk': fake_pil.ImageTk,
        }), mock.patch.object(theme.sys, 'platform', platform), \
                mock.patch.object(theme, 'ui_scale', return_value=scale), \
                mock.patch.object(theme.os.path, 'isfile', return_value=True):
            result = theme.load_logo_photo(root, size=44)
        return result, image.size

    def test_windows_doubles_the_bitmap_at_200_percent(self):
        _, size = self._load('win32', 2.0)
        self.assertEqual(size, (88, 88))

    def test_windows_uses_the_fractional_scale(self):
        _, size = self._load('win32', 1.5)
        self.assertEqual(size, (66, 66))

    def test_non_windows_keeps_the_existing_one_x_asset(self):
        _, size = self._load('linux', 2.0)
        self.assertEqual(size, (44, 44),
                         'the Windows bitmap fix must not change other platforms')


class WindowOwnerWiringTest(unittest.TestCase):
    """Every native window must anchor the scale before building widgets."""

    def test_every_window_owner_calls_apply_dpi_scale(self):
        for rel in ('desktop/_tk_host.py', 'desktop/role_window.py',
                    'desktop/connect_ui.py', 'desktop/post_install.py'):
            self.assertIn('apply_dpi_scale', _src(rel), rel)
