"""A Project Router's question reaches the owner through the Global Router; the forwarded answer ends its wait.

Over a real storage authority (docs/ROUTER.md R1 "Asking the owner", R2, R3): a
blocking ``ask_human`` of a Project Router goes straight to the owner's 大象 command
chat and copies the owner's running Global Router reply with one peer notice; the
owner's command-chat answer reaches the router as human input; and
``route_to_project`` forwards it verbatim through the real steer seam, where the
verified forward ends the wait exactly like the owner typing in the project
chat. Unverifiable forwards and nonhuman steers never answer. Only executor
spawns, the human-gate registry and live event publication are local.
"""
from __future__ import annotations

import threading
import time
from types import SimpleNamespace

import pytest

from tests.support.semantic_authorities import semantic_authority as semantic_authority

pytest_plugins = ('tests.support.postgres_cluster',)
# Native runs when TOFUDB_BIN names a source-matched engine, and skips otherwise.
pytestmark = [pytest.mark.unit,
              pytest.mark.parametrize('semantic_authority', ['sqlite', 'native'], indirect=True)]

OWNER_UID = '1001'
COMMAND_CHAT = 'dx:gid:900'
ANSWER = 'Weekend，但先在 staging 演练一次。'
SUPERSEDED = ('The user replied in chat instead of answering this question; '
              'their message follows. Treat it as their answer or new direction.')
ASK = {'question': 'Which migration window should the rollout use?', 'response_type': 'choice',
       'options': [{'label': 'Tonight'}, {'label': 'Weekend', 'description': 'Saturday 02:00'}]}


def _running_reply(conversation, owner, command, task_id):
    from lib.turn_lifecycle import bind_task, create_turn_pair
    from tests.support.chat_tasks import register_local_executor
    pair = create_turn_pair(conversation, command_id=command, input_projection={'content': 'Status?'},
                            config={}, user_id=owner, conversation_defaults={'allowCreate': True})
    bind_task(pair['attempt']['attemptId'], task_id, user_id=owner)
    # The bound executor is live in this process, so the steer wakes this inbox.
    register_local_executor(task_id, conv_id=conversation,
                            attempt_id=pair['attempt']['attemptId'],
                            turn_id=pair['turn']['turnId'], user_id=owner)
    return pair


def _wait_until(predicate):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.01)
    raise AssertionError('condition not reached')


