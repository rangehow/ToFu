/**
 * Swarm launch identity and bounded card evidence shared by push and reload.
 * Durable rosters scope session status rows; transient cards enrich, never hide,
 * model/clock/tool receipts. No transport, routing, timers or durable writes.
 */
import {
  SWARM_ACTIVE_PHASES,
  SWARM_QUEUED_PHASES,
  isSwarmAdmissionWait,
  swarmAgentBrief,
  swarmAgentPhaseLabel,
  swarmAgentStatus,
  swarmAgentWaitLabel,
  swarmLaunchFailure,
  swarmLaunchReceipt,
  swarmRoundIsActive,
  swarmRoundStatusIsActive,
  type SwarmLabelText,
} from './swarm-launch-summary';

export {
  swarmAgentBrief,
  swarmAgentPhaseLabel,
  swarmAgentWaitLabel,
  swarmLaunchFailure,
  swarmLaunchReceipt,
  swarmRoundIsActive,
  swarmRoundStatusIsActive,
  type SwarmLabelText,
};

type Row = Record<string, any>;
const row = (value: unknown): Row => value && typeof value === 'object'
  && !Array.isArray(value) ? value as Row : {};
const rows = (value: unknown): Row[] => Array.isArray(value)
  ? value.filter(item => item && typeof item === 'object') : [];
const terminal = (status: unknown): boolean => [
  'done', 'completed', 'failed', 'error', 'aborted', 'cancelled', 'canceled', 'interrupted',
].includes(String(status ?? ''));
const activePhases = SWARM_ACTIVE_PHASES;
const queuedPhases = SWARM_QUEUED_PHASES;
const admissionWait = isSwarmAdmissionWait;
const agentStatus = swarmAgentStatus;

/** Log identity is display-only; routing continues to use the canonical spec ID. */
export function swarmAgentLogId(agent: Row): string {
  const id = String(agent.id || agent.agentId || agent.agent_id || '');
  return id ? `agent-${agent.role || 'general'}-${id}` : '';
}

/** Missing run evidence is unbound; an execution id is only a legacy lookup alias. */
export function swarmRoundExplicitRunId(round: Row): string {
  const receipt = swarmLaunchReceipt(round);
  const snapshot = row(round._swarmSnapshot);
  return String(snapshot.swarm_id || snapshot.swarm_run_id || receipt.swarm_run_id
    || receipt.swarm_id || round._swarmRunId || '');
}

export function swarmRoundRunId(round: Row): string {
  return swarmRoundExplicitRunId(round) || String(round.taskId || '');
}

/** A launch roster is stronger than session-wide or accidentally grafted rows. */
export function swarmRoundAgentIds(round: Row): string[] {
  const receipt = swarmLaunchReceipt(round);
  const snapshot = row(round._swarmSnapshot);
  const agents = Array.isArray(receipt.agents) ? rows(receipt.agents)
    : Array.isArray(snapshot.agents) ? rows(snapshot.agents) : rows(round._swarmAgents);
  return agents.map(agent => String(agent.id || agent.agentId || agent.agent_id || '')).filter(Boolean);
}

/** A transport subscription key is never producer scope. Older mirrors may
 * carry the producing task in taskId alongside canonical conversationId. */
export function swarmFrameExecutionTaskId(frame: Row): string {
  const conversationId = String(frame.conversationId || frame.convId || '');
  return String(frame.executionTaskId || (conversationId && frame.taskId
    && frame.taskId !== conversationId ? frame.taskId : '') || '');
}

/** Explicit execution/attempt evidence must agree; missing target scope is
 * not permission to borrow another launch's roster. Run identity is separate. */
export function swarmFrameMatchesExecution(frame: Row, round: Row): boolean {
  const taskId = swarmFrameExecutionTaskId(frame);
  return (!taskId || round.taskId === taskId)
    && (!frame.attemptId || round.attemptId === frame.attemptId);
}

