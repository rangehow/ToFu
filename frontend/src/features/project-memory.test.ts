// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('../i18n', () => ({
  t: (key: string, params?: Record<string, unknown>) =>
    params ? `${key}:${JSON.stringify(params)}` : key,
}));

import { createProjectMemoryPanel, type ProjectMemoryPorts } from './project-memory';
import type {
  ProjectMemoryCard,
  ProjectMemorySnapshotResponse,
} from '../api/endpoint-registry/project';

function makeCard(overrides: Partial<ProjectMemoryCard> = {}): ProjectMemoryCard {
  return {
    id: 'dec-use-tofudb',
    kind: 'decision',
    title: 'Use TofuDB as default storage authority',
    summary: 'Personal default storage uses TofuDB.',
    status: 'active',
    status_reason: null,
    trust: 'owner-stated',
    review_state: 'confirmed',
    revision: 2,
    owner_locked: true,
    created_at: '2026-12-11T00:00:00Z',
    updated_at: '2026-12-11T01:00:00Z',
    superseded_by: null,
    tags: ['storage'],
    related_paths: ['packages/tofu-db/src/lib.rs'],
    recurrence_count: 1,
    author_agent: 'owner',
    body: 'Personal default storage uses TofuDB without Python FFI.',
    ...overrides,
  };
}

function makeSnapshot(
  overrides: Partial<ProjectMemorySnapshotResponse> = {},
): ProjectMemorySnapshotResponse {
  const activeCard = makeCard();
  const pendingCard = makeCard({
    id: 'les-compaction-distilled',
    kind: 'lesson',
    title: 'Always run cargo fmt before landing',
    summary: 'Auto-distilled from online compaction',
    body: 'Run cargo fmt --all -- --check before landing worktree commits.',
    trust: 'inferred',
    review_state: 'pending',
    owner_locked: false,
    revision: 1,
    related_paths: ['missing/deleted_file.rs'],
  });
  const trashedCard = makeCard({
    id: 'ctx-old-note',
    kind: 'context',
    title: 'Deprecated setup note',
    status: 'deleted',
    revision: 3,
  });

  return {
    projectPath: '/workspace/demo',
    initialized: true,
    boundCoordinatorConversationId: 'coord-1',
    counts: {
      active: 2,
      pendingReview: 1,
      inactive: 0,
      rules: 1,
      trash: 1,
      stale: 1,
    },
    manifest: {
      project_uid: 'proj_demo_1234',
      project_name: 'demo',
      git_mode: 'tracked',
      revision: 4,
      content_digest: 'sha256:demo',
      updated_at: '2026-12-11T02:00:00Z',
    },
    state: {
      revision: 1,
      updated_at: '2026-12-11T02:00:00Z',
      updated_by: 'owner',
      objective: 'Ship portable project memory',
      active_focus: ['Wire Coordinator drawer UI'],
      open_threads: ['Verify online compaction sync'],
      blockers: [],
      recent_milestones: [],
      compaction_snapshot: 'Latest episode: wired HTTP routes.',
    },
    rules: [
      {
        key: 'storage.authority',
        value: 'TofuDB is the default personal authority',
        trust: 'owner-stated',
        owner_locked: true,
        revision: 1,
        updated_by: 'owner',
        updated_at: '2026-12-11T01:00:00Z',
      },
    ],
    items: [activeCard, pendingCard],
    trashItems: [trashedCard],
    staleAnchorsById: {
      'les-compaction-distilled': [{ path: 'missing/deleted_file.rs', reason: 'missing' }],
    },
    ...overrides,
  };
}

function makePorts(initial = makeSnapshot()): ProjectMemoryPorts {
  return {
    read: vi.fn(async () => initial),
    mutate: vi.fn(async () => ({ action: 'ok', result: { added: true }, snapshot: initial })),
    sync: vi.fn(async () => ({
      conversationId: 'coord-1',
      report: {
        created_ids: ['dec-synced-1'],
        skipped_tombstoned: 0,
        skipped_duplicate: 0,
        skipped_secret: 0,
        rules_synced: 2,
        rules_skipped_locked: 0,
        state_updated: true,
      },
      snapshot: initial,
    })),
    exportBundle: vi.fn(async () => ({
      bundle: { schema_version: 1, project_uid: 'proj_demo_1234', files: [] },
    })),
    importBundle: vi.fn(async () => ({
      report: {
        project_uid: 'proj_demo_1234',
        items_imported: 1,
        items_updated: 0,
        items_skipped_unchanged: 0,
        items_skipped_tombstoned: 1,
        rules_imported: 1,
        state_imported: true,
      },
      snapshot: initial,
    })),
  };
}