@pytest.fixture
def waiting(semantic_authority, monkeypatch, tmp_path):
    """The owner's Global Router and a Project Router, both mid-reply, and an enabled 大象 command chat."""
    from lib import agent_inbox
    from lib.channels.store import ChannelStore
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.router.binding import global_router
    from lib.router.home import router_home_location
    from lib.tasks_pkg import human_guidance
    from lib.tasks_pkg.executor import _finalize
    from lib.tasks_pkg.handlers.misc import _human
    from lib.tasks_pkg.human_gate_registry import OwnedHumanGateRegistry
    client, owner, _engine = semantic_authority
    monkeypatch.setattr('lib.storage.get_storage_client', client)
    monkeypatch.setattr('lib.scheduler.conversation_dispatch.get_storage_client', client)
    monkeypatch.setattr('lib.router.home.router_home_root', lambda: str(tmp_path / 'router'))
    spawned = []
    monkeypatch.setattr('lib.tasks_pkg.spawn.spawn_task', lambda task, **kwargs: spawned.append(task))
    # Relay wakes are held during the owner's quiet hours (00:00–08:00); this
    # specification exercises delivery, so it must not depend on the host clock.
    monkeypatch.setattr('lib.router.proactive.held.quiet_hours_active', lambda *args, **kwargs: False)
    registry = OwnedHumanGateRegistry()
    monkeypatch.setattr(human_guidance, 'human_gate_registry', registry)
    monkeypatch.setattr(human_guidance, '_ABORT_POLL_INTERVAL', 0.01)
    monkeypatch.setattr(_human, 'append_event', lambda task, event: None)
    monkeypatch.setattr(_finalize, 'append_event', lambda task, event: None)
    router = global_router(owner, create=True)
    router_reply = _running_reply(router['conversationId'], owner, 'router-request', 'router-task')
    project = tmp_path / 'project'
    project.mkdir()
    target = ProjectCoordinationRepository(owner).provision(
        str(project), title='Project coordinator', settings={}, command_id='route-to-project')
    project_reply = _running_reply(target['conversationId'], owner, 'project-request', 'project-task')
    ChannelStore(owner).update_account('dx', lambda account: {
        **account, 'enabled': True, 'identity': {'uid': OWNER_UID, 'mis': 'owner', 'name': 'Owner'},
        'commandChat': COMMAND_CHAT, 'frontierAtMs': 1})
    state = SimpleNamespace(owner=owner, registry=registry, spawned=spawned, project=str(project), workers=[],
                            router=router['conversationId'], router_turn=router_reply['turn']['turnId'],
                            target=target['conversationId'], project_turn=project_reply['turn']['turnId'])
    state.router_task = {'id': 'router-task', 'convId': state.router, '_userId': owner,
                         '_turnId': state.router_turn, '_attemptId': router_reply['attempt']['attemptId'],
                         'config': {'projectPath': router['projectPath']}}
    state.router_scope = {'user_id': owner, 'project_path': router_home_location(owner),
                          'conversation_id': state.router, 'binding_revision': router['revision']}
    state.project_task = {'id': 'project-task', 'convId': state.target, '_userId': owner,
                          '_turnId': state.project_turn, '_attemptId': project_reply['attempt']['attemptId'],
                          'config': {'projectPath': state.project}, 'toolRounds': [], 'messages': []}
    yield state
    # A failed assertion must not leave a waiting question polling a stopped authority.
    state.project_task['aborted'] = True
    for worker in state.workers:
        worker.join(10)
    from tests.support.chat_tasks import chat_task_registry
    chat_task_registry.pop('router-task', None)
    chat_task_registry.pop('project-task', None)
    agent_inbox.reset_for_test(state.router)
    agent_inbox.reset_for_test(state.target)


def _ask_in_thread(state):
    from lib.tasks_pkg.handlers.misc import _human
    row = {'toolCallId': 'call-ask', 'toolName': 'ask_human', 'query': 'ask'}
    result = []
    worker = threading.Thread(target=lambda: result.append(_human._handle_ask_human(
        state.project_task, None, 'ask_human', 'call-ask', dict(ASK), 1, row, None, None, False)),
        daemon=True)
    state.workers.append(worker)
    worker.start()
    _wait_until(lambda: len(state.registry) == 1)
    return worker, result, row


def _owner_answers_on_daxiang(state):
    """The owner's command-chat message, delivered by the real 大象 ingress into the router's reply."""
    from lib import agent_inbox
    from lib.channels.ingress import ingest
    from lib.channels.model import ChannelEvent, ThreadKey
    ingested = ingest(state.owner, ChannelEvent(
        thread=ThreadKey.parse(COMMAND_CHAT), external_id='7000000000000000003', sender_id=OWNER_UID,
        sender_name='Owner', text=ANSWER, sent_at_ms=1_700_000_000_000))
    [delivery] = ingested.deliveries
    assert delivery['conversationId'] == state.router and delivery['kind'] == 'human'
    assert delivery['dispatch'] == 'steered'
    [owner_steer] = [item for item in agent_inbox.pending_items(state.router, modes=['user-steer'])
                     if item.get('steerAuthor')]
    assert owner_steer['steerAuthor']['text'] == ANSWER
    return owner_steer['injectionId']


