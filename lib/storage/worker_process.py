"""Process-bound worker identity codec and local death evidence.

Worker identity parsing executes in pure Rust (`packages/tofu-storage-ops`).
"""

import errno
import os
from pathlib import Path
import select
import socket

from lib.process_owner import _process_stat, process_owner
from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_worker_job_contract import WORKER_PROCESS_OWNER_PREFIX


def parse_worker_process(worker_id):
    if not isinstance(worker_id, str):
        return None
    parsed = _ops_call('storage.worker_process.parse', {
        'prefix': WORKER_PROCESS_OWNER_PREFIX,
        'worker_id': worker_id,
    })
    if parsed is None:
        return None
    return {'host': socket.gethostname(), **parsed}


def worker_process_id(instance, *, legacy_prefix):
    process = process_owner()
    if process is not None:
        identity = WORKER_PROCESS_OWNER_PREFIX + ':'.join(
            str(process[field]) for field in ('boot', 'pid_namespace', 'pid', 'started')) + ':' + instance
        if parse_worker_process(identity) is not None:
            return identity
    return legacy_prefix + ':' + instance


def process_claim_protected(worker_id):
    """No elapsed deadline can replace a captured, not-proved-dead process."""
    process = parse_worker_process(worker_id)
    if process is None:
        return False
    current = process_owner()
    if current is None or any(process[key] != current[key] for key in ('boot', 'pid_namespace')):
        return True
    try:
        pids = next(line.split()[1:] for line in Path('/proc/self/status').read_text().splitlines()
                    if line.startswith('NSpid:'))
        if pids != [str(os.getpid())]:
            return True
        try:
            fd = os.pidfd_open(process['pid'])
        except (AttributeError, OSError) as error:
            if isinstance(error, OSError) and error.errno != errno.ENOSYS:
                raise
            os.kill(process['pid'], 0)
        else:
            try:
                poll = select.poll()
                poll.register(fd, select.POLLIN)
                if any(events & select.POLLIN for _, events in poll.poll(0)):
                    return False
            finally:
                os.close(fd)
        started, state, threads = _process_stat(process['pid'])
        return not (started != process['started'] or (state in {'Z', 'X', 'x'} and threads == 1))
    except ProcessLookupError:
        return False
    except (OSError, ValueError, IndexError, StopIteration):
        return True
