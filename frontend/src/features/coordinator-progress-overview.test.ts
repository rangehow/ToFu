// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import {
  buildCoordinatorOverview, coordinatorOwnerLabel, coordinatorSummaryItem, coordinatorTitleOf,
} from './coordinator-progress-overview-model';
import { createCoordinatorOverviewPanel } from './coordinator-progress-overview';
import { createCoordinatorProgress } from './coordinator-progress';
import type { CoordinationProjectSummary, CoordinationSummary } from '../api/endpoint-registry/project';
import type { CoordinatorProgressBoard } from '../api/project-coordination.generated';
vi.mock('../i18n', () => ({ t: (key: string, args?: Record<string, unknown>) => (args ? `${key}:${JSON.stringify(args)}` : key) }));

function item(overrides: Partial<CoordinationProjectSummary> = {}): CoordinationProjectSummary {
  return {
    kind: 'project', projectPath: '/project', conversationId: 'leader', bindingRevision: 1,
    availability: 'available', busy: false, activeWorkers: 0, deskStatuses: [], trophies: [],
    latestReport: null, progress: null, openQuestionsCount: 0, openQuestions: [], ...overrides,
  };
}
function board(tasks: CoordinatorProgressBoard['tasks']): CoordinatorProgressBoard {
  return { revision: 1, updatedAt: 1, summary: 's', tasks };
}
function summary(overrides: Partial<CoordinationSummary> = {}): CoordinationSummary {
  return { router: null, watchdog: null, projects: [], ...overrides };
}

it('prefers the server coordinatorTitle and falls back to router, watchdog or folder labels', () => {
  const data = summary({
    router: item({ kind: 'router', projectPath: '/router', coordinatorTitle: '总舵手' }),
    projects: [item({ projectPath: '/project/', coordinatorTitle: 'ToFu 负责人' })],
  });
  expect(coordinatorTitleOf(data.router)).toBe('总舵手');
  expect(coordinatorOwnerLabel({ kind: 'router', projectPath: '/router' }, data)).toBe('总舵手');
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '/project' }, data)).toBe('project · ToFu 负责人');
  expect(coordinatorSummaryItem(data, { kind: 'project', projectPath: '/project' })).toBe(data.projects[0]);
  expect(coordinatorOwnerLabel({ kind: 'router', projectPath: '/router' }, undefined)).toBe('globalRouter.entry');
  expect(coordinatorOwnerLabel({ kind: 'watchdog', projectPath: '/watchdog' }, undefined)).toBe('routerWatchdog.entry');
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '/project', folderName: 'ToFu' }, undefined)).toBe('ToFu');
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '/srv/notes' }, undefined)).toBe('notes');
  const blank = summary({ projects: [item({ projectPath: '/project', coordinatorTitle: '   ' })] });
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '/project', folderName: 'ToFu' }, blank)).toBe('ToFu');
});

it('pins owner blockers first (decision, external resource) then groups remaining open tasks by owner', () => {
  const data = summary({
    router: item({
      kind: 'router', projectPath: '/router', conversationId: 'router', coordinatorTitle: '总负责人',
      progress: {
        board: board([
          { title: 'Choose plan', status: 'pending', blocker: { kind: 'needs_owner_decision', questionId: 'q-missing', question: 'Which plan?' } },
          { title: 'Wait for GPU', status: 'pending', blocker: { kind: 'needs_external_resource', resource: 'GPU', check: 'nvidia-smi free', ownerAction: 'watch' } },
          { title: 'Ship release', status: 'in_progress' },
        ]),
      },
    }),
    watchdog: item({ kind: 'watchdog', projectPath: '/watchdog', conversationId: 'watchdog', progress: null }),
    projects: [item({
      projectPath: '/project', conversationId: 'leader', coordinatorTitle: 'ToFu',
      openQuestions: [{ conversationId: 'leader', turnId: 't1', ordinal: 0, guidanceId: 'q-live', blocking: true, question: 'Pick?', defaultText: '', createdAt: 1 }],
      progress: {
        board: board([
          { title: 'Pick color', status: 'pending', blocker: { kind: 'needs_owner_decision', questionId: 'q-live', question: 'Pick which color?' } },
          { title: 'Old archive', status: 'pending', blocker: { kind: 'needs_external_resource', resource: 'archive', check: 'restore', unavailable: true, limit: 'gone' } },
          { title: 'Write tests', status: 'pending', blocker: { kind: 'next_action', action: 'run vitest' } },
          { title: 'Done task', status: 'completed' },
          { title: 'Dropped task', status: 'cancelled', reason: 'no longer needed' },
        ]),
      },
    })],
  });
  const model = buildCoordinatorOverview(data);
  expect(model.state).toBe('ready');
  expect(model.pinned.map(group => [group.key, group.label, group.items.map(entry => entry.title)]))
    .toEqual([
      ['needs_owner_decision', 'coordinatorProgress.overview.pin.needs_owner_decision', ['Choose plan', 'Pick color']],
      ['needs_external_resource', 'coordinatorProgress.overview.pin.needs_external_resource', ['Wait for GPU', 'Old archive']],
    ]);
  expect(model.pinned[0].items.map(entry => [entry.ownerLabel, entry.waitKind]))
    .toEqual([['总负责人', 'dangling_decision'], ['project · ToFu', 'owner_decision']]);
  expect(model.pinned[1].items.map(entry => [entry.ownerLabel, entry.waitKind]))
    .toEqual([['总负责人', 'external_resource'], ['project · ToFu', 'terminal_limit']]);
  expect(model.pinned[0].items[1].detail).toBe('Pick which color?');
  expect(model.owners.map(group => [group.label, group.items.map(entry => entry.title)]))
    .toEqual([['总负责人', ['Ship release']], ['project · ToFu', ['Write tests']]]);
  expect(model.owners.flatMap(group => group.items).map(entry => entry.title))
    .not.toContain('Pick color');
  expect(model.owners.map(group => group.label)).not.toContain('routerWatchdog.entry');
});

