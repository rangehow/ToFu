"""Owner/source-fenced production Codex credentials for issued native routes.

Destination fencing, scoped header validation, and source-binding derivation
execute in pure Rust via ``packages/tofu-oauth``.
"""
from lib.identity import PrincipalContext
from lib.llm.llm_errors import SubscriptionCredentialUnavailableError
from lib.model_routing.native_route import NativeCredentialRequest, NativeRouteError
from lib.model_routing.repository import OwnerBoundary
from lib.oauth._rust_bridge import call as call_rust


def _unavailable(reason):
    return SubscriptionCredentialUnavailableError(
        reason=reason, credential_source='tofu_oauth', transient=reason == 'credential_source_unavailable')


def resolve_scoped_native_headers(resolver, account_fingerprints, request):
    headers = resolver(request)
    if not isinstance(headers, dict) or not all(isinstance(k, str) for k in headers):
        raise _unavailable('credential_source_binding')
    headers = dict(headers)
    call_rust('validate_scoped_native_headers', {
        'headers': headers, 'account_fingerprints': list(account_fingerprints or ()),
    }, sanitize=True)
    return headers


class NativeCodexCredentialResolver:
    __slots__ = ('repository', 'principal', 'boundary', '_source_binding', '_account_binding')

    def __init__(self, *, repository, principal: PrincipalContext, account_binding=None):
        self.repository, self.principal, self._source_binding = repository, principal, None
        self.boundary = OwnerBoundary.create(principal.require_owner(context='native OAuth resolver'), principal.tenant_id)
        if account_binding is not None and (account_binding.boundary != self.boundary or account_binding.provider != 'codex'):
            raise _unavailable('credential_source_binding')
        self._account_binding = account_binding

    def _authorize(self, request):
        from lib.model_routing.domain import NativeModelSelection, ProviderOfferingRef
        from lib.model_routing.native_route import compile_native_route, route_binding_sha256
        if (not isinstance(request, NativeCredentialRequest)
                or request.principal.require_owner(context='native OAuth attempt') != self.boundary.owner_user_id
                or (request.principal.tenant_id or '') != self.boundary.tenant_id or request.subscription != 'codex'):
            raise NativeRouteError('native_route_owner')
        if request.cancelled.is_set():
            import asyncio
            raise asyncio.CancelledError
        route = compile_native_route(self.repository, self.boundary, NativeModelSelection(
            None, ProviderOfferingRef(request.provider_id, request.offering_id)), credential_resolver=self)
        try:
            metadata, private = route.consume(request.principal)
            try:
                if (route_binding_sha256(metadata) != request.route_binding_sha256
                        or private['secret_reference'] != request.secret_reference
                        or private['headers'] != request.extra_headers):
                    raise NativeRouteError('native_route_credential_revoked')
                endpoint = private['endpoint']
                if endpoint != request.endpoint or not isinstance(endpoint, str) or not call_rust(
                        'validate_codex_destination', {'endpoint': endpoint}):
                    raise NativeRouteError('native_route_credential_destination')
                return tuple(private.get('codex_account_fingerprints', ()))
            finally:
                private.get('headers', {}).clear()
                private.clear()
        finally:
            route.close()

    def _source(self):
        from lib.oauth.codex_shared_login import local_owner
        from lib.oauth.token_store import load_stored_token
        stored = load_stored_token('codex')
        if not isinstance(stored, dict):
            raise _unavailable('credential_source_unavailable')
        ref = stored.get('codex_shared_reference')
        shared_ok = False
        fallback_owner = None
        if isinstance(ref, dict):
            ref_owner = ref.get('owner_user_id')
            shared_ok = type(ref_owner) is int and local_owner(ref_owner) == ref_owner
            # Reject non-JSON-serializable values (e.g., NaN) strictly before Rust sanitization
            try:
                import json
                json.dumps(ref, allow_nan=False)
            except (TypeError, ValueError):
                raise _unavailable('credential_source_binding') from None
        elif stored.get('owner_user_id') is None:
            fallback_owner = local_owner(self.boundary.owner_user_id)
        res = call_rust('validate_native_codex_source', {
            'stored': stored, 'boundary_owner': self.boundary.owner_user_id,
            'boundary_tenant': self.boundary.tenant_id or '',
            'fallback_local_owner': fallback_owner, 'shared_owner_matches_local': shared_ok,
        }, sanitize=True)
        return res['account'], tuple(res['identity'])

    def __call__(self, request):
        account_fingerprints = self._authorize(request)
        if self._account_binding is not None:
            return self._resolve_account(request, account_fingerprints)
        account, identity = self._source()
        if self._source_binding is None:
            self._source_binding = (account, identity)
        elif self._source_binding != (account, identity):
            raise _unavailable('credential_source_changed')
        from lib.llm.llm_errors import SubscriptionLoginRequiredError
        from lib.oauth.outbound import resolve_oauth_request
        body = {'model': request.wire_model, '_task_id': request.task_id}
        try:
            token, headers, _ = resolve_oauth_request(
                'codex', body, request.extra_headers, user_id=str(self.boundary.owner_user_id),
                expected_account_id=account, cache_affinity_key=request.cache_affinity_key,
                **({'codex_account_fingerprints': account_fingerprints} if account_fingerprints else {}))
        except (SubscriptionLoginRequiredError, SubscriptionCredentialUnavailableError):
            self._authorize(request)
            if self._source() != (account, identity):
                raise _unavailable('credential_source_changed') from None
            raise
        self._authorize(request)
        if self._source() != (account, identity):
            raise _unavailable('credential_source_changed')
        if not isinstance(token, str) or not token:
            raise _unavailable('credential_source_unavailable')
        return {**headers, 'Authorization': 'Bearer ' + token}

    def reject_http_401(self):
        if self._account_binding is not None:
            from lib.oauth.account_dispatch import reject_bound_account
            reject_bound_account((self._account_binding, self.repository))

    def _resolve_account(self, request, account_fingerprints):
        from lib.oauth.account_dispatch import revalidate_codex_account
        from lib.oauth.outbound import resolve_oauth_request
        body = {'model': request.wire_model, '_task_id': request.task_id}
        token, headers, _ = resolve_oauth_request(
            'codex', body, request.extra_headers, user_id=str(self.boundary.owner_user_id),
            cache_affinity_key=request.cache_affinity_key, codex_account_fingerprints=account_fingerprints,
            account_binding=self._account_binding, account_repository=self.repository)
        self._authorize(request)
        revalidate_codex_account(self._account_binding, self.repository)
        return {**headers, 'Authorization': 'Bearer ' + token}
