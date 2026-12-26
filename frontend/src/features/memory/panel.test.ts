// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import {
  filterMemoryList,
  isMemoryPromotable,
  promoteMemory,
  refreshMemoryList,
  switchMemoryTab,
  type MemoryItem,
} from './panel';

function mountMemoryDom(): void {
  document.body.innerHTML = `
    <div id="memoryModal" class="open">
      <div id="memoryStats"></div>
      <div class="memory-toolbar">
        <div class="memory-tabs">
          <button class="memory-tab active" data-scope="all">All</button>
          <button class="memory-tab" data-scope="project">Project</button>
          <button class="memory-tab" data-scope="global">Global</button>
          <button class="memory-tab memory-tab-promotable" data-scope="promotable">
            <span>Promotable</span>
            <span class="memory-tab-badge" id="memoryPromotableBadge" hidden></span>
          </button>
        </div>
        <input id="memorySearchInput" type="text" value="" />
      </div>
      <div id="memorySearchStatus" hidden></div>
      <div id="memoryList"></div>
      <div id="memoryModalStatus"></div>
    </div>
  `;
}

describe('memory panel hybrid semantic search & 3x graduation UI', () => {
  const sampleMemories: MemoryItem[] = [
    {
      id: 'mem-worktree',
      name: 'git-worktree-isolation',
      description: 'Use isolated git worktrees for parallel tasks',
      body: 'Always create a git worktree under $TMPDIR and symlink node_modules.',
      scope: 'project',
      tags: ['git', 'workflow'],
      enabled: true,
      recurrence_count: 4,
      graduation_proposal: 'Lesson recurred 4 times; promote to SKILL.md or work_rule.',
    },
    {
      id: 'mem-simple',
      name: 'style-tokens',
      description: 'Avoid hardcoded hex values',
      body: 'Use semantic design tokens across all CSS stylesheets.',
      scope: 'global',
      tags: ['css'],
      enabled: true,
      recurrence_count: 1,
    },
  ];

  let listMock: ReturnType<typeof vi.fn>;
  let searchMock: ReturnType<typeof vi.fn>;
  let promoteMock: ReturnType<typeof vi.fn>;
  let confirmMock: ReturnType<typeof vi.fn>;
  let refreshPrefsMock: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    mountMemoryDom();
    listMock = vi.fn().mockResolvedValue({ memories: structuredClone(sampleMemories) });
    searchMock = vi.fn().mockResolvedValue({
      query: 'symlink',
      mode: 'hybrid',
      count: 1,
      memories: [
        {
          ...sampleMemories[0],
          score: 0.91,
          bm25_score: 4.2,
          vector_score: 0.87,
          matched_terms: ['symlink', 'worktree'],
        },
      ],
    });
    promoteMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => ({
        promoted: true,
        memory_id: 'mem-worktree',
        target: 'work_rule',
        memory: {
          ...sampleMemories[0],
          graduation_proposal: undefined,
          promoted_to: { target: 'work_rule', artifact: { kind: 'work_rule' }, promoted_at_ms: 1700000000000 },
          promoted_at_ms: 1700000000000,
        },
      }),
    });
    confirmMock = vi.fn().mockResolvedValue(true);
    refreshPrefsMock = vi.fn();

    const reg = featureRegistry as unknown as Record<string, unknown>;
    reg.Api = {
      memory: {
        list: listMock,
        search: searchMock,
        get: vi.fn(),
        toggle: vi.fn(),
        remove: vi.fn(),
        create: vi.fn(),
        promote: promoteMock,
      },
    };
    reg.t = (key: string, values?: Record<string, unknown>) => {
      if (!values) return key;
      return `${key}:${JSON.stringify(values)}`;
    };
    reg.showConfirm = confirmMock;
    reg.refreshPreferences = refreshPrefsMock;
    reg.debugLog = vi.fn();
  });

  it('detects promotable memories and shows recurrence badge + promotable filter tab count', async () => {
    expect(isMemoryPromotable(sampleMemories[0])).toBe(true);
    expect(isMemoryPromotable(sampleMemories[1])).toBe(false);

    await refreshMemoryList('all', 'memoryList');
    const badge = document.getElementById('memoryPromotableBadge')!;
    expect(badge.hidden).toBe(false);
    expect(badge.textContent).toBe('1');

    const cards = document.querySelectorAll('.memory-card');
    expect(cards).toHaveLength(2);
    expect(cards[0].querySelector('.memory-recurrence-badge')?.textContent).toBe('4×');
    expect(cards[0].querySelectorAll('.memory-promote-btn')).toHaveLength(3);

    // Filter to promotable tab -> only the 4x item appears
    switchMemoryTab('promotable');
    await vi.waitFor(() => {
      expect(document.querySelectorAll('.memory-card')).toHaveLength(1);
    });
    expect(document.querySelector('.memory-card')?.getAttribute('data-id')).toBe('mem-worktree');
  });

  it('calls GET /api/v4/memory/search for hybrid search and renders BM25/Vector badges + highlighted body snippet', async () => {
    await refreshMemoryList('all', 'memoryList');
    filterMemoryList('symlink');

    await vi.waitFor(() => {
      expect(searchMock).toHaveBeenCalledWith(
        { q: 'symlink', scope: 'all' },
        expect.objectContaining({ signal: expect.any(AbortSignal) }),
      );
      expect(document.querySelectorAll('.memory-card')).toHaveLength(1);
    });

    const status = document.getElementById('memorySearchStatus')!;
    expect(status.hidden).toBe(false);
    expect(status.textContent).toContain('memory.searchModeHybrid');

    const card = document.querySelector('.memory-card')!;
    expect(card.querySelector('.memory-hit-badge.is-bm25')).not.toBeNull();
    expect(card.querySelector('.memory-hit-badge.is-vector')).not.toBeNull();
    const snippet = card.querySelector('.memory-search-snippet')!;
    expect(snippet.querySelector('mark.memory-highlight')?.textContent?.toLowerCase()).toBe('worktree');
    expect(snippet.textContent).toContain('symlink');
  });

  it('promotes a 3x memory with custom confirmation, updates card badge, and refreshes preferences', async () => {
    await refreshMemoryList('all', 'memoryList');
    await promoteMemory('mem-worktree', 'work_rule');

    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(promoteMock).toHaveBeenCalledWith('mem-worktree', { target: 'work_rule' });
    expect(refreshPrefsMock).toHaveBeenCalledTimes(1);

    const card = document.querySelector('.memory-card[data-id="mem-worktree"]')!;
    expect(card.querySelector('.memory-promoted-badge')).not.toBeNull();
    expect(card.querySelector('.memory-graduation-bar')).toBeNull();
    expect(document.getElementById('memoryPromotableBadge')!.hidden).toBe(true);
  });

  it('renders expanded memory body via sanitized renderMarkdown and never raw marked.parse', async () => {
    const { toggleMemoryBody } = await import('./panel');
    const reg = featureRegistry as unknown as Record<string, unknown>;
    const rawMarked = vi.fn(() => '<img src=x onerror=alert(1)>');
    const safeRender = vi.fn(() => '<p>safe rendered</p>');
    reg.marked = { parse: rawMarked };
    reg.renderMarkdown = safeRender;

    await refreshMemoryList('all', 'memoryList');
    const card = document.querySelector<HTMLElement>('.memory-card[data-id="mem-worktree"]')!;
    const header = card.querySelector<HTMLElement>('.memory-card-header')!;
    await toggleMemoryBody(header);
    expect(rawMarked).not.toHaveBeenCalled();
    expect(safeRender).toHaveBeenCalledWith(sampleMemories[0].body, { escapeRawHtml: true });
    const inner = card.querySelector<HTMLElement>('.memory-card-body-inner')!;
    expect(inner.querySelector('script')).toBeNull();
    expect(inner.querySelector('img')).toBeNull();
    expect(inner.textContent).toContain('safe rendered');
  });
});
