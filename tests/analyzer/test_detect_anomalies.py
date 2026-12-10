"""Executable specification for ``analyzer.detect_anomalies``.

The ``reference_detect_anomalies`` helper below is a literal transcription of
the specification (re-sort every preceding window per event). The optimized
implementation must match it exactly on every input.
"""

from __future__ import annotations

import math
import random
import time

import pytest

from analyzer import detect_anomalies, detect_anomaly_flags


def reference_detect_anomalies(
    events,
    window_size=500,
    percentile=0.95,
    multiplier=3.0,
):
    """Naive, literal implementation of the specification."""
    values = list(events)
    warmup = min(20, window_size)
    anomalies = []
    for index, value in enumerate(values):
        if window_size <= 0 or index < warmup:
            continue
        window = sorted(values[max(0, index - window_size):index])
        length = len(window)
        if not length:
            continue
        rank = min(length - 1, max(0, math.ceil(percentile * length) - 1))
        if value > multiplier * window[rank]:
            anomalies.append(index)
    return anomalies


def test_warmup_events_are_never_flagged():
    # The huge value at index 5 is still warm-up; the identical value at index
    # 20 is the first event allowed to be flagged.
    events = [1.0] * 40
    events[5] = 1000.0
    events[20] = 1000.0

    anomalies = detect_anomalies(events, window_size=100, percentile=0.95, multiplier=3.0)

    assert 5 not in anomalies
    assert 20 in anomalies


def test_event_is_not_part_of_its_own_window():
    # With the current event incorrectly included, a percentile of 1.0 would
    # select the spike itself and suppress the alert. The preceding window is
    # all ones, so the spike must be flagged.
    events = [1.0] * 5 + [1_000_000.0]

    anomalies = detect_anomalies(events, window_size=5, percentile=1.0, multiplier=2.0)

    assert anomalies == [5]


def test_nearest_rank_uses_ceil_and_strict_comparison():
    # Warm-up is min(20, 5) = 5; index 5 has window [1, 2, 3, 4, 5].
    events = [1.0, 2.0, 3.0, 4.0, 5.0, 30.0, 30.0]

    # p=0.5, L=5 -> ceil(2.5)-1 = 2 -> w[2] = 3.
    # The value equals the threshold exactly at index 5 (3*10 = 30) and must
    # NOT be flagged. At index 6 the window is [2, 3, 4, 5, 30], so w[2] = 4
    # and 30 < 40.
    assert detect_anomalies(events, window_size=5, percentile=0.5, multiplier=10.0) == []

    # threshold 3*9 = 27 < 30 at index 5; index 6 has threshold 4*9 = 36 > 30.
    assert detect_anomalies(events, window_size=5, percentile=0.5, multiplier=9.0) == [5]


def test_warmup_boundary_tracks_window_size():
    # window_size < WARMUP_EVENTS shifts the warm-up boundary down to it.
    events = [1.0, 1.0, 1.0, 100.0]
    anomalies = detect_anomalies(events, window_size=3, percentile=1.0, multiplier=2.0)
    assert anomalies == [3]

    # window_size=19 -> warm-up indices 0..18, so index 19 is evaluated.
    events = [1.0] * 20 + [100.0]
    assert detect_anomalies(events, window_size=19, percentile=1.0, multiplier=2.0) == [19, 20]

    # window_size>=20 -> warm-up indices 0..19, so index 19 stays clean.
    assert detect_anomalies(events, window_size=20, percentile=1.0, multiplier=2.0) == [20]
    assert detect_anomalies(events, window_size=21, percentile=1.0, multiplier=2.0) == [20]


def test_window_size_one_compares_against_single_predecessor():
    events = [1.0, 5.0, 2.0, 6.0]
    anomalies = detect_anomalies(events, window_size=1, percentile=1.0, multiplier=2.0)
    assert anomalies == [1, 3]


def test_empty_and_zero_window():
    assert detect_anomalies([], window_size=500) == []
    assert detect_anomalies([1.0, 2.0, 3.0], window_size=0) == []
    assert detect_anomaly_flags([], window_size=500) == []


@pytest.mark.parametrize(
    ("window_size", "percentile", "multiplier"),
    [
        (1, 1.0, 2.0),
        (2, 0.5, 3.0),
        (5, 0.9, 1.5),
        (19, 0.95, 3.0),
        (20, 0.95, 3.0),
        (21, 0.0, 1.0),
        (37, 1.0, 1.0),
        (100, 0.5, 2.0),
    ],
)
def test_exact_parity_with_reference_on_adversarial_integer_stream(
    window_size, percentile, multiplier
):
    # Small integer domain produces many duplicate window values, exercising
    # duplicate removal (bisect_left) and nearest-rank tie behavior.
    rng = random.Random(f"{window_size}-{percentile}-{multiplier}")
    events = [rng.randint(0, 20) for _ in range(600)]
    # Inject large spikes and long constant runs.
    events[250:260] = [999] * 10
    events[400:470] = [7] * 70

    expected = reference_detect_anomalies(events, window_size, percentile, multiplier)
    actual = detect_anomalies(events, window_size, percentile, multiplier)

    assert actual == expected


@pytest.mark.parametrize("window_size", [1, 2, 5, 19, 20, 21, 50, 500])
@pytest.mark.parametrize("percentile", [0.0, 0.5, 0.9, 0.95, 1.0])
@pytest.mark.parametrize("multiplier", [1.0, 1.5, 3.0])
def test_exact_parity_with_reference_on_random_floats(window_size, percentile, multiplier):
    rng = random.Random((window_size, percentile, multiplier).__hash__())
    events = [rng.uniform(-100.0, 100.0) for _ in range(1000)]

    expected = reference_detect_anomalies(events, window_size, percentile, multiplier)
    actual = detect_anomalies(events, window_size, percentile, multiplier)

    assert actual == expected


def test_flags_match_indices():
    rng = random.Random(7)
    events = [rng.random() for _ in range(3000)]
    indices = detect_anomalies(events, window_size=100, percentile=0.95, multiplier=3.0)
    flags = detect_anomaly_flags(events, window_size=100, percentile=0.95, multiplier=3.0)

    assert [i for i, flag in enumerate(flags) if flag] == indices


@pytest.mark.serial  # timing budget: run without competing host load
def test_performance_50k_events_window_500():
    rng = random.Random(20261202)
    events = [rng.random() for _ in range(50_000)]

    # Best of three reduces noise from a momentarily loaded host.
    elapsed = min(_timed_run(events) for _ in range(3))

    assert elapsed < 0.5, f"detect_anomalies took {elapsed:.3f}s for 50,000 events"


def _timed_run(events):
    started = time.perf_counter()
    detect_anomalies(events, window_size=500, percentile=0.95, multiplier=3.0)
    return time.perf_counter() - started
