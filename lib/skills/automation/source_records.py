"""Closed owned source-setting records (Rust-backed; secret seal stays in Python)."""
import hashlib
import json

from lib.automations.contract import LIMITS, storage_schema

_STORAGE = storage_schema()
SOURCE = _STORAGE['x-skillSource']
PROPERTIES = _STORAGE['$defs']['skillSourceUpdate']['properties']
SOURCE_NAMESPACE = _STORAGE['x-namespaces']['skillSource']
ENVIRONMENTS = frozenset(PROPERTIES['environment']['enum'])


def _call(op, payload, *, sanitize=False):
    from lib.knowledge import _rust_bridge as _rb
    return _rb.call(op, payload, sanitize=sanitize)


def credential_scope(owner, tenant):
    return str(_call('skills_auto_credential_scope', {
        'domain': SOURCE['credentialScopeDomain'], 'owner': owner, 'tenant': tenant or ''}))


def credential_content_seal(owner, tenant, token):
    return hashlib.sha256(json.dumps(
        [SOURCE['credentialSealDomain'], owner, tenant or '', token],
        ensure_ascii=False, separators=(',', ':')).encode()).hexdigest()


def source_key(owner, tenant):
    return str(_call('skills_auto_source_key', {
        'source_id': SOURCE['id'], 'owner': owner, 'tenant': tenant or ''}))


def is_managed_source_credential(name):
    if not isinstance(name, str):
        return False
    return bool(_call('skills_auto_is_managed_credential', {
        'name': name, 'credential_ref_schema': PROPERTIES['credential_ref'],
        'safe_int_max': LIMITS['safeIntegerMax']}))


def source_payload(payload):
    if not isinstance(payload, dict):
        raise ValueError('Source settings require closed fields')
    _call('skills_auto_validate_payload', {
        'payload': payload, 'properties': PROPERTIES, 'source': SOURCE,
        'safe_int_max': LIMITS['safeIntegerMax']}, sanitize=True)


def source_digest(payload):
    return str(_call('skills_auto_source_digest', {'payload': payload}, sanitize=True))


def source_record(payload, current):
    return dict(_call('skills_auto_build_record', {
        'payload': payload, 'current': current, 'properties': PROPERTIES,
        'source': SOURCE, 'safe_int_max': LIMITS['safeIntegerMax']}, sanitize=True))


def validate_source_record(value):
    _call('skills_auto_validate_record', {
        'value': value, 'properties': PROPERTIES, 'source': SOURCE,
        'safe_int_max': LIMITS['safeIntegerMax']}, sanitize=True)
