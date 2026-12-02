"""lib/transcription — provider-agnostic speech-to-text (STT / ASR) facade."""

from __future__ import annotations

from lib.log import audit_log, get_logger  # noqa: F401

logger = get_logger(__name__)

__all__ = [
    'TRANSCRIPTION_CAP',
    'AUDIO_CHAT_CAP',
    'TRANSCRIPTION_CAPS',
    'TranscriptionError',
    'TranscriptionResult',
    'transcription_available',
    'list_transcription_models',
    'transcribe',
    'allowed_audio_upload',
    'audio_byte_cap',
    'inline_audio_byte_cap',
    'silence_rms_floor',
    'silence_peak_floor',
    'max_chars_per_second',
    'correction_enabled',
    'maybe_correct',
    'normalize_zh_variant',
    'zh_variant_target',
]

from lib.transcription._config import (  # noqa: E402,F401
    AUDIO_CHAT_CAP,
    TRANSCRIPTION_CAP,
    TRANSCRIPTION_CAPS,
    audio_byte_cap,
    correction_enabled,
    inline_audio_byte_cap,
    list_transcription_models,
    max_audio_duration_s,
    max_chars_per_second,
    silence_peak_floor,
    silence_rms_floor,
    transcription_available,
    _slot_audio_mode,
    _transcription_slots,
)
from lib.transcription._audio import (  # noqa: E402,F401
    allowed_audio_upload,
    _ALLOWED_AUDIO,
    _MIME_TO_FORMAT,
    _audio_format_token,
    _is_silent_wav,
    _probe_duration_s,
    _probe_wav_level,
    _suspect_hallucination,
)
from lib.transcription._transcribe import (  # noqa: E402,F401
    TranscriptionError,
    TranscriptionResult,
    transcribe,
    _AUDIO_CHAT_INSTRUCTION,
    _post_to_provider,
    _transcribe_via_chat,
)
from lib.transcription._correct import maybe_correct  # noqa: E402,F401
from lib.transcription._zh import (  # noqa: E402,F401
    normalize_zh_variant,
    zh_variant_target,
)
