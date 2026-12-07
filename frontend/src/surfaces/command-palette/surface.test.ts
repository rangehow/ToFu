// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  closeCommandPalette,
  filterCommands,
  openCommandPalette,
  scoreCommand,
  type CommandEntry,
} from './index';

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
    openCommandPalette({ lang: () => 'en', getEntries: () => entries });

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
});
