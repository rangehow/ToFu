"""Channel vocabulary: thread keys, normalized events and outbox items (single-path Rust cutover)."""
from __future__ import annotations

import json
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from lib.channels._rust_bridge import call as _rust

CONTRACT = json.loads((Path(__file__).resolve().parents[2]
                       / 'contracts/channels_v1.schema.json').read_text(encoding='utf-8'))
_DEFS = CONTRACT['$defs']

NAMESPACE = CONTRACT['x-namespace']
DISCLOSURE_LABEL = CONTRACT['x-disclosureLabel']
OUTBOX_MARKER_FIELD = CONTRACT['x-outboxMarkerField']
LIMITS = CONTRACT['x-limits']
PROVIDER_LIMITS = CONTRACT['x-providerLimits']
BRIDGE_CONTRACT = CONTRACT['x-bridge']
CHANNEL_TRAITS = CONTRACT['x-channelTraits']
GITHUB = CONTRACT['x-github']
BOT_CHANNELS = tuple(CONTRACT['x-botChannels'])
WECOM, QQ, WECHAT = CONTRACT['x-wecom'], CONTRACT['x-qq'], CONTRACT['x-wechat']
DEFAULT_MODE_BY_KIND = dict(CONTRACT['x-defaults']['modeByKind'])
DEFAULT_REPLY_POLICY = CONTRACT['x-defaults']['replyPolicy']
ASSISTANT, QUOTES, DX_ATTACHMENTS = CONTRACT['x-assistant'], CONTRACT['x-quotes'], CONTRACT['x-dxAttachments']
OWNER_NOTE_MAX_CHARS = _DEFS['OwnerNote']['maxLength']

CHANNELS = tuple(_DEFS['Channel']['enum'])
THREAD_KINDS = tuple(_DEFS['ThreadKind']['enum'])
THREAD_MODES = tuple(_DEFS['ThreadMode']['enum'])
CONFIGURABLE_MODES = tuple(_DEFS['ConfigurableThreadMode']['enum'])
REPLY_POLICIES = tuple(_DEFS['ReplyPolicy']['enum'])
ACCOUNT_STATES = tuple(_DEFS['AccountState']['enum'])
SESSION_REPORTED_STATES = frozenset({'starting', 'authorizing', 'connected', 'disconnected'})
EVENT_DISPOSITIONS = tuple(_DEFS['EventDisposition']['enum'])
OUTBOX_AUTHORITIES = tuple(_DEFS['OutboxAuthority']['enum'])
OUTBOX_STATES = tuple(_DEFS['OutboxState']['enum'])
TERMINAL_OUTBOX_STATES = frozenset({'sent', 'discarded'})
ACTIVE_OUTBOX_STATES = tuple(s for s in OUTBOX_STATES if s not in TERMINAL_OUTBOX_STATES)
TOOLS = CONTRACT['tools']
TOOL_NAMES = frozenset(tool['function']['name'] for tool in TOOLS)
TOOL_CONTENT_ARGUMENTS = frozenset({'text', 'attachments'})
SENDER_KINDS = ('user', 'bot', 'system')
MEDIA_KINDS = ('image', 'file', 'voice')
MEDIA_STATES = ('pending', 'attached', 'failed')
QUOTED_ATTACHMENT_KINDS = ('image', 'file', 'voice', 'video')
CHANGE_KINDS = ('edit', 'recall')

_BASE_CHANNELS, _BASE_BOT_CHANNELS, _BASE_TRAIT_KEYS = CHANNELS, BOT_CHANNELS, frozenset(CHANNEL_TRAITS)
_KINDS_BY_CHANNEL = {'dx': frozenset({'gid', 'uid', 'pid'}), 'github': frozenset({'issue'}),
                     **{channel: frozenset({'uid', 'gid'}) for channel in BOT_CHANNELS}}
_THREAD_KEY_RE = re.compile(_DEFS['ThreadKey']['pattern'])
_EVENT_ID_RE = re.compile(_DEFS['EventId']['pattern'])


def _dynamic_overrides() -> dict[str, Any] | None:
    if (CHANNELS == _BASE_CHANNELS and BOT_CHANNELS == _BASE_BOT_CHANNELS
            and set(CHANNEL_TRAITS) == _BASE_TRAIT_KEYS):
        return None
    return {
        'channels': [c for c in CHANNELS if c not in _BASE_CHANNELS],
        'bot_channels': [c for c in BOT_CHANNELS if c not in _BASE_BOT_CHANNELS],
        'kinds': {c: sorted(k) for c, k in _KINDS_BY_CHANNEL.items() if c not in _BASE_CHANNELS},
        'traits': {c: v for c, v in CHANNEL_TRAITS.items() if c not in _BASE_TRAIT_KEYS},
    }


