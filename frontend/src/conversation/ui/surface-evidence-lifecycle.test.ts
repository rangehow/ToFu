// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import { createTurnState } from '../domain/turn-store';
import { selectConversationViewModel } from '../presentation/conversation-view-model';
import { createClassicConversationRenderers } from './classic-conversation-renderers';
import { createLazyClassicConversationRenderers } from './classic-conversation-renderers-lazy';
import { createConversationSurface } from './conversation-surface';

function answer(revision: number, mode: 'cited' | 'plain' | 'idle') {
  const state = createTurnState('conv');
  state.turnsById.reply = {
    turnId: 'reply', presentationId: 'reply', conversationId: 'conv', laneId: 'main',
    actor: 'assistant', kind: 'reply', runId: '', ordinal: 1, status: 'completed',
    projectionRevision: revision, createdAt: 1, updatedAt: revision, settlement: {},
    projection: {
      content: mode === 'idle' ? 'Waiting for workers' : 'Finding [S1]',
      ...(mode === 'idle' ? { controlOutcome: { idleWait: true } } : {}),
      evidenceLedger: mode === 'cited' ? {
        version: 1, media: [], sources: [{ id: 'S1', url: 'https://example.org/', title: 'Study' }],
      } : undefined,
    },
  };
  state.laneOrder.main = ['reply'];
  return selectConversationViewModel(state);
}

it('does not restore withdrawn citations when the evidence presenter finishes loading after replay', async () => {
  const host = document.createElement('main');
  document.body.append(host);
  const surface = createConversationSurface(host, createLazyClassicConversationRenderers({
    renderSafeMarkdownHtml: text => text,
  }));
  try {
    surface.render(answer(1, 'cited'));
    const body = host.querySelector('.md-content')!;
    surface.render(answer(2, 'plain'));
    await vi.dynamicImportSettled();
    expect(host.querySelector('.md-content')).toBe(body);
    expect(body.textContent).toBe('Finding [S1]');
    expect(host.querySelector('.rich-sources-bar')).toBeNull();

    surface.render(answer(3, 'cited'));
    expect(body.querySelector('.rich-evidence-pill')?.getAttribute('aria-label')).toContain('Study');
    expect(host.querySelectorAll('.rich-sources-bar')).toHaveLength(1);
    surface.render(answer(4, 'idle'));
    expect(body.querySelector('.conversation-coordinator-idle-wait')).not.toBeNull();
    expect(host.querySelector('.rich-sources-bar')).toBeNull();
    surface.render(answer(5, 'cited'));
    expect(body.querySelector('.rich-evidence-pill')).not.toBeNull();
  } finally {
    surface.dispose();
    host.remove();
  }
});

it.each([
  ['lazy', createLazyClassicConversationRenderers],
  ['synchronous', createClassicConversationRenderers],
] as const)(
  'retires the Sources drawer and its trigger with plain prose (%s renderer)',
  async (_name, createRenderers) => {
    // JSDOM has no native modal methods.
    Object.assign(HTMLDialogElement.prototype, {
      showModal(this: HTMLDialogElement) { this.open = true; },
      close(this: HTMLDialogElement) { this.open = false; },
    });
    const host = document.createElement('main');
    document.body.append(host);
    const surface = createConversationSurface(host, createRenderers({ renderSafeMarkdownHtml: text => text }));
    try {
      surface.render(answer(1, 'cited'));
      await vi.dynamicImportSettled();
      const trigger = host.querySelector<HTMLButtonElement>('.rich-sources-trigger')!;
      trigger.click();
      expect(document.querySelector('dialog[open] .rich-source-card-title')?.textContent).toBe('Study');
      surface.dispose();
      expect(document.querySelector('dialog')).toBeNull();
      expect(trigger.getAttribute('aria-expanded')).toBe('false');
      trigger.click();
      expect(document.querySelector('dialog')).toBeNull();
    } finally {
      surface.dispose();
      document.body.replaceChildren();
      Reflect.deleteProperty(HTMLDialogElement.prototype, 'showModal');
      Reflect.deleteProperty(HTMLDialogElement.prototype, 'close');
    }
  },
);