it('reports empty and unavailable overview states without inventing items', () => {
  const closed = buildCoordinatorOverview(summary({
    projects: [item({ progress: { board: board([{ title: 'Done', status: 'completed' }]) } })],
  }));
  expect(closed.state).toBe('empty');
  expect(closed.pinned.every(group => group.items.length === 0)).toBe(true);
  expect(closed.owners).toEqual([]);
  expect(buildCoordinatorOverview(undefined).state).toBe('unavailable');
  expect(buildCoordinatorOverview(null).state).toBe('unavailable');
});

it('renders pinned groups first with owner attribution and navigates to an available coordinator', () => {
  const model = buildCoordinatorOverview(summary({
    router: item({
      kind: 'router', projectPath: '/router', conversationId: 'router', coordinatorTitle: '总负责人',
      progress: { board: board([{ title: 'Choose plan', status: 'pending', blocker: { kind: 'needs_owner_decision', questionId: 'q', question: 'Which plan?' } }]) },
    }),
    projects: [
      item({
        projectPath: '/project', conversationId: 'leader', coordinatorTitle: 'ToFu',
        progress: { board: board([{ title: 'Ship release', status: 'in_progress' }]) },
      }),
      item({
        projectPath: '/offline', conversationId: '', coordinatorTitle: '离线项目', availability: 'unavailable',
        progress: { board: board([{ title: 'Parked task', status: 'pending' }]) },
      }),
    ],
  }));
  const openConversation = vi.fn();
  const panel = createCoordinatorOverviewPanel({ model, openConversation });
  expect(panel.dataset.state).toBe('ready');
  const sections = [...panel.querySelectorAll<HTMLElement>('section.coordinator-overview-group')];
  expect(sections.map(section => section.dataset.pinned === 'true')).toEqual([true, false, false]);
  expect(sections.map(section => section.querySelector('h3')?.textContent)).toEqual([
    'coordinatorProgress.overview.pin.needs_owner_decision · 1',
    'project · ToFu · 1', 'offline · 离线项目 · 1',
  ]);
  const pinnedButton = sections[0].querySelector<HTMLButtonElement>('button.coordinator-overview-item')!;
  expect(pinnedButton.querySelector('.coordinator-overview-item-owner')?.textContent).toBe('总负责人');
  expect(pinnedButton.querySelector('.coordinator-overview-item-title')?.textContent).toBe('Choose plan');
  expect(pinnedButton.getAttribute('aria-label')).toContain('projectCoordination.openCoordinator');
  pinnedButton.click();
  expect(openConversation).toHaveBeenCalledWith('router');
  const parked = [...panel.querySelectorAll<HTMLElement>('.coordinator-overview-item')]
    .find(entry => entry.textContent?.includes('Parked task'))!;
  expect(parked.tagName).toBe('DIV');
  expect(parked.dataset.unavailable).toBe('true');
  expect(parked.querySelector('.coordinator-overview-item-owner')?.textContent).toBe('offline · 离线项目');
});

it('renders explicit empty and unavailable overview states', () => {
  const empty = createCoordinatorOverviewPanel({ model: buildCoordinatorOverview(summary({ projects: [] })) });
  expect(empty.dataset.state).toBe('empty');
  expect(empty.querySelector('[role="status"]')?.textContent).toBe('coordinatorProgress.overviewEmpty');
  const unavailable = createCoordinatorOverviewPanel({ model: buildCoordinatorOverview(undefined) });
  expect(unavailable.dataset.state).toBe('unavailable');
  expect(unavailable.querySelector('[role="status"]')?.textContent).toBe('coordinatorProgress.overviewUnavailable');
});

