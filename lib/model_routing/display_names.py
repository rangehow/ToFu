"""Model display-name policy: human-readable names derived from the wire id.

Entry points: ``resolve_display_name``, ``is_derived_display_name``,
``canonical_display_name``, ``display_name_issues`` and
``wire_identity_conflicts``. ``docs/MODEL_REGISTRATION.md`` owns the rule;
this module is its executable form.

A Model's ``display_name`` is a presentation fact, never identity: the wire id
(``model_id`` / ``Deployment.wire_model_id``) stays exactly as the provider
spells it, and nothing here rewrites it. Publishing the wire id as the display
name is what produced the mixed registry the owner reported — ``DeepSeek V4
Flash`` beside ``deepseek-flash`` and ``gemini-4-carbon`` beside ``Gemini 4
Argon``.

Name sources, strongest first:

1. ``declared`` — a provider name authored in a provider template recipe
   (``display_name``/``name``). Reviewed provider text; only its separators and
   casing are normalized, its words are preserved.
2. ``pricing`` — the maintained price card's ``name`` for this wire, accepted
   only when it spells the same words as the wire id (case and separators
   folded). A price card may therefore respell ``qwen3.5-plus`` but never
   rename ``deepseek-flash`` to the rolling target it currently routes to, and
   never drop a ``preview``/dated suffix that distinguishes two Models.
3. ``wire`` — mechanical normalization of the wire id: separators become
   single spaces, brand words take their maintained casing, version markers
   become ``V4.1``, and every remaining word is capitalized.

No source invents a marketing name. Brand casing is orthography from spellings
already used by the price card and provider documentation, not a new name.
"""

from __future__ import annotations

import re

try:
    import tofu_model_routing as _native
except ImportError:  # source checkout / pure install: Python oracle below.
    _native = None

_SEPARATORS = re.compile(r'[\s_/\-]+')
# Word keys fold every separator the maintained catalog folds, dots included,
# so ``claude-opus-4-7`` and ``Claude Opus 4.7`` are one spelling.
_WORD_SEPARATORS = re.compile(r'[\s._/\-]+')
_VERSION = re.compile(r'^[vV](\d+(?:\.\d+)*)$')
_ALPHA_WITH_VERSION = re.compile(r'^([A-Za-z]+)(\d.*)$')

# Casing only: each spelling already appears in the maintained price card,
# provider templates or provider documentation. Never add a word here that the
# wire id does not already carry; that would be a marketing name.
_BRAND_CASING = {
    'claude': 'Claude',
    'codex': 'Codex',
    'deepseek': 'DeepSeek',
    'gemini': 'Gemini',
    'glm': 'GLM',
    'gpt': 'GPT',
    'grok': 'Grok',
    'hunyuan': 'Hunyuan',
    'kimi': 'Kimi',
    'longcat': 'LongCat',
    'lyria': 'Lyria',
    'minimax': 'MiniMax',
    'mimo': 'MiMo',
    'mistral': 'Mistral',
    'muse': 'Muse',
    'openai': 'OpenAI',
    'qwen': 'Qwen',
    'tts': 'TTS',
    'veo': 'Veo',
}
# A brand this long is written as a separate word from its version
# (`qwen4-max` → `Qwen 4 Max`). Short version letters (`M2.5`) and unknown
# prefixes (`Hy3`) keep the provider's fused spelling.
_SPLIT_BRAND_VERSION_MIN = 3

_price_names_by_spelling: dict[str, str] | None = None


def _spelling_key(value: str) -> str:
    """Case/separator-insensitive word key (same rule as model_defaults)."""
    return _WORD_SEPARATORS.sub('', value.casefold())


def _price_names() -> dict[str, str]:
    """Maintained price-card names indexed by spelling key, built once."""
    global _price_names_by_spelling
    if _price_names_by_spelling is None:
        from lib.pricing import MODEL_PRICING
        index: dict[str, str] = {}
        for wire_id, row in MODEL_PRICING.items():
            name = row.get('name') if isinstance(row, dict) else None
            if isinstance(name, str) and name.strip():
                index.setdefault(_spelling_key(str(wire_id)), name)
        _price_names_by_spelling = index
    return _price_names_by_spelling


