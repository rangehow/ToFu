"""Pure bounded HTTP-probe and file-transfer planning.

Single-path Rust cutover backed by `packages/tofu-project/src/network_probe.rs`.
"""

from lib.project_mod import _rust_bridge

CURL_FILE_ENV_PREFIX = 'env -u SSLKEYLOGFILE -u QLOGDIR -u CURL_MEMDEBUG '


def prepare_network_probe(source):
    """Return complete hardened probe source, else None with no partial exemption."""
    if not source:
        return None
    return _rust_bridge.call('prepare_network_probe', {'source': source})


def prepare_file_transfer(source):
    """Return hardened curl/wget source and its complete local write set, else None."""
    if not source:
        return None
    res = _rust_bridge.call('prepare_file_transfer', {'source': source})
    if res is None:
        return None
    return res[0], tuple((scope, path) for scope, path in res[1])


def transfer_environment_stable(source):
    """Whether no command in *source* can change what a hardened transfer runs."""
    if not source:
        return False
    return bool(_rust_bridge.call('transfer_environment_stable', {'source': source}))


def prepare_file_transfers(source):
    """Harden every qualifying curl/wget command in place, preserving the program."""
    if not source:
        return source or ''
    return _rust_bridge.call('prepare_file_transfers', {'source': source})
