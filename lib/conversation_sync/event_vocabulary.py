"""Canonical event and phase string vocabulary shared across layers.

The registry, field specs and typed constructors remain in
:mod:`lib.agent_core.events`, which re-exports these classes. Storage-side
projection code needs only the string vocabulary, so it imports this neutral
module instead of initializing the execution event registry.
"""


class EventType:
    """Canonical event ``type`` string constants.

    Reference these instead of bare strings in emission code, via the typed
    constructor — never a raw ``{'type': ...}`` dict literal::

        emit_phase(task, Phase.WORKING, detail='…')

    (``Phase``/``build_phase``/``emit_phase`` in ``lib.agent_core.events`` are
    the typed pair for the PHASE event's ``phase`` field — use them for status
    pushes.)

    See ``docs/contracts/EVENTS.md`` for the full emit discipline.
    """

    # ── lifecycle ──
    STATE = 'state'
    PHASE = 'phase'
    ROUND_START = 'round_start'
    ROUND_END = 'round_end'
    DONE = 'done'
    ERROR = 'error'
    ABORTED = 'aborted'
    RETRY_RESET = 'retry_reset'
    MODEL_REQUEST_START = 'model_request_start'
    MODEL_REQUEST_COMPLETE = 'model_request_complete'
    MODEL_FALLBACK = 'model_fallback'
    # ── content ──
    DELTA = 'delta'
    DELTA_RESET = 'delta_reset'
    # ── tool ──
    TOOL_START = 'tool_start'
    TOOL_EFFECT = 'tool_effect'
    TOOL_PROGRESS = 'tool_progress'
    WORKSPACE_ADMISSION_WAIT = 'workspace_admission_wait'
    TOOL_RESULT = 'tool_result'
    TOOL_COMPLETE = 'tool_complete'
    TOOL_SCHEMA_REJECTED = 'tool_schema_rejected'
    TOOL_WIRE_PROJECTION = 'tool_wire_projection'
    TOOL_COMPACTED = 'tool_compacted'
    TOOL_CALL_REPLAY = 'tool_call_replay'
    PROGRAM_START = 'program_start'
    PROGRAM_OUTPUT = 'program_output'
    PROGRAM_PROGRESS = 'program_progress'
    # ── context ──
    ROUND_USAGE = 'round_usage'
    ROUND_COMMITTED = 'round_committed'
    MESSAGES_SNAPSHOT = 'messages_snapshot'
    COMPACTION = 'compaction'
    COMPACTION_DONE = 'compaction_done'
    COMPACTION_RESUME = 'compaction_resume'
    COMPACTION_REQUEST_SIZE = 'compaction_request_size'
    MEMORY_PREFETCH = 'memory_prefetch'
    PREFERENCES_APPLIED = 'preferences_applied'
    PREFERENCE_LEARNED = 'preference_learned'
    RELATED_CONVERSATIONS = 'related_conversations'
    PROJECT_EXTERNAL_EDIT = 'project_external_edit'
    WORKSPACE_ROOT_ADDED = 'workspace_root_added'
    # ── interaction (require client response) ──
    HUMAN_GUIDANCE_REQUEST = 'human_guidance_request'
    WRITE_APPROVAL_REQUEST = 'write_approval_request'
    APPROVAL_REQUIRED = 'approval_required'
    STDIN_REQUEST = 'stdin_request'
    STDIN_RESOLVED = 'stdin_resolved'
    CUSTOM_TOOL_CALL = 'custom_tool_call'
    # ── flow engine (Planner/Worker/Critic/VU graphs via FlowExecutor) ──
    # Renamed from endpoint_* when the endpoint chat mode was retired
    # (2026-08-27). No frontend reads the names; turns are the render
    # authority, so the rename is server-internal.
    FLOW_ITERATION = 'flow_iteration'
    FLOW_PLANNER_DONE = 'flow_planner_done'
    FLOW_CRITIC_MSG = 'flow_critic_msg'
    FLOW_NEW_TURN = 'flow_new_turn'
    FLOW_COMPLETE = 'flow_complete'
    # ── swarm ──
    SWARM_PHASE = 'swarm_phase'
    SWARM_INBOX_INJECT = 'swarm_inbox_inject'
    SWARM_AGENT_PHASE = 'swarm_agent_phase'
    SWARM_AGENT_PROGRESS = 'swarm_agent_progress'

    SWARM_MESSAGE_RECEIPT = 'swarm_message_receipt'
    SWARM_AGENT_COMPLETE = 'swarm_agent_complete'
    SWARM_AGENT_ERROR = 'swarm_agent_error'
    SWARM_AGENT_TOOL_CALL = 'swarm_agent_tool_call'
    # ── autopilot ──
    AUTOPILOT_VU_START = 'autopilot_vu_start'
    AUTOPILOT_VU_EVENT = 'autopilot_vu_event'
    AUTOPILOT_VU_DONE = 'autopilot_vu_done'
    AUTOPILOT_VU_CANCEL = 'autopilot_vu_cancel'
    AUTOPILOT_RUN_CONCLUDED = 'autopilot_run_concluded'
    # ── presence (cross-conversation live coordination) ──
    PRESENCE = 'presence'
    PEER_INBOX_INJECT = 'peer_inbox_inject'
    # ── human steering (mid-turn human interjection) ──
    USER_STEER_INJECT = 'user_steer_inject'
    # ── detached run_command completion (background command) ──
    BACKGROUND_COMMAND_INJECT = 'background_command_inject'
    # ── artifact / scheduler / transport ──
    ARTIFACT = 'artifact'
    TIMER_POLL_CHECK = 'timer_poll_check'
    SSE_TIMEOUT = 'sse_timeout'
    PING = 'ping'


class Phase:
    """Canonical ``phase`` values for the :data:`EventType.PHASE` event.

    Reference these instead of bare strings in emission code, via the typed
    constructor — never a raw ``phase='...'`` literal::

        emit_phase(task, Phase.RETRYING, detail='…', attempt=1)

    Adding a NEW phase = add the constant here + a :class:`PhaseSpec` in
    ``_PHASE_SPECS`` in ``lib.agent_core.events`` (the drift test enforces the
    pair).  Frontend-local phase states the client derives itself (e.g.
    ``thinking_active``) are NOT pushed and deliberately NOT registered here.
    """

    # ── chat turn (the streaming status row — shared frontend contract) ──
    LLM_THINKING = 'llm_thinking'
    TOOL_EXEC = 'tool_exec'
    RETRYING = 'retrying'
    WAITING_MODEL = 'waiting_model'
    STREAM_STALLED = 'stream_stalled'
    EXECUTOR_QUEUED = 'executor_queued'
    WORKING = 'working'
    COMPACTING = 'compacting'
    TODO_CONTINUATION = 'todo_continuation'
    INTENT_STALL_NUDGE = 'intent_stall_nudge'
    TOOL_HISTORY_RESTORED = 'tool_history_restored'
    TOOL_AUTHORITY = 'tool_authority'
    # ── motion_video channel ──
    RESEARCH = 'research'
    SCRIPT_DONE = 'script_done'
    PARSE = 'parse'
    STORYBOARD = 'storyboard'
    NARRATE = 'narrate'
    COMPOSE = 'compose'
    CONCAT = 'concat'
    BURN_IN = 'burn_in'
    MUX = 'mux'
    REGEN = 'regen'
    # ── podcast channel ──
    SCRIPT = 'script'
    AUDIO = 'audio'
    # ── research / longform channels (shared value) ──
    START = 'start'
    # research action runtime: the tool-epoch agent loop is executing
    AGENT = 'agent'
