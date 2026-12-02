"""lib/paper/podcast_engine/_validate.py — podcast script quality gates (Rust-backed single path)."""

from __future__ import annotations

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)


def __getattr__(name: str):
    if name == 'MATH_SYMBOLS':
        raw = _rust_call('podcast_constants', {})
        val = frozenset(raw['MATH_SYMBOLS'])
        globals()['MATH_SYMBOLS'] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def check_latex_residue(text: str) -> list[str]:
    """Return an issue per distinct LaTeX construct found in ``text``."""
    return _rust_call('check_latex_residue', {'text': text or ''})


def check_unicode_math(text: str) -> list[str]:
    """Return an issue listing each raw math symbol found (must be verbalized)."""
    return _rust_call('check_unicode_math', {'text': text or ''})


def check_abbreviations(text: str, lang: str) -> list[str]:
    """Flag watchlist tokens that appear RAW in a zh script."""
    return _rust_call('check_abbreviations', {'text': text or '', 'lang': lang})


def extract_data_numbers(text: str) -> list[dict]:
    """Pull DATA-GRADE numbers out of prose (structural numerals exempt)."""
    return _rust_call('extract_data_numbers', {'text': text or ''})


def _number_traces(n: float, decimals: int, src: list[float]) -> bool:
    """Delegate single-number provenance trace to Rust."""
    text = f'{n:.{max(0, int(decimals))}f}%'
    source_text = ' '.join(str(x) for x in src)
    return not bool(_rust_call(
        'check_number_provenance',
        {'script_text': text, 'source_text': source_text, 'max_issues': 1},
    ))


def check_number_provenance(script_text: str, source_text: str,
                            *, max_issues: int = 10) -> list[str]:
    """Flag data numbers in the script that no source channel can prove."""
    if _number_traces is _ORIG_NUMBER_TRACES:
        return _rust_call(
            'check_number_provenance',
            {
                'script_text': script_text or '',
                'source_text': source_text or '',
                'max_issues': int(max_issues),
            },
        )
    # Test monkeypatch hook for negative-control verification of `_number_traces`.
    import re
    src_vals = sorted({
        float(m.group(1).replace(',', ''))
        for m in re.finditer(r'(\d+(?:,\d{3})*(?:\.\d+)?)', source_text or '')
    })[:150]
    if not src_vals:
        return []
    issues: list[str] = []
    seen_values: set[float] = set()
    for item in extract_data_numbers(script_text):
        n, dec = item['value'], item['decimals']
        if n in seen_values:
            continue
        seen_values.add(n)
        if not _number_traces(n, dec, src_vals):
            issues.append(
                f'数字 "{item["raw"]}" 在素材中找不到依据(含派生通道:差值/'
                f'相对变化/倍数)——上下文:"…{item["context"]}…"')
            if len(issues) >= max_issues:
                break
    return issues


def check_structure(script: dict, manifest_files: list[str], *,
                    mode: str | None = None) -> list[str]:
    """Enforce the listening skeleton + figure_ref whitelist."""
    payload = {
        'script': sanitize_json(script),
        'manifest_files': list(manifest_files or []),
    }
    if mode is not None:
        payload['mode'] = mode
    return _rust_call('check_structure', payload)


def estimate_seconds(text: str) -> float:
    """Estimate spoken duration for mixed zh/en text."""
    return float(_rust_call('estimate_seconds', {'text': text or ''}))


def check_duration(script: dict, mode: str, lang: str) -> list[str]:
    """Estimated total duration must land inside the mode's ±20% band."""
    return _rust_call(
        'check_duration',
        {'script': sanitize_json(script), 'mode': mode, 'lang': lang},
    )


_ORIG_NUMBER_TRACES = _number_traces
_ORIG_GATES = (
    check_latex_residue,
    check_unicode_math,
    check_abbreviations,
    check_number_provenance,
    check_structure,
    check_duration,
)


def validate_script(script: dict, *, mode: str, lang: str, source_text: str,
                    manifest_files: list[str]) -> list[str]:
    """Run every gate; return the aggregated issue list (empty = pass)."""
    gates_unpatched = (
        _number_traces is _ORIG_NUMBER_TRACES
        and (
            check_latex_residue,
            check_unicode_math,
            check_abbreviations,
            check_number_provenance,
            check_structure,
            check_duration,
        ) == _ORIG_GATES
    )
    if gates_unpatched:
        issues = _rust_call(
            'validate_script',
            {
                'script': sanitize_json(script),
                'mode': mode,
                'lang': lang,
                'source_text': source_text or '',
                'manifest_files': list(manifest_files or []),
            },
        )
    else:
        segs = (script or {}).get('segments') or []
        full_text = '\n'.join((s or {}).get('text') or '' for s in segs)
        issues = []
        issues += check_latex_residue(full_text)
        issues += check_unicode_math(full_text)
        issues += check_abbreviations(full_text, lang)
        issues += check_number_provenance(full_text, source_text)
        issues += check_structure(script, manifest_files, mode=mode)
        issues += check_duration(script, mode, lang)
    if issues:
        logger.info('[Paper:Podcast:Validate] %d issue(s): %s',
                    len(issues), ' | '.join(i[:60] for i in issues[:5]))
    return issues


__all__ = [
    'MATH_SYMBOLS',
    'check_latex_residue',
    'check_unicode_math',
    'check_abbreviations',
    'extract_data_numbers',
    'check_number_provenance',
    'check_structure',
    'estimate_seconds',
    'check_duration',
    'validate_script',
]
