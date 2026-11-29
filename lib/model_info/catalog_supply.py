"""lib/model_info/catalog_supply.py — which provider-catalog rows are usable supply.

A provider's OpenAI-compatible ``/models`` listing is not a chat roster. One
listing can mix several API faces (chat completions, embeddings, decision
endpoints), free-tier entries that the vendor only serves inside its own
client, and paid plan models. Treating every row as an Offering created
models that could not be called and made provider counts disagree.

Discovery preserves the provider's own declarations on each row; this module
turns them into one verdict. It reads only facts the provider published —
``type``, the ``api`` face map and the plan usage map — and never guesses a
missing fact:

* a declared non-chat type is not chat supply;
* a row whose declared faces are all recognized non-chat faces is not supply
  for a chat connection; unknown face names fail open;
* an explicitly empty plan allowance (``included_in_plans: []``) is a
  free-tier row the provider does not include in any paid plan, which the
  subscription templates document as unavailable to external harnesses.

Rows without these declarations stay eligible, so ordinary relays and local
engines are unaffected. That fail-open is wrong when a *subscription plan's*
listing would create supply on its own: there an undeclared row is unknown,
not chat. :func:`declares_chat_supply` is the positive-evidence verdict used
for that decision, so a plan listing can never promote a video, image, audio,
decision or free-tier row into chat supply by staying silent.
"""

from __future__ import annotations

from typing import Any, Iterable

# Faces that can carry an OpenAI-compatible chat request.
CHAT_FACES = frozenset({
    'chat-completions', 'chat_completions', 'chat.completions',
    'completions', 'responses', 'messages',
})
# Faces that unmistakably cannot. A mixture with any other face fails open.
NON_CHAT_FACES = frozenset({
    'systemone', 'embeddings', 'embedding', 'images', 'image-generations',
    'images-generations', 'image_generation', 'audio', 'speech',
    'transcriptions', 'rerank', 'reranking', 'moderations',
})
NON_CHAT_TYPES = frozenset({
    'embedding', 'embeddings', 'rerank', 'reranking', 'decision',
    'image', 'image_generation', 'video', 'audio', 'transcription', 'tts',
})


def _declared_type(row: dict) -> str:
    value = row.get('declared_type')
    return value.strip().lower() if isinstance(value, str) else ''


def _faces(row: dict) -> list[str]:
    value = row.get('api_faces')
    if not isinstance(value, list):
        return []
    return [face.strip().lower() for face in value if isinstance(face, str) and face.strip()]


def row_is_chat_supply(row: Any) -> bool:
    """True when one discovered catalog row may serve chat on its access."""
    if not isinstance(row, dict):
        return False
    model_id = row.get('model_id')
    if not isinstance(model_id, str) or not model_id.strip():
        return False
    if _declared_type(row) in NON_CHAT_TYPES:
        return False
    faces = set(_faces(row))
    if faces and not (faces & CHAT_FACES) and faces <= NON_CHAT_FACES:
        return False
    plans = row.get('included_in_plans')
    if isinstance(plans, list) and not plans:
        return False
    return True


def eligible_catalog_rows(rows: Iterable[Any]) -> list[dict]:
    """The chat-usable subset of one provider listing, order preserved."""
    return [row for row in rows if row_is_chat_supply(row)]


def declares_chat_supply(row: Any) -> bool:
    """True when one catalog row POSITIVELY declares itself as chat supply.

    Positive evidence is a non-chat-excluded declared ``type``, a declared
    chat ``api`` face, or a non-empty paid-plan allowance. Capabilities that
    discovery inferred from the id are not a declaration: a plan listing that
    describes nothing (2026-11-25 audit: bailian's rows carry no ``type``,
    ``api`` or plan usage at all) leaves every row unknown, and unknown is not
    a reason to manufacture chat supply. Membership an authored plan template
    already documents does not need this verdict; only a row the listing
    alone would introduce does.
    """
    if not row_is_chat_supply(row):
        return False
    if _declared_type(row):
        return True
    if set(_faces(row)) & CHAT_FACES:
        return True
    plans = row.get('included_in_plans')
    return isinstance(plans, list) and bool(plans)


__all__ = ['CHAT_FACES', 'NON_CHAT_FACES', 'NON_CHAT_TYPES',
           'declares_chat_supply', 'eligible_catalog_rows', 'row_is_chat_supply']