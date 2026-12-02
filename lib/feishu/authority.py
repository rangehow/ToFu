"""Feishu sender identity and authority: the bridge's one authorization boundary (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import os

from lib.error_envelope import _rust_bridge as _bridge
from lib.feishu import _state as feishu_state
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'FeishuSender', 'authorized_project', 'is_admitted',
    'matching_registered_projects', 'registered_projects', 'resolve_sender',
]


@dataclass(frozen=True)
class FeishuSender:
    """One admitted external sender bound to the owner whose account runs its work."""

    open_id: str
    owner_user_id: int
    is_owner: bool

    def identity(self) -> dict:
        return _bridge.call('fs_sender_identity', {'open_id': self.open_id, 'is_owner': self.is_owner})

    @property
    def execution_profile(self) -> str | None:
        from lib.tasks_pkg.execution_profile import THIRD_PARTY_TEXT
        return None if self.is_owner else THIRD_PARTY_TEXT


def _evaluate_sender(open_id: str, *, check_default_owner: bool) -> dict:
    res = _bridge.call('fs_evaluate_sender', {
        'open_id': open_id or '', 'allowed_users': list(feishu_state.ALLOWED_USERS),
        'owner_map_raw': os.getenv('FEISHU_USER_OWNER_MAP', ''),
        'default_owner_raw': os.getenv('FEISHU_DEFAULT_OWNER_USER_ID', ''),
        'check_default_owner': check_default_owner,
    })
    for err in res.get('errors') or ():
        logger.error('%s', err)
    return res


def is_admitted(open_id: str) -> bool:
    return bool(_evaluate_sender(open_id, check_default_owner=False)['admitted'])


def resolve_sender(open_id: str) -> FeishuSender | None:
    s = _evaluate_sender(open_id, check_default_owner=True)['sender']
    return FeishuSender(s['open_id'], s['owner_user_id'], s['is_owner']) if s else None


def registered_projects(owner_user_id: int) -> list[str]:
    from lib.router.registered_projects import registered_project_roots
    return registered_project_roots(owner_user_id)


def matching_registered_projects(owner_user_id: int, requested: str) -> list[str]:
    from lib.router.registered_projects import registered_project
    exact = registered_project(owner_user_id, requested) if os.path.isabs(os.path.expanduser(requested)) else None
    registered = [] if exact else registered_projects(owner_user_id)
    return _bridge.call('fs_match_registered_projects', {
        'requested': requested, 'exact_match': exact, 'registered_paths': registered,
    })['matches']


def authorized_project(sender: FeishuSender) -> str | None:
    if not sender.is_owner:
        return None
    from lib.feishu.conversation import get_project
    from lib.router.registered_projects import registered_project
    selected = get_project(sender.open_id)
    path = registered_project(sender.owner_user_id, selected) if selected else None
    return path if path and os.path.isdir(path) else None
