// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  closeDiffReviewDrawer,
  collectChangedFilesFromDocument,
  createHttpCheckpointClient,
  openDiffReviewDrawer,
  parseUnifiedPatchToHunkItems,
  type WorkspaceCheckpointClient,
  type WorkspaceCheckpointDiffResponse,
  type WorkspaceCheckpointListResponse,
  type WorkspaceCheckpointRecord,
  type WorkspaceRevertFileResponse,
  type WorkspaceRewindResponse,
} from './index';

async function flushMicrotasks(ticks = 6): Promise<void> {
  for (let i = 0; i < ticks; i += 1) {
    await Promise.resolve();
  }
  await new Promise((resolve) => setTimeout(resolve, 0));
}

const SAMPLE_CP_1: WorkspaceCheckpointRecord = {
  id: 'cp-0001-aaaa1111',
  seq: 1,
  label: 'before-turn-1',
  turnId: 'turn-1',
  parentId: null,
  summary: 'Pre-turn baseline before edit_file',
  timestampMs: 1734330000000,
  treeOid: 'aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111',
  commitOid: '1111aaaa1111aaaa1111aaaa1111aaaa1111aaaa',
  fileCount: 2,
  changedFiles: 2,
  insertions: 10,
  deletions: 0,
  files: [
    { path: 'src/alpha.ts', status: 'added', insertions: 6, deletions: 0 },
    { path: 'src/beta.rs', status: 'added', insertions: 4, deletions: 0 },
  ],
};

const SAMPLE_CP_2: WorkspaceCheckpointRecord = {
  id: 'cp-0002-bbbb2222',
  seq: 2,
  label: 'turn-1',
  turnId: 'turn-1',
  parentId: 'cp-0001-aaaa1111',
  summary: 'Refactored alpha.ts and added gamma.ts',
  timestampMs: 1734330060000,
  treeOid: 'bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222',
  commitOid: '2222bbbb2222bbbb2222bbbb2222bbbb2222bbbb',
  fileCount: 3,
  changedFiles: 2,
  insertions: 4,
  deletions: 1,
  files: [
    { path: 'src/alpha.ts', status: 'modified', insertions: 2, deletions: 1 },
    { path: 'src/gamma.ts', status: 'added', insertions: 2, deletions: 0 },
  ],
};

const SAMPLE_BRANCH_CP: WorkspaceCheckpointRecord = {
  id: 'cp-0003-cccc3333',
  seq: 3,
  label: 'save-wip',
  turnId: null,
  parentId: 'cp-0002-bbbb2222',
  summary: 'Saved workspace state before rewinding to cp-0001-aaaa1111',
  timestampMs: 1734330120000,
  treeOid: 'cccc3333cccc3333cccc3333cccc3333cccc3333',
  commitOid: '3333cccc3333cccc3333cccc3333cccc3333cccc',
  fileCount: 3,
  changedFiles: 1,
  insertions: 1,
  deletions: 0,
  files: [{ path: 'src/wip.ts', status: 'added', insertions: 1, deletions: 0 }],
};

const SAMPLE_DIFF_CP2_PARENT: WorkspaceCheckpointDiffResponse = {
  conversationId: 'conv-42',
  checkpointId: 'cp-0002-bbbb2222',
  fromId: 'cp-0001-aaaa1111',
  toLabel: 'cp-0002-bbbb2222',
  compare: 'parent',
  stat: ' src/alpha.ts | 3 ++-\n src/gamma.ts | 2 ++',
  unifiedPatch: [
    'diff --git a/src/alpha.ts b/src/alpha.ts',
    '--- a/src/alpha.ts',
    '+++ b/src/alpha.ts',
    '@@ -1,3 +1,4 @@',
    ' export const title = "demo";',
    '-export const mode = "old";',
    '+export const mode = "new";',
    '+export const safe = true;',
  ].join('\n'),
  hasChanges: true,
  totalAdditions: 4,
  totalDeletions: 1,
  files: [
    {
      path: 'src/alpha.ts',
      status: 'modified',
      additions: 2,
      deletions: 1,
      patch: [
        'diff --git a/src/alpha.ts b/src/alpha.ts',
        '--- a/src/alpha.ts',
        '+++ b/src/alpha.ts',
        '@@ -1,3 +1,4 @@',
        ' export const title = "demo";',
        '-export const mode = "old";',
        '+export const mode = "new";',
        '+export const safe = true;',
      ].join('\n'),
    },
    {
      path: 'src/gamma.ts',
      status: 'added',
      additions: 2,
      deletions: 0,
      patch: [
        'diff --git a/src/gamma.ts b/src/gamma.ts',
        'new file mode 100644',
        '--- /dev/null',
        '+++ b/src/gamma.ts',
        '@@ -0,0 +1,2 @@',
        '+export function ping() {',
        '+  return "pong";',
        '+}',
      ].join('\n'),
    },
  ],
};

