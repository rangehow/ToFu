"""Retired Python ASGI entrypoint.

The production server is the Rust composition in ``packages/tofu-server`` and
must be started with ``tofu-server serve`` (or the retained exec shim
``python server.py``). Importing this module fails loudly instead of starting a
second Python application behind the Rust entrypoint.

There is deliberately no ``app`` object here: keeping one would leave a
working Python backend path that the migration claims to have retired.
"""
from __future__ import annotations


def _retired() -> None:
    raise RuntimeError(
        'asgi.py is retired: Tofu no longer serves the Python ASGI application. '
        'Run `tofu-server serve` (or `python server.py`, which execs it).'
    )


_retired()
