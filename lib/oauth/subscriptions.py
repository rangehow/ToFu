"""One semantic catalogue of subscription products, whatever their login method.

Vocabulary
----------
subscription
    An upstream plan the owner buys: ChatGPT, Claude, Kimi Code, OpenCode Go,
    Bailian Token Plan, …  It is identified by the provider id used in model
    routing (``codex``, ``claude``, ``kimi``, ``opencode_go``, …).
access method
    How one account authenticates *and* which execution engine may use it:
    ``oauth`` (browser/device sign-in owned by Tofu), ``plan_key`` (a
    plan-scoped API key), or ``local_cli`` (the vendor's own installed CLI
    owns the credential and Tofu records the verified account binding only).
    One subscription may publish several access methods; the plan identity
    stays one subscription.
runtime
    The engine that performs the agent loop: ``tofu`` (Tofu's own model-round
    loop) or a vendor runtime such as ``codex_app_server`` / ``acp``.
    ``packages/tofu-agent-runtime`` (Rust) owns runtime contracts and
    capabilities; this catalogue never executes a runtime.
account
    One authorized credential of a subscription. A subscription has at least
    one account; plan-key subscriptions and Codex OAuth accept many. A
    local-cli account is a verified host profile, not a copied secret.
default account
    The preferred account. Routing may rotate to any ready account; changing
    the default never grants or revokes supply.

This module is the single owner of that vocabulary. It deliberately contains no
network or storage access: callers resolve live status from the routing
aggregate and the token store.
"""
from __future__ import annotations

from dataclasses import dataclass

OAUTH_METHOD = 'oauth'
PLAN_KEY_METHOD = 'plan_key'
LOCAL_CLI_METHOD = 'local_cli'

# Who owns the credential material. Tofu never copies a vendor-CLI secret.
CREDENTIAL_TOFU = 'tofu'
CREDENTIAL_VENDOR_CLI = 'vendor_cli'
CREDENTIAL_PLAN = 'plan_credential'

AVAILABILITY_AVAILABLE = 'available'
AVAILABILITY_PLANNED = 'planned'

TOFU_RUNTIME = 'tofu'


