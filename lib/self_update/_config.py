"""lib/self_update/_config.py — shared constants and update-source overrides."""

from __future__ import annotations

import os
from typing import NamedTuple, Optional

from lib.log import get_logger
from lib.runtime.runtime_layout import install_root

logger = get_logger(__name__)
_ROOT = install_root()


class UpdateSourceOverrides(NamedTuple):
    repo: Optional[str]
    remote: Optional[str]
    branch: Optional[str]


def update_source_overrides() -> UpdateSourceOverrides:
    return UpdateSourceOverrides(
        repo=os.environ.get('TOFU_UPDATE_REPO') or None,
        remote=os.environ.get('TOFU_UPDATE_REMOTE') or None,
        branch=os.environ.get('TOFU_UPDATE_BRANCH') or None,
    )


UPDATE_REPO = update_source_overrides().repo or 'rangehow/ToFu'
_FALLBACK_REMOTE, _FALLBACK_BRANCH = 'origin', 'main'
_TAGS_URL = f'https://api.github.com/repos/{UPDATE_REPO}/tags'
_TARBALL_URL = f'https://api.github.com/repos/{UPDATE_REPO}/tarball/{{ref}}'
_GIT_TIMEOUT, _PIP_TIMEOUT, _DOWNLOAD_TIMEOUT = 120, 600, 300
_REQUIREMENTS, _UPDATE_BACKUP_DIR = 'requirements.txt', '.update_backup'
