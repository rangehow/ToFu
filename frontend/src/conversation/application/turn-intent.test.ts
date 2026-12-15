// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  attachPendingComposerIntent,
  clearPendingComposerIntent,
  consumePendingComposerIntent,
  peekPendingComposerIntent,
  submitTurnIntent,
} from './turn-intent';

describe('submitTurnIntent', () => {
  afterEach(() => {
    clearPendingComposerIntent(document);
    document.body.innerHTML = '';
  });

  it('submits structured turnIntent directly via ConversationTurnStore without touching #userInput', async () => {
    document.body.innerHTML = '<div class="input-box"><textarea id="userInput">existing draft</textarea></div>';
    const submitConversation = vi.fn().mockResolvedValue({ ok: true, turn: { turnId: 't-1' } });
    const conv = { id: 'conv-42', title: 'Cinema' };

    const result = await submitTurnIntent(
      'conv-42',
      {
        intent: 'cinema.quote.approve',
        params: { quoteHash: 'hash-99', maxUsd: 2.5 },
        displayLabel: 'Approve budget ($2.50)',
      },
      {
        getConversation: () => conv,
        submitConversation,
        getDefaultConfig: () => ({ model: 'claude-sonnet' }),
        commandId: 'cmd-intent-1',
      },
    );

    expect(result).toEqual({ ok: true, turn: { turnId: 't-1' } });
    expect(submitConversation).toHaveBeenCalledWith(
      conv,
      undefined,
      { model: 'claude-sonnet' },
      {
        commandId: 'cmd-intent-1',
        turnIntent: {
          intent: 'cinema.quote.approve',
          params: { quoteHash: 'hash-99', maxUsd: 2.5 },
          displayLabel: 'Approve budget ($2.50)',
        },
      },
    );
    // The user's unrelated composer draft is completely untouched.
    expect((document.getElementById('userInput') as HTMLTextAreaElement).value).toBe('existing draft');
  });

  it('falls back to conversationSyncApi.createTurn when unbound', async () => {
    const createTurn = vi.fn().mockResolvedValue({ ok: true });
    await submitTurnIntent(
      'conv-headless',
      {
        intent: 'slides.rewrite_page',
        params: { deckPath: 'deck.pptx', page: 2 },
        displayLabel: 'Optimize slide 2',
      },
      {
        getConversation: () => null,
        createTurn,
        commandId: 'cmd-intent-2',
      },
    );

    expect(createTurn).toHaveBeenCalledWith('conv-headless', {
      commandId: 'cmd-intent-2',
      config: {},
      turnIntent: {
        intent: 'slides.rewrite_page',
        params: { deckPath: 'deck.pptx', page: 2 },
        displayLabel: 'Optimize slide 2',
      },
      conversation: { allowCreate: true },
    });
  });

  it('attaches and consumes pending composer intent chip without injecting prompt walls into #userInput', () => {
    document.body.innerHTML = '<div class="input-box"><textarea id="userInput"></textarea></div>';
    attachPendingComposerIntent(
      {
        intent: 'browser.site_pack.capture',
        params: { packId: 'arxiv', packName: 'arXiv', domains: ['arxiv.org'] },
        displayLabel: 'Site Pack: arXiv',
      },
      { doc: document },
    );

    const textarea = document.getElementById('userInput') as HTMLTextAreaElement;
    expect(textarea.value).toBe('');
    const chip = document.getElementById('composerTurnIntentChip');
    expect(chip?.dataset.turnIntent).toBe('browser.site_pack.capture');
    expect(chip?.textContent).toContain('Site Pack: arXiv');
    expect(peekPendingComposerIntent()?.intent).toBe('browser.site_pack.capture');

    const consumed = consumePendingComposerIntent(document);
    expect(consumed).toEqual({
      intent: 'browser.site_pack.capture',
      params: { packId: 'arxiv', packName: 'arXiv', domains: ['arxiv.org'] },
      displayLabel: 'Site Pack: arXiv',
    });
    expect(peekPendingComposerIntent()).toBeNull();
    expect(document.getElementById('composerTurnIntentChip')).toBeNull();
  });
});