def price_card_name(model_id: str) -> str | None:
    """The maintained price-card name for this wire, if any."""
    return _price_names().get(_spelling_key(model_id))


def _canonical_token(token: str) -> str:
    version = _VERSION.match(token)
    if version:
        return 'V' + version.group(1)
    if token.isdigit():
        return token
    brand = _ALPHA_WITH_VERSION.match(token)
    if brand:
        word, rest = brand.group(1), brand.group(2)
        casing = _BRAND_CASING.get(word.casefold())
        if casing and len(word) >= _SPLIT_BRAND_VERSION_MIN and rest[:1].isdigit():
            return f'{casing} {rest}'
        if casing:
            return casing + rest
        return word[:1].upper() + word[1:] + rest
    return _BRAND_CASING.get(token.casefold(), token[:1].upper() + token[1:])


def _join_trailing_version(tokens: list[str]) -> list[str]:
    """Fold a dashed version tail (``claude-fable-5-1``) into ``5.1``.

    Only a trailing run of two or more short numeric parts is a version; a
    lone ``1017``/``001`` stays a checkpoint or generation token.
    """
    split = len(tokens)
    while (split and tokens[split - 1].isdigit()
           and len(tokens[split - 1]) <= 3):
        split -= 1
    parts = tokens[split:]
    if len(parts) < 2 or split == 0:
        return tokens
    return tokens[:split] + ['.'.join(parts)]


def _python_canonical_display_name(value: object) -> str:
    """The one spelling of *value* this policy publishes (idempotent)."""
    if not isinstance(value, str):
        return ''
    text = _SEPARATORS.sub(' ', value.strip())
    tokens = _join_trailing_version(
        [_canonical_token(token) for token in text.split()])
    return ' '.join(tokens)


def _is_placeholder(name: object, model_id: str) -> bool:
    """Whether *name* carries no naming decision beyond the wire id."""
    if not isinstance(name, str) or not name.strip():
        return True
    return _spelling_key(name) == _spelling_key(model_id)


def _python_resolve_display_name(model_id: str, declared: object = None) -> str:
    """The display name to publish for *model_id* (never a bare wire id)."""
    if not _is_placeholder(declared, model_id):
        return canonical_display_name(declared)
    name = price_card_name(model_id)
    if name is not None and _spelling_key(name) == _spelling_key(model_id):
        return canonical_display_name(name)
    return canonical_display_name(model_id)


def _python_is_derived_display_name(name: object, model_id: str) -> bool:
    """Whether a stored name is catalog-derived, so a repair may replace it.

    A name equal to the wire id, to a respelling of it, or to this wire's
    maintained price-card name was never an owner choice; any other name is an
    owner or provider edit and wins.
    """
    if _is_placeholder(name, model_id):
        return True
    price = price_card_name(model_id)
    return bool(price) and _spelling_key(str(name)) == _spelling_key(price)


def _python_display_name_issues(name: object, model_id: str) -> list[str]:
    """Violations of the published display-name rule [] when conforming."""
    issues: list[str] = []
    if not isinstance(name, str) or not name.strip():
        return ['display_name.empty']
    if name == model_id:
        issues.append('display_name.is_bare_wire_id')
    if '-' in name or '_' in name:
        issues.append('display_name.separator')
    if canonical_display_name(name) != name:
        issues.append('display_name.not_canonical')
    return issues


def _model_name_source(model_id: str, display_name: object,
                       declared: object = None) -> str:
    if not _is_placeholder(declared, model_id):
        return 'declared'
    price = price_card_name(model_id)
    if (price is not None and _spelling_key(price) == _spelling_key(model_id)
            and isinstance(display_name, str)
            and _spelling_key(display_name) == _spelling_key(price)):
        return 'pricing'
    return 'wire'


