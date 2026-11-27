"""tests/desktop/test_desktop_role_window.py — the startup role window's pure core.

The desktop app (the one Tofu node artifact) says at startup what this
machine is and keeps its node controls out of tray-only menus. Contract:
docs/modules/remote_execution.md ("Nodes and pairing").

The tk renderer cannot run on headless CI, so every FACT the window shows
comes from the pure builder (role_state_full / server_rows) and the startup
gate (should_show_at_startup):

* **Role sentence** in both languages.
* **Joined servers** — every attachment is listed with its live link
  verdict; a revoked or unreachable server is visible, the local link is not
  listed as a joined server.
* **Startup gate** — absent config key shows the window; an explicit
  "don't show" persists and is honored.
* **Tray wiring** — the launcher's tray, run against a recording pystray,
  shows the window at startup behind its gate, wires diagnostics, and has
  the "Control panel…" re-entry.
"""

import os
import sys
import unittest
from unittest import mock

import pytest

_REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
if _REPO not in sys.path:
    sys.path.insert(0, _REPO)

pytestmark = pytest.mark.unit


def _rw():
    import desktop.role_window as rw
    return rw


def _src(rel):
    with open(os.path.join(_REPO, rel), encoding='utf-8') as f:
        return f.read()


class FullRoleStateTest(unittest.TestCase):

    def test_role_sentence_declares_server_both_languages(self):
        rw = _rw()
        st = rw.role_state_full(15000, {}, (), lang='zh')
        self.assertIn('服务器', st['role'])
        st = rw.role_state_full(15000, {}, (), lang='en')
        self.assertIn('server', st['role'].lower())

    def test_server_url_uses_the_actual_port(self):
        rw = _rw()
        st = rw.role_state_full(14963, {}, (), lang='en')
        self.assertEqual(st['server_url'], 'http://127.0.0.1:14963')

    def test_joined_servers_are_listed_with_their_link_verdict(self):
        """A server this node joined is never invisible: revoked and
        unreachable links render as errors; the local link is not a
        joined server."""
        rw = _rw()
        links = [
            {'id': 'local', 'label': 'http://127.0.0.1:15000', 'local': True,
             'state': 'active', 'enabled': True, 'last_status': {'state': 'ok'}},
            {'id': 'aaaaaaaaaaaa', 'label': 'https://lab/proxy/15000',
             'local': False, 'state': 'active', 'enabled': True,
             'last_status': {'state': 'ok'}},
            {'id': 'bbbbbbbbbbbb', 'label': 'http://nas:15000', 'local': False,
             'state': 'revoked', 'enabled': False, 'last_status': {}},
            {'id': 'cccccccccccc', 'label': 'http://box:15000', 'local': False,
             'state': 'active', 'enabled': True,
             'last_status': {'state': 'unreachable'}},
        ]
        st = rw.role_state_full(15000, {}, links, lang='en')
        rows = {row['id']: row for row in st['servers']}
        self.assertEqual(set(rows), {'aaaaaaaaaaaa', 'bbbbbbbbbbbb', 'cccccccccccc'})
        self.assertEqual(rows['aaaaaaaaaaaa']['tone'], 'ok')
        self.assertEqual(rows['bbbbbbbbbbbb']['tone'], 'error')
        self.assertIn('pairing link', rows['bbbbbbbbbbbb']['text'])
        self.assertEqual(rows['cccccccccccc']['tone'], 'error')
        self.assertIn('http://nas:15000', rows['bbbbbbbbbbbb']['text'])
        self.assertEqual(rw.role_state_full(15000, {}, (), lang='en')['servers'], [])

    def test_autostart_none_means_unsupported(self):
        rw = _rw()
        self.assertIsNone(rw.role_state_full(15000, {}, (), lang='en')['autostart'])
        self.assertTrue(rw.role_state_full(15000, {}, (), lang='en',
                                           autostart=True)['autostart'])

    def test_cc_facts_pass_through(self):
        rw = _rw()
        cc = {'enabled': True, 'perms': {'allow_write': True,
                                         'allow_exec': False}}
        st = rw.role_state_full(15000, cc, (), lang='en')
        self.assertTrue(st['cc_enabled'])
        self.assertEqual(st['perms'], {'allow_write': True,
                                       'allow_exec': False})
        self.assertEqual(st['tiers'],
                         ['allow_write', 'allow_exec', 'allow_gui',
                          'allow_egress', 'allow_codex_login'])

    def test_show_flag_defaults_true_in_state(self):
        rw = _rw()
        self.assertTrue(rw.role_state_full(15000, {}, (), lang='en')
                        ['show_at_startup'])
        self.assertFalse(rw.role_state_full(15000, {}, (), show_flag=False,
                                            lang='en')['show_at_startup'])

    def test_stopped_server_is_an_error_with_its_exit_code(self):
        """2026-11-10: the server child died at boot while this panel still
        looked healthy and every click silently failed."""
        rw = _rw()
        st = rw.role_state_full(15000, {}, (), lang='zh',
                                server_state='stopped', server_exit_code=1)
        self.assertEqual(st['server_tone'], 'error')
        self.assertIn('退出码 1', st['server_detail'])
        running = rw.role_state_full(15000, {}, (), lang='en')
        self.assertEqual((running['server_tone'], running['server_detail']),
                         ('ok', ''))
        starting = rw.role_state_full(15000, {}, (), lang='en',
                                      server_state='starting')
        self.assertEqual(starting['server_tone'], 'muted')

    def test_failed_enable_shows_the_reason(self):
        rw = _rw()
        st = rw.role_state_full(15000, {'enabled': False,
                                        'error': 'boom'}, (), lang='en')
        self.assertEqual(st['cc_tone'], 'error')
        self.assertIn('boom', st['cc_text'])
        off = rw.role_state_full(15000, {}, (), lang='en')
        self.assertEqual(off['cc_tone'], 'muted')

    def test_enabled_agent_reports_its_local_link(self):
        rw = _rw()
        cases = {None: 'muted', 'ok': 'ok', 'unreachable': 'error',
                 'auth': 'error'}
        for code, tone in cases.items():
            cc = {'enabled': True,
                  'last_status': {'state': code} if code else {}}
            st = rw.role_state_full(15000, cc, (), lang='en')
            self.assertEqual(st['cc_tone'], tone, code)


