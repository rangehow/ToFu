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
WECOM = CONTRACT['x-wecom']
QQ = CONTRACT['x-qq']
WECHAT = CONTRACT['x-wechat']
DEFAULT_MODE_BY_KIND = dict(CONTRACT['x-defaults']['modeByKind'])
DEFAULT_REPLY_POLICY = CONTRACT['x-defaults']['replyPolicy']
ASSISTANT = CONTRACT['x-assistant']
QUOTES = CONTRACT['x-quotes']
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
DX_ATTACHMENTS = CONTRACT['x-dxAttachments']

_BASE_CHANNELS = CHANNELS
_BASE_BOT_CHANNELS = BOT_CHANNELS
_BASE_TRAIT_KEYS = frozenset(CHANNEL_TRAITS)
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
    return _rust('channels.model.require_external_id', {
        'value': value, 'field_name': field_name,
    })['external_id']


@dataclass(frozen=True, order=True)
class ThreadKey:
    """One event stream."""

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
        res = _rust('channels.model.parse_thread_key', {'text': text if isinstance(text, str) else None})
        return cls(res['channel'], res['kind'], res['external_id'])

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
    res = _rust('channels.model.parse_event_id', {'text': text if isinstance(text, str) else None})
    th = res['thread']
    return ThreadKey(th['channel'], th['kind'], th['external_id']), res['external_id']


def order_key(external_id: str) -> str:
    return _rust('channels.model.order_key', {'external_id': str(external_id or '')})['order_key']


def external_id_after(left: str, right: str | None) -> bool:
    return bool(_rust('channels.model.external_id_after', {'left': str(left), 'right': right})['after'])


@dataclass(frozen=True)
class ChannelMedia:
    """One downloadable original of an event: protocol facts, then its resolution."""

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
        return {
            'kind': self.kind, 'name': self.name, 'mimeType': self.mime_type,
            'sizeBytes': int(self.size_bytes), 'durationS': int(self.duration_s),
            'cipherBytes': int(self.cipher_bytes), 'status': self.status, 'detail': self.detail,
            'retryable': bool(self.retryable), 'attachment': self.attachment,
            'transcript': self.transcript, 'transcriptStatus': self.transcript_status,
            'transcriptDetail': self.transcript_detail,
        }

    @classmethod
    def from_record(cls, value: dict[str, Any]) -> 'ChannelMedia':
        return cls(
            kind=value['kind'], name=value.get('name', ''), mime_type=value.get('mimeType', ''),
            size_bytes=int(value.get('sizeBytes') or 0), duration_s=int(value.get('durationS') or 0),
            cipher_bytes=int(value.get('cipherBytes') or 0), status=value.get('status') or 'pending',
            detail=value.get('detail', ''), retryable=bool(value.get('retryable')),
            attachment=value.get('attachment'), transcript=value.get('transcript', ''),
            transcript_status=value.get('transcriptStatus', ''),
            transcript_detail=value.get('transcriptDetail', ''))


@dataclass(frozen=True)
class QuotedAttachment:
    """An attachment of a quoted message, described only."""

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
    """A quoted message as the platform has it: raw facts, no policy."""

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


@dataclass(frozen=True)
class ChannelEvent:
    """One inbound message normalized by an adapter; facts only, no policy."""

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
        return {
            'eventId': self.event_id, 'thread': str(self.thread), 'externalId': self.external_id,
            'senderId': self.sender_id, 'senderName': self.sender_name, 'senderKind': self.sender_kind,
            'text': self.text, 'sentAtMs': int(self.sent_at_ms), 'threadTitle': self.thread_title,
            'messageType': int(self.message_type), 'mentionedIds': list(self.mentioned_ids),
            'mentionsAll': bool(self.mentions_all), 'replyToExternalId': self.reply_to_external_id,
            'replyToSenderId': self.reply_to_sender_id, 'replyToMessageId': self.reply_to_message_id,
            'clientId': self.client_id, 'url': self.url, 'media': [item.to_record() for item in self.media],
        }

    @classmethod
    def from_record(cls, value: dict[str, Any]) -> 'ChannelEvent':
        return cls(
            thread=ThreadKey.parse(value['thread']), external_id=value['externalId'],
            sender_id=value.get('senderId', ''), sender_name=value.get('senderName', ''),
            sender_kind=value.get('senderKind') or 'user', text=value.get('text', ''),
            sent_at_ms=int(value.get('sentAtMs') or 0), thread_title=value.get('threadTitle', ''),
            message_type=int(value.get('messageType') or 1),
            mentioned_ids=tuple(value.get('mentionedIds') or ()), mentions_all=bool(value.get('mentionsAll')),
            reply_to_external_id=value.get('replyToExternalId', ''),
            reply_to_sender_id=value.get('replyToSenderId', ''),
            reply_to_message_id=value.get('replyToMessageId', ''),
            client_id=value.get('clientId', ''), url=value.get('url', ''),
            media=tuple(ChannelMedia.from_record(item) for item in value.get('media') or ()))


