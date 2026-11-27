"""The historical medium injector acts on synthetic files under a private root."""

import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys

import pytest

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / 'benchmarks' / 'agent_storage' / 'faultfs.c'


@pytest.fixture
def faultfs_library(tmp_path):
    compiler = shutil.which('cc')
    if compiler is None:
        pytest.skip('a C compiler is required to build the faultfs shim')
    library = tmp_path / 'faultfs.so'
    subprocess.run(
        [compiler, '-O2', '-shared', '-fPIC', '-o', str(library), str(SOURCE), '-ldl'],
        check=True,
        env={'PATH': os.defpath, 'HOME': str(tmp_path), 'TMPDIR': str(tmp_path), 'LC_ALL': 'C'},
    )
    return library


def test_control_injects_synthetic_medium_faults_and_retains_counters(faultfs_library, tmp_path):
    medium = tmp_path / 'medium'
    unrelated = tmp_path / 'unrelated'
    medium.mkdir()
    unrelated.mkdir()
    control = tmp_path / 'control'
    control.write_text('fsync_us=1000 enospc=0\n')
    stats = tmp_path / 'stats'
    child = r'''
import errno, json, os, sys, time
from pathlib import Path

medium, unrelated, control = map(Path, sys.argv[1:])
in_fd = os.open(medium / 'data', os.O_CREAT | os.O_RDWR, 0o600)
out_fd = os.open(unrelated / 'data', os.O_CREAT | os.O_RDWR, 0o600)
unlinked_fd = os.open(medium / 'unlinked', os.O_CREAT | os.O_RDWR, 0o600)
os.unlink(medium / 'unlinked')
try:
    assert os.write(in_fd, b'before') == 6
    os.fsync(in_fd)
    control.write_text('fsync_us=0 enospc=1\n')
    deadline = time.monotonic() + 2
    while True:
        try:
            os.write(in_fd, b'x')
        except OSError as exc:
            assert exc.errno == errno.ENOSPC
            break
        assert time.monotonic() < deadline, 'the armed ENOSPC was not observed'
        time.sleep(0.002)
    assert os.write(out_fd, b'outside') == 7
    os.fsync(out_fd)
    failures = []
    for operation in (lambda: os.write(unlinked_fd, b'x'),
                      lambda: os.read(unlinked_fd, 1),
                      lambda: os.fsync(unlinked_fd)):
        try:
            operation()
        except OSError as exc:
            failures.append(exc.errno)
        else:
            raise AssertionError('an unlinked in-scope file unexpectedly accepted I/O')
    print(json.dumps({'unlinked': failures, 'enospc': errno.ENOSPC, 'enoent': errno.ENOENT}))
finally:
    os.close(in_fd)
    os.close(out_fd)
    os.close(unlinked_fd)
'''
    env = {
        'PATH': os.defpath, 'HOME': str(tmp_path), 'TMPDIR': str(tmp_path), 'LC_ALL': 'C',
        'PYTHONNOUSERSITE': '1', 'PYTHONDONTWRITEBYTECODE': '1',
        'LD_PRELOAD': str(faultfs_library), 'FAULTFS_ROOT': str(medium),
        'FAULTFS_CONTROL': str(control), 'FAULTFS_STATS': str(stats),
        'FAULTFS_UNLINKED_ENOENT': '1', 'FAULTFS_COUNT_IO': '1',
    }
    result = subprocess.run([sys.executable, '-c', child, str(medium), str(unrelated), str(control)],
                            env=env, cwd=tmp_path, text=True, capture_output=True, timeout=15, check=True)
    observed = json.loads(result.stdout)
    assert observed['unlinked'] == [observed['enoent']] * 3
    assert (unrelated / 'data').read_bytes() == b'outside'
    assert stats.stat().st_size == 4096
    barriers, injected_ns, enospc, out_of_scope, _medium_ns, writes, _write_ns, write_bytes, _, _ = (
        struct.unpack_from('10Q', stats.read_bytes()))
    assert barriers >= 1 and injected_ns >= 1_000_000
    assert enospc >= 1 and out_of_scope >= 1
    assert writes >= 1 and write_bytes >= 6
