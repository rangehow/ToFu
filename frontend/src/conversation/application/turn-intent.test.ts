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

  it('mounts intent chip before .input-row (below .conv-status-strip) with split prefix/value, icon, tooltip, and dismiss', () => {
    document.body.innerHTML = [
      '<div class="input-box">',
      '  <div class="conv-status-strip" id="convStatusStrip"></div>',
      '  <div class="input-row"><textarea id="userInput"></textarea></div>',
      '  <div class="input-actions"></div>',
      '</div>',
    ].join('');

    attachPendingComposerIntent(
      {
        intent: 'browser.site_pack.capture',
        params: { packId: 'xiaohongshu', packName: '小红书', domains: ['xiaohongshu.com', 'xhslink.com'] },
        displayLabel: 'Site Pack: 小红书',
      },
      { doc: document },
    );

    const chip = document.getElementById('composerTurnIntentChip')!;
    const strip = document.getElementById('convStatusStrip')!;
    const inputRow = document.querySelector('.input-row')!;
    expect(chip).not.toBeNull();
    expect(chip.previousElementSibling).toBe(strip);
    expect(chip.nextElementSibling).toBe(inputRow);
    expect(chip.title).toBe('Site Pack: 小红书 · xiaohongshu.com, xhslink.com');
    expect(chip.querySelector('.composer-intent-chip__icon svg')).not.toBeNull();
    expect(chip.querySelector('.composer-intent-chip__prefix')?.textContent).toBe('Site Pack');
    expect(chip.querySelector('.composer-intent-chip__value')?.textContent).toBe('小红书');
    expect(chip.textContent).toBe('Site Pack: 小红书');

    // Updating to a plain label without a colon drops the prefix cleanly.
    attachPendingComposerIntent(
      { intent: 'devices.gdrive.use', displayLabel: 'Google Drive' },
      { doc: document },
    );
    expect(chip.querySelector('.composer-intent-chip__prefix')).toBeNull();
    expect(chip.querySelector('.composer-intent-chip__value')?.textContent).toBe('Google Drive');
    expect(chip.title).toBe('Google Drive');

    chip.querySelector<HTMLButtonElement>('.composer-intent-chip__dismiss')!.click();
    expect(peekPendingComposerIntent()).toBeNull();
    expect(document.getElementById('composerTurnIntentChip')).toBeNull();
  });
});