class ShowAtStartupGateTest(unittest.TestCase):
    """The gate reads the agent config blob. NEUTER target: flip the
    absent-key default to False and the first test goes red — the window
    must appear for fresh installs AND for upgrades from pre-window builds
    (their config has no key either), or nobody ever learns it exists."""

    def _with_tmp_config(self, tmp, initial=None):
        import json
        path = os.path.join(tmp, 'desktop_agent.json')
        if initial is not None:
            with open(path, 'w', encoding='utf-8') as f:
                json.dump(initial, f)
        return mock.patch.dict(os.environ, {'TOFU_DESKTOP_CONFIG': path})

    def test_absent_key_shows(self):
        rw = _rw()
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            with self._with_tmp_config(tmp):
                self.assertTrue(rw.should_show_at_startup())

    def test_persisted_false_hides(self):
        rw = _rw()
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            with self._with_tmp_config(tmp, {'show_role_window': False}):
                self.assertFalse(rw.should_show_at_startup())

    def test_persist_round_trip(self):
        rw = _rw()
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            with self._with_tmp_config(tmp):
                rw.persist_show_at_startup(False)
                self.assertFalse(rw.should_show_at_startup())
                rw.persist_show_at_startup(True)
                self.assertTrue(rw.should_show_at_startup())

    def test_persist_does_not_clobber_other_keys(self):
        rw = _rw()
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            with self._with_tmp_config(tmp, {'agent_id': 'abc'}):
                rw.persist_show_at_startup(False)
                from lib.desktop_agent.config import load_config
                self.assertEqual(load_config().get('agent_id'), 'abc')


