"""lib/transcription/_transcribe.py — provider seams and transcribe() entry."""

from __future__ import annotations

import base64
import io
from dataclasses import dataclass

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.transcription._audio import allowed_audio_upload
from lib.transcription._config import AUDIO_CHAT_CAP, TRANSCRIPTION_CAP

logger = get_logger(__name__)

_AUDIO_CHAT_INSTRUCTION = (
    'Transcribe the audio to text verbatim. Output ONLY the transcript with no '
    'commentary, no preamble, no translation, and no answer to its content. '
    'If the audio contains no discernible speech — it is silence, music, '
    'noise, or otherwise has nothing spoken — output an empty response and '
    'nothing else. Never invent or guess words that were not clearly spoken.')


class TranscriptionError(Exception):
    def __init__(self, detail: str, *, status: int = 502):
        super().__init__(detail)
        self.detail = detail
        self.status = status


@dataclass
class TranscriptionResult:
    text: str
    model: str
    provider_id: str
    duration_s: float | None = None


def _post_to_provider(slot, audio_bytes: bytes, filename: str, mime: str,
                      *, language: str | None, prompt: str | None) -> str:
    from lib.http_transport.client import http_post
    req = _tail_call('transcription.build_endpoint_request', {
        'base_url': slot.base_url or '', 'api_key': slot.api_key or '',
        'extra_headers': slot.extra_headers or {}, 'model': slot.model,
        'language': language, 'prompt': prompt,
    })
    if not req.get('ok'):
        raise TranscriptionError(req['detail'], status=req['status'])
    files = {'file': (filename, io.BytesIO(audio_bytes), mime)}
    try:
        resp = http_post(req['url'], files=files, data=req['data'],
                         headers=req['headers'], timeout=120)
    except Exception as e:
        raise TranscriptionError(f'Transcription request failed: {e}', status=502) from e
    json_body = None
    json_error = None
    if resp.status_code == 200:
        try:
            json_body = resp.json()
        except Exception as e:
            json_error = str(e)
    parsed = _tail_call('transcription.parse_endpoint_response', {
        'status_code': resp.status_code, 'raw_text': resp.text or '',
        'json_body': json_body, 'json_error': json_error,
    })
    if not parsed.get('ok'):
        raise TranscriptionError(parsed['detail'], status=parsed['status'])
    return parsed['text']


def _transcribe_via_chat(slot, audio_bytes: bytes, mime: str,
                         *, language: str | None, prompt: str | None) -> str:
    from lib.llm_dispatch import dispatch_chat
    req = _tail_call('transcription.build_chat_messages', {
        'audio_b64': base64.b64encode(audio_bytes).decode('ascii'),
        'mime': mime, 'language': language, 'prompt': prompt,
        'instruction': _AUDIO_CHAT_INSTRUCTION,
    })
    try:
        content, _usage = dispatch_chat(
            req['messages'], capability=AUDIO_CHAT_CAP, prefer_model=slot.model,
            strict_model=True, temperature=0, max_tokens=4096, log_prefix='[STT-chat]')
    except Exception as e:
        raise TranscriptionError(f'Inline audio-chat transcription failed: {e}', status=502) from e
    return (content or '').strip()


