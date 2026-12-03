"""Owner-scoped subscription account lifecycle; pure mutations live in Rust."""
from dataclasses import dataclass, field
import copy
import hashlib
import json
import time

from lib.model_routing.domain import ModelRoutingError
from lib.model_routing.subscription_accounts import ACCOUNT_FIELD, normalize_accounts
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.subscriptions import (
    account_provider_for_subscription, oauth_subscription, plan_subscription,
    subscription_spec, subscription_specs)


@dataclass(frozen=True, slots=True)
class AccountIntent:
    boundary: object
    provider: str
    account_id: str
    expected_revision: int
    reauth: bool
    method: str = 'browser'


@dataclass(frozen=True, slots=True)
class AccountBinding:
    boundary: object
    provider: str
    account_id: str
    secret_reference: str = field(repr=False)


def _missing():
    return ModelRoutingError('Subscription account unavailable', kind='subscription_account_unavailable')


def _key_rejected():
    return ModelRoutingError('The subscription credential was rejected', kind='subscription_account_key_rejected')


def _require_key(api_key) -> str:
    key = str(api_key or '').strip()
    if not key or len(key) > 16_384:
        raise _key_rejected()
    return key


class SubscriptionAccounts:
    def __init__(self, repository):
        self.repository = repository

    def _read(self, boundary, provider, expected_revision=None):
        namespace = account_provider_for_subscription(provider)
        if not namespace:
            raise _missing()
        current = self.repository.get(boundary)
        if expected_revision is not None and (type(expected_revision) is not int or current.revision != expected_revision):
            raise ModelRoutingError('Subscription accounts changed', kind='model_routing_revision_conflict')
        return current, [dict(r) for r in current.document.get(ACCOUNT_FIELD, ()) if r['provider'] == namespace]

    @staticmethod
    def _find(rows, provider, account_id):
        namespace = account_provider_for_subscription(provider)
        row = next((r for r in rows if r['provider'] == namespace and r['account_id'] == account_id), None)
        if row is None:
            raise _missing()
        return row

    def _commit(self, current, rows, *, document=None, cleanup_references=(), namespace=None):
        existing = [dict(r) for r in current.document.get(ACCOUNT_FIELD, ())]
        if namespace is None:
            providers = {r['provider'] for r in rows}
            namespace = next(iter(providers)) if len(providers) == 1 else None
        if namespace is not None:
            existing = [r for r in existing if r['provider'] != namespace]
        candidate = {**(document or current.document), ACCOUNT_FIELD: normalize_accounts([*existing, *rows])}
        committed = self.repository.compare_and_swap(
            current.boundary, candidate, expected_revision=current.revision, account_mutation=True)
        for reference in cleanup_references:
            if reference:
                try:
                    self.repository.delete_secret(current.boundary, reference)
                except Exception:
                    pass
        return committed

    def _stage_and_commit(self, boundary, current, secret_payload, namespace, apply_fn):
        staged = self.repository.put_secret(boundary, secret_payload)
        try:
            doc, rows, cleanup, extra = apply_fn(staged)
            committed = self._commit(current, rows, document=doc, cleanup_references=cleanup, namespace=namespace)
        except Exception:
            try:
                self.repository.delete_secret(boundary, staged['secret_reference'])
            except Exception:
                pass
            raise
        return committed, extra

    def inventory(self, boundary, provider):
        current, rows = self._read(boundary, provider)
        return call_rust('project_inventory', {
            'document': current.document, 'revision': current.revision, 'provider': provider,
            'rows': rows, 'is_plan': plan_subscription(provider) is not None, 'now': time.time(),
        })

    def directory(self, boundary, *, authority=None):
        from lib.oauth.token_store import token_snapshot

        current = authority if authority is not None else self.repository.get(boundary)
        document = current.document
        specs = subscription_specs()
        spec_payloads = [
            {'provider_id': s.provider_id, 'name': s.name, 'brand': s.brand, 'method': s.method,
             'multi_account': s.multi_account, 'account_provider': s.account_provider,
             'access_methods': [a.as_dict() for a in s.accesses],
             'key_console_url': s.key_console_url, 'terms_url': s.terms_url}
            for s in specs
        ]
        with token_snapshot():
            oauth_tokens = {s.provider_id: _oauth_token(s.provider_id) for s in specs if not s.is_local_cli and not s.is_plan_key}
        antigravity_cached = 0
        if boundary.tenant_id is None and any(
            r.get('provider') == 'antigravity' and r.get('method') != 'api_credit' and float(r.get('expires_at') or 0) > 0
            for r in document.get(ACCOUNT_FIELD, ())
        ):
            from lib.oauth.antigravity import load_cached_antigravity_models
            antigravity_cached = len(load_cached_antigravity_models(boundary.owner_user_id))
        return call_rust('project_directory', {
            'document': document, 'revision': current.revision, 'specs': spec_payloads,
            'oauth_tokens': oauth_tokens, 'antigravity_cached_model_count': antigravity_cached,
            'is_personal_tenant': boundary.tenant_id is None, 'now': time.time(),
        })

    def begin(self, boundary, provider, expected_revision, *, account_id=None, method='browser'):
        spec = oauth_subscription(provider)
        if spec is None or not spec.multi_account:
            raise _missing()
        _, rows = self._read(boundary, provider, expected_revision)
        if account_id is not None and self._find(rows, provider, account_id).get('method') in {'api_key', 'api_credit'}:
            raise _missing()
        return AccountIntent(
            boundary, provider,
            account_id if account_id is not None else call_rust('generate_prefixed_id', {'prefix': 'oa_', 'num_bytes': 16}),
            expected_revision, account_id is not None, method)

    def complete(self, intent, *, verified_subject, token, expires_at):
        if not isinstance(verified_subject, str) or not verified_subject or not isinstance(token, dict):
            raise _missing()
        current, rows = self._read(intent.boundary, intent.provider, intent.expected_revision)
        namespace = account_provider_for_subscription(intent.provider)
        secret = self.repository.put_secret(intent.boundary, json.dumps(token, allow_nan=False), subscription_account=True)
        updated = call_rust('accounts_complete_oauth', {
            'rows': rows, 'namespace': namespace, 'account_id': intent.account_id,
            'reauth': intent.reauth, 'method': intent.method, 'verified_subject': verified_subject,
            'expires_at': expires_at, 'secret_reference': secret['secret_reference'],
        })
        self._commit(current, updated, namespace=namespace)
        return intent.account_id

    def bind_local_cli(self, boundary, provider, *, verified_subject, verified_at):
        spec = subscription_spec(provider)
        if (spec is None or spec.access('local_cli') is None
                or not isinstance(verified_subject, str) or not verified_subject
                or type(verified_at) not in (int, float) or verified_at <= 0):
            raise _missing()
        current, rows = self._read(boundary, provider)
        namespace = account_provider_for_subscription(provider)
        res = call_rust('accounts_bind_local_cli', {
            'rows': rows, 'namespace': namespace, 'verified_subject': verified_subject, 'verified_at': float(verified_at),
        })
        self._commit(current, res['rows'], namespace=namespace)
        return res['account_id']

    def clear_local_cli(self, boundary, provider):
        spec = subscription_spec(provider)
        if spec is None or spec.access('local_cli') is None:
            raise _missing()
        current, rows = self._read(boundary, provider)
        namespace = account_provider_for_subscription(provider)
        res = call_rust('accounts_clear_local_cli', {'rows': rows, 'namespace': namespace})
        return self._commit(current, res['rows'], namespace=namespace).revision if res['changed'] else current.revision

    def _legacy_subjects(self, document, boundary, provider, *, exclude_credential_ids=()):
        from lib.oauth import plan_accounts
        return [
            _legacy_plan_subject(self.repository, boundary, provider, existing)
            for existing in plan_accounts.plan_credentials(document, provider)
            if existing.get('credential_id') not in exclude_credential_ids
        ]

    def add_plan(self, boundary, provider, expected_revision, *, api_key, alias=''):
        from lib.model_routing.registration import prepare_registration_document
        from lib.oauth import plan_accounts
        if plan_subscription(provider) is None:
            raise _missing()
        key = _require_key(api_key)
        current, rows = self._read(boundary, provider, expected_revision)
        subject = plan_accounts.subject_fingerprint(provider, key)
        call_rust('accounts_check_duplicate_subject', {
            'rows': rows, 'subject': subject, 'is_credit': False,
            'legacy_subjects': self._legacy_subjects(current.document, boundary, provider,
                                                     exclude_credential_ids={r['credential_id'] for r in rows}),
        })
        listing = plan_accounts.verify_plan_key(provider, key)
        probed = [r for r in listing.get('models') or () if isinstance(r, dict)]
        if not probed:
            raise _key_rejected()
        plan_accounts.record_plan_catalog(boundary, provider, probed, str(listing.get('url') or ''))
        document = copy.deepcopy(current.document)
        if plan_accounts.plan_access(document, provider) is None:
            plan_accounts.merge_plan_provider(document, provider, probed_models=probed)
        else:
            plan_accounts.reconcile_plan_supply(document, provider, probed)
        cred_id, ns = plan_accounts.new_credential_id(), account_provider_for_subscription(provider)

        def apply_add(staged):
            res = call_rust('accounts_apply_plan_add', {
                'document': document, 'rows': rows, 'provider': provider, 'namespace': ns, 'subject': subject,
                'alias': alias, 'credential_id': cred_id, 'secret_reference': staged['secret_reference'],
                'key_hint': staged['key_hint'], 'is_credit': False,
            })
            return prepare_registration_document(res['document'], previous=current.document), res['rows'], (), res['account_id']

        committed, account_id = self._stage_and_commit(boundary, current, plan_accounts.secret_payload(key), ns, apply_add)
        return {'account_id': account_id, 'revision': committed.revision}

    def rekey_plan(self, boundary, provider, account_id, expected_revision, *, api_key, alias=None):
        from lib.oauth import plan_accounts
        if plan_subscription(provider) is None:
            raise _missing()
        key = _require_key(api_key)
        current, rows = self._read(boundary, provider, expected_revision)
        credential = plan_accounts.credential_for_account(current.document, provider, account_id)
        if credential is None:
            raise _missing()
        subject = plan_accounts.subject_fingerprint(provider, key)
        call_rust('accounts_check_duplicate_subject', {
            'rows': rows, 'subject': subject, 'exclude_account_id': account_id, 'is_credit': False,
            'legacy_subjects': self._legacy_subjects(current.document, boundary, provider,
                                                     exclude_credential_ids={credential['credential_id']}),
        })
        listing = plan_accounts.verify_plan_key(provider, key)
        probed = [r for r in listing.get('models') or () if isinstance(r, dict)]
        if not probed:
            raise _key_rejected()
        plan_accounts.record_plan_catalog(boundary, provider, probed, str(listing.get('url') or ''))
        document = copy.deepcopy(current.document)
        plan_accounts.reconcile_plan_supply(document, provider, probed)
        ns = account_provider_for_subscription(provider)

        def apply_rekey(staged):
            res = call_rust('accounts_apply_plan_rekey', {
                'document': document, 'rows': rows, 'provider': provider, 'namespace': ns, 'account_id': account_id,
                'credential_id': credential['credential_id'], 'subject': subject, 'alias': alias,
                'has_alias': alias is not None, 'secret_reference': staged['secret_reference'],
                'key_hint': staged['key_hint'], 'is_credit': False,
            })
            return res['document'], res['rows'], (res['old_reference'],), None

        committed, _ = self._stage_and_commit(boundary, current, plan_accounts.secret_payload(key), ns, apply_rekey)
        return committed.revision

    def add_api_credit(self, boundary, provider, expected_revision, *, api_key, base_url=None, alias=''):
        from lib.model_routing.registration import prepare_registration_document
        from lib.oauth import plan_accounts
        if subscription_spec(provider) is None:
            raise _missing()
        key = _require_key(api_key)
        resolved_url = _resolve_credit_base_url(provider, base_url)
        current, rows = self._read(boundary, provider, expected_revision)
        listing = plan_accounts.verify_api_credit_key(provider, key, base_url=resolved_url)
        probed = [r for r in listing.get('models') or () if isinstance(r, dict)]
        if not probed:
            raise _key_rejected()
        effective_url = str(listing.get('base_url') or resolved_url)
        subject = plan_accounts.credit_subject_fingerprint(provider, key, effective_url)
        call_rust('accounts_check_duplicate_subject', {'rows': rows, 'subject': subject, 'is_credit': True})
        document = copy.deepcopy(current.document)
        if plan_accounts.credit_access(document, provider) is None:
            plan_accounts.merge_api_credit_provider(document, provider, base_url=effective_url, probed_models=probed)
        elif base_url and str(base_url).strip():
            plan_accounts.update_credit_base_url(document, provider, effective_url)
        cred_id, ns = plan_accounts.new_credential_id(), account_provider_for_subscription(provider)

        def apply_add(staged):
            res = call_rust('accounts_apply_plan_add', {
                'document': document, 'rows': rows, 'provider': provider, 'namespace': ns, 'subject': subject,
                'alias': alias, 'credential_id': cred_id, 'secret_reference': staged['secret_reference'],
                'key_hint': staged['key_hint'], 'is_credit': True,
            })
            return prepare_registration_document(res['document'], previous=current.document), res['rows'], (), res['account_id']

        committed, account_id = self._stage_and_commit(boundary, current, plan_accounts.secret_payload(key), ns, apply_add)
        return {'account_id': account_id, 'revision': committed.revision}

    def rekey_api_credit(self, boundary, provider, account_id, expected_revision, *, api_key, base_url=None, alias=None):
        from lib.oauth import plan_accounts
        if subscription_spec(provider) is None:
            raise _missing()
        key = _require_key(api_key)
        current, rows = self._read(boundary, provider, expected_revision)
        credential = plan_accounts.credit_credential_for_account(current.document, provider, account_id)
        if credential is None:
            raise _missing()
        override = base_url if (base_url and str(base_url).strip()) else (plan_accounts.credit_base_url(current.document, provider) or None)
        resolved_url = _resolve_credit_base_url(provider, override)
        listing = plan_accounts.verify_api_credit_key(provider, key, base_url=resolved_url)
        probed = [r for r in listing.get('models') or () if isinstance(r, dict)]
        if not probed:
            raise _key_rejected()
        effective_url = str(listing.get('base_url') or resolved_url)
        subject = plan_accounts.credit_subject_fingerprint(provider, key, effective_url)
        call_rust('accounts_check_duplicate_subject', {
            'rows': rows, 'subject': subject, 'exclude_account_id': account_id, 'is_credit': True,
        })
        ns = account_provider_for_subscription(provider)

        def apply_rekey(staged):
            res = call_rust('accounts_apply_plan_rekey', {
                'document': current.document, 'rows': rows, 'provider': provider, 'namespace': ns,
                'account_id': account_id, 'credential_id': credential['credential_id'], 'subject': subject,
                'alias': alias, 'has_alias': alias is not None, 'secret_reference': staged['secret_reference'],
                'key_hint': staged['key_hint'], 'is_credit': True, 'effective_base_url': effective_url,
            })
            return res['document'], res['rows'], (res['old_reference'],), None

        committed, _ = self._stage_and_commit(boundary, current, plan_accounts.secret_payload(key), ns, apply_rekey)
        return committed.revision

    def _apply_tier(self, boundary, provider, tier, expected_revision, *, is_clear: bool):
        from lib.oauth.subscription_tiers import TIER_FIELD
        current = self.repository.get(boundary)
        if current.revision != expected_revision:
            raise ModelRoutingError('Subscription tier selections changed', kind='model_routing_revision_conflict')
        res = call_rust('accounts_apply_tier_change', {
            'document': current.document, 'provider': str(provider or ''),
            'tier': tier if isinstance(tier, str) else None, 'is_clear': is_clear,
        })
        if not res['changed']:
            return current.revision
        return self.repository.compare_and_swap(
            boundary, {**current.document, TIER_FIELD: res['selections']},
            expected_revision=expected_revision, tier_mutation=True).revision

    def select_tier(self, boundary, provider, tier, expected_revision):
        return self._apply_tier(boundary, provider, tier, expected_revision, is_clear=False)

    def clear_tier(self, boundary, provider, expected_revision):
        return self._apply_tier(boundary, provider, None, expected_revision, is_clear=True)

    def update(self, boundary, provider, account_id, expected_revision, *, action, alias=None):
        from lib.oauth import plan_accounts
        current, rows = self._read(boundary, provider, expected_revision)
        ns = account_provider_for_subscription(provider)
        credit_cred = plan_accounts.credit_credential_for_account(current.document, provider, account_id)
        if credit_cred is not None:
            branch, cred, subj_pid = 'credit', credit_cred, plan_accounts.credit_provider_id(provider)
        elif provider == 'kimi' and plan_accounts.credential_for_account(current.document, 'kimi_code', account_id) is not None:
            return self.update(boundary, 'kimi_code', account_id, expected_revision, action=action, alias=alias)
        elif plan_subscription(provider) is not None:
            branch, cred, subj_pid = 'plan', plan_accounts.credential_for_account(current.document, provider, account_id), provider
            if cred is None:
                raise _missing()
        else:
            branch, cred, subj_pid = 'oauth', None, ''
        legacy_subject = (
            _legacy_plan_subject(self.repository, boundary, subj_pid, cred)
            if cred is not None and action in {'rename', 'default'} and not any(r['account_id'] == account_id for r in rows)
            else None
        )
        res = call_rust('accounts_apply_update', {
            'document': current.document, 'rows': rows, 'provider': provider, 'namespace': ns,
            'account_id': account_id, 'action': action, 'alias': alias, 'branch': branch,
            'credential': cred, 'legacy_subject': legacy_subject,
        })
        doc, cleanup = res['document'], tuple(res['cleanup_references'])
        if res['remove_provider_id'] and doc is not None:
            from lib.model_routing.managed_provider import remove_provider_resources_in_place
            cleanup += tuple(remove_provider_resources_in_place(doc, res['remove_provider_id']))
        return self._commit(current, res['rows'], document=doc, cleanup_references=cleanup, namespace=ns).revision

    @staticmethod
    def issued_default(authority, provider):
        row = call_rust('issued_default_row', {
            'document': authority.document, 'provider': provider, 'namespace': account_provider_for_subscription(provider),
        })
        return None if row is None else AccountBinding(authority.boundary, provider, row['account_id'], row['secret_reference'])

    @staticmethod
    def issued_for_account(authority, provider, account_id):
        row = call_rust('issued_for_account_row', {
            'document': authority.document, 'provider': provider,
            'namespace': account_provider_for_subscription(provider), 'account_id': account_id,
        })
        return AccountBinding(authority.boundary, provider, row['account_id'], row['secret_reference'])

    def bind(self, boundary, provider, account_id):
        _, rows = self._read(boundary, provider)
        row = call_rust('accounts_bind_row', {
            'rows': rows, 'namespace': account_provider_for_subscription(provider), 'account_id': account_id,
        })
        return AccountBinding(boundary, provider, row['account_id'], row['secret_reference'])

    def reject_generation(self, binding):
        current, rows = self._read(binding.boundary, binding.provider)
        ns = account_provider_for_subscription(binding.provider)
        res = call_rust('accounts_reject_generation', {
            'rows': rows, 'namespace': ns, 'account_id': binding.account_id, 'secret_reference': binding.secret_reference,
        })
        if res['changed']:
            self._commit(current, res['rows'], namespace=ns)

    def revalidate(self, binding):
        _, rows = self._read(binding.boundary, binding.provider)
        return call_rust('accounts_revalidate_row', {
            'rows': rows, 'namespace': account_provider_for_subscription(binding.provider),
            'account_id': binding.account_id, 'secret_reference': binding.secret_reference, 'now': time.time(),
        })

    def resolve(self, binding):
        self.revalidate(binding)
        stored = self.repository.resolve_secret(binding.boundary, binding.secret_reference, subscription_account=True)
        self.revalidate(binding)
        return json.loads(stored)


