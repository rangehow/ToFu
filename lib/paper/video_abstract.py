"""lib/paper/video_abstract.py — Paper → narrated video abstract (P3).

The motion-video pipeline's paper entry point, sibling to the podcast
chain (report → spoken script → TTS audio): here the report becomes a
short narrated MG video (report → scene beats → motion engine).

Flow:

  1. ``has_report`` gate (same report-first UX as the podcast start route);
  2. source text via the podcast chain's ``load_source_text`` (report in
     the requested language → other language → translation → parsed text);
  3. :func:`build_abstract_scenes` — beats carrying THREE separate fields
     (see below), each one sized to fit both its frame and its time slot;
  4. the scenes drive the motion engine in scenes-only mode (no SRT —
     loose alignment lets TTS narration stretch each beat to fit);
  5. progress/results ride the motion runtime (poll/file endpoints).

**The three-field scene contract** (owner 2026-07-27). The original
implementation put one paragraph of report prose into ``text`` and let it
serve as narration, on-screen headline AND subtitle at once. That is what
produced 1898-char headlines at 46px on a 1440px frame. A beat now carries:

  * ``text``      — SPOKEN narration (TTS + sidecar SRT), budgeted so it is
                    utterable inside the scene's own duration;
  * ``on_screen`` — the ON-FRAME caption, bounded by the template's measured
                    :func:`~lib.motion_video._template.on_screen_capacity`;
  * ``visual``    — ART DIRECTION for the per-scene author. Untouched
                    semantics: it is NOT drawn as the headline.

**Beats are written, not sliced.** The default path rewrites the report with
an LLM through the SAME script stage the topic recipe uses
(:func:`lib.motion_video._recipe.script_stage_for_source`), so there is one
implementation of "prose → spoken beats" in the tree. Slicing prose on a
character budget is kept ONLY as the zero-LLM fallback
(:func:`slice_abstract_beats`) for when no model is reachable, and its output
must satisfy the same budget as the LLM path.

**No silent clamping.** When a beat's text does not fit its slot the builder
RE-CUTS (splits the beat, or trims the caption) — it never parks the scene on
``_MAX_SCENE_S`` and calls it done. A duration sitting exactly on the ceiling
is a swallowed error, and :func:`lib.motion_video.check_scene_budget` fails
the storyboard for it.
"""

from __future__ import annotations

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

__all__ = ['build_abstract_scenes', 'slice_abstract_beats',
           'start_video_abstract']

_CHARS_PER_SECOND = 4.2
_MIN_SCENE_S = 3.0
_MAX_SCENE_S = 15.0
_DEFAULT_MAX_SCENES = 8
_BEAT_CHAR_BUDGET = int((_MAX_SCENE_S - 1.0) * _CHARS_PER_SECOND)
_OVERRUN_TOLERANCE = min(
    1.15, (_MAX_SCENE_S - 0.5) * _CHARS_PER_SECOND / _BEAT_CHAR_BUDGET)
_CAPTION_MAX_SHARE = 0.75


def _clean_markdown(text: str) -> str:
    """Strip markdown structure, keeping readable prose."""
    return _rust_call('video_clean_markdown', {'text': text or ''})


def _sentences(text: str) -> list[str]:
    return _rust_call('video_sentences', {'text': text or ''})


def _hard_split(sent: str, budget: int) -> tuple[str, str]:
    """Cut ``sent`` at or before ``budget``, preferring a token boundary."""
    head, rest = _rust_call(
        'video_hard_split',
        {'sent': sent, 'budget': int(budget)},
    )
    return head, rest


def _split_to_budget(spoken: str, budget: int) -> list[str]:
    """Split one over-long beat into pieces that each fit ``budget`` chars."""
    return _rust_call(
        'video_split_to_budget',
        {'spoken': spoken, 'budget': int(budget)},
    )


def _salient_terms(text: str) -> dict:
    """Character-bigram frequencies over the WHOLE document."""
    return _rust_call('video_salient_terms', {'text': text or ''})


def _split_balanced(spoken: str, budget: int) -> list[str]:
    """Split an over-long beat into NEARLY EQUAL pieces, never a runt tail."""
    return _rust_call(
        'video_split_balanced',
        {'spoken': spoken, 'budget': int(budget)},
    )


