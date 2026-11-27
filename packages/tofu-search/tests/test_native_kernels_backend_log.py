"""The native loader must say which backend it selected.

Deployment verification cannot see a process's ``sys.modules`` or bindings, and
a source copy without the extension silently falls back to Python. One import-
time record naming the selected backend, the interpreter and the extension file
makes that choice observable in the owning process's own log.
"""
import importlib
import logging
import sys

import pytest

pytestmark = pytest.mark.unit

LOGGER = 'tofu_search.native_kernels'


def _reload_with_capture():
    module = importlib.import_module('tofu_search._native_kernels')
    records = []

    class Capture(logging.Handler):
        def emit(self, record):
            records.append(record)

    logger = logging.getLogger(LOGGER)
    handler = Capture()
    previous = logger.level
    logger.addHandler(handler)
    logger.setLevel(logging.INFO)
    try:
        return importlib.reload(module), records
    finally:
        logger.removeHandler(handler)
        logger.setLevel(previous)


def test_loader_records_selected_backend_and_interpreter():
    module, records = _reload_with_capture()
    messages = [record.getMessage() for record in records if record.name == LOGGER]
    assert messages, f'{LOGGER} recorded no backend selection'
    text = ' '.join(messages)
    expected = 'native' if module.native is not None else 'python'
    assert f'backend={expected}' in text, text
    assert sys.version.split()[0] in text, text


def test_loaded_backend_names_the_extension_file():
    module, records = _reload_with_capture()
    text = ' '.join(record.getMessage() for record in records if record.name == LOGGER)
    if module.native is None:
        pytest.skip('pure-Python installation: no extension to name')
    assert module.native.__file__ in text, text
