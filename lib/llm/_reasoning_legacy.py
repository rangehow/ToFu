"""Name-based compatibility boundary for unconfigured direct library callers (Rust-backed)."""
from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.model_info import (
    gemini_reasoning_effort,
    glm_line_version,
    glm_reasoning_effort,
    gpt_reasoning_effort,
    grok_reasoning_effort,
    is_claude,
    is_claude_opus_47,
    is_doubao,
    is_ernie,
    is_gemini,
    is_glm,
    is_gpt5,
    is_grok,
    is_kimi,
    is_kimi_k27_code,
    is_kimi_k3,
    is_longcat,
    is_minimax,
    is_muse_spark,
    is_qwen,
    kimi_k3_reasoning_effort,
    muse_spark_reasoning_effort,
)

logger = get_logger(__name__)


def apply_legacy(body, model, thinking_format, thinking_enabled, temperature, _effort):
    clean_messages = body.get("messages", [])
    _tf = thinking_format or ''
    if _tf:
        from lib.llm_dispatch.provider_registry import get_dialect
        _plugin_dialect = get_dialect(_tf)
        if _plugin_dialect is not None:
            try:
                _plugin_dialect.apply_build(
                    body, thinking_enabled=thinking_enabled,
                    temperature=temperature, model=model, effort=_effort)
            except Exception as e:
                raise ValueError('reasoning plugin failed') from e
            _prune_family_params(body, model)
            return

    gv = glm_line_version(model)
    _is_gemini = is_gemini(model)
    _is_glm = is_glm(model)
    _is_kimi = is_kimi(model)
    _is_kimi_k3 = is_kimi_k3(model)
    _is_muse_spark = is_muse_spark(model)
    _is_grok = is_grok(model)
    _is_gpt5 = is_gpt5(model)
    facts = {
        "glm_line_version": list(gv) if gv is not None else None,
        "is_grok": bool(_is_grok),
        "is_gemini": bool(_is_gemini),
        "is_longcat": bool(is_longcat(model)),
        "is_qwen": bool(is_qwen(model)),
        "is_ernie": bool(is_ernie(model)),
        "is_doubao": bool(is_doubao(model)),
        "is_glm": bool(_is_glm),
        "is_kimi": bool(_is_kimi),
        "is_kimi_k3": bool(_is_kimi_k3),
        "is_kimi_k27_code": bool(is_kimi_k27_code(model)),
        "is_minimax": bool(is_minimax(model)),
        "is_muse_spark": bool(_is_muse_spark),
        "is_gpt5": bool(_is_gpt5),
        "is_claude": bool(is_claude(model)),
        "is_claude_opus_47": bool(is_claude_opus_47(model)),
        "gemini_effort": (gemini_reasoning_effort(_effort, thinking_enabled)
                          if (_tf == 'reasoning_effort' or _is_gemini) else None),
        "glm_effort": (glm_reasoning_effort(_effort, thinking_enabled, model)
                       if (_is_glm and gv is not None and gv >= (5, 2)) else None),
        "kimi_k3_effort": (kimi_k3_reasoning_effort(_effort, thinking_enabled)
                           if _is_kimi_k3 else None),
        "muse_spark_effort": (muse_spark_reasoning_effort(_effort, thinking_enabled)
                              if _is_muse_spark else None),
        "grok_effort": (grok_reasoning_effort(_effort, thinking_enabled)
                        if _is_grok else None),
        "gpt_effort": (gpt_reasoning_effort(_effort, thinking_enabled, model)
                       if _is_gpt5 else None),
        "has_assistant_reasoning_content": any(
            m.get('reasoning_content')
            for m in clean_messages
            if isinstance(m, dict) and m.get('role') == 'assistant'
        ),
    }
    res = _rust_call("reasoning_apply_legacy", {
        "model": model or '',
        "thinking_format": _tf,
        "thinking_enabled": bool(thinking_enabled),
        "temperature": temperature,
        "effort": _effort,
        "existing_chat_template_kwargs": (
            body.get('chat_template_kwargs')
            if isinstance(body.get('chat_template_kwargs'), dict) else None
        ),
        "facts": facts,
    })
    for msg in res["log_infos"]:
        logger.info('%s', msg)
    for key in res["pop"]:
        body.pop(key, None)
    for key, value in res["set"].items():
        body[key] = value


def _prune_family_params(body, model):
    if is_kimi_k3(model) or is_gpt5(model) or is_gemini(model) or is_muse_spark(model):
        body.pop('temperature', None)
    if is_claude_opus_47(model):
        for key in ("temperature", "top_p", "top_k"):
            body.pop(key, None)
    if is_grok(model):
        for key in ("presence_penalty", "frequency_penalty", "stop"):
            body.pop(key, None)