export type SwarmLaunchSelection =
  | { kind: 'matched'; round: Row }
  | { kind: 'absent' | 'ambiguous' | 'ended' };

/** Prefer this wave's receipt/roster, then its current unbound tool row.
 * Ambiguous and ended owners are not absent: neither permits a provisional
 * panel. A distinct current launch is resolved before fencing ended siblings.
 */
export function swarmLaunchSelection(rounds: readonly Row[], frame: Row): SwarmLaunchSelection {
  const runId = String(frame.swarmId || frame.swarm_id || '');
  const ids = rows(frame.agents).map(agent => String(agent.id || agent.agentId || '')).filter(Boolean);
  const scoped = rounds.filter(round => round.toolName === 'spawn_agents'
    && swarmFrameMatchesExecution(frame, round) && !swarmLaunchFailure(round));
  const ended = (round: Row): boolean => Boolean(row(round._swarmSnapshot).settled || round._swarmEndTime);
  const candidates = scoped.filter(round => !ended(round));
  const matchesRun = (round: Row): boolean => !runId || swarmRoundRunId(round) === runId;
  const matching = candidates.filter(round => matchesRun(round)
    && ids.some(id => swarmRoundAgentIds(round).includes(id)));
  if (matching.length) return matching.length === 1
    ? { kind: 'matched', round: matching[0] } : { kind: 'ambiguous' };
  const unbound = candidates.filter(round => !round._swarmSnapshot && !round.toolContent
    && (!swarmRoundExplicitRunId(round) || matchesRun(round)));
  if (unbound.length) return unbound.length === 1
    ? { kind: 'matched', round: unbound[0] } : { kind: 'ambiguous' };
  if (scoped.some(round => ended(round) && matchesRun(round))) return { kind: 'ended' };
  return { kind: 'absent' };
}

export function swarmRoundNeedsRecovery(round: Row): boolean {
  return Boolean((round._swarm || round.toolName === 'spawn_agents')
    && !swarmLaunchFailure(round) && !row(round._swarmSnapshot).settled && !round._swarmEndTime);
}

/** Tool completion within one round is progress too, so it resets poll backoff. */
export function swarmStatusFingerprint(agents: Row[]): string {
  return JSON.stringify(agents.map(agent => [
    agent.id || agent.agentId || '', agent.status || '', agent.phase || '',
    agent.waitReason || '', agent.startedAt ?? agent._startedAt ?? null,
    agent.round || agent.rounds || agent.roundsUsed || 0,
    rows(agent.toolCalls ?? agent._toolCalls).slice(-30).map(call => [call.callId, call.status, call.elapsed,
      String(call.preview || '').length, String(call.error || '').length,
      call.previewFullChars, call.errorFullChars, call.previewTruncated, call.errorTruncated]),
  ]));
}

export function swarmAgentStart(value: unknown, now = Date.now()): number | undefined {
  const start = Number(value);
  return Number.isFinite(start) && start > 1e12 && start <= now + 300000
    ? Math.min(start, now) : undefined;
}

function evidenceMerge(base: Row, next: Row): Row {
  const merged = { ...base };
  for (const [key, value] of Object.entries(next)) {
    if (value !== '' && value != null && (!Array.isArray(value) || value.length)) {
      merged[key] = value;
    }
  }
  if (terminal(base.status) && base.status !== 'interrupted' && !terminal(next.status)) {
    merged.status = base.status;
    if (base.phase) merged.phase = base.phase;
    for (const key of ['preview', 'error', 'elapsed', 'tokens']) {
      if (base[key] != null && base[key] !== '') merged[key] = base[key];
    }
  }
  return merged;
}