class RendererDesignRatchetTest(unittest.TestCase):
    """The 2026-08-04 redesign anchors: the window is centred and branded
    (no more tk-feather icon in the taskbar), and every tier carries its
    one-line explanation — the fact the tray never had room for. NEUTER
    target: delete a desc key from _TIER_DESC_KEYS or let one go missing
    from STRINGS."""

    def test_window_is_centered_and_branded(self):
        src = _src('desktop/role_window.py')
        self.assertIn('theme.center_on_screen(', src,
                      'the window opens wherever the WM drops it again')
        self.assertIn('theme.set_window_icon(', src,
                      'the tk-feather taskbar icon is back')

    def test_every_tier_desc_key_exists_both_languages(self):
        rw = _rw()
        import desktop._tk_theme as theme
        for tier, desc_key in rw._TIER_DESC_KEYS.items():
            self.assertIn(tier, rw._TIER_KEYS,
                          '%s has a desc but no label key' % tier)
            pair = theme.STRINGS.get(desc_key)
            self.assertIsNotNone(pair, '%s missing from STRINGS' % desc_key)
            self.assertIn('en', pair, '%s missing en' % desc_key)
            self.assertIn('zh', pair, '%s missing zh' % desc_key)

    def test_panel_uses_compact_tiles_and_a_join_action(self):
        src = _src('desktop/role_window.py')
        self.assertIn('index // 2', src,
                      'permission controls are no longer a two-column grid')
        self.assertIn("_act('join')", src,
                      'joining a server vanished from the main panel')
        self.assertIn("_act('leave'", src,
                      'leaving a server vanished from the main panel')
        self.assertIn('width=px(680)', src,
                      'the redesigned panel regressed to the cramped width')

    def test_tier_keys_cover_every_tier(self):
        rw = _rw()
        for tier in rw.role_state_full(15000, {}, (), lang='en')['tiers']:
            self.assertIn(tier, rw._TIER_KEYS,
                          '%s lost its label key' % tier)
            self.assertIn(tier, rw._TIER_DESC_KEYS,
                          '%s lost its desc key' % tier)


class _FakeMenuItem:
    def __init__(self, text, action, **options):
        self.text, self.action, self.options = text, action, options


class _FakeMenu:
    SEPARATOR = object()

    def __init__(self, *items):
        self.items = items


class _FakeIcon:
    def __init__(self, name, image, title, menu):
        self.menu = menu

    def run(self):
        pass

    def update_menu(self):
        pass


class _ExitedServer:
    def poll(self):
        return 0


