"""Authenticated subscription account and directory adapter.

One API surface serves every subscription: OAuth account generations and
plan-key accounts share inventory, alias, default and removal commands. The
connection method selects how an account is authorized, never which semantics
apply.
"""
import contextlib
import contextvars
import re
import time

from quart import request

from lib.agent_core.storage_errors import StorageError
from lib.api_response import api_bad_request, api_conflict, api_not_found, api_ok
from lib.log import get_logger
from lib.model_routing.domain import ModelRoutingError
from lib.model_routing.repository import ModelRoutingRepository, OwnerBoundary
from lib.oauth.accounts import SubscriptionAccounts
from lib.oauth.generated_accounts_http import (
    COMMAND_FIELDS, COMMAND_OPTIONAL, COMMAND_REQUEST)
from lib.oauth.manager import account_flow
from lib.oauth.subscriptions import (
    is_subscription_provider, oauth_subscription, plan_subscription)
from lib.openapi import api_meta
from lib.request_parser import BadRequest, parse_body, require_str
from .auth import request_principal, require_scope


logger = get_logger(__name__)


def _identity():
    principal = request_principal()
    return OwnerBoundary.create(principal.require_owner(context='subscription accounts'), principal.tenant_id)


def _service():
    return SubscriptionAccounts(ModelRoutingRepository())


def _identifier(data, field, pattern):
    value = require_str(data, field, max_len=256, strip=False)
    if not re.fullmatch(pattern, value):
        raise BadRequest('Invalid subscription identifier', field=field)
    return value


def _provider(data):
    value = require_str(data, 'provider', max_len=64, strip=False)
    if not is_subscription_provider(value):
        raise BadRequest('Unknown subscription', field='provider')
    return value


def _error(error):
    kind = str(getattr(error, 'kind', '') or '')
    if kind in {'model_routing_revision_conflict', 'subscription_account_exists',
                'subscription_account_supply_exists'}:
        return api_conflict(str(error))
    if kind in {'subscription_account_supply_unavailable',
                'subscription_account_key_rejected',
                'subscription_account_base_url_required',
                'subscription_account_base_url_invalid',
                'subscription_account_alias_invalid',
                'subscription_tier_invalid'}:
        return api_bad_request(str(error))
    if kind in {'subscription_account_unavailable', 'subscription_account_flow_unavailable'}:
        return api_not_found('Subscription account or flow unavailable')
    raise error


_request_authority: contextvars.ContextVar = contextvars.ContextVar(
    'oauth_accounts_request_authority', default=None)


@contextlib.contextmanager
def _authority_snapshot():
    slot: dict = {}
    token = _request_authority.set(slot)
    try:
        yield slot
    finally:
        _request_authority.reset(token)


def _plan_provider_ids(boundary):
    """Committed provider ids that name a coding-plan (subscription) template."""
    from lib.provider.provider_template_recipes import load_provider_templates
    plan_keys = {row['key'] for row in load_provider_templates()
                 if row.get('category') == 'subscription'}
    authority = ModelRoutingRepository().get(boundary)
    slot = _request_authority.get()
    if slot is not None:
        slot[boundary] = authority
    providers = authority.document.get('providers') or []
    return sorted({row['provider_id'] for row in providers
                   if isinstance(row, dict) and row.get('provider_id') in plan_keys})


