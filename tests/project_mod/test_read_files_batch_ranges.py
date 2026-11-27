"""Independent, exact ordered ranges at the model-facing read_files entry."""

import json
import threading

import pytest

from lib.project_mod.tools import execute_tool
from lib.tasks_pkg.handlers.tool_gateway import _execute_call_batch
from lib.tools.project import READ_FILES_TOOL

pytest_plugins = ['tests._artifact_sidecar']
pytestmark = pytest.mark.unit


def spec(start=None, end=None, path='fixture.txt'):
    result = {'path': path}
    if start is not None:
        result['start_line'] = start
    if end is not None:
        result['end_line'] = end
    return result


CASES = [
    pytest.param([spec(1, 90), spec(124, 176)], id='incident-gap-33'),
    pytest.param([spec(1, 2), spec(4, 5)], id='single-line-gap'),
    pytest.param([spec(1, 2), spec(3, 5)], id='adjacent'),
    pytest.param([spec(1, 4), spec(3, 6)], id='overlap'),
    pytest.param([spec(1, 8), spec(3, 4)], id='contained'),
    pytest.param([spec(5, 7), spec(5, 7)], id='duplicate'),
    pytest.param([spec(80, 85), spec(1, 2), spec(40, 41)], id='out-of-order'),
    pytest.param([spec(None, 2), spec(4, 5)], id='open-start'),
    pytest.param([spec(None, 2)], id='open-start-alone'),
    pytest.param([spec(4)], id='open-end-alone'),
    pytest.param([spec(200, 200)], id='inclusive-eof'),
    pytest.param([spec(1, 2), spec(4)], id='open-end-after-bounded'),
    pytest.param([spec(4), spec(1, 2)], id='open-end-before-bounded'),
    pytest.param([spec(195, 200), spec(201, 210)], id='out-of-bounds-not-hidden'),
    pytest.param([spec(198, 240), spec(1, 2)], id='clipped-end'),
    pytest.param([spec(1, 2), spec(1, 2, 'second.txt'), spec(4, 5)], id='interleaved-paths'),
]


@pytest.fixture
def sources(tmp_path):
    for name in ('fixture.txt', 'second.txt'):
        (tmp_path / name).write_text(''.join(
            f'{name}:LINE_{number:03d}\n' for number in range(1, 201)), encoding='utf-8')
    return tmp_path


def expected(specification):
    path = specification['path']
    start = specification.get('start_line', 1)
    end = min(specification.get('end_line', 200), 200)
    if start > 200:
        return (f'Error: requested line range {start}-{specification.get("end_line", 200)} '
                f'is empty or out of bounds for {path} (200 lines).')
    return (f'File: {path} (lines {start}-{end} of 200)\n'
            + ''.join(f'{path}:LINE_{number:03d}\n' for number in range(start, end + 1)))


def model_read(root, reads, envelope='legacy'):
    task = {
        'id': 'read-range-test', 'convId': '', '_userId': 1,
        '_via_agent_run': True, '_transient': True,
        'status': 'running', 'aborted': False, 'model': 'test', 'events': [],
        'config': {'projectPath': str(root), 'tools': {'resultEnvelope': envelope}},
        'events_lock': threading.Lock(), '_attended': True,
        '_dispatch_heartbeat': 0.0, '_t_last_event': 0.0, 'toolRounds': [],
        '_executable_tool_catalog': [READ_FILES_TOOL],
    }
    calls = [{'id': 'range-read', 'type': 'function', 'function': {
        'name': 'read_files', 'arguments': json.dumps({'reads': reads})}}]
    [receipt] = _execute_call_batch(
        task, calls, cfg={'autoApply': True}, project_path=str(root),
        project_enabled=True, model='test', llm_round=0)
    return receipt


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
@pytest.mark.parametrize('reads', CASES)
def test_model_visible_ranges_and_producer_receipts_are_exact(sources, reads, envelope):
    expected_parts = [expected(item) for item in reads]
    # This is the real parsed model tool pipeline, not a merge-helper test.
    receipt = model_read(sources, reads, envelope)
    assert receipt.canonical is not None
    assert receipt.canonical.text() == '\n\n'.join(expected_parts)
    assert receipt.get('output', receipt.get('error')) == '\n\n'.join(expected_parts)
    # Check the actual dispatched producer receipts, including duplicate paths.
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert len(items) == len(reads), items
    assert [item['index'] for item in items] == list(range(1, len(reads) + 1))
    assert [item['path'] for item in items] == [item['path'] for item in reads]
    assert [item['preview'] for item in items] == expected_parts
    assert [item['status'] for item in items] == [
        'error' if part.startswith('Error:') else 'ok' for part in expected_parts]
    assert raw == '\n\n'.join(expected_parts)


