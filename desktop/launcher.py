#!/usr/bin/env python3
"""Tofu Desktop Launcher — system tray + Tofu server + node links.

Pure domain logic (version parsing/comparison, GitHub release tag extraction,
server command/env construction, diagnostics report formatting, CC restore
merge, and tray label formatting) lives in Rust
(``packages/tofu-ops-tools/src/desktop/launcher.rs``).
"""

import os
import socket
import subprocess
import sys
import threading
import time
import webbrowser

if getattr(sys, 'frozen', False):
    BASE_DIR = os.path.join(os.path.dirname(sys.executable), '_internal')
    if not os.path.isdir(BASE_DIR):
        BASE_DIR = os.path.dirname(sys.executable)
else:
    BASE_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

if BASE_DIR not in sys.path:
    sys.path.insert(0, BASE_DIR)

from lib.paper.builds.workers import dispatch_frozen_worker  # noqa: E402
dispatch_frozen_worker()

from runtime_guards import install_process_resource_defaults  # noqa: E402
from tofu_db import _ops_rust_bridge as _ops_bridge  # noqa: E402
from tofu_dotenv import load_dotenv_file  # noqa: E402

_EXE_DIR = (os.path.dirname(sys.executable)
            if getattr(sys, 'frozen', False) else BASE_DIR)
DATA_DIR = os.path.join(_EXE_DIR, 'data')
try:
    os.makedirs(DATA_DIR, exist_ok=True)
except OSError:
    pass

os.environ.setdefault('TOFU_DATA_DIR', DATA_DIR)

DEFAULT_PORT = 15000
_RELEASES_API = 'https://api.github.com/repos/rangehow/ToFu/releases/latest'
_RELEASES_PAGE = 'https://github.com/rangehow/ToFu/releases/latest'

_LOG_PATH = os.path.join(DATA_DIR, 'desktop.log')
_log_fh = None


def _log(msg: str) -> None:
    """Write a diagnostic line without ever touching a None stream."""
    line = '[Tofu] %s\n' % msg
    global _log_fh
    if _log_fh is None:
        try:
            from lib.logging_pkg.log_retention import register_external_log
            register_external_log(_LOG_PATH, 'desktop_console')
            _log_fh = open(_LOG_PATH, 'a', encoding='utf-8', buffering=1)
        except OSError:
            _log_fh = False
        except Exception:
            try:
                _log_fh = open(_LOG_PATH, 'a', encoding='utf-8', buffering=1)
            except OSError:
                _log_fh = False
    try:
        from lib.logging_pkg.log_record_values import text_value
        line = text_value(line, max_chars=4096)
    except Exception:
        pass
    try:
        if _log_fh:
            _log_fh.write(line)
    except OSError:
        pass
    try:
        if sys.stderr is not None:
            sys.stderr.write(line)
    except Exception:
        pass


def _enable_dpi_awareness() -> None:
    """Mark the process per-monitor DPI-aware before any window is created."""
    from desktop import _tk_theme as theme
    theme.ensure_dpi_awareness(_log)


def _find_free_port(preferred: int = DEFAULT_PORT) -> int:
    """Return the preferred port if available, else an OS-assigned free one."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        try:
            s.bind(('127.0.0.1', preferred))
            return preferred
        except OSError:
            pass
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def _wait_for_server(host: str, port: int, proc: subprocess.Popen,
                     timeout: float = 90.0) -> bool:
    """Block until the server accepts connections, the child dies, or timeout."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc.poll() is not None:
            _log('Server process exited early with code %s' % proc.returncode)
            return False
        try:
            with socket.create_connection((host, port), timeout=1):
                return True
        except OSError:
            time.sleep(0.3)
    return False


def _server_command(port: int):
    """Build the (argv, env) for the server child process."""
    base_env = os.environ.copy()
    load_dotenv_file(os.path.join(BASE_DIR, '.env'), base_env)
    base_env['TOFU_PROJECT_PATH'] = _EXE_DIR
    install_process_resource_defaults(base_env)
    from lib.desktop_wire.process_agent_token import child_environment
    built = _ops_bridge.call('desktop.build_server_command', {
        'env': base_env,
        'exe_dir': _EXE_DIR,
        'log_path': _LOG_PATH,
        'port': int(port),
        'frozen': bool(getattr(sys, 'frozen', False)),
        'executable': sys.executable,
        'server_script': os.path.join(BASE_DIR, 'server.py'),
        'child_env': child_environment(),
    })
    env = dict(built['env'])
    env['BIND_HOST'] = '127.0.0.1'
    return list(built['argv']), env


