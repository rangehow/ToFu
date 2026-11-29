"""Synthetic API correctness for no board, published empty board and growth.

Run only through isolation/run_isolated.sh. This is not a latency benchmark.
The imported backend fixtures refuse to start without the pre-import guard.
"""
import json
import os
import sys

import pytest

from tests.perf_project_owner.backend_interleaved import (  # noqa: F401 -- pytest fixture registration
    backend_authority as backend_authority,
    backend_guard as backend_guard,
    flask_app as flask_app,
    sha256_file,
    source_snapshot,
)
from tests.perf_project_owner.backend_measure import BASE, require

pytestmark = [pytest.mark.api, pytest.mark.auth_mode('open')]


def test_real_api_distinguishes_absent_empty_and_growing_boards(
        flask_client, backend_authority, backend_guard, monkeypatch, tmp_path):  # noqa: F811 -- pytest fixtures
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    import routes.api_v1.project_brain as route_module

    path = str(tmp_path / 'synthetic-board-sizes')
    binding = ProjectCoordinationRepository(1).create(
        path, folder_id='synthetic', expected_revision=0, command_id='sizes-binding')
    require(binding['availability'] == 'available', binding)
    scope = {'owner': 1, 'projectPath': path, 'coordinatorId': binding['conversationId'],
             'bindingRevision': binding['revision']}
    progress = CoordinatorTaskProgress(1, path, notify=lambda: None, arm=lambda *_: None)
    before = source_snapshot(backend_guard)
    stages = []

    def query(endpoint):
        response = flask_client.get(BASE + endpoint, query_string={'path': path})
        require(response.status_code == 200, (endpoint, response.status_code))
        return response.get_json(), len(response.data)

    absent, absent_bytes = query('/progress')
    require(absent['board'] is None, 'unpublished board must be absent')
    stages.append({'case': 'no_board', 'tasks': None, 'progress_response_bytes': absent_bytes})
    for count in (0, 1, 8, 32):
        titles = [f'Synthetic task {i:03d}' for i in range(count)]
        tasks = [{'title': title, 'status': 'in_progress'} for title in titles]
        published = progress.publish(scope, {'summary': f'Synthetic count {count}', 'tasks': tasks})
        require(published['changed'] and len(published['board']['tasks']) == count, published)
        board, board_bytes = query('/progress')
        history, history_bytes = query('/progress/history')
        require(board['board'] is not None and [t['title'] for t in board['board']['tasks']] == titles,
                'full board differs from synthetic input')
        require(len(history['tasks']) == count and history['nextCursor'] is None,
                'history is incomplete for synthetic input')
        stages.append({'case': 'published_board', 'tasks': count,
                       'progress_response_bytes': board_bytes,
                       'history_response_bytes': history_bytes})
    with monkeypatch.context() as patcher:
        patcher.setattr(route_module, '_owner', lambda: 2)
        foreign, _ = query('/progress')
    require(foreign['board'] is None and foreign['conversationId'] == '', 'foreign owner read board')
    after = source_snapshot(backend_guard)
    require(before == after, 'source or harness changed during test')
    print('BACKEND_SIZES_JSON=' + json.dumps({
        'source_app_head': before['application']['git_head'],
        'fixture_sha256': sha256_file(__file__),
        'actual_lib_file': sys.modules['lib'].__file__,
        'actual_server_file': sys.modules['server'].__file__,
        'synthetic_data_root': os.environ.get('TOFU_DATA_DIR'),
        'stages': stages,
        'owner_check': 'route owner seam substituted, not full auth middleware',
        'measurement': 'response body bytes only; no latency claims',
    }, sort_keys=True))
