"""Owner-scoped subscription account lifecycle; no provider I/O except key proof.

Pure account inventory/directory projection, alias validation, issued-binding
selection, and confirmed-model counting execute in pure Rust via
``packages/tofu-oauth``. This module owns repository CAS & secret storage I/O.
"""
from dataclasses import dataclass, field
import copy
import hashlib
import json
import secrets
import time

from lib.model_routing.domain import ModelRoutingError
from lib.model_routing.subscription_accounts import (
    ACCOUNT_FIELD, account_default_scope, normalize_accounts)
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
    return ModelRoutingError('The subscription credential was rejected',
                             kind='subscription_account_key_rejected')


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
        return current, [dict(row) for row in current.document.get(ACCOUNT_FIELD, ())
                         if row['provider'] == namespace]

    @staticmethod
    def _find(rows, provider, account_id):
        namespace = account_provider_for_subscription(provider)
        row = next((row for row in rows if row['provider'] == namespace and row['account_id'] == account_id), None)
        if row is None:
            raise _missing()
        return row

    def _commit(self, current, rows, *, document=None, cleanup_references=(),
                namespace=None):
        existing = [dict(row) for row in current.document.get(ACCOUNT_FIELD, ())]
        if namespace is None:
            providers = {row['provider'] for row in rows}
            namespace = next(iter(providers)) if len(providers) == 1 else None
        if namespace is not None:
            existing = [row for row in existing if row['provider'] != namespace]
        candidate = {
            **(document or current.document),
            ACCOUNT_FIELD: normalize_accounts([*existing, *rows]),
        }
        committed = self.repository.compare_and_swap(
            current.boundary, candidate,
            expected_revision=current.revision, account_mutation=True)
        for reference in cleanup_references:
            if not reference:
                continue
            try:
                self.repository.delete_secret(current.boundary, reference)
            except Exception:
                pass
        return committed

    # ── Inventory ──────────────────────────────────────────────────────

    def inventory(self, boundary, provider):
        current, rows = self._read(boundary, provider)
        return call_rust('project_inventory', {
            'document': current.document,
            'revision': current.revision,
            'provider': provider,
            'rows': rows,
            'is_plan': plan_subscription(provider) is not None,
            'now': time.time(),
        })

    def directory(self, boundary, *, authority=None):
        """One read of every subscription's connection and account summary."""
        from lib.oauth.token_store import token_snapshot

        current = authority if authority is not None else self.repository.get(boundary)
        document = current.document
        specs = subscription_specs()
        spec_payloads = [
            {
                'provider_id': s.provider_id,
                'name': s.name,
                'brand': s.brand,
                'method': s.method,
                'multi_account': s.multi_account,
                'account_provider': s.account_provider,
                'access_methods': [a.as_dict() for a in s.accesses],
                'key_console_url': s.key_console_url,
                'terms_url': s.terms_url,
            }
            for s in specs
        ]
        with token_snapshot():
            oauth_tokens = {
                s.provider_id: _oauth_token(s.provider_id)
                for s in specs if not s.is_local_cli and not s.is_plan_key
            }
        antigravity_cached = 0
        if boundary.tenant_id is None and any(
            row.get('provider') == 'antigravity'
            and row.get('method') != 'api_credit'
            and float(row.get('expires_at') or 0) > 0
            for row in document.get(ACCOUNT_FIELD, ())
        ):
            from lib.oauth.antigravity import load_cached_antigravity_models
            antigravity_cached = len(load_cached_antigravity_models(boundary.owner_user_id))
        return call_rust('project_directory', {
            'document': document,
            'revision': current.revision,
            'specs': spec_payloads,
            'oauth_tokens': oauth_tokens,
            'antigravity_cached_model_count': antigravity_cached,
            'is_personal_tenant': boundary.tenant_id is None,
            'now': time.time(),
        })

    # ── OAuth account flows ────────────────────────────────────────────

    def begin(self, boundary, provider, expected_revision, *, account_id=None,
              method='browser'):
        spec = oauth_subscription(provider)
        if spec is None or not spec.multi_account:
            raise _missing()
        _, rows = self._read(boundary, provider, expected_revision)
        if account_id is not None:
            row = self._find(rows, provider, account_id)
            if row.get('method') in {'api_key', 'api_credit'}:
                raise _missing()
        return AccountIntent(
            boundary, provider,
            account_id if account_id is not None else call_rust('generate_prefixed_id', {'prefix': 'oa_', 'num_bytes': 16}),
            expected_revision, account_id is not None, method)

    def complete(self, intent, *, verified_subject, token, expires_at):
        """Only a provider-owned exchange may supply the verified subject and token."""
        if not isinstance(verified_subject, str) or not verified_subject or not isinstance(token, dict):
            raise _missing()
        current, rows = self._read(intent.boundary, intent.provider, intent.expected_revision)
        subject = call_rust('account_fingerprint', {'account_id': verified_subject})
        namespace = account_provider_for_subscription(intent.provider)
        if intent.reauth:
            row = self._find(rows, intent.provider, intent.account_id)
            if not secrets.compare_digest(row['subject_fingerprint'], subject):
                raise _missing()
        else:
            if any(row['provider'] == namespace and row['subject_fingerprint'] == subject for row in rows):
                raise ModelRoutingError('Subscription account already linked', kind='subscription_account_exists')
            row = {'provider': namespace, 'account_id': intent.account_id,
                   'subject_fingerprint': subject, 'alias': '', 'is_default': False,
                   'secret_reference': 'oauth_' + '0' * 32,
                   'method': intent.method, 'credential_id': ''}
            rows.append(row)
        row['expires_at'] = expires_at
        secret = self.repository.put_secret(intent.boundary, json.dumps(token, allow_nan=False),
                                            subscription_account=True)
        row['secret_reference'] = secret['secret_reference']
        self._commit(current, rows,
                     namespace=account_provider_for_subscription(intent.provider))
        return intent.account_id

    # ── Local CLI accounts ───────────────────────────────────────────

    def bind_local_cli(self, boundary, provider, *, verified_subject, verified_at):
        """Record one verified vendor-CLI profile without copying its secret."""
        spec = subscription_spec(provider)
        if (spec is None or spec.access('local_cli') is None
                or not isinstance(verified_subject, str) or not verified_subject
                or type(verified_at) not in (int, float) or verified_at <= 0):
            raise _missing()
        current, rows = self._read(boundary, provider)
        namespace = account_provider_for_subscription(provider)
        subject = call_rust('account_fingerprint', {'account_id': verified_subject})
        row = next((item for item in rows
                    if item['provider'] == namespace
                    and item.get('method') == 'local_cli'), None)
        if row is None:
            row = {
                'provider': namespace,
                'account_id': call_rust('generate_prefixed_id', {'prefix': 'oa_', 'num_bytes': 16}),
                'subject_fingerprint': subject,
                'secret_reference': '',
                'alias': '',
                'is_default': True,
                'expires_at': verified_at,
                'method': 'local_cli',
                'credential_id': '',
            }
            rows.append(row)
        else:
            row['subject_fingerprint'] = subject
            row['expires_at'] = verified_at
            row['is_default'] = True
        self._commit(current, rows, namespace=namespace)
        return row['account_id']

    def clear_local_cli(self, boundary, provider):
        """Forget the verified local profile after CLI sign-out."""
        spec = subscription_spec(provider)
        if spec is None or spec.access('local_cli') is None:
            raise _missing()
        current, rows = self._read(boundary, provider)
        namespace = account_provider_for_subscription(provider)
        remaining = [item for item in rows
                     if item['provider'] != namespace
                     or item.get('method') != 'local_cli']
        if len(remaining) == len(rows):
            return current.revision
        return self._commit(current, remaining, namespace=namespace).revision

    # ── Plan-key accounts ──────────────────────────────────────────────

    def add_plan(self, boundary, provider, expected_revision, *, api_key, alias=''):
        from lib.oauth import plan_accounts

        spec = plan_subscription(provider)
        if spec is None:
            raise _missing()
        key = str(api_key or '').strip()
        if not key or len(key) > 16_384:
            raise _key_rejected()
        current, rows = self._read(boundary, provider, expected_revision)
        subject = plan_accounts.subject_fingerprint(provider, key)
        if any(row['subject_fingerprint'] == subject for row in rows):
            raise ModelRoutingError('Subscription account already linked',
                                    kind='subscription_account_exists')
        known_credentials = {row['credential_id'] for row in rows}
        for existing in plan_accounts.plan_credentials(current.document, provider):
            if existing.get('credential_id') in known_credentials:
                continue
            if _legacy_plan_subject(
                    self.repository, boundary, provider, existing) == subject:
                raise ModelRoutingError('Subscription account already linked',
                                        kind='subscription_account_exists')
        listing = plan_accounts.verify_plan_key(provider, key)
        probed_models = [row for row in listing.get('models') or ()
                         if isinstance(row, dict)]
        if not probed_models:
            raise _key_rejected()
        plan_accounts.record_plan_catalog(
            boundary, provider, probed_models, str(listing.get('url') or ''))
        document = copy.deepcopy(current.document)
        if plan_accounts.plan_access(document, provider) is None:
            plan_accounts.merge_plan_provider(
                document, provider, probed_models=probed_models)
        else:
            plan_accounts.reconcile_plan_supply(
                document, provider, probed_models)
        credential_id = plan_accounts.new_credential_id()
        staged = self.repository.put_secret(boundary, plan_accounts.secret_payload(key))
        try:
            credential = plan_accounts.build_credential(
                document, provider, credential_id,
                secret_reference=staged['secret_reference'])
            credential['key_hint'] = staged['key_hint']
            document['credentials'].append(credential)
            account_id = plan_accounts.account_id_for_credential(provider, credential_id)
            rows.append({
                'provider': account_provider_for_subscription(provider),
                'account_id': account_id,
                'subject_fingerprint': subject,
                'secret_reference': '',
                'alias': _alias(alias),
                'is_default': not any(
                    row['is_default']
                    and account_default_scope(row.get('method', '')) == 'primary'
                    for row in rows),
                'expires_at': 0,
                'method': 'api_key',
                'credential_id': credential_id,
            })
            from lib.model_routing.registration import prepare_registration_document
            document = prepare_registration_document(
                document, previous=current.document)
            committed = self._commit(
                current, rows, document=document,
                namespace=account_provider_for_subscription(provider))
        except Exception:
            try:
                self.repository.delete_secret(boundary, staged['secret_reference'])
            except Exception:
                pass
            raise
        return {'account_id': account_id, 'revision': committed.revision}

    def rekey_plan(self, boundary, provider, account_id, expected_revision, *, api_key,
                   alias=None):
        from lib.oauth import plan_accounts

        spec = plan_subscription(provider)
        if spec is None:
            raise _missing()
        key = str(api_key or '').strip()
        if not key or len(key) > 16_384:
            raise _key_rejected()
        current, rows = self._read(boundary, provider, expected_revision)
        credential = plan_accounts.credential_for_account(
            current.document, provider, account_id)
        if credential is None:
            raise _missing()
        subject = plan_accounts.subject_fingerprint(provider, key)
        if any(row['subject_fingerprint'] == subject and row['account_id'] != account_id
               for row in rows):
            raise ModelRoutingError('Subscription account already linked',
                                    kind='subscription_account_exists')
        for existing in plan_accounts.plan_credentials(current.document, provider):
            if existing['credential_id'] == credential['credential_id']:
                continue
            if _legacy_plan_subject(
                    self.repository, boundary, provider, existing) == subject:
                raise ModelRoutingError('Subscription account already linked',
                                        kind='subscription_account_exists')
        listing = plan_accounts.verify_plan_key(provider, key)
        probed_models = [row for row in listing.get('models') or ()
                         if isinstance(row, dict)]
        if not probed_models:
            raise _key_rejected()
        plan_accounts.record_plan_catalog(
            boundary, provider, probed_models, str(listing.get('url') or ''))
        row = next((item for item in rows if item['account_id'] == account_id), None)
        if row is None:
            row = {
                'provider': account_provider_for_subscription(provider),
                'account_id': account_id, 'subject_fingerprint': subject,
                'secret_reference': '', 'alias': '', 'is_default': False,
                'expires_at': 0, 'method': 'api_key',
                'credential_id': credential['credential_id'],
            }
            rows.append(row)
        if alias is not None:
            row['alias'] = _alias(alias)
        document = copy.deepcopy(current.document)
        plan_accounts.reconcile_plan_supply(document, provider, probed_models)
        document_credential = next(
            item for item in document['credentials']
            if item['credential_id'] == credential['credential_id'])
        old_reference = str(document_credential.get('secret_reference') or '')
        staged = self.repository.put_secret(boundary, plan_accounts.secret_payload(key))
        try:
            document_credential['secret_reference'] = staged['secret_reference']
            document_credential['key_hint'] = staged['key_hint']
            row['subject_fingerprint'] = subject
            committed = self._commit(
                current, rows, document=document,
                cleanup_references=(old_reference,),
                namespace=account_provider_for_subscription(provider))
        except Exception:
            try:
                self.repository.delete_secret(boundary, staged['secret_reference'])
            except Exception:
                pass
            raise
        return committed.revision

    # ── Companion API credit (API 增金) accounts ────────────────────────

    def add_api_credit(self, boundary, provider, expected_revision, *, api_key,
                       base_url=None, alias=''):
        from lib.oauth import plan_accounts

        spec = subscription_spec(provider)
        if spec is None:
            raise _missing()
        key = str(api_key or '').strip()
        if not key or len(key) > 16_384:
            raise _key_rejected()
        resolved_base_url = _resolve_credit_base_url(provider, base_url)
        current, rows = self._read(boundary, provider, expected_revision)
        listing = plan_accounts.verify_api_credit_key(
            provider, key, base_url=resolved_base_url)
        probed_models = [row for row in listing.get('models') or ()
                         if isinstance(row, dict)]
        if not probed_models:
            raise _key_rejected()
        effective_base_url = str(listing.get('base_url') or resolved_base_url)
        subject = plan_accounts.credit_subject_fingerprint(
            provider, key, effective_base_url)
        if any(row['subject_fingerprint'] == subject for row in rows):
            raise ModelRoutingError('Companion API credit key already linked',
                                    kind='subscription_account_exists')
        document = copy.deepcopy(current.document)
        if plan_accounts.credit_access(document, provider) is None:
            plan_accounts.merge_api_credit_provider(
                document, provider, base_url=effective_base_url,
                probed_models=probed_models)
        elif base_url and str(base_url).strip():
            plan_accounts.update_credit_base_url(
                document, provider, effective_base_url)
        credential_id = plan_accounts.new_credential_id()
        staged = self.repository.put_secret(boundary, plan_accounts.secret_payload(key))
        try:
            credential = plan_accounts.build_credit_credential(
                document, provider, credential_id,
                secret_reference=staged['secret_reference'])
            credential['key_hint'] = staged['key_hint']
            document['credentials'].append(credential)
            account_id = plan_accounts.credit_account_id_for_credential(
                provider, credential_id)
            has_credit_default = any(
                row['is_default'] and row.get('method') == plan_accounts.CREDIT_ACCOUNT_METHOD
                for row in rows)
            rows.append({
                'provider': account_provider_for_subscription(provider),
                'account_id': account_id,
                'subject_fingerprint': subject,
                'secret_reference': '',
                'alias': _alias(alias),
                'is_default': not has_credit_default,
                'expires_at': 0,
                'method': plan_accounts.CREDIT_ACCOUNT_METHOD,
                'credential_id': credential_id,
            })
            from lib.model_routing.registration import prepare_registration_document
            document = prepare_registration_document(
                document, previous=current.document)
            committed = self._commit(
                current, rows, document=document,
                namespace=account_provider_for_subscription(provider))
        except Exception:
            try:
                self.repository.delete_secret(boundary, staged['secret_reference'])
            except Exception:
                pass
            raise
        return {'account_id': account_id, 'revision': committed.revision}

    def rekey_api_credit(self, boundary, provider, account_id, expected_revision, *,
                         api_key, base_url=None, alias=None):
        from lib.oauth import plan_accounts

        spec = subscription_spec(provider)
        if spec is None:
            raise _missing()
        key = str(api_key or '').strip()
        if not key or len(key) > 16_384:
            raise _key_rejected()
        current, rows = self._read(boundary, provider, expected_revision)
        credential = plan_accounts.credit_credential_for_account(
            current.document, provider, account_id)
        if credential is None:
            raise _missing()
        effective_override = base_url if (base_url and str(base_url).strip()) else (
            plan_accounts.credit_base_url(current.document, provider) or None)
        resolved_base_url = _resolve_credit_base_url(provider, effective_override)
        listing = plan_accounts.verify_api_credit_key(
            provider, key, base_url=resolved_base_url)
        probed_models = [row for row in listing.get('models') or ()
                         if isinstance(row, dict)]
        if not probed_models:
            raise _key_rejected()
        effective_base_url = str(listing.get('base_url') or resolved_base_url)
        subject = plan_accounts.credit_subject_fingerprint(
            provider, key, effective_base_url)
        if any(row['subject_fingerprint'] == subject and row['account_id'] != account_id
               for row in rows):
            raise ModelRoutingError('Companion API credit key already linked',
                                    kind='subscription_account_exists')
        row = next((item for item in rows if item['account_id'] == account_id), None)
        if row is None:
            row = {
                'provider': account_provider_for_subscription(provider),
                'account_id': account_id,
                'subject_fingerprint': subject,
                'secret_reference': '',
                'alias': '',
                'is_default': False,
                'expires_at': 0,
                'method': plan_accounts.CREDIT_ACCOUNT_METHOD,
                'credential_id': credential['credential_id'],
            }
            rows.append(row)
        if alias is not None:
            row['alias'] = _alias(alias)
        document = copy.deepcopy(current.document)
        plan_accounts.update_credit_base_url(document, provider, effective_base_url)
        document_credential = next(
            item for item in document['credentials']
            if item['credential_id'] == credential['credential_id'])
        old_reference = str(document_credential.get('secret_reference') or '')
        staged = self.repository.put_secret(boundary, plan_accounts.secret_payload(key))
        try:
            document_credential['secret_reference'] = staged['secret_reference']
            document_credential['key_hint'] = staged['key_hint']
            row['subject_fingerprint'] = subject
            committed = self._commit(
                current, rows, document=document,
                cleanup_references=(old_reference,),
                namespace=account_provider_for_subscription(provider))
        except Exception:
            try:
                self.repository.delete_secret(boundary, staged['secret_reference'])
            except Exception:
                pass
            raise
        return committed.revision

    # ── Subscription tier selection ────────────────────────────────────

    def select_tier(self, boundary, provider, tier, expected_revision):
        """Record the owner's purchased official tier for one subscription."""
        from lib.oauth import subscription_tiers

        subscription_tiers.validate_tier(provider, tier)
        current = self.repository.get(boundary)
        if current.revision != expected_revision:
            raise ModelRoutingError(
                'Subscription tier selections changed',
                kind='model_routing_revision_conflict')
        selections = subscription_tiers.tier_selections(current.document)
        if selections.get(provider) == tier:
            return current.revision
        selections[provider] = tier
        committed = self.repository.compare_and_swap(
            boundary,
            {**current.document, subscription_tiers.TIER_FIELD: selections},
            expected_revision=expected_revision, tier_mutation=True)
        return committed.revision

    def clear_tier(self, boundary, provider, expected_revision):
        """Forget the owner's tier; an explicit clear stays unranked."""
        from lib.oauth import subscription_tiers

        subscription_tiers.selectable_tiers(provider)
        current = self.repository.get(boundary)
        if current.revision != expected_revision:
            raise ModelRoutingError(
                'Subscription tier selections changed',
                kind='model_routing_revision_conflict')
        selections = subscription_tiers.tier_selections(current.document)
        if selections.get(provider, 'absent') is None:
            return current.revision
        selections[provider] = None
        committed = self.repository.compare_and_swap(
            boundary,
            {**current.document, subscription_tiers.TIER_FIELD: selections},
            expected_revision=expected_revision, tier_mutation=True)
        return committed.revision

    # ── Shared account commands ────────────────────────────────────────

    def update(self, boundary, provider, account_id, expected_revision, *, action, alias=None):
        from lib.oauth import plan_accounts

        current, rows = self._read(boundary, provider, expected_revision)
        namespace = account_provider_for_subscription(provider)
        document = None
        cleanup = ()

        credit_credential = plan_accounts.credit_credential_for_account(
            current.document, provider, account_id)
        if credit_credential is not None:
            row = next((item for item in rows if item['account_id'] == account_id), None)
            if action in {'rename', 'default'} and row is None:
                row = {
                    'provider': namespace,
                    'account_id': account_id,
                    'subject_fingerprint': _legacy_plan_subject(
                        self.repository, boundary,
                        plan_accounts.credit_provider_id(provider), credit_credential),
                    'secret_reference': '', 'alias': '', 'is_default': False,
                    'expires_at': 0, 'method': plan_accounts.CREDIT_ACCOUNT_METHOD,
                    'credential_id': credit_credential['credential_id'],
                }
                rows.append(row)
            if action == 'rename':
                row['alias'] = _alias(alias)
            elif action == 'default':
                for item in rows:
                    if (item['provider'] == namespace
                            and account_default_scope(item.get('method', '')) == 'api_credit'):
                        item['is_default'] = item is row
            elif action == 'remove':
                document = copy.deepcopy(current.document)
                document['credentials'] = [
                    item for item in document['credentials']
                    if item['credential_id'] != credit_credential['credential_id']]
                rows = [item for item in rows if item['account_id'] != account_id]
                cleanup = tuple(
                    ref for ref in (credit_credential.get('secret_reference'),) if ref)
                if not plan_accounts.credit_credentials(document, provider):
                    from lib.model_routing.managed_provider import (
                        remove_provider_resources_in_place)
                    cleanup += tuple(remove_provider_resources_in_place(
                        document, plan_accounts.credit_provider_id(provider)))
            else:
                raise ValueError('Unknown subscription account command')
            committed = self._commit(
                current, rows, document=document, cleanup_references=cleanup,
                namespace=namespace)
            return committed.revision

        if provider == 'kimi' and plan_accounts.credential_for_account(
                current.document, 'kimi_code', account_id) is not None:
            return self.update(
                boundary, 'kimi_code', account_id, expected_revision,
                action=action, alias=alias)

        spec = plan_subscription(provider)
        if spec is not None:
            credential = plan_accounts.credential_for_account(
                current.document, provider, account_id)
            if credential is None:
                raise _missing()
            row = next((item for item in rows if item['account_id'] == account_id), None)
            if action in {'rename', 'default'} and row is None:
                row = {
                    'provider': account_provider_for_subscription(provider),
                    'account_id': account_id,
                    'subject_fingerprint': _legacy_plan_subject(
                        self.repository, boundary, provider, credential),
                    'secret_reference': '', 'alias': '', 'is_default': False,
                    'expires_at': 0, 'method': 'api_key',
                    'credential_id': credential['credential_id'],
                }
                rows.append(row)
            if action == 'rename':
                row['alias'] = _alias(alias)
            elif action == 'default':
                for item in rows:
                    if (item['provider'] == row['provider']
                            and account_default_scope(item.get('method', '')) == 'primary'):
                        item['is_default'] = item is row
            elif action == 'remove':
                document = copy.deepcopy(current.document)
                document['credentials'] = [
                    item for item in document['credentials']
                    if item['credential_id'] != credential['credential_id']]
                rows = [item for item in rows if item['account_id'] != account_id]
                cleanup = tuple(
                    ref for ref in (credential.get('secret_reference'),) if ref)
                if not plan_accounts.plan_credentials(document, provider):
                    from lib.model_routing.managed_provider import (
                        remove_provider_resources_in_place)
                    cleanup += tuple(remove_provider_resources_in_place(
                        document, provider))
                    rows = [item for item in rows
                            if item['provider'] != namespace
                            or item.get('method') == plan_accounts.CREDIT_ACCOUNT_METHOD]
            else:
                raise ValueError('Unknown subscription account command')
            committed = self._commit(
                current, rows, document=document, cleanup_references=cleanup,
                namespace=namespace)
            return committed.revision

        row = self._find(rows, provider, account_id)
        if row.get('method') in {'api_key', 'api_credit'}:
            raise _missing()
        if action == 'rename':
            row['alias'] = _alias(alias)
        elif action == 'default':
            for item in rows:
                if (item['provider'] == row['provider']
                        and account_default_scope(item.get('method', '')) == 'primary'):
                    item['is_default'] = item is row
        elif action == 'remove':
            rows.remove(row)
        else:
            raise ValueError('Unknown subscription account command')
        committed = self._commit(current, rows, namespace=namespace)
        return committed.revision

    # ── Issued credential bindings ─────────────────────────────────────

    @staticmethod
    def issued_default(authority, provider):
        """Select once from the same snapshot as route admission."""
        namespace = account_provider_for_subscription(provider)
        row = call_rust('issued_default_row', {
            'document': authority.document,
            'provider': provider,
            'namespace': namespace,
        })
        if row is None:
            return None
        return AccountBinding(authority.boundary, provider, row['account_id'], row['secret_reference'])

    @staticmethod
    def issued_for_account(authority, provider, account_id):
        """Bind the exact account the compiler selected, from the same snapshot."""
        namespace = account_provider_for_subscription(provider)
        row = call_rust('issued_for_account_row', {
            'document': authority.document,
            'provider': provider,
            'namespace': namespace,
            'account_id': account_id,
        })
        return AccountBinding(authority.boundary, provider, row['account_id'], row['secret_reference'])

    def bind(self, boundary, provider, account_id):
        _, rows = self._read(boundary, provider)
        if account_id is None:
            account_id = next((row['account_id'] for row in rows
                               if row['provider'] == account_provider_for_subscription(provider)
                               and row['is_default']
                               and row.get('method') not in {'api_key', 'api_credit', 'local_cli'}), None)
        row = self._find(rows, provider, account_id)
        if row.get('method') in {'api_key', 'api_credit', 'local_cli'}:
            raise _missing()
        return AccountBinding(boundary, provider, account_id, row['secret_reference'])

    def reject_generation(self, binding):
        """Record a provider rejection on this generation only, never on its replacement."""
        current, rows = self._read(binding.boundary, binding.provider)
        row = self._find(rows, binding.provider, binding.account_id)
        if row['secret_reference'] != binding.secret_reference or row['expires_at'] == 0:
            return
        row['expires_at'] = 0
        self._commit(current, rows,
                     namespace=account_provider_for_subscription(binding.provider))

    def revalidate(self, binding):
        _, rows = self._read(binding.boundary, binding.provider)
        row = self._find(rows, binding.provider, binding.account_id)
        if row['secret_reference'] != binding.secret_reference or row['expires_at'] <= time.time():
            raise _missing()
        return row['subject_fingerprint']

    def resolve(self, binding):
        """Recheck the exact grant generation, never consult the current default."""
        self.revalidate(binding)
        stored = self.repository.resolve_secret(binding.boundary, binding.secret_reference, subscription_account=True)
        self.revalidate(binding)
        return json.loads(stored)


