"""route_to_project forwards the owner's exact words through the ordinary turn command (R2)."""
from __future__ import annotations

from copy import deepcopy
import json
import os
from types import SimpleNamespace

import pytest

from lib.router import forwarding
from lib.router.forwarding import forward_command_id, route_to_project
from lib.router.home import router_home_location
from lib.scheduler.conversation_dispatch import ScheduledTurnDispatch

pytestmark = pytest.mark.unit
OWNER = 7
TEXT = '把 parser 的空指针修掉，\n并补一个回归测试。  '
MULTI = ('先修 parser 的空指针，并补回归测试。\n'
         '另外把 knowledge 论文的附录扩写得更详实。\n'
         '还有整个项目从 Tofu 朝 Rust 迁移，这个做了吗？')
PARSER_PART = '先修 parser 的空指针，并补回归测试。'
PAPER_PART = '另外把 knowledge 论文的附录扩写得更详实。'
# The fixture replaces the current-request resolution; one case needs the real one.
CURRENT_REQUEST_SOURCE = forwarding._current_request_source


class Bindings:
    def __init__(self):
        self.bound = None
        self.provisioned = []

    def read(self, path):
        if self.bound is None:
            return {'projectPath': path, 'conversationId': '', 'revision': 0, 'availability': 'unbound'}
        return dict(self.bound)

    def provision(self, path, *, title, settings, command_id):
        self.provisioned.append({'path': path, 'title': title, 'settings': settings,
                                 'command_id': command_id})
        self.bound = {'projectPath': path, 'conversationId': 'coordinator-project', 'revision': 1,
                      'availability': 'available'}
        return dict(self.bound)


@pytest.fixture
def r(tmp_path, monkeypatch):
    from lib.conversations import project_coordination
    monkeypatch.setattr('lib.router.home.router_home_root', lambda: str(tmp_path / 'router'))
    project = tmp_path / 'project'
    project.mkdir()
    turns = {'human-1': {'conversationId': 'router', 'turnId': 'human-1', 'actor': 'human',
                         'projectionRevision': 2, 'projection': {'content': TEXT}}}

    def router_turn(owner, conversation, turn_id):
        assert owner == OWNER and conversation == 'router'
        if turn_id not in turns:
            raise ValueError('Turn does not exist')
        return deepcopy(turns[turn_id])

    state = type('State', (), {})()
    state.source = {'conversationId': 'router', 'turnId': 'human-1', 'projectionRevision': 2}

    def current_source(task, scope):
        if isinstance(state.source, Exception):
            raise state.source
        return dict(state.source)
    monkeypatch.setattr(forwarding, '_router_turn', router_turn)
    monkeypatch.setattr(forwarding, '_current_request_source', current_source)
    bindings = Bindings()
    monkeypatch.setattr(project_coordination, 'ProjectCoordinationRepository', lambda owner: bindings)
    calls, dispositions = [], []

    def dispatch(conversation, message, tools, **kwargs):
        calls.append({'conversation': conversation, 'message': deepcopy(message), 'tools': tools, **kwargs})
        return ScheduledTurnDispatch(dispositions.pop(0) if dispositions else 'started', 'task-1')
    state.project, state.turns, state.bindings = str(project), turns, bindings
    state.calls, state.dispositions = calls, dispositions
    state.scope = {'user_id': OWNER, 'project_path': router_home_location(OWNER),
                   'conversation_id': 'router', 'binding_revision': 1}
    state.task = {'id': 'router-task', 'convId': 'router', '_userId': OWNER,
                  'config': {'codeExecEnabled': True, 'searchMode': 'single', 'model': 'router-model'}}
    state.route = lambda **args: route_to_project(state.task, state.scope, args, dispatch=dispatch)
    return state