@dataclass(frozen=True, slots=True)
class SubscriptionAccessSpec:
    """One legitimate way to use a subscription, with its execution engine.

    ``method`` is the account-authorization method; ``supported_runtimes``
    names agent runtimes that may execute turns for that account. A method
    whose runtime is not installed remains visible as ``planned`` rather than
    silently becoming callable.
    """

    method: str
    supported_runtimes: tuple[str, ...]
    multi_account: bool
    credential_owner: str
    availability: str = AVAILABILITY_AVAILABLE

    def as_dict(self) -> dict:
        return {
            'method': self.method,
            'supported_runtimes': list(self.supported_runtimes),
            'multi_account': self.multi_account,
            'credential_owner': self.credential_owner,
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
        """Every access method, synthesizing the legacy single method if needed."""
        if self.access_methods:
            return self.access_methods
        owner = (CREDENTIAL_VENDOR_CLI if self.is_local_cli else
                 CREDENTIAL_PLAN if self.is_plan_key else CREDENTIAL_TOFU)
        return (SubscriptionAccessSpec(
            self.method, (TOFU_RUNTIME,), self.multi_account, owner),)

    def access(self, method: str) -> SubscriptionAccessSpec | None:
        wanted = str(method or '').strip()
        return next((row for row in self.accesses if row.method == wanted), None)

    @property
    def supported_runtimes(self) -> tuple[str, ...]:
        seen = []
        for access in self.accesses:
            if access.availability != AVAILABILITY_AVAILABLE:
                continue
            for runtime in access.supported_runtimes:
                if runtime not in seen:
                    seen.append(runtime)
        return tuple(seen)


def _oauth_specs() -> list[SubscriptionSpec]:
    return [
        SubscriptionSpec('codex', 'ChatGPT (Codex)', 'openai', OAUTH_METHOD, True,
                         account_provider='codex', access_methods=(
                             SubscriptionAccessSpec(OAUTH_METHOD, (TOFU_RUNTIME,), True,
                                                    CREDENTIAL_TOFU),
                             SubscriptionAccessSpec(LOCAL_CLI_METHOD,
                                                    ('codex_app_server',), False,
                                                    CREDENTIAL_VENDOR_CLI),
                         )),
        SubscriptionSpec('claude', 'Claude (Pro/Max)', 'claude', OAUTH_METHOD, False,
                         account_provider='claude'),
        SubscriptionSpec('kimi', 'Kimi Code', 'kimi', OAUTH_METHOD, False,
                         account_provider='kimi'),
        # Google prohibits third-party Antigravity login and publishes no
        # third-party quota API. The official CLI owns the Google credential;
        # Tofu records only the verified local account binding.
        SubscriptionSpec('antigravity', 'Antigravity (Google)', 'antigravity',
                         LOCAL_CLI_METHOD, False, account_provider='antigravity',
                         access_methods=(
                             SubscriptionAccessSpec(LOCAL_CLI_METHOD, ('acp',), False,
                                                    CREDENTIAL_VENDOR_CLI),
                         )),
    ]


def _plan_specs() -> list[SubscriptionSpec]:
    from lib.provider.provider_template_recipes import load_provider_templates

    specs = []
    for template in load_provider_templates():
        if template.get('category') != 'subscription' or not isinstance(template.get('subscription'), dict):
            continue
        key = str(template.get('key') or '')
        if not key:
            continue
        subscription = template['subscription']
        specs.append(SubscriptionSpec(
            provider_id=key,
            name=str(template.get('name') or key),
            brand=str(template.get('brand') or 'generic'),
            method=PLAN_KEY_METHOD,
            multi_account=True,
            key_console_url=str(subscription.get('key_console_url') or ''),
            terms_url=str((template.get('catalog_source') or {}).get('url') or ''),
            access_methods=(
                SubscriptionAccessSpec(PLAN_KEY_METHOD, (TOFU_RUNTIME,), True,
                                       CREDENTIAL_PLAN),
            ),
        ))
    return specs


def subscription_specs() -> list[SubscriptionSpec]:
    """Every subscription, account-backed first, then plan keys by display name."""
    return [*_oauth_specs(), *sorted(_plan_specs(), key=lambda row: row.name.casefold())]


def subscription_spec(provider: str) -> SubscriptionSpec | None:
    wanted = str(provider or '').strip()
    if not wanted:
        return None
    return next((row for row in subscription_specs() if row.provider_id == wanted), None)


def subscription_provider_ids() -> set[str]:
    return {row.provider_id for row in subscription_specs()}


def is_subscription_provider(provider: str) -> bool:
    return subscription_spec(provider) is not None


def plan_subscription(provider: str) -> SubscriptionSpec | None:
    spec = subscription_spec(provider)
    return spec if spec is not None and spec.is_plan_key else None


def oauth_subscription(provider: str) -> SubscriptionSpec | None:
    spec = subscription_spec(provider)
    return spec if spec is not None and spec.is_oauth else None


def account_provider_for_subscription(provider: str) -> str:
    """Account privacy namespace for a subscription.

    OAuth account rows live under the OAuth provider namespace
    (``codex``/``claude``/``kimi``); plan-key accounts are scoped by their
    template key. The split keeps legacy Codex rows valid without a migration.
    The OAuth fast path avoids reloading the provider-template catalogue on
    every dispatch-time account binding.
    """
    wanted = str(provider or '').strip()
    if wanted in {'codex', 'claude', 'kimi', 'antigravity'}:
        return wanted
    spec = subscription_spec(wanted)
    if spec is None:
        return ''
    return spec.account_provider or spec.provider_id


__all__ = [
    'AVAILABILITY_AVAILABLE',
    'AVAILABILITY_PLANNED',
    'CREDENTIAL_PLAN',
    'CREDENTIAL_TOFU',
    'CREDENTIAL_VENDOR_CLI',
    'LOCAL_CLI_METHOD',
    'OAUTH_METHOD',
    'PLAN_KEY_METHOD',
    'SubscriptionAccessSpec',
    'SubscriptionSpec',
    'TOFU_RUNTIME',
    'account_provider_for_subscription',
    'is_subscription_provider',
    'oauth_subscription',
    'plan_subscription',
    'subscription_provider_ids',
    'subscription_spec',
    'subscription_specs',
]