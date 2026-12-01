"""Delegate machine-token TS/Rust generation to ``tofu-xtask agent-machine-tokens``."""
from __future__ import annotations

import argparse
import ast
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask_json  # noqa: E402

SOURCE = ROOT / 'lib/agent_verdict/_handoff.py'
DECLARATIONS = {
    'VU_DONE_SENTINEL', '_PROGRESS_RE', '_VERDICT_RE',
    '_MACHINE_TOKEN_STRIP_PATTERNS', 'strip_machine_tokens',
}


def load_authority():
    """Load the registry and strip function for parity tests without importing the app."""
    tree = ast.parse(SOURCE.read_text(encoding='utf-8'), filename=str(SOURCE))
    selected = [
        node for node in tree.body
        if (isinstance(node, ast.Assign)
            and ({t.id for t in node.targets if isinstance(t, ast.Name)} & DECLARATIONS))
        or (isinstance(node, ast.FunctionDef) and node.name == 'strip_machine_tokens')
    ]
    namespace = {'re': re}
    exec(compile(ast.Module(body=selected, type_ignores=[]), str(SOURCE), 'exec'), namespace)
    if not DECLARATIONS <= namespace.keys():
        raise ValueError('Machine-token authority declarations changed; update generator')
    return namespace


def render_outputs() -> dict[Path, str]:
    return {ROOT / rel: text for rel, text in run_xtask_json('agent-machine-tokens', root=ROOT).items()}


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args(argv)
    stale = []
    for path, content in render_outputs().items():
        if args.check:
            if not path.is_file() or path.read_text(encoding='utf-8') != content:
                stale.append(str(path.relative_to(ROOT)))
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding='utf-8')
    if stale:
        parser.error('Machine-token outputs are stale: ' + ', '.join(stale))


if __name__ == '__main__':
    main()
