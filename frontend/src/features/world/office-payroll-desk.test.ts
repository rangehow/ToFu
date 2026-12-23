// @vitest-environment jsdom
/** Integration specs for Living Office Payroll, Harness Telemetry, Interactive Facilities,
 * Owner Command Desk, and full in-office docked Session parity (without leaving #/world). */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { BackgroundActivitySnapshot } from '../../background-activity-presentation';
import { createAttentionStore } from '../../core/attention-store';
import { mountWorld, type WorldShell } from './app';
import type { CatalogConversation, WorldLive } from './live';
import type { OfficePayroll } from './payroll';
import type { OpenTarget } from './scene';
import { fixtureLive, type FixtureSnapshot } from './preview/fixture';
import {
  LEAD, PROJECT, REPORTER, assignmentReported, memberRunning, progressOverdue, reportProgress, reporterBusy, teamPage,
} from './testing/recorded';

let openTarget: (target: OpenTarget) => void = () => {};
const officeMocks = {
  popWage: vi.fn(),
  zoomIn: vi.fn(),
  zoomOut: vi.fn(),
  resetView: vi.fn(),
  setMotionPaused: vi.fn(),
  select: vi.fn(),
  enterRoom: vi.fn(),
  exitRoom: vi.fn(),
  setFloor: vi.fn(),
  mode: { kind: 'map', floor: 0 } as { kind: 'map'; floor?: number } | { kind: 'room'; key: string },
};

vi.mock('./office', () => ({
  createOffice: (ports: { open(target: OpenTarget): void }) => {
    openTarget = ports.open;
    return {
      element: document.createElement('div'),
      update: () => {},
      walk: () => {},
      select: officeMocks.select,
      restoreFocus: () => {},
      resize: () => {},
      setInsets: () => {},
      destroy: () => {},
      documentCounts: () => ({ reports: 1, deliverables: 0 }),
      popWage: officeMocks.popWage,
      zoomIn: officeMocks.zoomIn,
      zoomOut: officeMocks.zoomOut,
      resetView: officeMocks.resetView,
      setMotionPaused: officeMocks.setMotionPaused,
      isMotionPaused: () => false,
      viewMode: () => officeMocks.mode,
      enterRoom: (key: string) => { officeMocks.mode = { kind: 'room', key }; officeMocks.enterRoom(key); },
      exitRoom: () => { officeMocks.mode = { kind: 'map', floor: 0 }; officeMocks.exitRoom(); },
      setFloor: (floor: number) => { officeMocks.mode = { kind: 'map', floor }; officeMocks.setFloor(floor); },
    };
  },
}));

const NOW = 1794533400000;

function makePayroll(leadCostCny: number, personalCostCny = 4.2): OfficePayroll {
  return {
    contract: 'tofu.office-payroll/v1',
    date: '2026-11-13',
    usdToCny: 7.2,
    partial: false,
    company: {
      costUsd: (leadCostCny + personalCostCny) / 7.2,
      costCny: leadCostCny + personalCostCny,
      cacheSavingsUsd: 0.4,
      cacheSavingsCny: 2.88,
      inputTokens: 45_000,
      outputTokens: 12_000,
      cacheReadTokens: 90_000,
      cacheWriteTokens: 0,
      thinkingTokens: 3_000,
      totalTokens: 150_000,
      cacheHitRate: 0.66,
      turns: 5,
      apiRounds: 14,
      activeConversations: 2,
    },
    departments: [
      {
        key: PROJECT,
        kind: 'project',
        coordinatorId: LEAD,
        costUsd: leadCostCny / 7.2,
        costCny: leadCostCny,
        cacheSavingsUsd: 0.4,
        cacheSavingsCny: 2.88,
        inputTokens: 40_000,
        outputTokens: 10_000,
        cacheReadTokens: 90_000,
        cacheWriteTokens: 0,
        thinkingTokens: 3_000,
        totalTokens: 143_000,
        cacheHitRate: 0.69,
        turns: 3,
        apiRounds: 10,
        staffCount: 1,
        primaryModel: 'claude-sonnet-4',
        models: [
          {
            model: 'claude-sonnet-4',
            costUsd: leadCostCny / 7.2,
            costCny: leadCostCny,
            tokens: 143_000,
            rounds: 10,
          },
        ],
        staff: [
          {
            conversationId: LEAD,
            title: 'ToFu Lead',
            isLead: true,
            costUsd: leadCostCny / 7.2,
            costCny: leadCostCny,
            cacheSavingsCny: 2.88,
            inputTokens: 40_000,
            outputTokens: 10_000,
            cacheReadTokens: 90_000,
            cacheWriteTokens: 0,
            thinkingTokens: 3_000,
            totalTokens: 143_000,
            turns: 3,
            apiRounds: 10,
            primaryModel: 'claude-sonnet-4',
          },
        ],
      },
      {
        key: '__personal__',
        kind: 'personal',
        coordinatorId: null,
        costUsd: personalCostCny / 7.2,
        costCny: personalCostCny,
        cacheSavingsUsd: 0,
        cacheSavingsCny: 0,
        inputTokens: 5_000,
        outputTokens: 2_000,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        thinkingTokens: 0,
        totalTokens: 7_000,
        cacheHitRate: 0,
        turns: 2,
        apiRounds: 4,
        staffCount: 1,
        primaryModel: 'gpt-5',
        models: [
          {
            model: 'gpt-5',
            costUsd: personalCostCny / 7.2,
            costCny: personalCostCny,
            tokens: 7_000,
            rounds: 4,
          },
        ],
        staff: [
          {
            conversationId: 'conv-personal-1',
            title: 'Morning notes',
            isLead: false,
            costUsd: personalCostCny / 7.2,
            costCny: personalCostCny,
            cacheSavingsCny: 0,
            inputTokens: 5_000,
            outputTokens: 2_000,
            cacheReadTokens: 0,
            cacheWriteTokens: 0,
            thinkingTokens: 0,
            totalTokens: 7_000,
            turns: 2,
            apiRounds: 4,
            primaryModel: 'gpt-5',
          },
        ],
      },
    ],
  };
}

