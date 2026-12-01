#!/usr/bin/env python3
"""Unit tests for desktop-agent permissions policy and packaging dep-list drift.

Covers the retained Tier C permission helpers (``lib/desktop_agent/_permissions.py``)
and the packaging dependency-list drift guard across ``desktop/requirements-desktop.txt``,
``tofu.spec``, and ``.github/workflows/build-desktop.yml``.

Run:
    pytest tests/desktop/test_desktop_agent.py -q
"""

import ast
import os
import re
import sys

import pytest

_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, _REPO_ROOT)

pytestmark = pytest.mark.unit


# ══════════════════════════════════════════════════════════
#  1. Permission policy — deny-by-default + build_permissions
# ══════════════════════════════════════════════════════════

def test_safe_default_is_read_only():
    """Enabling the agent alone must grant NO write/exec/gui tier."""
    from lib.desktop_agent._permissions import SAFE_DEFAULT
    assert SAFE_DEFAULT == {'allow_write': False, 'allow_exec': False,
                            'allow_gui': False, 'allow_egress': False, 'allow_codex_login': False}
    assert not any(SAFE_DEFAULT.values())


def test_safe_default_returns_fresh_mutable_copy():
    from lib.desktop_agent._permissions import SAFE_DEFAULT, safe_default
    a = safe_default()
    a['allow_gui'] = True
    # Mutating the copy must not poison the module constant or a second copy.
    assert SAFE_DEFAULT['allow_gui'] is False
    assert safe_default()['allow_gui'] is False


def test_build_permissions_defaults_deny_all():
    from lib.desktop_agent._permissions import build_permissions
    assert build_permissions() == {'allow_write': False, 'allow_exec': False,
                                   'allow_gui': False, 'allow_egress': False, 'allow_codex_login': False}


def test_build_permissions_individual_tiers():
    from lib.desktop_agent._permissions import build_permissions
    p = build_permissions(allow_write=True, allow_gui=1)  # truthy coerced to bool
    assert p == {'allow_write': True, 'allow_exec': False,
                 'allow_gui': True, 'allow_egress': False, 'allow_codex_login': False}


def test_build_permissions_allow_all_overrides_every_tier():
    from lib.desktop_agent._permissions import build_permissions
    p = build_permissions(allow_all=True)
    assert p == {'allow_write': True, 'allow_exec': True,
                 'allow_gui': True, 'allow_egress': True, 'allow_codex_login': True}


# ══════════════════════════════════════════════════════════
#  2. Dependency-list drift guard
# ══════════════════════════════════════════════════════════
#
# Runtime desktop deps are maintained in THREE hand-edited parallel places:
#   (a) desktop/requirements-desktop.txt   — pip install for source/manual
#   (b) tofu.spec hidden_imports           — what PyInstaller freezes into exe
#   (c) build-desktop.yml `pip install …`  — what CI installs before building
#       (there are MULTIPLE such lines — one per platform job; ALL must have it)

_DESKTOP_RUNTIME_DEPS = ('pyautogui', 'pyperclip', 'psutil')


def _read(rel):
    with open(os.path.join(_REPO_ROOT, rel), encoding='utf-8') as f:
        return f.read()


def _requirements_pkgs(text):
    """Package names (lowercased) declared in a requirements .txt (strip the
    version spec + comments/blanks)."""
    pkgs = set()
    for line in text.splitlines():
        line = line.split('#', 1)[0].strip()
        if not line:
            continue
        name = re.split(r'[<>=!~ \[]', line, maxsplit=1)[0].strip().lower()
        if name:
            pkgs.add(name)
    return pkgs


def _spec_hidden_imports(text):
    """Module names appended to hidden_imports in tofu.spec — parsed from the
    real source via AST so a moved/renamed literal can't fool a substring check."""
    tree = ast.parse(text)
    names = set()

    def _collect_list(node):
        if isinstance(node, ast.List):
            for elt in node.elts:
                if isinstance(elt, ast.Constant) and isinstance(elt.value, str):
                    names.add(elt.value.lower())

    for node in ast.walk(tree):
        if isinstance(node, ast.AugAssign) and isinstance(node.target, ast.Name) \
                and node.target.id == 'hidden_imports':
            _collect_list(node.value)
        elif isinstance(node, ast.Assign):
            for tgt in node.targets:
                if isinstance(tgt, ast.Name) and tgt.id == 'hidden_imports':
                    _collect_list(node.value)
    return names


_STEP_HEADER_RE = re.compile(r'^      - name: ', re.M)