class TrayWiringTest(unittest.TestCase):
    """Run the launcher's tray with a recording pystray and tk host, so the
    panel can never silently vanish: shown at startup behind its gate,
    re-entered from the tray, and its diagnostics action answers."""

    def _run_tray(self, *, show_at_startup):
        from desktop import _tk_host, launcher, role_window
        shown = []
        icons = []

        def make_icon(*args):
            icons.append(_FakeIcon(*args))
            return icons[-1]

        pystray = mock.Mock(MenuItem=_FakeMenuItem, Menu=_FakeMenu, Icon=make_icon)
        with mock.patch.dict(sys.modules, {'pystray': pystray}), \
                mock.patch.object(launcher, '_restore_cc_state', return_value=False), \
                mock.patch.object(launcher, '_load_icon', return_value=None), \
                mock.patch.object(launcher, '_check_for_update', return_value=None), \
                mock.patch.object(_tk_host, 'start', return_value=False), \
                mock.patch.object(_tk_host, 'post_or_call', side_effect=lambda fn: fn()), \
                mock.patch.object(role_window, 'should_show_at_startup',
                                  return_value=show_at_startup), \
                mock.patch.object(role_window, 'show_role_window',
                                  side_effect=lambda state_fn, actions, log: shown.append(actions)):
            launcher._run_tray(15000, _ExitedServer())
        return shown, icons[0].menu

    def test_startup_gate_decides_whether_the_window_is_offered(self):
        shown, _ = self._run_tray(show_at_startup=True)
        self.assertEqual(len(shown), 1, 'the role window is never offered at startup')
        shown, _ = self._run_tray(show_at_startup=False)
        self.assertEqual(shown, [], 'a persisted "don\'t show" is ignored')

    def test_tray_control_panel_reopens_the_window(self):
        import desktop._tk_theme as theme
        _, menu = self._run_tray(show_at_startup=False)
        label = theme.t('desktop.tray.controlPanel', theme.detect_lang())
        entry = [item for item in menu.items
                 if isinstance(item, _FakeMenuItem) and item.text == label]
        self.assertEqual(len(entry), 1, 'the tray lost the Control-panel re-entry')
        shown = []
        from desktop import _tk_host, role_window
        with mock.patch.object(_tk_host, 'post_or_call', side_effect=lambda fn: fn()), \
                mock.patch.object(role_window, 'show_role_window',
                                  side_effect=lambda state_fn, actions, log: shown.append(actions)):
            entry[0].action(None, entry[0])
        self.assertEqual(len(shown), 1)

    def test_window_wires_the_copy_diag_action(self):
        """Debugging a dead link on a machine with no shell access needs the
        evidence pack (routes / candidates / verdicts / log tail) one click
        away. NEUTER: drop the action or the button and this goes red.
        """
        (actions,), _ = self._run_tray(show_at_startup=True)
        self.assertIn('copy_diag', actions, 'the window lost its diagnostics action')
        report = self._diag_report_for_one_joined_server(actions['copy_diag'])
        self.assertIn('server Lab: url=https://lab.example', report)
        self.assertIn('secret=set (13 chars)', report)
        self.assertNotIn('tok_SECRET123', report)
        self.assertIn('link-ready', report)
        self.assertIn('build revision: ' + 'a' * 40, report,
                      'the bundle revision is missing from diagnostics')

    def _diag_report_for_one_joined_server(self, copy_diag):
        import tempfile
        from desktop import launcher

        class _Links:
            def statuses(self):
                return [{'id': 'lab', 'last_status': {'state': 'ok'}}]

        record = {'id': 'lab', 'label': 'Lab', 'url': 'https://lab.example',
                  'candidates': [], 'state': 'active', 'secret': 'tok_SECRET123'}
        with tempfile.TemporaryDirectory() as scratch:
            log_path = os.path.join(scratch, 'desktop.log')
            with open(log_path, 'w', encoding='utf-8') as handle:
                handle.write('link-ready\n')
            with mock.patch.object(launcher, '_LOG_PATH', log_path), \
                    mock.patch.object(launcher, '_node_links', return_value=_Links()), \
                    mock.patch('lib.desktop_agent.config.attachments',
                               return_value=[record]), \
                    mock.patch('lib.desktop_agent.config.config_path',
                               return_value=os.path.join(scratch, 'node.json')), \
                    mock.patch('lib.runtime.build_identity.build_revision',
                               return_value='a' * 40):
                return copy_diag()


class _TkWidget(mock.Mock):
    """Record ttk construction, placement and activation without a display."""

    @staticmethod
    def create(parent, **options):
        widget = _TkWidget()
        widget.parent = parent
        widget.options = options
        widget.config.side_effect = lambda **options: widget.options.update(options)
        widget.winfo_children.return_value = []
        return widget

    def invoke(self):
        self.options['command']()


@pytest.fixture
def diagnostic_panel(monkeypatch):
    from desktop import _tk_host, _tk_theme as theme, role_window

    root = mock.Mock()
    parent = mock.Mock()
    widgets = []
    cards = []

    def make_widget(*args, **kwargs):
        widget = _TkWidget.create(*args, **kwargs)
        widgets.append(widget)
        return widget

    def make_card(parent, _palette):
        card = _TkWidget.create(parent)
        cards.append(card)
        return card

    class TclError(Exception):
        pass

    ttk = mock.Mock(Frame=make_widget, Label=make_widget, Button=make_widget)
    tk = mock.Mock(ttk=ttk, Toplevel=mock.Mock(return_value=root), TclError=TclError)
    monkeypatch.setitem(sys.modules, 'tkinter', tk)
    monkeypatch.setattr(_tk_host, 'parent_or_none', lambda: parent)
    monkeypatch.setattr(role_window, '_OPEN', {'root': None, 'refresh': None})
    monkeypatch.setattr(theme, 'card_frame', make_card)
    for name, value in {
        'apply_dpi_scale': None, 'apply_theme': theme.LIGHT, 'ui_scale': 2,
        'set_window_icon': None, 'load_logo_photo': None, 'dot_image': None,
        'center_on_screen': None, 'Switch': mock.Mock(),
    }.items():
        monkeypatch.setattr(theme, name, mock.Mock(return_value=value))

    def render(report, log):
        state = role_window.role_state_full(15000, {}, (), lang='en')
        state.update(server_detail='Server stopped', servers=[{
            'id': str(i), 'text': f'Joined server {i}', 'tone': 'muted',
        } for i in range(8)])
        role_window.show_role_window(lambda: state, {'copy_diag': report}, log)
        tk.Toplevel.assert_called_once_with(parent)
        copy = next(w for w in widgets if w.options.get('text') == 'Copy diagnostics')
        return copy, widgets, cards, root

    return render