function makeSnapshot(): FixtureSnapshot {
  return {
    capturedAt: NOW,
    teams: [
      {
        kind: 'project',
        key: PROJECT,
        name: 'tofu',
        color: '#58b7a8',
        leadId: LEAD,
        order: 0,
        team: teamPage(memberRunning, reporterBusy),
        assignments: [assignmentReported],
        progress: progressOverdue,
        reports: reportProgress,
        questionTurns: [],
      },
    ],
  };
}

const CONVERSATIONS: CatalogConversation[] = [
  {
    id: 'conv-personal-1',
    title: 'Morning notes',
    updatedAt: NOW - 120_000,
    folderId: null,
    projectPath: '',
    coordinatorId: '',
    busy: false,
    messageCount: 6,
    model: 'gpt-5',
  },
  {
    id: LEAD,
    title: 'ToFu Lead',
    updatedAt: NOW - 30_000,
    folderId: 'f1',
    projectPath: PROJECT,
    coordinatorId: '',
    busy: true,
    messageCount: 42,
    model: 'claude-sonnet-4',
  },
];

const ACTIVITY: BackgroundActivitySnapshot = {
  backgroundCommands: [
    {
      cmd_id: 'cmd-1',
      conv_id: REPORTER,
      conv_title: 'Worker Reporter',
      label: 'cargo test -p tofu-front-host',
      status: 'running',
      started_at: NOW - 60_000,
    },
  ],
  swarms: [
    {
      swarm_id: 'sw-1',
      conv_id: LEAD,
      conv_title: 'ToFu Lead',
      title: 'Payroll Verification Swarm',
      round: 2,
      agents: [
        { id: 'a1', status: 'running' },
        { id: 'a2', status: 'running' },
        { id: 'a3', status: 'pending' },
      ],
    },
  ],
};

