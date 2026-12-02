"""lib/image_gen — Image generation facade backed by pure-Rust media_lang ops."""

from ._chat import _build_multiturn_contents, _generate_chat_completions
from ._errors import (
    _IMAGE_GEN_BASE_DEFAULT,
    _HttpError,
    _RateLimitError,
    _download_image,
)
from ._gemini import _generate_gemini
from ._generate import generate_image
from ._openai import _edit_openai, _generate_openai
from ._slots import (
    _api_base_from_slot,
    _friday_base_from_slot,
    _is_friday_provider,
    _is_openai_model,
    _pick_image_slot,
    _size_for_openai,
)

__all__ = ['generate_image']