export function normalizeSwarmAgent(agent: Row): Row {
  const normalized: Row = { ...agent, id: String(agent.id || agent.agentId || agent.agent_id || '') };
  normalized.status = agentStatus(agent);

  if (terminal(normalized.status) && (!normalized.phase
      || activePhases.has(normalized.phase) || queuedPhases.has(normalized.phase)
      || normalized.phase === 'unknown')) {
    normalized.phase = normalized.status === 'interrupted' ? 'interrupted'
      : ['failed', 'error'].includes(normalized.status) ? 'error'
      : ['aborted', 'cancelled', 'canceled'].includes(normalized.status) ? 'aborted' : 'done';
  }
  if (normalized.status === 'pending' && admissionWait(normalized)) {
    normalized.phase = 'pending';
    // Explicit nulls also clear mutable live-card adapters using Object.assign.
    normalized.startedAt = null;
    normalized._startedAt = null;
  }
  if (agent.status === 'retrying' && !agent.phase) normalized.phase = 'retrying';
  if (normalized.status === 'running'
      && (queuedPhases.has(normalized.phase) || normalized.phase === 'unknown')) normalized.phase = 'running';
  const start = swarmAgentStart(normalized.startedAt ?? normalized._startedAt);
  if (start) normalized._startedAt = start;
  else if (!admissionWait(normalized)) delete normalized._startedAt;
  if (Array.isArray(agent.toolCalls)) normalized._toolCalls = agent.toolCalls;
  if (typeof agent.toolCallsOmitted === 'number') normalized._toolCallsOmitted = agent.toolCallsOmitted;
  // Wire aliases are inputs, not a second copy of mutable presentation state.
  // Keeping them would overwrite a newer merged _toolCalls on the next read.
  delete normalized.toolCalls;
  delete normalized.toolCallsOmitted;
  return normalized;
}

function mergeTimeline(base: Row[], next: Row[], baseOmitted = 0, nextOmitted = 0,
  nextIsWindow = false): { calls: Row[]; omitted: number } {
  // Keep positions stable when a later update replaces the same call's contents.
  const slots = base.map(call => ({ call }));
  const byId = new Map<string, { call: Row }>();
  for (const slot of slots) {
    const id = slot.call.callId;
    if (id && !byId.has(id)) byId.set(id, slot);
  }
  // Without a shared occurrence, joining two windows would create a hidden
  // gap and make omitted + length cease to describe the newest position.
  // Keep the newer complete window; repeated/older windows (including legacy
  // id-less rows) cannot append stale calls or invent occurrence identities.
  if (nextIsWindow && base.length && next.length
      && !next.some(call => call.callId && byId.has(call.callId))) {
    if (nextOmitted + next.length <= baseOmitted + base.length) next = [];
    else {
      slots.length = 0;
      byId.clear();
      base = [];
      baseOmitted = 0;
    }
  }
  let beforeBase = 0, firstNext: { call: Row } | undefined;
  for (const [n, call] of next.entries()) {
    let slot = call.callId && byId.get(call.callId);
    if (slot) {
      slot.call = evidenceMerge(slot.call, call);
    } else {
      // Insert an older prefix before its next shared occurrence. Unanchored
      // delta events still append. An ID-less call is its own occurrence.
      let anchor;
      for (let i = n + 1; i < next.length && !anchor; i += 1) anchor = byId.get(next[i].callId);
      const at = anchor ? slots.indexOf(anchor) : slots.length;
      slot = { call };
      slots.splice(at, 0, slot);
      if (call.callId) byId.set(call.callId, slot);
      if (at <= beforeBase && base.length) beforeBase += 1;
    }
    firstNext ??= slot;
  }
  const beforeNext = firstNext ? slots.indexOf(firstNext) : 0;
  const knownOmitted = Math.max(0, baseOmitted - beforeBase,
    next.length ? nextOmitted - beforeNext : 0);

  // The panel keeps the newest contiguous suffix. Count brackets, commas
  // and escaped UTF-16 units exactly once per candidate, from newest to oldest.
  const calls: Row[] = [];
  let bytes = 2;
  for (let i = slots.length - 1; i >= 0 && calls.length < 30; i -= 1) {
    const call = { ...slots[i].call };
    for (const key of ['preview', 'error']) {
      if (typeof call[key] !== 'string' || call[key].length <= 2000) continue;
      call[key + 'FullChars'] = Math.max(Number(call[key + 'FullChars'] || 0), call[key].length);
      call[key + 'Truncated'] = true;
      call[key] = call[key].slice(0, 2000);
    }
    const json = JSON.stringify(call);
    bytes += json.length + (calls.length ? 1 : 0);
    for (let j = 0; j < json.length; j += 1) if (json.charCodeAt(j) > 127) bytes += 5;
    if (bytes > 32768) break;
    calls.push(call);
  }
  return { calls: calls.reverse(), omitted: knownOmitted + slots.length - calls.length };
}

