"""Build reports: ELF machine and LOAD alignment, sizes per component."""
from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from .elf import _call_rust
from .tree import Entry, TreeError

COMPRESSORS = {
    'gzip': ['gzip', '-n', '-9', '-c'],
    'xz': ['xz', '-9', '-T0', '-c'],
    'zstd': ['zstd', '-19', '-T0', '-q', '-c'],
}


def elf_report(entries: list[Entry], machine: str) -> dict:
    return _call_rust('android.elf_report', {
        'entries': [entry._to_rpc() for entry in entries],
        'machine': machine,
    })


def payload_component(path: str) -> str:
    return _call_rust('android.payload_component', {'path': path})


def _measure(stream_path: Path, command: list[str]) -> int:
    executable = shutil.which(command[0])
    if executable is None:
        return -1
    with open(stream_path, 'rb') as source:
        process = subprocess.Popen([executable, *command[1:]], stdin=source, stdout=subprocess.PIPE)
        total = sum(len(chunk) for chunk in iter(lambda: process.stdout.read(1024 * 1024), b''))
        process.wait()
    return total if process.returncode == 0 else -1


def size_report(components: dict[str, list[Entry]], scratch: Path) -> dict:
    """Per component: entry count, content bytes, tar bytes and compressed sizes."""
    report = {}
    with tempfile.TemporaryDirectory(dir=scratch) as directory:
        streams = {}
        for index, (name, entries) in enumerate(sorted(components.items())):
            streams[name] = Path(directory) / f'{index}.tar'
            tar_bytes = _call_rust(
                'android.write_pax_tar',
                {'out_path': os.fspath(streams[name]), 'entries': [e._to_rpc() for e in entries]},
                error_cls=TreeError,
            )['tar_size']
            report[name] = {
                'entries': len(entries),
                'content_bytes': sum(entry.size for entry in entries if entry.type == 'file'),
                'tar_bytes': tar_bytes,
            }
        jobs = [(name, compressor) for name in streams for compressor in COMPRESSORS]
        with ThreadPoolExecutor(max_workers=len(jobs)) as pool:
            sizes = pool.map(lambda job: _measure(streams[job[0]], COMPRESSORS[job[1]]), jobs)
            for (name, compressor), size in zip(jobs, sizes):
                report[name][f'{compressor}_bytes'] = size
    return report