describe('living office payroll, command desk & docked session parity', () => {
  const frames: FrameRequestCallback[] = [];
  const paint = () => { for (const frame of frames.splice(0)) frame(0); };
  let root: HTMLElement;
  let live: WorldLive;
  let readPayrollSpy: ReturnType<typeof vi.fn<(date?: string) => void>>;
  let readConversationsSpy: ReturnType<typeof vi.fn<() => void>>;
  let readActivitySpy: ReturnType<typeof vi.fn<() => void>>;
  let notifyLive: () => void = () => {};
  let shell: WorldShell;
  let dockSpy: ReturnType<typeof vi.fn<(mode: string) => void>>;
  let suspendSpy: ReturnType<typeof vi.fn<(suspended: boolean) => void>>;
  let openDockedSpy: ReturnType<typeof vi.fn<(id: string, turn: unknown) => void>>;
  let openConvSpy: ReturnType<typeof vi.fn<(id: string, turn: unknown) => void>>;
  let startNewChatSpy: ReturnType<typeof vi.fn<() => void>>;
  let setWideSpy: ReturnType<typeof vi.fn<(wide: boolean) => void>>;
  let world: ReturnType<typeof mountWorld>;

  beforeEach(() => {
    frames.length = 0;
    vi.clearAllMocks();
    officeMocks.mode = { kind: 'map', floor: 0 };
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => frames.push(cb));
    vi.stubGlobal('cancelAnimationFrame', () => {});
    readPayrollSpy = vi.fn<(date?: string) => void>();
    readConversationsSpy = vi.fn<() => void>();
    readActivitySpy = vi.fn<() => void>();
    dockSpy = vi.fn<(mode: string) => void>();
    suspendSpy = vi.fn<(suspended: boolean) => void>();
    openDockedSpy = vi.fn<(id: string, turn: unknown) => void>();
    openConvSpy = vi.fn<(id: string, turn: unknown) => void>();
    startNewChatSpy = vi.fn<() => void>();
    setWideSpy = vi.fn<(wide: boolean) => void>();
    shell = {
      openConversation: (id, turn) => openConvSpy(id, turn),
      openQuestion: () => {},
      setChatSuspended: suspended => suspendSpy(suspended),
      openDockedConversation: (id, turn) => openDockedSpy(id, turn),
      openDockedQuestion: () => {},
      startNewChat: () => startNewChatSpy(),
      setDockWide: wide => setWideSpy(wide),
      openSettings: () => {},
      openCommandPalette: () => {},
      openMyDay: () => {},
      openPaper: () => {},
      openResources: () => {},
      openProjectBrain: () => {},
      toggleDebug: () => {},
      createProject: () => {},
      downloadUrl: id => `/api/artifacts/${id}/download`,
      answerPorts: () => undefined,
      confirmDefault: async () => {},
      dock: mode => dockSpy(mode),
      classic: () => {},
      push: null,
    };
    root = document.createElement('div');
    document.body.append(root);
    world = mountWorld(root, shell, {
      now: () => NOW,
      live: onChange => {
        notifyLive = onChange;
        const base = fixtureLive(makeSnapshot(), onChange);
        base.state.payroll = makePayroll(12.5);
        base.state.payrollStatus = 'ready';
        base.state.payrollDate = '2026-11-13';
        base.state.activity = ACTIVITY;
        base.state.conversations = CONVERSATIONS;
        base.state.conversationsStatus = 'ready';
        base.readPayroll = date => {
          readPayrollSpy(date);
          if (date) base.state.payrollDate = date;
        };
        base.readConversations = readConversationsSpy;
        base.readActivity = readActivitySpy;
        live = base;
        return base;
      },
    });
    paint();
  });

  afterEach(() => {
    world.dispose();
    vi.unstubAllGlobals();
    document.body.replaceChildren();
  });

  it('surfaces real daily payroll in HUD, brief slip, and pops +¥ when spend rises', async () => {
    const payrollPill = root.querySelector<HTMLButtonElement>('[data-world-payroll]')!;
    expect(payrollPill.dataset.wage).toBe('¥16.70');

    // Open lead brief and check real salary slip & harness telemetry
    openTarget({ kind: 'person', id: LEAD });
    paint();
    expect(dockSpy).toHaveBeenCalledWith('brief');
    expect(suspendSpy).not.toHaveBeenCalledWith(false);
    await vi.dynamicImportSettled();
    const slip = root.querySelector('[data-section="payroll"]')!;
    expect(slip).not.toBeNull();
    paint();
    expect(slip.textContent).toContain('¥12.50');
    expect(slip.textContent).toContain('claude-sonnet-4');

    // Simulate real spend increase -> popWage fires with exact delta
    live.state.payroll = makePayroll(15.25);
    notifyLive();
    paint();
    expect(officeMocks.popWage).toHaveBeenCalledWith(LEAD, 2.75);
  });

  it('switches seamlessly between Brief and docked live Session without leaving the office', async () => {
    openTarget({ kind: 'person', id: LEAD });
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('brief');

    // Toggle to live Session via segmented mode switcher
    await vi.dynamicImportSettled();
    const chatTab = root.querySelector<HTMLButtonElement>('.w-mode-btn[data-mode="chat"]')!;
    expect(chatTab).not.toBeNull();
    chatTab.click();
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('chat');
    expect(suspendSpy).toHaveBeenCalledWith(false);
    expect(openDockedSpy).toHaveBeenCalledWith(LEAD, null);
    expect(openConvSpy).not.toHaveBeenCalled();
    expect(root.querySelector<HTMLElement>('.w-brief')!.hidden).toBe(true);

    // Wide dock toggle works
    const wideBtn = root.querySelector<HTMLButtonElement>('.w-panel-wide')!;
    wideBtn.click();
    expect(setWideSpy).toHaveBeenCalledWith(true);

    // Switching back to Brief re-suspends transcript transport
    const briefTab = root.querySelector<HTMLButtonElement>('.w-mode-btn[data-mode="brief"]')!;
    briefTab.click();
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('brief');
    expect(suspendSpy).toHaveBeenCalledWith(true);

    // Double-click person directly opens live chat
    openTarget({ kind: 'person', id: LEAD, mode: 'chat' });
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('chat');
  });

  it('opens Company Payroll Ledger via floor board or HUD, navigates dates, and launches staff chat', async () => {
    openTarget({ kind: 'facility', facility: 'payroll' });
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('payroll');
    await vi.dynamicImportSettled();
    const drawer = root.querySelector<HTMLElement>('.w-drawer')!;
    expect(drawer).not.toBeNull();
    expect(drawer.hidden).toBe(false);
    expect(drawer.querySelector('[data-payroll-step="-1"]')).not.toBeNull();
    expect(drawer.textContent).toContain('¥16.70');
    expect(drawer.textContent).toContain('¥2.88');
    expect(drawer.textContent).toContain('claude-sonnet-4');

    // Step to previous day
    drawer.querySelector<HTMLButtonElement>('[data-payroll-step="-1"]')!.click();
    expect(readPayrollSpy).toHaveBeenCalledWith('2026-11-12');

    // Click personal staff payslip -> opens directly in docked live chat!
    const personalBtn = [...drawer.querySelectorAll<HTMLButtonElement>('.w-staff-btn')]
      .find(b => b.textContent?.includes('Morning notes'))!;
    personalBtn.click();
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('chat');
    expect(openDockedSpy).toHaveBeenCalledWith('conv-personal-1', null);
  });

  it('opens Owner Command Desk for All Sessions, search, New Chat, Harness swarms, and Files', async () => {
    // Open via Owner's Desk facility
    openTarget({ kind: 'facility', facility: 'owner-desk' });
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('desk');
    expect(readConversationsSpy).toHaveBeenCalled();

    await vi.dynamicImportSettled();
    const search = root.querySelector<HTMLInputElement>('.w-desk-search-input')!;
    expect(search).not.toBeNull();
    search.value = 'morning';
    search.dispatchEvent(new Event('input'));
    const rows = [...root.querySelectorAll<HTMLButtonElement>('.w-session-btn')];
    expect(rows).toHaveLength(1);
    expect(rows[0].dataset.conversationId).toBe('conv-personal-1');

    // Live refresh preserves search input element identity (never drops typing focus)
    notifyLive();
    paint();
    expect(root.querySelector('.w-desk-search-input')).toBe(search);

    // Switch to Harness tab (or Lounge facility) -> shows live Swarm & Shell Command
    openTarget({ kind: 'facility', facility: 'lounge' });
    paint();
    expect(readActivitySpy).toHaveBeenCalled();
    expect(root.querySelector('.w-drawer')!.textContent).toContain('Payroll Verification Swarm');
    expect(root.querySelector('.w-drawer')!.textContent).toContain('cargo test -p tofu-front-host');

    // Click HUD + New Chat -> opens docked live chat right inside the office
    root.querySelector<HTMLButtonElement>('[data-world-new-chat]')!.click();
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('chat');
    expect(suspendSpy).toHaveBeenCalledWith(false);
    expect(startNewChatSpy).toHaveBeenCalledTimes(1);

    // Stage camera & motion controls work
    root.querySelector<HTMLButtonElement>('[data-world-zoom-in]')!.click();
    root.querySelector<HTMLButtonElement>('[data-world-zoom-out]')!.click();
    root.querySelector<HTMLButtonElement>('[data-world-reset-view]')!.click();
    root.querySelector<HTMLButtonElement>('[data-world-motion-toggle]')!.click();
    expect(officeMocks.zoomIn).toHaveBeenCalledTimes(1);
    expect(officeMocks.zoomOut).toHaveBeenCalledTimes(1);
    expect(officeMocks.resetView).toHaveBeenCalledTimes(1);
    expect(officeMocks.setMotionPaused).toHaveBeenCalledWith(true);
  });

  it('surfaces unified Attention Center counts in HUD and opens Command Desk Inbox on decisions chip or Owner Desk when items need attention', async () => {
    const attentionStore = createAttentionStore({
      read: async () => ({
        generatedAt: NOW,
        items: [
          {
            id: 'att:board_action:lead:task-oa',
            tier: 'owner_action',
            kind: 'board_owner_action',
            blocking: false,
            headline: '清理主工作区冲突',
            whatToDo: '提交或移走冲突文件',
            context: 'canonical checkout 重叠路径',
            checkCondition: 'git status --porcelain == 0',
            createdAt: NOW - 60_000,
            source: {
              scope: 'project',
              scopeLabel: 'ToFu',
              conversationId: LEAD,
              projectPath: PROJECT,
              taskKey: 'task-oa',
              taskTitle: '清理主工作区冲突',
            },
            actions: ['recheck', 'reply', 'open_conversation'],
          },
        ],
        counts: {
          blockingGate: 0,
          decision: 0,
          ownerAction: 1,
          exception: 0,
          deliverable: 0,
          actionRequired: 1,
          updates: 0,
          total: 1,
        },
      }),
      act: async () => ({ ok: true }),
      resolvePush: () => null,
      wakeCoordinator: null,
    });
    const host = document.createElement('div');
    document.body.append(host);
    const localWorld = mountWorld(host, { ...shell, attentionStore }, {
      now: () => NOW,
      live: onChange => fixtureLive(makeSnapshot(), onChange),
    });
    await vi.waitFor(() => expect(attentionStore.getState().status).toBe('ready'));
    paint();

    // HUD decisions chip reflects unified actionRequired count even with zero ask_human cards
    const decisionsChip = host.querySelector<HTMLButtonElement>('[data-chip="decisions"]')!;
    expect(decisionsChip.hidden).toBe(false);

    // Clicking HUD decisions chip opens Owner Command Desk directly on the Inbox tab
    decisionsChip.click();
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('desk');
    await vi.dynamicImportSettled();
    paint();
    const inboxTab = host.querySelector<HTMLButtonElement>('[data-desk-tab="inbox"]')!;
    expect(inboxTab.dataset.active).toBe('true');
    await vi.waitFor(() => {
      expect(host.querySelector('[data-surface="attention-center"]')).not.toBeNull();
      expect(host.querySelector('[data-attention-id="att:board_action:lead:task-oa"]')).not.toBeNull();
    });

    localWorld.dispose();
    attentionStore.dispose();
    host.remove();
  });

  it('switches between Company Map and Project Studio Room via switcher/target and opens Room Incident Board drawer', async () => {
    const switcher = root.querySelector<HTMLElement>('.w-room-switcher')!;
    expect(switcher.hidden).toBe(false);
    const roomBtn = switcher.querySelector<HTMLButtonElement>(`[data-world-room="${PROJECT}"]`)!;
    expect(roomBtn).not.toBeNull();

    // Enter project room from the bottom Room Switcher dock
    roomBtn.click();
    paint();
    expect(officeMocks.enterRoom).toHaveBeenCalledWith(PROJECT);
    const roomBar = root.querySelector<HTMLElement>('.w-room-bar')!;
    expect(roomBar.hidden).toBe(false);
    expect(roomBar.textContent).toContain('tofu');

    // Open the room's Incident Board drawer
    openTarget({ kind: 'room-incidents', key: PROJECT });
    paint();
    expect(dockSpy).toHaveBeenLastCalledWith('desk');
    await vi.dynamicImportSettled();
    paint();
    const incidentsPane = root.querySelector<HTMLElement>('.w-drawer-pane[data-pane="incidents"]')!;
    expect(incidentsPane.hidden).toBe(false);
    expect(incidentsPane.querySelector('.w-incidents-head')).not.toBeNull();

    // Exit back to Company Map via the top-left breadcrumb button
    roomBar.querySelector<HTMLButtonElement>('[data-world-exit-room]')!.click();
    paint();
    expect(officeMocks.exitRoom).toHaveBeenCalledTimes(1);
    expect(roomBar.hidden).toBe(true);
  });
});