export function mergeSwarmAgent(base: Row, next: Row): Row {
  const left = normalizeSwarmAgent(base), right = normalizeSwarmAgent(next);
  const merged = evidenceMerge(left, right);

  if (merged.status === 'interrupted') {
    merged._startedAt = 0;
    delete merged.startedAt;
  }
  // A launch placeholder has no authority to undo physical worker entry.
  if (left.status === 'running' && ['pending', 'unknown'].includes(right.status)
      && !admissionWait(next)) {
    merged.status = left.status;
    merged.phase = left.phase || 'running';
  }
  if (right.status === 'unknown' && !next.status && !next.phase) merged.status = left.status;
  // Status responses carry only a short objective; do not replace the full
  // launch/snapshot instruction with that lossy label.
  if (typeof left.objective === 'string' && typeof right.objective === 'string'
      && left.objective.startsWith(right.objective)) merged.objective = left.objective;
  // An older snapshot cannot restore the previous attempt's clock after a
  // retry has entered. Both wire and live clocks carry epoch milliseconds.
  const starts = [left._startedAt, right._startedAt].filter((value): value is number =>
    typeof value === 'number' && Number.isFinite(value));
  merged._startedAt = starts.length ? Math.max(...starts) : undefined;
  if (merged._startedAt) merged.startedAt = merged._startedAt;
  const timeline = mergeTimeline(rows(left._toolCalls), rows(right._toolCalls),
    Number(left._toolCallsOmitted || 0), Number(right._toolCallsOmitted || 0),
    Array.isArray(next.toolCalls) || typeof next.toolCallsOmitted === 'number'
      || typeof next._toolCallsOmitted === 'number');
  merged._toolCalls = timeline.calls;
  merged._toolCallsOmitted = timeline.omitted;
  merged.tools = [...new Set([...rows(left._toolCalls).map(call => call.toolName),
    ...(Array.isArray(left.tools) ? left.tools : []), ...(Array.isArray(right.tools) ? right.tools : []),
    ...timeline.calls.map(call => call.toolName)].filter(Boolean))];
  return normalizeSwarmAgent(merged);
}

export function mergeSwarmAgentCards(round: Row, recovered: Row[]): Row[] {
  if (row(round._swarmSnapshot).settled) return recovered;
  const live = rows(round._swarmAgents);
  const allowed = new Set(swarmRoundAgentIds(round));
  const byId = new Map(recovered.map(agent => [agent.id, normalizeSwarmAgent(agent)]));
  for (const agent of live) {
    if (allowed.size && !allowed.has(agent.id)) continue;
    byId.set(agent.id, mergeSwarmAgent(byId.get(agent.id) ?? {}, agent));
  }
  return [...byId.values()].filter(agent => !allowed.size || allowed.has(agent.id));
}

/** Status is session-scoped: only this launch's roster may enrich this card. */
export function swarmStatusAgents(round: Row, agents: Row[]): Row[] {
  const authoritative = Array.isArray(swarmLaunchReceipt(round).agents)
    || Array.isArray(row(round._swarmSnapshot).agents);
  if (!authoritative) return agents; // legacy/provisional roster has no launch receipt yet
  const ids = new Set(swarmRoundAgentIds(round));
  return agents.filter(agent => ids.has(String(agent.id || agent.agentId || '')));
}
