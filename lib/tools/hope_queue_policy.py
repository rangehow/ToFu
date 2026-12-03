"""Owner off-limits Hope queues and the run_command CLI guard.

``hope_queue_policy_launcher`` spawns this file as a pinned, isolated helper in
agent shells; the MCP host and tests import it directly. Policy validation,
`.hope` queue extraction, project scoping and refusal rendering are owned by
pure-Rust ``tofu_tools::hope_queue``; this module keeps only the CLI/file
transport and the typed Python surface.

The Global Router owns the JSON file named by ``TOFU_HOPE_QUEUE_POLICY`` (the
host computes its path from owner identity). Every check reads it again.
Missing, unparsable, or unnamed files fall back to exactly the v1 ``m17`` entry;
they never disable that entry and never refuse all submissions. A refusal names
both the file and the matching entry id.

Contract: ``contracts/hope_queue_policy_v1.schema.json``.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import stat
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable, Optional


def _root_from_argv(argv: list[str]) -> str:
    """Locate the repo root baked into a pinned helper launch, before importing lib."""
    for index, arg in enumerate(argv):
        if arg == '--root' and index + 1 < len(argv):
            return argv[index + 1]
        if arg.startswith('--root='):
            return arg.split('=', 1)[1]
    return ''


_ROOT = _root_from_argv(sys.argv) if __name__ == '__main__' else ''
if _ROOT and _ROOT not in sys.path:
    sys.path.insert(0, _ROOT)

from lib.tools import _rust_bridge as _bridge  # noqa: E402 - after helper bootstrap

POLICY_ENV = 'TOFU_HOPE_QUEUE_POLICY'
POLICY_FILENAME = 'HOPE_QUEUE_POLICY.json'
CAPABILITY = 'tofu/queue-policy'
PROJECT_META = 'tofu/project'
DEFAULT_ENTRIES = tuple(_bridge.call('hope_queue_default_entries', {}))
BYTE_LIMIT = 65536
_QUEUE_KEYS = frozenset({'queue', 'afo.app.queue'})
_Invalid = ValueError


@dataclass(frozen=True)
class Policy:
    path: str
    entries: tuple[dict[str, Any], ...]
    default_reason: str = ''

    @property
    def source(self) -> str:
        return 'built-in default' if self.default_reason else 'file'

    @property
    def described(self) -> str:
        if not self.default_reason:
            return f'owner policy {self.path}'
        return f'built-in default (owner policy {self.path or "file"} {self.default_reason})'

    def applicable(self, project: Optional[str]) -> list[dict[str, Any]]:
        if not project:
            return list(self.entries)
        canonical_project = _canonical(project)
        canonical_projects = []
        for entry in self.entries:
            projects = entry.get('projects')
            canonical_projects.append(
                [_canonical(str(path)) for path in projects] if projects else None)
        return list(_bridge.call(
            'hope_queue_applicable_entries',
            {
                'entries': list(self.entries),
                'project': str(project),
                'canonical_project': canonical_project,
                'canonical_projects': canonical_projects,
            },
            sanitize=True,
        ))


def _no_duplicates(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise _Invalid(f'duplicate key {key!r}')
        result[key] = value
    return result


def _validated(document: Any) -> tuple[dict[str, Any], ...]:
    return tuple(_bridge.call(
        'hope_queue_validate_document', {'document': document}, sanitize=True))


def load_policy(path: str) -> Policy:
    """Read one policy now; no cache, so publication applies to the next check."""
    entries, defect = _read(path) if path else (None, f'is not named ({POLICY_ENV} is unset)')
    if entries is not None:
        return Policy(path, entries)
    return Policy(path, DEFAULT_ENTRIES, defect)


def _read(path: str):
    try:
        descriptor = os.open(path, os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0)
                             | getattr(os, 'O_CLOEXEC', 0))
    except FileNotFoundError:
        return None, 'is missing'
    except OSError as error:
        return None, f'is unreadable: {type(error).__name__}: {error.strerror or error} (a link is never followed)'
    # fdopen refuses a directory with IsADirectoryError, so decide the kind first.
    if not stat.S_ISREG(os.fstat(descriptor).st_mode):
        os.close(descriptor)
        return None, 'is not a regular file'
    with os.fdopen(descriptor, 'rb') as stream:
        raw = stream.read(BYTE_LIMIT + 1)
    if len(raw) > BYTE_LIMIT:
        return None, f'is larger than {BYTE_LIMIT} bytes'
    try:
        return _validated(json.loads(raw.decode('utf-8'), object_pairs_hook=_no_duplicates)), ''
    except (UnicodeDecodeError, ValueError) as error:
        return None, f'is unparsable: {error}'


def queues_in_conf(text: Any) -> list[str]:
    return list(_bridge.call('hope_queue_queues_in_conf', {'text': text}, sanitize=True))


def _canonical(path: str) -> str:
    return os.path.realpath(os.path.normpath(path))


def refusal(queues: Iterable[Any], *, conf_unknown: bool = False,
            project: Optional[str] = None, policy: Optional[Policy] = None):
    """Return a typed refusal, or None when the request may proceed."""
    policy = policy or load_policy('')
    applicable = policy.applicable(project)
    return _bridge.call(
        'hope_queue_refusal',
        {
            'applicable': applicable,
            'queues': [str(queue or '') for queue in queues],
            'conf_unknown': bool(conf_unknown),
            'policy_path': policy.path,
            'policy_source': policy.source,
            'policy_described': policy.described,
        },
        sanitize=True,
    )


# ── CLI request parsing ──────────────────────────────────────────────────
_VALUE_OPTIONS = frozenset({
    '--workdir', '--usergroup', '--xml', '--args', '--requirements', '--distribute',
    '--m', '--creator', '--cmd', '--pdb', '--num', '--page', '--template_version',
    '--train_policy', '--files', '--file', '--name', '--job-id', '--run-id',
    '--task-type', '--taskType', '--job-name', '--hope-conf', '--queue',
})


def _option_value(args: list[str], name: str) -> Optional[str]:
    for index, arg in enumerate(args):
        if arg == name and index + 1 < len(args):
            return args[index + 1]
        if arg.startswith(name + '='):
            return arg.split('=', 1)[1]
    return None


def _positional(args: list[str]) -> list[str]:
    values = []
    skip = False
    for arg in args:
        if skip:
            skip = False
            continue
        if arg in _VALUE_OPTIONS:
            skip = True
            continue
        if arg.startswith('-'):
            continue
        values.append(arg)
    return values


def _read_text(path: str) -> str:
    try:
        return Path(path).read_text(encoding='utf-8')
    except (OSError, UnicodeError):
        return ''


def _xml_queues(path: str) -> list[str]:
    if not path:
        return []
    try:
        root = ET.fromstring(_read_text(path))
    except (ET.ParseError, ValueError):
        return []
    queues = []
    for prop in root.iter('property'):
        name = prop.findtext('name')
        if name and name.strip().lower() in _QUEUE_KEYS:
            value = (prop.findtext('value') or '').strip()
            if value:
                queues.append(value)
    return queues


def _overrides(args: list[str]) -> list[str]:
    queues = []
    for arg in args:
        if arg.startswith('-D') and '=' in arg:
            key, value = arg[2:].split('=', 1)
            if key.strip().lower() in _QUEUE_KEYS:
                queues.append(value.strip())
        elif arg.startswith('--queue='):
            queues.append(arg.split('=', 1)[1].strip())
    value = _option_value(args, '--queue')
    if value:
        queues.append(value.strip())
    queues.extend(_xml_queues(_option_value(args, '--xml') or ''))
    return queues


def _conf_request(args: list[str], cwd: str) -> tuple[list[str], bool]:
    workdir = _option_value(args, '--workdir') or cwd
    if not os.path.isabs(workdir):
        workdir = os.path.join(cwd, workdir)
    positional = _positional(args)
    explicit = positional[0] if positional else None
    bodies = []
    if explicit:
        path = explicit if os.path.isabs(explicit) else os.path.join(cwd, explicit)
        bodies.append(_read_text(path))
    else:
        try:
            candidates = sorted(Path(workdir).glob('*.hope'))
        except OSError:
            candidates = []
        # Check every candidate rather than guessing which default the CLI picks.
        bodies.extend(_read_text(str(path)) for path in candidates)
    queues = _overrides(args)
    for body in bodies:
        queues.extend(queues_in_conf(body))
    unknown = not any(body.strip() for body in bodies) and not queues
    return queues, unknown


def _hope_conf_option(args: list[str], cwd: str) -> tuple[list[str], bool]:
    value = _option_value(args, '--hope-conf')
    if value is None:
        return [], True
    body = value
    if '\n' not in value and '\r' not in value:
        candidate = value if os.path.isabs(value) else os.path.join(cwd, value)
        if os.path.isfile(candidate):
            body = _read_text(candidate)
    return queues_in_conf(body), not body.strip()


def submission_request(argv: list[str], cwd: str) -> Optional[tuple[list[str], bool]]:
    """Return (queue candidates, conf_unknown) for a job-creating CLI call.

    ``argv[0]`` is ``hope`` or ``mlp``. Read-only commands return None. The
    parser covers hope run/quickrun/workbench --init, mlp hope run, and mlp job
    rerun/clone, including -Dqueue/afo.app.queue, --queue, --xml and hopeConf.
    """
    if not argv:
        return None
    if argv[0] == 'hope':
        if len(argv) > 1 and argv[1] in ('run', 'quickrun'):
            return _conf_request(argv[2:], cwd)
        if len(argv) > 1 and argv[1] == 'workbench' and '--init' in argv[2:]:
            return _conf_request(argv[2:], cwd)
        return None
    if argv[0] == 'mlp':
        if len(argv) > 2 and argv[1] == 'hope' and argv[2] == 'run':
            return _conf_request(argv[3:], cwd)
        if len(argv) > 2 and argv[1] == 'job' and argv[2] in ('rerun', 'clone'):
            return _hope_conf_option(argv[3:], cwd)
    return None


def _exec(real: str, argv: list[str]) -> None:
    os.execv(real, argv)


def main(argv: Optional[list[str]] = None) -> int:
    """Pinned shim entry point: check the current submission, else exec real CLI."""
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument('--root', default='')
    parser.add_argument('--policy', default='')
    parser.add_argument('--project', default='')
    parser.add_argument('--real', required=True)
    parser.add_argument('--', dest='separator', action='store_true')
    args, forwarded = parser.parse_known_args(argv)
    if forwarded and forwarded[0] == '--':
        forwarded = forwarded[1:]
    command = os.path.basename(forwarded[0]) if forwarded else ''
    request = submission_request([command, *forwarded[1:]], os.getcwd()) if command else None
    if request is not None:
        queues, unknown = request
        policy = load_policy(args.policy)
        if policy.default_reason:
            print(f'[queue-policy] owner policy {policy.path or "file"} {policy.default_reason}; '
                  'enforcing the built-in default entry m17', file=sys.stderr)
        refused = refusal(queues, conf_unknown=unknown, project=args.project or None, policy=policy)
        if refused:
            # One machine-readable line for Tofu, followed by the same reason in text.
            print('TOFU_QUEUE_POLICY_REFUSAL ' + json.dumps(refused, ensure_ascii=False,
                                                              separators=(',', ':')),
                  file=sys.stderr)
            print(refused['error'], file=sys.stderr)
            return 2
    _exec(args.real, forwarded)
    return 0  # pragma: no cover


if __name__ == '__main__':  # pragma: no cover
    raise SystemExit(main())