def test_forwards_the_owner_text_byte_identical_with_its_provenance(r):
    result = r.route(project_path=r.project, source_turn_id='human-1')
    [call] = r.calls
    assert call['conversation'] == 'coordinator-project'
    message = call['message']
    assert message['originalContent'] == TEXT
    assert message['content'].startswith(TEXT + '\n\n' + forwarding.ROUTER_EVIDENCE_HEADER)
    assert 'forwarded from Global Router conversation router, Turn human-1' in message['content']
    assert message['origin'] == {
        'initiator': 'human', 'forwardedFrom': {'conversationId': 'router', 'turnId': 'human-1'}}
    assert call['input_actor'] == 'human' and call['inject_mode'] == 'steer' and call['user_id'] == OWNER
    assert call['command_id'] == forward_command_id('router', {'turnId': 'human-1'}, r.project)
    assert result['disposition'] == 'started' and result['project_router_created'] is True
    assert result['context_disposition'] is None
    [provisioned] = r.bindings.provisioned
    assert provisioned['settings'] == {'codeExecEnabled': True, 'searchMode': 'single'}


def test_a_multi_project_owner_message_routes_only_each_projects_verbatim_part(r, tmp_path):
    """2026-11-26: one owner message reached unrelated leads whole; each gets only its part."""
    import hashlib
    r.turns['human-1']['projection']['content'] = MULTI
    paper_project = tmp_path / 'paper-project'
    paper_project.mkdir()
    first = r.route(project_path=r.project, source_turn_id='human-1', owner_excerpt=PARSER_PART,
                    note='Parser work for this project.')
    second = r.route(project_path=str(paper_project), source_turn_id='human-1', owner_excerpt=PAPER_PART,
                     note='Appendix work for this project.')
    parser_call, paper_call = r.calls
    assert parser_call['message']['originalContent'] == PARSER_PART
    assert paper_call['message']['originalContent'] == PAPER_PART
    for call, own, other in ((parser_call, PARSER_PART, 'knowledge 论文'),
                             (paper_call, PAPER_PART, 'parser 的空指针')):
        assert own in call['message']['content'] and other not in call['message']['content']
        assert 'only the verbatim part' in call['message']['content']
        assert 'not your task' in call['message']['content']
        assert 'Router note (reference only, not a task)' in call['message']['content']
        assert (call['message']['origin']['forwardedFrom']['excerpt']
                == hashlib.sha256(own.encode()).hexdigest())
    # The Rust item belongs to no project here: it entered no project's request.
    assert all('Rust 迁移' not in json.dumps(call['message'], ensure_ascii=False) for call in r.calls)
    assert first['command_id'] != second['command_id']


def test_an_item_that_belongs_to_no_project_is_never_forwarded(r):
    r.turns['human-1']['projection']['content'] = MULTI
    r.route(project_path=r.project, source_turn_id='human-1', owner_excerpt=PARSER_PART)
    [call] = r.calls
    assert call['message']['originalContent'] == PARSER_PART
    for unassigned in ('knowledge 论文', 'Rust 迁移'):
        assert unassigned not in json.dumps(call['message'], ensure_ascii=False)
    # An unassigned item is not project work: the router home takes it, where the
    # router handles or delegates it, and refusing the forward makes that explicit.
    os.makedirs(r.scope['project_path'], exist_ok=True)
    with pytest.raises(ValueError, match='delegate home work'):
        r.route(project_path=r.scope['project_path'], source_turn_id='human-1',
                owner_excerpt='还有整个项目从 Tofu 朝 Rust 迁移，这个做了吗？')
    assert len(r.calls) == 1


def test_an_owner_excerpt_must_be_a_verbatim_part_of_the_owner_message(r):
    r.turns['human-1']['projection']['content'] = MULTI
    with pytest.raises(ValueError, match='exact, contiguous part'):
        r.route(project_path=r.project, source_turn_id='human-1',
                owner_excerpt='修掉 parser 的空指针。')
    assert not r.calls and not r.bindings.provisioned


def test_a_boundary_whitespace_does_not_make_the_excerpt_unverbatim(r):
    r.turns['human-1']['projection']['content'] = MULTI
    r.route(project_path=r.project, source_turn_id='human-1',
            owner_excerpt=' ' + PARSER_PART + '  ')
    [call] = r.calls
    assert call['message']['originalContent'] == PARSER_PART


def test_owner_excerpt_is_part_of_the_forward_identity(r):
    r.turns['human-1']['projection']['content'] = MULTI
    first = r.route(project_path=r.project, source_turn_id='human-1', owner_excerpt=PARSER_PART)
    again = r.route(project_path=r.project, source_turn_id='human-1', owner_excerpt=PARSER_PART,
                    note='new evidence')
    other = r.route(project_path=r.project, source_turn_id='human-1', owner_excerpt=PAPER_PART)
    assert first['command_id'] == again['command_id']
    assert first['command_id'] != other['command_id']
    assert first['command_id'] != forward_command_id('router', {'turnId': 'human-1'}, r.project)