beforeEach(() => {
  document.body.replaceChildren();
});

describe('createProjectMemoryPanel', () => {
  it('loads snapshot, surfaces stale anchors, and confirms pending compaction memories', async () => {
    const ports = makePorts();
    const panel = createProjectMemoryPanel(ports, '/workspace/demo', () => true);
    document.body.append(panel.el);
    await panel.load();

    expect(ports.read).toHaveBeenCalledWith('/workspace/demo', expect.any(AbortSignal));
    expect(panel.el.textContent).toContain('Use TofuDB as default storage authority');
    expect(panel.el.textContent).toContain('projectMemory.staleAnchor: missing/deleted_file.rs');

    // Switch to Pending Review sub-view and confirm the compaction-distilled memory
    const pendingBtn = [...panel.el.querySelectorAll('button')].find((b) =>
      b.textContent?.startsWith('projectMemory.viewPending'),
    )!;
    pendingBtn.click();
    expect(panel.el.textContent).toContain('Always run cargo fmt before landing');
    expect(panel.el.textContent).not.toContain('Use TofuDB as default storage authority');

    const confirmBtn = [...panel.el.querySelectorAll('button')].find(
      (b) => b.textContent === 'projectMemory.confirm',
    )!;
    confirmBtn.click();
    await vi.waitFor(() =>
      expect(ports.mutate).toHaveBeenCalledWith({
        path: '/workspace/demo',
        action: 'confirm',
        id: 'les-compaction-distilled',
        expectedRevision: 1,
        ownerStated: true,
      }),
    );
  });

  it('creates, soft-deletes with CAS revision, restores, and purges cards', async () => {
    const ports = makePorts();
    const panel = createProjectMemoryPanel(ports, '/workspace/demo', () => true);
    document.body.append(panel.el);
    await panel.load();

    // Create a new memory
    const addBtn = [...panel.el.querySelectorAll('button')].find(
      (b) => b.textContent === 'projectMemory.addMemory',
    )!;
    addBtn.click();
    const form = panel.el.querySelector<HTMLFormElement>('.pm-form')!;
    const titleInput = form.querySelector<HTMLInputElement>('input')!;
    const bodyInput = form.querySelector<HTMLTextAreaElement>('textarea')!;
    titleInput.value = 'Keep zero tuning knobs';
    bodyInput.value = 'Follow standing principle #5.';
    form.dispatchEvent(new Event('submit', { cancelable: true }));

    await vi.waitFor(() =>
      expect(ports.mutate).toHaveBeenCalledWith(
        expect.objectContaining({
          path: '/workspace/demo',
          action: 'create',
          title: 'Keep zero tuning knobs',
          body: 'Follow standing principle #5.',
        }),
      ),
    );

    // Soft-delete an active card with expectedRevision CAS
    const deleteBtns = [...panel.el.querySelectorAll('button')].filter(
      (b) => b.textContent === 'projectMemory.delete',
    );
    deleteBtns[0].click();
    await vi.waitFor(() =>
      expect(ports.mutate).toHaveBeenCalledWith(
        expect.objectContaining({
          path: '/workspace/demo',
          action: 'delete',
          id: 'dec-use-tofudb',
          expectedRevision: 2,
        }),
      ),
    );

    // Open Trash sub-view and restore / purge
    const trashBtn = [...panel.el.querySelectorAll('button')].find((b) =>
      b.textContent?.startsWith('projectMemory.viewTrash'),
    )!;
    trashBtn.click();
    expect(panel.el.textContent).toContain('Deprecated setup note');

    const restoreBtn = [...panel.el.querySelectorAll('button')].find(
      (b) => b.textContent === 'projectMemory.restore',
    )!;
    restoreBtn.click();
    await vi.waitFor(() =>
      expect(ports.mutate).toHaveBeenCalledWith({
        path: '/workspace/demo',
        action: 'restore',
        id: 'ctx-old-note',
      }),
    );

    const purgeBtn = [...panel.el.querySelectorAll('button')].find(
      (b) => b.textContent === 'projectMemory.purge',
    )!;
    purgeBtn.click();
    await vi.waitFor(() =>
      expect(ports.mutate).toHaveBeenCalledWith({
        path: '/workspace/demo',
        action: 'purge',
        id: 'ctx-old-note',
      }),
    );
  });

  it('syncs from online Lead, manages STATE.md & RULES.md, and links AGENTS.md', async () => {
    const ports = makePorts();
    const panel = createProjectMemoryPanel(ports, '/workspace/demo', () => true);
    document.body.append(panel.el);
    await panel.load();

    // Sync from online Lead
    const syncBtn = [...panel.el.querySelectorAll('button')].find(
      (b) => b.textContent === 'projectMemory.syncFromLead',
    )!;
    syncBtn.click();
    await vi.waitFor(() => expect(ports.sync).toHaveBeenCalledWith('/workspace/demo'));
    expect(panel.el.textContent).toContain('projectMemory.syncDone:{"created":1,"rules":2}');

    // Link AGENTS.md
    const linkBtn = [...panel.el.querySelectorAll('button')].find(
      (b) => b.textContent === 'projectMemory.linkAgentsMd',
    )!;
    linkBtn.click();
    await vi.waitFor(() =>
      expect(ports.mutate).toHaveBeenCalledWith({
        path: '/workspace/demo',
        action: 'init_agents_link',
      }),
    );

    // Switch to State & Rules sub-view and verify compaction snapshot + rule mutation
    const stateTab = [...panel.el.querySelectorAll('button')].find((b) =>
      b.textContent?.startsWith('projectMemory.viewStateRules'),
    )!;
    stateTab.click();
    expect(panel.el.textContent).toContain('Latest episode: wired HTTP routes.');
    expect(panel.el.textContent).toContain('storage.authority');

    const removeRuleBtn = [...panel.el.querySelectorAll('.pm-rule-row button')][0] as HTMLButtonElement;
    removeRuleBtn.click();
    await vi.waitFor(() =>
      expect(ports.mutate).toHaveBeenCalledWith({
        path: '/workspace/demo',
        action: 'rule',
        op: 'remove',
        key: 'storage.authority',
      }),
    );

    panel.destroy();
  });

  it('preserves unsaved STATE.md draft on 409 error and blocks stale load() from overwriting newer mutation snapshot', async () => {
    let resolveStaleLoad!: (snap: ProjectMemorySnapshotResponse) => void;
    const ports = makePorts();
    const initialSnap = makeSnapshot();
    const updatedSnap = makeSnapshot({
      state: { ...initialSnap.state, revision: 2, objective: 'Updated objective' },
    });
    ports.read = vi.fn()
      .mockResolvedValueOnce(initialSnap)
      .mockImplementationOnce(() => new Promise((r) => { resolveStaleLoad = r; }));
    ports.mutate = vi.fn()
      .mockRejectedValueOnce(new Error('409 revision conflict'))
      .mockResolvedValueOnce({ action: 'state', result: { ok: true }, snapshot: updatedSnap });

    const panel = createProjectMemoryPanel(ports, '/workspace/demo', () => true);
    document.body.append(panel.el);
    await panel.load();

    const stateTab = [...panel.el.querySelectorAll('button')].find((b) =>
      b.textContent?.startsWith('projectMemory.viewStateRules'),
    )!;
    stateTab.click();
    const objArea = panel.el.querySelector<HTMLTextAreaElement>('.pm-state-card textarea')!;
    objArea.value = 'Unsaved owner draft';

    // Trigger failing save: draft MUST survive in place!
    panel.el.querySelector<HTMLFormElement>('.pm-state-card form')!.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => expect(panel.el.querySelector('.pm-feedback')?.textContent).toContain('409 revision conflict'));
    expect(panel.el.querySelector<HTMLTextAreaElement>('.pm-state-card textarea')?.value).toBe('Unsaved owner draft');

    // Start a slow load(), then perform a successful save; stale load settling afterwards must not clobber updatedSnap
    const stalePromise = panel.load();
    panel.el.querySelector<HTMLFormElement>('.pm-state-card form')!.dispatchEvent(new Event('submit', { cancelable: true }));
    await vi.waitFor(() => expect(panel.el.querySelector<HTMLTextAreaElement>('.pm-state-card textarea')?.value).toBe('Updated objective'));
    resolveStaleLoad(initialSnap);
    await stalePromise;
    expect(panel.el.querySelector<HTMLTextAreaElement>('.pm-state-card textarea')?.value).toBe('Updated objective');
    panel.destroy();
  });
});
