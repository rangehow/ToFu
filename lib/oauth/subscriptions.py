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

try:
    import tofu_model_routing as _native
except ImportError:
    _native = None

OAUTH_METHOD = 'oauth'
PLAN_KEY_METHOD = 'plan_key'
LOCAL_CLI_METHOD = 'local_cli'
API_CREDIT_METHOD = 'api_credit'

COMPANION_CREDIT_PREFIX = 'sub_credit_'

# Who owns the credential material. Tofu never copies a vendor-CLI secret.
CREDENTIAL_TOFU = 'tofu'
CREDENTIAL_VENDOR_CLI = 'vendor_cli'
CREDENTIAL_PLAN = 'plan_credential'
CREDENTIAL_API_CREDIT = 'api_credit'

AVAILABILITY_AVAILABLE = 'available'
AVAILABILITY_PLANNED = 'planned'

TOFU_RUNTIME = 'tofu'

_COMPANION_PRESETS: dict[str, tuple[str, str, str, str, str, str]] = {
    'codex': (
        'OpenAI API',
        'https://api.openai.com/v1',
        'openai_chat',
        'openai',
        'openai',
        'https://platform.openai.com/api-keys',
    ),
    'claude': (
        'Anthropic API',
        'https://api.anthropic.com/v1',
        'anthropic_messages',
        'anthropic',
        '',
        'https://console.anthropic.com/settings/keys',
    ),
    'kimi': (
        'Moonshot API',
        'https://api.moonshot.cn/v1',
        'openai_chat',
        'openai',
        'kimi',
        'https://platform.moonshot.cn/console/api-keys',
    ),
    'antigravity': (
        'Google Gemini API',
        'https://generativelanguage.googleapis.com/v1beta/openai',
        'openai_chat',
        'openai',
        'gemini',
        'https://aistudio.google.com/apikey',
    ),
    'ark_coding_plan': (
        'Volcengine Ark API',
        'https://ark.cn-beijing.volces.com/api/v3',
        'openai_chat',
        'openai',
        'doubao',
        'https://console.volcengine.com/ark/region:ark+cn-beijing/apiKey',
    ),
    'bailian_coding_plan': (
        'Alibaba DashScope API',
        'https://dashscope.aliyuncs.com/compatible-mode/v1',
        'openai_chat',
        'openai',
        'qwen',
        'https://bailian.console.aliyun.com/?apiKey=1',
    ),
    'bailian_token_plan': (
        'Alibaba DashScope API',
        'https://dashscope.aliyuncs.com/compatible-mode/v1',
        'openai_chat',
        'openai',
        'qwen',
        'https://bailian.console.aliyun.com/?apiKey=1',
    ),
    'tencent_coding_plan': (
        'Tencent Cloud API',
        'https://api.lkeap.cloud.tencent.com/v1',
        'openai_chat',
        'openai',
        '',
        'https://console.cloud.tencent.com/lkeap/api',
    ),
    'minimax_mplan': (
        'MiniMax API',
        'https://api.minimax.cn/v1',
        'openai_chat',
        'openai',
        '',
        'https://platform.minimaxi.com/user-center/basic-information/interface-key',
    ),
    'opencode_go': (
        'OpenCode Zen API',
        'https://opencode.ai/zen/v1',
        'openai_chat',
        'openai',
        '',
        'https://opencode.ai/auth',
    ),
    'command_code': (
        'Command Code API',
        'https://api.commandcode.ai/provider/v1',
        'openai_chat',
        'openai',
        'command_code',
        'https://commandcode.ai/settings/keys',
    ),
    'opendesign': (
        'Open Design API',
        'https://amr-link.open-design.ai/v1',
        'openai_chat',
        'openai',
        'opendesign',
        'https://open-design.ai/cloud/api-keys',
    ),
}


