"""The common browser setup must dismiss onboarding before a delayed trigger."""
from pathlib import Path
import subprocess

import pytest

from tests._jsdom import require_node_modules
from tests.support.frontend_visual import frontend_visual_origin, frontend_visual_page as frontend_visual_page  # noqa: F401

ROOT = Path(__file__).resolve().parents[2]
ONBOARDING_ENTRY = ROOT / 'frontend/src/surfaces/onboarding/index.ts'
pytestmark = pytest.mark.visual


def _bundle_onboarding_iife() -> str:
    require_node_modules('esbuild')
    esbuild = ROOT / 'node_modules' / '.bin' / 'esbuild'
    proc = subprocess.run(
        [
            str(esbuild),
            str(ONBOARDING_ENTRY),
            '--bundle',
            '--format=iife',
            '--global-name=OnboardingBundle',
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout


def test_dismissal_survives_onboarding_trigger_after_helper_returns(frontend_visual_page):
    from tests.conftest import _dismiss_onboarding_modals

    page = frontend_visual_page
    # Use the actual first-run declarative lit-html surface bundled directly from TS.
    # No timers race the test: the delayed startup trigger runs after dismissal.
    page.add_script_tag(content=_bundle_onboarding_iife())
    page.add_script_tag(content="""
      window.runtimeScope = {
        maybeShowOnboarding: opts => window.OnboardingBundle.openOnboardingSurface(opts),
        _obClose: () => window.OnboardingBundle.closeOnboardingSurface(),
      };
      window.TofuModules = {resolveAction: name => runtimeScope[name]};
    """)
    _dismiss_onboarding_modals(page)
    opened = page.evaluate('() => runtimeScope.maybeShowOnboarding()')
    assert opened is False
    assert page.locator('.modal-overlay.open').count() == 0
    assert page.evaluate("localStorage.getItem('tofu_onboarding_v1_done')") == '1'
