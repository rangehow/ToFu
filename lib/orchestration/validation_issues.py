"""Structured validation issues with rolling string-list compatibility (Rust-backed)."""

from __future__ import annotations

from collections.abc import Iterable

from lib.orchestration._rust_bridge import call as _rust_call


class ValidationIssueList(list[str]):
    """A normal string list that retains structured metadata on insertion."""

    def __init__(self, severity: str):
        super().__init__()
        self.severity = severity
        self.diagnostics: list[dict[str, str]] = []

    def add(self, message: object, *, code: str = '', path: str = '') -> None:
        text = str(message)
        super().append(text)
        self.diagnostics.append({
            'severity': self.severity, 'code': str(code or ''),
            'path': str(path or ''), 'message': text,
        })

    def append(self, message: str) -> None: self.add(message)

    def extend(self, messages: Iterable[str]) -> None:
        for message in messages:
            self.add(message)


def report_validation_issue(target: list, message: object, *,
                            code: str = '', path: str = '') -> None:
    add = getattr(target, 'add', None)
    if callable(add):
        add(message, code=code, path=path)
    else:
        target.append(str(message))


def validation_diagnostics(*issue_lists: list) -> list[dict[str, str]]:
    return [dict(d) for issues in issue_lists for d in getattr(issues, 'diagnostics', ())]


def report_nested_validation_verdict(
    errors: list, warnings: list, verdict: dict, *, message_prefix: str,
    path_prefix: str, fallback_code_prefix: str = 'nested.child',
) -> None:
    merged = _rust_call('validate.merge_nested_verdict', {
        'verdict': verdict if isinstance(verdict, dict) else {},
        'message_prefix': str(message_prefix or ''),
        'path_prefix': str(path_prefix or ''),
        'fallback_code_prefix': str(fallback_code_prefix or 'nested.child'),
    })
    for target, key in ((errors, 'errors'), (warnings, 'warnings')):
        for item in merged.get(key) or ():
            report_validation_issue(
                target, item['message'], code=item.get('code') or '', path=item.get('path') or '')


def join_json_pointer(prefix: str, child: str) -> str:
    return _rust_call('validate.join_json_pointer', {
        'prefix': str(prefix or ''), 'child': str(child or ''),
    })


def json_pointer_token(value: object) -> str:
    return _rust_call('validate.json_pointer_token', {'value': str(value)})


def json_pointer_path(prefix: str, *tokens: object) -> str:
    return _rust_call('validate.json_pointer_path', {
        'prefix': str(prefix or ''), 'tokens': [str(t) for t in tokens],
    })


__all__ = [
    'ValidationIssueList', 'report_validation_issue', 'validation_diagnostics',
    'report_nested_validation_verdict', 'join_json_pointer',
    'json_pointer_token', 'json_pointer_path',
]
