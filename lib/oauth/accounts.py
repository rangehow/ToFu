"""Owner-scoped subscription account lifecycle; no provider I/O except key proof.

Rows in ``subscription_accounts`` describe OAuth token generations and plan-key
accounts. OAuth rows own their encrypted token; plan-key rows name the routing
credential that carries the plan key, so both methods expose the same alias,
default, status and removal semantics.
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
from lib.oauth.subscriptions import (
    account_provider_for_subscription, companion_api_preset,
    companion_credit_provider_id, oauth_subscription, plan_subscription,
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
                # The repository's orphan collector owns deferred cleanup.
                pass
        return committed

    # ── Inventory ──────────────────────────────────────────────────────

    def inventory(self, boundary, provider):
        from lib.oauth.plan_accounts import credit_account_rows, plan_account_rows

        current, rows = self._read(boundary, provider)
        credits = credit_account_rows(current.document, provider, rows)
        if plan_subscription(provider) is not None:
            accounts = plan_account_rows(current.document, provider, rows)
            return {
                'provider': provider,
                'revision': current.revision,
                'default_account_id': next(
                    (row['account_id'] for row in accounts if row['is_default']), None),
                'accounts': [*accounts, *credits],
            }
        now = time.time()
        selected, summaries = None, []
        for row in rows:
            if row.get('method') in {'api_key', 'api_credit'}:
                continue
            if row['is_default']:
                selected = row['account_id']
            local_cli = row.get('method') == 'local_cli'
            summaries.append({
                'account_id': row['account_id'],
                'alias': row['alias'],
                # A local-cli row's expires_at is its last possession proof,
                # not a bearer expiry: any positive proof is authorized.
                'status': ('authorized' if row['expires_at'] > 0 else 'needs_reauth')
                if local_cli else
                ('authorized' if row['expires_at'] > now else 'needs_reauth'),
                'method': 'local_cli' if local_cli else 'oauth',
                'credential_id': '',
                'is_default': bool(row['is_default']),
                'key_hint': '',
                'expires_at': row['expires_at'],
            })
        summaries.sort(key=lambda row: (not row['is_default'], row['account_id']))
        if provider == 'kimi':
            kimi_plan_rows = [
                dict(row) for row in current.document.get(ACCOUNT_FIELD, ())
                if row.get('provider') == 'kimi_code'
            ]
            plan_accounts_list = plan_account_rows(
                current.document, 'kimi_code', kimi_plan_rows)
            if selected is None:
                selected = next(
                    (row['account_id'] for row in plan_accounts_list if row['is_default']),
                    None)
            summaries.extend(plan_accounts_list)
        summaries.extend(credits)
        return {'provider': provider, 'revision': current.revision,
                'default_account_id': selected, 'accounts': summaries}

    def directory(self, boundary, *, authority=None):
        """One read of every subscription's connection and account summary."""
        from lib.oauth.plan_accounts import (
            credit_account_rows, plan_account_rows)
        from lib.oauth.subscription_tiers import tier_selections
        from lib.oauth.token_store import token_snapshot

        current = authority if authority is not None else self.repository.get(boundary)
        document = current.document
        accounts = document.get(ACCOUNT_FIELD, ())
        selections = tier_selections(document)

        # Single O(N) indexing pass across the aggregate so per-subscription
        # lookups stay O(1) instead of rescanning accesses/offerings per spec.
        accounts_by_provider: dict[str, list[dict]] = {}
        for row in accounts:
            provider_key = row.get('provider')
            if provider_key:
                accounts_by_provider.setdefault(provider_key, []).append(row)

        first_access_by_provider: dict[str, str] = {}
        access_ids_by_provider: dict[str, list[str]] = {}
        for access in document.get('provider_accesses') or ():
            pid = access.get('provider_id')
            aid = access.get('provider_access_id')
            if pid and aid:
                if pid not in first_access_by_provider:
                    first_access_by_provider[pid] = aid
                access_ids_by_provider.setdefault(pid, []).append(aid)

        creds_by_access: dict[str, list[dict]] = {}
        for cred in document.get('credentials') or ():
            aid = cred.get('provider_access_id')
            if aid:
                creds_by_access.setdefault(aid, []).append(cred)

        base_url_by_access: dict[str, str] = {}
        for conn in document.get('connections') or ():
            aid = conn.get('provider_access_id')
            url = conn.get('base_url')
            if aid and url and aid not in base_url_by_access:
                base_url_by_access[aid] = str(url)

        confirmed_models_by_access: dict[str, set[tuple[str, str]]] = {}
        for offering in document.get('offerings') or ():
            if offering.get('identity_state') == 'confirmed' and offering.get('model'):
                aid = offering.get('provider_access_id')
                if aid:
                    ref = offering['model']
                    confirmed_models_by_access.setdefault(aid, set()).add(
                        (ref.get('creator_id') or '', ref.get('model_id') or ''))

        def _creds_for(provider_id: str) -> list[dict]:
            aid = first_access_by_provider.get(provider_id)
            return creds_by_access.get(aid, ()) if aid else ()

        def _model_count(provider_ids) -> int:
            models: set[tuple[str, str]] = set()
            for pid in provider_ids:
                if not pid:
                    continue
                for aid in access_ids_by_provider.get(pid, ()):
                    models.update(confirmed_models_by_access.get(aid, ()))
            return len(models)

        subscriptions = []
        now = time.time()
        with token_snapshot():
            for spec in subscription_specs():
                namespace = spec.account_provider or spec.provider_id
                provider_accounts = accounts_by_provider.get(namespace, ())
                primary_accounts = [
                    row for row in provider_accounts if row.get('method') != 'api_credit']
                credit_pid = companion_credit_provider_id(spec.provider_id)
                preset = companion_api_preset(spec.provider_id)
                credit_creds = _creds_for(credit_pid) if credit_pid else ()
                credit_projected = (
                    credit_account_rows(document, spec.provider_id, provider_accounts)
                    if credit_creds else [])
                credit_ready = sum(1 for row in credit_projected if row['status'] == 'authorized')
                credit_model_count = _model_count((credit_pid,)) if credit_pid else 0
                credit_aid = first_access_by_provider.get(credit_pid) if credit_pid else None
                configured_url = base_url_by_access.get(credit_aid, '') if credit_aid else ''
                api_credit_summary = {
                    'supported': True,
                    'provider_id': credit_pid,
                    'label': preset['label'],
                    'default_base_url': preset['default_base_url'],
                    'protocol': preset['protocol'],
                    'key_console_url': preset['key_console_url'],
                    'requires_custom_base_url': bool(preset['requires_custom_base_url']),
                    'configured_base_url': configured_url or preset['default_base_url'],
                    'connected': bool(credit_creds),
                    'account_count': len(credit_projected),
                    'ready_account_count': credit_ready,
                    'model_count': credit_model_count,
                }
                if spec.is_local_cli:
                    primary_connected = bool(primary_accounts)
                    ready = sum(1 for row in primary_accounts
                                if row['expires_at'] > 0)
                    default = next(
                        (row['account_id'] for row in primary_accounts
                         if row['is_default']), None)
                    provider_ids = [credit_pid] if credit_creds else []
                    model_count = _model_count(provider_ids)
                    if (spec.provider_id == 'antigravity' and ready > 0
                            and boundary.tenant_id is None):
                        from lib.oauth.antigravity import load_cached_antigravity_models
                        model_count += len(load_cached_antigravity_models(boundary.owner_user_id))
                    account_count = len(primary_accounts)
                elif spec.is_plan_key:
                    credentials = _creds_for(spec.provider_id)
                    projected = (
                        plan_account_rows(document, spec.provider_id, primary_accounts)
                        if credentials else [])
                    primary_connected = bool(credentials)
                    ready = sum(1 for row in projected if row['status'] == 'authorized')
                    default = next(
                        (row['account_id'] for row in projected if row['is_default']), None)
                    provider_ids = [spec.provider_id] + ([credit_pid] if credit_creds else [])
                    model_count = _model_count(provider_ids)
                    account_count = len(projected)
                else:
                    token = _oauth_token(spec.provider_id)
                    token_ready = bool(token) and (
                        not token.get('expire')
                        or float(token.get('expire') or 0) > now)
                    # A subscription may expose both Tofu-owned OAuth and a
                    # vendor-CLI-owned access. The CLI row's expires_at is its
                    # possession proof, not a bearer expiry.
                    oauth_rows = [row for row in primary_accounts
                                  if row.get('method') != 'local_cli']
                    cli_rows = [row for row in primary_accounts
                                if row.get('method') == 'local_cli']
                    primary_connected = bool(token) or bool(primary_accounts)
                    ready = (sum(1 for row in oauth_rows
                                 if row['expires_at'] > now)
                             + sum(1 for row in cli_rows if row['expires_at'] > 0))
                    if not primary_accounts and token_ready:
                        ready = 1
                    default = next(
                        (row['account_id'] for row in primary_accounts
                         if row['is_default']), None)
                    managed_id = _oauth_managed_provider(spec.provider_id)
                    provider_ids = [pid for pid in (managed_id, credit_pid if credit_creds else '') if pid]
                    account_count = len(primary_accounts) or (1 if primary_connected else 0)
                    if spec.provider_id == 'kimi':
                        kimi_plan_creds = _creds_for('kimi_code')
                        if kimi_plan_creds:
                            kimi_plan_rows = accounts_by_provider.get('kimi_code', ())
                            kimi_plan_projected = plan_account_rows(
                                document, 'kimi_code', kimi_plan_rows)
                            primary_connected = True
                            ready += sum(1 for row in kimi_plan_projected if row['status'] == 'authorized')
                            account_count = (len(primary_accounts) + len(kimi_plan_projected)) or 1
                            if default is None:
                                default = next(
                                    (row['account_id'] for row in kimi_plan_projected if row['is_default']),
                                    None)
                            provider_ids.append('kimi_code')
                    model_count = _model_count(provider_ids)
                connected = primary_connected or api_credit_summary['connected']
                subscriptions.append({
                    'provider': spec.provider_id,
                    'name': spec.name,
                    'brand': spec.brand,
                    'method': spec.method,
                    'multi_account': spec.multi_account,
                    'access_methods': [row.as_dict() for row in spec.accesses],
                    'api_credit': api_credit_summary,
                    'connected': connected,
                    'account_count': account_count,
                    'ready_account_count': ready,
                    'default_account_id': default,
                    'model_count': model_count,
                    'key_console_url': spec.key_console_url,
                    'terms_url': spec.terms_url,
                    'selectedTier': selections.get(spec.provider_id),
                })
        return {'revision': current.revision, 'subscriptions': subscriptions,
                'tierSelections': selections}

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
            account_id if account_id is not None else 'oa_' + secrets.token_hex(16),
            expected_revision, account_id is not None, method)

    def complete(self, intent, *, verified_subject, token, expires_at):
        """Only a provider-owned exchange may supply the verified subject and token."""
        if not isinstance(verified_subject, str) or not verified_subject or not isinstance(token, dict):
            raise _missing()
        current, rows = self._read(intent.boundary, intent.provider, intent.expected_revision)
        subject = hashlib.sha256(verified_subject.encode()).hexdigest()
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
        # On ambiguous success the existing orphan collector, not a caller retry,
        # determines whether the freshly staged reference remains reachable.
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
        subject = hashlib.sha256(verified_subject.encode()).hexdigest()
        row = next((item for item in rows
                    if item['provider'] == namespace
                    and item.get('method') == 'local_cli'), None)
        if row is None:
            row = {
                'provider': namespace,
                'account_id': 'oa_' + secrets.token_hex(16),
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
            # The plan's own listing decides membership; the authored template
            # only supplies capability facts for these wire ids.
            plan_accounts.merge_plan_provider(
                document, provider, probed_models=probed_models)
        else:
            # An access installed earlier (a cold-start template install, or
            # another key) converges to this key's listing. Same membership
            # rule, and owner supply is never touched.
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
        from lib.oauth.subscriptions import account_provider_for_subscription

        namespace = account_provider_for_subscription(provider)
        if provider != 'codex':
            return None
        rows = [row for row in authority.document.get(ACCOUNT_FIELD, ())
                if row['provider'] == namespace
                and row.get('method') not in {'api_key', 'api_credit', 'local_cli'}]
        # Plan-key and companion API-credit rows do not make Codex OAuth
        # supply scoped; without Codex OAuth rows the legacy token path
        # still owns the binding.
        if not rows:
            return None
        row = next((row for row in rows if row['is_default']), None)
        if row is None:
            raise _missing()
        return AccountBinding(authority.boundary, provider, row['account_id'], row['secret_reference'])

    @staticmethod
    def issued_for_account(authority, provider, account_id):
        """Bind the exact account the compiler selected, from the same snapshot.

        The grant authorization was already proven against this snapshot's
        account fingerprints; outbound re-proves the bearer at send time.
        """
        from lib.oauth.subscriptions import account_provider_for_subscription

        namespace = account_provider_for_subscription(provider)
        if provider != 'codex' or ACCOUNT_FIELD not in authority.document:
            raise _missing()
        row = next((row for row in authority.document[ACCOUNT_FIELD]
                    if row['provider'] == namespace
                    and row['account_id'] == account_id
                    and row.get('method') not in {'api_key', 'api_credit', 'local_cli'}), None)
        if row is None:
            raise _missing()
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
    text = '' if value is None else str(value).strip()
    if len(text) > 128 or (text and not text.isprintable()):
        raise ModelRoutingError('Invalid account alias', kind='subscription_account_alias_invalid')
    return text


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
    wanted = {str(pid) for pid in (provider_ids or ()) if pid}
    if not wanted:
        return 0
    access_ids = {
        row['provider_access_id'] for row in document.get('provider_accesses', ())
        if row.get('provider_id') in wanted
    }
    if not access_ids:
        return 0
    models = set()
    for row in document.get('offerings', ()):
        if row.get('provider_access_id') not in access_ids:
            continue
        if row.get('identity_state') == 'confirmed' and row.get('model'):
            ref = row['model']
            models.add((ref.get('creator_id') or '', ref.get('model_id') or ''))
    return len(models)


__all__ = ['AccountBinding', 'AccountIntent', 'SubscriptionAccounts']