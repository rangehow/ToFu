"""Provider-reported quota for each connected coding plan.

A plan's vendor meters can only come from that vendor, so this module owns the
one join point between a subscription provider id and the reader that asks the
provider: ``PLAN_READERS``. A reader answers with the provider's own numbers or
with an explicit ``unavailable`` reason; nothing here estimates a quota from
local records.

A connected plan whose vendor publishes quota only to an *account-level*
credential still has to say so. Alibaba Model Studio is that case: the personal
Token Plan percentage is served by the console BFF action
``zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage`` (the action the
official ``bl usage token-plan`` command calls) through the
``bailian-cs.console.aliyun.com`` gateway, which requires a console access
token or an Aliyun AccessKey exchange. The team APIs
``GET /tokenplan/subscription/stats`` and ``/seat-detail`` on
``modelstudio.cn-beijing.aliyuncs.com`` require a Date header and an
ACS-signed AccessKey. A Token Plan key (``sk-sp-…``) authenticates inference
alone: ``GET /compatible-mode/v1/models`` answers 200 and a chat request
answers 429 with the plan's exhaustion/reset instant, but the key is rejected
as ``BailianGateway.Login.NotLogined`` by the console gateway and as
``InvalidAccessKeyId.NotFound`` by the OpenAPI gateway. The plan therefore
states ``account_credential_required`` instead of an empty slot.

OpenDesign is the same shape for a different reason: its plan API key
authenticates the OpenAI-compatible link host (``amr-link.open-design.ai``),
while the wallet percentage is a console control-plane read
(``amr-api.open-design.ai/api/v1/wallet/balance``) that only the signed-in
control key can perform; ``/v1/usage`` on the link host is 404. Command Code is
the readable counterpart: its plan key reads the rolling 5-hour and weekly
``windowLimits`` from ``/alpha/billing/credits``.
"""

from __future__ import annotations

from lib.log import get_logger
from lib.provider.command_code_usage import PLAN_KEY as COMMAND_CODE_KEY
from lib.provider.command_code_usage import read_command_code_usage
from lib.provider.opencode_go_usage import PLAN_KEY as OPENCODE_GO_KEY
from lib.provider.opencode_go_usage import read_opencode_go_usage

logger = get_logger(__name__)

#: Plan provider id → reader. A plan without an entry keeps its local record
#: only, reported as ``usage_not_integrated`` rather than as a zero.
PLAN_READERS = {
    OPENCODE_GO_KEY: read_opencode_go_usage,
    COMMAND_CODE_KEY: read_command_code_usage,
}

#: Plans whose vendor exposes quota only to an account-level credential. The
#: value is the reason the Settings card shows; it names what is missing, not a
#: failure of the plan key itself. Bailian's personal Token Plan percentage is a
#: console-account meter (``zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage``);
#: its inference key (``sk-sp-…``) cannot read it.
PLAN_QUOTA_ACCOUNT_CREDENTIAL = {
    'bailian_token_plan': 'account_credential_required',
    'bailian_coding_plan': 'account_credential_required',
    # OpenDesign's wallet percentage is the console control-plane read
    # ``GET https://amr-api.open-design.ai/api/v1/wallet/balance`` with the
    # signed-in control key. The OpenDesign API key authenticates inference on
    # ``https://amr-link.open-design.ai/v1`` only; ``/v1/usage`` there is 404.
    'opendesign': 'account_credential_required',
}

REASON_NOT_CONNECTED = 'not_connected'
REASON_NOT_INTEGRATED = 'usage_not_integrated'


def _unavailable(reason: str) -> dict:
    return {'source': 'provider_api', 'status': 'unavailable', 'reason': reason}


def _connected_accounts(repository, boundary,
                       provider_id: str) -> tuple[dict | None, str | None]:
    """Every enabled plan account id, plus the stored default when there is one.

    Account ids come from the credential identity alone (the same derivation
    the account inventory uses), so a plan with no reader still answers per
    account instead of leaving the card empty.  An unreadable owner authority
    answers ``(None, None)`` so the caller reports that, never "not connected".
    """
    from lib.oauth.plan_accounts import account_id_for_credential, plan_credentials

    try:
        authority = repository.get(boundary)
    except Exception as error:  # a storage failure is not "no accounts"
        logger.debug('[PlanQuota] authority unavailable for %s: %s',
                     provider_id, error)
        return None, None
    document = authority.document
    accounts: dict[str, dict] = {}
    default_account_id = None
    defaults = {
        row.get('credential_id') for row in document.get('subscription_accounts') or ()
        if row.get('provider') == provider_id and row.get('is_default')
    }
    for credential in plan_credentials(document, provider_id):
        if not credential.get('enabled', True):
            continue
        credential_id = str(credential.get('credential_id') or '')
        if not credential_id:
            continue
        account_id = account_id_for_credential(provider_id, credential_id)
        accounts[account_id] = credential
        if credential_id in defaults:
            default_account_id = account_id
    return accounts, default_account_id


def _unreadable_plan(repository, boundary, provider_id: str) -> dict:
    """Why this plan has no provider reading, stated per connected account.

    ``not_connected`` when no account exists; otherwise the plan's declared
    reason (its vendor needs an account-level credential) or
    ``usage_not_integrated`` when this project has no reader yet. No reading is
    fabricated for either case.
    """
    accounts, default_account_id = _connected_accounts(repository, boundary,
                                                       provider_id)
    if accounts is None:
        return _unavailable('credential_unavailable')
    if not accounts:
        return _unavailable(REASON_NOT_CONNECTED)
    reason = PLAN_QUOTA_ACCOUNT_CREDENTIAL.get(provider_id, REASON_NOT_INTEGRATED)
    summary = {
        'source': 'provider_api',
        'status': 'unavailable',
        'reason': reason,
        'accounts': {account_id: _unavailable(reason)
                     for account_id in sorted(accounts)},
    }
    if default_account_id:
        summary['default_account_id'] = default_account_id
    return summary


def _load_one_plan_quota(repository, boundary, provider_id: str) -> dict:
    reader = PLAN_READERS.get(provider_id)
    if reader is not None:
        return reader(repository, boundary)
    return _unreadable_plan(repository, boundary, provider_id)


def load_plan_quotas(repository, boundary, plan_provider_ids) -> dict:
    """Provider usage for every connected plan, readable or explicitly not."""
    ordered = list(plan_provider_ids)
    if len(ordered) <= 1:
        return {
            provider_id: _load_one_plan_quota(repository, boundary, provider_id)
            for provider_id in ordered
        }
    from concurrent.futures import ThreadPoolExecutor

    with ThreadPoolExecutor(max_workers=len(ordered)) as pool:
        futures = {
            provider_id: pool.submit(_load_one_plan_quota, repository, boundary, provider_id)
            for provider_id in ordered
        }
        return {provider_id: futures[provider_id].result() for provider_id in ordered}


__all__ = [
    'PLAN_QUOTA_ACCOUNT_CREDENTIAL',
    'PLAN_READERS',
    'REASON_NOT_CONNECTED',
    'REASON_NOT_INTEGRATED',
    'load_plan_quotas',
]