def _compress(spoken: str, capacity: int, terms: dict,
              *, index: int = 0, total: int = 0, lang: str = 'zh') -> str:
    """The on-frame caption for a beat WITHOUT a model to write one."""
    return _rust_call(
        'video_compress_caption',
        {'index': int(index), 'total': int(total), 'lang': lang},
    )


def _timeline(beats: list[dict], *, chars_per_second: float,
              min_scene_s: float, max_scene_s: float) -> list[dict]:
    """Lay budgeted beats onto a contiguous timeline from 0.0."""
    return _rust_call(
        'video_timeline',
        {
            'beats': sanitize_json(list(beats)),
            'chars_per_second': float(chars_per_second),
            'min_scene_s': float(min_scene_s),
            'max_scene_s': float(max_scene_s),
        },
    )


def slice_abstract_beats(source_text: str, *,
                         max_scenes: int = _DEFAULT_MAX_SCENES,
                         capacity: int = 0,
                         lang: str = 'zh') -> list[dict]:
    """Zero-LLM fallback: one extractive beat per document SEGMENT."""
    return _rust_call(
        'slice_abstract_beats',
        {
            'source_text': source_text or '',
            'max_scenes': max(1, int(max_scenes)),
            'lang': lang,
        },
    )


def _llm_beats(source_text: str, *, lang: str, max_scenes: int,
               capacity: int, model: str | None = None) -> list[dict]:
    """Rewrite the report into spoken beats + captions via the script stage.

    Reuses :func:`lib.motion_video._recipe.script_stage_for_source` so the
    tree has ONE implementation of "prose → spoken beats + on-screen captions
    + art direction". Returns [] when the model is unreachable or its output
    fails the shape check, letting the caller fall back to slicing.
    """
    from lib.llm.llm_errors import AbortedError
    try:
        from lib.motion_video._recipe import script_stage_for_source
        beats = script_stage_for_source(
            source_text, lang=lang, max_scenes=max_scenes,
            char_budget=_BEAT_CHAR_BUDGET, caption_capacity=capacity,
            model=model)
    except AbortedError:
        raise
    except Exception as e:
        logger.warning('[Paper:Video] LLM beat rewrite failed (%s) — falling '
                       'back to zero-LLM slicing', e)
        return []
    return beats or []


def build_abstract_scenes(source_text: str, *,
                          max_scenes: int = _DEFAULT_MAX_SCENES,
                          min_scene_s: float = _MIN_SCENE_S,
                          max_scene_s: float = _MAX_SCENE_S,
                          chars_per_second: float = _CHARS_PER_SECOND,
                          lang: str = 'zh',
                          use_llm: bool = True,
                          model: str | None = None) -> list[dict]:
    """Build a budget-satisfying storyboard from a paper report.

    Beats are written by the shared script stage when a model is reachable and
    sliced deterministically otherwise; either way every beat is bounded to
    what it can SAY in its slot and what its caption can SHOW on the frame,
    then laid out contiguously from 0.0.

    Returns motion-engine scene dicts with ``text`` / ``on_screen`` /
    ``visual``, valid against both :func:`lib.motion_video.check_storyboard`
    and :func:`lib.motion_video.check_scene_budget`.
    """
    from lib.motion_video._template import CAPTION_FONT_PX, on_screen_capacity

    capacity = on_screen_capacity(font_px=CAPTION_FONT_PX)
    beats: list[dict] = []
    if use_llm:
        beats = _llm_beats(source_text, lang=lang, max_scenes=max_scenes,
                           capacity=capacity, model=model)
    if not beats:
        beats = slice_abstract_beats(source_text, max_scenes=max_scenes,
                                     capacity=capacity, lang=lang)
    if not beats:
        return []

    scenes = _rust_call(
        'bound_and_timeline_abstract_beats',
        {
            'beats': sanitize_json(beats),
            'max_scenes': int(max_scenes),
            'capacity': int(capacity),
            'chars_per_second': float(chars_per_second),
            'min_scene_s': float(min_scene_s),
            'max_scene_s': float(max_scene_s),
            'lang': lang,
        },
    )
    if not scenes:
        return []
    logger.info('[Paper:Video] abstract scenes: %d beat(s), %.1fs total '
                '(source=%s)', len(scenes), scenes[-1]['end'] if scenes else 0,
                'llm' if use_llm and beats else 'sliced')
    return scenes