const SAMPLE_DIFF_CP1_LIVE: WorkspaceCheckpointDiffResponse = {
  conversationId: 'conv-42',
  checkpointId: 'cp-0001-aaaa1111',
  fromId: 'cp-0001-aaaa1111',
  toLabel: 'workspace',
  compare: 'workspace',
  stat: ' src/alpha.ts | 2 +-',
  unifiedPatch: '',
  hasChanges: true,
  totalAdditions: 1,
  totalDeletions: 1,
  files: [
    {
      path: 'src/alpha.ts',
      status: 'modified',
      additions: 1,
      deletions: 1,
      patch: [
        'diff --git a/src/alpha.ts b/src/alpha.ts',
        '--- a/src/alpha.ts',
        '+++ b/src/alpha.ts',
        '@@ -1,1 +1,1 @@',
        '-const live = 1;',
        '+const live = 2;',
      ].join('\n'),
    },
  ],
};

describe('diff-review-drawer surface', () => {
  afterEach(() => {
    closeDiffReviewDrawer();
    document.body.innerHTML = '';
    sessionStorage.clear();
    localStorage.clear();
  });

  it('collects changed files + inline diffs, filters paths, copies path, and expands context', () => {
    document.body.innerHTML = `
      <div data-turn-id="turn-42">
        <div class="conversation-block conversation-block--file-changes">
          <div class="fc-file">
            <span class="fc-path">src/alpha.ts</span>
            <span class="fc-action">modified</span>
          </div>
          <div class="fc-file">
            <span class="fc-path">src/beta.rs</span>
            <span class="fc-action">created</span>
          </div>
        </div>
        <div class="ptool-batch-done-edit">
          <span class="ptool-batch-path">src/alpha.ts</span>
          <div class="bdiff-block">
            <div class="bdiff-line bdiff-del"><span class="bdiff-sign">-</span><code>const mode = "old";</code></div>
            <div class="bdiff-line bdiff-add"><span class="bdiff-sign">+</span><code>const mode = "new";</code></div>
          </div>
        </div>
      </div>
    `;

    const files = collectChangedFilesFromDocument(document);
    expect(files).toHaveLength(2);
    expect(files[0].path).toBe('src/alpha.ts');
    expect(files[0].additions).toBe(1);
    expect(files[0].deletions).toBe(1);

    const copied: string[] = [];
    const onClose = vi.fn();
    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      copyText: (text) => { copied.push(text); },
      onClose,
    });

    const dialog = document.querySelector('dialog.drd-dialog');
    expect(dialog).not.toBeNull();
    expect(dialog?.querySelectorAll('.drd-file-item')).toHaveLength(2);
    expect(dialog?.querySelector('.bdiff-word-add')?.textContent).toContain('new');

    const copyBtn = dialog?.querySelector<HTMLButtonElement>('[data-drd-action="copy-path"]');
    copyBtn?.click();
    expect(copied).toEqual(['src/alpha.ts']);
    expect(copyBtn?.textContent?.trim()).toBe('Copied');

    const filter = dialog?.querySelector<HTMLInputElement>('.drd-filter-input')!;
    filter.value = 'beta';
    filter.dispatchEvent(new Event('input', { bubbles: true }));
    expect(dialog?.querySelectorAll('.drd-file-item')).toHaveLength(1);
    expect(dialog?.querySelector('.drd-stage-path')?.textContent).toBe('src/beta.rs');

    closeDiffReviewDrawer();
    expect(document.querySelector('dialog.drd-dialog')).toBeNull();
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('parses authoritative unified diffs with exact line numbers and word-level highlighting', () => {
    const items = parseUnifiedPatchToHunkItems(SAMPLE_DIFF_CP2_PARENT.files[0].patch);
    expect(items).toHaveLength(4);
    expect(items[0].kind).toBe('line');
    if (items[0].kind === 'line') {
      expect(items[0].row.type).toBe('ctx');
      expect(items[0].row.oldLineNumber).toBe(1);
      expect(items[0].row.newLineNumber).toBe(1);
    }
    if (items[1].kind === 'line' && items[2].kind === 'line') {
      expect(items[1].row.type).toBe('del');
      expect(items[2].row.type).toBe('add');
      expect(items[2].row.spans.some((s) => s.changed && s.text.includes('new'))).toBe(true);
    }
  });

  it('loads checkpoint timeline, renders authoritative diffs, and switches compare mode', async () => {
    const listCheckpoints = vi.fn(async (): Promise<WorkspaceCheckpointListResponse> => ({
      conversationId: 'conv-42',
      workspace: '/tmp/ws',
      hasWorkspace: true,
      count: 2,
      checkpoints: [SAMPLE_CP_1, SAMPLE_CP_2],
    }));
    const getCheckpointDiff = vi.fn(
      async (_convId: string, cpId: string, compare: 'parent' | 'workspace') => {
        if (cpId === SAMPLE_CP_1.id && compare === 'workspace') return SAMPLE_DIFF_CP1_LIVE;
        return SAMPLE_DIFF_CP2_PARENT;
      },
    );
    const client: WorkspaceCheckpointClient = {
      listCheckpoints,
      getCheckpointDiff,
      revertFile: vi.fn(),
      rewind: vi.fn(),
    };

    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: client,
    });
    await flushMicrotasks();

    const dialog = document.querySelector('dialog.drd-dialog')!;
    expect(listCheckpoints).toHaveBeenCalledWith('conv-42', expect.anything());
    expect(getCheckpointDiff).toHaveBeenCalledWith('conv-42', SAMPLE_CP_2.id, 'parent', expect.anything());

    // Timeline is a compact snapshot picker with human-readable options
    const select = dialog.querySelector<HTMLSelectElement>('.drd-snapshot-select')!;
    expect(select).not.toBeNull();
    expect(select.value).toBe(SAMPLE_CP_2.id);
    expect(Array.from(select.options).map((o) => o.value)).toEqual([
      SAMPLE_CP_2.id,
      SAMPLE_CP_1.id,
    ]);
    expect(Array.from(select.options).some((o) => o.textContent?.includes('Refactored alpha.ts'))).toBe(true);
    expect(dialog.querySelector('.drd-header .drd-summary-pill')?.textContent).toContain('+4');
    expect(dialog.querySelector('.drd-header .drd-summary-pill')?.textContent).toContain('-1');

    // Authoritative diff renders both files and word-level diff marks
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(2);
    expect(dialog.querySelector('.drd-stage-path')?.textContent).toBe('src/alpha.ts');
    expect(dialog.querySelector('.bdiff-word-add')?.textContent).toContain('new');

    // Switch to CP1 + vs Live workspace compare mode
    select.value = SAMPLE_CP_1.id;
    select.dispatchEvent(new Event('change', { bubbles: true }));
    await flushMicrotasks();
    expect(getCheckpointDiff).toHaveBeenCalledWith('conv-42', SAMPLE_CP_1.id, 'parent', expect.anything());

    const liveBtn = dialog.querySelector<HTMLButtonElement>('[data-drd-compare="workspace"]')!;
    liveBtn.click();
    await flushMicrotasks();
    expect(getCheckpointDiff).toHaveBeenCalledWith('conv-42', SAMPLE_CP_1.id, 'workspace', expect.anything());
    expect(dialog.querySelector('.drd-compare-range')?.textContent).toContain('workspace');
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(1);
  });

  it('executes per-file Revert File with confirmation and safety snapshot undo', async () => {
    let timeline = [SAMPLE_CP_1, SAMPLE_CP_2];
    const revertFile = vi.fn(
      async (): Promise<WorkspaceRevertFileResponse> => {
        timeline = [SAMPLE_CP_1, SAMPLE_CP_2, SAMPLE_BRANCH_CP];
        return {
          status: 'ok',
          conversationId: 'conv-42',
          checkpointId: SAMPLE_CP_2.id,
          path: 'src/alpha.ts',
          restored: ['src/alpha.ts'],
          removed: [],
          unchangedCount: 0,
          safetyCheckpoint: SAMPLE_BRANCH_CP,
        };
      },
    );
    const rewind = vi.fn(
      async (): Promise<WorkspaceRewindResponse> => ({
        status: 'ok',
        conversationId: 'conv-42',
        checkpointId: SAMPLE_BRANCH_CP.id,
        treeOid: SAMPLE_BRANCH_CP.treeOid,
        branch: false,
        branchCheckpoint: null,
        restored: ['src/alpha.ts'],
        removed: [],
        unchangedCount: 1,
        dryRun: false,
      }),
    );
    const client: WorkspaceCheckpointClient = {
      listCheckpoints: vi.fn(async () => ({
        conversationId: 'conv-42',
        workspace: '/tmp/ws',
        hasWorkspace: true,
        count: timeline.length,
        checkpoints: timeline,
      })),
      getCheckpointDiff: vi.fn(async () => SAMPLE_DIFF_CP2_PARENT),
      revertFile,
      rewind,
    };

    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: client,
    });
    await flushMicrotasks();

    const dialog = document.querySelector('dialog.drd-dialog')!;
    const revertBtn = dialog.querySelector<HTMLButtonElement>('[data-drd-action="revert-file"]')!;
    revertBtn.click();

    // Inline confirmation bar appears (no window.confirm)
    const confirmBar = dialog.querySelector('.drd-confirm-bar');
    expect(confirmBar).not.toBeNull();
    expect(confirmBar?.textContent).toContain('src/alpha.ts');

    // Cancel dismisses confirmation without calling API
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="cancel-action"]')!.click();
    expect(dialog.querySelector('.drd-confirm-bar')).toBeNull();
    expect(revertFile).not.toHaveBeenCalled();

    // Open again and confirm
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="revert-file"]')!.click();
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="confirm-action"]')!.click();
    await flushMicrotasks(12);

    expect(revertFile).toHaveBeenCalledWith('conv-42', SAMPLE_CP_2.id, 'src/alpha.ts', { branch: true });

    // Undo banner offers one-click restore of safety snapshot
    const undoBtn = dialog.querySelector<HTMLButtonElement>('[data-drd-action="undo-safety"]')!;
    expect(undoBtn).not.toBeNull();
    expect(undoBtn.dataset.undoCheckpointId).toBe(SAMPLE_BRANCH_CP.id);
    undoBtn.click();
    await flushMicrotasks(12);

    expect(rewind).toHaveBeenCalledWith('conv-42', SAMPLE_BRANCH_CP.id, {
      branch: false,
      branchLabel: undefined,
    });
  });

  it('executes Branch & Rewind with custom branch label, direct rewind, and error reporting', async () => {
    let timeline = [SAMPLE_CP_1, SAMPLE_CP_2];
    const rewind = vi.fn(
      async (
        _convId: string,
        cpId: string,
        opts?: { branch?: boolean; branchLabel?: string },
      ): Promise<WorkspaceRewindResponse> => {
        if (opts?.branch) {
          timeline = [SAMPLE_CP_1, SAMPLE_CP_2, SAMPLE_BRANCH_CP];
        }
        return {
          status: 'ok',
          conversationId: 'conv-42',
          checkpointId: cpId,
          treeOid: SAMPLE_CP_1.treeOid,
          branch: Boolean(opts?.branch),
          branchCheckpoint: opts?.branch ? SAMPLE_BRANCH_CP : null,
          restored: ['src/alpha.ts'],
          removed: ['src/gamma.ts'],
          unchangedCount: 1,
          dryRun: false,
        };
      },
    );
    const client: WorkspaceCheckpointClient = {
      listCheckpoints: vi.fn(async () => ({
        conversationId: 'conv-42',
        workspace: '/tmp/ws',
        hasWorkspace: true,
        count: timeline.length,
        checkpoints: timeline,
      })),
      getCheckpointDiff: vi.fn(async () => SAMPLE_DIFF_CP2_PARENT),
      revertFile: vi.fn(),
      rewind,
    };

    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: client,
    });
    await flushMicrotasks();

    const dialog = document.querySelector('dialog.drd-dialog')!;
    // Select CP1 then trigger Branch & Rewind
    const select = dialog.querySelector<HTMLSelectElement>('.drd-snapshot-select')!;
    select.value = SAMPLE_CP_1.id;
    select.dispatchEvent(new Event('change', { bubbles: true }));
    await flushMicrotasks();

    dialog.querySelector<HTMLButtonElement>('[data-drd-action="branch-rewind"]')!.click();
    const labelInput = dialog.querySelector<HTMLInputElement>('[data-drd-branch-input]')!;
    expect(labelInput).not.toBeNull();
    labelInput.value = 'save-wip';
    labelInput.dispatchEvent(new Event('input', { bubbles: true }));

    dialog.querySelector<HTMLButtonElement>('[data-drd-action="confirm-action"]')!.click();
    await flushMicrotasks(12);

    expect(rewind).toHaveBeenCalledWith('conv-42', SAMPLE_CP_1.id, {
      branch: true,
      branchLabel: 'save-wip',
    });
    expect(dialog.querySelector('.drd-banner--success')?.textContent).toContain('save-wip');
    expect(dialog.querySelector('.drd-snapshot-select')?.querySelectorAll('option')).toHaveLength(3);

    // Direct Rewind (branch: false) omits branch input
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="rewind"]')!.click();
    expect(dialog.querySelector('[data-drd-branch-input]')).toBeNull();
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="confirm-action"]')!.click();
    await flushMicrotasks(12);
    expect(rewind).toHaveBeenCalledWith('conv-42', SAMPLE_CP_1.id, {
      branch: false,
      branchLabel: undefined,
    });
  });

  it('falls back cleanly to DOM-collected diffs when conversation has no workspace and tests HTTP client envelope unwrapping', async () => {
    document.body.innerHTML = `
      <div class="conversation-block conversation-block--file-changes">
        <div class="fc-file">
          <span class="fc-path">notes.md</span>
          <span class="fc-action">modified</span>
        </div>
      </div>
    `;

    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      expect(url).toBe('/api/v4/conversations/conv-nows/checkpoints');
      return new Response(
        JSON.stringify({
          data: {
            conversationId: 'conv-nows',
            workspace: null,
            hasWorkspace: false,
            count: 0,
            checkpoints: [],
          },
          meta: { requestId: 'req-1' },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      );
    }) as unknown as typeof fetch;

    const httpClient = createHttpCheckpointClient(mockFetch);
    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-nows',
      checkpointClient: httpClient,
    });
    await flushMicrotasks();

    const dialog = document.querySelector('dialog.drd-dialog')!;
    expect(dialog.querySelector('.drd-timeline')).toBeNull();
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(1);
    expect(dialog.querySelector('.drd-stage-path')?.textContent).toBe('notes.md');
  });

  it('handles native Escape cancel cleanly (dismissing pending confirmation first, then closing) and offers 1-click filter clear', async () => {
    const listCheckpoints = vi.fn(async (): Promise<WorkspaceCheckpointListResponse> => ({
      conversationId: 'conv-42',
      workspace: '/repo',
      hasWorkspace: true,
      count: 2,
      checkpoints: [SAMPLE_CP_1, SAMPLE_CP_2],
    }));
    const getCheckpointDiff = vi.fn(async () => SAMPLE_DIFF_CP2_PARENT);
    const onClose = vi.fn();

    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: {
        listCheckpoints,
        getCheckpointDiff,
        revertFile: vi.fn(),
        rewind: vi.fn(),
      },
      onClose,
    });
    await flushMicrotasks();

    const dialog = document.querySelector<HTMLDialogElement>('dialog.drd-dialog')!;
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(2);

    // Filtering to zero matches reveals a 1-click Clear filter button.
    const filterInput = dialog.querySelector<HTMLInputElement>('.drd-filter-input')!;
    filterInput.value = 'does-not-exist';
    filterInput.dispatchEvent(new Event('input', { bubbles: true }));
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(0);
    const clearBtn = dialog.querySelector<HTMLButtonElement>('[data-drd-action="clear-filter"]')!;
    expect(clearBtn).not.toBeNull();
    clearBtn.click();
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(2);

    // Branch & Rewind opens a safe-toned confirmation bar; Direct Rewind opens a danger-toned bar.
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="branch-rewind"]')!.click();
    expect(dialog.querySelector<HTMLElement>('.drd-confirm-bar')?.dataset.tone).toBe('safe');

    // First native cancel event (Escape) dismisses confirmation bar without closing drawer.
    dialog.dispatchEvent(new Event('cancel', { cancelable: true }));
    expect(dialog.querySelector('.drd-confirm-bar')).toBeNull();
    expect(document.querySelector('dialog.drd-dialog')).toBe(dialog);
    expect(onClose).not.toHaveBeenCalled();

    // Direct rewind sets danger tone.
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="rewind"]')!.click();
    expect(dialog.querySelector<HTMLElement>('.drd-confirm-bar')?.dataset.tone).toBe('danger');
    dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', cancelable: true }));
    expect(dialog.querySelector('.drd-confirm-bar')).toBeNull();

    // Second Escape closes the drawer cleanly.
    dialog.dispatchEvent(new Event('cancel', { cancelable: true }));
    expect(document.querySelector('dialog.drd-dialog')).toBeNull();
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('shows snapshot-list failures with the real cause, DOM fallback, and a working retry', async () => {
    document.body.innerHTML = `
      <div class="conversation-block conversation-block--file-changes">
        <div class="fc-file">
          <span class="fc-path">notes.md</span>
          <span class="fc-action">written</span>
        </div>
      </div>
    `;
    let attempts = 0;
    const listCheckpoints = vi.fn(async (): Promise<WorkspaceCheckpointListResponse> => {
      attempts += 1;
      if (attempts === 1) {
        throw new Error('failed reading checkpoint manifest: JSON store exceeds maximum size: 2097152 bytes');
      }
      return {
        conversationId: 'conv-42',
        workspace: '/repo',
        hasWorkspace: true,
        count: 1,
        checkpoints: [SAMPLE_CP_2],
      };
    });
    const getCheckpointDiff = vi.fn(async () => SAMPLE_DIFF_CP2_PARENT);
    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: {
        listCheckpoints,
        getCheckpointDiff,
        revertFile: vi.fn(),
        rewind: vi.fn(),
      },
    });
    await flushMicrotasks(12);

    const dialog = document.querySelector('dialog.drd-dialog')!;
    const banner = dialog.querySelector('.drd-banner--error');
    expect(banner?.textContent).toContain('JSON store exceeds maximum size');
    expect(dialog.querySelector('[data-drd-action="retry-checkpoints"]')).not.toBeNull();
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(1);
    expect(dialog.querySelector('.drd-file-name')?.textContent).toContain('notes.md');
    expect(getCheckpointDiff).not.toHaveBeenCalled();

    dialog.querySelector<HTMLButtonElement>('[data-drd-action="retry-checkpoints"]')!.click();
    await flushMicrotasks(12);
    expect(listCheckpoints).toHaveBeenCalledTimes(2);
    expect(dialog.querySelector('.drd-banner--error')).toBeNull();
    expect(getCheckpointDiff).toHaveBeenCalledWith(
      'conv-42',
      SAMPLE_CP_2.id,
      'parent',
      expect.anything(),
    );
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(2);
  });

  it('styles the dialog host flex chain, footer shortcuts, kbd chips, and live empty stages', async () => {
    const { readFileSync } = await vi.importActual<{
      readFileSync(path: string, encoding: 'utf8'): string;
    }>('node:fs');
    const { fileURLToPath } = await vi.importActual<{ fileURLToPath(url: string): string }>('node:url');
    const { dirname } = await vi.importActual<{ dirname(path: string): string }>('node:path');
    const here = dirname(fileURLToPath(import.meta.url)) + '/';
    const css = readFileSync(`${here}surface.css`, 'utf8');

    expect(css).toMatch(/\.drd-host\s*\{[^}]*flex:\s*1/s);
    expect(css).toMatch(/\.drd-shell\s*\{[^}]*flex:\s*1/s);
    expect(css).toMatch(/\.drd-footer\s*\{[^}]*flex-shrink:\s*0/s);
    expect(css).toMatch(/\.drd-kbd\s*\{[^}]*font-family:\s*var\(--font-mono\)/s);
    expect(css).toMatch(/\.drd-stage\s*>\s*\.drd-empty\s*,\s*\.drd-empty--stage\s*\{[^}]*flex:\s*1/s);
    expect(css).toMatch(/\.drd-file-list\s*>\s*\.drd-empty\s*\{[^}]*flex:\s*1/s);
    expect(css).toMatch(/\.drd-btn\s*\{[^}]*text-decoration:\s*none/s);
  });

  it('shows a readable error with retry when the snapshot diff fails to load', async () => {
    let calls = 0;
    const client: WorkspaceCheckpointClient = {
      listCheckpoints: vi.fn(async (): Promise<WorkspaceCheckpointListResponse> => ({
        conversationId: 'conv-42',
        workspace: '/repo',
        hasWorkspace: true,
        count: 1,
        checkpoints: [SAMPLE_CP_2],
      })),
      getCheckpointDiff: vi.fn(async (): Promise<WorkspaceCheckpointDiffResponse> => {
        calls += 1;
        if (calls === 1) {
          throw new Error('shadow git "diff-tree" output truncated at 4194304 bytes');
        }
        return SAMPLE_DIFF_CP2_PARENT;
      }),
      revertFile: vi.fn(),
      rewind: vi.fn(),
    };

    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: client,
    });
    await flushMicrotasks();

    const dialog = document.querySelector('dialog.drd-dialog')!;
    const problem = dialog.querySelector('.drd-problem');
    expect(problem).not.toBeNull();
    expect(problem?.querySelector('.drd-problem-title')?.textContent).toContain('too large');
    expect(problem?.querySelector('.drd-problem-detail code')?.textContent).toContain('output truncated');
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(0);

    dialog.querySelector<HTMLButtonElement>('[data-drd-action="retry-diff"]')!.click();
    await flushMicrotasks();
    expect(calls).toBe(2);
    expect(dialog.querySelector('.drd-problem')).toBeNull();
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(2);
  });

  it('fetches individual file patches on demand when the snapshot patch list is omitted', async () => {
    const omittedDiff: WorkspaceCheckpointDiffResponse = {
      ...SAMPLE_DIFF_CP2_PARENT,
      unifiedPatch: '',
      unifiedPatchTruncated: true,
      files: SAMPLE_DIFF_CP2_PARENT.files.map((file) => ({
        ...file,
        patch: '',
        patchOmitted: true,
        patchTruncated: false,
      })),
    };
    const getCheckpointDiff = vi.fn(
      async (
        _convId: string,
        _cpId: string,
        _compare: 'parent' | 'workspace',
        _signal?: AbortSignal,
        paths?: readonly string[],
      ): Promise<WorkspaceCheckpointDiffResponse> => {
        if (paths && paths.length > 0) {
          return {
            ...SAMPLE_DIFF_CP2_PARENT,
            files: SAMPLE_DIFF_CP2_PARENT.files.filter((file) => paths.includes(file.path)),
          };
        }
        return omittedDiff;
      },
    );
    const client: WorkspaceCheckpointClient = {
      listCheckpoints: vi.fn(async (): Promise<WorkspaceCheckpointListResponse> => ({
        conversationId: 'conv-42',
        workspace: '/repo',
        hasWorkspace: true,
        count: 1,
        checkpoints: [SAMPLE_CP_2],
      })),
      getCheckpointDiff,
      revertFile: vi.fn(),
      rewind: vi.fn(),
    };

    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: client,
    });
    await flushMicrotasks(12);

    const dialog = document.querySelector('dialog.drd-dialog')!;
    // Initial list call + automatic active-file patch fetch.
    expect(getCheckpointDiff).toHaveBeenCalledWith(
      'conv-42',
      SAMPLE_CP_2.id,
      'parent',
      expect.anything(),
      ['src/alpha.ts'],
    );
    expect(dialog.querySelector('.bdiff-word-add')?.textContent).toContain('new');

    const fileButtons = dialog.querySelectorAll<HTMLButtonElement>('.drd-file-item');
    fileButtons[1].click();
    await flushMicrotasks(12);
    expect(getCheckpointDiff).toHaveBeenCalledWith(
      'conv-42',
      SAMPLE_CP_2.id,
      'parent',
      expect.anything(),
      ['src/gamma.ts'],
    );
  });

  it('keeps turn file receipts without loading an unrelated workspace snapshot when the turn has no checkpoint', async () => {
    document.body.innerHTML = `
      <div class="conversation-block conversation-block--file-changes">
        <div class="fc-file">
          <span class="fc-path">.tofu/worktrees/colab-grab-release/docs/modules/resource_fabric.md</span>
          <span class="fc-action">written</span>
        </div>
      </div>
    `;
    const getCheckpointDiff = vi.fn();
    openDiffReviewDrawer({
      document,
      lang: () => 'zh',
      convId: 'conv-42',
      turnId: 'turn-missing',
      checkpointClient: {
        listCheckpoints: vi.fn(async (): Promise<WorkspaceCheckpointListResponse> => ({
          conversationId: 'conv-42',
          workspace: '/repo',
          hasWorkspace: true,
          count: 1,
          checkpoints: [SAMPLE_CP_2],
        })),
        getCheckpointDiff,
        revertFile: vi.fn(),
        rewind: vi.fn(),
      },
    });
    await flushMicrotasks();

    const dialog = document.querySelector('dialog.drd-dialog')!;
    expect(getCheckpointDiff).not.toHaveBeenCalled();
    expect(dialog.querySelectorAll('.drd-file-item')).toHaveLength(1);
    expect(dialog.querySelector<HTMLSelectElement>('.drd-snapshot-select')?.value).toBe('');
    expect(dialog.querySelector('.drd-timeline-hint')?.textContent).toContain('对话中记录的文件变更');
    expect(dialog.querySelector('.drd-action-badge')?.textContent).toBe('修改');
    expect(dialog.querySelector('.drd-problem')).toBeNull();
    expect(dialog.querySelector('.drd-diff-scroll')?.textContent).toContain('只有变更记录');
  });

  it('supports 4 git diff scopes, Split view, inline review comments -> composer, worktree creation, and Commit/PR', async () => {
    const gitStatus = vi.fn(async () => ({
      hasWorkspace: true,
      workspacePath: '/repo',
      isGitRepo: true,
      branch: 'feat/demo',
      baseBranch: 'main',
      headSha: 'abc1234',
      ahead: 2,
      behind: 0,
      isWorktree: false,
      mainWorktreePath: '/repo',
      branches: ['main', 'feat/demo'],
      worktrees: [{ path: '/repo', branch: 'feat/demo', head: 'abc1234', detached: false, isMain: true, isCurrent: true }],
      staged: [],
      unstaged: [{ path: 'src/alpha.ts', status: 'modified' }],
      untracked: [],
      recentCommits: [
        { sha: 'abc123456789', shortSha: 'abc1234', subject: 'feat: add alpha', author: 'dev', timestampMs: 1734330000000 },
      ],
      hasRemote: true,
      ghAvailable: true,
      openPr: null,
    }));
    const gitDiff = vi.fn(async () => ({
      scope: 'uncommitted' as const,
      fromLabel: 'HEAD',
      toLabel: 'Working Tree',
      hasChanges: true,
      totalAdditions: 2,
      totalDeletions: 1,
      files: SAMPLE_DIFF_CP2_PARENT.files,
    }));
    const gitStage = vi.fn(async () => ({
      ...(await gitStatus()),
      staged: [{ path: 'src/alpha.ts', status: 'modified' }],
    }));
    const gitBranch = vi.fn(async () => ({
      action: 'create_worktree',
      branch: 'tofu/isolated',
      worktreePath: '/data/wt/tofu-isolated',
      status: { ...(await gitStatus()), branch: 'tofu/isolated', isWorktree: true },
    }));
    const gitCommit = vi.fn(async () => ({
      committed: true,
      commitSha: 'deadbeef1234',
      shortSha: 'deadbeef',
      message: 'feat: polish drawer',
      branch: 'feat/demo',
      pushed: true,
      prUrl: 'https://github.com/org/repo/pull/99',
      prError: null,
      status: await gitStatus(),
    }));
    const sentComments: string[] = [];
    const boundWorktrees: Array<[string, string]> = [];

    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      convId: 'conv-42',
      checkpointClient: {
        listCheckpoints: vi.fn(async () => ({
          conversationId: 'conv-42',
          workspace: '/repo',
          hasWorkspace: true,
          count: 1,
          checkpoints: [SAMPLE_CP_2],
        })),
        getCheckpointDiff: vi.fn(async () => SAMPLE_DIFF_CP2_PARENT),
        revertFile: vi.fn(),
        rewind: vi.fn(),
      },
      workbenchClient: { gitStatus, gitDiff, gitStage, gitBranch, gitCommit },
      onSendReviewComments: (formatted) => { sentComments.push(formatted); },
      onBindWorktreePath: (p, b) => { boundWorktrees.push([p, b]); },
    });
    await flushMicrotasks(12);

    const dialog = document.querySelector<HTMLDialogElement>('dialog.drd-dialog')!;
    // Switch to Uncommitted scope
    dialog.querySelector<HTMLButtonElement>('[data-drd-scope="uncommitted"]')!.click();
    await flushMicrotasks(8);
    expect(gitDiff).toHaveBeenCalledWith('conv-42', expect.objectContaining({ scope: 'uncommitted' }), expect.anything());

    // Toggle Split side-by-side layout
    dialog.querySelector<HTMLButtonElement>('[data-drd-layout-btn="split"]')!.click();
    expect(dialog.querySelector('[data-drd-layout="split"]')).not.toBeNull();

    // Stage active file
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="stage-file"]')!.click();
    await flushMicrotasks(6);
    expect(gitStage).toHaveBeenCalledWith('conv-42', { paths: ['src/alpha.ts'], unstage: false });

    // Create isolated worktree
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="toggle-worktree"]')!.click();
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="confirm-create-worktree"]')!.click();
    await flushMicrotasks(8);
    expect(gitBranch).toHaveBeenCalledWith('conv-42', expect.objectContaining({ action: 'create_worktree' }));
    expect(boundWorktrees).toEqual([['/data/wt/tofu-isolated', 'tofu/isolated']]);

    // Commit + Push + PR
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="toggle-commit-panel"]')!.click();
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="git-commit-pr"]')!.click();
    await flushMicrotasks(8);
    expect(gitCommit).toHaveBeenCalledWith('conv-42', expect.objectContaining({ push: true, createPr: true }));
    expect(dialog.querySelector('.drd-banner--success')?.textContent).toContain('deadbeef');

    // Add an inline line review comment and send to composer
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="comment-line"]')!.click();
    const textarea = dialog.querySelector<HTMLTextAreaElement>('.drd-comment-textarea')!;
    textarea.value = 'Ensure strict null check here';
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="submit-comment"]')!.click();

    expect(dialog.querySelector('[data-drd-review-tray]')).not.toBeNull();
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="send-review-comments"]')!.click();
    expect(sentComments).toHaveLength(1);
    expect(sentComments[0]).toContain('src/alpha.ts:L');
    expect(sentComments[0]).toContain('Ensure strict null check here');
  });

  it('parses hunks deleting --* or adding ++* lines without infinite-looping and strips trailing newline', () => {
    const trickyPatch = [
      'diff --git a/README.md b/README.md',
      '--- a/README.md',
      '+++ b/README.md',
      '@@ -1,3 +1,3 @@',
      ' title',
      '--- deleted separator',
      '+++ added separator',
      ' footer',
      '',
    ].join('\n');
    const items = parseUnifiedPatchToHunkItems(trickyPatch);
    const lines = items.filter((it): it is Extract<typeof it, { kind: 'line' }> => it.kind === 'line');
    expect(lines.map((l) => [l.row.type, l.row.spans.map((s) => s.text).join('')])).toEqual([
      ['ctx', 'title'],
      ['del', '-- deleted separator'],
      ['add', '++ added separator'],
      ['ctx', 'footer'],
    ]);
  });

  it('does not switch files or drop comment drafts on ArrowDown/ArrowUp inside inputs, and renders old-side comments in split mode', () => {
    document.body.innerHTML = `
      <div data-turn-id="turn-99">
        <div class="ptool-batch-done-edit">
          <span class="ptool-batch-path">src/alpha.ts</span>
          <div class="bdiff-block">
            <div class="bdiff-line bdiff-del"><span class="bdiff-sign">-</span><code>oldLine();</code></div>
            <div class="bdiff-line bdiff-add"><span class="bdiff-sign">+</span><code>newLine();</code></div>
          </div>
        </div>
        <div class="ptool-batch-done-edit">
          <span class="ptool-batch-path">src/beta.ts</span>
          <div class="bdiff-block">
            <div class="bdiff-line bdiff-add"><span class="bdiff-sign">+</span><code>beta();</code></div>
          </div>
        </div>
      </div>
    `;
    openDiffReviewDrawer({ document, lang: () => 'en' });
    const dialog = document.querySelector<HTMLDialogElement>('dialog.drd-dialog')!;
    dialog.querySelector<HTMLButtonElement>('[data-drd-layout-btn="split"]')!.click();
    const oldCommentBtn = dialog.querySelector<HTMLButtonElement>('[data-drd-action="comment-line"][data-side="old"]');
    expect(oldCommentBtn).not.toBeNull();
    oldCommentBtn!.click();
    const textarea = dialog.querySelector<HTMLTextAreaElement>('.drd-comment-textarea')!;
    textarea.value = 'Keep legacy fallback';
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
    textarea.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    expect(dialog.querySelector('.drd-stage-path')?.textContent).toBe('src/alpha.ts');
    expect(dialog.querySelector<HTMLTextAreaElement>('.drd-comment-textarea')?.value).toBe('Keep legacy fallback');
    dialog.querySelector<HTMLButtonElement>('[data-drd-action="submit-comment"]')!.click();
    expect(dialog.querySelector('.drd-inline-comment-card')?.textContent).toContain('Keep legacy fallback');
  });
});
