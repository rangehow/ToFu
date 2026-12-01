"""Pins for the Settings button language (2026-09-07).

Settings modal buttons (footer 取消/保存, system-prompt editor footer, in-body
btn-primary/btn-secondary) use the same plain `.btn .btn-primary/.btn-secondary`
markup as the project modal's Cancel/Clear/Apply row, so they must render with
the standard theme button blocks. Two Settings-only skins used to break that
equality and are retired:

- the tofu SNES pixel-bevel footer override (`[data-theme="tofu"] .settings-footer .btn-primary`)
- the all-theme raised gradient "bread" blocks (`.settings-panel[ .settings-footer] .btn-primary`)

Reintroducing a Settings-scoped primary/secondary skin makes the settings footer
diverge from the project panel buttons again; this pin fails instead.
"""

import os
import re

import pytest

pytestmark = pytest.mark.unit

PROJECT_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# tofu block language for project controls lives in two owners: the
# stg-btn-balance gold block in 12-tofu-theme-project-controls.css, and the
# oauth action blocks that retired into settings/01-core-panels.css.
TOFU_CONTROLS_CSS = (
    os.path.join(PROJECT_ROOT, 'frontend', 'src', 'styles', 'application',
                 '12-tofu-theme-project-controls.css'),
    os.path.join(PROJECT_ROOT, 'frontend', 'src', 'styles', 'settings',
                 '01-core-panels.css'),
)


def _read(path):
    if isinstance(path, tuple):
        return '\n'.join(_read(item) for item in path)
    with open(path, encoding='utf-8') as fh:
        return fh.read()


def test_no_settings_scoped_primary_secondary_skin_in_tofu_controls():
    css = _read(TOFU_CONTROLS_CSS)
    retired = [
        r'\.settings-panel\s+\.settings-footer\s+\.btn-primary',
        r'\.settings-panel\s+\.settings-footer\s+\.btn-secondary',
        r'\.settings-panel\s+\.btn-primary',
        r'\.settings-panel\s+\.btn-secondary',
        r'\[data-theme="tofu"\]\s+\.settings-footer\s+\.btn-primary',
        r'\[data-theme="tofu"\]\s+\.settings-footer\s+\.btn-secondary',
    ]
    for pattern in retired:
        assert not re.search(pattern, css), (
            'Settings-scoped button skin returned to '
            '12-tofu-theme-project-controls.css: ' + pattern
        )


def test_tofu_footer_resets_uppercase_legacy_of_all_theme_base():
    css = _read(TOFU_CONTROLS_CSS)
    assert re.search(
        r'\[data-theme="tofu"\]\s+\.settings-footer\s+\.btn\{[^}]*text-transform:none',
        css,
    ), 'tofu settings-footer buttons lost the text-transform:none reset'


def test_tofu_card_buttons_use_unified_token_language():
    """stg-btn-balance and the oauth btn-small family consume semantic design
    tokens across every theme instead of raised gradient breads or thick 2px
    neo-brutalist ink borders."""
    css = _read(TOFU_CONTROLS_CSS)
    expected = {
        r'\.settings-panel\s+\.stg-btn-balance\{[^}]*background:var\(--accent\)':
            'stg-btn-balance accent token',
        r'\.oauth-provider-actions\s+\.btn-primary[^{]*\{[^}]*background:\s*var\(--accent\)':
            'oauth primary accent token',
        r'\.oauth-provider-actions\s+\.btn-danger[^{]*\{[^}]*background:\s*var\(--error-bg\)':
            'oauth danger semantic token',
    }
    for pattern, label in expected.items():
        assert re.search(pattern, css, re.S), label + ' missing from settings controls'
    for label, selector in (
        ('stg-btn-balance', r'\.settings-panel\s+\.stg-btn-balance\{(?P<body>[^}]*)\}'),
        ('oauth btn-small', r'\.oauth-provider-actions\s+\.btn-small[^{]*\{(?P<body>[^}]*)\}'),
    ):
        match = re.search(selector, css, re.S)
        assert match, label + ' rule missing'
        assert 'linear-gradient' not in match.group('body'), (
            label + ' regressed to a gradient bread.'
        )
