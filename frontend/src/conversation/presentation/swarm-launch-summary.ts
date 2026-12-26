/**
 * Lightweight swarm launch receipt, failure, and status-label helpers safe for
 * eager conversation view-model/outline chunks (zero timeline merge or panel
 * formatting overhead — those stay in `swarm-agent-presentation.ts`).
 */
type Row = Record<string, any>;

const row = (value: unknown): Row => value && typeof value === 'object'
  && !Array.isArray(value) ? value as Row : {};
const rows = (value: unknown): Row[] => Array.isArray(value)
  ? value.filter(item => item && typeof item === 'object') : [];
const terminal = (status: unknown): boolean => [
  'done', 'completed', 'failed', 'error', 'aborted', 'cancelled', 'canceled', 'interrupted',
].includes(String(status ?? ''));

/* A worker's own chat loop forwards its PHASE values (packages/tofu-core-rs/src,
 * chat domain) beside the swarm's words; each is evidence of a running worker. */
const forwardedChatPhases = [
  'llm_thinking', 'tool_exec', 'waiting_model', 'stream_stalled', 'executor_queued',
  'working', 'compacting', 'todo_continuation', 'intent_stall_nudge',
  'tool_history_restored', 'tool_authority',
];
export const SWARM_ACTIVE_PHASES = new Set([
  'running', 'starting', 'thinking', 'tool_use', 'writing', 'searching',
  'coding', 'analyzing', 'retrying', ...forwardedChatPhases,
]);
export const SWARM_QUEUED_PHASES = new Set(['pending', 'queued', 'waiting']);

export const isSwarmAdmissionWait = (agent: Row): boolean => SWARM_QUEUED_PHASES.has(String(agent.status || ''))
  && ['capacity', 'dependencies'].includes(agent.waitReason);

/** Phase-only start frames are worker evidence, never still-queued stubs. */
export function swarmAgentStatus(agent: Row): string {
  const status = String(agent.status || '');
  if (terminal(status)) return status === 'completed' ? 'done' : status;
  if (status === 'stalled') return status;
  if (isSwarmAdmissionWait(agent)) return 'pending';
  if (SWARM_ACTIVE_PHASES.has(status) || SWARM_ACTIVE_PHASES.has(String(agent.phase || ''))) return 'running';
  if (SWARM_QUEUED_PHASES.has(status) || (!status && SWARM_QUEUED_PHASES.has(agent.phase))) return 'pending';
  return status || 'unknown';
}

/** A non-admitted worker is not idle by choice; show the evidenced blocker. */
export function swarmAgentWaitLabel(agent: Row,
  tt: (key: string, fallback: string) => string): string {
  if (swarmAgentStatus(agent) !== 'pending') return '';
  if (agent.waitReason === 'dependencies') return tt('swarm.wait.dependencies', 'Waiting for prerequisites');
  if (agent.waitReason === 'capacity') return tt('swarm.wait.capacity', 'Waiting for capacity');
  return tt('swarm.wait.pending', 'Waiting to start');
}

export type SwarmLabelText = (key: string, fallback: string,
  args?: Readonly<Record<string, string | number>>) => string;

const phaseWords: Readonly<Record<string, readonly [string, string]>> = {
  thinking: ['swarm.phase.thinking', 'Thinking…'],
  llm_thinking: ['swarm.phase.thinking', 'Thinking…'],
  writing: ['swarm.phase.writing', 'Writing…'],
  tool_use: ['swarm.phase.tool_use', 'Using tools'],
  tool_exec: ['swarm.phase.tool_use', 'Using tools'],
  searching: ['swarm.phase.searching', 'Searching…'],
  coding: ['swarm.phase.coding', 'Coding…'],
  analyzing: ['swarm.phase.analyzing', 'Analyzing…'],
  retrying: ['swarm.phase.retrying', 'Retrying…'],
  waiting_model: ['swarm.phase.waitingModel', 'Waiting for model…'],
  stream_stalled: ['swarm.phase.streamStalled', 'Model output stalled'],
  compacting: ['swarm.phase.compacting', 'Compacting context…'],
  executor_queued: ['swarm.wait.capacity', 'Waiting for capacity'],
};