def test_a_standing_instruction_forwards_its_whole_frozen_text(r):
    with pytest.raises(ValueError, match='standing instruction'):
        r.route(project_path=r.project, instruction_id='ri-1', event_id='dx:1',
                owner_excerpt='part')
    assert not r.calls


def test_forwards_the_owner_images_and_media_refs_from_the_verified_source_turn(r):
    """2026-11-24: a screenshot named only in a Router note reached no project."""
    link = '/api/images/1795490773201_8db2cbc0.jpg'
    media = {'attachmentId': 'media-1', 'kind': 'document', 'name': 'spec.pdf', 'status': 'ready'}
    r.turns['human-1']['projection'].update({
        'images': [
            {'url': link, 'preview': '/proxy/15000' + link, 'mediaType': 'image/jpeg',
             'caption': 'owner shot', 'sizeKB': 320, 'base64': 'inline-bytes'},
            {'preview': 'data:image/png;base64,AAAA'},
        ],
        'attachments': [media],
    })
    result = r.route(project_path=r.project, source_turn_id='human-1')
    [call] = r.calls
    message = call['message']
    assert message['originalContent'] == TEXT and message['content'].startswith(TEXT)
    assert message['images'] == [{'preview': link, 'url': link, 'mediaType': 'image/jpeg',
                                  'caption': 'owner shot', 'sizeKB': 320}]
    assert 'inline-bytes' not in json.dumps(message) and 'data:image' not in json.dumps(message)
    assert message['attachments'] == [media]
    assert result['forwarded_from'] == {'conversationId': 'router', 'turnId': 'human-1'}


def test_a_steered_owner_screenshot_reaches_the_forwarded_input(r, monkeypatch):
    from lib.turn_initiation import steered_input_turn
    link = '/api/images/steered-shot.png'
    steer_id = 'steer-owner'
    record = {'blockId': 'injection:user-steer:' + steer_id, 'commandId': steer_id,
              'deliveryState': 'delivered', 'author': {'actor': 'human', 'text': TEXT},
              'previews': [{'text': TEXT, 'images': [
                  {'url': link, 'preview': link, 'caption': 'owner shot'}]}]}
    r.turns['reply-1'] = {'conversationId': 'router', 'turnId': 'reply-1', 'actor': 'assistant',
                          'projectionRevision': 9,
                          'projection': {'content': 'Router reply text', '_userSteerInjects': [record]}}
    steered = steered_input_turn(r.turns['reply-1'], steer_id)
    monkeypatch.setattr(forwarding, '_current_steer_source',
                        lambda task, scope, source_steer_id: steered if source_steer_id == steer_id else None)
    result = r.route(project_path=r.project, source_steer_id=steer_id)
    [call] = r.calls
    assert call['message']['originalContent'] == TEXT and call['message']['content'].startswith(TEXT)
    assert call['message']['images'] == [{'preview': link, 'url': link, 'caption': 'owner shot'}]
    assert 'attachments' not in call['message']
    assert result['forwarded_from'] == {'conversationId': 'router', 'turnId': 'reply-1',
                                        'steerId': steer_id}
    # A steered multi-item message is scoped the same way: only the excerpt travels.
    import hashlib
    excerpt = TEXT.split('\n')[0]
    r.route(project_path=r.project, source_steer_id=steer_id, owner_excerpt=excerpt)
    scoped = r.calls[1]
    assert scoped['message']['originalContent'] == excerpt
    assert scoped['message']['images'] == [{'preview': link, 'url': link, 'caption': 'owner shot'}]
    assert scoped['message']['origin']['forwardedFrom'] == {
        'conversationId': 'router', 'turnId': 'reply-1', 'steerId': steer_id,
        'excerpt': hashlib.sha256(excerpt.encode()).hexdigest()}


