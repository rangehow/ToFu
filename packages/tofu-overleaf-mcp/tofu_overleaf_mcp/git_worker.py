"""One Git operation in a disposable source workspace, launched by GitOperations."""
from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
import sys
import threading
import time

from .git_resources import apply_native_limits
from .writes import WriteError, WriteReceipts, contract, _write_rpc


def watch_parent(root):
    """A crashed transport cannot leave its Git operation running indefinitely."""
    from .git_workspace import alive
    parent = json.loads((root / 'owner.json').read_bytes())['parent']
    def watch():
        while alive(parent):
            time.sleep(0.25)
        if os.name != 'nt':
            import signal
            os.killpg(os.getpid(), signal.SIGKILL)
        os._exit(1)
    threading.Thread(target=watch, daemon=True, name='git-parent-lifetime').start()


def configure_upstream(upstream):
    """Keep account tokens out of native Git arguments and repository config."""
    from overleaf_mcp.config import OVERLEAF_GIT_HOST
    upstream.git_client._project_tag = lambda project: project.project_id
    index = int(os.environ.get('GIT_CONFIG_COUNT', '0'))
    def remote_url(project):
        res = _write_rpc('overleaf_mcp.git_worker_auth_env', {
            'git_host': OVERLEAF_GIT_HOST, 'project_id': project.project_id,
            'git_token': project.git_token, 'config_index': index,
        })
        os.environ.update(res['env'])
        return res['remote_url']
    upstream.git_client._git_url = remote_url


def write_result(path, value, maximum):
    """Bound encoded results, including expansion of control characters."""
    _write_rpc('overleaf_mcp.git_worker_write_result', {
        'path': os.path.abspath(str(path)), 'value': value, 'maximum': maximum,
    })


async def dispatch(request):
    from overleaf_mcp import server as upstream
    configure_upstream(upstream)
    upstream.git_client._pull_if_stale = lambda repo, project_id: None
    name, arguments = request['name'], request['arguments']
    writer = WriteReceipts(upstream, process_group_owned=True)
    if name in contract()['x-mcp-write-tools']:
        return await writer.invoke(name, arguments)
    if name not in contract()['x-mcp-git-read-tools']:
        raise WriteError('git_tool_invalid')
    return await upstream._dispatch(name, arguments)


def main():
    root = Path(sys.argv[1]).resolve()
    deadline = time.monotonic() + 5
    while not (root / 'admitted').is_file():
        if time.monotonic() >= deadline:
            raise SystemExit(1)
        time.sleep(0.02)
    request = json.loads((root / 'request.json').read_bytes())
    limits = contract()['x-resource-limits']
    base_env = _write_rpc('overleaf_mcp.git_worker_base_env', {'source_dir': str(root / 'source')})
    apply_native_limits(request['memory_bytes'], request['seconds'], request['workspace_bytes'])
    threading.stack_size(1024 * 1024)
    watch_parent(root)
    os.environ.update(base_env)
    try:
        result = {'ok': True, 'result': asyncio.run(dispatch(request))}
        write_result(root / 'result.json', result, limits['overleaf_git_response_bytes'])
    except BaseException as exc:
        code = _write_rpc('overleaf_mcp.git_worker_classify_error', {
            'is_memory_error': isinstance(exc, MemoryError),
            'is_write_error': isinstance(exc, WriteError),
            'message': str(exc) if isinstance(exc, WriteError) else '',
        })
        write_result(root / 'result.json', {'ok': False, 'error': code}, 4096)


if __name__ == '__main__':
    main()