def register_accounts(blueprint):
    @blueprint.route('/api/v1/oauth/subscriptions', methods=['GET'])
    @require_scope('admin')
    @api_meta(summary='List every subscription with account and connection status',
              tags=['capabilities'], scope='admin')
    def oauth_subscription_directory():
        if request.args:
            return api_bad_request('Unexpected subscription parameters')
        return api_ok(_service().directory(_identity()))

    @blueprint.route('/api/v1/oauth/accounts', methods=['GET'])
    @require_scope('admin')
    @api_meta(summary='List one subscription’s accounts', tags=['capabilities'], scope='admin')
    def oauth_accounts_inventory():
        if set(request.args) != {'provider'} or len(request.args.getlist('provider')) != 1:
            return api_bad_request('Expected one provider', field='provider')
        try:
            provider = _provider(request.args)
        except BadRequest as error:
            return api_bad_request(str(error), field='provider')
        boundary = _identity()
        inventory = _service().inventory(boundary, provider)
        if oauth_subscription(provider) is not None:
            account_ids = [row['account_id'] for row in inventory['accounts']]
            try:
                from lib.oauth.account_usage import load_account_usage

                inventory['usage'] = load_account_usage(
                    boundary.owner_user_id, provider=provider, account_ids=account_ids)
            except (StorageError, RuntimeError) as error:  # local analytics must not hide account management
                logger.warning('[OAuth] local account usage unavailable: %s', error)
                inventory['usage'] = {'source': 'local_record', 'provider': provider,
                                      'status': 'unavailable'}
        return api_ok(inventory)

    @blueprint.route('/api/v1/oauth/usage', methods=['GET'])
    @require_scope('admin')
    @api_meta(summary='Local subscription usage record per login', tags=['capabilities'], scope='admin')
    def oauth_subscription_usage():
        if request.args:
            return api_bad_request('Unexpected usage parameters')
        from lib.oauth.token_store import token_snapshot

        boundary = _identity()
        plan_ids = []
        with _authority_snapshot() as authority_slot:
            try:
                from lib.oauth.account_usage import load_subscription_usage

                plan_ids = _plan_provider_ids(boundary)
                usage = load_subscription_usage(
                    boundary.owner_user_id, plan_provider_ids=plan_ids)
            except (StorageError, RuntimeError, ModelRoutingError) as error:  # local analytics must not hide account management
                logger.warning('[OAuth] local subscription usage unavailable: %s', error)
                usage = {'source': 'local_record', 'status': 'unavailable'}
            # Provider meters are read by their own route: a vendor network call
            # can take seconds and must never delay the local record above.
            # Published plan prices are provider facts, kept separate from the
            # local record. A missing or ambiguous price stays explicit and never
            # removes the usage projection above.
            try:
                from lib.oauth.subscription_pricing import build_subscription_pricing
                from lib.oauth.subscription_tiers import detect_tiers

                with token_snapshot():
                    service = _service()
                    cached_authority = authority_slot.get(boundary)
                    if (cached_authority is not None
                            and isinstance(service, SubscriptionAccounts)):
                        directory = service.directory(boundary, authority=cached_authority)
                    else:
                        directory = service.directory(boundary)
                    subscriptions = directory.get('subscriptions') or []
                    selections = directory.get('tierSelections') or {}
                    usage['subscriptionPricing'] = build_subscription_pricing(
                        subscriptions, selections=selections,
                        detected=detect_tiers([
                            row for row in subscriptions
                            if row.get('provider') not in selections]))
                    usage['subscriptionPricing']['revision'] = directory.get(
                        'revision', 0)
            except Exception as error:
                logger.warning('[OAuth] subscription pricing unavailable: %s', error)
                usage['subscriptionPricing'] = {
                    'exchangeRate': {'usdToCny': None, 'source': 'unavailable',
                                     'updatedAt': 0},
                    'providers': {},
                    'revision': 0,
                }
        return api_ok(usage)

    @blueprint.route('/api/v1/oauth/usage/quotas', methods=['GET'])
    @require_scope('admin')
    @api_meta(summary='Provider-reported plan quota meters', tags=['capabilities'], scope='admin')
    def oauth_subscription_plan_quotas():
        if request.args:
            return api_bad_request('Unexpected quota parameters')
        boundary = _identity()
        try:
            plan_ids = _plan_provider_ids(boundary)
            from lib.provider.plan_quota import load_plan_quotas

            quotas = load_plan_quotas(_service().repository, boundary, plan_ids)
        except (StorageError, RuntimeError, ModelRoutingError) as error:
            # A whole-read failure is explicit and retryable; an individual
            # plan's missing reading stays inside its own entry.
            logger.warning('[OAuth] plan provider usage unavailable: %s', error)
            return api_ok({'status': 'unavailable', 'reason': 'read_failed',
                           'readAt': int(time.time()), 'planQuotas': {}})
        return api_ok({'status': 'ok', 'readAt': int(time.time()),
                       'planQuotas': quotas})

    @blueprint.route('/api/v1/oauth/accounts/commands', methods=['POST'])
    @require_scope('admin')
    @api_meta(summary='Manage a subscription account or authorization flow', tags=['capabilities'], scope='admin',
              request_body=COMMAND_REQUEST)
    def oauth_accounts_command():
        body = parse_body(strict=True)
        action = require_str(body, 'action', max_len=16, strip=False)
        required = COMMAND_FIELDS.get(action)
        if required is None or request.args:
            return api_bad_request('Invalid subscription account command')
        optional = COMMAND_OPTIONAL.get(action, ())
        allowed = {'action', 'provider', *required, *optional}
        if not set(required).issubset(body) or not set(body).issubset(allowed):
            return api_bad_request('Invalid subscription account command')
        try:
            provider = _provider(body)
        except BadRequest as error:
            return api_bad_request(str(error), field='provider')
        boundary, service = _identity(), _service()
        try:
            if action in {'complete', 'poll'}:
                if oauth_subscription(provider) is None:
                    return api_bad_request('Only OAuth subscriptions use authorization flows',
                                           field='provider')
                flow_id = _identifier(body, 'flow_id', r'[a-f0-9]{32}')
                completion = {'code': require_str(body, 'code', max_len=16384, strip=False),
                              'state': require_str(body, 'state', max_len=4096, strip=False)} if action == 'complete' else {}
                return api_ok(account_flow.complete(service, boundary, flow_id, **completion))
            revision = body['expected_revision']
            if type(revision) is not int or revision < 0:
                return api_bad_request('Expected a nonnegative JSON integer', field='expected_revision')
            if action in {'select_tier', 'clear_tier'}:
                if action == 'select_tier':
                    tier = require_str(body, 'tier', max_len=128, strip=False)
                    return api_ok(revision=service.select_tier(
                        boundary, provider, tier, revision))
                return api_ok(revision=service.clear_tier(
                    boundary, provider, revision))
            account = _identifier(body, 'account_id', r'oa_[a-f0-9]{32}') if 'account_id' in required else None
            alias = (require_str(body, 'alias', max_len=128, allow_empty=True)
                     if 'alias' in body else None)
            if action in {'add', 'reauth'}:
                method = require_str(body, 'method', max_len=16)
                if method == 'api_credit':
                    api_key = require_str(body, 'api_key', max_len=16384)
                    base_url = (require_str(body, 'base_url', max_len=2048, allow_empty=True)
                                if 'base_url' in body else None)
                    if action == 'add':
                        return api_ok(service.add_api_credit(
                            boundary, provider, revision, api_key=api_key,
                            base_url=base_url, alias=alias or ''))
                    return api_ok(revision=service.rekey_api_credit(
                        boundary, provider, account, revision, api_key=api_key,
                        base_url=base_url, alias=alias))
                if 'base_url' in body:
                    return api_bad_request(
                        'base_url is only accepted for companion API credit accounts',
                        field='base_url')
                if method == 'api_key':
                    target_plan = 'kimi_code' if provider == 'kimi' else provider
                    spec = plan_subscription(target_plan)
                    if spec is None:
                        return api_bad_request(
                            'This subscription uses account sign-in, not an API key; '
                            'start a browser or device login instead', field='method')
                    api_key = require_str(body, 'api_key', max_len=16384)
                    if action == 'add':
                        return api_ok(service.add_plan(
                            boundary, target_plan, revision, api_key=api_key,
                            alias=alias or ''))
                    return api_ok(revision=service.rekey_plan(
                        boundary, target_plan, account, revision, api_key=api_key,
                        alias=alias))
                if method not in {'browser', 'device'}:
                    return api_bad_request('Invalid account login method', field='method')
                if 'api_key' in body:
                    return api_bad_request('An OAuth account does not use a plan key',
                                           field='api_key')
                if alias:
                    return api_bad_request('An alias is set after OAuth sign-in', field='alias')
                spec = oauth_subscription(provider)
                if spec is None or not spec.multi_account:
                    return api_bad_request('This subscription has one managed sign-in',
                                           field='provider')
                return api_ok(account_flow.start(
                    service, boundary, provider, revision, method=method,
                    account_id=account))
            if action == 'admit_supply':
                if provider != 'codex':
                    return api_bad_request('Initial supply admission is Codex-only',
                                           field='provider')
                from lib.oauth.scoped_catalog import admit_initial_codex_supply
                return api_ok(revision=admit_initial_codex_supply(
                    service.repository, boundary, account, revision))
            return api_ok(revision=service.update(
                boundary, provider, account, revision, action=action, alias=alias))
        except ModelRoutingError as error:
            return _error(error)

    @blueprint.route('/api/v1/oauth/accounts/flows/<flow_id>', methods=['GET'])
    @require_scope('admin')
    @api_meta(summary='Read an exact subscription authorization flow', tags=['capabilities'], scope='admin')
    def oauth_accounts_flow(flow_id):
        if request.args:
            return api_bad_request('Unexpected OAuth flow parameters')
        flow_id = _identifier({'flow_id': flow_id}, 'flow_id', r'[a-f0-9]{32}')
        try:
            return api_ok(account_flow.status(_identity(), flow_id))
        except ModelRoutingError as error:
            return _error(error)