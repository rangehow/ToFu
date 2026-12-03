"""Cross-DC latency probing — pure I/O measurement, no shared state."""
import os
import random
import threading
import time

from lib.log import get_logger

logger = get_logger(__name__)
_PROBE_TIMEOUT_S = 10.0


def _probe_latency(path, timeout=_PROBE_TIMEOUT_S):
    result, event = [None], threading.Event()

    def _do_probe():
        t0 = time.monotonic()
        try:
            try:
                os.stat(os.path.join(path, f'_latency_probe_{random.randint(100000, 999999)}'))
            except FileNotFoundError as exc:
                logger.debug('[cross_dc] _do_probe caught %s: %s', type(exc).__name__, exc)
            result[0] = time.monotonic() - t0
        except OSError as exc:
            logger.debug('[cross_dc] _do_probe caught %s: %s', type(exc).__name__, exc)
            result[0] = time.monotonic() - t0
        finally:
            event.set()

    threading.Thread(target=_do_probe, daemon=True, name='cross-dc-probe').start()
    if not event.wait(timeout=timeout):
        logger.warning('[CrossDC] Probe timed out for %s (>%.0fs)', path, timeout)
        return None
    return result[0]
