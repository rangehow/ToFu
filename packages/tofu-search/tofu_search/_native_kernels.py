"""Native text kernels when this installation ships them.

``tofu_search._native`` is the Rust extension built by ``rust/pyproject.toml``
(maturin). The pure-Python build and a source checkout have no extension; their
modules keep the Python implementations, which are also the parity oracle in
``tests/test_native_parity.py``. A present but unloadable extension is an
installation fault and raises instead of silently selecting the slower path.

The kernels reproduce CPython 3.12.13+ ``html.parser``/``urllib.parse``
behaviour (the interpreter that recorded the corpus golden); 3.12.0-3.12.12
and other minor versions parse malformed documents differently. On those
interpreters the extension is ignored, so the Python implementation remains
the safe path even if a wheel was installed for another interpreter.

The selected backend is recorded once per process: a source copy without the
extension falls back silently, and a deployment cannot otherwise prove which
backend a serving process chose.
"""

import importlib
import logging
import sys

_log = logging.getLogger('tofu_search.native_kernels')
_native_path = None


def supports_python(version_info) -> bool:
    version = tuple(version_info[:3])
    return (3, 12, 13) <= version < (3, 13)


if supports_python(sys.version_info):
    try:
        native = importlib.import_module('tofu_search._native')
    except ModuleNotFoundError as error:
        if error.name != 'tofu_search._native':
            raise
        native = None
        reason = 'extension-absent'
    else:
        _native_path = getattr(native, '__file__', None)
        reason = 'loaded'
else:
    native = None
    reason = 'unsupported-interpreter'

_log.info('[NativeKernels] backend=%s reason=%s interpreter=%s extension=%s',
          'native' if native is not None else 'python',
          reason, sys.version.split()[0], _native_path)
