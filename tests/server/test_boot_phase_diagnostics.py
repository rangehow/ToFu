"""A latched startup phase must log WHERE it failed, not only what.

A shipped Windows build reported ``phase 5/9 Storage recovery:
UnicodeDecodeError: 'gbk' codec can't decode byte 0x94 in position 24637``.
The message names the exception but not the file, so the user's diagnostics
could not identify the failing read at all. The latched error is a permanent
record of a process that stays up, so it must carry the traceback.
"""

from __future__ import annotations

import asyncio
import logging
import threading

import pytest

pytestmark = pytest.mark.unit


def _runner(app, callback):
    from lib.production_lifecycle import BootPhase, BootRunner

    return BootRunner(
        app, phase_total=1, inline_phases=(),
        background_phases=(BootPhase(1, 'storage_recovery', 'Storage recovery',
                                     callback),),
        stop_event=threading.Event(), logger=logging.getLogger('tofu.boot.spec'),
        boot=lambda *args: None)


def test_a_latched_phase_failure_logs_its_traceback(caplog):
    from quart import Quart

    async def refuse():
        raise UnicodeDecodeError('gbk', b'x\x94', 0, 1, 'illegal multibyte sequence')

    async def exercise():
        runner = _runner(Quart(__name__), refuse)
        await runner.run_inline()
        runner.start_background()
        await runner.wait_done()

    with caplog.at_level(logging.ERROR, logger='tofu.boot.spec'):
        asyncio.run(exercise())

    latched = [r for r in caplog.records if 'failed permanently' in r.getMessage()]
    assert latched, 'the phase failure was not logged'
    assert latched[0].exc_info, (
        'the latched phase error must carry exc_info so the shipped log names '
        'the failing read')
    assert 'UnicodeDecodeError' in latched[0].getMessage()


def test_the_raised_phase_exception_keeps_its_own_traceback():
    """The runner must not mask the original error behind a boot wrapper."""
    from quart import Quart

    async def refuse():
        raise UnicodeDecodeError('gbk', b'x\x94', 0, 1, 'illegal multibyte sequence')

    async def exercise():
        runner = _runner(Quart(__name__), refuse)
        await runner.run_inline()
        runner.start_background()
        await runner.wait_done()
        return runner

    runner = asyncio.run(exercise())
    assert runner.status == 'failed'
    assert 'UnicodeDecodeError' in runner.snapshot()['error']
