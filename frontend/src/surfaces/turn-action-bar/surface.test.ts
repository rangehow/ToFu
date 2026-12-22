// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { extractActiveAtMention, mountTurnActionBar } from './index';

async function flush(ticks = 6): Promise<void> {
  for (let i = 0; i < ticks; i += 1) await Promise.resolve();
  await new Promise((r) => setTimeout(r, 0));
}

describe('turn-action-bar surface & @file mentions', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    localStorage.clear();
  });

  it('extracts active @mention tokens cleanly', () => {
    expect(extractActiveAtMention('check @src/app', 14)).toEqual({ start: 6, end: 14, query: 'src/app' });
    expect(extractActiveAtMention('email test@example.com', 22)).toBeNull();
    expect(extractActiveAtMention('@', 1)).toEqual({ start: 0, end: 1, query: '' });
  });

  it('renders busy delivery toggle, git status pill, and inserts @file mention via keyboard', async () => {
    const textarea = document.createElement('textarea');
    textarea.id = 'userInput';
    const host = document.createElement('div');
    document.body.append(host, textarea);

    const onOpenDiff = vi.fn();
    const ctrl = mountTurnActionBar(host, {
      document,
      textarea,
      lang: () => 'en',
      isMac: true,
      readContext: () => ({ convId: 'c1', isStreaming: true, hasWorkspace: true }),
      fetchGitStatus: vi.fn(async () => ({
        hasWorkspace: true,
        workspacePath: '/repo',
        isGitRepo: true,
        branch: 'feat/wt',
        baseBranch: 'main',
        headSha: 'abc',
        ahead: 1,
        behind: 0,
        isWorktree: true,
        mainWorktreePath: '/repo',
        branches: ['main', 'feat/wt'],
        worktrees: [],
        staged: [],
        unstaged: [{ path: 'a.ts', status: 'modified' }],
        untracked: [],
        recentCommits: [],
      })),
      fetchScriptCount: vi.fn(async () => 3),
      searchMentionFiles: vi.fn(async () => [
        { path: 'src/alpha.ts', name: 'alpha.ts', dir: 'src', ext: 'ts' },
      ]),
      onOpenDiff,
    });
    await flush();

    // Busy delivery toggle swaps queue <-> steer cleanly
    const deliveryBtn = host.querySelector<HTMLButtonElement>('[data-tab-action="toggle-delivery"]')!;
    expect(deliveryBtn.dataset.mode).toBe('queue');
    deliveryBtn.click();
    expect(host.querySelector<HTMLButtonElement>('[data-tab-action="toggle-delivery"]')?.dataset.mode).toBe('steer');

    // Branch pill shows worktree + dirty count and opens uncommitted diff
    const branchBtn = host.querySelector<HTMLButtonElement>('[data-tab-action="open-diff-git"]')!;
    expect(branchBtn.textContent).toContain('feat/wt');
    expect(branchBtn.textContent).toContain('WT');
    branchBtn.click();
    expect(onOpenDiff).toHaveBeenCalledWith('uncommitted');

    // Typing @alp shows mention popup and Enter inserts @src/alpha.ts
    textarea.value = 'inspect @alp';
    textarea.selectionStart = 12;
    textarea.selectionEnd = 12;
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
    await flush();

    expect(host.querySelectorAll('.tab-mention-item')).toHaveLength(1);
    textarea.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', cancelable: true }));
    expect(textarea.value).toBe('inspect @src/alpha.ts ');

    ctrl.dispose();
  });
});
