"""Synthetic document identity for the real interactive-element worker command."""

from copy import deepcopy

import pytest

from tests._browser_extension_probe import run_extension_probe

pytestmark = pytest.mark.unit


def _identity(result):
    return result['documentIdentity']


@pytest.mark.parametrize('scenario', ['loading', 'retry'])
def test_navigation_and_redirect_label_the_actual_executed_document(scenario):
    probe = run_extension_probe('interactiveIdentity:' + scenario)
    row = probe['row']
    assert row['error'] is None
    result = row['result']
    assert result['elements'][0]['text'] == 'NEXT'
    assert (result['url'], result['title']) == (
        'https://redirected.test/final', 'Redirected page')
    assert _identity(result) == {
        'tabId': 7, 'frameId': 0, 'documentId': 'document-next'}
    assert probe['injections'] == (2 if scenario == 'retry' else 1)


def test_post_execution_navigation_does_not_relabel_the_result():
    probe = run_extension_probe('interactiveIdentity:after')
    assert probe['current']['id'] == 'document-other'
    result = probe['row']['result']
    assert result['elements'][0]['text'] == 'OLD'
    assert (result['url'], result['title']) == ('https://allowed.test/old', 'Old page')
    assert _identity(result) == {'tabId': 7, 'frameId': 0, 'documentId': 'document-old'}


def test_non_navigating_main_frame_remains_usable():
    result = run_extension_probe('interactiveIdentity:normal')['row']['result']
    assert result['elements'][0]['selector'] == '#button'
    assert _identity(result) == {'tabId': 7, 'frameId': 0, 'documentId': 'document-old'}


@pytest.mark.parametrize('scenario', ['subframe', 'noDocumentId', 'noFrameId', 'emptyInjection'])
def test_unverifiable_script_result_is_an_error_not_a_fabricated_empty_page(scenario):
    row = run_extension_probe('interactiveIdentity:' + scenario)['row']
    assert row['result'] is None
    assert 'document' in row['error'].lower()


def test_concurrent_tabs_devices_and_outbox_replay_keep_each_document():
    probe = run_extension_probe('interactiveIdentity:concurrent')
    assert probe['original'] == probe['repeated']
    assert len(probe['original']) == len(probe['second']) == 1
    a = probe['original'][0]['result']
    b = probe['second'][0]['result']
    assert _identity(a) == {'tabId': 7, 'frameId': 0, 'documentId': 'document-old'}
    assert _identity(b) == {'tabId': 8, 'frameId': 0, 'documentId': 'document-other'}
    assert (a['elements'][0]['text'], b['elements'][0]['text']) == ('OLD', 'OTHER')
    assert probe['doubleSettlement'] is False and probe['remainingA'] == 0


def _validate(result, *, tab_id=7, owner='41'):
    from lib.browser.element_receipt import validate_interactive_result
    return validate_interactive_result(result, tab_id=tab_id, owner_user_id=owner)


def _receipt():
    return {'elements': [{'text': 'fixture'}], 'title': 'Fixture',
            'url': 'https://allowed.test/page?fixture=yes',
            'documentIdentity': {'tabId': 7, 'frameId': 0, 'documentId': 'document-7'}}


def test_server_checks_raw_document_url_with_exact_owner(monkeypatch):
    from lib.browser import access
    calls = []
    monkeypatch.setattr(access, 'is_read_allowed', lambda owner, url: calls.append((owner, url)) or owner == '41')
    result = _receipt()
    assert _validate(result) == (result, None)
    assert calls == [('41', 'https://allowed.test/page?fixture=yes')]
    denied, error = _validate(result, owner='42')
    assert denied is None and 'denied' in error.lower()
    assert calls[-1] == ('42', result['url'])