def _alias(value) -> str:
    return call_rust('validate_alias', {'value': value})


def _resolve_credit_base_url(provider: str, base_url) -> str:
    from lib.oauth.subscriptions import resolve_companion_base_url
    try:
        return resolve_companion_base_url(provider, base_url)
    except ValueError as exc:
        code = str(exc)
        if code == 'base_url_required':
            raise ModelRoutingError(
                'This subscription requires a custom API Base URL.',
                kind='subscription_account_base_url_required') from exc
        raise ModelRoutingError(
            'API Base URL must be a valid http(s) URL.',
            kind='subscription_account_base_url_invalid') from exc


def _legacy_plan_subject(repository, boundary, provider, credential) -> str:
    """A stable metadata fingerprint for a credential created before accounts."""
    try:
        from lib.model_routing.dispatch_adapter import decode_credential_secret
        api_key, _oauth, _headers = decode_credential_secret(
            repository.resolve_secret(boundary, credential['secret_reference']),
            kind='api_key')
        if api_key:
            from lib.oauth.plan_accounts import subject_fingerprint
            return subject_fingerprint(provider, api_key)
    except Exception:
        pass
    return hashlib.sha256(
        f'{provider}\0{credential.get("credential_id", "")}'.encode()).hexdigest()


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
    if not provider_id:
        return 0
    return _confirmed_model_count_many(document, [provider_id])


def _confirmed_model_count_many(document, provider_ids) -> int:
    wanted = [str(pid) for pid in (provider_ids or ()) if pid]
    if not wanted:
        return 0
    return int(call_rust('confirmed_model_count_many', {
        'document': document,
        'provider_ids': wanted,
    }))


__all__ = ['AccountBinding', 'AccountIntent', 'SubscriptionAccounts']