def test_the_owners_forwarded_daxiang_answer_ends_the_project_routers_wait(waiting):
    from lib import agent_inbox
    from lib.router.forwarding import route_to_project
    from lib.router.relay import question_relay_command_id
    worker, result, row = _ask_in_thread(waiting)

    # One nonhuman notice reached the running Global Router reply; it answers nothing there.
    [notice] = agent_inbox.pending_items(waiting.router, modes=['user-steer'])
    assert notice['injectionId'] == question_relay_command_id(
        waiting.owner, waiting.target, waiting.project_turn, 'call-ask')
    assert notice['steerAuthor'] is None
    for fact in (waiting.project, waiting.target, waiting.project_turn, row['guidanceId'], 'blocking=true',
                 ASK['question'], '- Weekend: Saturday 02:00', 'do not ask again', 'you are copied',
                 COMMAND_CHAT):
        assert fact in notice['value'], fact
    # Lead audit 2026-11-18 #5 (A6): the question itself is already in the owner's command chat.
    from lib.channels.model import ThreadKey
    from lib.channels.store import ChannelStore
    [asked] = ChannelStore(waiting.owner).active_outbox(ThreadKey.parse(COMMAND_CHAT))
    assert asked.origin['kind'] == 'project_question' and asked.origin['conversationId'] == waiting.target
    assert ASK['question'] in asked.text and row['guidanceId'] in asked.text

    steer_id = _owner_answers_on_daxiang(waiting)
    forwarded = route_to_project(waiting.router_task, waiting.router_scope, {
        'project_path': waiting.project, 'source_steer_id': steer_id,
        'note': 'Answers question ' + row['guidanceId']})
    assert forwarded['disposition'] == 'steered' and forwarded['context_disposition'] is None

    worker.join(10)
    assert not worker.is_alive() and result[0][1] == SUPERSEDED
    assert row['guidanceSuperseded'] is True and len(waiting.registry) == 0
    # One steer carries the owner's own words and the router's note as evidence;
    # its committed author keeps the verbatim words the forward is judged by.
    # 2026-11-26: the forward also names and restates the question it answers, so
    # neither the Project Router nor a human reads the answer as a new instruction.
    [answer] = agent_inbox.pending_items(waiting.target, modes=['user-steer'])
    assert answer['value'].startswith(ANSWER) and row['guidanceId'] in answer['value']
    assert ASK['question'] in answer['value']
    assert answer['steerAuthor']['text'] == ANSWER
    assert answer['steerAuthor']['origin']['forwardedFrom'] == {
        'conversationId': waiting.router, 'turnId': waiting.router_turn, 'steerId': steer_id,
        'questionId': row['guidanceId'], 'question': ASK['question']}
    assert forwarded['forwarded_from'] == answer['steerAuthor']['origin']['forwardedFrom']
    assert waiting.spawned == []


def _steer_into_reply(conversation, owner, command, text):
    """Commit an owner message steered into a running reply, as the real ingress does."""
    from lib.conversation_sync.command_service import ConversationTurnCommandService

    def never(*args, **kwargs):
        raise AssertionError('a steer starts no executor')
    service = ConversationTurnCommandService(build_user_message=never,
                                             was_aborted_after=lambda *a, **k: False,
                                             start_task=never)
    result = service.create_turn(conversation, owner, {
        'commandId': command, 'inputTurn': {'content': text}, 'config': {}, 'injectMode': 'steer'},
        request_started_at=time.time()).value
    assert result['steered'] is True, result
    return result


