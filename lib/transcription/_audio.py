"""lib/transcription/_audio.py — audio format gating and WAV probes via Rust."""

from __future__ import annotations

import base64

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.transcription._config import (
    max_chars_per_second,
    silence_peak_floor,
    silence_rms_floor,
)

logger = get_logger(__name__)

_ALLOWED_AUDIO: dict[str, str] = {
    'webm': 'audio/webm', 'ogg': 'audio/ogg', 'oga': 'audio/ogg',
    'wav': 'audio/wav', 'mp3': 'audio/mpeg', 'mpga': 'audio/mpeg',
    'mpeg': 'audio/mpeg', 'm4a': 'audio/mp4', 'mp4': 'audio/mp4',
    'flac': 'audio/flac',
}

_MIME_TO_FORMAT: dict[str, str] = {
    'audio/webm': 'webm', 'audio/ogg': 'ogg', 'audio/wav': 'wav',
    'audio/mpeg': 'mp3', 'audio/mp4': 'm4a', 'audio/flac': 'flac',
}


def allowed_audio_upload(filename: str, content_type: str | None = None) -> str | None:
    return _tail_call('transcription.allowed_audio_upload', {'filename': filename or ''})


def _audio_format_token(mime: str) -> str:
    return _tail_call('transcription.audio_format_token', {'mime': mime or ''})


def _probe_duration_s(audio_bytes: bytes, mime: str) -> float | None:
    if not audio_bytes:
        return None
    return _tail_call('transcription.probe_duration_s', {
        'audio_b64': base64.b64encode(audio_bytes).decode('ascii'),
    })


def _probe_wav_level(audio_bytes: bytes, mime: str) -> tuple[float, float] | None:
    if not audio_bytes:
        return None
    res = _tail_call('transcription.probe_wav_level', {
        'audio_b64': base64.b64encode(audio_bytes).decode('ascii'),
    })
    return (float(res[0]), float(res[1])) if res is not None else None


def _is_silent_wav(audio_bytes: bytes, mime: str) -> bool:
    if not audio_bytes:
        return False
    return bool(_tail_call('transcription.is_silent_wav', {
        'audio_b64': base64.b64encode(audio_bytes).decode('ascii'),
        'rms_floor': silence_rms_floor(),
        'peak_floor': silence_peak_floor(),
    }))


def _suspect_hallucination(text: str, duration_s: float | None) -> bool:
    return bool(_tail_call('transcription.suspect_hallucination', {
        'text': text or '',
        'duration_s': duration_s,
        'max_cps': max_chars_per_second(),
    }))
