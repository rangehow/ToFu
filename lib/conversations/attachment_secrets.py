"""Secret scan of a file a lead attaches: the one refusal for credential-bearing attachments.

Single-path Rust credential scanner via ``tofu-turn-lifecycle-cli``; reads the
owner's credential vault entries in Python and delegates filename, vault-value,
and credential-format detection to Rust.
"""
from __future__ import annotations

import base64

from lib.conversations import _rust_bridge as _rb

__all__ = ['AttachmentSecretRefused', 'refuse_secrets', 'secret_findings']


class AttachmentSecretRefused(PermissionError):
    """The file carries a credential; nothing was stored or sent."""

    code = 'attachment_secret'
    execution_started = False


def _vault_values() -> list[tuple[str, bytes]]:
    from lib import credentials_vault
    return [
        (entry, value.encode())
        for entry, value in credentials_vault.get_entries_with_prefixes(('',)).items()
        if value
    ]


def secret_findings(name: str, data: bytes) -> list[str]:
    """What proves ``data`` (named ``name``) carries a credential; empty when nothing does."""
    vault = [
        [entry, base64.b64encode(value).decode('ascii')]
        for entry, value in _vault_values()
    ]
    return _rb.invoke('secrets', 'secret_findings_b64',
        name=str(name), data_b64=base64.b64encode(data).decode('ascii'), vault_entries=vault,
    )


def refuse_secrets(name: str, data: bytes) -> None:
    """Raise before a file that carries a credential is stored or queued."""
    findings = secret_findings(name, data)
    message = _rb.invoke('secrets', 'refusal_message', name=str(name), findings=findings)
    if message:
        raise AttachmentSecretRefused(message)
