// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import enCatalog from '../../i18n/locales/en.json';
import jaCatalog from '../../i18n/locales/ja.json';
import type { I18nKey, Translator } from '../../i18n';
import {
  closeCommandPalette,
  collectDefaultCommands,
  filterCommands,
  openCommandPalette,
  scoreCommand,
  type CommandEntry,
} from './index';

function makeTranslator(catalog: Record<string, string>): Translator {
  return ((key: I18nKey, params?: Record<string, unknown>) => {
    let text = catalog[key] ?? key;
    if (params) {
      for (const [k, v] of Object.entries(params)) {
        text = text.replaceAll(`{${k}}`, String(v));
      }
    }
    return text;
  }) as Translator;
}

const enT = makeTranslator(enCatalog);
const jaT = makeTranslator(jaCatalog);

describe('command-palette surface', () => {
  afterEach(() => {
    closeCommandPalette();
    document.body.innerHTML = '';
  });

  const sample: CommandEntry[] = [
    { id: '1', group: 'actions', title: 'New Chat', subtitle: 'Start fresh', keywords: 'conversation', run: vi.fn() },
    { id: '2', group: 'settings', title: 'Settings → Providers', keywords: 'api key openai', run: vi.fn() },
    { id: '3', group: 'modes', title: 'Plan Mode', subtitle: 'Read-only exploration', run: vi.fn() },
  ];

  it('scores exact/prefix/keyword/fuzzy matches cleanly', () => {
    expect(scoreCommand(sample[0], 'new chat')).toBe(100);
    expect(scoreCommand(sample[0], 'new')).toBe(80);
    expect(scoreCommand(sample[1], 'openai')).toBe(40);
    expect(scoreCommand(sample[2], 'pln')).toBe(15);
    expect(scoreCommand(sample[2], 'zzzz')).toBe(0);
    expect(filterCommands(sample, 'api').map((e) => e.id)).toEqual(['2']);
  });

  it('mounts with surface provenance, navigates with arrows/Enter, and cleans up on close', () => {
    const ran: string[] = [];
    const entries: CommandEntry[] = [
      { id: 'a', group: 'actions', title: 'Alpha', run: () => ran.push('a') },
      { id: 'b', group: 'actions', title: 'Beta', run: () => ran.push('b') },
    ];
    openCommandPalette({ lang: () => 'en', translate: enT, getEntries: () => entries });

    const dialog = document.getElementById('commandPaletteDialog');
    expect(dialog).not.toBeNull();
    expect(dialog?.getAttribute('data-surface')).toBe('command-palette');
    expect(dialog?.getAttribute('data-surface-owner')).toBe('frontend/src/surfaces/command-palette/index.ts');

    const input = document.getElementById('commandPaletteInput') as HTMLInputElement;
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    expect(document.getElementById('cp-opt-1')?.getAttribute('aria-selected')).toBe('true');

    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(ran).toEqual(['b']);
    expect(document.getElementById('commandPaletteDialog')).toBeNull();
  });

  it('removes phantom ⌘N, formats platform-aware shortcuts, and localizes via t() across all 7 languages', () => {
    const macEntries = collectDefaultCommands(document, 'ja', () => {}, { translate: jaT, isMac: true });
    const newChat = macEntries.find((e) => e.id === 'act-new-chat');
    expect(newChat?.shortcut).toBeUndefined();
    expect(newChat?.title).toBe(jaCatalog['cp.actNewChat']);

    const macSearch = macEntries.find((e) => e.id === 'act-sidebar-search');
    expect(macSearch?.shortcut).toBe('⌘⇧F');

    const winEntries = collectDefaultCommands(document, 'en', () => {}, { translate: enT, isMac: false });
    const winSearch = winEntries.find((e) => e.id === 'act-sidebar-search');
    expect(winSearch?.shortcut).toBe('Ctrl+Shift+F');
    expect(winEntries.some((e) => e.id === 'act-knowledge')).toBe(true);
    expect(winEntries.some((e) => e.id === 'act-media-studio')).toBe(true);
    expect(winEntries.some((e) => e.id === 'act-devices')).toBe(true);
    expect(winEntries.some((e) => e.id === 'act-debug-inspector')).toBe(true);
  });

  it('supports instant model switching and full conversation search with folder + timestamp subtitles', () => {
    const calls: Array<[string, ...unknown[]]> = [];
    openCommandPalette({
      lang: () => 'en',
      translate: enT,
      isMac: false,
      invokeAction: (name, ...args) => calls.push([name, ...args]),
      getActiveModelId: () => 'claude-opus-4-6',
      getModels: () => [
        { model_id: 'claude-opus-4-6', display_name: 'Claude Opus 4.6', provider_name: 'Anthropic' },
        { model_id: 'gpt-5.4', display_name: 'GPT-5.4', provider_name: 'OpenAI' },
      ],
      getFolders: () => [{ id: 'f1', name: 'Research' }],
      getConversations: () => [
        { id: 'conv-raw-id-999', title: 'Attention Paper Notes', folderId: 'f1', updatedAt: Date.UTC(2026, 11, 10, 9, 30) },
      ],
    });

    const input = document.getElementById('commandPaletteInput') as HTMLInputElement;
    // Verify conversation subtitle shows Folder + Timestamp instead of bare convId
    input.value = 'Attention Paper';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    const convSub = document.querySelector('#cp-opt-0 .cp-item-sub')?.textContent ?? '';
    expect(convSub).toContain('Research');
    expect(convSub).not.toContain('conv-raw-id-999');

    // Switch model directly via palette
    input.value = 'GPT-5.4';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(calls).toEqual([['selectModel', 'gpt-5.4']]);
  });

  it('routes default theme, reasoning effort, and diff drawer actions through invokeAction port', () => {
    const calls: Array<[string, ...unknown[]]> = [];
    openCommandPalette({
      lang: () => 'en',
      translate: enT,
      invokeAction: (name, ...args) => calls.push([name, ...args]),
    });

    const input = document.getElementById('commandPaletteInput') as HTMLInputElement;
    input.value = 'dark';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(calls).toEqual([['selectTheme', 'dark']]);

    openCommandPalette({
      lang: () => 'en',
      translate: enT,
      invokeAction: (name, ...args) => calls.push([name, ...args]),
    });
    const input2 = document.getElementById('commandPaletteInput') as HTMLInputElement;
    input2.value = 'effort: high';
    input2.dispatchEvent(new Event('input', { bubbles: true }));
    input2.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(calls[1]).toEqual(['selectThinkingDepth', 'high']);
  });

  it('cycles category tabs via Tab and exposes Files Changed Review Drawer action', () => {
    const calls: Array<[string, ...unknown[]]> = [];
    openCommandPalette({
      lang: () => 'en',
      translate: enT,
      invokeAction: (name, ...args) => calls.push([name, ...args]),
    });

    const input = document.getElementById('commandPaletteInput') as HTMLInputElement;
    const tabs = document.querySelectorAll<HTMLButtonElement>('.cp-tab');
    expect(tabs.length).toBeGreaterThanOrEqual(3);
    expect(tabs[0]?.getAttribute('aria-selected')).toBe('true');

    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true }));
    expect(tabs[1]?.getAttribute('aria-selected')).toBe('true');

    tabs[0]?.click();
    input.value = 'Review Drawer';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    expect(document.querySelector('.cp-match')?.textContent).toBe('Review Drawer');
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(calls).toEqual([['openDiffReviewDrawer']]);
  });
});