def _spawn_server(port: int) -> subprocess.Popen:
    """Start the Tofu server as a child process and return the handle."""
    cmd, env = _server_command(port)
    try:
        try:
            from lib.logging_pkg.log_retention import register_external_log
            register_external_log(_LOG_PATH, 'desktop_console')
        except Exception:
            pass
        out = open(_LOG_PATH, 'a', encoding='utf-8', buffering=1)
    except OSError:
        out = subprocess.DEVNULL

    kwargs = dict(cwd=BASE_DIR, env=env, stdout=out, stderr=out,
                  stdin=subprocess.DEVNULL)
    if sys.platform.startswith('win'):
        kwargs['creationflags'] = getattr(subprocess, 'CREATE_NO_WINDOW', 0)

    _log('Starting server: %s (port %d)' % (cmd, port))
    return subprocess.Popen(cmd, **kwargs)


def _load_icon():
    """Load the tray icon image (falls back to a generated square)."""
    from PIL import Image

    for name in ('tofu.ico', 'tofu.icns', 'logo.png'):
        icon_path = os.path.join(BASE_DIR, 'static', 'icons', name)
        if os.path.isfile(icon_path):
            try:
                return Image.open(icon_path)
            except Exception as e:
                _log('Icon load failed for %s: %s' % (name, e))
                continue

    return Image.new('RGBA', (64, 64), (255, 215, 0, 255))


def _local_version() -> str:
    """Return the bundled app version (from the VERSION file), or '' if unknown."""
    try:
        from lib.version import __version__ as v
        return (v or '').strip()
    except Exception as e:
        _log('Could not read local version: %s' % e)
        return ''


def _local_revision() -> str:
    """Return the source revision this build was made from, or ''."""
    try:
        from lib.runtime.build_identity import build_revision
        return (build_revision() or '').strip()
    except Exception as e:
        _log('Could not read build revision: %s' % e)
        return ''


def _parse_version(v: str):
    """Parse a version string into a comparable tuple of ints, or None."""
    parts = _ops_bridge.call('desktop.parse_version', {'version': v or ''})['parts']
    return tuple(parts) if parts is not None else None


