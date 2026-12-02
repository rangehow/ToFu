"""Provider-reported quota for each connected coding plan."""

from __future__ import annotations

from lib.log import get_logger
from lib.provider.command_code_usage import PLAN_KEY as COMMAND_CODE_KEY
from lib.provider.command_code_usage import read_command_code_usage
from lib.provider.opencode_go_usage import PLAN_KEY as OPENCODE_GO_KEY
from lib.provider.opencode_go_usage import read_opencode_go_usage
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

PLAN_READERS = {
    OPENCODE_GO_KEY: read_opencode_go_usage,
    COMMAND_CODE_KEY: read_command_code_usage,
}
PLAN_QUOTA_ACCOUNT_CREDENTIAL = {
    'bailian_token_plan': 'account_credential_required',
    'bailian_coding_plan': 'account_credential_required',
    'opendesign': 'account_credential_required',
}
REASON_NOT_CONNECTED = 'not_connected'
REASON_NOT_INTEGRATED = 'usage_not_integrated'


def _connected_accounts(repository, boundary, provider_id: str) -> tuple[dict | None, str | None]:
    from lib.oauth.plan_accounts import account_id_for_credential, plan_credentials
    try:
        authority = repository.get(boundary)
    except Exception as error:
        logger.debug('[PlanQuota] authority unavailable for %s: %s', provider_id, error)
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
    accounts, default_account_id = _connected_accounts(repository, boundary, provider_id)
    return dict(
        _rust_bridge.call(
            'prov_unreadable_plan_summary',
            {
                'provider_id': provider_id,
                'account_ids': None if accounts is None else sorted(accounts),
                'default_account_id': default_account_id or '',
                'reason': PLAN_QUOTA_ACCOUNT_CREDENTIAL.get(provider_id, REASON_NOT_INTEGRATED),
            },
        )
    )


def _load_one_plan_quota(repository, boundary, provider_id: str) -> dict:
    reader = PLAN_READERS.get(provider_id)
    return reader(repository, boundary) if reader is not None else _unreadable_plan(repository, boundary, provider_id)


def load_plan_quotas(repository, boundary, plan_provider_ids) -> dict:
    ordered = list(plan_provider_ids)
    if len(ordered) <= 1:
        return {pid: _load_one_plan_quota(repository, boundary, pid) for pid in ordered}
    from concurrent.futures import ThreadPoolExecutor
    with ThreadPoolExecutor(max_workers=len(ordered)) as pool:
        futures = {pid: pool.submit(_load_one_plan_quota, repository, boundary, pid) for pid in ordered}
        return {pid: futures[pid].result() for pid in ordered}


__all__ = [
    'PLAN_QUOTA_ACCOUNT_CREDENTIAL', 'PLAN_READERS',
    'REASON_NOT_CONNECTED', 'REASON_NOT_INTEGRATED', 'load_plan_quotas',
]
