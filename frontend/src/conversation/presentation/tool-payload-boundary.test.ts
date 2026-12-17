/** Tool presenters preserve their untrusted-payload and text-coercion policies. */
import { describe, expect, it, vi } from 'vitest';
import type { Translator } from '../../i18n';
import { createToolApprovalPresentation } from './tool-approval-presentation';
import { createToolHumanGuidancePresentation } from './tool-human-guidance-presentation';
import {
  TOOL_INJECTION_PRESENTATION_LIMITS,
  createToolInjectionPresentation,
  injectionReceiptDisplaysFullPayload,
} from './tool-injection-presentation';

const translate: Translator = (key, ..._args) => key;
const approval = createToolApprovalPresentation({ translate });
const guidance = createToolHumanGuidancePresentation({ translate, renderMarkdown: text => text });
const injection = createToolInjectionPresentation({
  translate, renderMarkdown: text => text, iconHtml: () => '', resolveConversationTitle: () => '',
});
const header = { iconHtml: '', queryHtml: '' };
const cases = [
  {
    name: 'approval',
    round: { status: 'pending_approval', approvalId: 'id' },
    render: (round: unknown) => approval.renderApprovalHtml(round, header),
    text: (value: unknown) => approval.renderApprovalHtml({
      status: 'pending_approval', approvalId: 'id', approvalMeta: { command: value },
    }, header),
  },
  {
    name: 'guidance',
    round: { status: 'awaiting_human', guidanceId: 'id' },
    render: (round: unknown) => guidance.renderGuidanceHtml(round, header),
    text: (value: unknown) => guidance.renderGuidanceHtml({
      status: 'awaiting_human', guidanceId: 'id', guidanceQuestion: value,
    }, header),
  },
  {
    name: 'injection',
    round: { _userSteerInject: true },
    render: (round: unknown) => injection.renderInjectionHtml(round),
    text: (value: unknown) => injection.renderInjectionHtml({
      _userSteerInject: true, steerPreviews: [{ text: value }],
    }),
  },
];

describe.each(cases)('$name payload boundary', ({ round, render, text }) => {
  it('rejects arrays even when they carry recognizable named properties', () => {
    expect(render(Object.assign([], round))).toBe('');
    expect(render(null)).toBe('');
  });

  it('reads inherited fields without changing the payload', () => {
    const inherited = Object.freeze(Object.create(round));
    expect(render(inherited)).toBe(render(round));
    expect(Object.keys(inherited)).toEqual([]);
  });

  it('treats throwing field access as absent metadata', () => {
    const unavailable = new Proxy({}, { get() { throw new Error('unavailable'); } });
    expect(render(unavailable)).toBe('');
  });

  it.each([0, false, 123n])('retains scalar text %s', value => {
    expect(text(value)).toBe(text(String(value)));
  });
});

it('keeps approval object coercion separate from guidance and injection scalar text', () => {
  const stringify = vi.fn(() => 'coerced-value');
  const value = { toString: stringify };
  expect(cases[0].text(value)).toBe(cases[0].text('coerced-value'));
  expect(stringify).toHaveBeenCalledTimes(1);
  stringify.mockClear();
  for (const owner of cases.slice(1)) {
    expect(owner.text(value)).toBe(owner.text(''));
  }
  expect(stringify).not.toHaveBeenCalled();
});

it('approval tolerates a throwing text conversion', () => {
  const value = { toString() { throw new Error('unavailable'); } };
  expect(cases[0].text(value)).toBe(cases[0].text(''));
});

const { readFileSync } = await vi.importActual<{
  readFileSync(path: URL, encoding: 'utf8'): string;
}>('node:fs');

describe('tool-injection receipt policy split', () => {
  it('re-exports the exact limits and payload-coverage helper from tool-injection-receipt-policy', async () => {
    const policy = await import('./tool-injection-receipt-policy');
    expect(TOOL_INJECTION_PRESENTATION_LIMITS).toBe(policy.TOOL_INJECTION_PRESENTATION_LIMITS);
    expect(Object.isFrozen(policy.TOOL_INJECTION_PRESENTATION_LIMITS)).toBe(true);
    expect(injectionReceiptDisplaysFullPayload).toBe(policy.injectionReceiptDisplaysFullPayload);

    expect(policy.injectionReceiptDisplaysFullPayload({ count: 1, previews: [{ text: 'ok' }] }, 'inbox')).toBe(true);
    expect(policy.injectionReceiptDisplaysFullPayload(
      { count: 1, previews: [{ text: 'ok', injectionPayload: { kind: 'swarm_update' } }] },
      'inbox',
    )).toBe(false);
    expect(policy.injectionReceiptDisplaysFullPayload(
      { count: 1, previews: [{ text: 'ok', textTruncated: true }] },
      'inbox',
    )).toBe(false);
    expect(policy.injectionReceiptDisplaysFullPayload({ count: 2, previews: [{ text: 'ok' }] }, 'inbox')).toBe(false);
    expect(policy.injectionReceiptDisplaysFullPayload({ count: 1, previews: [{ text: ' padded ' }] }, 'peer')).toBe(false);
    expect(policy.injectionReceiptDisplaysFullPayload({ count: 1, previews: [{ text: 'trimmed' }] }, 'peer')).toBe(true);
    expect(policy.injectionReceiptDisplaysFullPayload(
      { previews: [{ text: 'x'.repeat(policy.TOOL_INJECTION_PRESENTATION_LIMITS.rawTextUnits + 1) }] },
      'inbox',
    )).toBe(false);
    const throwing = new Proxy({}, { get() { throw new Error('unavailable'); } });
    expect(policy.injectionReceiptDisplaysFullPayload(throwing, 'inbox')).toBe(false);
  });

  it('keeps context-note-grouping decoupled from tool-injection-presentation', () => {
    const source = readFileSync(new URL('./context-note-grouping.ts', import.meta.url), 'utf8');
    expect(source).not.toMatch(/(?:from|^\s*import)\s+['"]\.\/tool-injection-presentation['"]/m);
    expect(source).toMatch(/from\s+['"]\.\/tool-injection-receipt-policy['"]/);
  });
});
