"""A storage engine never opens a block store whose on-disk features it cannot read."""
from __future__ import annotations

import argparse
from pathlib import Path
import sys

from serverctl_pkg._rust_bridge import call as _rust_call
from serverctl_pkg.native_engine import EngineAdmissionRefusedError, build_identity

BLOCK_STORE_ROOTS = ('tofudb-authority', 'projections/tofudb-search', 'backups/tofudb/closed')


class EngineStoreFeaturesRefusedError(EngineAdmissionRefusedError):
    def __init__(self, message: str, decision: dict):
        super().__init__(message)
        self.decision = decision


def _semantics():
    from lib.storage import generated_v2_semantics
    return generated_v2_semantics


declared = lambda: dict(getattr(_semantics(), 'NATIVE_STORE_FEATURES', None) or {})
build_info_key = lambda: getattr(_semantics(), 'NATIVE_STORE_FEATURES_BUILD_INFO_KEY', 'store_features')
present = lambda data_dir, features: _rust_call('serverctl_sf_present', {'data_dir': str(data_dir), 'features': dict(features)})


def data_dir_for(root: Path) -> Path:
    if (in_tree := Path(root) / 'data').is_dir():
        return in_tree
    from lib.runtime.runtime_paths import data_root
    return Path(data_root())


def engine_features(binary: Path) -> tuple[dict, frozenset[str] | None]:
    info = build_identity(Path(binary))
    try:
        listed = _rust_call('serverctl_sf_engine_features_validate', {'binary': str(binary), 'info': info, 'key': build_info_key()}).get('listed')
    except RuntimeError as exc:
        raise EngineAdmissionRefusedError(str(exc)) from exc
    return info, None if listed is None else frozenset(listed)


def require_readable(binary: Path, data_dir: Path, *, door: str) -> None:
    if not (used := present(data_dir, declared())):
        return
    info, listed = engine_features(binary)
    res = _rust_call('serverctl_sf_check_readable', {'binary': str(binary), 'data_dir': str(data_dir), 'door': door,
                                                     'used': used, 'listed': sorted(listed) if listed is not None else [], 'info': info})
    if res.get('ok'):
        return
    from lib.log import audit_log
    audit_log('storage_engine.store_features_refused', door=door, binary=str(binary), source_sha256=res['source_sha256'],
              missing=res['missing'], markers=res['markers'], data_dir=str(data_dir))
    raise EngineStoreFeaturesRefusedError(res['message'], res['decision'])


def check_engine(binary: Path) -> list[str]:
    try:
        _info, listed = engine_features(binary)
    except EngineAdmissionRefusedError as err:
        return [str(err)]
    return _rust_call('serverctl_sf_check_engine', {'binary': str(binary), 'key': build_info_key(),
                                                    'declared': list(declared()), 'listed': None if listed is None else sorted(listed)})


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(prog='python3 -m serverctl_pkg.store_features', description='Release check for the store-feature guard')
    p.add_subparsers(dest='command', required=True).add_parser('check-engine').add_argument('binary', type=Path)
    a = p.parse_args(argv)
    if problems := check_engine(a.binary):
        for prob in problems:
            print(f'store_features: release check FAILED: {prob}', file=sys.stderr)
        return 1
    print(f"store_features: {a.binary} lists every declared store feature ({', '.join(sorted(declared())) or 'none declared'})")
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