def _fetch_latest_version(timeout: float = 6.0):
    """Best-effort fetch of the latest published release tag from GitHub."""
    import urllib.request
    req = urllib.request.Request(
        _RELEASES_API,
        headers={'Accept': 'application/vnd.github+json', 'User-Agent': 'Tofu-Desktop'},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode('utf-8', 'replace')
        return _ops_bridge.call('desktop.extract_github_release_tag', {'body': raw})['tag']
    except Exception as e:
        _log('Update check failed (non-fatal): %s' % e)
        return None


def _check_for_update():
    """Compare local vs latest release. Returns the newer tag string or None."""
    local_ver = _local_version()
    latest_tag = _fetch_latest_version()
    res = _ops_bridge.call('desktop.compare_versions', {
        'local': local_ver,
        'latest': latest_tag or '',
    })
    if res['update_available']:
        _log('Update available: local=%s latest=%s' % (local_ver, latest_tag))
        return latest_tag
    return None


def _node_links(state: dict):
    """The node's link set, backed solely by the compiled Rust ``tofu-node`` binary."""
    links = state.get('links')
    if links is None:
        from lib.desktop_agent.links import RustNodeLinks
        from lib.desktop_agent._permissions import safe_default
        from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_binary
        if not isinstance(state.get('perms'), dict):
            state['perms'] = safe_default()
        binary = node_binary()
        if binary is None:
            raise RustNodeBinaryError(
                'Rust tofu-node binary not found; build packages/tofu-node '
                'or place tofu-node on PATH.'
            )
        _log('Using Rust tofu-node binary: %s' % binary)
        links = state['links'] = RustNodeLinks(binary, state['perms'], _log)
    return links


def _start_computer_control(port: int, state: dict) -> None:
    """Start this node: link to the bundled server and every joined server."""
    if state.get('enabled'):
        return
    try:
        links = _node_links(state)
    except Exception as e:
        _log('Computer control unavailable (import failed): %s' % e)
        state['error'] = str(e)
        return
    from lib.bridge_auth import process_agent_token
    state['error'] = None
    links.start(local=(f'http://127.0.0.1:{port}', process_agent_token()))
    state['enabled'] = True
    _log('Computer control ENABLED (perms=%s, links=%d)'
         % (state['perms'], len(links.statuses())))


def _stop_computer_control(state: dict) -> None:
    """Stop every link of this node."""
    links = state.get('links')
    if links is not None:
        links.stop()
    state['enabled'] = False
    _log('Computer control DISABLED')


def _diag_report(state: dict) -> str:
    """The copyable diagnostics bundle for a dead link, pasteable into a chat."""
    payload: dict = {
        'timestamp': time.strftime('%Y-%m-%d %H:%M:%S'),
        'version': _local_version(),
        'revision': _local_revision(),
        'platform': sys.platform,
        'log_path': _LOG_PATH,
    }
    try:
        payload['links'] = list(_node_links(state).statuses())
    except Exception as e:
        payload['links_error'] = str(e)
    try:
        from lib.desktop_agent.config import attachments, config_path
        payload['config_path'] = str(config_path())
        payload['attachments'] = list(attachments())
    except Exception as e:
        payload['config_error'] = str(e)
    try:
        with open(_LOG_PATH, encoding='utf-8', errors='replace') as f:
            payload['log_tail'] = f.readlines()[-120:]
    except OSError as e:
        payload['log_error'] = str(e)
    return str(_ops_bridge.call(
        'desktop.format_diag_report', payload, sanitize=True, strict=False
    )['report'])


def _join_server(port: int, state: dict, text: str, stop=None):
    """Redeem a pairing link; joining also turns this node on."""
    from lib.desktop_agent.config import node_identity
    record = _node_links(state).join(text, node_id=node_identity()['node_id'],
                                     name=socket.gethostname(), stop=stop)
    if not state.get('enabled'):
        _start_computer_control(port, state)
        _persist_cc_state(state)
    return record


def _persist_cc_state(state: dict) -> None:
    """Write the tray's computer-control state to the agent config."""
    try:
        from lib.desktop_agent.config import save_computer_control
        save_computer_control(bool(state.get('enabled')),
                              state.get('perms') or {})
    except Exception as e:
        _log('Could not persist computer-control state: %s' % e)


def _restore_cc_state(state: dict) -> bool:
    """Load persisted computer-control state into *state* over deny-all defaults."""
    try:
        from lib.desktop_agent.config import load_computer_control
        enabled, saved_perms = load_computer_control()
    except Exception as e:
        _log('Could not read computer-control state: %s' % e)
        return False
    base_perms = None
    if saved_perms:
        try:
            from lib.desktop_agent._permissions import safe_default
            base_perms = safe_default()
        except Exception as e:
            _log('Could not merge saved permissions: %s' % e)
            return enabled
    merged = _ops_bridge.call('desktop.merge_cc_restore_state', {
        'enabled': bool(enabled),
        'saved_perms': saved_perms or {},
        'safe_default': base_perms or {},
    })
    if merged['has_perms']:
        state['perms'] = dict(merged['perms'])
    return bool(merged['enabled'])


def _open_path(path: str) -> None:
    """Open a local file with the platform's default viewer."""
    if sys.platform.startswith('win'):
        os.startfile(path)  # noqa: S606 — our own log file, no user input
    elif sys.platform == 'darwin':
        subprocess.Popen(['open', path])
    else:
        subprocess.Popen(['xdg-open', path])


def _run_tray(port: int, proc: subprocess.Popen):
    """Run the system tray icon (blocks on the main thread)."""
    url = f'http://127.0.0.1:{port}'
    _cc_state: dict = {'enabled': False, 'thread': None, 'stop': None,
                       'error': None, 'perms': None}

    if _restore_cc_state(_cc_state):
        _log('Computer control was enabled at last exit — restoring')
        _start_computer_control(port, _cc_state)

    def _shutdown():
        _stop_computer_control(_cc_state)
        if proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=8)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass

    try:
        import pystray
        from pystray import MenuItem
    except ImportError:
        _log('pystray not available — running without system tray. Server is at %s' % url)
        try:
            while proc.poll() is None:
                time.sleep(1)
        except KeyboardInterrupt:
            pass
        _shutdown()
        return

    icon_image = _load_icon()
    _update = {'tag': None}

    def on_open(icon, item):
        webbrowser.open(url)

    def on_browser_relay(target_url):
        def _handler(icon, item):
            webbrowser.open(target_url.rstrip('/') + '/#tofu-agent-relay')
        return _handler

    def on_join(icon, item):
        from desktop import _tk_host
        from desktop.connect_ui import prompt_join
        _tk_host.call(lambda: prompt_join(
            lambda text, stop: _join_server(port, _cc_state, text, stop), log=_log))
        try:
            icon.update_menu()
        except Exception as e:
            _log('Could not refresh tray menu after join: %s' % e)

    def on_leave(attachment_id):
        def _handler(icon, item):
            _node_links(_cc_state).leave(attachment_id)
            try:
                icon.update_menu()
            except Exception as e:
                _log('Could not refresh tray menu after leave: %s' % e)
        return _handler

    def _link_rows():
        try:
            return _node_links(_cc_state).statuses()
        except Exception as e:
            _log('Could not read node links: %s' % e)
            return []

    def on_toggle_autostart(icon, item):
        from desktop import autostart
        try:
            autostart.apply(not autostart.enabled())
        except Exception as e:
            _log('Could not change login startup: %s' % e)

    def on_update(icon, item):
        webbrowser.open(_RELEASES_PAGE)

    def on_components(icon, item):
        """Launch the component manager (select + progress-visible install)."""
        try:
            from desktop.post_install import OPTIONAL_COMPONENTS, _prompt_gui
        except Exception as e:
            _log('Component installer unavailable: %s' % e)
            return
        not_installed = [c for c in OPTIONAL_COMPONENTS if not c.is_installed()]
        if not not_installed:
            return
        from desktop import _tk_host
        results = _tk_host.call(lambda: _prompt_gui(not_installed))
        for name, success, msg in results:
            _log('%s %s: %s' % ('OK' if success else 'FAIL', name, msg))

    def on_toggle_computer_control(icon, item):
        """Enable/disable the in-process desktop-control agent."""
        if _cc_state.get('enabled'):
            _stop_computer_control(_cc_state)
        else:
            try:
                _start_computer_control(port, _cc_state)
            except Exception as e:
                _log('Computer control failed to start: %s' % e)
                _cc_state['error'] = str(e) or type(e).__name__
        _persist_cc_state(_cc_state)
        try:
            icon.update_menu()
        except Exception as e:
            _log('Could not refresh tray menu after CC toggle: %s' % e)

    def _toggle_perm(key: str):
        """Flip one permission tier on the live shared perms dict."""
        def _handler(icon, item):
            perms = _cc_state.get('perms')
            if not isinstance(perms, dict):
                return
            perms[key] = not perms.get(key)
            _log('Computer control tier %s -> %s' % (key, perms[key]))
            _persist_cc_state(_cc_state)
            sync = getattr(_cc_state.get('links'), 'sync_permissions', None)
            if callable(sync):
                sync()
            try:
                icon.update_menu()
            except Exception as e:
                _log('Could not refresh tray menu after perm toggle: %s' % e)
        return _handler

    def _perm_checked(key: str):
        return lambda item: bool((_cc_state.get('perms') or {}).get(key))

    def _perm_enabled(item):
        return bool(_cc_state.get('enabled'))

    def _server_menu_items():
        from desktop import role_window
        rows = role_window.server_rows(_link_rows(), _lang)
        if not rows:
            return [MenuItem(_tt('desktop.tray.noServers'), None, enabled=False)]
        urls = {row['id']: row.get('url') or '' for row in _link_rows()}
        return [MenuItem(row['text'], pystray.Menu(
            MenuItem(_tt('desktop.tray.browserRelay'),
                     on_browser_relay(urls.get(row['id']) or row['label'])),
            MenuItem(_tt('desktop.tray.leave', label=row['label']),
                     on_leave(row['id'])),
        )) for row in rows]

    def _autostart_supported():
        from desktop import autostart
        return autostart.supported()

    def _autostart_on():
        from desktop import autostart
        try:
            return autostart.enabled()
        except Exception as e:
            _log('Could not read login startup: %s' % e)
            return False

    def on_quit(icon, item):
        _stop_computer_control(_cc_state)
        icon.stop()
        _shutdown()
        os._exit(0)

    from desktop import _tk_theme as theme
    _lang = theme.detect_lang()
    _strings_path = theme._strings_contract_path()

    def _tt(key: str, **fill) -> str:
        return str(_ops_bridge.call('desktop.format_tray_text', {
            'key': key,
            'lang': _lang,
            'strings_path': _strings_path,
            'fill': {ph: str(val) for ph, val in fill.items()},
        })['text'])

    class _NullIcon:
        @staticmethod
        def update_menu():
            pass

    _NULL_ICON = _NullIcon()
    _server_seen = {'ready': False}

    def _server_state():
        code = proc.poll()
        if code is not None:
            return 'stopped', code
        if not _server_seen['ready']:
            try:
                with socket.create_connection(('127.0.0.1', port), timeout=0.2):
                    _server_seen['ready'] = True
            except OSError:
                return 'starting', None
        return 'running', None

    def _role_state_fn():
        from desktop import autostart, role_window
        server_state, exit_code = _server_state()
        rows = _link_rows()
        local = next((r for r in rows if r.get('local')), {})
        cc_view = dict(_cc_state, last_status=local.get('last_status') or {})
        return role_window.role_state_full(
            port, cc_view, rows,
            show_flag=role_window.should_show_at_startup(),
            server_state=server_state, server_exit_code=exit_code,
            autostart=autostart.enabled() if autostart.supported() else None)

    _role_actions = {
        'open': lambda: webbrowser.open(url),
        'open_log': lambda: _open_path(_LOG_PATH),
        'toggle_cc': lambda: on_toggle_computer_control(_NULL_ICON, None),
        'toggle_perm': lambda key: _toggle_perm(key)(_NULL_ICON, None),
        'join': lambda: on_join(_NULL_ICON, None),
        'leave': lambda attachment_id: on_leave(attachment_id)(_NULL_ICON, None),
        'toggle_autostart': lambda: on_toggle_autostart(_NULL_ICON, None),
        'copy_diag': lambda: _diag_report(_cc_state),
    }

    def on_control_panel(icon, item):
        from desktop import _tk_host, role_window
        _tk_host.post_or_call(lambda: role_window.show_role_window(
            _role_state_fn, _role_actions, log=_log))

    menu = pystray.Menu(
        MenuItem(_tt('desktop.tray.open'), on_open, default=True),
        MenuItem(_tt('desktop.tray.controlPanel'), on_control_panel),
        MenuItem(lambda item: _tt('desktop.tray.downloadUpdate',
                                  tag=_update['tag']),
                 on_update,
                 visible=lambda item: bool(_update['tag'])),
        pystray.Menu.SEPARATOR,
        MenuItem(_tt('desktop.tray.enableCC'), on_toggle_computer_control,
                 checked=lambda item: bool(_cc_state.get('enabled'))),
        MenuItem(_tt('desktop.tray.permissions'), pystray.Menu(
            MenuItem(_tt('desktop.tray.permWrite'), _toggle_perm('allow_write'),
                     checked=_perm_checked('allow_write'), enabled=_perm_enabled),
            MenuItem(_tt('desktop.tray.permExec'), _toggle_perm('allow_exec'),
                     checked=_perm_checked('allow_exec'), enabled=_perm_enabled),
            MenuItem(_tt('desktop.tray.permGui'), _toggle_perm('allow_gui'),
                     checked=_perm_checked('allow_gui'), enabled=_perm_enabled),
        )),
        MenuItem(_tt('desktop.tray.join'), on_join),
        MenuItem(_tt('desktop.tray.servers'), pystray.Menu(_server_menu_items)),
        MenuItem(_tt('desktop.tray.autostart'), on_toggle_autostart,
                 checked=lambda item: _autostart_on(),
                 visible=lambda item: _autostart_supported()),
        MenuItem(_tt('desktop.tray.installComponents'), on_components),
        pystray.Menu.SEPARATOR,
        MenuItem(_tt('desktop.tray.quit'), on_quit),
    )

    icon = pystray.Icon('tofu', icon_image, 'Tofu', menu)

    from desktop import _tk_host, role_window
    _tk_host.start(log=_log)
    if role_window.should_show_at_startup():
        _tk_host.post_or_call(lambda: role_window.show_role_window(
            _role_state_fn, _role_actions, log=_log))

    def _bg_update_check():
        tag = _check_for_update()
        if tag:
            _update['tag'] = tag
            try:
                icon.update_menu()
            except Exception as e:
                _log('Could not refresh tray menu after update check: %s' % e)

    threading.Thread(target=_bg_update_check, daemon=True,
                     name='tofu-update-check').start()

    icon.run()
    _shutdown()