def test_windows_diagnostic_button_stays_above_variable_content_and_copies(
        monkeypatch, diagnostic_panel):
    monkeypatch.setattr(sys, 'platform', 'win32')
    native = mock.Mock()
    monkeypatch.setitem(sys.modules, 'pyperclip', native)
    report = mock.Mock(return_value='诊断 🧪\nsecond line')
    copy, widgets, cards, root = diagnostic_panel(report, mock.Mock())

    action_row = copy.parent
    assert action_row.parent is cards[0].parent
    assert action_row.grid.call_args.kwargs['row'] < cards[0].grid.call_args.kwargs['row']
    copy.invoke()

    report.assert_called_once_with()
    native.copy.assert_called_once_with('诊断 🧪\nsecond line')
    root.clipboard_clear.assert_not_called()
    assert copy.options['text'] == 'Copy diagnostics'
    assert any(w.options.get('text') == 'Copied — paste it into the Tofu chat' for w in widgets)


@pytest.mark.parametrize('platform', ['linux', 'win32'])
def test_diagnostic_copy_uses_tk_when_native_backend_is_not_available(
        monkeypatch, diagnostic_panel, platform):
    monkeypatch.setattr(sys, 'platform', platform)
    monkeypatch.setitem(sys.modules, 'pyperclip', None)
    report = '诊断\nsecond line'
    copy, widgets, _, root = diagnostic_panel(lambda: report, mock.Mock())
    copy.invoke()

    assert root.method_calls.index(mock.call.clipboard_clear()) < root.method_calls.index(
        mock.call.clipboard_append(report))
    assert any(w.options.get('text') == 'Copied — paste it into the Tofu chat' for w in widgets)


@pytest.mark.parametrize('failure', ['report', 'windows_clipboard', 'tk_clipboard'])
def test_diagnostic_copy_reports_failure_and_allows_retry(monkeypatch, diagnostic_panel, failure):
    windows = failure != 'tk_clipboard'
    monkeypatch.setattr(sys, 'platform', 'win32' if windows else 'linux')
    native = mock.Mock()
    monkeypatch.setitem(sys.modules, 'pyperclip', native)
    error = RuntimeError('unavailable')
    report = mock.Mock(return_value='report')
    log = mock.Mock()
    copy, widgets, _, root = diagnostic_panel(report, log)
    failing_operation = {
        'report': report, 'windows_clipboard': native.copy,
        'tk_clipboard': root.clipboard_append,
    }[failure]
    failing_operation.side_effect = error

    copy.invoke()
    expected = ('Could not prepare diagnostics. Try again.' if failure == 'report'
                else 'Could not copy diagnostics. Try again.')
    status = next(w for w in widgets if w.options.get('text') == expected)
    assert copy.options['text'] == 'Copy diagnostics'
    log.assert_called_once()
    assert 'unavailable' in log.call_args.args[0]
    if failure == 'report':
        native.copy.assert_not_called()
    if windows:
        root.clipboard_clear.assert_not_called()

    failing_operation.side_effect = None
    copy.invoke()
    assert status.options['text'] == 'Copied — paste it into the Tofu chat'


if __name__ == '__main__':
    unittest.main()
