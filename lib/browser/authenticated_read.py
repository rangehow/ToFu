"""Declared same-origin JSON reads using credentials inside the user's page (Rust-backed)."""
from dataclasses import dataclass

from . import _rust_bridge

_READ_JSON = str(_rust_bridge.call('auth_read_js'))


@dataclass(frozen=True)
class AuthenticatedRead:
    origin: str
    path: str
    query_parameters: tuple[str, ...] = ()
    token_storage: str = ''
    token_key: str = ''
    token_header: str = 'Authorization'
    token_prefix: str = 'Bearer '

    def __post_init__(self):
        _rust_bridge.call('auth_read_validate', {
            'origin': self.origin,
            'path': self.path,
            'query_parameters': list(self.query_parameters),
            'token_storage': self.token_storage,
            'token_key': self.token_key,
            'token_header': self.token_header,
            'token_prefix': self.token_prefix,
        }, sanitize=True)

    def execute(self, page, query):
        from .access import require_access
        normalized = _rust_bridge.call('auth_read_normalize_query', {
            'query': query,
            'allowed_params': list(self.query_parameters),
        }, sanitize=True)
        require_access(page.lease.owner_user_id, self.origin + self.path,
                       access='read', client_id=page.lease.client_id, profile=page.lease.profile)
        receipt = page.execute(_READ_JSON, args={
            'origin': self.origin, 'path': self.path, 'query': normalized,
            'tokenStorage': self.token_storage, 'tokenKey': self.token_key,
            'tokenHeader': self.token_header, 'tokenPrefix': self.token_prefix,
        }, trusted_read=True)
        from .read_pipeline import extract_result
        return extract_result(receipt)
