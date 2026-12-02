"""lib/tts/_audio.py — WAV/MP3 stitching and duration helpers backed by Rust."""

from __future__ import annotations

import base64

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def wav_params(data: bytes) -> tuple[int, int, int, int]:
    ch, sw, rate, frames = _tail_call('tts.wav_params', {
        'audio_b64': base64.b64encode(data).decode('ascii'),
    })
    return int(ch), int(sw), int(rate), int(frames)


def wav_duration(data: bytes) -> float:
    return float(_tail_call('tts.wav_duration', {
        'audio_b64': base64.b64encode(data).decode('ascii'),
    }))


def silence_wav_bytes(duration_s: float, *, channels: int = 1,
                      sampwidth: int = 2, framerate: int = 24000) -> bytes:
    b64 = _tail_call('tts.silence_wav_bytes', {
        'duration_s': duration_s,
        'channels': channels,
        'sampwidth': sampwidth,
        'framerate': framerate,
    })
    return base64.b64decode(b64)


def concat_wavs(parts: list[bytes], *, pause_ms: list[int] | None = None) -> bytes:
    res = _tail_call('tts.concat_wavs', {
        'parts_b64': [base64.b64encode(p).decode('ascii') for p in parts if p],
        'pause_ms': pause_ms,
    })
    for warn in res.get('warnings') or ():
        logger.warning('[TTS:Audio] %s', warn)
    return base64.b64decode(res['audio_b64'])


def estimate_mp3_duration(data: bytes, *, bitrate_kbps: int = 128) -> float:
    return float(_tail_call('tts.estimate_mp3_duration', {
        'byte_len': len(data) if data else 0,
        'bitrate_kbps': bitrate_kbps,
    }))
