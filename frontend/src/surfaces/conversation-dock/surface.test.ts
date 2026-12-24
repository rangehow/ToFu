// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { AgentDockItem } from '../../agent-sidebar-dock';
import {
  DOCK_STORAGE_COLLAPSED_KEY,
  DOCK_STORAGE_WIDTH_KEY,
  DOCK_WIDTH_DEFAULT,
  DOCK_WIDTH_MAX,
  DOCK_WIDTH_MIN,
  hasTurnWorkingFactsEvidence,
  mountConversationDock,
  projectConversationDock,
  type DockProjectionInput,
} from './index';

function baseInput(overrides: Partial<DockProjectionInput> = {}): DockProjectionInput {
  return {
    convId: 'conv-1',
    convTitle: 'Test Session',
    turns: [],
    ...overrides,
  };
}

describe('projectConversationDock', () => {
  it('stays minimal and graceful when no usage or cost data exists yet', () => {
    const model = projectConversationDock(baseInput({
      turns: [
        {
          turnId: 't-user-1',
          actor: 'human',
          status: 'completed',
          projection: {
            content: 'Hello',
            contextSnapshot: {
              blockId: 'turn-context',
              snapshot: { model: 'claude-sonnet-4.6', depth: 'high', tools: [{ label: 'Search', tone: 'search' }] },
            },
          },
        },
        {
          turnId: 't-asst-1',
          actor: 'assistant',
          status: 'completed',
          projection: { content: 'Hi there' },
        },
      ],
      modelLabel: (id) => (id === 'claude-sonnet-4.6' ? 'Claude Sonnet 4.6' : id),
    }));

    expect(model.richMode).toBe(false);
    expect(model.telemetry.modelLabel).toBe('Claude Sonnet 4.6');
    expect(model.telemetry.depth).toBe('high');
    expect(model.telemetry.hasUsage).toBe(false);
    expect(model.telemetry.hasCost).toBe(false);
    expect(model.telemetry.inputTokens).toBeNull();
    expect(model.telemetry.costUsd).toBeNull();
    expect(model.telemetry.costCny).toBeNull();
    expect(model.execution.totalCount).toBe(0);
    expect(model.deliverables.items).toHaveLength(0);
    expect(model.context.tools).toHaveLength(1);
    expect(model.context.workingFactsCount).toBe(0);
    expect(model.context.staleWorkingFactsCount).toBe(0);
  });

  it('tracks working facts counts and turn evidence without showing clutter on ordinary turns', () => {
    const ordinary = projectConversationDock(baseInput({
      turns: [{ turnId: 'a-1', actor: 'assistant', status: 'completed', projection: { content: 'Hello!' } }],
    }));
    expect(ordinary.context.workingFactsCount).toBe(0);
    expect(ordinary.context.staleWorkingFactsCount).toBe(0);

    const withToolEvidence = [
      {
        turnId: 'a-2',
        actor: 'assistant',
        status: 'completed',
        projection: {
          toolRounds: [{ calls: [{ name: 'record_working_fact' }] }],
        },
      },
    ];
    expect(hasTurnWorkingFactsEvidence(withToolEvidence)).toBe(true);
    expect(projectConversationDock(baseInput({ turns: withToolEvidence })).context.workingFactsCount).toBe(1);
    // Explicit authoritative server count overrides the turn heuristic
    expect(
      projectConversationDock(baseInput({ turns: withToolEvidence, workingFactsCount: 0 })).context.workingFactsCount,
    ).toBe(0);
    expect(
      projectConversationDock(baseInput({ workingFactsCount: 4, staleWorkingFactsCount: 2 })).context,
    ).toMatchObject({ workingFactsCount: 4, staleWorkingFactsCount: 2 });
  });

  it('aggregates tokens, USD/CNY cost, context watermark, todos, agents, commands, deliverables and citations', () => {
    const stopSpy = vi.fn().mockResolvedValue(true);
    const agent: AgentDockItem = {
      key: 'agent-1',
      name: 'worker-alpha',
      status: 'running',
      statusLabel: 'Running',
      roundCount: 4,
      objective: 'Audit CSS tokens across themes',
      stop: stopSpy,
      render: async () => '<div class="sw-a-body">Live detail</div>',
    };
    const finishedAgent: AgentDockItem = {
      key: 'agent-2',
      name: 'worker-beta',
      status: 'completed',
      statusLabel: 'Done',
      roundCount: 2,
      objective: 'Verify i18n keys',
      render: async () => '<div class="sw-a-body">Done</div>',
    };

    const model = projectConversationDock(baseInput({
      turns: [
        {
          turnId: 'u1',
          actor: 'human',
          status: 'completed',
          projection: {
            content: 'Build slide deck and update code',
            convRefs: [{ id: 'prev-conv-1234', title: 'Prior Spec' }],
            contextSnapshot: {
              blockId: 'turn-context',
              snapshot: {
                model: 'gpt-5.4',
                depth: 'xhigh',
                modes: [{ label: 'Autopilot', tone: 'mode' }],
                tools: [{ label: 'Search', tone: 'search' }, { label: 'Code Exec', tone: 'code' }],
              },
            },
          },
        },
        {
          turnId: 'a1',
          actor: 'assistant',
          status: 'completed',
          projection: {
            model: 'gpt-5.4',
            providerId: 'openai',
            usage: {
              prompt_tokens: 12000,
              completion_tokens: 1800,
              cache_read_tokens: 9600,
              reasoning_tokens: 600,
            },
            cost: {
              costUsd: 0.042,
              costCny: 0.302,
              cacheSavingsCny: 0.115,
            },
            todoState: {
              todos: [
                { content: 'Reproduce live bug', status: 'completed' },
                { content: 'Redesign dock', status: 'in_progress' },
                { content: 'Verify screenshots', status: 'pending' },
              ],
            },
            fileChanges: [
              { path: 'frontend/src/application.ts', action: 'modified', additions: 42, deletions: 3 },
            ],
            citations: [
              { title: 'W3C ARIA Separator Pattern', url: 'https://www.w3.org/WAI/ARIA/apg/' },
            ],
          },
        },
      ],
      contextMeter: {
        used: 48000,
        limit: 200000,
        known: true,
        pct: 24,
        zone: 'ok',
        compactions: 2,
        hasHistory: true,
      },
      agents: [agent, finishedAgent],
      commands: [{ command_id: 'cmd-1', command: 'cargo test -p tofu-front-host', status: 'running', elapsed_s: 34 }],
      cinemaSnapshot: {
        conv_id: 'conv-1',
        spend: { total_usd: 0.15 },
        slides: [{ name: 'Q4_Deck.pptx', path: 'slides/Q4_Deck.pptx', kind: 'slides', editable: true, slide_count: 12 }],
        latest_video: 'video/final.mp4',
        latest_video_vtt: 'video/final.vtt',
      },
      cinemaFileUrl: (cid, p) => `/api/motion/${cid}/${p}`,
      publishedArtifacts: [
        { id: 'art-1', title: 'Architecture.md', format: 'markdown', source_ref: { path: 'docs/Architecture.md' }, version: 2 },
      ],
      projectState: {
        active: true,
        path: '/repo/ToFu',
        gitBranch: 'feat/conversation-dock',
        gitBranches: [{ path: '/repo/ToFu', branch: 'feat/conversation-dock' }],
        fileCount: 410,
      },
      memoryEnabled: true,
      resourceSummary: '12/14 ready',
      resourceTone: 'ready',
      hasProjectBrain: true,
    }));

    expect(model.richMode).toBe(true);
    expect(model.hasLiveWork).toBe(true);
    expect(model.activityBadge).toBe(2); // 1 running agent + 1 bg command
    expect(model.telemetry.hasUsage).toBe(true);
    expect(model.telemetry.totalInputTokens).toBe(12000);
    expect(model.telemetry.outputTokens).toBe(1800);
    expect(model.telemetry.cacheReadTokens).toBe(9600);
    expect(model.telemetry.cacheHitPct).toBe(80);
    expect(model.telemetry.thinkingTokens).toBe(600);
    expect(model.telemetry.costUsd).toBeCloseTo(0.042, 4);
    expect(model.telemetry.costCny).toBeCloseTo(0.302, 4);
    expect(model.telemetry.cacheSavingsCny).toBeCloseTo(0.115, 4);
    expect(model.telemetry.contextPct).toBe(24);
    expect(model.execution.checklist?.done).toBe(1);
    expect(model.execution.checklist?.total).toBe(3);
    expect(model.execution.activeAgents).toHaveLength(1);
    expect(model.execution.finishedAgents).toHaveLength(1);
    expect(model.execution.commands).toHaveLength(1);
    expect(model.deliverables.counts).toEqual({ all: 4, slides: 1, media: 1, docs: 1, files: 1 });
    expect(model.context.roots[0]).toMatchObject({ path: '/repo/ToFu', branch: 'feat/conversation-dock' });
    expect(model.context.citations.length).toBe(2);
  });

  it('reads flat persisted contextSnapshot without a nested snapshot wrapper', () => {
    const model = projectConversationDock(baseInput({
      convId: 'conv-flat',
      turns: [
        {
          turnId: 't-u',
          actor: 'human',
          projection: {
            contextSnapshot: {
              model: 'claude-opus-4-6',
              depth: 'high',
              tools: [{ id: 'search', label: 'Search' }],
              roots: [{ path: '/repo/ToFu', short: 'repo/ToFu', readOnly: false }],
            },
          },
        },
      ],
    }));
    expect(model.telemetry.modelId).toBe('claude-opus-4-6');
    expect(model.telemetry.depth).toBe('high');
    expect(model.context.roots[0]?.path).toBe('/repo/ToFu');
    expect(model.context.tools.length).toBe(1);
  });

  it('attributes OAuth subscription equivalent value separately from API cash spend with account label and zero NaN', () => {
    const model = projectConversationDock(baseInput({
      convId: 'conv-oauth-codex',
      turns: [
        {
          turnId: 't-codex-1',
          actor: 'assistant',
          status: 'completed',
          projection: {
            model: 'gpt-6.2-sol',
            providerId: 'oauth_codex',
            usage: {
              prompt_tokens: 10000,
              completion_tokens: 1200,
              cache_read_tokens: 8000,
              reasoning_tokens: 450,
              _dispatch: {
                provider_id: 'oauth_codex',
                subscription_provider: 'codex',
                account_id: 'oa_11223344',
                account_label: 'Work Pro',
              },
            },
            cost: { costUsd: 0.08, costCny: 0.58, cacheSavingsCny: 0.22 },
            apiRounds: [
              {
                round: 1,
                providerId: 'oauth_codex',
                subscriptionProvider: 'codex',
                accountId: 'oa_11223344',
                usage: {
                  prompt_tokens: 10000,
                  completion_tokens: 1200,
                  cache_read_tokens: 8000,
                  reasoning_tokens: 450,
                  _dispatch: {
                    subscription_provider: 'codex',
                    account_label: 'Work Pro',
                  },
                },
              },
            ],
          },
        },
      ],
    }));

    expect(model.telemetry.subscriptionProvider).toBe('codex');
    expect(model.telemetry.accountLabel).toBe('Work Pro');
    expect(model.telemetry.isSubscriptionOnly).toBe(true);
    expect(model.telemetry.subscriptionCostCny).toBeCloseTo(0.58, 4);
    expect(model.telemetry.apiCashCostCny).toBeNull();
    expect(model.telemetry.cacheHitPct).toBe(80);
    expect(model.telemetry.thinkingTokens).toBe(450);
  });
});

