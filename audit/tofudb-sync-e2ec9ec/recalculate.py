"""Independently recalculate *only* supplied synthetic JSON evidence lines.

Run from an env -i process with sitecustomize preloaded, and pass a file
containing only the JSON objects from the candidate's allowed synthetic section.
This script does not load product code, generate fixtures or open a database.
"""
from decimal import Decimal, getcontext
import json
import os
from pathlib import Path
import socket
import sys

getcontext().prec = 30
if not getattr(sys, '_tofu_synthetic_audit_guard', False):
    raise SystemExit('FAIL: pre-import sitecustomize guard was not loaded')
root = Path(os.environ['AUDIT_SANDBOX'])
canary = os.environ['AUDIT_CANARY']
for name in ('server_config.json', 'features.json'):
    assert json.loads((root / 'data' / 'config' / name).read_text()) == {}
for operation in (lambda: open(canary, 'rb'), lambda: os.stat(canary)):
    try:
        operation()
    except PermissionError:
        pass
    else:
        raise AssertionError('external synthetic canary was not refused')
try:
    socket.getaddrinfo('synthetic.invalid', 80)
except PermissionError:
    pass
else:
    raise AssertionError('DNS was not refused')

records = [json.loads(line, parse_float=Decimal) for line in
           Path(sys.argv[1]).read_text().splitlines() if line.startswith('{')]
assert len(records) == 2
for index, record in enumerate(records, 1):
    fixture = record['fixture']
    assert (fixture['rows'], fixture['passes'], fixture['group_rows']) == (2048, 2, 128)
    for arm in ('before', 'after'):
        item = record[arm]
        values = item['samples_ms']
        assert item['samples'] == len(values) == 32
        ordered = sorted(values)
        # Nearest rank ceil(n*p), i.e. one-indexed ranks 16 and 31 here.
        p50, p95 = ordered[15], ordered[30]
        elapsed = sum(values)
        rate = Decimal(4096 * 60000) / elapsed
        assert p50 == item['p50_group_ms'] and p95 == item['p95_group_ms']
        assert abs(rate - item['rows_per_min']) < Decimal('0.00000001')
        print(f'run={index} arm={arm} n={len(values)} sum_ms={elapsed} '
              f'p50_ms={p50} p95_ms={p95} rows_per_min={rate:.6f} '
              f'recorded_calls={item["calls"]}')
print('synthetic config open=ok, external canary open/stat=denied, DNS=denied')
print('limitations: call counts and hashes are reported claims, not replayed traces; '
      'per-group interleaving cannot be recovered from arrays')
