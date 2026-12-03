"""One semantic catalogue of subscription products — pure-Rust authority via `packages/tofu-oauth`."""
from __future__ import annotations

from dataclasses import dataclass

from lib.oauth._rust_bridge import call as _rust_call

OAUTH_METHOD, PLAN_KEY_METHOD, LOCAL_CLI_METHOD, API_CREDIT_METHOD = 'oauth', 'plan_key', 'local_cli', 'api_credit'
COMPANION_CREDIT_PREFIX = 'sub_credit_'
CREDENTIAL_TOFU, CREDENTIAL_VENDOR_CLI, CREDENTIAL_PLAN, CREDENTIAL_API_CREDIT = (
    'tofu', 'vendor_cli', 'plan_credential', 'api_credit')
AVAILABILITY_AVAILABLE, AVAILABILITY_PLANNED = 'available', 'planned'
TOFU_RUNTIME = 'tofu'


def canonical_subscription_id(value: str) -> str:
    return str(_rust_call('canonical_subscription_id', {'value': str(value or '')}))


def is_folded_plan_template(template_key: str) -> bool:
    return bool(_rust_call('is_folded_plan_template', {'template_key': str(template_key or '')}))


def companion_credit_provider_id(subscription_id: str) -> str:
    return str(_rust_call('companion_credit_provider_id', {'subscription_id': str(subscription_id or '')}))


def subscription_id_from_credit_provider(provider_id: str) -> str | None:
    return _rust_call('subscription_id_from_credit_provider', {'provider_id': str(provider_id or '')})


def primary_provider_id_for_subscription(subscription_id: str) -> str | None:
    return _rust_call('primary_provider_id_for_subscription', {'subscription_id': str(subscription_id or '')})


def classify_provider(provider_id: str, plan_subscription_ids=None) -> tuple[str, str | None]:
    plans = sorted({str(i) for i in (plan_subscription_ids or ()) if i})
    role, sub = _rust_call('classify_provider', {'provider_id': str(provider_id or ''), 'plan_subscription_ids': plans})
    return (str(role), sub)


def companion_api_preset(subscription_id: str) -> dict:
    return dict(_rust_call('companion_api_preset', {'subscription_id': str(subscription_id or '')}))


def resolve_companion_base_url(subscription_id: str, custom_base_url: str | None = None) -> str:
    return str(_rust_call('resolve_companion_base_url', {
        'subscription_id': str(subscription_id or ''),
        'custom_base_url': None if custom_base_url is None else str(custom_base_url),
    }))


def preferred_provider_rank(provider_id: str, preferred_provider_id: str, plan_subscription_ids=None) -> int:
    plans = sorted({str(i) for i in (plan_subscription_ids or ()) if i})
    return int(_rust_call('preferred_provider_rank', {
        'provider_id': str(provider_id or ''), 'preferred_provider_id': str(preferred_provider_id or ''),
        'plan_subscription_ids': plans,
    }))


def channel_tier(provider_id: str, plan_subscription_ids=None) -> int:
    plans = sorted({str(i) for i in (plan_subscription_ids or ()) if i})
    return int(_rust_call('channel_tier', {'provider_id': str(provider_id or ''), 'plan_subscription_ids': plans}))


@dataclass(frozen=True, slots=True)
class SubscriptionAccessSpec:
    method: str
    supported_runtimes: tuple[str, ...]
    multi_account: bool
    credential_owner: str
    availability: str = AVAILABILITY_AVAILABLE

    def as_dict(self) -> dict:
        return {
            'method': self.method, 'supported_runtimes': list(self.supported_runtimes),
            'multi_account': self.multi_account, 'credential_owner': self.credential_owner,
            'availability': self.availability,
        }


@dataclass(frozen=True, slots=True)
class SubscriptionSpec:
    provider_id: str
    name: str
    brand: str
    method: str
    multi_account: bool
    key_console_url: str = ''
    terms_url: str = ''
    account_provider: str = ''
    access_methods: tuple[SubscriptionAccessSpec, ...] = ()

    @property
    def is_oauth(self) -> bool:
        return self.method == OAUTH_METHOD

    @property
    def is_plan_key(self) -> bool:
        return self.method == PLAN_KEY_METHOD

    @property
    def is_local_cli(self) -> bool:
        return self.method == LOCAL_CLI_METHOD

    @property
    def accesses(self) -> tuple[SubscriptionAccessSpec, ...]:
        if self.access_methods:
            return self.access_methods
        owner = CREDENTIAL_VENDOR_CLI if self.is_local_cli else (CREDENTIAL_PLAN if self.is_plan_key else CREDENTIAL_TOFU)
        return (SubscriptionAccessSpec(self.method, (TOFU_RUNTIME,), self.multi_account, owner),)

    def access(self, method: str) -> SubscriptionAccessSpec | None:
        wanted = str(method or '').strip()
        return next((r for r in self.accesses if r.method == wanted), None)

    @property
    def supported_runtimes(self) -> tuple[str, ...]:
        seen = []
        for acc in self.accesses:
            if acc.availability == AVAILABILITY_AVAILABLE:
                for rt in acc.supported_runtimes:
                    if rt not in seen:
                        seen.append(rt)
        return tuple(seen)


