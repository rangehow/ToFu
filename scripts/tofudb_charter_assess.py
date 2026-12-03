#!/usr/bin/env python3
"""Assess retained storage receipts, never run a benchmark or touch a database.

Authority: contracts/storage_performance_charter_v1.json. Reuses the evidence
catalog's bounded, duplicate-key rejecting reader and immutable output owner,
and the conversation harness's provenance and capacity assessors.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.tofudb_workloads.result_evidence import compare_results  # noqa: E402
from scripts.db_performance_catalog import CatalogError, canonical, immutable_write, parse, read_bytes  # noqa: E402

POLICY_PATH = ROOT / 'contracts/storage_performance_charter_v1.json'
POLICY = json.loads(POLICY_PATH.read_text(encoding='utf-8'))
CERTIFICATION = json.loads((ROOT / 'contracts/storage_harness_certification_v1.json').read_text(encoding='utf-8'))
FORMAT = 'tofu.storage-charter-assessment/v1'
MAX_REPORTS = 64
STATUSES = ('FAIL', 'INCOMPARABLE', 'INSUFFICIENT', 'HISTORICAL', 'PASS')


def _call(op: str, payload: dict, *, sanitize: bool = False):
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(f'scripts.tofudb_charter_assess.{op}', payload, sanitize=sanitize)
    except _ops_rust_bridge.RustRpcError as exc:
        if exc.error_type == 'CatalogError':
            raise CatalogError(exc.message) from None
        raise


def _prequalify_provenance(report, current_sources) -> dict:
    from benchmarks.conversation_provenance import qualify_provenance
    measurement = report.get('measurement') if isinstance(report, dict) else None
    provenance = measurement.get('provenance') if isinstance(measurement, dict) else None
    if not isinstance(provenance, dict):
        return {}
    auth, native_sha = authority(report), measurement.get('native_binary_sha256')
    return {
        engine: qualify_provenance(
            receipt, backend=engine, authority=auth if engine == 'tofudb' else {'backend': engine},
            binary_sha256=native_sha if engine == 'tofudb' else None, current_sources=current_sources,
        )
        for engine in POLICY['required_engines']
        if isinstance(receipt := provenance.get(engine), dict)
    }


def _eval_conversations(reports, current_sources) -> list[dict]:
    if not reports:
        return []
    from benchmarks.conversation_compare import compare
    from benchmarks.conversation_acceptance import assess as assess_leg
    evals = []
    for report in reports:
        legs, fs = (report.get('legs'), report.get('filesystem')) if isinstance(report, dict) else (None, None)
        valid_kind = isinstance(fs, str) and (fs.startswith('fuse') or fs in {'xfs', 'ext4', 'btrfs', 'apfs', 'ntfs', 'tmpfs'})
        if (valid_kind and isinstance(legs, list) and 0 < len(legs) <= 128
                and all(isinstance(leg, dict) and isinstance(leg.get('report'), dict) and leg.get('backend') in ('tofudb', 'sqlite')
                        and type(leg.get('repeat')) is int and 0 <= leg['repeat'] < 64 for leg in legs)):
            evals.append({'assessed': compare(legs, max(leg['repeat'] for leg in legs) + 1, fs, current_sources=current_sources),
                          'checks': [assess_leg(leg['report'], current_sources=current_sources) for leg in legs]})
        else:
            evals.append({})
    return evals


def _strip_evidence(row):
    return {k: v for k, v in row.items() if k not in ('samples_ms', 'result_evidence')} if isinstance(row, dict) else row


def combine(statuses): return _call('combine', {'statuses': list(statuses)})
def cell(status, reasons=(), **fields): return {'status': status, 'reasons': list(reasons), **fields}
def volume(report): return _call('volume', {'report': report})
def authority(report): return _call('authority', {'report': report})
def qualify(report, current_sources): return _call('qualify', {'report': report, 'policy': POLICY, 'provenance_qualifications': _prequalify_provenance(report, current_sources)})
def cohort_quality(reports, qualifications): return _call('cohort_quality', {'reports': reports, 'policy': POLICY, 'qualifications': [qualifications[id(r)] for r in reports]})
def metric_value(row, name): return _call('metric_value', {'row': row, 'name': name})
def footprint_cell(reports, quality): return _call('footprint_cell', {'reports': reports, 'quality': quality, 'minimum_tail_samples': CERTIFICATION['minimum_tail_samples']})
def capacity_cell(reports, current_sources): return _call('capacity_cell', {'reports': reports, 'policy': POLICY, 'evals': _eval_conversations(reports, current_sources)})
def agreement(passes): return _call('agreement', {'passes': list(passes)})
def verdict(status, reasons=(), observations=()): return _call('verdict', {'status': status, 'reasons': list(reasons), 'observations': list(observations)})
def witness_join_reasons(report, witness, baseline): return _call('witness_join_reasons', {'report': report, 'witness': witness, 'baseline': baseline})
def failed_legs(witnesses, baseline): return _call('failed_legs', {'witnesses': witnesses, 'baseline': baseline})
def history_rule(witnesses, spec, definition): return _call('history_rule', {'witnesses': witnesses, 'spec': spec, 'definition': definition})
def recovery_state(entry): return tuple(_call('recovery_state', {'entry': entry}))
def recovery_rule(witnesses, spec, definition): return _call('recovery_rule', {'witnesses': witnesses, 'spec': spec, 'definition': definition})
def distracted_rule(witnesses, spec, definition): return _call('distracted_rule', {'witnesses': witnesses, 'spec': spec, 'definition': definition, 'minimum_tail_samples': CERTIFICATION['minimum_tail_samples']})
def horizontal_rule(witnesses, spec, definition): return _call('horizontal_rule', {'witnesses': witnesses, 'spec': spec, 'definition': definition})
def validate_operation(report): _call('validate_operation', {'report': report})
def markdown(result): return _call('markdown', {'result': result})


WITNESS_RULES = {'history_sweep': history_rule, 'volume_recovery': recovery_rule,
                 'distracted_cohorts': distracted_rule, 'horizontal_scaling': horizontal_rule}


def number(value):
    try:
        return _call('number', {'value': value})
    except (TypeError, ValueError, OverflowError):
        return False


def metric_cell(reports, quality, workload, metric, baseline, maximum_ratio):
    fidelities, slim = [], []
    for report in reports:
        rows = report.get('workloads', {}).get(workload, {})
        native, control = rows.get('tofudb', {}), rows.get(baseline, {})
        fidelities.append(None if workload == 'footprint' else compare_results({'tofudb': native, baseline: control}, workload=workload))
        slim.append({'measurement': report.get('measurement', {}),
                     'workloads': {workload: {'tofudb': _strip_evidence(native), baseline: _strip_evidence(control)}}})
    return _call('metric_cell', {
        'reports': slim, 'quality': quality, 'workload': workload, 'metric': metric, 'baseline': baseline,
        'maximum_ratio': maximum_ratio, 'minimum_tail_samples': CERTIFICATION['minimum_tail_samples'], 'fidelities': fidelities,
    }, sanitize=True)


def witness_cell(reports, quality, definition):
    return _call('witness_cell', {
        'reports': reports, 'quality': quality, 'definition': definition,
        'minimum_tail_samples': CERTIFICATION['minimum_tail_samples'],
        'fidelity': compare_results({}, workload=definition['witness']['name']),
    })


def assess(reports, *, current_sources):
    if not isinstance(reports, list) or len(reports) > MAX_REPORTS:
        raise CatalogError(f'at most {MAX_REPORTS} report objects are accepted')
    all_workloads = sorted({wl for d in POLICY['dimensions'] for wl in d.get('workloads', [])})
    wl_baselines = {(wl, d['baseline']) for d in POLICY['dimensions']
                    if d.get('kind') not in ('conversation', 'footprint', 'witness')
                    for wl in (all_workloads if d.get('all_workloads') else d.get('workloads', []))}
    prov_quals, metric_fids, conversations = {}, {}, []
    for idx, report in enumerate(reports):
        if not isinstance(report, dict):
            raise CatalogError('receipt must be an object')
        if report.get('schema') == 'tofu.perf_compare.v2':
            prov_quals[str(idx)] = _prequalify_provenance(report, current_sources)
            wls = report.get('workloads')
            if isinstance(wls, dict):
                for wl, base in wl_baselines:
                    rows = wls.get(wl)
                    if isinstance(rows, dict):
                        native, control = rows.get('tofudb', {}), rows.get(base, {})
                        if isinstance(native, dict) and isinstance(control, dict) and not native.get('error') and not control.get('error') and native.get('scope') == control.get('scope'):
                            metric_fids[f'{idx}|{wl}|{base}'] = compare_results({'tofudb': native, base: control}, workload=wl)
        elif report.get('format') == 'tofu.conversation-comparison/v1':
            conversations.append(report)
    witness_fids = {d['witness']['name']: compare_results({}, workload=d['witness']['name']) for d in POLICY['dimensions'] if 'witness' in d}
    try:
        return _call('assess', {
            'reports': reports, 'current_sources': current_sources, 'policy': POLICY, 'certification': CERTIFICATION,
            'policy_sha256': hashlib.sha256(read_bytes(POLICY_PATH)).hexdigest(), 'provenance_qualifications': prov_quals,
            'metric_fidelities': metric_fids, 'witness_fidelities': witness_fids,
            'conversation_evals': _eval_conversations(conversations, current_sources),
        })
    except (TypeError, ValueError) as exc:
        if isinstance(exc, CatalogError):
            raise
        raise CatalogError('receipt is not finite JSON') from exc


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('reports', nargs='*', type=Path)
    parser.add_argument('--json-output', type=Path, help='new immutable JSON output path')
    parser.add_argument('--markdown-output', type=Path, help='new immutable Markdown output path')
    args = parser.parse_args(argv)
    try:
        if len(args.reports) > MAX_REPORTS:
            raise CatalogError(f'at most {MAX_REPORTS} input files')
        from benchmarks.conversation_provenance import capture_sources
        sources = capture_sources()
        result = assess([parse(read_bytes(path)) for path in args.reports], current_sources=sources)
        if capture_sources() != sources:
            raise CatalogError('checkout inputs changed during assessment; rerun on stable inputs')
        if args.json_output:
            immutable_write(args.json_output, canonical(result))
        if args.markdown_output:
            immutable_write(args.markdown_output, markdown(result).encode())
        print(markdown(result), end='')
        return 0 if result['comprehensive_victory'] else 1
    except (CatalogError, OSError, ValueError, TypeError, KeyError) as exc:
        print(f'charter assessment refused: {exc}', file=sys.stderr)
        return 2


if __name__ == '__main__':
    raise SystemExit(main())
