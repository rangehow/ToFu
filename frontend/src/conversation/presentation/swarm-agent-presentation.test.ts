import { describe, expect, it } from 'vitest';
import en from '../../i18n/locales/en.json';
import zh from '../../i18n/locales/zh.json';
import {
  swarmAgentBrief,
  mergeSwarmAgent,
  swarmAgentPhaseLabel,
  swarmRoundIsActive,
  swarmRoundStatusIsActive,
  type SwarmLabelText,
} from './swarm-agent-presentation';

const EN = en as Record<string, string>;
const ZH = zh as Record<string, string>;

it('keeps internal execute handoffs out of agent summaries', () => {
  const relay = 'Run this exact code inside execute and return compact JSON: await tools.invoke("read_file", {})';
  expect(swarmAgentBrief(relay)).toBe('');
  expect(swarmAgentBrief('Review this example: ' + relay)).toBe('Review this example: ' + relay);
  expect(swarmAgentBrief('Fix failure\n' + relay)).toBe('Fix failure');
});

describe('swarm tool timeline', () => {
  it('keeps the newest suffix within the escaped JSON budget, including commas and brackets', () => {
    const size = (calls: unknown[]) => JSON.stringify(calls).replace(/[^\x00-\x7f]/g, '\\u0000').length;
    const old = { callId: 'old', error: '中文🙂"\n\\', detail: '' };
    const latest = { callId: 'latest', preview: '好' };
    const room = 32768 - size([old, latest]);
    for (const extra of [0, 1]) {
      const toolCalls = [{ ...old, detail: 'x'.repeat(room + extra) }, latest];
      const agent = mergeSwarmAgent({}, { toolCalls, toolCallsOmitted: 3 });
      expect(agent._toolCalls).toEqual(toolCalls.slice(extra));
      expect(agent._toolCallsOmitted).toBe(3 + extra);
    }
  });

  it('counts dropped rows once and applies preview truncation before measuring each row', () => {
    const toolCalls = Array.from({ length: 41 }, (_, i) => ({ callId: String(i), preview: '🙂'.repeat(1500) }));
    const agent = mergeSwarmAgent({}, { toolCalls, toolCallsOmitted: 7 });
    expect(agent._toolCalls.map((call: { callId: string }) => call.callId)).toEqual(['39', '40']);
    expect(agent._toolCallsOmitted).toBe(46);
    expect(agent._toolCalls[0]).toMatchObject({ previewFullChars: 3000, previewTruncated: true });
    expect(toolCalls[39].preview.length).toBe(3000);
  });

  it('keeps the first shared position when a delta updates the same call twice', () => {
    const agent = mergeSwarmAgent({ toolCalls: [{ callId: 'a' }, { callId: 'b' }] },
      { toolCalls: [{ callId: 'b', preview: 'text' }, { callId: 'b', status: 'done' }], toolCallsOmitted: 1 });
    expect(agent._toolCalls).toEqual([{ callId: 'a' }, { callId: 'b', preview: 'text', status: 'done' }]);
    expect(agent._toolCallsOmitted).toBe(0);
  });
});

const localized = (messages: Record<string, string>): SwarmLabelText => (key, _fallback, args) => {
  const template = messages[key];
  if (template === undefined) throw new Error(`missing locale key ${key}`);
  return template.replace(/\{(\w+)\}/g, (match, name) => String(args?.[name] ?? match));
};

// Chat-domain PHASE values a worker's own chat loop forwards
// (packages/tofu-core-rs/src `Phase`), and the swarm's own words.
const forwardedPhases = ['llm_thinking', 'tool_exec', 'retrying', 'waiting_model', 'stream_stalled',
  'executor_queued', 'working', 'compacting', 'todo_continuation', 'intent_stall_nudge',
  'tool_history_restored', 'tool_authority'];
const swarmPhases = ['running', 'starting', 'thinking', 'tool_use', 'writing', 'searching',
  'coding', 'analyzing'];

describe('swarm agent status words', () => {
  for (const [language, messages] of [['en', EN], ['zh', ZH]] as const) {
    it(`gives every running state one localized word in ${language}`, () => {
      const tt = localized(messages);
      const word = (phase: string) => swarmAgentPhaseLabel({ status: 'running', phase }, tt);
      for (const phase of [...forwardedPhases, ...swarmPhases, 'a_future_phase', '']) {
        expect(word(phase)).toBeTruthy();
        expect(word(phase)).not.toBe(phase);
        expect(word(phase)).not.toMatch(/^[a-z]+(_[a-z]+)+$/);
      }
      expect(word('tool_exec')).toBe(word('tool_use'));
      expect(word('llm_thinking')).toBe(word('thinking'));
      expect(word('waiting_model')).toBe(messages['swarm.phase.waitingModel']);
      expect(word('retrying')).toBe(messages['swarm.phase.retrying']);
      expect(word('stream_stalled')).toBe(messages['swarm.phase.streamStalled']);
      expect(word('compacting')).toBe(messages['swarm.phase.compacting']);
      expect(word('a_future_phase')).toBe(messages['swarm.phase.running']);
    });
  }

  it('lets terminal and waiting status outrank a phase stranded at a live value', () => {
    const tt = localized(EN);
    expect(swarmAgentPhaseLabel({ status: 'done', phase: 'tool_exec' }, tt)).toBe(EN['swarm.phase.complete']);
    expect(swarmAgentPhaseLabel({ status: 'failed', phase: 'waiting_model' }, tt)).toBe(EN['swarm.phase.failed']);
    expect(swarmAgentPhaseLabel({ status: 'cancelled', phase: 'waiting_model' }, tt)).toBe(EN['swarm.phase.aborted']);
    expect(swarmAgentPhaseLabel({ status: 'interrupted', phase: 'tool_use' }, tt)).toBe(EN['swarm.phase.interrupted']);
    expect(swarmAgentPhaseLabel({ status: 'pending', phase: 'pending', waitReason: 'capacity' }, tt))
      .toBe(EN['swarm.wait.capacity']);
    expect(swarmAgentPhaseLabel({ status: 'pending' }, tt)).toBe(EN['swarm.wait.pending']);
    expect(swarmAgentPhaseLabel({ status: 'stalled', stallSilentSeconds: 312.4 }, tt)).toBe('Stalled · silent 312s');
    expect(swarmAgentPhaseLabel({ status: 'stalled' }, tt)).toBe(EN['swarm.phase.stalled']);
    expect(swarmAgentPhaseLabel({ status: 'unknown', phase: 'unknown' }, tt)).toBe(EN['swarm.phase.noResult']);
  });

  it('reads a phase-only chat frame as worker evidence, not a missing result', () => {
    expect(swarmAgentPhaseLabel({ phase: 'waiting_model' }, localized(EN))).toBe(EN['swarm.phase.waitingModel']);
  });

  it('recognizes all active tool statuses in swarmRoundIsActive and swarmRoundStatusIsActive', () => {
    for (const status of ['searching', 'running', 'executing', 'pending', 'queued', 'RUNNING']) {
      expect(swarmRoundStatusIsActive(status)).toBe(true);
      expect(swarmRoundIsActive({ toolName: 'spawn_agents', status }, [])).toBe(true);
      expect(swarmRoundIsActive({ toolName: 'spawn_agents', status, _swarmSnapshot: { settled: true } }, [])).toBe(false);
    }
    for (const status of ['done', 'error', 'aborted', '']) {
      expect(swarmRoundStatusIsActive(status)).toBe(false);
      expect(swarmRoundIsActive({ toolName: 'spawn_agents', status }, [])).toBe(false);
    }
  });
});
