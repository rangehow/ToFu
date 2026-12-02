"""Private Codex outbound resolution for one immutable account generation."""
from contextlib import contextmanager
from contextvars import ContextVar
import secrets

from lib.agent_core.storage_errors import StorageError
from lib.llm.llm_errors import SubscriptionCredentialUnavailableError
from lib.model_routing.domain import ModelRoutingError
from lib.model_routing.repository import ModelRoutingRepository
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.accounts import SubscriptionAccounts

_scope = ContextVar('issued_codex_account', default=None)


@contextmanager
def scoped_account_dispatch(slot):
    account = getattr(slot, 'subscription_account', None)
    token = _scope.set(account)
    try:
        yield
    finally:
        _scope.reset(token)


def call_in_account_scope(slot, transport, *args, **kwargs):
    with scoped_account_dispatch(slot):
        return transport(*args, **kwargs)


def current_account_dispatch():
    return _scope.get()


def require_codex_destination(endpoint):
    if not isinstance(endpoint, str) or not call_rust(
        'validate_codex_destination', {'endpoint': endpoint}
    ):
        raise _unavailable()


def _unavailable():
    return SubscriptionCredentialUnavailableError(reason='credential_source_binding',
                                                  credential_source='tofu_oauth', transient=False)


def reject_bound_account(scoped):
    binding, repository = scoped
    accounts = SubscriptionAccounts(repository)
    for _ in range(3):
        try:
            accounts.reject_generation(binding)
            return
        except ModelRoutingError as error:
            if error.kind == 'subscription_account_unavailable':
                return
            if error.kind != 'model_routing_revision_conflict':
                raise
        except StorageError as error:
            if error.code != 'database_conflict':
                raise
    raise ModelRoutingError('Subscription rejection could not be recorded', kind='model_routing_revision_conflict')


def revalidate_codex_account(binding, repository):
    try:
        return SubscriptionAccounts(repository).revalidate(binding)
    except ModelRoutingError:
        raise _unavailable() from None


def resolve_codex_account_snapshot(binding, *, repository=None):
    from lib.oauth.codex import _access_snapshot, account_fingerprint

    try:
        account = SubscriptionAccounts(repository if repository is not None else ModelRoutingRepository())
        token = account.resolve(binding)
        snapshot = _access_snapshot(token)
        if snapshot is None or not snapshot.bearer_account_id or snapshot.account_id != snapshot.bearer_account_id:
            raise ValueError('Invalid Codex account credential')
        subject = account_fingerprint(snapshot.bearer_account_id)
        if not secrets.compare_digest(subject, account.revalidate(binding)):
            raise ValueError('Invalid Codex account credential')
        return snapshot
    except (ModelRoutingError, ValueError, TypeError):
        raise _unavailable() from None