@pytest.mark.parametrize('mutation', [
    lambda row: row.pop('documentIdentity'),  # old extension
    lambda row: row['documentIdentity'].pop('documentId'),
    lambda row: row['documentIdentity'].update(documentId=''),
    lambda row: row['documentIdentity'].update(frameId=3),
    lambda row: row['documentIdentity'].update(frameId=False),
    lambda row: row['documentIdentity'].update(tabId=8),
    lambda row: row.pop('url'),
    lambda row: row.update(url='chrome://settings'),
    lambda row: row.pop('title'),
    lambda row: row.update(elements='not an array'),
])
def test_legacy_or_mismatched_server_receipts_are_unknown(mutation, monkeypatch):
    from lib.browser import access
    monkeypatch.setattr(access, 'is_read_allowed', lambda *_: pytest.fail('unknown identity reached policy'))
    row = deepcopy(_receipt())
    mutation(row)
    result, error = _validate(row)
    assert result is None and 'document' in error.lower()


def test_server_policy_failure_is_closed_without_result_or_url(monkeypatch):
    from lib.browser import access
    def broken(*_args):
        raise RuntimeError('synthetic policy failure')
    monkeypatch.setattr(access, 'is_read_allowed', broken)
    result, error = _validate(_receipt())
    assert result is None and 'denied' in error.lower()
    assert 'allowed.test' not in error


def test_public_boundary_validates_local_and_relay_results(monkeypatch):
    from lib.browser import access
    from lib.browser.queue import _dispatch, _owner

    monkeypatch.setattr(access, 'is_read_allowed', lambda owner, url: owner == '41')
    row = _receipt()
    monkeypatch.setattr(_dispatch, 'send_browser_command', lambda *_a, **_kw: (row, None))
    monkeypatch.setattr(_owner, '_relay', lambda: None)
    def send(command='get_interactive_elements', owner='41'):
        return _owner.send_browser_command(
            command, {'tabId': 7}, client_id='device-a', owner_user_id=owner)
    assert send() == (row, None)
    assert send(owner='42')[0] is None
    # Other commands retain their current transport contract.
    assert send(command='list_tabs', owner='42') == (row, None)

    class FakeRelay:
        def call(self, method, params, **_kwargs):
            assert method == 'send_command' and params['client_id'] == 'device-a'
            return [row, None]
    monkeypatch.setattr(_owner, '_relay', lambda: FakeRelay())
    assert send() == (row, None)
    assert send(owner='42')[0] is None
    row.pop('documentIdentity')
    result, error = send()
    assert result is None and 'document' in error.lower()


def test_public_boundary_preserves_command_errors_and_relay_cancellation(monkeypatch):
    import threading
    from lib.browser.queue import _dispatch, _owner

    monkeypatch.setattr(_owner, '_relay', lambda: None)
    monkeypatch.setattr(_dispatch, 'send_browser_command',
                        lambda *_a, **_kw: (None, 'synthetic transport error'))
    assert _owner.send_browser_command(
        'get_interactive_elements', {'tabId': 7}, client_id='device-a',
        owner_user_id='41') == (None, 'synthetic transport error')

    class UncalledRelay:
        def call(self, *_args, **_kwargs):
            pytest.fail('already cancelled command reached relay')
    monkeypatch.setattr(_owner, '_relay', lambda: UncalledRelay())
    cancelled = threading.Event()
    cancelled.set()
    result, error = _owner.send_browser_command(
        'get_interactive_elements', {'tabId': 7}, client_id='device-a',
        owner_user_id='41', cancel_event=cancelled)
    assert result is None and 'cancelled' in error.lower()