def main():
    import multiprocessing
    multiprocessing.freeze_support()

    if (getattr(sys, 'frozen', False) and len(sys.argv) >= 3
            and sys.argv[1] == '-m'):
        import runpy
        module = sys.argv[2]
        sys.argv = [module, *sys.argv[3:]]
        runpy.run_module(module, run_name='__main__')
        return

    if os.environ.get('TOFU_RUN_SERVER') == '1':
        import runpy
        runpy.run_module('server', run_name='__main__')
        return

    if os.environ.get('TOFU_PLAYWRIGHT_INSTALL') == '1':
        try:
            from playwright.__main__ import main as _pw_main
            sys.argv = ['playwright', 'install', '--only-shell', 'chromium']
            _pw_main()
        except SystemExit:
            raise
        except Exception as e:
            _log('Playwright install failed: %s' % e)
            sys.exit(1)
        return

    if os.environ.get('TOFU_SMOKE') == '1':
        try:
            import serverctl  # noqa: F401
            import server as _server
            app = getattr(_server, 'app', None)
            if app is None:
                raise RuntimeError('server module exposes no `app` object')
            n = len(getattr(app, 'blueprints', {}) or {})
            if n == 0:
                raise RuntimeError('no blueprints registered on the app')
            if sys.platform == 'win32' and getattr(sys, 'frozen', False):
                import tempfile
                from lib.storage.supervisor import StorageSupervisor

                with tempfile.TemporaryDirectory(prefix='tofu-win-storage-smoke-') as project:
                    storage = StorageSupervisor(project_root=project,
                                                backend='tofudb', connection_file='')
                    try:
                        if storage.start().health().get('ready') is not True:
                            raise RuntimeError('Windows storage smoke did not reach readiness')
                    finally:
                        storage.close()
                sys.stdout.write('TOFU_WINDOWS_STORAGE_READY\n')
            sys.stdout.write('TOFU_SMOKE_OK version=%s blueprints=%d revision=%s\n'
                             % (_local_version() or 'unknown', n,
                                _local_revision() or 'unknown'))
            sys.stdout.flush()
        except BaseException:
            import traceback
            traceback.print_exc()
            sys.exit(1)
        return

    _enable_dpi_awareness()

    port = _find_free_port()

    try:
        proc = _spawn_server(port)
    except Exception as e:
        _log('FATAL: could not start server process: %s' % e)
        raise

    url = f'http://127.0.0.1:{port}'

    def _open_when_ready():
        if _wait_for_server('127.0.0.1', port, proc):
            _log('Server ready at %s' % url)
            webbrowser.open(url)
        else:
            _log('WARNING: server did not become ready at %s' % url)

    threading.Thread(target=_open_when_ready, daemon=True,
                     name='tofu-open-browser').start()

    try:
        from desktop.post_install import is_first_launch, run_first_launch_prompt
        if is_first_launch():
            run_first_launch_prompt()
    except Exception as e:
        _log('Component prompt skipped: %s' % e)

    _run_tray(port, proc)


if __name__ == '__main__':
    main()