def test_replay_reuses_the_command_and_the_existing_project_router(r):
    first = r.route(project_path=r.project + '/', source_turn_id='human-1')
    second = r.route(project_path=r.project, source_turn_id='human-1')
    assert first['command_id'] == second['command_id'] == r.calls[0]['command_id'] == r.calls[1]['command_id']
    assert len(r.bindings.provisioned) == 1 and second['project_router_created'] is False
    other = r.route(project_path=r.project, source_turn_id='human-1', note='context')
    assert other['command_id'] == first['command_id']


@pytest.mark.parametrize('forward', ['started', 'steered', 'queued'])
def test_note_is_nonhuman_context_of_the_same_request_never_the_owner_text(r, forward):
    """The note is evidence inside the one authorized request, not a second input.

    A second input became its own synthetic Coordinator request when the steer
    window was closed; the note therefore rides the forwarded input, while the
    owner's verbatim words (``originalContent``) stay the compared authority.
    """
    r.dispositions[:] = [forward]
    result = r.route(project_path=r.project, source_turn_id='human-1', note='The owner prefers small PRs.')
    [call] = r.calls
    assert call['message']['originalContent'] == TEXT
    assert call['message']['content'].startswith(TEXT)
    assert 'nonhuman' in call['message']['content'] and 'small PRs' in call['message']['content']
    assert '_initiator' not in call['message']
    assert call['message']['origin'] == {'initiator': 'human', 'forwardedFrom': {
        'conversationId': 'router', 'turnId': 'human-1'}}
    assert result['disposition'] == forward and result['context_disposition'] is None


QUESTION_ID = 'hg_9c30b4894d4c'
QUESTION = '是否给百炼 Token Plan 一个只读 RAM AccessKey？'
PROJECT_QUESTION_ID = 'hg_0123456789ab'


@pytest.fixture
def questions(monkeypatch):
    """The durable question index as the forward reads it (owner-scoped records)."""
    from lib.router.proactive import questions as owner_questions
    records = {
        ('router', QUESTION_ID): {'guidanceId': QUESTION_ID, 'coordinatorId': 'router',
                                  'projectPath': '/router/home', 'question': QUESTION},
        ('coordinator-project', PROJECT_QUESTION_ID): {
            'guidanceId': PROJECT_QUESTION_ID, 'coordinatorId': 'coordinator-project',
            'projectPath': '/some/project', 'question': 'Which migration window?'},
        ('another-project', 'hg_other_project'): {
            'guidanceId': 'hg_other_project', 'coordinatorId': 'another-project',
            'projectPath': '/other', 'question': 'Unrelated question'},
    }

    def read_question(owner, guidance_id, *, coordinator_ids, client=None):
        assert owner == OWNER
        return next((dict(value) for (coordinator, key), value in records.items()
                     if key == guidance_id and coordinator in coordinator_ids), None)
    monkeypatch.setattr(owner_questions, 'read_question', read_question)
    return records


@pytest.mark.parametrize('question_id', [QUESTION_ID, PROJECT_QUESTION_ID])
def test_a_forwarded_owner_answer_names_and_restates_its_question(r, questions, question_id):
    """2026-11-26: a delayed owner answer landed as a bare instruction in the project."""
    result = r.route(project_path=r.project, source_turn_id='human-1',
                     answers_question_id=question_id)
    [call] = r.calls
    record = next(value for (_coordinator, key), value in questions.items() if key == question_id)
    forwarded = call['message']['origin']['forwardedFrom']
    assert forwarded['questionId'] == question_id
    assert forwarded['question'] == record['question']
    assert call['message']['originalContent'] == TEXT
    assert question_id in call['message']['content'] and record['question'] in call['message']['content']
    assert result['forwarded_from'] == forwarded


def test_the_documented_answer_note_attaches_the_same_attribution(r, questions):
    r.route(project_path=r.project, source_turn_id='human-1',
            note='Answers question ' + QUESTION_ID)
    [call] = r.calls
    forwarded = call['message']['origin']['forwardedFrom']
    assert forwarded['questionId'] == QUESTION_ID and forwarded['question'] == QUESTION
    assert 'Router note (reference only, not a task):' in call['message']['content']