def test_concurrent_claims_are_owner_and_device_scoped_and_validate_results(monkeypatch):
    import threading
    from lib.browser import access
    from lib.browser.queue import _dispatch, _owner

    monkeypatch.setattr(_owner, '_relay', lambda: None)
    monkeypatch.setattr(_dispatch, '_commands', {})
    monkeypatch.setattr(_dispatch, '_notify', threading.Event())
    monkeypatch.setattr(_dispatch, '_cleanup_stale', lambda: None)
    monkeypatch.setattr(_dispatch, 'is_extension_connected', lambda *_a, **_kw: True)
    monkeypatch.setattr(_dispatch, 'browser_command_policy_refusal', lambda _type: None)
    monkeypatch.setattr(access, 'is_read_allowed',
                        lambda owner, url: not (owner == '42' and 'denied.test' in url))
    pairs = [('41', 'device-a', 7), ('42', 'device-b', 8), ('41', 'device-c', 9)]
    queued = {(owner, device): threading.Event() for owner, device, _tab in pairs}
    monkeypatch.setattr(_dispatch, '_wake_async_waiters',
                        lambda device, owner: queued[(owner, device)].set())
    outcomes = {}
    def send(owner, device, tab):
        outcomes[(owner, device)] = _owner.send_browser_command(
            'get_interactive_elements', {'tabId': tab}, timeout=5,
            client_id=device, owner_user_id=owner)
    threads = [threading.Thread(target=send, args=pair) for pair in pairs]
    for thread in threads:
        thread.start()
    try:
        assert all(event.wait(5) for event in queued.values())
        assert _dispatch.get_pending_commands(client_id='device-a', owner_user_id='42') == []
        assert _dispatch.get_pending_commands(client_id='device-b', owner_user_id='41') == []
        ids = {}
        for owner, device, tab in pairs:
            claims = _dispatch.get_pending_commands(client_id=device, owner_user_id=owner)
            assert len(claims) == 1 and claims[0]['params']['tabId'] == tab
            ids[(owner, device)] = claims[0]['id']
        assert len(set(ids.values())) == len(pairs)
        assert not _dispatch.resolve_command(ids[('41', 'device-a')],
                                             client_id='device-b', owner_user_id='42',
                                             result=_receipt())
        for owner, device, tab in pairs:
            row = _receipt()
            row['documentIdentity'] = {'tabId': tab, 'frameId': 0, 'documentId': 'document-' + device}
            row['url'] = 'https://denied.test/private' if owner == '42' else 'https://allowed.test/' + device
            assert _dispatch.resolve_command(ids[(owner, device)], client_id=device,
                                             owner_user_id=owner, result=row)
        for thread in threads:
            thread.join(5)
            assert not thread.is_alive()
        for owner, device, tab in pairs:
            result, error = outcomes[(owner, device)]
            if owner == '42':
                assert result is None and 'denied' in error.lower()
            else:
                assert error is None and result['documentIdentity']['tabId'] == tab
            # A replay after delivery/removal cannot settle a later command.
            assert not _dispatch.resolve_command(ids[(owner, device)], client_id=device,
                                                 owner_user_id=owner, result=_receipt())
    finally:
        for row in list(_dispatch._commands.values()):
            row['event'].set()
        for thread in threads:
            thread.join(5)


def test_cancelled_claim_cannot_accept_a_late_document_receipt(monkeypatch):
    import threading
    from lib.browser.queue import _dispatch, _owner

    monkeypatch.setattr(_owner, '_relay', lambda: None)
    monkeypatch.setattr(_dispatch, '_commands', {})
    monkeypatch.setattr(_dispatch, '_notify', threading.Event())
    monkeypatch.setattr(_dispatch, '_cleanup_stale', lambda: None)
    monkeypatch.setattr(_dispatch, 'is_extension_connected', lambda *_a, **_kw: True)
    monkeypatch.setattr(_dispatch, 'browser_command_policy_refusal', lambda _type: None)
    queued = threading.Event()
    monkeypatch.setattr(_dispatch, '_wake_async_waiters', lambda *_: queued.set())
    cancel = threading.Event()
    outcome = []
    thread = threading.Thread(target=lambda: outcome.append(_owner.send_browser_command(
        'get_interactive_elements', {'tabId': 7}, timeout=5, client_id='device-a',
        owner_user_id='41', cancel_event=cancel)))
    thread.start()
    try:
        assert queued.wait(5)
        commands = _dispatch.get_pending_commands(client_id='device-a', owner_user_id='41')
        assert len(commands) == 1
        cancel.set()
        thread.join(5)
        assert not thread.is_alive()
        assert outcome[0][0] is None and 'cancelled' in outcome[0][1].lower()
        assert not _dispatch.resolve_command(commands[0]['id'], client_id='device-a',
                                             owner_user_id='41', result=_receipt())
    finally:
        cancel.set()
        for row in list(_dispatch._commands.values()):
            row['event'].set()
        thread.join(5)