def canonical_subscription_id(value: str) -> str:
    """Canonical subscription id (Rust authority in packages/tofu-model-routing)."""
    text = str(value or '').strip()
    if _native is not None and hasattr(_native, 'canonical_subscription_id'):
        return _native.canonical_subscription_id(text)
    if not text:
        return ''
    if text.startswith(COMPANION_CREDIT_PREFIX):
        return canonical_subscription_id(text[len(COMPANION_CREDIT_PREFIX):])
    if text == 'oauth_codex':
        return 'codex'
    if text == 'oauth_claude':
        return 'claude'
    if text in {'oauth_kimi', 'kimi_code'}:
        return 'kimi'
    return text


def is_folded_plan_template(template_key: str) -> bool:
    text = str(template_key or '').strip()
    if _native is not None and hasattr(_native, 'is_folded_plan_template'):
        return bool(_native.is_folded_plan_template(text))
    return text == 'kimi_code'


def companion_credit_provider_id(subscription_id: str) -> str:
    text = str(subscription_id or '').strip()
    if _native is not None and hasattr(_native, 'companion_credit_provider_id'):
        return _native.companion_credit_provider_id(text)
    canonical = canonical_subscription_id(text)
    return f'{COMPANION_CREDIT_PREFIX}{canonical}' if canonical else ''


def subscription_id_from_credit_provider(provider_id: str) -> str | None:
    text = str(provider_id or '').strip()
    if _native is not None and hasattr(_native, 'subscription_id_from_credit_provider'):
        return _native.subscription_id_from_credit_provider(text)
    if not text.startswith(COMPANION_CREDIT_PREFIX):
        return None
    canonical = canonical_subscription_id(text[len(COMPANION_CREDIT_PREFIX):])
    return canonical or None


def primary_provider_id_for_subscription(subscription_id: str) -> str | None:
    text = str(subscription_id or '').strip()
    if _native is not None and hasattr(_native, 'primary_provider_id_for_subscription'):
        return _native.primary_provider_id_for_subscription(text)
    canonical = canonical_subscription_id(text)
    if canonical in {'', 'antigravity'}:
        return None
    if canonical in {'codex', 'claude', 'kimi'}:
        return f'oauth_{canonical}'
    return canonical


def classify_provider(provider_id: str, plan_subscription_ids=None) -> tuple[str, str | None]:
    text = str(provider_id or '').strip()
    plans = sorted({str(item) for item in (plan_subscription_ids or ()) if item})
    if _native is not None and hasattr(_native, 'classify_provider'):
        return _native.classify_provider(text, plans)
    if not text:
        return ('standalone', None)
    credit_sub = subscription_id_from_credit_provider(text)
    if credit_sub is not None:
        return ('subscription_api_credit', credit_sub)
    if text in {'oauth_codex', 'oauth_claude', 'oauth_kimi'}:
        return ('subscription_primary', canonical_subscription_id(text))
    if text == 'kimi_code' or text in set(plans):
        return ('subscription_primary', canonical_subscription_id(text))
    return ('standalone', None)


def companion_api_preset(subscription_id: str) -> dict:
    """Official companion API credit preset (Rust authority with Python oracle)."""
    text = str(subscription_id or '').strip()
    if _native is not None and hasattr(_native, 'companion_api_preset'):
        return dict(_native.companion_api_preset(text))
    canonical = canonical_subscription_id(text)
    label, default_url, protocol, discovery_protocol, template_key, console_url = (
        _COMPANION_PRESETS.get(canonical, ('API', '', 'openai_chat', 'openai', '', ''))
    )
    return {
        'subscription_id': canonical,
        'provider_id': companion_credit_provider_id(canonical),
        'label': label,
        'default_base_url': default_url,
        'protocol': protocol,
        'discovery_protocol': discovery_protocol,
        'template_key': template_key,
        'key_console_url': console_url,
        'requires_custom_base_url': not bool(default_url),
    }


def resolve_companion_base_url(subscription_id: str, custom_base_url: str | None = None) -> str:
    """Resolve and validate the companion API credit base URL."""
    text = str(subscription_id or '').strip()
    override = None if custom_base_url is None else str(custom_base_url)
    if _native is not None and hasattr(_native, 'resolve_companion_base_url'):
        return _native.resolve_companion_base_url(text, override)
    preset = companion_api_preset(text)
    candidate = (override or '').strip() or preset['default_base_url']
    if not candidate:
        raise ValueError('base_url_required')
    if len(candidate) > 2048 or any(ord(ch) < 32 or ord(ch) == 127 for ch in candidate):
        raise ValueError('base_url_invalid')
    lowered = candidate.lower()
    if not (lowered.startswith('https://') or lowered.startswith('http://')):
        raise ValueError('base_url_scheme_invalid')
    authority = candidate.split('://', 1)[1].split('/', 1)[0]
    if not authority or '@' in authority:
        raise ValueError('base_url_invalid')
    return candidate.rstrip('/')


