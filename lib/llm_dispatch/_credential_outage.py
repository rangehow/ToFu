"""Credential-source outage routing shared by dispatch retry loops (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)


def credential_source_outage(error):
    from lib.llm.llm_errors import (
        LocalRequestPreparationError, SubscriptionCredentialUnavailableError,
        SubscriptionLoginRequiredError)
    if not isinstance(error, LocalRequestPreparationError) or error.provider_reached:
        return None
    cause = error.__cause__
    return cause if isinstance(
        cause, (SubscriptionCredentialUnavailableError, SubscriptionLoginRequiredError)) else None


def _bound_account_id(slot) -> str:
    scoped = getattr(slot, 'subscription_account', None)
    binding = scoped[0] if isinstance(scoped, tuple) and scoped else scoped
    return getattr(binding, 'account_id', '') or ''


def _cred_slot_info(slot) -> dict:
    return {
        'key_name': str(getattr(slot, 'key_name', '') or ''),
        'oauth': str(getattr(slot, 'oauth', '') or ''),
        'bound_account_id': _bound_account_id(slot),
        'route_credential_id': str(getattr(slot, 'route_credential_id', '') or ''),
        'routing_owner_user_id': int(getattr(slot, 'routing_owner_user_id', 0) or 0),
        'routing_tenant_id': str(getattr(slot, 'routing_tenant_id', '') or ''),
    }


def _shares_credential_source(slot, failed) -> bool:
    return bool(_bridge.call('outage_credential_shares_source', {
        'slot': _cred_slot_info(slot),
        'failed': _cred_slot_info(failed),
    }))


def _requesting_owner(owner_user_id):
    from lib.identity import require_user_id
    try:
        return require_user_id(owner_user_id, context='credential outage routing')
    except ValueError:
        return None


def _learned_credential(slot, owner):
    if (owner is None or slot.routing_owner_user_id != owner
            or not slot.route_credential_id):
        return None
    return owner, slot.routing_tenant_id, slot.route_credential_id


def _learned_account(slot, owner):
    account_id = _bound_account_id(slot)
    if owner is None or slot.routing_owner_user_id != owner or not account_id:
        return None
    return owner, slot.routing_tenant_id, account_id, slot.oauth


class CredentialOutageRouting:
    """Request-local credential-source exclusions plus learned cooldowns."""

    def __init__(self, dispatcher=None, owner_user_id=None):
        self._dispatcher = dispatcher
        self._owner = _requesting_owner(owner_user_id)
        self.failed_keys: set[str] = set()
        self.cooled_keys: set[str] = self._learned_cooled_keys()

    @property
    def keys(self) -> set[str]:
        return self.failed_keys | self.cooled_keys

    def _slots(self):
        return list(self._dispatcher.slots) if self._dispatcher is not None else []

    def _learned_cooled_keys(self) -> set[str]:
        from lib.model_routing.health import (
            HealthTarget, existing_owner_health_registry, owner_health_learned)
        if self._owner is None or not owner_health_learned():
            return set()
        cooled = set()
        for slot in self._slots():
            account = _learned_account(slot, self._owner)
            if account is not None:
                owner, tenant, account_id, provider = account
                registry = existing_owner_health_registry(owner, tenant)
                if registry is not None and registry.target_unavailable(
                        HealthTarget('subscription_account', account_id, provider)):
                    cooled.add(slot.key_name)
                continue
            learned = _learned_credential(slot, self._owner)
            if learned is None:
                continue
            owner, tenant, credential_id = learned
            registry = existing_owner_health_registry(owner, tenant)
            if registry is not None and registry.target_unavailable(
                    HealthTarget('credential', credential_id)):
                cooled.add(slot.key_name)
        return cooled

    def retry_cooled(self) -> bool:
        if not self.cooled_keys:
            return False
        self.cooled_keys.clear()
        return True

    def absorb(self, error, slot, *, log_prefix='') -> bool:
        cause = credential_source_outage(error)
        if cause is None:
            return False
        from lib.llm.llm_errors import SubscriptionLoginRequiredError
        from lib.model_routing.health import (
            CREDENTIAL_SOURCE_UNAVAILABLE, HealthTarget, classify_failure,
            owner_health_registry)
        if isinstance(cause, SubscriptionLoginRequiredError):
            reason, source = 'sign_in_required', slot.oauth or 'subscription'
        else:
            reason, source = cause.reason, cause.credential_source

        impact = _bridge.call('outage_credential_impact', {
            'failed': _cred_slot_info(slot),
            'pool': [_cred_slot_info(c) for c in self._slots()],
            'owner': self._owner,
        })
        keys = set(impact.get('keys') or ())
        self.failed_keys |= keys
        self.cooled_keys -= keys
        scope = classify_failure(kind=CREDENTIAL_SOURCE_UNAVAILABLE)
        for owner, tenant, account_id, provider in impact.get('learned_accounts') or ():
            owner_health_registry(owner, tenant).record_failure(
                HealthTarget('subscription_account', account_id, provider),
                reason=f'{CREDENTIAL_SOURCE_UNAVAILABLE}:{reason}')
        for owner, tenant, credential_id in impact.get('learned_credentials') or ():
            owner_health_registry(owner, tenant).record_failure(
                HealthTarget(scope, credential_id),
                reason=f'{CREDENTIAL_SOURCE_UNAVAILABLE}:{reason}')
        logger.warning(
            '%s credential source unavailable (%s, source=%s) — excluding %d '
            'slot(s) sharing it and trying other eligible slots',
            log_prefix, reason, source, len(keys))
        return True

    def note_success(self, slot) -> None:
        from lib.model_routing.health import (
            HealthTarget, existing_owner_health_registry, owner_health_learned)
        if not owner_health_learned():
            return
        account = _learned_account(slot, self._owner)
        if account is not None:
            owner, tenant, account_id, provider = account
            registry = existing_owner_health_registry(owner, tenant)
            if registry is not None:
                registry.clear_target(
                    HealthTarget('subscription_account', account_id, provider))
            return
        learned = _learned_credential(slot, self._owner)
        if learned is None:
            return
        owner, tenant, credential_id = learned
        registry = existing_owner_health_registry(owner, tenant)
        if registry is not None:
            registry.clear_target(HealthTarget('credential', credential_id))