@pytest.mark.parametrize('scenario', ['requestedSubframe', 'requestedDocument'])
def test_unsupported_frame_targets_fail_before_injection(scenario):
    probe = run_extension_probe('interactiveIdentity:' + scenario)
    assert probe['row']['result'] is None
    assert 'document' in probe['row']['error'].lower()
    assert probe['injections'] == 0


def test_server_does_not_treat_requested_subframe_as_main_frame(monkeypatch):
    from lib.browser import access
    from lib.browser.queue import _dispatch, _owner
    monkeypatch.setattr(_owner, '_relay', lambda: None)
    monkeypatch.setattr(_dispatch, 'send_browser_command', lambda *_a, **_kw: (_receipt(), None))
    monkeypatch.setattr(access, 'is_read_allowed', lambda *_: pytest.fail('wrong frame reached policy'))
    for extra in ({'frameId': 3}, {'expectedDocumentId': 'document-7'}):
        result, error = _owner.send_browser_command(
            'get_interactive_elements',
            {'tabId': 7, **extra}, client_id='device-a', owner_user_id='41')
        assert result is None and 'document' in error.lower()


@pytest.mark.parametrize('tab_id', [None, True, 7.1, {}, '7.5', '', 0, -1])
def test_invalid_requested_tab_is_not_coerced_into_a_different_identity(tab_id, monkeypatch):
    from lib.browser import access
    monkeypatch.setattr(access, 'is_read_allowed', lambda *_: pytest.fail('invalid tab reached policy'))
    result, error = _validate(_receipt(), tab_id=tab_id)
    assert result is None and 'document' in error.lower()


def test_fractional_frame_is_not_coerced_into_the_main_frame(monkeypatch):
    from lib.browser import access
    from lib.browser.element_receipt import validate_interactive_result
    monkeypatch.setattr(access, 'is_read_allowed', lambda *_: pytest.fail('invalid frame reached policy'))
    result, error = validate_interactive_result(
        _receipt(), tab_id=7, frame_id=0.5, owner_user_id='41')
    assert result is None and 'document' in error.lower()


def test_fake_navigation_receipt_reaches_one_owner_specific_server_acceptance(monkeypatch):
    from lib.browser import access
    from lib.browser.queue import _dispatch, _owner

    worker = run_extension_probe('interactiveIdentity:loading')['row']
    assert worker['error'] is None and worker['result']['elements'][0]['text'] == 'NEXT'
    monkeypatch.setattr(_owner, '_relay', lambda: None)
    monkeypatch.setattr(_dispatch, 'send_browser_command',
                        lambda *_a, **_kw: (worker['result'], None))
    observed = []
    def allow(owner, url):
        observed.append((owner, url))
        return owner == '41'
    monkeypatch.setattr(access, 'is_read_allowed', allow)
    def send(owner):
        return _owner.send_browser_command('get_interactive_elements', {'tabId': 7},
                                           client_id='device-a', owner_user_id=owner)
    accepted, error = send('41')
    assert error is None and _identity(accepted)['documentId'] == 'document-next'
    denied, error = send('42')
    assert denied is None and 'denied' in error.lower() and 'NEXT' not in error
    assert observed == [('41', 'https://redirected.test/final'),
                        ('42', 'https://redirected.test/final')]


def test_reconnect_replays_identical_receipt_only_to_its_issuing_connection():
    probe = run_extension_probe('interactiveIdentity:reconnect')
    assert probe['wrongConnection'] == []
    assert probe['first'] == probe['retried'] and len(probe['first']) == 1
    assert _identity(probe['retried'][0]['result']) == {
        'tabId': 7, 'frameId': 0, 'documentId': 'document-old'}