def _alias(value) -> str:
    return call_rust('validate_alias', {'value': value})


def _resolve_credit_base_url(provider: str, base_url) -> str:
    return call_rust('resolve_credit_base_url_checked', {
        'provider': str(provider or ''), 'base_url': None if base_url is None else str(base_url), 'with_field': False,
    })


def _legacy_plan_subject(repository, boundary, provider, credential) -> str:
    try:
        from lib.model_routing.dispatch_adapter import decode_credential_secret
        api_key, _, _ = decode_credential_secret(repository.resolve_secret(boundary, credential['secret_reference']), kind='api_key')
        if api_key:
            from lib.oauth.plan_accounts import subject_fingerprint
            return subject_fingerprint(provider, api_key)
    except Exception:
        pass
    return hashlib.sha256(f'{provider}\0{credential.get("credential_id", "")}'.encode()).hexdigest()


def _oauth_token(provider: str):
    try:
        from lib.oauth.token_store import load_token
        return load_token(provider) or {}
    except Exception:
        return {}


def _oauth_managed_provider(provider: str) -> str:
    from lib.oauth.outbound import _MANAGED_SPECS
    return str((_MANAGED_SPECS.get(provider) or {}).get('id') or '')


def _confirmed_model_count(document, provider_id: str) -> int:
    return _confirmed_model_count_many(document, [provider_id]) if provider_id else 0


def _confirmed_model_count_many(document, provider_ids) -> int:
    wanted = [str(pid) for pid in (provider_ids or ()) if pid]
    return int(call_rust('confirmed_model_count_many', {'document': document, 'provider_ids': wanted})) if wanted else 0


__all__ = ['AccountBinding', 'AccountIntent', 'SubscriptionAccounts']
