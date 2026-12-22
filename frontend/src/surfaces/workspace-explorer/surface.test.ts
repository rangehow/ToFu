// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  closeWorkspaceExplorer,
  openWorkspaceExplorer,
  type WorkspaceExplorerClient,
} from './index';

async function flush(ticks = 6): Promise<void> {
  for (let i = 0; i < ticks; i += 1) await Promise.resolve();
  await new Promise((r) => setTimeout(r, 0));
}

describe('workspace-explorer surface', () => {
  afterEach(() => {
    closeWorkspaceExplorer();
    document.body.innerHTML = '';
  });

  it('lists files, previews code lines, quotes line ranges, searches code, and runs project scripts', async () => {
    const client: WorkspaceExplorerClient = {
      listFiles: vi.fn(async () => ({
        hasWorkspace: true,
        workspacePath: '/repo',
        totalCount: 2,
        files: [
          { path: 'src/app.ts', name: 'app.ts', dir: 'src', ext: 'ts' },
          { path: 'src/util.ts', name: 'util.ts', dir: 'src', ext: 'ts' },
        ],
      })),
      readFile: vi.fn(async (_cid, path) => ({
        path,
        truncated: false,
        isBinary: false,
        totalLines: 3,
        startLine: 1,
        endLine: 3,
        content: 'const a = 1;\nconst b = 2;\nexport const sum = a + b;',
      })),
      searchCode: vi.fn(async () => ({
        query: 'sum',
        totalMatches: 1,
        totalFiles: 1,
        truncated: false,
        files: [{ path: 'src/app.ts', matches: [{ line: 3, column: 14, text: 'export const sum = a + b;' }] }],
      })),
      listScripts: vi.fn(async () => ({
        hasWorkspace: true,
        workspacePath: '/repo',
        scripts: [
          { id: 'npm:test', name: 'npm run test', command: 'npm run test', source: 'package.json', category: 'test' as const, description: 'vitest run' },
        ],
      })),
    };

    const attached: string[] = [];
    const ranScripts: string[] = [];

    openWorkspaceExplorer({
      document,
      lang: () => 'en',
      convId: 'conv-1',
      client,
      onAttachToComposer: (s) => { attached.push(s); },
      onRunScript: (s) => { ranScripts.push(s.command); },
    });
    await flush();

    const dialog = document.querySelector<HTMLDialogElement>('dialog.we-dialog')!;
    expect(dialog.querySelectorAll('.we-file-row')).toHaveLength(2);
    expect(dialog.querySelector('.we-preview-path')?.textContent).toBe('src/app.ts');

    // Click line 2 and quote it
    dialog.querySelector<HTMLButtonElement>('.we-code-line[data-line="2"] .we-line-num')!.click();
    dialog.querySelector<HTMLButtonElement>('[data-we-action="quote-lines"]')!.click();
    expect(attached).toHaveLength(1);
    expect(attached[0]).toContain('@src/app.ts#L2');
    expect(attached[0]).toContain('const b = 2;');

    // Reopen on Code Search tab
    openWorkspaceExplorer({
      document,
      lang: () => 'en',
      convId: 'conv-1',
      initialTab: 'search',
      client,
      onRunScript: (s) => { ranScripts.push(s.command); },
    });
    await flush();
    const searchDialog = document.querySelector<HTMLDialogElement>('dialog.we-dialog')!;
    const searchInput = searchDialog.querySelector<HTMLInputElement>('#weSearchInput')!;
    searchInput.value = 'sum';
    searchInput.dispatchEvent(new Event('input', { bubbles: true }));
    searchDialog.querySelector<HTMLButtonElement>('[data-we-action="run-search"]')!.click();
    await flush();
    expect(searchDialog.querySelectorAll('.we-match-row')).toHaveLength(1);

    // Switch to Scripts tab and run test script
    searchDialog.querySelector<HTMLButtonElement>('[data-we-tab="scripts"]')!.click();
    await flush();
    searchDialog.querySelector<HTMLButtonElement>('[data-we-action="run-script"]')!.click();
    expect(ranScripts).toEqual(['npm run test']);
  });
});