def transcribe(audio_bytes: bytes, filename: str,
               content_type: str | None = None, *,
               language: str | None = None,
               prompt: str | None = None,
               owner_user_id: int | None = None,
               tenant_id: str | None = None) -> TranscriptionResult:
    from lib import transcription as _facade

    mime = allowed_audio_upload(filename, content_type)
    endpoint_cap = _facade.audio_byte_cap()
    inline_cap = _facade.inline_audio_byte_cap()
    duration_s = _facade._probe_duration_s(audio_bytes, mime) if (mime and audio_bytes) else None
    max_dur = _facade.max_audio_duration_s() if duration_s is not None else 600.0
    check = _tail_call('transcription.validate_upload', {
        'filename': filename, 'mime': mime, 'byte_len': len(audio_bytes or b''),
        'endpoint_cap': endpoint_cap, 'inline_cap': inline_cap,
        'duration_s': duration_s, 'max_duration_s': max_dur,
    })
    if not check.get('ok'):
        raise TranscriptionError(check['detail'], status=check['status'])

    if _facade._is_silent_wav(audio_bytes, mime):
        logger.info('[STT] silence gate: %d bytes (%s, %.2fs) — returning empty',
                    len(audio_bytes), mime, duration_s if duration_s is not None else -1.0)
        _facade.audit_log('audio_transcribe', model='silence-gate',
                          provider_id='local', mode='silence_gate',
                          bytes=len(audio_bytes), mime=mime,
                          duration_s=(round(duration_s, 1) if duration_s is not None else None),
                          text_len=0, silence_gated=True)
        return TranscriptionResult(text='', model='silence-gate',
                                   provider_id='local', duration_s=duration_s)

    if owner_user_id is not None:
        from lib.llm_dispatch.provider_pin import provider_pin
        from lib.model_routing import (
            ModelRoutingError, ModelRoutingRepository,
            OPENAI_CHAT_COMPATIBLE_PROTOCOLS, OPENAI_COMPATIBLE_PROTOCOLS,
            OwnerBoundary, dispose_routed_slot_group, mint_capability_slot_group,
        )
        repository = ModelRoutingRepository()
        boundary = OwnerBoundary.create(owner_user_id, tenant_id)
        route_group = None
        last_route_error = None
        for capability in (TRANSCRIPTION_CAP, AUDIO_CHAT_CAP):
            try:
                required_protocols = (
                    OPENAI_COMPATIBLE_PROTOCOLS if capability == TRANSCRIPTION_CAP
                    else OPENAI_CHAT_COMPATIBLE_PROTOCOLS
                )
                _model, route_group = mint_capability_slot_group(
                    repository, boundary, capability,
                    required_protocols=required_protocols,
                    owner_tag=f'audio-transcribe:{owner_user_id}',
                )
                break
            except ModelRoutingError as exc:
                last_route_error = exc
                if exc.kind != 'model_route_unavailable':
                    raise TranscriptionError(str(exc), status=503) from exc
        if route_group is None:
            raise TranscriptionError(
                str(last_route_error or 'No transcription model is configured'), status=503)
        try:
            with provider_pin(route_group.pin_id):
                return transcribe(audio_bytes, filename, content_type,
                                  language=language, prompt=prompt)
        finally:
            dispose_routed_slot_group(route_group)

    slots = _facade._transcription_slots()
    if not slots:
        raise TranscriptionError(
            'No transcription model is configured. Add a provider whose model '
            f'carries the {TRANSCRIPTION_CAP!r} or {AUDIO_CHAT_CAP!r} capability.',
            status=503)

    last_err: TranscriptionError | None = None
    for slot in slots:
        mode = _facade._slot_audio_mode(slot)
        cap_chk = _tail_call('transcription.check_slot_cap', {
            'mode': mode, 'byte_len': len(audio_bytes),
            'endpoint_cap': endpoint_cap, 'inline_cap': inline_cap,
        })
        if not cap_chk.get('ok'):
            last_err = TranscriptionError(cap_chk['detail'], status=cap_chk['status'])
            continue
        try:
            if mode == 'chat':
                text = _facade._transcribe_via_chat(
                    slot, audio_bytes, mime, language=language, prompt=prompt)
            else:
                text = _facade._post_to_provider(
                    slot, audio_bytes, filename, mime, language=language, prompt=prompt)
            text = _facade.normalize_zh_variant((text or '').strip())
        except TranscriptionError as e:
            last_err = e
            logger.warning('[STT] slot %s:%s failed (%s) — trying next',
                           slot.key_name, slot.model, e.detail)
            continue
        suspected = _facade._suspect_hallucination(text, duration_s)
        if suspected:
            logger.warning('[STT] implausible transcript: %d chars for %.2fs via %s:%s [%s]',
                           len(text), duration_s, slot.key_name, slot.model, mode)
        logical_model = getattr(slot, 'logical_model', '') or slot.model
        public_provider_id = getattr(slot, 'routing_provider_id', '') or slot.provider_id or 'default'
        _facade.audit_log('audio_transcribe', model=logical_model,
                          provider_id=public_provider_id, mode=mode,
                          bytes=len(audio_bytes), mime=mime,
                          duration_s=(round(duration_s, 1) if duration_s is not None else None),
                          text_len=len(text), suspected_hallucination=suspected)
        return TranscriptionResult(text=text, model=logical_model,
                                   provider_id=public_provider_id, duration_s=duration_s)

    raise last_err or TranscriptionError('All transcription slots failed', status=502)
