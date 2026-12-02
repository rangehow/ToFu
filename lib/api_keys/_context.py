"""AuthContext + closed scope vocabulary (pure-Rust backed)."""

from __future__ import annotations

from dataclasses import dataclass, field

from lib.identity import PERSONAL_USER_ID, require_user_id
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

ALL_SCOPES = frozenset({
    'chat', 'tasks', 'conversations', 'files', 'providers', 'agents:paper', 'agents:translate',
    'agents:swarm', 'agents:scheduler', 'agents:memory', 'agents:browser', 'agents:bridge',
    'agents:search', 'agents:trading', 'agents:image', 'agents:mcp', 'agents:run', 'webhooks',
    'capabilities', 'automations:read', 'automations:manage', 'automations:execute',
    'skills:read', 'skills:install', 'conversation.execute', 'usage', 'admin',
})
_ADMIN_SCOPE = 'admin'


@dataclass
class AuthContext:
    """Resolved auth state for the current request."""
    key_id: str = ''
    name: str = ''
    scopes: frozenset = field(default_factory=frozenset)
    rate_limit_rpm: int = 0
    rate_limit_tpd: int = 0
    via_open_mode: bool = False
    owner_user_id: int | None = None
    account_user_id: str = ''
    tenant_id: str | None = None

    def __post_init__(self) -> None:
        if self.owner_user_id is not None:
            self.owner_user_id = require_user_id(self.owner_user_id, context='authentication owner')
        res = _tail_call('api_keys.validate_context', {
            'owner_user_id': self.owner_user_id, 'account_user_id': self.account_user_id, 'tenant_id': self.tenant_id,
        }, sanitize=True, strict=False)
        self.account_user_id, self.tenant_id = str(res['account_user_id']), res['tenant_id']

    def has_scope(self, scope: str) -> bool:
        return bool(_tail_call('api_keys.has_scope', {
            'via_open_mode': bool(self.via_open_mode), 'scopes': list(self.scopes), 'scope': str(scope),
        }, sanitize=True, strict=False))

    @property
    def is_authenticated(self) -> bool:
        return bool(self.key_id) or self.via_open_mode


def local_admin_context() -> AuthContext:
    return AuthContext(key_id='local', name='local', scopes=frozenset({_ADMIN_SCOPE}),
                       rate_limit_rpm=0, rate_limit_tpd=0, via_open_mode=True, owner_user_id=PERSONAL_USER_ID)


def _normalise_scopes(scopes: list) -> frozenset:
    res = _tail_call('api_keys.normalise_scopes', {'scopes': list(scopes or ())}, sanitize=True, strict=False)
    for bad in res.get('dropped') or ():
        logger.warning('[ApiKeys] dropping unknown scope %r', bad)
    return frozenset(res['scopes'])