def start_video_abstract(paper_hash: str, *, lang: str = 'zh',
                         voice: str = '', speed=None,
                         alignment: str = 'loose', narration: bool = True,
                         burn_in: bool = False, quality: str = 'standard',
                         parallel: int = 2, max_scenes: int = _DEFAULT_MAX_SCENES,
                         scene_author: bool | None = None,
                         model: str | None = None,
                         user_id: int,
                         force: bool = False) -> dict:
    """Start a motion-engine task rendering this paper's video abstract.

    Dedup (§2.1 of docs/modules/ingest_media.md): a second call with the
    same (paper_hash, lang, voice, narration, burn_in, quality) joins the
    in-flight task instead of starting a parallel render — same contract
    as the motion main route. ``force=True`` (the frontend's Regenerate
    button) explicitly supersedes the live index. Podcast force only bypasses
    completed cache.

    Returns ``{'ok', 'task_id', 'scenes', 'source_kind'}`` (plus
    ``deduped: True`` on a join) or
    ``{'ok': False, 'reason': 'report_required'|'empty_source'|'budget_failed'}``.
    """
    from lib import motion_video as mv
    from lib.motion_video.runtime import _motion_index_get
    from lib.motion_video.service import start_motion_video
    from lib.paper.podcast_engine.worker import load_source_text, has_report

    if not has_report(paper_hash, user_id=user_id):
        return {'ok': False, 'reason': 'report_required'}

    # The model is part of the dedup identity: joining an in-flight render
    # made with a DIFFERENT model would silently serve the wrong film — the
    # cache-key-skew family (same class as the podcast cache row).
    dedup_key = ('paper', paper_hash, lang, voice, bool(narration),
                 bool(burn_in), quality, scene_author, model or '')
    if not force:
        existing = _motion_index_get((user_id, *dedup_key))
        if existing:
            logger.info('[Paper:Video] dedup join: %s (paper=%s)',
                        existing, paper_hash[:8])
            return {'ok': True, 'task_id': existing, 'deduped': True,
                    'scenes': 0, 'source_kind': 'joined'}

    text, kind = load_source_text(paper_hash, lang, user_id=user_id)
    if not text.strip():
        return {'ok': False, 'reason': 'empty_source'}
    scenes = build_abstract_scenes(text, max_scenes=max_scenes, lang=lang,
                                   model=model)
    if not scenes:
        return {'ok': False, 'reason': 'empty_source'}

    # Fail BEFORE spending a render: the engine would otherwise compose and
    # burn ~35s/scene on a storyboard we already know cannot read.
    budget_errors = mv.check_scene_budget(scenes, width=1080, height=1440,
                                          max_scene_s=_MAX_SCENE_S,
                                          narration=narration)
    if budget_errors:
        logger.error('[Paper:Video] storyboard failed the scene budget for '
                     'paper=%s: %s', paper_hash[:8], '; '.join(budget_errors[:3]))
        return {'ok': False, 'reason': 'budget_failed',
                'errors': budget_errors[:6]}

    task_id, joined = start_motion_video(
        user_id=user_id, dedup_key=dedup_key, force=force, scenes=scenes,
        voice=voice, speed=speed, alignment=alignment, narration=narration,
        quality=quality, parallel=parallel, burn_in=burn_in, burn_in_fontsdir='',
        paper_hash=paper_hash, model=model or '',
        scene_author=bool(scene_author) if scene_author is not None else None)
    if joined:
        return {'ok': True, 'task_id': task_id, 'deduped': True,
                'scenes': 0, 'source_kind': 'joined'}
    logger.info('[Paper:Video] abstract started: %s (paper=%s scenes=%d '
                'narration=%s)', task_id, paper_hash[:8], len(scenes),
                narration)
    return {'ok': True, 'task_id': task_id, 'scenes': len(scenes),
            'source_kind': kind}