it('names the owning coordinator in the card heading and opens the overview from its header entry', () => {
  const cardPorts = { open: false, finishedOpen: false, toggle: vi.fn(), toggleFinished: vi.fn(), now: () => 1 };
  const { el: card, render } = createCoordinatorProgress(cardPorts);
  const openOverview = vi.fn();
  render({ kind: 'board', board: board([{ title: 'Task', status: 'in_progress' }]), ownerLabel: '总负责人' },
    { history: vi.fn(), retry: vi.fn(), openOverview });
  expect(card.querySelector('.coordinator-progress-title')?.textContent).toBe('coordinatorProgress.title · 总负责人');
  expect(card.querySelector('.coordinator-progress-owner')?.textContent).toBe('总负责人');
  const entry = card.querySelector<HTMLButtonElement>('.coordinator-progress-overview-entry')!;
  expect(entry.textContent).toBe('coordinatorProgress.overviewEntry');
  expect(entry.getAttribute('aria-haspopup')).toBe('dialog');
  entry.click();
  expect(openOverview).toHaveBeenCalledOnce();
  expect(card.open).toBe(false);
  expect(card.querySelector('summary')?.contains(entry)).toBe(true);
});

it('keeps the plain heading when no owner or overview entry is supplied and names owners on empty cards', () => {
  const plain = createCoordinatorProgress({ open: true, finishedOpen: false, toggle: vi.fn(), toggleFinished: vi.fn() });
  const history = vi.fn(), retry = vi.fn();
  plain.render({ kind: 'empty' }, { history, retry });
  expect(plain.el.querySelector('.coordinator-progress-title')?.textContent).toBe('coordinatorProgress.title');
  expect(plain.el.querySelector('.coordinator-progress-owner')).toBeNull();
  expect(plain.el.querySelector('.coordinator-progress-overview-entry')).toBeNull();
  const owned = createCoordinatorProgress({ open: true, finishedOpen: false, toggle: vi.fn(), toggleFinished: vi.fn() });
  owned.render({ kind: 'empty', ownerLabel: '故障巡检' }, { history, retry });
  expect(owned.el.querySelector('.coordinator-progress-owner')?.textContent).toBe('故障巡检');
});


it('keeps projects sharing a generic coordinatorTitle distinct by project and separate by owner identity', () => {
  const title = 'Project coordinator';
  const data = summary({
    router: item({ kind: 'router', projectPath: '/router', coordinatorTitle: 'Global Router' }),
    watchdog: item({ kind: 'watchdog', projectPath: '/watchdog', coordinatorTitle: 'Watchdog' }),
    projects: [
      item({ projectPath: '/srv/alpha', conversationId: 'a', coordinatorTitle: title,
        progress: { board: board([{ title: 'Alpha task', status: 'in_progress' }]) } }),
      item({ projectPath: '/srv/beta', conversationId: 'b', coordinatorTitle: title,
        progress: { board: board([{ title: 'Beta task', status: 'in_progress' }]) } }),
    ],
  });
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '/srv/alpha', folderName: 'Alpha' }, data))
    .toBe('Alpha · Project coordinator');
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '/srv/beta', folderName: 'Beta' }, data))
    .toBe('Beta · Project coordinator');
  // Router/watchdog keep coordinatorTitle unchanged.
  expect(coordinatorOwnerLabel({ kind: 'router', projectPath: '/router' }, data)).toBe('Global Router');
  expect(coordinatorOwnerLabel({ kind: 'watchdog', projectPath: '/watchdog' }, data)).toBe('Watchdog');
  const model = buildCoordinatorOverview(data, path => (path === '/srv/alpha' ? 'Alpha' : path === '/srv/beta' ? 'Beta' : undefined));
  expect(model.owners.map(group => [group.label, group.items.map(entry => entry.ownerLabel)])).toEqual([
    ['Alpha · Project coordinator', ['Alpha · Project coordinator']],
    ['Beta · Project coordinator', ['Beta · Project coordinator']],
  ]);
  expect(new Set(model.owners.map(group => group.key)).size).toBe(2);
});

it('groups by owner identity even when labels collide, and falls back when no project name exists', () => {
  const title = 'Project coordinator';
  // Two paths whose basename + title label are identical stay separate groups by owner key.
  const sameBasename = summary({
    projects: [
      item({ projectPath: '/one/app', conversationId: 'a', coordinatorTitle: title,
        progress: { board: board([{ title: 'One', status: 'pending' }]) } }),
      item({ projectPath: '/two/app', conversationId: 'b', coordinatorTitle: title,
        progress: { board: board([{ title: 'Two', status: 'pending' }]) } }),
    ],
  });
  const groups = buildCoordinatorOverview(sameBasename).owners;
  expect(groups.map(group => group.label)).toEqual(['app · Project coordinator', 'app · Project coordinator']);
  expect(new Set(groups.map(group => group.key)).size).toBe(2);
  expect(groups.map(group => group.items[0].ownerKey)).toEqual(groups.map(group => group.key));

  // Missing project name (empty path, no folder): title answers, else the generic role fallback.
  const nameless = item({ projectPath: '', conversationId: '', coordinatorTitle: title });
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '' }, summary({ projects: [nameless] })))
    .toBe(title);
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '' }, summary({ projects: [] })))
    .toBe('projectCoordination.coordinator');
  // A title identical to the project name is not repeated as a suffix.
  expect(coordinatorOwnerLabel({ kind: 'project', projectPath: '/srv/ToFu', folderName: 'ToFu' },
    summary({ projects: [item({ projectPath: '/srv/ToFu', coordinatorTitle: 'tofu' })] }))).toBe('ToFu');
});
