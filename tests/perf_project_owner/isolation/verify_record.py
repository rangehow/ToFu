"""Extract and independently recompute an interleaved synthetic sample record.

Only parses an evaluation-owned test-output.txt and local source bytes; imports
no application modules. Rejects incomplete data with explicit exceptions (also
under Python -O). It does not certify runtime isolation or production latency.
"""
import hashlib
import json
import math
from pathlib import Path
import sys


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def run():
    require(len(sys.argv) == 3, 'usage: verify_record.py test-output.txt output.json')
    lines = Path(sys.argv[1]).read_text(encoding='utf-8').splitlines()
    prefix = 'BACKEND_INTERLEAVED_JSON='
    candidates = [line[len(prefix):] for line in lines if line.startswith(prefix)]
    require(len(candidates) == 1, 'expected exactly one sample record')
    result = json.loads(candidates[0])
    seq = result['sequence']
    require(len(seq) == 84 and [x['sequence'] for x in seq] == list(range(1, 85)),
            'sequence must contain 4 warmups and 80 recorded samples')
    require(all(x['warmup'] for x in seq[:4]) and not any(x['warmup'] for x in seq[4:]),
            'warmup boundaries are invalid')
    rows = seq[4:]
    groups = {}
    for arm in ('shared', 'distinct'):
        for observed in (False, True):
            chosen = [r for r in rows if r['arm'] == arm and r['observed'] is observed]
            require(len(chosen) == 20 and all(r['status'] == 200 and r['elapsed_ns'] > 0 for r in chosen),
                    'condition count, status or elapsed value invalid')
            values = sorted(r['elapsed_ns'] / 1_000_000 for r in chosen)
            label = f"{arm}_{'observed' if observed else 'unobserved'}"
            calculated = {'n': 20, 'p50_ms': values[math.ceil(.5 * 20) - 1],
                          'p95_ms': values[math.ceil(.95 * 20) - 1]}
            require(result['summary'][label] == calculated, f'{label} percentile mismatch')
            groups[label] = calculated
        hashes = {r['payload_sha256'] for r in rows if r['arm'] == arm}
        require(len(hashes) == 1, f'{arm} payload changed between samples')
    for cycle in range(20):
        four = rows[cycle * 4:cycle * 4 + 4]
        expected = ('shared', 'distinct') if cycle % 2 == 0 else ('distinct', 'shared')
        require([x['cycle'] for x in four] == [cycle] * 4, 'cycle order invalid')
        require([x['arm'] for x in four] == [expected[0], expected[1], expected[1], expected[0]],
                'ABBA/BAAB order invalid')
        require(len({(x['arm'], x['observed']) for x in four}) == 4, 'observer balance invalid')
    # Recorded paths are historical evidence, not live paths to an old worker
    # checkout. Compare their lexical relationship, then hash this checkout.
    recorded_lib = Path(result['provenance']['application']['lib___file__'])
    recorded_server = Path(result['provenance']['application']['server___file__'])
    require(recorded_lib.is_absolute() and recorded_lib.name == '__init__.py'
            and recorded_lib.parent.name == 'lib'
            and recorded_server == recorded_lib.parent.parent / 'server.py',
            'recorded lib/server paths did not name one checkout')
    repo = Path(__file__).resolve().parents[3]
    archived_harness = []
    for category, key in (('application', 'selected_source_sha256'), ('harness', 'content_sha256')):
        for name, expected in result['provenance'][category][key].items():
            actual = hashlib.sha256((repo / name).read_bytes()).hexdigest()
            if actual != expected and name == 'tests/perf_project_owner/backend_interleaved_selftest.py':
                # A post-capture lint-only comment is disclosed; verify the
                # retained exact bytes, never silently bless a current mismatch.
                archived = repo / 'tests/perf_project_owner/evidence/backend-current/backend_interleaved_selftest.measured.txt'
                require(hashlib.sha256(archived.read_bytes()).hexdigest() == expected,
                        f'captured harness snapshot mismatch: {name}')
                archived_harness.append({'path': name, 'measured_sha256': expected,
                                         'current_sha256': actual, 'snapshot': str(archived)})
            else:
                require(actual == expected, f'{category} source changed after run: {name}')
    Path(sys.argv[2]).write_text(json.dumps(result, indent=2, sort_keys=True) + '\n', encoding='utf-8')
    print(json.dumps({'groups': groups, 'measured': len(rows), 'warmups': 4,
                      'current_hash_mismatches_matched_to_archived_bytes': archived_harness,
                      'app_git_head': result['provenance']['application']['git_head'],
                      'utc_start': result['utc_start'], 'utc_end': result['utc_end']}, sort_keys=True))


if __name__ == '__main__':
    run()
