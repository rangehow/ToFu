"""lib/pdf_parser/_common.py — Shared constants and lazy PyMuPDF/Docling probes."""

import importlib
import importlib.util as _ilu
import os
import threading

from lib.log import get_logger

logger = get_logger(__name__)


def _allowed_cpu_count() -> int:
    try:
        return max(1, len(os.sched_getaffinity(0)))  # type: ignore[attr-defined]
    except (AttributeError, OSError):
        return max(1, os.cpu_count() or 1)


_thread_hint = os.environ.get('TOFU_DOCLING_THREADS', '').strip() or str(_allowed_cpu_count())
for _var in ('OMP_NUM_THREADS', 'ORT_NUM_THREADS', 'MKL_NUM_THREADS', 'OPENBLAS_NUM_THREADS'):
    os.environ.setdefault(_var, _thread_hint)

from runtime_guards import install_pymupdf_classic_policy
install_pymupdf_classic_policy()

__all__ = [
    'HAS_PYMUPDF4LLM', 'HAS_PYMUPDF', 'HAS_DOCLING', 'PYMUPDF_LOCK',
    'PYMUPDF4LLM_UNAVAILABLE_REASON', 'current_parser_version', 'expected_parser_version',
    'import_preserving_quad_corrections', 'pymupdf4llm_available', 'pymupdf4llm_module',
    'pymupdf4llm_status',
]

PYMUPDF_LOCK = threading.Lock()

try:
    import pymupdf
    HAS_PYMUPDF = True
    pymupdf.TOOLS.mupdf_display_errors(False)
    pymupdf.TOOLS.mupdf_display_warnings(False)
except ImportError:
    try:
        import fitz as pymupdf
        HAS_PYMUPDF = True
        pymupdf.TOOLS.mupdf_display_errors(False)
        pymupdf.TOOLS.mupdf_display_warnings(False)
    except ImportError as e:
        pymupdf = None  # type: ignore[assignment]
        HAS_PYMUPDF = False
        logger.warning('[PDF] pymupdf/fitz not installed — PDF parsing disabled: %s', e)


def _diagnose_pymupdf4llm_failure(exc: ImportError, installed: bool) -> str:
    return f'version/ABI mismatch: {exc}' if installed else f'not installed: {exc}'


def _pymupdf4llm_installed() -> bool:
    try:
        return _ilu.find_spec('pymupdf4llm') is not None
    except (ImportError, ValueError):
        return False


HAS_PYMUPDF4LLM = _pymupdf4llm_installed()
PYMUPDF4LLM_UNAVAILABLE_REASON = '' if HAS_PYMUPDF4LLM else 'not installed: no module spec for pymupdf4llm'
_pymupdf4llm_module = None
_pymupdf4llm_resolved = False
_PYMUPDF4LLM_IMPORT_LOCK = threading.RLock()


def import_preserving_quad_corrections(module_name: str):
    with _PYMUPDF4LLM_IMPORT_LOCK:
        if not HAS_PYMUPDF or not hasattr(pymupdf.TOOLS, 'unset_quad_corrections'):
            return importlib.import_module(module_name)
        previous = pymupdf.TOOLS.unset_quad_corrections()
        try:
            return importlib.import_module(module_name)
        finally:
            pymupdf.TOOLS.unset_quad_corrections(previous)


def pymupdf4llm_module():
    global HAS_PYMUPDF4LLM, PYMUPDF4LLM_UNAVAILABLE_REASON, _pymupdf4llm_module, _pymupdf4llm_resolved
    if _pymupdf4llm_resolved:
        return _pymupdf4llm_module
    with _PYMUPDF4LLM_IMPORT_LOCK:
        if _pymupdf4llm_resolved:
            return _pymupdf4llm_module
        try:
            module = import_preserving_quad_corrections('pymupdf4llm')
            HAS_PYMUPDF4LLM, PYMUPDF4LLM_UNAVAILABLE_REASON = True, ''
        except ImportError as e:
            module, HAS_PYMUPDF4LLM = None, False
            PYMUPDF4LLM_UNAVAILABLE_REASON = _diagnose_pymupdf4llm_failure(e, _pymupdf4llm_installed())
            logger.warning('[PDF] pymupdf4llm unavailable (%s): %s', PYMUPDF4LLM_UNAVAILABLE_REASON, e)
        _pymupdf4llm_module, _pymupdf4llm_resolved = module, True
        return module


def pymupdf4llm_available() -> bool:
    return pymupdf4llm_module() is not None


def pymupdf4llm_status() -> tuple[bool, str]:
    available = pymupdf4llm_module() is not None
    return available, ('' if available else PYMUPDF4LLM_UNAVAILABLE_REASON)


try:
    HAS_DOCLING = _ilu.find_spec('docling') is not None
except (ImportError, ValueError):
    HAS_DOCLING = False


def current_parser_version(extractor: str) -> str:
    tag = (extractor or '').strip()
    if not tag or tag == 'error':
        return ''
    import importlib.metadata as _md
    pkg = {'pymupdf4llm': 'pymupdf4llm', 'pymupdf4llm-partial': 'pymupdf4llm', 'pymupdf-raw': 'pymupdf', 'pymupdf_raw': 'pymupdf', 'docling': 'docling'}.get(tag)
    if pkg is None:
        return tag
    canon = 'pymupdf-raw' if tag == 'pymupdf_raw' else tag
    try:
        return f'{canon}-{_md.version(pkg)}'
    except _md.PackageNotFoundError:
        return f'{canon}-?'


def expected_parser_version() -> str:
    return current_parser_version('pymupdf4llm' if pymupdf4llm_available() else 'pymupdf-raw')