@dataclass(frozen=True)
class ChannelChange:
    """An edit or a recall of a message, normalized by an adapter; facts only, no policy."""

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


@dataclass
class OutboxItem:
    """One durable outbound message; ``state`` follows ``OutboxState``."""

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
        return {
            'id': self.id, 'thread': self.thread, 'text': self.text,
            'idempotencyKey': self.idempotency_key, 'state': self.state,
            'origin': dict(self.origin), 'createdAtMs': self.created_at_ms,
            'updatedAtMs': self.updated_at_ms, 'queuedAtMs': self.queued_at_ms,
            'queueSeq': self.queue_seq, 'replyTo': self.reply_to, 'externalId': self.external_id,
            'clientId': self.client_id, 'error': self.error,
            'attemptAtMs': self.attempt_at_ms, **self.extra,
        }

    @classmethod
    def from_record(cls, value: dict[str, Any]) -> 'OutboxItem':
        known = {'id', 'thread', 'text', 'idempotencyKey', 'state', 'origin', 'createdAtMs',
                 'updatedAtMs', 'queuedAtMs', 'queueSeq', 'replyTo', 'externalId', 'clientId', 'error',
                 'attemptAtMs'}
        if value.get('state') not in OUTBOX_STATES:
            raise ChannelError('invalid_outbox_item', 'Stored outbox item has an unknown state')
        return cls(
            id=value['id'], thread=value['thread'], text=value['text'],
            idempotency_key=value['idempotencyKey'], state=value['state'],
            origin=dict(value.get('origin') or {}),
            created_at_ms=int(value.get('createdAtMs') or 0),
            updated_at_ms=int(value.get('updatedAtMs') or 0),
            queued_at_ms=int(value.get('queuedAtMs') or 0),
            queue_seq=int(value.get('queueSeq') or 0), reply_to=value.get('replyTo'),
            external_id=value.get('externalId'), client_id=value.get('clientId'),
            error=value.get('error'), attempt_at_ms=int(value.get('attemptAtMs') or 0),
            extra={k: v for k, v in value.items() if k not in known})

    def view(self, thread_title: str = '') -> dict[str, Any]:
        """The contract ``OutboxItemView`` projection."""
        return _rust('channels.model.outbox_item_view', {
            'record': self.to_record(), 'thread_title': thread_title,
        })['view']


def approval_code(item_id: str) -> str:
    return _rust('channels.model.approval_code', {'item_id': str(item_id)})['code']


def session_owns_status(account: dict[str, Any] | None) -> bool:
    return bool(_rust('channels.model.session_owns_status', {'account': account})['owns'])


__all__ = [
    'ACCOUNT_STATES', 'ACTIVE_OUTBOX_STATES', 'BRIDGE_CONTRACT', 'CHANGE_KINDS', 'CHANNELS', 'CHANNEL_TRAITS',
    'CONFIGURABLE_MODES', 'CONTRACT', 'ChannelChange', 'ChannelError', 'ChannelEvent', 'ChannelMedia',
    'DEFAULT_MODE_BY_KIND', 'DEFAULT_REPLY_POLICY', 'DISCLOSURE_LABEL',
    'EVENT_DISPOSITIONS', 'GITHUB', 'LIMITS', 'MEDIA_KINDS', 'MEDIA_STATES', 'NAMESPACE',
    'OUTBOX_MARKER_FIELD', 'BOT_CHANNELS', 'QQ', 'SENDER_KINDS', 'WECHAT', 'WECOM',
    'OUTBOX_STATES', 'OutboxItem', 'PROVIDER_LIMITS', 'QUOTED_ATTACHMENT_KINDS', 'QUOTES', 'QuotedAttachment',
    'QuotedMessage', 'REPLY_POLICIES', 'SESSION_REPORTED_STATES',
    'TERMINAL_OUTBOX_STATES', 'THREAD_KINDS', 'THREAD_MODES', 'TOOLS', 'TOOL_CONTENT_ARGUMENTS', 'TOOL_NAMES',
    'ThreadKey',
    'external_id_after', 'order_key', 'parse_event_id', 'require_external_id', 'session_owns_status',
    'DX_ATTACHMENTS', 'ASSISTANT', 'OUTBOX_AUTHORITIES', 'OWNER_NOTE_MAX_CHARS', 'approval_code',
]
