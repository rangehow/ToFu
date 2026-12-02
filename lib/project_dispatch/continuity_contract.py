"""Closed HTTP contract port for project continuity; schemas remain canonical.

Entry points: document, schema, validate, request_body and parse. Dependencies:
standard library and lazily loaded JSON Schema. No runtime or storage is started.
Only committed, explicitly named local authorities can resolve references.
"""
from functools import lru_cache
import json
from pathlib import Path

from . import _rust_bridge


AUTHORITIES = {
    'scope_changes': 'project_scope_change_v1.schema.json',
    'responsibilities': 'project_responsibility_v1.schema.json',
    'shared_files': 'project_shared_files_v1.schema.json',
    'dispatch': 'project_dispatch_v1.schema.json',

    'automation': 'automation_v1.schema.json',
}
ROOT = Path(__file__).resolve().parents[2] / 'contracts'


@lru_cache(maxsize=len(AUTHORITIES))
def document(domain):
    if domain not in AUTHORITIES:
        raise ValueError('Unknown project continuity contract')
    return json.loads((ROOT / AUTHORITIES[domain]).read_text(encoding='utf-8'))


def schema(domain, name):
    """Inline only fixed local resources, rejecting cyclic or remote references."""
    if domain not in AUTHORITIES:
        raise ValueError('Unknown project continuity contract')
    docs = {domain: document(domain)}
    frontier = [docs[domain]]
    while frontier:
        text = json.dumps(frontier.pop())
        for key, filename in AUTHORITIES.items():
            if key not in docs and (filename + '#/') in text:
                docs[key] = document(key)
                frontier.append(docs[key])
    return _rust_bridge.call(
        'pd_contract_expand_schema',
        {'authorities': AUTHORITIES, 'docs': docs, 'domain': domain, 'name': name},
    )


def validate(domain, name, value):
    from jsonschema import Draft202012Validator
    error = next(Draft202012Validator(schema(domain, name)).iter_errors(value), None)
    if error is not None:
        raise ValueError('Invalid project continuity ' + name + ': ' + error.message)
    return value


def request_body(domain, name):
    return {'required': True, 'content': {'application/json': {'schema': schema(domain, name)}}}


def parse(domain, name):
    from lib.request_parser import parse_body
    definition = schema(domain, name)
    body = parse_body(strict=True, exact=tuple(definition.get('properties', {})))
    return validate(domain, name, body)
