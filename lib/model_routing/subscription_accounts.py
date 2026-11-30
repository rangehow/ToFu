"""Private subscription-account fields on the revisioned routing aggregate.

One row describes one authorized account of one subscription, whatever the
subscription's connection method:

* ``oauth`` accounts own an encrypted token generation (``secret_reference``
  starts with ``oauth_``) and expire with that bearer.
* ``api_key`` accounts name the routing credential that carries the plan key
  (``credential_id``); the credential owns the encrypted secret, so the row's
  ``secret_reference`` is empty.
* ``local_cli`` accounts record a verified vendor-CLI profile: the vendor's
  own keyring owns the credential, so both ``secret_reference`` and
  ``credential_id`` are empty and ``expires_at`` is the last successful
  possession proof (not a bearer expiry).

Every kind shares alias, default selection and the owner/tenant-scoped
``subscription_accounts`` inventory, so Settings and the account API expose one
vocabulary for every subscription.
"""
import math
import re

from .domain import ModelRoutingError

try:
    import tofu_model_routing as _native
except ImportError:
    _native = None

ACCOUNT_FIELD = 'subscription_accounts'
SECRET_PREFIX = 'oauth_'
PROVIDER_PATTERN = r'[a-z0-9][a-z0-9_.-]{0,63}'
_FIELDS = frozenset({'provider', 'account_id', 'subject_fingerprint', 'secret_reference',
                     'alias', 'is_default', 'expires_at', 'method', 'credential_id'})
_METHODS = frozenset({'browser', 'device', 'api_key', 'local_cli', 'api_credit'})
_ACCOUNT_RE = re.compile(r'oa_[0-9a-f]{32}')
_SUBJECT_RE = re.compile(r'[0-9a-f]{64}')
_SECRET_RE = re.compile(r'oauth_[0-9a-f]{32}')
_PROVIDER_RE = re.compile(PROVIDER_PATTERN)


def account_default_scope(method: str) -> str:
    if _native is not None and hasattr(_native, 'account_default_scope'):
        return _native.account_default_scope(method)
    return 'api_credit' if str(method or '').strip() == 'api_credit' else 'primary'


def normalize_accounts(rows):
    def invalid():
        return ModelRoutingError('Invalid subscription account metadata', field=ACCOUNT_FIELD)

    if not isinstance(rows, list):
        raise invalid()
    accounts, subjects, references, credentials, defaults = set(), set(), set(), set(), set()
    normalized = []
    for raw in rows:
        if not isinstance(raw, dict):
            raise invalid()
        row = dict(raw)
        # Rows written before subscription methods existed describe an OAuth
        # browser/device authorization, never a plan key.
        row.setdefault('method', 'browser')
        row.setdefault('credential_id', '')
        if row.keys() != _FIELDS:
            raise invalid()
        provider = row['provider']
        account, subject, reference = (row[key] for key in ('account_id', 'subject_fingerprint', 'secret_reference'))
        alias, expiry = row['alias'], row['expires_at']
        method, credential = row['method'], row['credential_id']
        if (not isinstance(provider, str) or not _PROVIDER_RE.fullmatch(provider)
                or not isinstance(account, str) or not _ACCOUNT_RE.fullmatch(account)
                or not isinstance(subject, str) or not _SUBJECT_RE.fullmatch(subject)
                or not isinstance(reference, str) or not isinstance(method, str)
                or method not in _METHODS or not isinstance(credential, str)
                or len(credential) > 256 or any(ord(char) < 32 for char in credential)
                or not isinstance(alias, str) or len(alias) > 128 or not alias.isprintable() and alias != ''
                or type(row['is_default']) is not bool or type(expiry) not in (int, float)
                or not 0 <= expiry <= 32_503_680_000 or not math.isfinite(expiry)):
            raise invalid()
        if method in {'api_key', 'api_credit'}:
            # A plan-key or companion API-credit account is backed by a routing
            # credential; its secret lives there and must not be duplicated here.
            if reference or not credential:
                raise invalid()
        elif method == 'local_cli':
            # The vendor CLI owns the secret; Tofu must never stage a copy.
            if reference or credential:
                raise invalid()
        elif reference and not _SECRET_RE.fullmatch(reference):
            raise invalid()
        if account in accounts or (provider, subject) in subjects:
            raise invalid()
        if reference and reference in references:
            raise invalid()
        if credential and (provider, credential) in credentials:
            raise invalid()
        accounts.add(account)
        subjects.add((provider, subject))
        if reference:
            references.add(reference)
        if credential:
            credentials.add((provider, credential))
        if row['is_default']:
            default_key = (provider, account_default_scope(method))
            if default_key in defaults:
                raise invalid()
            defaults.add(default_key)
        normalized.append(row)
    return sorted(normalized, key=lambda row: (row['provider'], row['account_id']))


def retain_private_accounts(candidate, current, *, account_mutation):
    """Preserve private account metadata on generic aggregate writes."""
    if account_mutation:
        return candidate
    if ACCOUNT_FIELD in candidate and candidate[ACCOUNT_FIELD] != current.get(ACCOUNT_FIELD, []):
        raise ModelRoutingError('Subscription accounts require their lifecycle service',
                                kind='subscription_account_lifecycle_required')
    if ACCOUNT_FIELD in current:
        return {**candidate, ACCOUNT_FIELD: current[ACCOUNT_FIELD]}
    return candidate