def audit_models(models, prices=None) -> list[dict]:
    """One audit row per Model: resolved name, source, price, violations.

    ``prices`` maps a wire id to a maintained price row; it defaults to the
    ``MODEL_PRICING`` table. The audit never mutates its input.
    """
    if prices is None:
        from lib.pricing import MODEL_PRICING
        prices = MODEL_PRICING
    rows = []
    for model in models:
        model_id = str(model['model_id'])
        current = model.get('display_name')
        resolved = resolve_display_name(model_id, current)
        price = prices.get(model_id) or {}
        rows.append({
            'creator_id': model['creator_id'],
            'model_id': model_id,
            'display_name': current,
            'resolved_display_name': resolved,
            'name_source': _model_name_source(model_id, resolved, current),
            'input_price': price.get('input'),
            'output_price': price.get('output'),
            'issues': display_name_issues(current, model_id),
        })
    return rows


def duplicate_display_names(models) -> list[dict]:
    """Distinct Models of one Creator sharing a display name.

    Two creators may legitimately name the same model; one creator's catalog
    listing the same name twice is ambiguous in every picker.
    """
    seen: dict[tuple[str, str], list[str]] = {}
    for model in models:
        key = (model['creator_id'], str(model.get('display_name') or '').casefold())
        seen.setdefault(key, []).append(str(model['model_id']))
    return [
        {'creator_id': creator_id, 'display_name': name, 'model_ids': sorted(ids)}
        for (creator_id, name), ids in seen.items()
        if name and len(set(ids)) > 1
    ]


def wire_identity_conflicts(document: dict) -> list[dict]:
    """One provider-scoped wire bound to more than one Model identity.

    ``Route`` computes one Model per provider-scoped wire; two Models behind a
    wire mean the registry cannot say which one a request reaches. Identity
    merging is a registration decision, never a display-name repair.
    """
    offerings = {row['offering_id']: row for row in document.get('offerings', [])}
    bound: dict[tuple[str, str], set[str]] = {}
    for deployment in document.get('deployments', []):
        offering = offerings.get(deployment['offering_id'])
        ref = (offering or {}).get('model')
        if not ref:
            continue
        key = (deployment.get('provider_access_id') or offering.get('provider_access_id') or '',
               str(deployment.get('wire_model_id') or ''))
        bound.setdefault(key, set()).add(f"{ref['creator_id']}/{ref['model_id']}")
    return [
        {'provider_access_id': access_id, 'wire_model_id': wire,
         'model_refs': sorted(refs)}
        for (access_id, wire), refs in bound.items()
        if wire and len(refs) > 1
    ]


def _ascii_text(value: object) -> bool:
    return value is None or (isinstance(value, str) and value.isascii())


def canonical_display_name(value: object) -> str:
    if _native is not None and isinstance(value, str) and value.isascii():
        return _native.canonical_display_name(value)
    return _python_canonical_display_name(value)


def resolve_display_name(model_id: str, declared: object = None) -> str:
    if (_native is not None and isinstance(model_id, str) and model_id.isascii()
            and _ascii_text(declared)):
        price = price_card_name(model_id)
        if _ascii_text(price):
            return _native.resolve_display_name(model_id, declared, price)
    return _python_resolve_display_name(model_id, declared)


def is_derived_display_name(name: object, model_id: str) -> bool:
    if (_native is not None and isinstance(name, str) and name.isascii()
            and isinstance(model_id, str) and model_id.isascii()):
        price = price_card_name(model_id)
        if _ascii_text(price):
            return _native.is_derived_display_name(name, model_id, price)
    return _python_is_derived_display_name(name, model_id)


def display_name_issues(name: object, model_id: str) -> list[str]:
    if (_native is not None and isinstance(name, str) and name.isascii()
            and isinstance(model_id, str) and model_id.isascii()):
        return list(_native.display_name_issues(name, model_id))
    return _python_display_name_issues(name, model_id)


__all__ = [
    'audit_models', 'canonical_display_name', 'display_name_issues',
    'duplicate_display_names', 'is_derived_display_name', 'price_card_name',
    'resolve_display_name', 'wire_identity_conflicts',
]