class ChannelError(ValueError):
    """A caller-visible channel refusal with a stable machine code."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def require_external_id(value: Any, *, field_name: str = 'external_id') -> str:
    return _rust('channels.model.require_external_id', {'value': value, 'field_name': field_name})['external_id']


@dataclass(frozen=True, order=True)
class ThreadKey:
    channel: str
    kind: str
    external_id: str

    def __post_init__(self):
        _rust('channels.model.validate_thread_key', {
            'channel': self.channel, 'kind': self.kind, 'external_id': self.external_id,
        })

    def __str__(self) -> str:
        return f'github:{self.external_id}' if self.channel == 'github' else f'{self.channel}:{self.kind}:{self.external_id}'

    @classmethod
    def parse(cls, text: Any) -> 'ThreadKey':
        r = _rust('channels.model.parse_thread_key', {'text': text if isinstance(text, str) else None})
        return cls(r['channel'], r['kind'], r['external_id'])

    @classmethod
    def github(cls, repository: str, number: int) -> 'ThreadKey':
        return cls('github', 'issue', f'{str(repository).lower()}#{int(number)}')

    @property
    def is_private(self) -> bool:
        return self.kind == 'uid'

    @property
    def repository(self) -> str:
        return self.external_id.split('#', 1)[0]

    @property
    def number(self) -> int:
        return int(self.external_id.rsplit('#', 1)[1])


def parse_event_id(text: Any) -> tuple[ThreadKey, str]:
    r = _rust('channels.model.parse_event_id', {'text': text if isinstance(text, str) else None})
    th = r['thread']
    return ThreadKey(th['channel'], th['kind'], th['external_id']), r['external_id']


def order_key(external_id: str) -> str:
    return _rust('channels.model.order_key', {'external_id': str(external_id or '')})['order_key']


def external_id_after(left: str, right: str | None) -> bool:
    return bool(_rust('channels.model.external_id_after', {'left': str(left), 'right': right})['after'])


_MEDIA_SPEC = (
    ('kind', 'kind', str, None), ('name', 'name', str, ''), ('mime_type', 'mimeType', str, ''),
    ('size_bytes', 'sizeBytes', int, 0), ('duration_s', 'durationS', int, 0), ('cipher_bytes', 'cipherBytes', int, 0),
    ('status', 'status', lambda x: x or 'pending', 'pending'), ('detail', 'detail', str, ''),
    ('retryable', 'retryable', bool, False), ('attachment', 'attachment', lambda x: x, None),
    ('transcript', 'transcript', str, ''), ('transcript_status', 'transcriptStatus', str, ''),
    ('transcript_detail', 'transcriptDetail', str, ''),
)


@dataclass(frozen=True)
class ChannelMedia:
    kind: str
    name: str
    mime_type: str = ''
    size_bytes: int = 0
    cipher_bytes: int = 0
    duration_s: int = 0
    source: str = field(default='', repr=False, compare=False)
    token: str = field(default='', repr=False, compare=False)
    status: str = 'pending'
    detail: str = ''
    retryable: bool = False
    attachment: dict[str, Any] | None = None
    transcript: str = ''
    transcript_status: str = ''
    transcript_detail: str = ''

    def __post_init__(self):
        if self.kind not in MEDIA_KINDS or self.status not in MEDIA_STATES:
            raise ChannelError('invalid_media', 'Unknown channel media kind or state')

    def to_record(self) -> dict[str, Any]:
        return {k: cast(getattr(self, attr)) for attr, k, cast, _ in _MEDIA_SPEC}

    @classmethod
    def from_record(cls, value: dict[str, Any]) -> 'ChannelMedia':
        return cls(**{attr: (cast(value[k]) if k in value and value[k] is not None else default)
                      for attr, k, cast, default in _MEDIA_SPEC})


@dataclass(frozen=True)
class QuotedAttachment:
    kind: str
    name: str
    mime_type: str = ''
    size_bytes: int = 0
    duration_s: int = 0

    def __post_init__(self):
        if self.kind not in QUOTED_ATTACHMENT_KINDS or not self.name:
            raise ChannelError('invalid_event', 'A quoted attachment needs a known kind and a name')


@dataclass(frozen=True)
class QuotedMessage:
    sender_id: str = ''
    sender_name: str = ''
    sender_kind: str = ''
    sent_at_ms: int | None = None
    text: str = ''
    attachments: tuple[QuotedAttachment, ...] = ()
    marker: str = ''
    host_sent: bool = False
    recalled: bool = False

    def __post_init__(self):
        if self.sender_kind not in ('', *SENDER_KINDS) or not isinstance(self.text, str):
            raise ChannelError('invalid_event', 'A quoted message needs a known sender kind and text')
        if not all(isinstance(item, QuotedAttachment) for item in self.attachments):
            raise ChannelError('invalid_event', 'Quoted attachments must be QuotedAttachment')


_EVENT_FIELDS = (
    ('external_id', 'externalId', str, ''), ('sender_id', 'senderId', str, ''),
    ('sender_name', 'senderName', str, ''), ('sender_kind', 'senderKind', lambda x: x or 'user', 'user'),
    ('text', 'text', str, ''), ('sent_at_ms', 'sentAtMs', int, 0), ('thread_title', 'threadTitle', str, ''),
    ('message_type', 'messageType', lambda x: int(x or 1), 1),
    ('mentions_all', 'mentionsAll', bool, False), ('reply_to_external_id', 'replyToExternalId', str, ''),
    ('reply_to_sender_id', 'replyToSenderId', str, ''), ('reply_to_message_id', 'replyToMessageId', str, ''),
    ('client_id', 'clientId', str, ''), ('url', 'url', str, ''),
)


@dataclass(frozen=True)
class ChannelEvent:
    thread: ThreadKey
    external_id: str
    sender_id: str
    sender_name: str
    text: str
    sent_at_ms: int
    thread_title: str = ''
    sender_kind: str = 'user'
    message_type: int = 1
    mentioned_ids: tuple[str, ...] = ()
    mentions_all: bool = False
    reply_to_external_id: str = ''
    reply_to_sender_id: str = ''
    reply_to_message_id: str = ''
    quoted: QuotedMessage | None = None
    client_id: str = ''
    outbox_marker: str = ''
    own_connection: bool = False
    host_sent: bool = False
    url: str = ''
    media: tuple[ChannelMedia, ...] = ()

    def __post_init__(self):
        require_external_id(self.external_id)
        if not isinstance(self.text, str) or not isinstance(self.sender_id, str):
            raise ChannelError('invalid_event', 'Channel event text and sender must be strings')
        if self.sender_kind not in SENDER_KINDS:
            raise ChannelError('invalid_event', f'Unknown channel sender kind {self.sender_kind!r}')
        if not all(isinstance(item, ChannelMedia) for item in self.media):
            raise ChannelError('invalid_event', 'Channel event media must be ChannelMedia')
        if self.quoted is not None and not isinstance(self.quoted, QuotedMessage):
            raise ChannelError('invalid_event', 'A quoted message must be QuotedMessage')

    @property
    def channel(self) -> str:
        return self.thread.channel

    @property
    def event_id(self) -> str:
        return f'{self.thread}/{self.external_id}'

    def to_record(self) -> dict[str, Any]:
        rec = {'eventId': self.event_id, 'thread': str(self.thread),
               'mentionedIds': list(self.mentioned_ids), 'media': [m.to_record() for m in self.media]}
        rec.update({k: cast(getattr(self, attr)) for attr, k, cast, _ in _EVENT_FIELDS})
        return rec

    @classmethod
    def from_record(cls, value: dict[str, Any]) -> 'ChannelEvent':
        kw = {attr: (cast(value[k]) if k in value and value[k] is not None else default)
              for attr, k, cast, default in _EVENT_FIELDS}
        return cls(thread=ThreadKey.parse(value['thread']), mentioned_ids=tuple(value.get('mentionedIds') or ()),
                   media=tuple(ChannelMedia.from_record(m) for m in value.get('media') or ()), **kw)


@dataclass(frozen=True)
class ChannelChange:
    kind: str
    thread: ThreadKey
    target: str
    change_id: str
    sender_id: str
    text: str = ''
    sent_at_ms: int = 0

    def __post_init__(self):
        if self.kind not in CHANGE_KINDS:
            raise ChannelError('invalid_event', f'Unknown channel change kind {self.kind!r}')
        if self.target:
            require_external_id(self.target, field_name='target')
        if not self.change_id or not isinstance(self.text, str):
            raise ChannelError('invalid_event', 'A channel change needs its ID and text')


_OUTBOX_FIELDS = (
    ('id', 'id'), ('thread', 'thread'), ('text', 'text'), ('idempotency_key', 'idempotencyKey'),
    ('state', 'state'), ('origin', 'origin'), ('created_at_ms', 'createdAtMs'), ('updated_at_ms', 'updatedAtMs'),
    ('queued_at_ms', 'queuedAtMs'), ('queue_seq', 'queueSeq'), ('reply_to', 'replyTo'),
    ('external_id', 'externalId'), ('client_id', 'clientId'), ('error', 'error'), ('attempt_at_ms', 'attemptAtMs'),
)
_OUTBOX_KNOWN = frozenset(k for _, k in _OUTBOX_FIELDS)
_OUTBOX_INTS = frozenset({'createdAtMs', 'updatedAtMs', 'queuedAtMs', 'queueSeq', 'attemptAtMs'})


@dataclass
class OutboxItem:
    id: str
    thread: str
    text: str
    idempotency_key: str
    state: str
    origin: dict[str, str]
    created_at_ms: int
    updated_at_ms: int
    queued_at_ms: int = 0
    queue_seq: int = 0
    reply_to: str | None = None
    external_id: str | None = None
    client_id: str | None = None
    error: str | None = None
    attempt_at_ms: int = 0
    extra: dict[str, Any] = field(default_factory=dict)

    def to_record(self) -> dict[str, Any]:
        rec = {k: (dict(self.origin) if k == 'origin' else getattr(self, attr)) for attr, k in _OUTBOX_FIELDS}
        return {**rec, **self.extra}

    @classmethod
    def from_record(cls, value: dict[str, Any]) -> 'OutboxItem':
        if value.get('state') not in OUTBOX_STATES:
            raise ChannelError('invalid_outbox_item', 'Stored outbox item has an unknown state')
        kw = {attr: (dict(value.get(k) or {}) if k == 'origin'
                     else int(value.get(k) or 0) if k in _OUTBOX_INTS else value.get(k))
              for attr, k in _OUTBOX_FIELDS}
        return cls(**kw, extra={k: v for k, v in value.items() if k not in _OUTBOX_KNOWN})

    def view(self, thread_title: str = '') -> dict[str, Any]:
        return _rust('channels.model.outbox_item_view', {'record': self.to_record(), 'thread_title': thread_title})['view']


def approval_code(item_id: str) -> str:
    return _rust('channels.model.approval_code', {'item_id': str(item_id)})['code']


def session_owns_status(account: dict[str, Any] | None) -> bool:
    return bool(_rust('channels.model.session_owns_status', {'account': account})['owns'])


__all__ = [
    'ACCOUNT_STATES', 'ACTIVE_OUTBOX_STATES', 'ASSISTANT', 'BOT_CHANNELS', 'BRIDGE_CONTRACT', 'CHANGE_KINDS',
    'CHANNELS', 'CHANNEL_TRAITS', 'CONFIGURABLE_MODES', 'CONTRACT', 'ChannelChange', 'ChannelError', 'ChannelEvent',
    'ChannelMedia', 'DEFAULT_MODE_BY_KIND', 'DEFAULT_REPLY_POLICY', 'DISCLOSURE_LABEL', 'DX_ATTACHMENTS',
    'EVENT_DISPOSITIONS', 'GITHUB', 'LIMITS', 'MEDIA_KINDS', 'MEDIA_STATES', 'NAMESPACE', 'OUTBOX_AUTHORITIES',
    'OUTBOX_MARKER_FIELD', 'OUTBOX_STATES', 'OWNER_NOTE_MAX_CHARS', 'OutboxItem', 'PROVIDER_LIMITS', 'QQ',
    'QUOTED_ATTACHMENT_KINDS', 'QUOTES', 'QuotedAttachment', 'QuotedMessage', 'REPLY_POLICIES', 'SENDER_KINDS',
    'SESSION_REPORTED_STATES', 'TERMINAL_OUTBOX_STATES', 'THREAD_KINDS', 'THREAD_MODES', 'TOOLS',
    'TOOL_CONTENT_ARGUMENTS', 'TOOL_NAMES', 'ThreadKey', 'WECHAT', 'WECOM', 'approval_code',
    'external_id_after', 'order_key', 'parse_event_id', 'require_external_id', 'session_owns_status',
]