def test_the_routers_own_question_answered_as_a_steer_keeps_its_question_when_queued(
        semantic_authority, monkeypatch, tmp_path):
    """The reported journey in its production shape: the Global Router asked, the owner
    answered much later as a steer, and the Router's free-text note named the question id
    as "Owner's answer to question hg_…" (not the documented "Answers question …" form).
    The forward queued behind the Project Router's live reply; both the queued row and the
    landed Turn must still name the question, and the owner's words stay verbatim.
    """
    from lib import agent_inbox
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.message_queue import get_queue
    from lib.router.binding import global_router
    from lib.router.forwarding import route_to_project
    from lib.router.home import router_home_location
    from lib.router.proactive.questions import record_question
    from lib.turn_lifecycle import (abort_attempt, bind_task, create_turn_pair, get_turn,
                                    list_turns)
    from tests.support.chat_tasks import chat_task_registry, register_local_executor
    client, owner, _engine = semantic_authority
    monkeypatch.setattr('lib.storage.get_storage_client', client)
    monkeypatch.setattr('lib.scheduler.conversation_dispatch.get_storage_client', client)
    monkeypatch.setattr('lib.integration_state_repository.get_storage_client', client)
    monkeypatch.setattr('lib.router.home.router_home_root', lambda: str(tmp_path / 'router'))
    router = global_router(owner, create=True)
    router_pair = create_turn_pair(router['conversationId'], command_id='router-request',
                                   input_projection={'content': 'Look at the Token Plan.'}, config={},
                                   user_id=owner, conversation_defaults={'allowCreate': True})
    bind_task(router_pair['attempt']['attemptId'], 'router-task', user_id=owner)
    register_local_executor('router-task', conv_id=router['conversationId'],
                            attempt_id=router_pair['attempt']['attemptId'],
                            turn_id=router_pair['turn']['turnId'], user_id=owner)
    answer = '你直接用那个API key不行吗？就是我填到那个登录里面的那个呀。'
    steer_id = 'tmp_1481c216-8ad0-431d-b90f-8444d5348376'
    target = None
    _steer_into_reply(router['conversationId'], owner, steer_id, answer)
    project = tmp_path / 'project'
    project.mkdir()
    target = ProjectCoordinationRepository(owner).provision(
        str(project), title='Project coordinator', settings={}, command_id='route-to-project')
    project_pair = create_turn_pair(target['conversationId'], command_id='project-request',
                                    input_projection={'content': 'Working on the rollout.'}, config={},
                                    user_id=owner, conversation_defaults={'allowCreate': True})
    question_id = 'hg_9c30b4894d4c'
    question = '是否给百炼 Token Plan 一个只读 RAM AccessKey？'
    # The Global Router asked this question itself: its record lives under the router.
    record_question(owner, {
        'projectPath': router['projectPath'], 'coordinatorId': router['conversationId'],
        'turnId': router_pair['turn']['turnId'], 'toolCallId': 'call-ask',
        'guidanceId': question_id, 'blocking': False, 'question': question,
        'options': [], 'questions': []})
    task = {'id': 'router-task', 'convId': router['conversationId'], '_userId': owner,
            '_turnId': router_pair['turn']['turnId'],
            '_attemptId': router_pair['attempt']['attemptId'],
            'config': {'projectPath': router['projectPath']}}
    scope = {'user_id': owner, 'project_path': router_home_location(owner),
             'conversation_id': router['conversationId'], 'binding_revision': router['revision']}
    try:
        result = route_to_project(task, scope, {
            'project_path': str(project), 'source_steer_id': steer_id,
            'note': f"Owner's answer to question {question_id} (百炼 Token Plan 只读 RAM AccessKey): "
                    'the owner says to use the API key they already entered.'})
        assert result['disposition'] == 'queued'
        pointer = {'conversationId': router['conversationId'],
                   'turnId': router_pair['turn']['turnId'], 'steerId': steer_id,
                   'questionId': question_id, 'question': question}
        assert result['forwarded_from'] == pointer
        # The queue preview a human sees names the question too.
        [row] = get_queue(target['conversationId'], user_id=owner)
        assert row['steerFallback'] is True
        assert question_id in row['text'] and question in row['text']
        humans = [turn for turn in list_turns(target['conversationId'], user_id=owner)['turns']
                  if turn['actor'] == 'human']
        queued = humans[-1]
        assert queued['projection']['origin']['forwardedFrom'] == pointer
        assert queued['projection']['originalContent'] == answer
        assert question_id in queued['projection']['content'] and question in queued['projection']['content']
        # Land it: settle the occupying reply, then run the ordinary queue drain.
        import lib.message_queue as message_queue
        abort_attempt(project_pair['attempt']['attemptId'], user_id=owner)
        message_queue.dispatch_next_queued(target['conversationId'], user_id=owner)
        landed = get_turn(target['conversationId'], queued['turnId'], user_id=owner)
        assert landed['projection']['origin']['forwardedFrom'] == pointer
        assert landed['projection']['originalContent'] == answer
        assert question_id in landed['projection']['content'] and question in landed['projection']['content']
    finally:
        chat_task_registry.pop('router-task', None)
        agent_inbox.reset_for_test(router['conversationId'])
        if target is not None:
            agent_inbox.reset_for_test(target['conversationId'])