/** One status word per agent state for every surface that names it. */
export function swarmAgentPhaseLabel(agent: Row, tt: SwarmLabelText): string {
  const status = swarmAgentStatus(agent);
  if (status === 'done') return tt('swarm.phase.complete', 'Complete');
  if (status === 'failed' || status === 'error') return tt('swarm.phase.failed', 'Failed');
  if (status === 'interrupted') return tt('swarm.phase.interrupted', 'Interrupted by restart');
  if (['aborted', 'cancelled', 'canceled'].includes(status)) return tt('swarm.phase.aborted', 'Cancelled');
  if (status === 'stalled') {
    const silent = Math.round(Number(agent.stallSilentSeconds));
    return silent > 0
      ? tt('swarm.phase.stalledSilent', 'Stalled · silent {seconds}s', { seconds: silent })
      : tt('swarm.phase.stalled', 'Stalled');
  }
  if (status === 'pending') return swarmAgentWaitLabel(agent, tt);
  if (status !== 'running') return tt('swarm.phase.noResult', 'No result');
  const [key, fallback] = phaseWords[String(agent.phase || '')] ?? ['swarm.phase.running', 'Working…'];
  return tt(key, fallback);
}

/** What an agent does, as readers see it before opening its full instructions. */
export function swarmAgentBrief(objective: unknown): string {
  const brief = String(objective ?? '').trim().split('\n', 1)[0].trim();
  // The original objective remains available in the agent detail.
  return isScriptRelay(brief) ? '' : brief;
}

export function isScriptRelay(text: string): boolean {
  return /^(?:run this (?:exact )?code (?:inside|in) `?execute`?(?: and return (?:compact )?json)?|在 execute 中执行以下代码并返回 json)[:：]/i.test(text);
}

const swarmAgentId = (agent: Row): string => String(agent.id || agent.agentId || agent.agent_id || '');
const swarmRoster = (value: unknown): Row[] | null => Array.isArray(value)
  ? rows(value).map(agent => {
      const id = swarmAgentId(agent);
      return id && !agent.id ? { ...agent, id } : agent;
    })
  : null;
function launchReceiptPayload(value: unknown): Row {
  const payload = row(value);
  /* Native `spawn_agents` receipts name the roster `spawned`; legacy tool
     results name it `agents`. Normalize once here so every projection agrees. */
  const agents = swarmRoster(payload.agents) ?? swarmRoster(payload.spawned);
  if (agents) return { ...payload, agents };
  const hasSwarmIdentity = [
    payload.swarm_key, payload.swarmKey, payload.swarm_run_id, payload.swarmRunId, payload.swarm_id,
  ].some(value => typeof value === 'string' && value.trim().length > 0);
  return hasSwarmIdentity ? payload : {};
}

export function swarmLaunchReceipt(round: Row): Row {
  try {
    const payload = row(typeof round.toolContent === 'string'
      ? JSON.parse(round.toolContent) : round.toolContent);
    const direct = launchReceiptPayload(payload);
    if (Object.keys(direct).length) return direct;
    if (payload.contractVersion !== 'tofu.tool-result/v2'
        && !(payload.contractVersion === undefined && typeof payload.summary === 'string')) return {};
    for (const item of rows(payload.items)) {
      const found = launchReceiptPayload(item);
      if (Object.keys(found).length) return found;
    }
    return {};
  } catch { return {}; }
}

/** Launch errors are persisted tool evidence, not an empty running swarm. */
export function swarmLaunchFailure(round: Row): string {
  if (round.toolName !== 'spawn_agents' && !round._swarm) return '';
  if (swarmLaunchReceipt(round).agents?.length || row(round._swarmSnapshot).agents?.length) return '';
  const raw = typeof round.toolContent === 'string' ? round.toolContent.trim() : '';
  if (/^Swarm tool error:/i.test(raw)) return raw;
  try {
    const payload = row(typeof round.toolContent === 'string' ? JSON.parse(raw) : round.toolContent);
    if (payload.status === 'error' || payload.isError === true) {
      const detail = payload.summary || payload.error;
      if (typeof detail === 'string') return detail;
    }
  } catch { /* Plain error text remains the legacy authority. */ }
  if (round.status === 'error' || round.status === 'failed') return raw || String(round.error || '');
  const failure = rows(round.results).find(result => result.isError === true);
  return failure ? String(failure.error || failure.text || failure.snippet || '') : '';
}

const activeRoundStatuses = new Set(['searching', 'executing', 'running', 'pending', 'queued']);

/** Canonical in-flight tool-round statuses for swarm launch rows. */
export function swarmRoundStatusIsActive(status: unknown): boolean {
  return activeRoundStatuses.has(String(status ?? '').toLowerCase());
}

/** Launch-tool completion is not child completion; UI-only flags may be absent. */
export function swarmRoundIsActive(round: Row, agents: Row[]): boolean {
  if (swarmLaunchFailure(round) || row(round._swarmSnapshot).settled || round._swarmEndTime) return false;
  return Boolean(round._swarmActive || round._asyncRunning || swarmRoundStatusIsActive(round.status)
    || agents.some(agent => ['running', 'pending'].includes(swarmAgentStatus(agent))));
}
