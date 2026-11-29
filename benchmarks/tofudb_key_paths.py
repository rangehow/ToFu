"""Measure the four storage key paths that decide the agent loop's feel.

Entry: CLI. Owners: ``scripts.tofudb_perf_compare`` (engine adapters, durability,
disposable authority) and ``scripts.tofudb_workloads.latency`` (percentiles).
This is a *reference* measurement, not a gate: it records observations and
exits 0 unless the harness itself fails.

Why these four (and only these): the application touches them on every Turn,
every sidebar paint, every swarm round and every working-facts read/write. The
full charter comparison (``scripts/tofudb_perf_compare.py``) covers the whole
operation catalog and the gated win conditions; this script answers "did this
change move the interactive key paths, and by how much" in one reproducible
command, for one engine, on one volume.

Cases (each is a real semantic operation on a disposable authority):

* ``turn.write`` / ``turn.point`` / ``turn.list`` — Turn append and read.
* ``conversation.open`` / ``conversation.list`` / ``turn.snapshot`` —
  conversation projection at a fixed history length.
* ``swarm.round`` / ``swarm.page`` — one swarm round's session + checkpoint
  writes and the roster page read.
* ``facts.put`` / ``facts.get`` / ``facts.list`` — the owner-scoped record
  namespace working facts use.

Reported per case: p50/p95/p99, mean, ops/s and the exact response JSON bytes.
Reported once per run: authority bytes on disk after the history seed and after
the whole run, engine source identity and the durability tier.

Durability: ``--durability strict`` (default) matches the charter's fdatasync
boundary and the sidecar's ``synchronous=FULL``; ``normal`` isolates CPU and
transaction work from a slow volume's sync latency. Numbers from different
tiers never compare. Every case runs one untimed warmup first.

No thresholds, no retries, no tuning knobs: corpus sizes and repeat counts come
from ``--scale`` and are declared here.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.tofudb_workloads.latency import latency_metrics  # noqa: E402

OWNER_ID = 11
TENANT_ID = 7

#: Corpus and repetition sizes. A transcript Turn carries ~1.5 KiB of text,
#: the settled-Turn shape the agent loop writes.
SCALES = {
    'small': {'history_turns': 200, 'rounds': 20, 'repeats': 9,
              'swarm_agents': 4, 'facts': 120},
    'medium': {'history_turns': 800, 'rounds': 40, 'repeats': 15,
               'swarm_agents': 8, 'facts': 400},
}

FORMAT = 'tofudb-key-paths/v1'
TURN_TEXT = 'lorem ipsum dolor sit amet ' * 40


def conversation_create(conv_id: str, now_ms: int = 1_000) -> dict:
    return {'conv_id': conv_id, 'user_id': OWNER_ID, 'title': 'Key paths',
            'settings': {}, 'created_at': now_ms, 'updated_at': now_ms}


def turn_append(conv_id: str, index: int, now_ms: int) -> dict:
    """One settled transcript Turn."""
    return {
        'conversation_id': conv_id, 'user_id': OWNER_ID, 'actor': 'human',
        'status': 'completed',
        'projection': {'content': f'round {index} ' + TURN_TEXT},
        'lane_id': 'main', 'command_id': f'{conv_id}_cmd_{index:06d}',
        'turn_id': f'{conv_id}_turn_{index:06d}', 'created_at': now_ms,
        'now': now_ms,
        'conversation_defaults': {'allowCreate': False, 'title': 'Key paths',
                                  'createdAt': 1_000, 'settings': {}},
    }


def fact_value(index: int) -> dict:
    return {'index': index, 'text': TURN_TEXT, 'weights': [0.5, 1, 2]}


def swarm_session(swarm_key: str, conv_id: str, agents: int, now_ms: int) -> dict:
    return {'swarm_key': swarm_key, 'task_id': 'keypaths-run', 'conv_id': conv_id,
            'specs': [{'agent_id': f'a{agent}'} for agent in range(agents)],
            'config': {'user_id': OWNER_ID}, 'now_ms': now_ms}


def swarm_checkpoint(swarm_key: str, index: int, now_ms: int) -> dict:
    return {'swarm_key': swarm_key, 'agent_id': 'a0', 'status': 'running',
            'checkpoint_id': f'c{index}',
            'messages': [{'role': 'assistant', 'content': f'round {index} ' + TURN_TEXT}],
            'result': {}, 'now_ms': now_ms}


def summarize(samples_ms: list[float], response_jsons: list[int] | None = None) -> dict:
    """Percentile summary plus the exact response size range of one case."""
    if not samples_ms:
        raise ValueError('a case needs at least one sample')
    summary = latency_metrics(samples_ms)
    if response_jsons is not None:
        if len(response_jsons) != len(samples_ms):
            raise ValueError('one response size per sample')
        summary['response_json_bytes'] = {
            'min': min(response_jsons), 'max': max(response_jsons),
            'median': int(statistics.median(response_jsons)),
        }
    return summary


def _json_size(value) -> int:
    return len(json.dumps(value, ensure_ascii=False, separators=(',', ':')))


def _directory_bytes(path: Path) -> int:
    total = 0
    for base, _directories, files in os.walk(path):
        for name in files:
            try:
                total += os.stat(os.path.join(base, name)).st_size
            except OSError:
                continue
    return total


def _digest(path: Path) -> str:
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def measure_case(engine, operation: str, payloads, *, command: bool,
                 repeats: int) -> dict:
    """Time ``operation`` over ``payloads`` (one warmup, then ``repeats`` samples).

    ``payloads`` is either one payload (replayed) or a callable index -> payload
    for cases whose writes must advance.
    """
    if repeats < 1:
        raise ValueError('a case needs at least one repeat')
    factory = payloads if callable(payloads) else (lambda _index: payloads)
    engine.execute(operation, factory(0), command)  # untimed warmup
    samples: list[float] = []
    sizes: list[int] = []
    for index in range(1, repeats + 1):
        began = time.perf_counter_ns()
        value = engine.execute(operation, factory(index), command)
        samples.append((time.perf_counter_ns() - began) / 1e6)
        sizes.append(_json_size(value))
    return summarize(samples, sizes)


def measure(engine, scale: dict) -> dict:
    """Run every case once on one live adapter; return ``cases`` + growth."""
    cases: dict[str, dict] = {}
    authority_bytes: dict[str, int] = {}
    conversation = 'keypaths'
    swarm_key = 'keypaths-swarm'

    engine.execute('conversation.create', conversation_create(conversation), True)

    # Turn write: one settled Turn per commit, the agent loop's hot write.
    cases['turn.write'] = measure_case(
        engine, 'turn.append_settled',
        lambda index: turn_append(conversation, index, 2_000 + index),
        command=True, repeats=scale['repeats'])
    # ``turn.write`` consumed warmup turn 0 and sampled turns 1..repeats.
    for index in range(scale['repeats'] + 1, scale['history_turns']):
        engine.execute('turn.append_settled',
                       turn_append(conversation, index, 2_000 + index), True)
    authority_bytes['after_history_seed'] = _directory_bytes(engine.authority_path())

    cases['turn.point'] = measure_case(engine, 'turn.get', {
        'conversation_id': conversation, 'user_id': OWNER_ID,
        'turn_id': f'{conversation}_turn_000004'}, command=False,
        repeats=scale['repeats'])
    cases['turn.list'] = measure_case(engine, 'turn.list', {
        'conversation_id': conversation, 'user_id': OWNER_ID}, command=False,
        repeats=scale['repeats'])
    cases['conversation.open'] = measure_case(engine, 'conversation.get', {
        'conv_id': conversation, 'user_id': OWNER_ID}, command=False,
        repeats=scale['repeats'])
    cases['conversation.list'] = measure_case(engine, 'conversation.list', {
        'user_id': OWNER_ID, 'limit': 50}, command=False, repeats=scale['repeats'])
    cases['turn.snapshot'] = measure_case(engine, 'turn.sync.snapshot', {
        'conversation_id': conversation, 'user_id': OWNER_ID,
        'turn_limit': 64}, command=False, repeats=scale['repeats'])

    # Swarm lifecycle: one round writes the session + a child checkpoint, then
    # reads the roster page; ids advance so every round is a real write.
    engine.execute('swarm.session.save',
                   swarm_session(swarm_key, conversation, scale['swarm_agents'], 10_000), True)
    engine.execute('swarm.agent.save', swarm_checkpoint(swarm_key, 0, 11_000), True)
    round_samples: list[float] = []
    for index in range(1, scale['rounds'] + 1):
        began = time.perf_counter_ns()
        engine.execute('swarm.session.save',
                       swarm_session(swarm_key, conversation, scale['swarm_agents'],
                                     10_000 + index), True)
        engine.execute('swarm.agent.save', swarm_checkpoint(swarm_key, index, 11_000 + index), True)
        engine.execute('swarm.agents.page', {'swarm_key': swarm_key}, False)
        round_samples.append((time.perf_counter_ns() - began) / 1e6)
    cases['swarm.round'] = summarize(round_samples)
    cases['swarm.page'] = measure_case(engine, 'swarm.agents.page',
                                       {'swarm_key': swarm_key}, command=False,
                                       repeats=scale['repeats'])

    # Working facts: an owner-scoped record namespace.
    cases['facts.put'] = measure_case(
        engine, 'record.put',
        lambda index: {'namespace': 'facts', 'key': f'fact-{index:06d}',
                       'value': fact_value(index)},
        command=True, repeats=scale['repeats'])
    cases['facts.get'] = measure_case(engine, 'record.get',
                                      {'namespace': 'facts', 'key': 'fact-000004'},
                                      command=False, repeats=scale['repeats'])
    for index in range(scale['facts']):
        engine.execute('record.put', {'namespace': 'facts', 'key': f'fact-{index:06d}',
                                      'value': fact_value(index)}, True)
    cases['facts.list'] = measure_case(engine, 'record.list', {'namespace': 'facts'},
                                       command=False, repeats=scale['repeats'])
    authority_bytes['after_run'] = _directory_bytes(engine.authority_path())
    return {'cases': cases, 'authority_bytes': authority_bytes}


def render(receipt: dict) -> str:
    source = (receipt.get('engine_source_sha256') or '')[:12]
    lines = [f"engine={receipt['engine']} durability={receipt['durability']} "
             f"scale={receipt['scale']} source={source}"]
    for name, row in receipt['cases'].items():
        lines.append(
            f"{name:20s} p50={row['p50_ms']:9.3f}ms p95={row['p95_ms']:9.3f}ms "
            f"p99={row['p99_ms']:9.3f}ms ops/s={row['ops_per_sec']:9.1f}")
    for name, value in receipt['authority_bytes'].items():
        lines.append(f"authority bytes {name:22s} {value}")
    return '\n'.join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--binary', type=Path,
                        help='tofu-db executable (required for --engine tofudb)')
    parser.add_argument('--engine', choices=('tofudb', 'sqlite'), default='tofudb')
    parser.add_argument('--native-client', choices=('wire', 'application'),
                        default='wire')
    parser.add_argument('--durability', choices=('strict', 'normal'), default='strict')
    parser.add_argument('--scale', choices=tuple(SCALES), default='small')
    parser.add_argument('--authority-dir-parent', type=Path, default=None,
                        help='disposable parent for the authority (measure a real volume)')
    parser.add_argument('--output', type=Path, default=None)
    args = parser.parse_args(argv)
    if args.engine == 'tofudb' and args.binary is None:
        parser.error('--binary is required for --engine tofudb')
    if os.environ.get('TOFU_DB_REQUEST_PROFILE_EVERY', '0') not in ('', '0'):
        parser.error('timing requires request profiling disabled')
    from scripts.tofudb_perf_compare import LegacyEngine, TofuDbEngine
    engine = (TofuDbEngine(args.binary, durability=args.durability,
                           client_mode=args.native_client,
                           authority_dir_parent=args.authority_dir_parent)
              if args.engine == 'tofudb'
              else LegacyEngine('sqlite', authority_dir_parent=args.authority_dir_parent))
    receipt = {'format': FORMAT, 'engine': args.engine, 'scale': args.scale,
               'durability': args.durability, 'native_client': args.native_client,
               'python_executable': sys.executable,
               'benchmark_sha256': _digest(Path(__file__)),
               'engine_source_sha256': '', 'engine_version': '',
               'cases': {}, 'authority_bytes': {}}
    engine.start()
    try:
        receipt['authority_bytes']['after_start'] = _directory_bytes(engine.authority_path())
        receipt.update(measure(engine, SCALES[args.scale]))
    finally:
        engine.stop()
    identity = getattr(engine, '_build_identity', None) or {}
    receipt['engine_source_sha256'] = identity.get('source_sha256', '')
    receipt['engine_version'] = identity.get('version', '')
    receipt['client_retries'] = int(getattr(engine, 'client_retries', 0))
    if receipt['client_retries']:
        raise SystemExit('unexpected retry during a key-path measurement')
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(receipt, ensure_ascii=False, indent=2) + '\n')
    print(render(receipt))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())