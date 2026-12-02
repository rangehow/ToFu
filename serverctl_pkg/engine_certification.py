"""Read and verify storage engine certification records."""
from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

RECORD_FORMAT, RECORD_FILE, BINARY_NAME, LIBRARY_NAME = 'tofu.engine-certification.v1', 'certification.json', 'tofu-db', 'libtofu_db.so'
REQUIRED_CHECKS = ('build', 'certify', 'certify-no-online-background', 'cargo-lib', 'cargo-fastpath', 'ff-native', 'load', 'rollback')


class CertificationRecordInvalid(ValueError):
    """A record directory exists but does not certify its engine."""


@dataclass(frozen=True)
class CertificationRecord:
    directory: Path
    source_sha256: str
    binary: Path
    binary_sha256: str
    library_sha256: str | None
    storage_contract_sha256: str
    commit: str
    certified_utc: str
    operator: str
    @property
    def certification_file(self) -> Path:
        return self.directory / RECORD_FILE
    def summary(self) -> str:
        return _rust_call('serverctl_ec_summary', {'source_sha256': self.source_sha256, 'commit': self.commit, 'certified_utc': self.certified_utc, 'operator': self.operator})


is_sha256 = lambda value: isinstance(value, str) and bool(_rust_call('serverctl_ec_is_sha256', {'value': value}))
certifications_root = lambda root: Path(root) / 'packages/tofu-db/target/engine-certifications'
sha256_file = lambda path: _rust_call('serverctl_ec_sha256_file', {'path': str(path)})
record_directories = lambda root, storage_contract_sha256='*': [Path(p) for p in _rust_call('serverctl_ec_record_directories', {'root': str(root), 'storage_contract_sha256': storage_contract_sha256})]


def record_directory(root: Path, source_sha256: str, storage_contract_sha256: str) -> Path:
    if not isinstance(source_sha256, str) or not isinstance(storage_contract_sha256, str):
        raise ValueError('Engine source and storage contract identities are lowercase SHA-256 digests.')
    return Path(_rust_call('serverctl_ec_record_directory', {'root': str(root), 'source_sha256': source_sha256, 'storage_contract_sha256': storage_contract_sha256}))


def read_record(directory: Path) -> CertificationRecord:
    from serverctl_pkg.native_engine import EnginePreparationError, build_identity
    d = _rust_call('serverctl_ec_read_record_precheck', {'directory': str(Path(directory))})
    binary = Path(d['binary'])
    try:
        if build_identity(binary)['source_sha256'] != d['source_sha256']:
            raise CertificationRecordInvalid('its engine binary reports another source identity')
    except OSError as exc:
        raise CertificationRecordInvalid(f'its engine could not be read: {exc}') from exc
    except EnginePreparationError as exc:
        raise CertificationRecordInvalid(f'its engine could not identify itself: {exc}') from exc
    return CertificationRecord(Path(d['directory']), d['source_sha256'], binary, d['binary_sha256'], d['library_sha256'],
                               d['storage_contract_sha256'], d['commit'], d['certified_utc'], d['operator'])


def passing_record(root: Path, source_sha256: str, storage_contract_sha256: str) -> tuple[CertificationRecord | None, str]:
    try:
        directory = record_directory(root, source_sha256, storage_contract_sha256)
    except ValueError as exc:
        return None, str(exc)
    if not directory.is_dir():
        return None, f'no certification record exists for it with storage contract {storage_contract_sha256[:12]}'
    try:
        return read_record(directory), ''
    except CertificationRecordInvalid as exc:
        return None, f'its certification record {directory} does not verify: {exc}'


def record_for_binary(root: Path, binary_sha256: str, storage_contract_sha256: str) -> CertificationRecord | None:
    for path in _rust_call('serverctl_ec_find_binary_candidates', {'root': str(root), 'binary_sha256': binary_sha256, 'storage_contract_sha256': storage_contract_sha256}):
        try:
            return read_record(Path(path))
        except CertificationRecordInvalid:
            continue
    return None
