"""The native wheel is the same distribution as the pure wheel, plus one extension.

``rust/scripts/build_wheel.py`` derives maturin's pyproject from the package's
authoritative ``pyproject.toml``; the published name, version, dependencies,
extras and console scripts therefore cannot drift between the two builds.
"""

import importlib.util
from pathlib import Path

import pytest
import tomllib

pytestmark = pytest.mark.unit

_PACKAGE_DIR = Path(__file__).resolve().parents[1]


def _build_wheel_module():
    path = _PACKAGE_DIR / 'rust' / 'scripts' / 'build_wheel.py'
    spec = importlib.util.spec_from_file_location('tofu_search_build_wheel', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_native_pyproject_carries_the_package_project_table_verbatim():
    native = tomllib.loads(_build_wheel_module().native_pyproject())
    source = tomllib.loads((_PACKAGE_DIR / 'pyproject.toml').read_text(encoding='utf-8'))
    assert native['project'] == source['project']
    assert native['build-system']['build-backend'] == 'maturin'
    assert native['tool']['maturin'] == {'module-name': 'tofu_search._native',
                                         'features': ['python']}


def test_crate_version_tracks_the_distribution():
    crate = tomllib.loads((_PACKAGE_DIR / 'rust' / 'Cargo.toml').read_text(encoding='utf-8'))
    source = tomllib.loads((_PACKAGE_DIR / 'pyproject.toml').read_text(encoding='utf-8'))
    assert crate['package']['version'] == source['project']['version']


def test_native_kernels_only_admit_the_pinned_parser_range():
    from tofu_search import _native_kernels

    assert _native_kernels.supports_python((3, 12, 13))
    assert _native_kernels.supports_python((3, 12, 16))
    assert not _native_kernels.supports_python((3, 12, 2))
    assert not _native_kernels.supports_python((3, 13, 0))


def test_golden_recorder_binds_the_python_oracle(tmp_path, monkeypatch):
    """A native extension in the recording environment must not become the fixture."""
    path = _PACKAGE_DIR / 'rust' / 'scripts' / 'record_html_corpus_golden.py'
    spec = importlib.util.spec_from_file_location('tofu_search_record_golden', path)
    recorder = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(recorder)
    from tofu_search.fetch import html_extract

    oracle = object()
    monkeypatch.setattr(html_extract, '_assemble_document', html_extract._assemble_document)
    monkeypatch.setitem(html_extract.PYTHON_KERNELS, '_assemble_document', oracle)
    calls = []

    def recording_extractor(html, limit, url, scope=None):
        calls.append(html_extract._assemble_document is oracle)
        return 'recorded'

    monkeypatch.setattr(html_extract, 'extract_html_text', recording_extractor)
    monkeypatch.setattr(recorder, 'CORPUS', tmp_path)
    (tmp_path / 'manifest.json').write_text(
        '{"pages": [{"name": "p", "url": "https://example.com/"}]}',
        encoding='utf-8',
    )
    (tmp_path / 'p.html').write_text('<p>ignored</p>', encoding='utf-8')
    golden = recorder.extract_all()
    assert calls == [True, True]
    assert golden['cases']['p:0']['text'] == 'recorded'