def test_a_note_names_the_recorded_question_in_any_phrasing(r, questions):
    """2026-11-26 production: "Owner's answer to question hg_…", with no explicit argument."""
    r.route(project_path=r.project, source_turn_id='human-1',
            note=f"Owner's answer to question {QUESTION_ID} (百炼 Token Plan 只读 RAM AccessKey): "
                 'the owner says to use the API key already entered in login.')
    [call] = r.calls
    forwarded = call['message']['origin']['forwardedFrom']
    assert forwarded['questionId'] == QUESTION_ID and forwarded['question'] == QUESTION
    assert call['message']['originalContent'] == TEXT
    assert QUESTION_ID in call['message']['content'] and QUESTION in call['message']['content']


def test_a_note_naming_two_recorded_questions_attributes_neither(r, questions):
    r.route(project_path=r.project, source_turn_id='human-1',
            note=f'Answers question {QUESTION_ID}; also see {PROJECT_QUESTION_ID}.')
    [call] = r.calls
    assert 'questionId' not in call['message']['origin']['forwardedFrom']
    assert 'forwarded from Global Router conversation router' in call['message']['content']


def test_a_note_resolves_one_recorded_question_among_unknown_ids(r, questions):
    r.route(project_path=r.project, source_turn_id='human-1',
            note=f'Answers question {QUESTION_ID}; hg_ffffffffffff is unrelated.')
    [call] = r.calls
    assert call['message']['origin']['forwardedFrom']['questionId'] == QUESTION_ID


def test_an_unknown_or_foreign_question_never_labels_the_forward(r, questions):
    with pytest.raises(ValueError, match='not an owner question'):
        r.route(project_path=r.project, source_turn_id='human-1',
                answers_question_id='hg_never_asked')
    with pytest.raises(ValueError, match='not an owner question'):
        r.route(project_path=r.project, source_turn_id='human-1',
                answers_question_id='hg_other_project')
    assert not r.calls
    # A free-text note naming no recorded question still forwards the owner's
    # words, with the generic source provenance and no invented question.
    r.route(project_path=r.project, source_turn_id='human-1',
            note='Answers question hg_never_asked')
    [call] = r.calls
    assert 'questionId' not in call['message']['origin']['forwardedFrom']
    assert 'forwarded from Global Router conversation router' in call['message']['content']


def test_a_standing_instruction_has_no_answered_question(r):
    with pytest.raises(ValueError, match='standing instruction has none'):
        r.route(project_path=r.project, instruction_id='ri-1', event_id='dx:1',
                answers_question_id=QUESTION_ID)
    assert not r.calls


@pytest.mark.parametrize('case', ['other-turn', 'synthetic-request'])
def test_only_the_owner_message_of_the_current_request_can_be_forwarded(r, case):
    if case == 'synthetic-request':
        r.source = PermissionError('Synthetic input cannot authorize new workers')
        with pytest.raises(PermissionError, match='Synthetic'):
            r.route(project_path=r.project, source_turn_id='human-1')
    else:
        r.turns['human-0'] = {**r.turns['human-1'], 'turnId': 'human-0'}
        with pytest.raises(PermissionError, match='current request'):
            r.route(project_path=r.project, source_turn_id='human-0')
    assert not r.calls and not r.bindings.provisioned


def test_a_request_steered_into_the_reply_is_forwarded_only_by_its_steer(r, monkeypatch):
    """An owner message steered into a reply to nonhuman input is that reply's request.
    The reply Turn's own text is the router's, never the owner's: source_turn_id refuses."""
    from lib.identity import PrincipalContext
    from lib.project_dispatch import delegation
    steered = {'conversationId': 'router', 'turnId': 'reply-1', 'projectionRevision': 1,
               'steerId': 'steer-owner'}
    principal = PrincipalContext.user(subject_id='owner', owner_user_id=OWNER, tenant_id='tenant')
    monkeypatch.setattr(delegation, 'source_for_task', lambda *args, **kwargs: (principal, steered, {}))
    monkeypatch.setattr('lib.project_dispatch.repository.ProjectDispatchRepository',
                        lambda owner, project: SimpleNamespace(owner=owner, project=project))
    monkeypatch.setattr(forwarding, '_current_request_source', CURRENT_REQUEST_SOURCE)
    r.turns['reply-1'] = {'conversationId': 'router', 'turnId': 'reply-1', 'actor': 'assistant',
                          'projectionRevision': 9, 'projection': {'content': 'Router reply text'}}
    with pytest.raises(PermissionError, match='forward it with source_steer_id'):
        r.route(project_path=r.project, source_turn_id='reply-1')
    assert not r.calls and not r.bindings.provisioned