def test_a_delayed_answer_queued_then_landed_keeps_its_question(  # noqa: F811 (module parametrization)
        semantic_authority, monkeypatch, tmp_path):
    """The reported journey: an answer arriving after the steer window closes.

    The forward is queued behind the Project Router's live reply (``queued``,
    the UI's "insert window closed · queued #1"). Both the queued input Turn and
    the turn it becomes after landing must still name the question: a queue
    must never strip provenance and land a bare owner message.
    """
    from lib import agent_inbox
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.message_queue import get_queue
    from lib.router.binding import global_router
    from lib.router.forwarding import route_to_project
    from lib.router.home import router_home_location
    from lib.router.proactive.questions import record_question
    from lib.turn_lifecycle import (abort_attempt, bind_task, create_turn_pair, get_turn,
                                    list_turns)
    from tests.support.chat_tasks import chat_task_registry, register_local_executor
    client, owner, _engine = semantic_authority
    monkeypatch.setattr('lib.storage.get_storage_client', client)
    monkeypatch.setattr('lib.scheduler.conversation_dispatch.get_storage_client', client)
    monkeypatch.setattr('lib.integration_state_repository.get_storage_client', client)
    monkeypatch.setattr('lib.router.home.router_home_root', lambda: str(tmp_path / 'router'))
    router = global_router(owner, create=True)
    router_pair = create_turn_pair(router['conversationId'], command_id='router-request',
                                   input_projection={'content': 'Look at the Token Plan.'}, config={},
                                   user_id=owner, conversation_defaults={'allowCreate': True})
    bind_task(router_pair['attempt']['attemptId'], 'router-task', user_id=owner)
    register_local_executor('router-task', conv_id=router['conversationId'],
                            attempt_id=router_pair['attempt']['attemptId'],
                            turn_id=router_pair['turn']['turnId'], user_id=owner)
    project = tmp_path / 'project'
    project.mkdir()
    target = ProjectCoordinationRepository(owner).provision(
        str(project), title='Project coordinator', settings={}, command_id='route-to-project')
    # Live, but not steerable: no executor task is bound, so the steer window is closed.
    project_pair = create_turn_pair(target['conversationId'], command_id='project-request',
                                    input_projection={'content': 'Working on the rollout.'}, config={},
                                    user_id=owner, conversation_defaults={'allowCreate': True})
    question_id = 'hg_9c30b4894d4c'
    question = '是否给百炼 Token Plan 一个只读 RAM AccessKey？'
    record_question(owner, {
        'projectPath': str(project), 'coordinatorId': target['conversationId'],
        'turnId': project_pair['turn']['turnId'], 'toolCallId': 'call-ask',
        'guidanceId': question_id, 'blocking': False, 'question': question,
        'options': [], 'questions': []})
    task = {'id': 'router-task', 'convId': router['conversationId'], '_userId': owner,
            '_turnId': router_pair['turn']['turnId'],
            '_attemptId': router_pair['attempt']['attemptId'],
            'config': {'projectPath': router['projectPath']}}
    scope = {'user_id': owner, 'project_path': router_home_location(owner),
             'conversation_id': router['conversationId'], 'binding_revision': router['revision']}
    source_turn = router_pair['submittedTurn']['turnId']
    result = route_to_project(task, scope, {
        'project_path': str(project), 'source_turn_id': source_turn,
        'note': 'Answers question ' + question_id, 'answers_question_id': question_id})
    assert result['disposition'] == 'queued'
    # The queue preview a human sees names the question too.
    [row] = get_queue(target['conversationId'], user_id=owner)
    assert row['steerFallback'] is True and question_id in row['text'] and question in row['text']
    humans = [turn for turn in list_turns(target['conversationId'], user_id=owner)['turns']
              if turn['actor'] == 'human']
    queued = humans[-1]
    pointer = queued['projection']['origin']['forwardedFrom']
    assert pointer['questionId'] == question_id and pointer['question'] == question
    assert queued['projection']['originalContent'].startswith('Look at the Token Plan.')
    assert question_id in queued['projection']['content'] and question in queued['projection']['content']
    # Land it: settle the occupying reply, then run the ordinary queue drain
    # (the same entry the settlement hook uses). No executor is registered, so
    # the drain may fail to start a task; the pair and its projection persist.
    import lib.message_queue as message_queue
    abort_attempt(project_pair['attempt']['attemptId'], user_id=owner)
    message_queue.dispatch_next_queued(target['conversationId'], user_id=owner)
    landed = get_turn(target['conversationId'], queued['turnId'], user_id=owner)
    landed_pointer = landed['projection']['origin']['forwardedFrom']
    assert landed_pointer == pointer
    assert landed['projection']['originalContent'].startswith('Look at the Token Plan.')
    chat_task_registry.pop('router-task', None)
    agent_inbox.reset_for_test(router['conversationId'])


