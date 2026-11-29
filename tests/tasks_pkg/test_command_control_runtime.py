"""Only the verified private resident incarnation can receive remote controls."""
import asyncio
from types import SimpleNamespace

import pytest

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('state,live,incarnation', [
    ('starting', True, 'current'), ('ready', False, 'current'), ('ready', True, 'old'),
])
def test_remote_lookup_refuses_stale_execution_owner(monkeypatch, state, live, incarnation):
    from lib.tasks_pkg import command_control_runtime as module
    monkeypatch.setattr(module, 'apply_command_control', lambda *a, **k: None)
    monkeypatch.setattr(module, 'call', lambda *a, **k: pytest.fail('unverified control sent'))
    service = SimpleNamespace(host_matches=lambda record: live, record=lambda: {
        'state': state, 'serviceId': 'current', 'commandControl': {'serviceId': incarnation}})
    with pytest.raises(module.CommandControlUnavailable):
        module.CommandControls(service=service).execute('interrupt', 'task', user_id=41)


def test_remote_lookup_forwards_exact_owner_and_command_identity(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    monkeypatch.setattr(module, 'apply_command_control', lambda *a, **k: None)
    endpoint = {'serviceId': 'current'}
    calls = []
    monkeypatch.setattr(module, 'call', lambda *a, **k: calls.append((a, k)) or {
        'backgrounded': False, 'reason': 'handoff_pending'})
    service = SimpleNamespace(host_matches=lambda record: True, record=lambda: {
        'state': 'ready', 'serviceId': 'current', 'commandControl': endpoint})
    result = module.CommandControls(service=service).execute(
        'background', 'task', user_id=41, round_num=2, tool_call_id='exact')
    assert result == {'backgrounded': False, 'reason': 'handoff_pending'}
    assert calls == [((endpoint, 'background', 'task'), {
        'user_id': 41, 'params': {'round_num': 2, 'tool_call_id': 'exact'}})]


def _ready_service(endpoint):
    return SimpleNamespace(host_matches=lambda record: True, record=lambda: {
        'state': 'ready', 'serviceId': 'current', 'commandControl': endpoint})


def test_execution_storage_metrics_ask_only_the_resident_incarnation(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    monkeypatch.setattr(module, 'apply_command_control',
                        lambda *a, **k: pytest.fail('the API histogram is not the execution host'))
    calls = []
    remote = {'histograms': []}
    monkeypatch.setattr(module, 'call', lambda *a, **k: calls.append((a, k)) or remote)
    endpoint = {'serviceId': 'current'}
    controls = module.CommandControls(service=_ready_service(endpoint))
    assert controls.execution_storage_rpc_metrics(user_id=41) is remote
    assert calls == [((endpoint, 'storage_rpc_metrics', ''), {'user_id': 41, 'params': {}})]
    # Without a split this process runs every task; its own histogram covers them.
    assert module.CommandControls(service=None).execution_storage_rpc_metrics(user_id=41) is None


def test_activity_unions_local_and_remote_views_once(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    local = {'swarms': [{'swarm_id': 'local-run'}, {'swarm_id': 'shared-run'}],
             'backgroundCommands': [{'command_id': 'c1'}]}
    remote = {'swarms': [{'swarm_id': 'shared-run'}, {'swarm_id': 'remote-run'}],
              'backgroundCommands': [{'command_id': 'c1'}, {'command_id': 'c2'}]}
    monkeypatch.setattr(module, 'apply_command_control', lambda method, task_id, **k: (
        local if (method, task_id) == ('background_activity', '') else pytest.fail('local task control')))
    calls = []
    monkeypatch.setattr(module, 'call', lambda *a, **k: calls.append((a, k)) or remote)
    endpoint = {'serviceId': 'current'}
    view = module.CommandControls(service=_ready_service(endpoint)).background_activity(user_id=41)
    assert [row['swarm_id'] for row in view['swarms']] == ['local-run', 'shared-run', 'remote-run']
    assert [row['command_id'] for row in view['backgroundCommands']] == ['c1', 'c2']
    assert calls == [((endpoint, 'background_activity', ''), {'user_id': 41, 'params': {}})]
    assert module.CommandControls(service=None).background_activity(user_id=41) == local


def test_unverified_execution_owner_has_no_activity_view(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    monkeypatch.setattr(module, 'apply_command_control',
                        lambda *a, **k: {'swarms': [], 'backgroundCommands': []})
    monkeypatch.setattr(module, 'call', lambda *a, **k: pytest.fail('unverified control sent'))
    service = SimpleNamespace(host_matches=lambda record: True, record=lambda: {
        'state': 'starting', 'serviceId': 'current', 'commandControl': {'serviceId': 'current'}})
    with pytest.raises(module.CommandControlUnavailable):
        module.CommandControls(service=service).background_activity(user_id=41)


@pytest.mark.parametrize('outcome,expected', [
    ({'success': True, 'outcome': 'aborted'}, {'aborted': True}),
    ({'success': False, 'outcome': 'failed', 'error': 'boom'}, {'aborted': False, 'reason': 'abort_failed'}),
    ({'success': False, 'outcome': 'not_found'}, None),
])
def test_swarm_abort_maps_the_session_outcome(monkeypatch, outcome, expected):
    from lib.tasks_pkg.command_controls import apply_command_control
    seen = []
    monkeypatch.setattr('lib.swarm.integration.abort_swarm',
                        lambda task_id, *, user_id: seen.append((task_id, user_id)) or outcome)
    assert apply_command_control('swarm_abort', 'swarm', user_id=41) == expected
    assert seen == [('swarm', 41)]


@pytest.mark.parametrize('outcome,expected', [
    ({'outcome': 'stopped', 'status': 'running'}, {'stopped': True, 'status': 'running'}),
    ({'outcome': 'not_running', 'status': 'pending'},
     {'stopped': False, 'reason': 'not_running', 'status': 'pending'}),
    ({'outcome': 'not_found', 'status': ''}, None),
])
def test_swarm_agent_stop_maps_the_session_outcome(monkeypatch, outcome, expected):
    from lib.tasks_pkg.command_controls import apply_command_control
    seen = []
    monkeypatch.setattr('lib.swarm.integration.stop_swarm_agent',
                        lambda swarm_id, agent_id, *, user_id: seen.append((swarm_id, agent_id, user_id)) or outcome)
    assert apply_command_control('swarm_agent_stop', 'run', user_id=41, agent_id='a') == expected
    assert seen == [('run', 'a', 41)]


@pytest.mark.parametrize('resident', [None, {'active': True, 'known': True, 'agents': []}])
def test_swarm_status_control_reads_only_the_resident_session(monkeypatch, resident):
    from lib.tasks_pkg.command_controls import apply_command_control
    seen = []
    monkeypatch.setattr('lib.swarm.integration.resident_swarm_status',
                        lambda task_id, *, user_id: seen.append((task_id, user_id)) or resident)
    assert apply_command_control('swarm_status', 'conv', user_id=41) == resident
    assert seen == [('conv', 41)]
    with pytest.raises(ValueError):
        apply_command_control('swarm_status', 'conv', user_id=41, agent_id='a')


def test_swarm_status_reads_the_durable_row_only_when_no_process_holds_the_session(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    live = {'active': True, 'known': True, 'agents': [{'id': 'a', 'status': 'running'}]}
    row = {'active': None, 'known': False, 'persisted_status': 'running', 'agents': []}
    durable, remote, answers = [], [], iter([live, None])
    monkeypatch.setattr('lib.swarm.integration.persisted_swarm_status',
                        lambda task_id, *, user_id: durable.append((task_id, user_id)) or row)
    monkeypatch.setattr(module, 'apply_command_control', lambda *a, **k: None)
    monkeypatch.setattr(module, 'call', lambda *a, **k: remote.append(a) or next(answers))
    endpoint = {'serviceId': 'current'}
    app = SimpleNamespace(extensions={
        module._CLIENT_KEY: module.CommandControls(service=_ready_service(endpoint))})
    assert module.swarm_status(app, 'conv', user_id=41) is live
    assert durable == []
    assert module.swarm_status(app, 'conv', user_id=41) is row
    assert durable == [('conv', 41)]
    assert remote == [(endpoint, 'swarm_status', 'conv')] * 2
    # Without a split this process holds every session; its own answer decides.
    assert module.swarm_status(SimpleNamespace(extensions={}), 'conv', user_id=41) is row


def test_unconfirmed_execution_owner_never_answers_status_from_the_durable_row(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    monkeypatch.setattr(module, 'apply_command_control', lambda *a, **k: None)
    monkeypatch.setattr('lib.swarm.integration.persisted_swarm_status',
                        lambda *a, **k: pytest.fail('a non-terminal row stood in for the live answer'))
    service = SimpleNamespace(host_matches=lambda record: True, record=lambda: {
        'state': 'starting', 'serviceId': 'current', 'commandControl': {'serviceId': 'current'}})
    app = SimpleNamespace(extensions={module._CLIENT_KEY: module.CommandControls(service=service)})
    with pytest.raises(module.CommandControlUnavailable):
        module.swarm_status(app, 'conv', user_id=41)


def test_a_run_scoped_probe_is_answered_only_for_that_run(monkeypatch):
    """A later wave's session or row never stands in for an earlier run."""
    from lib.tasks_pkg import command_control_runtime as module
    later = {'active': True, 'known': True, 'swarm_run_id': 'later', 'agents': []}
    own = {'active': True, 'known': True, 'swarm_run_id': 'earlier', 'agents': []}
    row = {'active': False, 'known': True, 'terminated': True, 'swarm_run_id': 'later', 'agents': []}
    recorded = {'active': False, 'known': True, 'terminated': True, 'source': 'run_record',
                'swarm_run_id': 'earlier', 'agents': [{'id': 'a', 'status': 'completed'}]}
    reads, live = [], iter([later, None, None, own])
    monkeypatch.setattr(module, 'execute', lambda *a, **k: next(live))
    monkeypatch.setattr('lib.swarm.integration.persisted_swarm_status',
                        lambda task_id, *, user_id: reads.append('row') or row)
    monkeypatch.setattr('lib.swarm.integration.recorded_run_status',
                        lambda task_id, *, swarm_run_id, agent_ids, user_id: reads.append(
                            ('records', task_id, swarm_run_id, agent_ids, user_id)) or recorded)
    app, scope = SimpleNamespace(extensions={}), {'swarm_run_id': 'earlier', 'agent_ids': ('a',)}
    # The later wave's live session does not answer, and its own row is not read.
    assert module.swarm_status(app, 'conv', user_id=41, **scope) is recorded
    assert reads == [('records', 'conv', 'earlier', ('a',), 41)]
    # With no live session, a row of another run does not answer either.
    reads.clear()
    assert module.swarm_status(app, 'conv', user_id=41, **scope) is recorded
    assert reads == ['row', ('records', 'conv', 'earlier', ('a',), 41)]
    # Without a roster only the run's own session or row could answer.
    reads.clear()
    assert module.swarm_status(app, 'conv', user_id=41, swarm_run_id='earlier') is None
    assert reads == ['row']
    # The run's own live session still answers first.
    reads.clear()
    assert module.swarm_status(app, 'conv', user_id=41, **scope) is own
    assert reads == []


def test_local_activity_lists_only_running_commands(monkeypatch):
    from lib.tasks_pkg.command_controls import apply_command_control
    monkeypatch.setattr('lib.swarm.integration.list_active_swarms', lambda *, user_id: [{'swarm_id': 'run'}])
    monkeypatch.setattr('lib.tasks_pkg.background_commands.list_background_commands', lambda *, user_id: [
        {'command_id': 'live', 'status': 'running'}, {'command_id': 'done', 'status': 'completed'}])
    assert apply_command_control('background_activity', '', user_id=41) == {
        'swarms': [{'swarm_id': 'run'}], 'backgroundCommands': [{'command_id': 'live', 'status': 'running'}]}
    with pytest.raises(ValueError):
        apply_command_control('background_activity', 'task', user_id=41)


def test_execution_readiness_uses_verified_owner_without_sending_commands(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    monkeypatch.setattr(module, 'call', lambda *a, **k: pytest.fail('readiness sent a command'))
    assert module.CommandControls().readiness()['state'] == 'ready'
    service = _ready_service({'serviceId': 'current'})
    assert module.CommandControls(service=service).readiness()['state'] == 'ready'
    dead = SimpleNamespace(record=service.record, host_matches=lambda record: False)
    assert 'execution' in module.CommandControls(service=dead).readiness()['error'].lower()
    wrong = _ready_service({'serviceId': 'previous'})
    assert module.CommandControls(service=wrong).readiness()['error']


@pytest.mark.parametrize('live,state,expected', [
    (True, 'starting', 'starting'), (False, 'starting', 'unavailable'),
    (True, 'failed', 'unavailable'),
])
def test_execution_readiness_distinguishes_live_boot_from_departed_owner(live, state, expected):
    from lib.tasks_pkg import command_control_runtime as module
    service = SimpleNamespace(record=lambda: {'state': state, 'serviceId': 'current'},
                              host_matches=lambda record: live)
    readiness = module.CommandControls(service=service).readiness()
    assert readiness['state'] == expected
    assert bool(readiness['error']) is (expected == 'unavailable')


def test_mcp_management_reaches_only_the_resident_incarnation(monkeypatch):
    """The API route already applied the action to its own bridge; the split's
    execution host must repeat it (docs/ROBUSTNESS_AUDIT_20261117.md R4/R5)."""
    from lib.tasks_pkg import command_control_runtime as module
    monkeypatch.setattr(module, 'apply_command_control',
                        lambda *a, **k: pytest.fail('the API bridge already applied it'))
    calls = []
    monkeypatch.setattr(module, 'call', lambda *a, **k: calls.append((a, k)) or {'scheduled': True})
    endpoint = {'serviceId': 'current'}
    controls = module.CommandControls(service=_ready_service(endpoint))
    assert controls.execution_mcp_reconcile(user_id=41, server='chaos', action='tools') == {'scheduled': True}
    assert calls == [((endpoint, 'mcp_reconcile', ''),
                      {'user_id': 41, 'params': {'server': 'chaos', 'action': 'tools'}})]
    assert module.CommandControls(service=None).execution_mcp_reconcile(
        user_id=41, server='chaos', action='connect') is None


def test_mcp_reconcile_control_queues_on_the_owned_mcp_worker(monkeypatch):
    from lib.tasks_pkg import command_controls
    import lib.mcp.startup as startup
    queued = []
    monkeypatch.setattr(startup, 'request_mcp_reconcile',
                        lambda owner, server, action: queued.append((owner, server, action)) or True)
    assert command_controls.apply_command_control(
        'mcp_reconcile', '', user_id=41, server='chaos', action='connect') == {'scheduled': True}
    assert queued == [(41, 'chaos', 'connect')]
    with pytest.raises(ValueError):
        command_controls.apply_command_control('mcp_reconcile', 'task', user_id=41, server='chaos',
                                               action='connect')


def test_retained_source_fingerprint_round_trips_only_to_the_verified_resident():
    import asyncio
    from lib.tasks_pkg import command_control_runtime as module
    from lib.tasks_pkg.command_control_transport import CommandControlServer

    witness = {'sourceSha256': 'a' * 64, 'sourceFiles': 3}
    calls = []

    def apply(method, task_id, *, user_id, deadline_unix_ms, **params):
        calls.append((method, task_id, user_id, params))
        return witness

    async def exercise():
        server = CommandControlServer('current', apply)
        endpoint = await server.start()
        try:
            app = SimpleNamespace(extensions={})
            assert module.execution_retained_source_fingerprint(app, user_id=41) is None
            app.extensions[module._CLIENT_KEY] = module.CommandControls()
            assert module.execution_retained_source_fingerprint(app, user_id=41) is None
            for changed in ({'serviceId': 'old'}, {'token': 'wrong'}):
                app.extensions[module._CLIENT_KEY] = module.CommandControls(
                    service=_ready_service({**endpoint, **changed}))
                with pytest.raises(module.CommandControlUnavailable):
                    await asyncio.to_thread(module.execution_retained_source_fingerprint, app, user_id=41)
            app.extensions[module._CLIENT_KEY] = module.CommandControls(service=_ready_service(endpoint))
            assert await asyncio.to_thread(module.execution_retained_source_fingerprint, app, user_id=41) == witness
        finally:
            await server.close()

    asyncio.run(exercise())
    assert calls == [('retained_source_fingerprint', '', 41, {})]


def test_resident_channel_outbox_wake_uses_the_verified_endpoint(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    from lib.tasks_pkg.command_controls import apply_command_control
    from lib.tasks_pkg.command_control_transport import CommandControlServer
    wakes = []
    monkeypatch.setattr('lib.channels.outbox.wake_local_executors',
                        lambda owner: wakes.append(owner) or True)

    async def exercise():
        server = CommandControlServer('current', apply_command_control)
        endpoint = await server.start()
        try:
            def execution_service(project, executable):
                assert project == 'fixture-project'
                return _ready_service(endpoint)
            monkeypatch.setattr('serverctl_pkg.execution_service.ExecutionService',
                                execution_service)
            assert await asyncio.to_thread(module.wake_resident_channel_outbox,
                                           'fixture-project', 41) == {'woken': True}
        finally:
            await server.close()

    asyncio.run(exercise())
    assert wakes == [41]


def test_resident_channel_state_reads_the_verified_endpoint(monkeypatch):
    from lib.tasks_pkg import command_control_runtime as module
    from lib.tasks_pkg.command_controls import apply_command_control
    from lib.tasks_pkg.command_control_transport import CommandControlServer
    monkeypatch.setattr('lib.channels.outbox.local_executor_channels', lambda owner: ['wechat'])

    async def exercise():
        server = CommandControlServer('current', apply_command_control)
        endpoint = await server.start()
        try:
            monkeypatch.setattr('serverctl_pkg.execution_service.ExecutionService',
                                lambda project, executable: _ready_service(endpoint))
            assert await asyncio.to_thread(module.resident_channel_state,
                                           'fixture-project', 41) == {'channels': ['wechat']}
        finally:
            await server.close()

    asyncio.run(exercise())
