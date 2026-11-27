"""Exercise the installed kernel guard in its exec target and a descendant.

Run only through fault_offline_runner.py in an env -i scratch environment.
This opens no application modules and connects to no destination.
"""
import errno
import fcntl
import os
import resource
import socket
import subprocess
import sys


assert os.environ.get('TOFU_FAULT_SECCOMP') == '1', 'use the seccomp launcher'
scratch = os.path.realpath(os.environ['SCRATCH'])
for key in ('HOME', 'TMPDIR', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME',
            'TOFU_DATA_DIR', 'TOFU_PROJECT_PATH'):
    value = os.path.realpath(os.environ[key])
    assert os.path.commonpath((scratch, value)) == scratch, (key, value)
for key in ('PYTHONPATH', 'PYTHONHOME', 'NODE_OPTIONS', 'HTTP_PROXY', 'HTTPS_PROXY',
            'ALL_PROXY', 'TOFU_STORAGE_TOKEN', 'TOFU_STORAGE_CONNECTION_FILE', 'PORT'):
    assert key not in os.environ, key


def blocked(family):
    try:
        socket.socket(family, socket.SOCK_STREAM)
    except OSError as error:
        assert error.errno == errno.EPERM, (family, error)
    else:
        raise AssertionError(f'socket family {family} was allowed')


for family in (socket.AF_UNIX, socket.AF_INET, socket.AF_INET6, socket.AF_NETLINK):
    blocked(family)
left, right = socket.socketpair()
try:
    left.sendall(b'ok')
    assert right.recv(2) == b'ok'  # unnamed local IPC only
    try:
        left.connect('/nonexistent-synthetic-address')
    except OSError as error:
        assert error.errno == errno.EPERM, error
    else:
        raise AssertionError('connect was allowed')
finally:
    left.close(); right.close()

# exec of a child retains the same kernel filter, not just Python monkeypatches.
child = '''import errno, socket
for family in (socket.AF_UNIX, socket.AF_INET, socket.AF_INET6, socket.AF_NETLINK):
    try: socket.socket(family, socket.SOCK_STREAM)
    except OSError as error: assert error.errno == errno.EPERM, error
    else: raise AssertionError(family)
print('descendant socket-creation guard verified')
'''
result = subprocess.run([sys.executable, '-I', '-c', child], check=True,
                        text=True, capture_output=True)
print(result.stdout.strip())

# Verify the launcher closes an inherited fd even when it lies ABOVE the
# child's soft fd limit. Lowering RLIMIT does not close already-open fds.
read_fd, write_fd = os.pipe()
high_fd = fcntl.fcntl(read_fd, fcntl.F_DUPFD, 128)
os.close(read_fd)
runner = os.path.join(os.path.dirname(__file__), 'fault_offline_runner.py')
child_check = '''import errno, os, sys
try: os.fstat(int(sys.argv[1]))
except OSError as error: assert error.errno == errno.EBADF, error
else: raise AssertionError('inherited high fd remained open')
print('inherited high fd closed')
'''
def lower_soft_limit():
    _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (64, hard))

try:
    child_env = {key: value for key, value in os.environ.items() if key != 'TOFU_FAULT_SECCOMP'}
    high_result = subprocess.run([sys.executable, '-I', runner, sys.executable, '-I', '-c',
                                  child_check, str(high_fd)], env=child_env, pass_fds=(high_fd,),
                                 preexec_fn=lower_soft_limit, check=True, text=True, capture_output=True)
    print(high_result.stdout.strip())
finally:
    os.close(high_fd); os.close(write_fd)
print('scratch environment and exec-target socket guard verified')