NOT_ANSWERS = ('forged-forward', 'edited-forward', 'peer-notice', 'channel-batch')


@pytest.mark.parametrize('case', NOT_ANSWERS)
def test_unverifiable_forwards_and_nonhuman_steers_never_answer(waiting, case):
    from lib import agent_inbox
    from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn
    from lib.turn_initiation import stamp_initiator
    worker, result, row = _ask_in_thread(waiting)
    steer_id = _owner_answers_on_daxiang(waiting)
    pointer = {'conversationId': waiting.router, 'turnId': waiting.router_turn, 'steerId': steer_id}
    if case == 'forged-forward':
        message = {'content': ANSWER, 'origin': {'initiator': 'human', 'forwardedFrom': {
            **pointer, 'steerId': 'steer-that-was-never-sent'}}}
    elif case == 'edited-forward':
        message = {'content': 'Tonight.', 'origin': {'initiator': 'human', 'forwardedFrom': pointer}}
    elif case == 'peer-notice':
        message = stamp_initiator({'content': 'The owner probably wants the weekend.',
                                   'origin': {'initiator': 'peer', 'sourceConversationId': waiting.router}},
                                  'peer')
    else:
        message = stamp_initiator({'content': '<channel-event>Alice: weekend is fine</channel-event>',
                                   'origin': {'initiator': 'channel', 'channel': {
                                       'channel': 'dx', 'thread': 'dx:gid:500'}}}, 'channel')
    assert dispatch_scheduled_turn(waiting.target, message, {}, user_id=waiting.owner, command_id='steer-' + case,
                                   input_actor='human', inject_mode='steer').disposition == 'steered'
    [pending] = agent_inbox.pending_items(waiting.target, modes=['user-steer'])
    assert pending['injectionId'] == 'steer-' + case
    time.sleep(0.5)  # dozens of polls of the waiting question
    assert worker.is_alive() and len(waiting.registry) == 1, f'{case} answered the question'
    waiting.project_task['aborted'] = True
    worker.join(10)
    assert not worker.is_alive() and 'guidanceSuperseded' not in row
