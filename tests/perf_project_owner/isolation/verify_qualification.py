"""Offline integrity checks for the owner-assessment qualification notes.

This reads only the retained synthetic assessment files in this checkout. It
checks fixed historical bytes, stored sample fields and selected documentation
markers; it cannot reconstruct HTTP payloads, identify executed frontend code,
or certify the semantic correctness of the report. Invoke under the documented
``env -i`` / ``fault_offline_runner.py`` launcher, never by importing the app.
"""
from __future__ import annotations

import gzip
import hashlib
import json
from pathlib import Path


REPO = Path(__file__).resolve().parents[3]
EVAL = REPO / 'tests' / 'perf_project_owner'


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def require_digest(data, expected, label):
    require(digest(data) == expected, f'historical hash mismatch: {label}')


def verify():
    checks = []
    historical = {
        'backend_current.json': '93c4854a85f640d5ca9409f75e09a6f3dc546561b92894172479ea9555405909',
        'backend_before.json': 'f675945e4d0bab0e9e4fad6860c0842df0e1398683bc3c70c901955e6e47458f',
        'evidence/backend-current/test-output.txt': '17d47daed75e3d556f9e6101287159e4e1806e28477a1df6f47e0e38c5e2a052',
        'evidence/review-followup/verify-saved.stdout.txt': 'b616d5abab6bd42b5d17fbddf6d15f7fc1b62343a98dad0ba258db1b9b7bd92b',
        'evidence/superseded-annotations/backend_current.annotation.a4bd.txt': '4743aa92603f087787755d1f2c1546052037cb79faad51312d7f32a4e142afdc',
    }
    for relative, expected in historical.items():
        require_digest((EVAL / relative).read_bytes(), expected, relative)
        checks.append('historical-sha256:' + relative)
    try:
        require_digest(b'synthetic-tamper-canary', '0' * 64, 'synthetic-tamper-canary')
    except RuntimeError:
        checks.append('synthetic-tamper-rejected')
    else:
        raise RuntimeError('synthetic tamper was not rejected')
    annotation_hash = (EVAL / 'backend_current.annotation.sha256').read_text().strip()
    require(digest((EVAL / 'backend_current.annotation.md').read_bytes()) == annotation_hash,
            'annotation hash mismatch')
    checks.append('annotation-sha256')
    for name in ('components', 'preserved-red'):
        directory = EVAL / 'evidence' / 'frontend-current'
        actual = digest(gzip.decompress((directory / f'{name}.output.txt.gz').read_bytes()))
        expected = (directory / f'{name}.output.txt.sha256').read_text().strip()
        require(actual == expected, f'frontend raw output hash mismatch: {name}')
        checks.append('frontend-stdout-sha256:' + name)
    record = json.loads((EVAL / 'backend_current.json').read_bytes())
    measured = [row for row in record['sequence'] if not row['warmup']]
    require(len(measured) == 80, 'unexpected retained sample count')
    for arm, target, body in (('shared', 209, 3952), ('distinct', 211, 3970)):
        selected = [row for row in measured if row['arm'] == arm]
        require(len(selected) == 40 and {row['request_target_bytes'] for row in selected} == {target}
                and {row['response_body_bytes'] for row in selected} == {body},
                f'stored size fields changed: {arm}')
        checks.append('stored-size-fields-only:' + arm)
    for relative in ('README.md', 'backend_notes.md', 'backend_interleaved_notes.md',
                     'backend_current.annotation.md'):
        text = (EVAL / relative).read_text(encoding='utf-8').lower()
        require('unknown' in text and 'path' in text and 'retained' in text,
                f'missing basic qualification markers: {relative}')
        checks.append('basic-document-markers:' + relative)
    receipt = (EVAL / 'evidence/review-followup/README.md').read_text(encoding='utf-8').lower()
    require('author reported' in receipt and 'unknown' in receipt, 'missing receipt provenance markers')
    checks.append('receipt-provenance-markers')
    return {'passed': len(checks), 'failed': 0, 'skipped': 0, 'checks': checks,
            'limits': 'static integrity/marker checks only; no benchmark, app, HTTP bytes or isolation certification'}


if __name__ == '__main__':
    print(json.dumps(verify(), sort_keys=True))
