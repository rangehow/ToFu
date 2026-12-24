// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest';
import type { ConversationTurnViewModel } from '../../presentation/conversation-view-model';
import type { TextBlockViewModel } from '../../presentation/view-model/types';
import type { ClassicConversationRendererPorts } from './ports';
import { isMachineBrief, renderMachineBriefBlock } from './machine-brief-block';

/* Owner request 2026-11-17: in a lead conversation the project brain's
 * automatic continuation briefs outweighed everything written for the owner.
 * A brief reads as one folded row and renders its body only when opened. */

afterEach(() => document.body.replaceChildren());

let renders = 0;
const ports: ClassicConversationRendererPorts = {
  renderSafeMarkdownHtml: (text) => {
    renders += 1;
    const safe = document.createElement('p');
    safe.textContent = text;
    return safe.outerHTML;
  },
  localizedText: (key, fallback) => (key === 'conversation.machineBrief.label' ? '系统任务说明' : fallback),
};

const brief = (markdown: string): TextBlockViewModel => ({
  kind: 'text', blockId: 'text:input', source: {}, identitySource: 'contract', markdown,
  displayMarkdown: markdown, displayMode: 'original', terminal: true, deliverable: false, resumable: false,
});

const turn = (actor: string, initiator?: string) => ({
  turnId: 'brief-1', actor, role: 'user', kind: 'input', status: 'completed', blocks: [], branches: [],
  actions: [], metadata: initiator ? { origin: { blockId: 'origin', initiator } } : {},
  source: { createdAt: 1, projection: {} },
}) as unknown as ConversationTurnViewModel;

describe('machine brief presentation', () => {
  it('applies only to project-brain input from the virtual user', () => {
    expect(isMachineBrief(turn('virtual_user', 'brain'))).toBe(true);
    expect(isMachineBrief(turn('virtual_user', 'autopilot'))).toBe(false);
    expect(isMachineBrief(turn('human', 'brain'))).toBe(false);
    expect(isMachineBrief(undefined)).toBe(false);
  });

  it('reads as one folded row and renders the brief only once it is opened', () => {
    const node = document.createElement('section');
    document.body.append(node);
    renders = 0;
    const text = '\n## Continue the request.\n\nYour task board, open owner questions and Worker states follow.';
    renderMachineBriefBlock(node, brief(text), ports, turn('virtual_user', 'brain'));
    const fold = node.querySelector<HTMLDetailsElement>('details.conversation-machine-brief__fold')!;
    expect(fold.open).toBe(false);
    expect(node.querySelector('.conversation-machine-brief__label')?.textContent).toBe('系统任务说明');
    expect(node.querySelector('.conversation-machine-brief__preview')?.textContent).toBe('Continue the request.');
    expect(renders).toBe(0);
    expect(node.querySelector('.md-content')).toBeNull();

    fold.open = true;
    fold.dispatchEvent(new Event('toggle'));
    expect(renders).toBe(1);
    expect(node.querySelector('.md-content')?.textContent).toContain('Worker states follow');

    // An unchanged repaint keeps the reader's choice and renders nothing again.
    renderMachineBriefBlock(node, brief(text), ports, turn('virtual_user', 'brain'));
    expect(fold.open).toBe(true);
    expect(node.querySelector('details.conversation-machine-brief__fold')).toBe(fold);
  });

  it('renders semantic badges and hides raw JSON for Watchdog and Watch Event wakes', () => {
    const node = document.createElement('section');
    document.body.append(node);
    const wakeText = '[Conversation Watch Event]\nEvent: waiting_for_user\nSummary: Worker paused for confirmation\nDetails: {"watch_id":"w-99"}';
    const wakeTurn = {
      ...turn('virtual_user'),
      source: {
        conversationId: 'coordinator-1',
        createdAt: 1,
        projection: {
          content: wakeText,
          wakeEvent: {
            kind: 'watch_event',
            tone: 'info',
            labelKey: 'conversation.wake.watchEvent',
            labelFallback: 'Session update',
            summary: 'waiting_for_user · Worker paused for confirmation',
          },
        },
      },
    } as unknown as ConversationTurnViewModel;
    expect(isMachineBrief(wakeTurn)).toBe(true);
    renderMachineBriefBlock(node, brief(wakeText), ports, wakeTurn);
    expect(node.dataset.wakeKind).toBe('watch_event');
    expect(node.dataset.wakeTone).toBe('info');
    expect(node.querySelector('.conversation-machine-brief__label')?.textContent).toBe('Session update');
    expect(node.querySelector('.conversation-machine-brief__preview')?.textContent)
      .toBe('waiting_for_user · Worker paused for confirmation');
    expect(node.querySelector('.conversation-machine-brief__preview')?.textContent).not.toContain('watch_id');
    expect(node.querySelector('.conversation-machine-brief__details-hint')?.textContent).toBe('Technical details');
  });

  it('renders an executive summary card with nested folded technical metadata when opening a structured settlement wake', () => {
    const node = document.createElement('section');
    document.body.append(node);
    const settlementText = [
      '[Worker Settlement Notice · assignment_id=asgn-55 · worker=w-12 · status=completed]',
      'Title: Overhaul coordinator readability',
      'Workspace: /repo/tofu',
      'Branch: feat/readability',
      'HEAD commit: 1234abcd5678ef90',
      '',
      'Worker final output:',
      'All readability improvements verified and ready.',
    ].join('\n');
    const settlementTurn = {
      ...turn('virtual_user'),
      source: {
        conversationId: 'coordinator-1',
        createdAt: 1,
        projection: { content: settlementText },
      },
    } as unknown as ConversationTurnViewModel;

    expect(isMachineBrief(settlementTurn)).toBe(true);
    renderMachineBriefBlock(node, brief(settlementText), ports, settlementTurn);
    expect(node.dataset.structuredEnvelope).toBe('true');
    expect(node.dataset.wakeKind).toBe('worker_settlement');
    expect(node.dataset.wakeTone).toBe('success');
    expect(node.querySelector('.conversation-machine-brief__preview')?.textContent)
      .toBe('Overhaul coordinator readability');
    expect(node.querySelector('.conversation-machine-brief__preview')?.textContent)
      .not.toContain('asgn-55');

    const fold = node.querySelector<HTMLDetailsElement>('details.conversation-machine-brief__fold')!;
    fold.open = true;
    fold.dispatchEvent(new Event('toggle'));

    const executive = node.querySelector('.conversation-machine-brief__executive')!;
    expect(executive.textContent).toContain('Overhaul coordinator readability');
    expect(executive.textContent).toContain('All readability improvements verified and ready.');
    expect(executive.textContent).not.toContain('asgn-55');
    expect(executive.textContent).not.toContain('1234abcd5678ef90');

    const techFold = node.querySelector<HTMLDetailsElement>('details.conversation-machine-brief__tech')!;
    expect(techFold).not.toBeNull();
    expect(techFold.open).toBe(false);
    expect(techFold.textContent).toContain('asgn-55');
    expect(techFold.textContent).toContain('1234abcd5678ef90');
    expect(techFold.querySelector('.conversation-machine-brief__raw-payload')?.textContent).toBe(settlementText);
  });
});
