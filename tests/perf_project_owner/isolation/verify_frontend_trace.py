"""Check stored frontend strace logs for successful socket or connect calls.

The launcher additionally checks seccomp and inherited descriptors before exec.
This parser only checks the observed trace; it is not an OS sandbox itself.
"""
import json
from pathlib import Path
import re
import sys


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def main():
    require(len(sys.argv) > 1, 'supply frontend *.network.trace files')
    results = {}
    for name in sys.argv[1:]:
        lines = Path(name).read_text(errors='replace').splitlines()
        counts = {'socket': 0, 'connect': 0, 'bind': 0, 'listen': 0, 'accept': 0, 'accept4': 0}
        bad = []
        for line in lines:
            match = re.search(r'\b(socket|connect|bind|listen|accept4|accept)\(', line)
            if not match:
                continue
            operation = match.group(1)
            counts[operation] += 1
            if '= -1 EPERM' not in line:
                bad.append(operation)
        require(not bad, f'{name}: socket/listener syscall not explicitly denied: {bad[:5]}')
        results[Path(name).name] = {'lines': len(lines), 'denied_attempts': counts}
    print(json.dumps(results, sort_keys=True))


if __name__ == '__main__':
    main()
