"""Read-only local view of a selected-chat archive; no storage/renderer integrations."""
from __future__ import annotations

import base64

from lib.billing import _rust_bridge

from .portable import PortableChatError


def read_archive_chat(raw: bytes, conversation_id: str) -> tuple[dict, dict[str, bytes]]:
    if type(raw) is not bytes:
        raise PortableChatError('malformed_package')
    res = _rust_bridge.call('convref_portable_view_chat', {
        'raw_b64': base64.b64encode(raw).decode('ascii'),
        'conversation_id': conversation_id,
    })
    return res['document'], {k: base64.b64decode(v.encode('ascii')) for k, v in res['originals'].items()}
