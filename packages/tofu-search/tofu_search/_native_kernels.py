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
"""

import importlib
import sys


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
else:
    native = None
