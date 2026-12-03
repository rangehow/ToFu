"""lib/tts/_synthesize.py — /audio/speech provider seam and synthesize()."""

from __future__ import annotations

import base64
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Iterator

from lib.http_transport.client import http_post
from lib.log import audit_log, get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.tts._config import TTS_CAP

logger = get_logger(__name__)


class TTSError(Exception):
    def __init__(self, detail: str, *, status: int = 502):
        super().__init__(detail)
        self.detail = detail
        self.status = status


@dataclass
class SynthesizeResult:
    audio_bytes: bytes
    mime: str
    model: str
    provider_id: str
    voice: str


@dataclass(frozen=True, slots=True)
class SynthesisSession:
    pin_id: str

    def synthesize(self, text: str, *, voice: str | None = None,
                   fmt: str | None = None,
                   speed: float | None = None) -> SynthesizeResult:
        from lib import tts as _facade
        from lib.llm_dispatch.provider_pin import provider_pin
        with provider_pin(self.pin_id):
            return _facade.synthesize(text, voice=voice, fmt=fmt, speed=speed)


@contextmanager
def synthesis_session(
    owner_user_id: int,
    tenant_id: str | None = None,
    *,
    prefer_model: str = '',
    preferred_provider_id: str = '',
) -> Iterator[SynthesisSession]:
    import lib.model_routing as routing
    route_group = None
    try:
        _model, route_group = routing.mint_capability_slot_group(
            routing.ModelRoutingRepository(),
            routing.OwnerBoundary.create(owner_user_id, tenant_id),
            TTS_CAP,
            prefer_model=prefer_model,
            preferred_provider_id=preferred_provider_id,
            required_protocols=routing.OPENAI_COMPATIBLE_PROTOCOLS,
            owner_tag=f'tts:{owner_user_id}',
            max_candidates=8,
        )
    except routing.ModelRoutingError as exc:
        raise TTSError(str(exc), status=503) from exc
    try:
        yield SynthesisSession(route_group.pin_id)
    finally:
        routing.dispose_routed_slot_group(route_group)


def sniff_container(data: bytes) -> str:
    head = data[:16] if data else b''
    return _tail_call('tts.sniff_container', {
        'head_b64': base64.b64encode(head).decode('ascii'),
    })


def _sniff_mime(data: bytes, fmt: str) -> str:
    return _tail_call('tts.resolve_mime', {
        'container': sniff_container(data),
        'fmt': fmt or '',
    })


def _post_speech(slot, text: str, *, voice: str, fmt: str,
                 speed: float) -> bytes:
    req = _tail_call('tts.build_speech_request', {
        'base_url': slot.base_url or '', 'api_key': slot.api_key or '',
        'extra_headers': slot.extra_headers or {}, 'model': slot.model,
        'text': text, 'voice': voice, 'fmt': fmt, 'speed': speed,
    })
    if not req.get('ok'):
        raise TTSError(req['detail'], status=req['status'])
    try:
        resp = http_post(req['url'], json=req['payload'], headers=req['headers'], timeout=180)
    except Exception as e:
        raise TTSError(f'TTS request failed: {e}', status=502) from e
    data = resp.content or b''
    chk = _tail_call('tts.validate_speech_response', {
        'status_code': resp.status_code,
        'raw_text': resp.text or '',
        'body_len': len(data),
    })
    if not chk.get('ok'):
        raise TTSError(chk['detail'], status=chk['status'])
    return data


def synthesize(text: str, *, voice: str | None = None,
               fmt: str | None = None, speed: float | None = None,
               owner_user_id: int | None = None,
               tenant_id: str | None = None,
               prefer_model: str = '',
               preferred_provider_id: str = '') -> SynthesizeResult:
    chk = _tail_call('tts.validate_synthesis_input', {'text': text or ''})
    if not chk.get('ok'):
        raise TTSError(chk['detail'], status=chk['status'])
    text = chk['text']

    if owner_user_id is not None:
        with synthesis_session(
            owner_user_id, tenant_id,
            prefer_model=prefer_model, preferred_provider_id=preferred_provider_id,
        ) as session:
            return session.synthesize(text, voice=voice, fmt=fmt, speed=speed)

    from lib import tts as _facade
    use_voice = (voice or '').strip() or _facade.default_voice()
    use_fmt = (fmt or '').strip() or _facade.default_format()
    use_speed = speed if speed is not None else _facade.default_speed()

    slots = _facade._tts_slots()
    if not slots:
        raise TTSError(
            'No TTS model is configured. Register a provider whose model '
            f'carries the {TTS_CAP!r} capability (POST /audio/speech).',
            status=503)

    last_err: TTSError | None = None
    for slot in slots:
        try:
            data = _facade._post_speech(
                slot, text, voice=use_voice, fmt=use_fmt, speed=use_speed)
        except TTSError as e:
            last_err = e
            logger.warning('[TTS] slot %s:%s failed (%s) — trying next',
                           slot.key_name, slot.model, e.detail)
            continue
        mime = _sniff_mime(data, use_fmt)
        logical_model = getattr(slot, 'logical_model', '') or slot.model
        public_provider_id = getattr(slot, 'routing_provider_id', '') or slot.provider_id or 'default'
        audit_log('tts_synthesize', model=slot.model,
                  provider_id=public_provider_id,
                  voice=use_voice, fmt=use_fmt, chars=len(text), bytes=len(data))
        return SynthesizeResult(
            audio_bytes=data, mime=mime, model=logical_model,
            provider_id=public_provider_id, voice=use_voice)

    raise last_err or TTSError('All tts slots failed', status=502)