def test_target_must_be_an_existing_project_other_than_the_home(r, tmp_path):
    for path in (str(tmp_path / 'missing'), 'relative/project', r.scope['project_path']):
        with pytest.raises(ValueError):
            r.route(project_path=path, source_turn_id='human-1')
    with pytest.raises(ValueError, match='source_turn_id or source_steer_id is required'):
        r.route(project_path=r.project)
    with pytest.raises(ValueError, match='standing instruction'):
        r.route(project_path=r.project, source_turn_id='human-1', event_id='dx:1')
    assert not r.calls


@pytest.mark.parametrize('disposition, started', [('start_failed', None), ('target_missing', False)])
def test_an_unaccepted_forward_is_reported_not_hidden(r, disposition, started):
    r.dispositions[:] = [disposition]
    with pytest.raises(ValueError) as caught:
        r.route(project_path=r.project, source_turn_id='human-1')
    assert caught.value.execution_started is started


class _Outcome:
    def __init__(self, value):
        self.value = value


@pytest.mark.parametrize('lane, expected', [('busy', 'steered'), ('idle', 'started')])
def test_ordinary_turn_command_steers_a_busy_target_and_starts_an_idle_one(r, monkeypatch, lane, expected):
    from lib.scheduler import conversation_dispatch
    payloads = []

    class Commands:
        def create_turn(self, conversation, owner, payload, *, request_started_at):
            payloads.append((conversation, owner, deepcopy(payload)))
            return _Outcome({'steered': True, 'blockId': 'block'} if lane == 'busy'
                            else {'attempt': {'taskId': 'project-task'}})

    class Storage:
        def query(self, operation, payload):
            assert operation == 'conversation.get' and payload['user_id'] == OWNER
            return {'metadata': {'settings': {'projectPath': r.project}}}
    monkeypatch.setattr(conversation_dispatch, 'conversation_turn_commands', Commands())
    monkeypatch.setattr(conversation_dispatch, 'get_storage_client', lambda: Storage())
    result = route_to_project(r.task, r.scope, {'project_path': r.project, 'source_turn_id': 'human-1'})
    [(conversation, owner, payload)] = payloads
    assert (conversation, owner) == ('coordinator-project', OWNER)
    assert payload['injectMode'] == 'steer' and payload['inputActor'] == 'human'
    assert payload['commandId'] == forward_command_id('router', {'turnId': 'human-1'}, r.project)
    assert payload['inputTurn']['originalContent'] == TEXT
    assert payload['inputTurn']['content'].startswith(TEXT) and '_initiator' not in payload['inputTurn']
    assert payload['inputTurn']['origin']['forwardedFrom'] == {'conversationId': 'router',
                                                              'turnId': 'human-1'}
    assert result['disposition'] == expected


@pytest.mark.parametrize('lane', ['busy', 'idle'])
def test_forwarded_media_survives_the_ordinary_turn_command(r, monkeypatch, lane):
    from lib.scheduler import conversation_dispatch
    link = '/api/images/owner-shot.png'
    media = {'attachmentId': 'media-2', 'kind': 'document', 'name': 'evidence.pdf', 'status': 'ready'}
    r.turns['human-1']['projection'].update({
        'images': [{'url': link, 'preview': link}], 'attachments': [media]})
    payloads = []

    class Commands:
        def create_turn(self, conversation, owner, payload, *, request_started_at):
            payloads.append(deepcopy(payload))
            return _Outcome({'steered': True, 'blockId': 'block'} if lane == 'busy'
                            else {'attempt': {'taskId': 'project-task'}})

    class Storage:
        def query(self, operation, payload):
            return {'metadata': {'settings': {'projectPath': r.project}}}
    monkeypatch.setattr(conversation_dispatch, 'conversation_turn_commands', Commands())
    monkeypatch.setattr(conversation_dispatch, 'get_storage_client', lambda: Storage())
    route_to_project(r.task, r.scope, {'project_path': r.project, 'source_turn_id': 'human-1'})
    [payload] = payloads
    assert payload['inputTurn']['images'] == [{'preview': link, 'url': link}]
    assert payload['inputTurn']['attachments'] == [media]