describe('mountConversationDock surface', () => {
  let host: HTMLElement;

  beforeEach(() => {
    window.localStorage.clear();
    host = document.createElement('aside');
    host.id = 'convDock';
    document.body.appendChild(host);
  });

  afterEach(() => {
    host.remove();
    document.documentElement.style.removeProperty('--conv-dock-w');
    document.body.className = '';
  });

  it('mounts with provenance, filters deliverables, expands agent details, resizes via keyboard, and disposes cleanly', async () => {
    const onClose = vi.fn();
    const onOpenInspector = vi.fn();
    const onCompactContext = vi.fn();
    const onOpenSlideStudio = vi.fn();
    const onOpenVideoTheater = vi.fn();
    const onOpenArtifact = vi.fn();
    const onWidthChange = vi.fn();
    const stopSpy = vi.fn().mockResolvedValue(true);

    const agent: AgentDockItem = {
      key: 'a-live',
      name: 'researcher',
      status: 'running',
      statusLabel: 'Running',
      roundCount: 2,
      objective: 'Check contract schema',
      stop: stopSpy,
      render: async () => '<p class="detail-body">Tool call receipt</p>',
    };

    const ctrl = mountConversationDock(host, {
      translate: (key, vars) => (vars?.count !== undefined ? `${key}:${vars.count}` : key),
      readProjectionInput: () => baseInput({
        turns: [
          {
            turnId: 'u-1',
            actor: 'human',
            status: 'completed',
            projection: { content: 'Go', contextSnapshot: { blockId: 'turn-context', snapshot: { model: 'opus' } } },
          },
          {
            turnId: 'a-1',
            actor: 'assistant',
            status: 'completed',
            projection: {
              usage: { prompt_tokens: 4000, completion_tokens: 500, cache_read_tokens: 2000 },
              cost: { costUsd: 0.02, costCny: 0.145 },
              fileChanges: [{ path: 'src/app.ts', action: 'modified', additions: 10, deletions: 2 }],
            },
          },
        ],
        contextMeter: { used: 4000, limit: 100000, known: true, pct: 4, zone: 'ok', compactions: 1, hasHistory: true },
        cinemaSnapshot: {
          conv_id: 'conv-1',
          slides: [{ name: 'Intro.pptx', path: 'Intro.pptx', kind: 'slides', editable: true, slide_count: 5 }],
          latest_video: 'clip.mp4',
        },
        cinemaFileUrl: (cid, p) => `/f/${cid}/${p}`,
        publishedArtifacts: [{ id: 'art-9', title: 'Report.md', format: 'markdown' }],
      }),
      readAgents: () => [agent],
      onClose,
      onWidthChange,
      onOpenInspector,
      onCompactContext,
      onOpenSlideStudio,
      onOpenVideoTheater,
      onOpenArtifact,
    });

    ctrl.setOpen(true);

    expect(host.dataset.surface).toBe('conversation-dock');
    expect(host.dataset.surfaceOwner).toBe('frontend/src/surfaces/conversation-dock/index.ts');

    // Slide Studio + Video Theater + Artifact buttons work
    const slideBtn = Array.from(host.querySelectorAll('button')).find((b) => b.textContent?.includes('convDock.openSlideStudio'));
    slideBtn?.click();
    expect(onOpenSlideStudio).toHaveBeenCalledWith('Intro.pptx', 'conv-1');

    const videoBtn = Array.from(host.querySelectorAll('button')).find((b) => b.textContent?.includes('convDock.openVideoTheater'));
    videoBtn?.click();
    expect(onOpenVideoTheater).toHaveBeenCalledTimes(1);

    // Filter deliverables to Docs only
    const docsTab = Array.from(host.querySelectorAll<HTMLButtonElement>('[role="tab"]'))
      .find((b) => b.textContent?.includes('convDock.filterDocs'));
    docsTab?.click();
    expect(host.querySelectorAll('.cd-asset')).toHaveLength(1);
    const previewBtn = host.querySelector<HTMLButtonElement>('.cd-asset button');
    previewBtn?.click();
    expect(onOpenArtifact).toHaveBeenCalledWith('art-9');

    // Expand agent detail asynchronously
    const inspectAgentBtn = host.querySelector<HTMLButtonElement>('.cd-agent .cd-icon-btn');
    inspectAgentBtn?.click();
    await new Promise((r) => setTimeout(r, 10));
    expect(host.querySelector('.cd-agent__detail .detail-body')?.textContent).toBe('Tool call receipt');

    // Keyboard resize & bounds clamping
    const sep = host.querySelector<HTMLElement>('[role="separator"]')!;
    sep.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true }));
    expect(ctrl.getWidth()).toBe(DOCK_WIDTH_DEFAULT + 16);
    expect(window.localStorage.getItem(DOCK_STORAGE_WIDTH_KEY)).toBe(String(DOCK_WIDTH_DEFAULT + 16));
    expect(onWidthChange).toHaveBeenCalledWith(DOCK_WIDTH_DEFAULT + 16);

    sep.dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true }));
    expect(ctrl.getWidth()).toBe(DOCK_WIDTH_DEFAULT);

    // Collapse section persists preference
    const telemetryToggle = host.querySelector<HTMLButtonElement>('[data-part="telemetry"] .cd-card__toggle')!;
    telemetryToggle.click();
    expect(JSON.parse(window.localStorage.getItem(DOCK_STORAGE_COLLAPSED_KEY) || '{}').telemetry).toBe(true);

    // Inspector & Compact triggers
    const inspectorBtn = host.querySelector<HTMLButtonElement>('.cd-inspector-btn')!;
    inspectorBtn.click();
    expect(onOpenInspector).toHaveBeenCalledTimes(1);

    // Clamp width invariants
    expect(DOCK_WIDTH_MIN).toBeLessThan(DOCK_WIDTH_DEFAULT);
    expect(DOCK_WIDTH_DEFAULT).toBeLessThan(DOCK_WIDTH_MAX);

    ctrl.dispose();
    expect(host.dataset.surface).toBeUndefined();
    expect(host.children).toHaveLength(0);
  });

  it('hides working-facts chip on ordinary chats and renders it with badge only when active or stale facts exist', async () => {
    const onOpenWorkingFacts = vi.fn();
    let summary = { total: 0, stale: 0 };
    const loadWorkingFactsSummary = vi.fn(async (_convId: string, _signal: AbortSignal) => summary);
    let turns = [
      { turnId: 'u-1', actor: 'human', status: 'completed', projection: { content: '你好' } },
      { turnId: 'a-1', actor: 'assistant', status: 'completed', projection: { content: '你好！有什么可以帮你的？' } },
    ];

    const ctrl = mountConversationDock(host, {
      translate: (key) => key,
      readProjectionInput: () => baseInput({ turns }),
      onClose: vi.fn(),
      onOpenWorkingFacts,
      loadWorkingFactsSummary,
    });

    // Closed dock should not issue network fetches
    expect(loadWorkingFactsSummary).not.toHaveBeenCalled();

    ctrl.setOpen(true);
    await new Promise((r) => setTimeout(r, 10));
    expect(loadWorkingFactsSummary).toHaveBeenCalledTimes(1);
    expect(host.querySelector('[data-part="working-facts"]')).toBeNull();

    // New turn arrives and backend reports 3 active working facts (0 stale)
    summary = { total: 3, stale: 0 };
    turns = [
      ...turns,
      { turnId: 'a-2', actor: 'assistant', status: 'completed', projection: { content: 'Recorded' } },
    ];
    ctrl.refresh();
    await new Promise((r) => setTimeout(r, 10));
    const chip = host.querySelector<HTMLButtonElement>('[data-part="working-facts"]');
    expect(chip).not.toBeNull();
    expect(chip?.classList.contains('cd-chip-btn--warn')).toBe(false);
    expect(chip?.querySelector('.cd-chip-badge')?.textContent?.trim()).toBe('3');
    chip?.click();
    expect(onOpenWorkingFacts).toHaveBeenCalledWith('conv-1');

    // Stale facts surface a subtle warning badge
    summary = { total: 3, stale: 1 };
    ctrl.refresh();
    await new Promise((r) => setTimeout(r, 10));
    const warnChip = host.querySelector<HTMLButtonElement>('[data-part="working-facts"]');
    expect(warnChip?.classList.contains('cd-chip-btn--warn')).toBe(true);
    expect(warnChip?.querySelector('.cd-chip-badge--warn')?.textContent?.trim()).toBe('1');

    ctrl.dispose();
  });

  it('aborts in-flight working-facts summary loads cleanly on dispose', () => {
    let observedSignal: AbortSignal | null = null;
    const ctrl = mountConversationDock(host, {
      translate: (key) => key,
      readProjectionInput: () => baseInput({
        turns: [{ turnId: 'a-1', actor: 'assistant', status: 'completed', projection: { content: 'Hi' } }],
      }),
      onClose: vi.fn(),
      loadWorkingFactsSummary: (_convId, signal) => {
        observedSignal = signal;
        return new Promise(() => { /* never settles */ });
      },
    });

    ctrl.setOpen(true);
    expect(observedSignal).not.toBeNull();
    expect(observedSignal!.aborted).toBe(false);
    ctrl.dispose();
    expect(observedSignal!.aborted).toBe(true);
  });
});