def preferred_provider_rank(provider_id: str, preferred_provider_id: str,
                            plan_subscription_ids=None) -> int:
    plans = sorted({str(item) for item in (plan_subscription_ids or ()) if item})
    if _native is not None and hasattr(_native, 'preferred_provider_rank'):
        return int(_native.preferred_provider_rank(
            str(provider_id or ''), str(preferred_provider_id or ''), plans))
    preferred = str(preferred_provider_id or '').strip()
    if not preferred or provider_id == preferred:
        return 0
    pref_role, pref_sub = classify_provider(preferred, plans)
    cand_role, cand_sub = classify_provider(provider_id, plans)
    if (pref_role == 'subscription_primary'
            and cand_role == 'subscription_api_credit'
            and pref_sub is not None and pref_sub == cand_sub):
        return 1
    return 2


def channel_tier(provider_id: str, plan_subscription_ids=None) -> int:
    plans = sorted({str(item) for item in (plan_subscription_ids or ()) if item})
    if _native is not None and hasattr(_native, 'channel_tier'):
        return int(_native.channel_tier(str(provider_id or ''), plans))
    role, _ = classify_provider(provider_id, plans)
    if role == 'subscription_primary':
        return 0
    if role == 'subscription_api_credit':
        return 1
    return 2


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
                         key_console_url='https://www.kimi.com/code/console',
                         terms_url='https://www.kimi.com/code/docs/en/kimi-code/models.html',
                         account_provider='kimi', access_methods=(
                             SubscriptionAccessSpec(OAUTH_METHOD, (TOFU_RUNTIME,), False,
                                                    CREDENTIAL_TOFU),
                             SubscriptionAccessSpec(PLAN_KEY_METHOD, (TOFU_RUNTIME,), True,
                                                    CREDENTIAL_PLAN),
                         )),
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


def subscription_specs(*, include_folded: bool = False) -> list[SubscriptionSpec]:
    """Every subscription, account-backed first, then plan keys by display name.

    Plan-key templates folded into an account-backed subscription (e.g.
    ``kimi_code`` -> ``kimi``) are omitted from the directory by default so the
    UI never presents duplicate cards for the same product.
    """
    plans = [row for row in _plan_specs()
             if include_folded or not is_folded_plan_template(row.provider_id)]
    return [*_oauth_specs(), *sorted(plans, key=lambda row: row.name.casefold())]


def subscription_spec(provider: str) -> SubscriptionSpec | None:
    wanted = str(provider or '').strip()
    if not wanted:
        return None
    return next((row for row in subscription_specs(include_folded=True)
                 if row.provider_id == wanted), None)


def subscription_provider_ids() -> set[str]:
    return {row.provider_id for row in subscription_specs(include_folded=True)}


def plan_subscription_ids() -> set[str]:
    return {row.provider_id for row in _plan_specs()}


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
    'API_CREDIT_METHOD',
    'AVAILABILITY_AVAILABLE',
    'AVAILABILITY_PLANNED',
    'COMPANION_CREDIT_PREFIX',
    'CREDENTIAL_API_CREDIT',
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
    'canonical_subscription_id',
    'channel_tier',
    'classify_provider',
    'companion_api_preset',
    'companion_credit_provider_id',
    'is_folded_plan_template',
    'is_subscription_provider',
    'oauth_subscription',
    'plan_subscription',
    'plan_subscription_ids',
    'preferred_provider_rank',
    'primary_provider_id_for_subscription',
    'resolve_companion_base_url',
    'subscription_id_from_credit_provider',
    'subscription_provider_ids',
    'subscription_spec',
    'subscription_specs',
]