def _spec_from_json(raw: dict) -> SubscriptionSpec:
    accesses = tuple(
        SubscriptionAccessSpec(
            method=str(a['method']), supported_runtimes=tuple(a.get('supported_runtimes') or ()),
            multi_account=bool(a['multi_account']), credential_owner=str(a['credential_owner']),
            availability=str(a.get('availability') or AVAILABILITY_AVAILABLE),
        ) for a in (raw.get('access_methods') or ())
    )
    return SubscriptionSpec(
        provider_id=str(raw['provider_id']), name=str(raw['name']), brand=str(raw['brand']),
        method=str(raw['method']), multi_account=bool(raw['multi_account']),
        key_console_url=str(raw.get('key_console_url') or ''), terms_url=str(raw.get('terms_url') or ''),
        account_provider=str(raw.get('account_provider') or ''), access_methods=accesses,
    )


def _oauth_specs() -> list[SubscriptionSpec]:
    return [_spec_from_json(r) for r in _rust_call('oauth_subscription_specs')]


def _plan_specs() -> list[SubscriptionSpec]:
    from lib.provider.provider_template_recipes import load_provider_templates
    return [_spec_from_json(r) for r in _rust_call('build_plan_specs', {'templates': list(load_provider_templates())}, sanitize=True)]


def subscription_specs(*, include_folded: bool = False) -> list[SubscriptionSpec]:
    from lib.provider.provider_template_recipes import load_provider_templates
    raw = _rust_call('build_subscription_specs', {
        'templates': list(load_provider_templates()), 'include_folded': bool(include_folded),
    }, sanitize=True)
    return [_spec_from_json(r) for r in raw]


def subscription_spec(provider: str) -> SubscriptionSpec | None:
    wanted = str(provider or '').strip()
    return next((r for r in subscription_specs(include_folded=True) if r.provider_id == wanted), None) if wanted else None


def subscription_provider_ids() -> set[str]:
    return {r.provider_id for r in subscription_specs(include_folded=True)}


def plan_subscription_ids() -> set[str]:
    return {r.provider_id for r in _plan_specs()}


def is_subscription_provider(provider: str) -> bool:
    return subscription_spec(provider) is not None


def plan_subscription(provider: str) -> SubscriptionSpec | None:
    spec = subscription_spec(provider)
    return spec if spec is not None and spec.is_plan_key else None


def oauth_subscription(provider: str) -> SubscriptionSpec | None:
    spec = subscription_spec(provider)
    return spec if spec is not None and spec.is_oauth else None


def account_provider_for_subscription(provider: str) -> str:
    wanted = str(provider or '').strip()
    if wanted in {'codex', 'claude', 'kimi', 'antigravity'}:
        return wanted
    spec = subscription_spec(wanted)
    return '' if spec is None else (spec.account_provider or spec.provider_id)


__all__ = [
    'API_CREDIT_METHOD', 'AVAILABILITY_AVAILABLE', 'AVAILABILITY_PLANNED', 'COMPANION_CREDIT_PREFIX',
    'CREDENTIAL_API_CREDIT', 'CREDENTIAL_PLAN', 'CREDENTIAL_TOFU', 'CREDENTIAL_VENDOR_CLI',
    'LOCAL_CLI_METHOD', 'OAUTH_METHOD', 'PLAN_KEY_METHOD', 'SubscriptionAccessSpec', 'SubscriptionSpec',
    'TOFU_RUNTIME', 'account_provider_for_subscription', 'canonical_subscription_id', 'channel_tier',
    'classify_provider', 'companion_api_preset', 'companion_credit_provider_id', 'is_folded_plan_template',
    'is_subscription_provider', 'oauth_subscription', 'plan_subscription', 'plan_subscription_ids',
    'preferred_provider_rank', 'primary_provider_id_for_subscription', 'resolve_companion_base_url',
    'subscription_id_from_credit_provider', 'subscription_provider_ids', 'subscription_spec', 'subscription_specs',
]