def _ci_install_step_pip_pkgs(text):
    """One package-token set per 'Install dependencies' step: the union of
    every `pip install` line in that step (excluding `-r requirements.txt`)."""
    heads = [m.start() for m in _STEP_HEADER_RE.finditer(text)]
    steps = []
    for i, start in enumerate(heads):
        header_end = text.index('\n', start) + 1
        end = heads[i + 1] if i + 1 < len(heads) else len(text)
        if 'Install dependencies' not in text[start:header_end]:
            continue
        pkgs = set()
        for raw in text[header_end:end].splitlines():
            s = raw.strip()
            if s.startswith('pip install') and '-r ' not in s:
                pkgs.update(w.lower() for w in s.split())
        steps.append(pkgs)
    return steps


def test_desktop_runtime_deps_present_in_requirements_file():
    pkgs = _requirements_pkgs(_read('desktop/requirements-desktop.txt'))
    missing = [d for d in _DESKTOP_RUNTIME_DEPS if d not in pkgs]
    assert not missing, (
        f'desktop/requirements-desktop.txt is missing runtime dep(s): {missing}. '
        f'The frozen/manual install would ship without them — the original bug.'
    )


def test_desktop_runtime_deps_present_in_pyinstaller_spec():
    hidden = _spec_hidden_imports(_read('tofu.spec'))
    missing = [d for d in _DESKTOP_RUNTIME_DEPS if d not in hidden]
    assert not missing, (
        f'tofu.spec hidden_imports is missing runtime dep(s): {missing}. '
        f'PyInstaller would not freeze them into the exe.'
    )


def test_desktop_runtime_deps_present_in_every_ci_pip_install():
    """Every CI install STEP's aggregated packages cover the runtime deps."""
    text = _read('.github/workflows/build-desktop.yml')
    steps = _ci_install_step_pip_pkgs(text)
    assert len(steps) == 3, (
        f'expected exactly 3 "Install dependencies" steps in build-desktop.yml '
        f'(one per platform job), found {len(steps)}: {steps}'
    )
    for i, pkgs in enumerate(steps):
        missing = [d for d in _DESKTOP_RUNTIME_DEPS if d not in pkgs]
        assert not missing, (
            f'build-desktop.yml install step #{i + 1} is missing runtime '
            f'dep(s): {missing}. That platform build would ship broken.\n'
            f'  aggregated packages: {sorted(pkgs)}'
        )


_SYNTH_STEP_DEPS = (
    '      - name: Install dependencies\n'
    '        run: |\n'
    '          if ls vendor/tofu_search-*.whl >/dev/null 2>&1; then\n'
    '            pip install --no-deps vendor/tofu_search-*.whl\n'
    '          fi\n'
    '          pip install -r requirements.txt\n'
    '          pip install pyinstaller pystray pyautogui pyperclip psutil\n'
    '\n'
    '      - name: Generate icons\n'
    '        run: python scripts/gen_desktop_icons.py\n'
)


def test_step_aggregate_tolerates_a_dep_less_pip_line():
    steps = _ci_install_step_pip_pkgs(_SYNTH_STEP_DEPS)
    assert len(steps) == 1
    missing = [d for d in _DESKTOP_RUNTIME_DEPS if d not in steps[0]]
    assert not missing, (
        f'the aggregate must see the deps through the dep-less line: {missing}')


def test_step_aggregate_catches_a_leg_that_lost_its_deps():
    text = _SYNTH_STEP_DEPS.replace(
        '          pip install pyinstaller pystray pyautogui pyperclip psutil\n',
        '')
    steps = _ci_install_step_pip_pkgs(text)
    assert len(steps) == 1
    missing = [d for d in _DESKTOP_RUNTIME_DEPS if d not in steps[0]]
    assert missing == list(_DESKTOP_RUNTIME_DEPS), (
        f'a leg with only the vendor line must be flagged: missing={missing}')


def test_all_three_dep_lists_agree_on_runtime_deps():
    """Single assertion over all three sources — the drift guard proper."""
    sources = {
        'desktop/requirements-desktop.txt': _requirements_pkgs(
            _read('desktop/requirements-desktop.txt')),
        'tofu.spec:hidden_imports': _spec_hidden_imports(_read('tofu.spec')),
    }
    ci_text = _read('.github/workflows/build-desktop.yml')
    for i, pkgs in enumerate(_ci_install_step_pip_pkgs(ci_text)):
        sources[f'build-desktop.yml:step#{i + 1}'] = pkgs

    drift = {}
    for src, pkgs in sources.items():
        gone = [d for d in _DESKTOP_RUNTIME_DEPS if d not in pkgs]
        if gone:
            drift[src] = gone
    assert not drift, f'dependency-list drift detected: {drift}'
