"""Owner-scoped sidebar folder presets on the existing atomic JSON boundary.

Validation, view projection, and immutable CRUD mutations run single-path in
Rust via ``tofu-turn-lifecycle-cli``.
"""
from __future__ import annotations

import secrets
import time

from lib.conversations import _rust_bridge as _rb
from lib.identity import require_user_id
from lib.json_store import read_json, update_json_atomic
from lib.request_parser import BadRequest

MAX_ROOTS = 32
MAX_PATH_LENGTH = 512


def folder_store_path() -> str:
    """The one JSON authority of every owner's folder presets."""
    from lib.config_dir import config_path
    return config_path('folders.json')


def owner_folders(path: str | None = None) -> FolderRepository:
    """The folder presets with their composition-level legacy owner, never an inferred one."""
    from lib.identity import PERSONAL_USER_ID
    return FolderRepository(path or folder_store_path(), legacy_owner_user_id=PERSONAL_USER_ID)


def is_valid_folder_color(value) -> bool:
    """Only automatic or hex3/hex6 palette colors are presentation-safe."""
    if not isinstance(value, str):
        return False
    return bool(_rb.invoke('folders', 'is_valid_folder_color', value=value))


class FolderRevisionConflict(ValueError):
    """Caller edited an older confirmed preset; retry after explicit reload."""


def clean_project_paths(raw, *, field='projectPaths') -> list[str]:
    return _rb.invoke('folders', 'clean_project_paths', raw=raw, field=field)


def validate_folder_updates(body: dict, *, creating=False) -> dict:
    return _rb.invoke('folders', 'validate_folder_updates', body=body, creating=bool(creating))


class FolderRepository:
    def __init__(self, path: str, *, legacy_owner_user_id: int):
        self.path = path
        self.legacy_owner = require_user_id(legacy_owner_user_id, context='legacy folder owner')

    @staticmethod
    def _view(row):
        return _rb.call('folders', {'action': 'folder_view', 'row': row})

    def list(self, user_id: int) -> list[dict]:
        owner = require_user_id(user_id, context='folder list')
        rows = read_json(self.path, default=[], strict=True)
        return _rb.invoke('folders', 'folder_list_views', rows=rows, owner=owner, legacy_owner=self.legacy_owner)

    def create(self, user_id: int, updates: dict) -> dict:
        owner = require_user_id(user_id, context='folder create')
        fields = validate_folder_updates(updates, creating=True)
        if any(path not in fields['projectPaths'] for path in fields['readOnlyPaths']):
            raise BadRequest('readOnlyPaths must be a subset of projectPaths', field='readOnlyPaths')
        result_view: list[dict] = []

        def mutate(value):
            res = _rb.invoke('folders', 'folder_mutate_create',
                rows=value, owner=owner, legacy_owner=self.legacy_owner, fields=fields,
                folder_id='f_' + secrets.token_hex(12), created_at_ms=int(time.time() * 1000),
            )
            result_view.append(res['view'])
            return res['rows']

        update_json_atomic(self.path, mutate, default=[], strict=True, mode=0o600)
        return result_view[0]

    def get(self, user_id: int, folder_id: str) -> dict | None:
        """One owner-visible preset by id, or None when it is not this owner's."""
        owner = require_user_id(user_id, context='folder read')
        return next((row for row in self.list(owner) if row.get('id') == folder_id), None)

    def update(self, user_id: int, folder_id: str, updates: dict) -> dict | None:
        owner = require_user_id(user_id, context='folder update')
        fields = validate_folder_updates(updates)
        found: list[dict | None] = []

        def mutate(value):
            res = _rb.invoke('folders', 'folder_mutate_update',
                rows=value, owner=owner, legacy_owner=self.legacy_owner, folder_id=folder_id, fields=fields,
            )
            found.append(res['view'])
            return res['rows']

        update_json_atomic(self.path, mutate, default=[], strict=True, mode=0o600)
        return found[0] if found else None

    def delete(self, user_id: int, folder_id: str) -> bool:
        owner = require_user_id(user_id, context='folder delete')
        deleted: list[bool] = []

        def mutate(value):
            res = _rb.invoke('folders', 'folder_mutate_delete',
                rows=value, owner=owner, legacy_owner=self.legacy_owner, folder_id=folder_id,
            )
            deleted.append(bool(res['deleted']))
            return res['rows']

        update_json_atomic(self.path, mutate, default=[], strict=True, mode=0o600)
        return bool(deleted and deleted[0])

    def reorder(self, user_id: int, folder_ids: list[str]) -> None:
        owner = require_user_id(user_id, context='folder reorder')

        def mutate(value):
            return _rb.invoke('folders', 'folder_mutate_reorder',
                rows=value, owner=owner, legacy_owner=self.legacy_owner, folder_ids=list(folder_ids),
            )

        update_json_atomic(self.path, mutate, default=[], strict=True, mode=0o600)
