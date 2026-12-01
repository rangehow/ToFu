#!/usr/bin/env python3
"""Delegate golden-wire fixture generation to ``tofu-xtask wire-fixtures``."""
from __future__ import annotations

import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import (  # noqa: E402
    run_xtask_cli,
    run_xtask_json,
    run_xtask_stdout,
)

SYNC_DECODE_BOUNDARIES = (
    'ConversationSyncSnapshot',
    'ConversationTurnPage',
    'SyncHeartbeat',
    'ConversationChange',
    'SyncResetRequired',
)
SYNC_LEGACY_BOUNDARIES = (
    'ConversationSyncSnapshot',
    'ConversationTurnPage',
)
LEGACY_OBSERVATION_SUFFIX = '.legacy-observation-attempt-id'
LEGACY_LAST_ROUND_USAGE_ATTRIBUTION_SUFFIX = '.legacy-last-round-usage-attribution'


def _sample_openapi(_schema, stack: tuple[str, ...]):
    return json.loads(
        run_xtask_stdout('wire-fixtures', args=('--sample-schema', stack[-1]), root=ROOT)
    )


def render_fixtures() -> dict[str, str]:
    """Repo-relative fixture path -> committed bytes (via ``tofu-xtask``)."""
    return run_xtask_json('wire-fixtures', root=ROOT)


def main(argv: list[str] | None = None) -> int:
    return run_xtask_cli('wire-fixtures', argv, root=ROOT, description=__doc__)


if __name__ == '__main__':
    raise SystemExit(main())