def test_whole_and_ranged_reads_of_same_path_remain_independent(sources):
    reads = [spec(4, 5), {'path': 'fixture.txt'}, spec(1, 2)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert len(items) == 3
    assert items[0]['preview'] == expected(reads[0])
    assert items[1]['preview'].endswith('fixture.txt:LINE_200\n')
    assert items[2]['preview'] == expected(reads[2])
    assert raw == '\n\n'.join(item['preview'] for item in items)
    assert model_read(sources, reads).canonical.text() == raw


def test_multiroot_and_refusals_keep_original_order_and_identity(tmp_path, monkeypatch):
    from collections import OrderedDict
    from lib.project_mod import abs_path_guard, config

    alpha, beta, outside = [tmp_path / name for name in ('alpha', 'beta', 'outside')]
    for root in (alpha, beta, outside):
        root.mkdir()
        (root / 'same.txt').write_text(f'{root.name}-one\n{root.name}-two\n{root.name}-three\n')
    (alpha / 'escape.txt').symlink_to(outside / 'same.txt')
    monkeypatch.setattr(config, '_roots', {})
    monkeypatch.setattr(config, '_conv_roots', OrderedDict())
    monkeypatch.setattr(config, '_conv_primary', {})
    config.set_conv_roots('range-roots', str(alpha), [str(beta)])
    reads = [spec(1, 1, 'alpha:same.txt'), spec(2, 2, 'beta:same.txt'),
             spec(3, 3, 'alpha:same.txt'), {'path': 'alpha:escape.txt'},
             {'path': 'missing:unknown.txt'}, spec(1, 1, 'beta:same.txt')]
    items = []
    token = abs_path_guard.set_restricted(True)
    try:
        raw = execute_tool('read_files', {'reads': reads}, str(alpha), conv_id='range-roots',
                           result_projection_items=items)
    finally:
        abs_path_guard.reset_restricted(token)
    assert len(items) == len(reads)
    assert [item['path'] for item in items] == [item['path'] for item in reads]
    assert [item['index'] for item in items] == list(range(1, len(reads) + 1))
    assert [item['status'] for item in items] == ['ok', 'ok', 'ok', 'error', 'error', 'ok']
    assert 'alpha-one' in items[0]['preview'] and 'alpha-two' not in items[0]['preview']
    assert 'beta-two' in items[1]['preview'] and 'beta-one' not in items[1]['preview']
    assert 'alpha-three' in items[2]['preview']
    assert 'outside-one' not in raw
    assert 'beta-one' in items[5]['preview']


def test_malformed_and_missing_items_do_not_displace_valid_receipts(sources):
    reads = [spec(1, 2), {'malformed': True}, {'path': 'missing.txt'}, spec(4, 5)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert [item['index'] for item in items] == [1, 2, 3, 4]
    assert [item['status'] for item in items] == ['ok', 'error', 'error', 'ok']
    assert items[0]['preview'] == expected(reads[0])
    assert items[1]['path'] == '<invalid read item 2>'
    assert items[2]['path'] == 'missing.txt'
    assert items[3]['preview'] == expected(reads[3])
    assert 'fixture.txt:LINE_004' in raw and 'File not found: missing.txt' in raw


def test_empty_file_error_does_not_hide_later_read(sources):
    (sources / 'empty.txt').write_text('')
    reads = [spec(1, 2), spec(1, 1, 'empty.txt'), spec(4, 5)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert [item['status'] for item in items] == ['ok', 'error', 'ok']
    assert 'out of bounds' in items[1]['preview']
    assert items[2]['preview'] == expected(reads[2])
    assert model_read(sources, reads).canonical.text() == raw


def test_source_recovery_preserves_repeated_paths_and_exact_coverage(tmp_path):
    from lib.tasks_pkg.compaction import _budget
    from lib.tools.result_envelope import split_tool_result_delivery, tool_result_observation

    source = tmp_path / 'large.txt'
    lines = [f'LINE_{n:05d} ' + 'content ' * 12 + '\n' for n in range(1, 4501)]
    source.write_text(''.join(lines))
    reads = [spec(1, 1900, source.name), spec(2500, 4500, source.name)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(tmp_path),
                       result_projection_items=items)
    assert len(raw) > 300_000 and len(items) == 2
    budgeted = _budget.budget_tool_result_v2(
        'read_files', raw, user_id=17, recovery_policy='source',
        projection_items=items, tool_arguments={'reads': reads})
    delivery = split_tool_result_delivery(budgeted)
    view = tool_result_observation(delivery.model_text, delivery.evidence)
    assert budgeted.canonical.text() == raw
    assert view['status'] == 'partial' and view['truncated'] is True
    assert [item['path'] for item in view['items']] == ['large.txt', 'large.txt']
    assert [item['requestedRange'] for item in view['items']] == [
        {'startLine': 1, 'endLine': 1900}, {'startLine': 2500, 'endLine': 4500}]
    assert [item['status'] for item in view['items']] == ['ok', 'ok']
    recovery = view['recovery']
    assert recovery['tool'] == 'read_files'
    narrowed = recovery['arguments']['reads']
    assert len(narrowed) == 2
    for original, selected in zip(reads, narrowed):
        assert selected['path'] == original['path']
        assert original['start_line'] <= selected['start_line'] <= selected['end_line'] <= original['end_line']
    replay_items = []
    replay = execute_tool('read_files', {'reads': narrowed}, str(tmp_path),
                          result_projection_items=replay_items)
    assert len(replay_items) == 2
    for selected, item in zip(narrowed, replay_items):
        start, end = selected['start_line'], selected['end_line']
        header = f'File: large.txt (lines {start}-{end} of 4500)\n'
        assert item['preview'].startswith(header + lines[start - 1])
        assert header + ''.join(lines[start - 1:end]) in replay


def test_large_ranged_read_keeps_artifact_cursor_and_coverage(tmp_path):
    from lib.tasks_pkg.compaction import _budget
    from lib.tools.result_envelope import split_tool_result_delivery, tool_result_observation

    source = tmp_path / 'large.txt'
    source.write_text(''.join(f'LINE_{n:05d} evidence\n' for n in range(1, 4501)))
    reads = [spec(1, 4500, source.name)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(tmp_path),
                       result_projection_items=items)
    assert len(raw) > 80_000 and len(items) == 1
    budgeted = _budget.budget_tool_result_v2(
        'read_files', raw, user_id=17, recovery_policy='artifact',
        projection_items=items, tool_arguments={'reads': reads})
    delivery = split_tool_result_delivery(budgeted)
    view = tool_result_observation(delivery.model_text, delivery.evidence)
    assert view['status'] == 'partial' and view['truncated'] is True
    assert delivery.evidence['viewCoverage'] == 'partial'
    assert delivery.evidence['retentionCoverage'] == 'complete'
    assert view['artifactRef'] and int(view.get('cursor') or 0) >= 0
    assert view['summary'].startswith('File: large.txt (lines 1-4500 of 4500)')
    assert 'LINE_00001 evidence' in view['summary']


def test_repeated_absolute_ranges_do_not_read_the_intervening_line(sources):
    path = str(sources / 'fixture.txt')
    reads = [spec(1, 2, path), spec(4, 5, path)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert len(items) == 2 and all(item['path'] == path for item in items)
    assert 'fixture.txt:LINE_003' not in raw
    assert 'fixture.txt:LINE_001' in items[0]['preview']
    assert 'fixture.txt:LINE_005' in items[1]['preview']
    assert model_read(sources, reads).canonical.text() == raw


def test_absolute_open_ended_and_open_started_ranges_are_exact(sources):
    path = str(sources / 'fixture.txt')
    reads = [spec(None, 2, path), spec(4, None, path)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert len(items) == 2
    assert [item['status'] for item in items] == ['ok', 'ok']
    assert 'lines 1-2 of 200' in items[0]['preview']
    assert 'lines 4-200 of 200' in items[1]['preview']
    assert 'fixture.txt:LINE_003' not in raw
    assert 'fixture.txt:LINE_200' in items[1]['preview']
    assert model_read(sources, reads).canonical.text() == raw


def test_missing_duplicate_occurrence_is_unknown_not_falsely_covered():
    from lib.tools.result_projection import file_read_result_projection_item, normalize_file_read_projection_items

    reads = [spec(1, 2), spec(4, 5), spec(7, 8)]
    # Simulate a producer that returned the first and third but lost the middle
    # occurrence, rather than assuming a path hit covers every range.
    items = [file_read_result_projection_item(index=index, path='fixture.txt',
                result=f'visible {index}', start_line=reads[index - 1]['start_line'],
                end_line=reads[index - 1]['end_line']) for index in (1, 3)]
    normalized = normalize_file_read_projection_items(items, {'reads': reads})
    assert [item['index'] for item in normalized] == [1, 2, 3]
    assert [item['status'] for item in normalized] == ['ok', 'unknown', 'ok']
    assert [item['requestedRange'] for item in normalized] == [
        {'startLine': 1, 'endLine': 2}, {'startLine': 4, 'endLine': 5},
        {'startLine': 7, 'endLine': 8}]
    assert normalized[0]['preview'] == 'visible 1'
    assert normalized[2]['preview'] == 'visible 3'


def test_all_invalid_entries_keep_their_ordered_error_receipts(sources):
    reads = [{'malformed': 1}, 17, {'no_path': True}]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert raw.startswith('Error: read_files received 3 invalid spec(s)')
    assert [item['index'] for item in items] == [1, 2, 3]
    assert [item['status'] for item in items] == ['error', 'error', 'error']
    assert [item['path'] for item in items] == [
        '<invalid read item 1>', '<invalid read item 2>', '<invalid read item 3>']


def test_flat_fields_remain_one_exact_read(sources):
    items = []
    raw = execute_tool('read_files', {'path': 'fixture.txt', 'start_line': 4,
                                      'end_line': 5}, str(sources),
                       result_projection_items=items)
    assert len(items) == 1
    assert items[0]['requestedRange'] == {'startLine': 4, 'endLine': 5}
    assert raw == expected(spec(4, 5))


def test_top_level_path_is_ignored_when_reads_is_present(sources):
    reads = [spec(4, 5)]
    items = []
    raw = execute_tool('read_files', {'path': 'second.txt', 'reads': reads},
                       str(sources), result_projection_items=items)
    assert len(items) == 1 and items[0]['path'] == 'fixture.txt'
    assert raw == expected(reads[0])


def test_stringified_path_repair_does_not_drop_other_requested_entries(sources):
    nested = json.dumps([spec(1, 2, 'second.txt')])
    reads = [spec(1, 2), {'path': nested}, spec(4, 5)]
    items = []
    raw = execute_tool('read_files', {'reads': reads}, str(sources),
                       result_projection_items=items)
    assert len(items) == 3
    assert [item['preview'] for item in items] == [
        expected(reads[0]), expected(spec(1, 2, 'second.txt')), expected(reads[2])]
    assert raw == '\n\n'.join(item['preview'] for item in items)
