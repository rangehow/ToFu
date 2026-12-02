"""lib/self_update/ — In-place self-update (git pull / release tarball overlay)."""

from __future__ import annotations

from lib.http_transport.client import http_get, http_stream  # noqa: F401
from lib.log import get_logger
from lib.runtime.runtime_layout import (  # noqa: F401
    OVERLAY_SKIP_PREFIXES as _OVERLAY_SKIP_PREFIXES,
    RUNTIME_STATE_PREFIXES as _RUNTIME_STATE_PREFIXES,
)
from lib.self_update._apply import (
    _apply_via_git, _apply_via_tarball, _overlay_skip, apply_update,
)
from lib.self_update._config import (
    UPDATE_REPO, _DOWNLOAD_TIMEOUT, _GIT_TIMEOUT, _PIP_TIMEOUT, _REQUIREMENTS,
    _ROOT, _TAGS_URL, _TARBALL_URL, _UPDATE_BACKUP_DIR,
)
from lib.self_update._git import (
    RepositoryObservation, UpdateUpstream, _git_exe, _head_sha, _run_git,
    _run_git_streaming, git_available, observe_repository, resolve_update_upstream,
)
from lib.self_update._requirements import _install_requirements, _requirements_changed
from lib.self_update._status import _is_runtime_state, check_for_update, working_tree_status
from lib.self_update._version import (
    _fetch_latest_release_detailed, _parse_semver, current_version, fetch_latest_release,
)

logger = get_logger(__name__)

__all__ = [
    'UPDATE_REPO', 'UpdateUpstream', 'resolve_update_upstream', 'git_available',
    'observe_repository', 'RepositoryObservation', 'current_version',
    'fetch_latest_release', '_fetch_latest_release_detailed', 'working_tree_status',
    'check_for_update', 'apply_update', '_RUNTIME_STATE_PREFIXES', '_OVERLAY_SKIP_PREFIXES',
    '_overlay_skip', '_git_exe', '_run_git', '_run_git_streaming', '_head_sha',
    '_parse_semver', '_is_runtime_state', '_requirements_changed', '_install_requirements',
    '_apply_via_git', '_apply_via_tarball', '_ROOT', '_TAGS_URL', '_TARBALL_URL',
    '_GIT_TIMEOUT', '_PIP_TIMEOUT', '_REQUIREMENTS', '_DOWNLOAD_TIMEOUT',
    '_UPDATE_BACKUP_DIR', 'http_get', 'http_stream',
]
