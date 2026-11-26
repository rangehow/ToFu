"""The Feishu settings page asks for the bot app and admission only.

The bridge belongs to the owner (总负责人), not to a project: a project is
selected per Feishu user with ``/project`` from the owner's registered
projects. A default project path or workspace root here would recreate the
retired "bot bound to one project" model, so neither the delivered panel nor
the save collector may carry them.
"""
from __future__ import annotations

import os

import pytest

pytestmark = pytest.mark.unit

PROJECT_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PANEL = os.path.join(PROJECT_ROOT, 'static', 'settings_panels', 'feishu.html')
COLLECTOR = os.path.join(PROJECT_ROOT, 'frontend', 'src', 'runtime', 'sections',
                         'settings', 'other_tabs.js')


def _read(path):
    with open(path, encoding='utf-8') as handle:
        return handle.read()


def test_panel_keeps_the_bot_fields_and_has_no_project_or_workspace_path():
    html = _read(PANEL)
    for kept in ('settingFeishuAppId', 'settingFeishuAppSecret', 'settingFeishuAllowedUsers'):
        assert f'id="{kept}"' in html, f'the Feishu panel must keep {kept}'
    for retired in ('settingFeishuDefaultProject', 'settingFeishuWorkspaceRoot',
                    'settings.defaultProjectPath', 'settings.workspaceRoot',
                    'settings.workspace'):
        assert retired not in html, f'{retired} belongs to the retired project-bound model'


def test_save_collector_sends_no_project_or_workspace_path():
    source = _read(COLLECTOR)
    for retired in ('default_project', 'workspace_root',
                    'settingFeishuDefaultProject', 'settingFeishuWorkspaceRoot'):
        assert retired not in source, f'the Feishu collector must not send {retired}'
    assert 'allowed_users' in source
    assert 'app_id:' in source
