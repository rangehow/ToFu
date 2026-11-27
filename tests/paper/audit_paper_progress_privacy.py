"""Explicit-only, offline audit of a pinned Paper producer snapshot.

This file is deliberately not named ``test_*.py`` and defines no pytest tests.
Invoke it with --snapshot and --blob. The old-candidate red control is selected
with --original-only; the same original assertions are also run in the full audit.
No real provider, browser, credential store, user record, socket or DNS is used.
"""

from __future__ import annotations


def main():
    import argparse
    import copy
    import hashlib
    import itertools
    import json
    import logging
    import os
    import socket
    import sys
    import threading
    import unittest
    from collections import Counter
    from contextlib import contextmanager
    from pathlib import Path
    from unittest.mock import patch

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--snapshot', required=True, help='Exact isolated Git archive root')
    parser.add_argument('--blob', required=True, help='Expected Git blob id for lib/paper/tools.py')
    parser.add_argument('--original-only', action='store_true', help='Run the preserved earlier red control only')
    args = parser.parse_args()
    snapshot = Path(args.snapshot).resolve()
    own_script = Path(__file__).resolve()
    shared = next((parent for parent in own_script.parents if parent.name == 'ToFu'), None)
    if shared is None:
        raise RuntimeError('Cannot identify the shared checkout boundary; refusing the audit')
    source = (snapshot / 'lib/paper/tools.py').read_bytes()
    blob = hashlib.sha1(b'blob ' + str(len(source)).encode('ascii') + b'\0' + source).hexdigest()
    if blob != args.blob:
        raise RuntimeError('Snapshot producer blob does not match the requested pin')

    blocked = []

    def fence(event, event_args):
        if event in {'socket.connect', 'socket.bind', 'socket.getaddrinfo',
                     'socket.gethostbyname', 'socket.gethostbyaddr', 'socket.getnameinfo'}:
            blocked.append(event)
            raise AssertionError('Socket/DNS disabled in synthetic audit')
        if event != 'open' or not event_args or not isinstance(event_args[0], (str, bytes, os.PathLike)):
            return
        path = Path(os.fsdecode(event_args[0])).resolve()
        if path.name == '.env' or path.name.startswith('.env.'):
            raise AssertionError('dotenv access disabled in synthetic audit')
        if path == own_script:
            return  # unittest may read its own source while formatting a failure
        for name in ('data', 'logs', 'uploads', 'output'):
            try:
                path.relative_to(shared / name)
            except ValueError:
                continue
            raise AssertionError('Shared runtime data disabled in synthetic audit')

    sys.addaudithook(fence)
    socket.has_ipv6 = False  # avoid a third-party import-time local bind probe

    def no_dns(*_args, **_kwargs):
        blocked.append('dns')
        raise AssertionError('DNS disabled in synthetic audit')

    for name in ('getaddrinfo', 'gethostbyname', 'gethostbyname_ex', 'gethostbyaddr', 'getnameinfo'):
        setattr(socket, name, no_dns)
    logging.disable(logging.CRITICAL)
    sys.path.insert(0, str(snapshot))

    import lib
    if not str(Path(lib.__file__).resolve()).startswith(str(snapshot) + os.sep):
        raise RuntimeError('Python imported the wrong lib checkout')
    from lib.agent_core import push, task_abort_signal
    from lib.paper import recommend_runtime, report_runtime, tools
    from lib.tool_results import credential_redaction

    print('Pinned producer blob:', blob, 'snapshot import:', True, flush=True)
    known_value = 'SYNTHETIC_KNOWN_84db34'
    markers = ('SYNTH_CODE', 'SYNTH_STATE', 'SYNTH_FRAGMENT', 'SYNTH_USER',
               'SYNTH_PASS', known_value, 'SYNTH_FAILED', 'synthetic_unknown_reason')
    known = credential_redaction.KnownCredentialRedactor.build([('synthetic', known_value)])
    assert known.contains(known_value) and known_value not in known.redact(known_value)
    _, documents = tools.freeze_paper_tool_epoch(tools.build_research_tool_schemas())
    unique = itertools.count()

    class FakeProvider:
        def __init__(self, *, diagnostics=None, entered=None, release=None):
            self.calls = []
            self.lock = threading.Lock()
            self.diagnostics = diagnostics or {}
            self.entered = entered
            self.release = release

        def search(self, query, question, freshness, vertical='auto'):
            with self.lock:
                self.calls.append(('search', query, question, freshness, vertical))
            if self.entered is not None:
                self.entered.set()
                if not self.release.wait(10):
                    raise RuntimeError('Synthetic gate did not release')
            if 'force_failure' in query:
                raise RuntimeError('Synthetic provider failure')
            if query in self.diagnostics:
                return ([], self.diagnostics[query], None, None)
            return ([{'title': 'Synthetic result'}], None, None, None)

        def fetch(self, url, question, fetch_reason=''):
            with self.lock:
                self.calls.append(('fetch', url, question, fetch_reason))
            if self.entered is not None:
                self.entered.set()
                if not self.release.wait(10):
                    raise RuntimeError('Synthetic gate did not release')
            failed = 'force_failure' in url or '/fail?' in url
            return {'url': url, 'page_content': None if failed else 'synthetic',
                    'is_pdf': False, 'raw_chars': 9, 'filtered_chars': 9,
                    'error_msg': 'synthetic failure' if failed else None}

        def backend(self):
            return tools.PaperSearchBackend(
                web_search_one=self.search, fetch_url_one=self.fetch,
                format_search_response=lambda *_a, **_kw: 'synthetic result',
                format_search_display=lambda rows: [dict(row) for row in rows],
                format_fetch_display=lambda item, _short: {'url': item['url']},
                vertical_header_for_llm=lambda _value: '',
                vertical_to_sse_payload=lambda _value: None)

    @contextmanager
    def fake_boundaries(provider):
        frames = []
        frame_lock = threading.Lock()

        def capture(channel, task_id, event, *, user_id, **_kwargs):
            with frame_lock:
                frames.append((channel, task_id, user_id, copy.deepcopy(event)))

        with patch.object(tools, 'load_paper_search_backend', return_value=provider.backend()), \
             patch.object(credential_redaction, 'known_credential_redactor', return_value=known), \
             patch.object(task_abort_signal, 'ensure_watcher', return_value=None), \
             patch.object(push, 'push_event', side_effect=capture):
            yield frames

    def new_execution(lane, owner, tool_name, arguments, *, stopped=False, denied=False):
        number = next(unique)
        task_id = f'synthetic-{lane}-{owner}-{number}'
        call_id = f'call-{lane}-{owner}-{number}'
        runtime = report_runtime._report_runtime if lane == 'paper' else recommend_runtime._recommend_runtime
        task = runtime.create(user_id=owner, task_id=task_id)
        fields = {'task_id': task_id}
        if lane == 'paper':
            fields.update(round_counter=0, tool_rounds=[])
        runtime.update_fields(task_id, fields=fields)
        if stopped:
            task['abort_event'].set()
        selected = {} if denied else documents
        messages = []
        budget = tools.PaperToolResultBudgetV2(owner_user_id=0)
        if lane == 'paper':
            execute = tools.make_paper_task_tool_executor(
                task, messages, user_question=f'synthetic-owner-{owner}',
                abort_signal=task['abort_event'],
                exec_shim={'_toolContractDocumentsByName': selected},
                result_budget=budget, paper_tool_executor=tools.execute_paper_tool,
                on_tool_event=lambda event: report_runtime._append_report_event(task, event),
                log_prefix='synthetic', include_llm_round=True)
        else:
            execute = tools.make_research_tool_executor(
                messages, user_question=f'synthetic-owner-{owner}',
                abort_signal=task['abort_event'], result_budget=budget,
                paper_tool_executor=tools.execute_paper_tool,
                on_tool_event=lambda event: recommend_runtime._append_recommend_event(task, event),
                contract_documents_for_round=lambda _round: selected)
        call = {'id': call_id, 'function': {'name': tool_name,
                'arguments': json.dumps(arguments, ensure_ascii=False)}}
        return runtime, task, messages, execute, call, task_id, call_id

    def progress_from(runtime, task_id):
        return [event for event in runtime.poll(task_id, 0)['events']
                if event.get('type') == 'tool_progress']

    def safe_progress(test, events):
        for event in events:
            encoded = json.dumps(event, ensure_ascii=False)
            test.assertFalse(any(marker in encoded for marker in markers),
                             'Synthetic marker appeared in a progress event')

    class OriginalPrivacyTests(unittest.TestCase):
        """Preserve all assertions and all five cases from the previous red probe."""

        def check_lane(self, lane):
            cases = [
                ('callback', 'https://example.invalid/callback?code=SYNTH_CODE&state=SYNTH_STATE', ('SYNTH_CODE', 'SYNTH_STATE'), False),
                ('fragment', 'https://example.invalid/path#access_token=SYNTH_FRAGMENT', ('SYNTH_FRAGMENT',), False),
                ('userinfo', 'https://SYNTH_USER:SYNTH_PASS@example.invalid/', ('SYNTH_USER', 'SYNTH_PASS'), False),
                ('known', 'https://example.invalid/search?q=' + known_value, (known_value,), False),
                ('failure', 'https://example.invalid/fail?code=SYNTH_FAILED', ('SYNTH_FAILED',), True),
            ]
            unsafe = []
            for case, url, case_markers, fail in cases:
                events, messages = [], []
                provider = FakeProvider()
                abort = threading.Event()
                budget = tools.PaperToolResultBudgetV2(owner_user_id=0)
                with fake_boundaries(provider):
                    if lane == 'paper':
                        task = {'round_counter': 0, 'tool_rounds': []}
                        execute = tools.make_paper_task_tool_executor(
                            task, messages, user_question='synthetic', abort_signal=abort,
                            exec_shim={'_toolContractDocumentsByName': documents}, result_budget=budget,
                            paper_tool_executor=tools.execute_paper_tool, on_tool_event=events.append,
                            log_prefix='synthetic')
                    else:
                        execute = tools.make_research_tool_executor(
                            messages, user_question='synthetic', abort_signal=abort, result_budget=budget,
                            paper_tool_executor=tools.execute_paper_tool, on_tool_event=events.append,
                            contract_documents_for_round=lambda _round: documents)
                    execute(0, {'id': 'synthetic', 'function': {'name': 'fetch_url',
                                'arguments': json.dumps({'urls': [{'url': url}]})}})
                self.assertEqual(len(provider.calls), 1)
                frames = [event for event in events if event.get('type') == 'tool_progress']
                if fail and frames:
                    self.assertFalse(frames[0]['batchOk'])
                if any(any(marker in str(event.get(field, '')) for marker in case_markers)
                       for event in frames for field in ('batchItem', 'detail')):
                    unsafe.append(case)
            self.assertFalse(unsafe, 'Synthetic case names with raw progress values: ' + ', '.join(unsafe))

        def test_paper_progress_does_not_expose_sensitive_values(self):
            self.check_lane('paper')

        def test_research_progress_does_not_expose_sensitive_values(self):
            self.check_lane('research')

    class ReplayAndCompatibilityTests(unittest.TestCase):
        def specs(self, kind, size):
            prefix = ('https://SYNTH_USER:SYNTH_PASS@example.invalid/callback'
                      '?code=SYNTH_CODE&state=SYNTH_STATE&q=' + known_value
                      + '#access_token=SYNTH_FRAGMENT')
            values = [prefix + f'-{index}' for index in range(size)]
            values[1] = prefix + '-force_failure'
            values[2] = values[0]  # duplicate input occurrence
            key = 'queries' if kind == 'web_search' else 'urls'
            field = 'query' if kind == 'web_search' else 'url'
            return values, {key: [{field: value} for value in values]}

        def assert_replay_push(self, runtime, task, task_id, call_id, owner, frames, *, total):
            replay = progress_from(runtime, task_id)
            pushed = [event for _channel, tid, uid, event in frames
                      if tid == task_id and uid == owner and event.get('type') == 'tool_progress']
            self.assertEqual(len(replay), total)
            self.assertEqual([event['seq'] for event in replay], [event['seq'] for event in pushed])
            self.assertEqual(replay, pushed, 'Push and replay progress payloads must agree')
            self.assertTrue(all(uid == owner for _channel, tid, uid, _event in frames if tid == task_id))
            self.assertEqual([event['batchDone'] for event in replay], list(range(1, total + 1)))
            self.assertEqual({event['batchTotal'] for event in replay}, {total})
            self.assertEqual({event['batchItem'] for event in replay},
                             {f'item {number}' for number in range(1, total + 1)})
            self.assertTrue(all(event.get('toolCallId') == call_id for event in replay))
            self.assertTrue(all(event.get('taskId') == task_id for event in replay))
            self.assertIs(runtime.get_owned(task_id, user_id=owner), task)
            self.assertIsNone(runtime.get_owned(task_id, user_id=772 if owner == 771 else 771))
            self.assertTrue(all(channel == 'paper' for channel, tid, uid, _event in frames
                                if tid == task_id and uid == owner))
            safe_progress(self, replay)
            safe_progress(self, pushed)
            return replay

        def test_three_and_101_items_mixed_success_failure_duplicates(self):
            for lane in ('paper', 'research'):
                for kind in ('web_search', 'fetch_url'):
                    for size in (3, 101):
                        with self.subTest(lane=lane, kind=kind, size=size):
                            values, arguments = self.specs(kind, size)
                            provider = FakeProvider()
                            with fake_boundaries(provider) as frames:
                                runtime, task, _messages, execute, call, tid, cid = new_execution(
                                    lane, 771, kind, arguments)
                                execute(0, call)
                                events = self.assert_replay_push(runtime, task, tid, cid, 771, frames, total=size)
                            actual = [call_row[1] for call_row in provider.calls]
                            self.assertTrue(Counter(actual) == Counter(values), 'Provider input values changed')
                            self.assertTrue(all(row[2] == 'synthetic-owner-771' for row in provider.calls))
                            if kind == 'fetch_url':
                                self.assertTrue(all(row[3] == '' for row in provider.calls),
                                                'Existing fetch_reason changed')
                            failures = [event for event in events if event['batchOk'] is False]
                            self.assertEqual(len(failures), 1)
                            self.assertEqual(failures[0]['batchItem'], 'item 2')
                            self.assertTrue(failures[0]['detail'].endswith(' · failed'))
                            self.assertNotEqual(events[0]['batchDone'], 0)

        def test_per_item_search_freshness_and_vertical_reach_provider_unchanged(self):
            query = 'synthetic ordinary duplicate ' + known_value
            specs = [
                {'query': query, 'freshness': 'day', 'vertical': 'off'},
                {'query': query, 'freshness': 'week', 'vertical': 'auto'},
                {'query': 'synthetic distinct', 'freshness': 'month', 'vertical': 'off'},
            ]
            for lane in ('paper', 'research'):
                with self.subTest(lane=lane):
                    provider = FakeProvider()
                    with fake_boundaries(provider) as frames:
                        runtime, task, _messages, execute, call, tid, cid = new_execution(
                            lane, 771, 'web_search', {'queries': specs})
                        execute(0, call)
                        self.assert_replay_push(runtime, task, tid, cid, 771, frames, total=3)
                    expected = Counter((spec['query'], spec['freshness'], spec['vertical'])
                                       for spec in specs)
                    actual = Counter((row[1], row[3], row[4]) for row in provider.calls)
                    self.assertTrue(actual == expected, 'Search provider parameters changed')

        def test_three_and_101_preset_stop_no_provider(self):
            for lane in ('paper', 'research'):
                for kind in ('web_search', 'fetch_url'):
                    for size in (3, 101):
                        with self.subTest(lane=lane, kind=kind, size=size):
                            _values, arguments = self.specs(kind, size)
                            provider = FakeProvider()
                            with fake_boundaries(provider) as frames:
                                runtime, task, messages, execute, call, tid, cid = new_execution(
                                    lane, 771, kind, arguments, stopped=True)
                                answer = execute(0, call)
                                events = self.assert_replay_push(runtime, task, tid, cid, 771, frames, total=size)
                            self.assertFalse(provider.calls)
                            self.assertTrue(all(event['batchOk'] is False for event in events))
                            self.assertTrue(all(event['detail'].endswith(' · cancelled') for event in events))
                            if kind == 'web_search':
                                self.assertIsNone(answer)
                                self.assertFalse(messages)
                                self.assertFalse(any(event.get('type') == 'tool_done'
                                                     for event in runtime.poll(tid, 0)['events']))

        def test_three_and_101_missing_authority_never_calls_provider(self):
            for lane in ('paper', 'research'):
                for kind in ('web_search', 'fetch_url'):
                    for size in (3, 101):
                        with self.subTest(lane=lane, kind=kind, size=size):
                            _values, arguments = self.specs(kind, size)
                            provider = FakeProvider()
                            with fake_boundaries(provider):
                                runtime, _task, _messages, execute, call, tid, _cid = new_execution(
                                    lane, 771, kind, arguments, denied=True)
                                execute(0, call)
                            self.assertFalse(provider.calls)
                            self.assertFalse(progress_from(runtime, tid))
                            done = [event for event in runtime.poll(tid, 0)['events']
                                    if event.get('type') == 'tool_done']
                            self.assertEqual(len(done), 1)
                            self.assertEqual(done[0]['status'], 'rejected')
                            self.assertTrue(done[0].get('contractError'))

        def test_concurrent_owner_and_call_identity_do_not_cross(self):
            # Exercise both owners in EACH shared runtime, as well as mixed runtimes.
            for lanes in (('paper', 'paper'), ('research', 'research'), ('paper', 'research')):
                with self.subTest(lanes=lanes):
                    provider = FakeProvider()
                    failures, outputs = [], {}
                    with fake_boundaries(provider) as frames:
                        def run(owner, lane):
                            try:
                                values, arguments = self.specs('fetch_url', 3)
                                runtime, task, _messages, execute, call, tid, cid = new_execution(
                                    lane, owner, 'fetch_url', arguments)
                                execute(0, call)
                                outputs[owner] = (runtime, task, tid, cid, values)
                            except BaseException as error:
                                failures.append(type(error).__name__)
                        workers = [threading.Thread(target=run, args=(owner, lane))
                                   for owner, lane in zip((771, 772), lanes)]
                        for worker in workers:
                            worker.start()
                        for worker in workers:
                            worker.join(15)
                        self.assertTrue(all(not worker.is_alive() for worker in workers))
                        self.assertFalse(failures)
                        for owner in (771, 772):
                            runtime, task, tid, cid, values = outputs[owner]
                            self.assert_replay_push(runtime, task, tid, cid, owner, frames, total=3)
                            seen = [row[1] for row in provider.calls
                                    if row[2] == f'synthetic-owner-{owner}']
                            self.assertTrue(Counter(seen) == Counter(values), 'Cross-owner provider inputs')
                            self.assertFalse(any(uid != owner for _channel, task_id, uid, _event in frames
                                                 if task_id == tid))

        def test_live_task_id_collision_is_rejected_before_owner_replacement(self):
            provider = FakeProvider()
            _values, arguments = self.specs('fetch_url', 3)
            with fake_boundaries(provider) as frames:
                runtime, old_task, _messages, execute, call, tid, cid = new_execution(
                    'paper', 771, 'fetch_url', arguments)
                # The genuine ExecutionSession must reject an active same-ID owner.
                with self.assertRaisesRegex(ValueError, 'active execution id already exists'):
                    runtime.create(user_id=772, task_id=tid)
                self.assertIs(runtime.get_owned(tid, user_id=771), old_task)
                self.assertIsNone(runtime.get_owned(tid, user_id=772))
                execute(0, call)
                self.assertEqual(len(provider.calls), 3)
                self.assert_replay_push(runtime, old_task, tid, cid, 771, frames, total=3)
                self.assertFalse(any(task_id == tid and uid == 772
                                     for _channel, task_id, uid, _event in frames))

        def test_stale_callback_after_terminal_id_reuse_must_not_cross_owner(self):
            provider = FakeProvider()
            _values, arguments = self.specs('fetch_url', 3)
            with fake_boundaries(provider) as frames:
                runtime, old_task, _messages, execute, call, tid, cid = new_execution(
                    'paper', 771, 'fetch_url', arguments)
                # Adversarial lifecycle injection, not a claim that ordinary workers
                # invoke the producer after terminal settlement.
                self.assertTrue(runtime.finish(tid, result='synthetic terminal'))
                new_task = runtime.create(user_id=772, task_id=tid)
                runtime.update_fields(tid, fields={'task_id': tid, 'round_counter': 0, 'tool_rounds': []})
                self.assertIsNot(old_task, new_task)
                self.assertIs(runtime.get_owned(tid, user_id=772), new_task)
                execute(0, call)
                self.assertEqual(len(provider.calls), 3)
                replay = [event for event in runtime.poll(tid, 0)['events']
                          if event.get('type') == 'tool_progress' and event.get('toolCallId') == cid]
                pushed = [event for _channel, task_id, uid, event in frames
                          if task_id == tid and uid == 772 and event.get('type') == 'tool_progress'
                          and event.get('toolCallId') == cid]
                with self.subTest(surface='replay'):
                    self.assertFalse(bool(replay), 'Old owner progress reached replacement owner replay')
                with self.subTest(surface='push'):
                    self.assertFalse(bool(pushed), 'Old owner progress reached replacement owner push')

        def test_secret_in_provider_call_id_must_not_enter_new_progress_frame(self):
            provider = FakeProvider()
            arguments = {'urls': [{'url': 'https://example.invalid/ordinary'}]}
            synthetic_id = 'call-SYNTH_CODE'
            with fake_boundaries(provider) as frames:
                runtime, _task, _messages, execute, call, tid, _cid = new_execution(
                    'research', 771, 'fetch_url', arguments)
                call['id'] = synthetic_id
                execute(0, call)
                events = progress_from(runtime, tid)
                self.assertEqual(len(events), 1)
                self.assertEqual(events[0]['toolCallId'], synthetic_id)
                label_only = {'batchItem': events[0]['batchItem'], 'detail': events[0]['detail']}
                self.assertNotIn('SYNTH_CODE', json.dumps(label_only))
                pushed = [event for _channel, task_id, uid, event in frames
                          if task_id == tid and uid == 771 and event.get('type') == 'tool_progress']
                self.assertEqual(events, pushed)
                self.assertFalse('SYNTH_CODE' in json.dumps(events),
                                 'Synthetic credential-shaped provider call ID reached progress')

        def test_forged_cancel_and_unknown_string_are_failures_without_echo(self):
            for reason in ('cancelled', 'synthetic_unknown_reason'):
                with self.subTest(reason_type=reason):
                    query = 'ordinary synthetic diagnostic query'
                    provider = FakeProvider(diagnostics={query: {'reason': reason}})
                    with fake_boundaries(provider) as frames:
                        runtime, task, _messages, execute, call, tid, cid = new_execution(
                            'research', 771, 'web_search', {'queries': [{'query': query}]})
                        execute(0, call)
                        events = self.assert_replay_push(runtime, task, tid, cid, 771, frames, total=1)
                    self.assertFalse(events[0]['batchOk'])
                    self.assertTrue(events[0]['detail'].endswith(' · failed'))
                    self.assertNotIn(reason, events[0]['detail'])
                    self.assertFalse(task['abort_event'].is_set())

        def test_non_string_unknown_diagnostic_must_not_claim_success(self):
            query = 'ordinary synthetic diagnostic query'
            provider = FakeProvider(diagnostics={query: {'reason': 123}})
            with fake_boundaries(provider) as frames:
                runtime, task, _messages, execute, call, tid, cid = new_execution(
                    'research', 771, 'web_search', {'queries': [{'query': query}]})
                execute(0, call)
                events = self.assert_replay_push(runtime, task, tid, cid, 771, frames, total=1)
            self.assertFalse(events[0]['batchOk'], 'Malformed unknown diagnostic must not become success')
            self.assertTrue(events[0]['detail'].endswith(' · failed'))

        def test_failure_before_stop_must_not_be_reported_as_cancelled(self):
            provider = FakeProvider()
            classified, release = threading.Event(), threading.Event()
            failures = []
            original_abort_probe = tools._paper_batch_aborted

            def held_abort_probe(abort):
                # Called after the fake provider has already raised. Hold exactly
                # before the real outcome mapper samples the shared Stop flag.
                classified.set()
                if not release.wait(10):
                    raise RuntimeError('Synthetic classification gate did not release')
                return original_abort_probe(abort)

            with fake_boundaries(provider) as frames, \
                 patch.object(tools, '_paper_batch_aborted', side_effect=held_abort_probe):
                runtime, task, _messages, execute, call, tid, cid = new_execution(
                    'paper', 771, 'web_search', {'queries': [{'query': 'force_failure'}]})
                def run():
                    try:
                        execute(0, call)
                    except BaseException as error:
                        failures.append(type(error).__name__)
                worker = threading.Thread(target=run)
                worker.start()
                self.assertTrue(classified.wait(10), 'Failed provider did not reach classification')
                self.assertEqual(len(provider.calls), 1)
                task['abort_event'].set()
                release.set()
                worker.join(15)
                self.assertFalse(worker.is_alive())
                self.assertFalse(failures)
                events = self.assert_replay_push(runtime, task, tid, cid, 771, frames, total=1)
            self.assertFalse(events[0]['batchOk'])
            self.assertTrue(events[0]['detail'].endswith(' · failed'),
                            'Provider failure before Stop was relabelled cancelled')

        def test_midflight_stop_joins_entered_workers(self):
            entered, release = threading.Event(), threading.Event()
            provider = FakeProvider(entered=entered, release=release)
            _values, arguments = self.specs('web_search', 3)
            failures = []
            with fake_boundaries(provider) as frames:
                runtime, task, _messages, execute, call, tid, cid = new_execution(
                    'paper', 771, 'web_search', arguments)
                def run():
                    try:
                        execute(0, call)
                    except BaseException as error:
                        failures.append(type(error).__name__)
                worker = threading.Thread(target=run)
                worker.start()
                self.assertTrue(entered.wait(10), 'Synthetic provider was not entered')
                task['abort_event'].set()
                release.set()
                worker.join(15)
                self.assertFalse(worker.is_alive(), 'Entered fake provider did not join')
                self.assertFalse(failures)
                events = self.assert_replay_push(runtime, task, tid, cid, 771, frames, total=3)
            self.assertTrue(all(event['detail'].endswith((' · ok', ' · failed', ' · cancelled'))
                                for event in events))

    suite = unittest.TestSuite()
    suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(OriginalPrivacyTests))
    if not args.original_only:
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(ReplayAndCompatibilityTests))
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    if blocked:
        raise SystemExit('Synthetic audit attempted a blocked socket or DNS operation')
    raise SystemExit(0 if result.wasSuccessful() else 1)


if __name__ == '__main__':
    main()
