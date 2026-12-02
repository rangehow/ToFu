"""lib/tts — provider-agnostic text-to-speech (TTS) facade backed by Rust."""

from __future__ import annotations

from lib.log import get_logger  # noqa: F401

logger = get_logger(__name__)

__all__ = [
    'TTS_CAP',
    'TTSError',
    'SynthesizeResult',
    'SynthesisSession',
    'synthesize',
    'synthesis_session',
    'tts_available',
    'list_tts_models',
    'default_voice',
    'default_format',
    'default_speed',
    'max_input_chars',
    'sniff_container',
    'wav_params',
    'wav_duration',
    'silence_wav_bytes',
    'concat_wavs',
    'estimate_mp3_duration',
]

from lib.tts._config import (  # noqa: E402,F401
    TTS_CAP,
    default_format,
    default_speed,
    default_voice,
    list_tts_models,
    max_input_chars,
    tts_available,
    _load_tts_config,
    _tts_slots,
)
from lib.tts._synthesize import (  # noqa: E402,F401
    SynthesisSession,
    SynthesizeResult,
    TTSError,
    sniff_container,
    synthesize,
    synthesis_session,
    _post_speech,
    _sniff_mime,
)
from lib.tts._audio import (  # noqa: E402,F401
    concat_wavs,
    estimate_mp3_duration,
    silence_wav_bytes,
    wav_duration,
    wav_params,
)
