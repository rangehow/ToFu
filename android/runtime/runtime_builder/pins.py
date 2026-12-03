"""``pins.json``: every downloaded input, and ``resolve``, which refreshes it."""
from __future__ import annotations

import base64
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile

from . import debs
from .elf import _call_rust
from .fetch import fetch_bytes, fetch_pinned

PINS_FORMAT = 1
UBUNTU_BASE_RELEASES = 'https://cdimage.ubuntu.com/ubuntu-base/releases'
PBS_RELEASES = 'https://github.com/astral-sh/python-build-standalone/releases/download'
UV_RELEASES = 'https://github.com/astral-sh/uv/releases/download'
PORTS_ARCHIVE = 'http://ports.ubuntu.com/ubuntu-ports'
APT_SUITES = ('noble', 'noble-updates', 'noble-security')
APT_COMPONENT = 'main'
APT_ARCHITECTURE = 'arm64'
TRIPLES = ('aarch64-unknown-linux-gnu', 'x86_64-unknown-linux-gnu')
BASE_KEYRING = 'usr/share/keyrings/ubuntu-archive-keyring.gpg'


class PinsError(RuntimeError):
    """pins.json is malformed or a publisher checksum does not match."""


def load_pins(path: Path) -> dict:
    return _call_rust('android.load_pins', {'path': os.fspath(path)}, error_cls=PinsError)


def write_pins(path: Path, pins: dict) -> None:
    _call_rust('android.write_pins', {'path': os.fspath(path), 'pins': pins}, error_cls=PinsError)


def _checksum_line(text: str, filename: str) -> str:
    return _call_rust(
        'android.parse_checksum_line', {'text': text, 'filename': filename}, error_cls=PinsError
    )


def _verify_detached(data: bytes, signature: bytes, keyring: str) -> None:
    with tempfile.TemporaryDirectory() as scratch:
        data_path, signature_path = Path(scratch, 'data'), Path(scratch, 'data.gpg')
        data_path.write_bytes(data)
        signature_path.write_bytes(signature)
        result = subprocess.run(['gpgv', '--keyring', keyring, str(signature_path), str(data_path)],
                                capture_output=True, check=False)
    if result.returncode != 0:
        raise PinsError('SHA256SUMS signature verification failed: '
                        + result.stderr.decode('utf-8', 'replace').strip())


def resolve_ubuntu_base(version: str, keyring: str) -> dict:
    plan = _call_rust('android.plan_pin_assets', {
        'kind': 'ubuntu_base', 'version': version,
        'releases': UBUNTU_BASE_RELEASES, 'architecture': APT_ARCHITECTURE,
    }, error_cls=PinsError)
    sums = fetch_bytes(plan['checksums'])
    _verify_detached(sums, fetch_bytes(plan['signature']), keyring)
    return {
        'version': plan['version'], 'url': plan['url'],
        'sha256': _checksum_line(sums.decode('utf-8'), plan['filename']),
        'checksums': plan['checksums'], 'signature': plan['signature'],
    }


def resolve_pbs(release: str, version: str) -> dict:
    sums = fetch_bytes(f'{PBS_RELEASES}/{release}/SHA256SUMS').decode('utf-8')
    return _call_rust('android.plan_pin_assets', {
        'kind': 'pbs', 'release': release, 'version': version,
        'releases': PBS_RELEASES, 'triples': list(TRIPLES), 'sums_text': sums,
    }, error_cls=PinsError)


def resolve_uv(version: str) -> dict:
    sums_by_triple = {
        triple: fetch_bytes(f'{UV_RELEASES}/{version}/uv-{triple}.tar.gz.sha256').decode('utf-8')
        for triple in TRIPLES
    }
    return _call_rust('android.plan_pin_assets', {
        'kind': 'uv', 'version': version, 'releases': UV_RELEASES,
        'sums_by_triple': sums_by_triple,
    }, error_cls=PinsError)


def load_indexes(keyring: str) -> tuple[dict[str, list[dict[str, str]]], dict]:
    indexes, record = {}, {}
    for suite in APT_SUITES:
        inrelease = fetch_bytes(f'{PORTS_ARCHIVE}/dists/{suite}/InRelease')
        debs.verify_inrelease(inrelease, keyring)
        path = f'{APT_COMPONENT}/binary-{APT_ARCHITECTURE}/Packages.xz'
        sha256, size = debs.inrelease_sha256(inrelease)[path]
        data = fetch_bytes(f'{PORTS_ARCHIVE}/dists/{suite}/{APT_COMPONENT}/binary-{APT_ARCHITECTURE}/'
                           f'by-hash/SHA256/{sha256}')
        record[suite] = _call_rust('android.plan_pin_assets', {
            'kind': 'inrelease_record', 'inrelease_text': inrelease.decode('utf-8'),
            'suite': suite, 'index_path': path, 'expected_sha256': sha256,
            'expected_size': size, 'data_b64': base64.b64encode(data).decode('ascii'),
        }, error_cls=PinsError)
        indexes[suite] = debs.load_packages_index(data)
    return indexes, record


def resolve_apt(requested: list[str], base_tarball: Path) -> dict:
    with tarfile.open(base_tarball) as base:
        status = base.extractfile('var/lib/dpkg/status').read().decode('utf-8')
        keyring_bytes = base.extractfile(BASE_KEYRING).read()
    with tempfile.NamedTemporaryFile(suffix='.gpg') as keyring:
        keyring.write(keyring_bytes)
        keyring.flush()
        indexes, suites = load_indexes(keyring.name)
    return _call_rust(
        'android.resolve_apt_updates',
        {
            'requested': requested,
            'status_text': status,
            'indexes': indexes,
            'suites': suites,
            'archive': PORTS_ARCHIVE,
            'architecture': APT_ARCHITECTURE,
            'component': APT_COMPONENT,
        },
        error_cls=debs.ArchiveError,
    )


def resolve_pins(current: dict, cache: Path, keyring: str) -> dict:
    """Refresh every SHA-256 for the versions ``current`` names."""
    ubuntu = resolve_ubuntu_base(current['ubuntu_base']['version'], keyring)
    base_tarball = fetch_pinned(ubuntu['url'], ubuntu['sha256'], None, cache)
    pbs = current['python_build_standalone']
    return {
        'format': PINS_FORMAT,
        'ubuntu_base': ubuntu,
        'apt': resolve_apt(current['apt']['requested'], base_tarball),
        'python_build_standalone': resolve_pbs(pbs['release'], pbs['version']),
        'uv': resolve_uv(current['uv']['version']),
    }
