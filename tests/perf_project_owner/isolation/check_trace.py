"""Summarize one strace -f network log; no application imports or payloads."""
from collections import Counter
import json
from pathlib import Path
import re
import sys

path = Path(sys.argv[1])
lines = path.read_text(errors='replace').splitlines()
counts = Counter()
foreign, undecoded = [], []
for line in lines:
    match = re.search(r'\b(connect|bind|sendto|sendmsg|sendmmsg)\(', line)
    if not match:
        continue
    kind = match.group(1)
    counts[kind] += 1
    if 'AF_INET6' in line:
        foreign.append('IPv6 destination or bind')
    elif 'AF_INET' in line:
        if '127.0.0.1' not in line:
            foreign.append('non-loopback or unresolved IPv4 destination/bind')
        else:
            counts['ipv4_loopback_' + kind] += 1
    elif kind == 'connect' and 'AF_UNIX' not in line:
        # An unfinished syscall without its decoded address cannot establish
        # that this process tree stayed on loopback.
        undecoded.append('connect without decoded address')
result = {'trace_lines': len(lines), 'syscalls': dict(sorted(counts.items())),
          'foreign_or_unresolved_ip': len(foreign), 'undecoded_connects': len(undecoded),
          'limits': 'kernel trace records observed calls; inherited fd and payload identity need separate proof'}
print('NETWORK_TRACE_SUMMARY=' + json.dumps(result, sort_keys=True))
if foreign or undecoded:
    raise SystemExit(2)
