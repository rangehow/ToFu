/** Office drawers (docked in grid-area: body):
 * 1. Company Payroll Ledger (`payroll`) — real daily LLM spend rendered as workplace payroll:
 *    date navigator, total payroll / cache-savings rebate / rounds KPIs, department salary
 *    leaderboard with expandable per-staff payslips, and model cost mix.
 * 2. Owner's Command Desk (`desk`) — replaces the classic sidebar inside the office:
 *    - `sessions`: + New Chat, + New Project, live search, status filters, every personal &
 *      project conversation with real today's wage, opening directly in docked live chat.
 *    - `harness`: live background Swarms & Shell Commands from GET /api/v4/activity/background.
 *    - `files`: unread reports, desk deliverables and accepted project trophies across the office.
 * Search input DOM persists across live repaints so typing never loses focus.
 * Entry point: createOfficeDrawer. */
import { t } from '../../i18n';
import { iconHtml } from '../../icons';
import { createButton, createDisclosureSummary } from '../../ui';
import { backgroundActivityCounts, type BackgroundActivitySnapshot } from '../../background-activity-presentation';
import type { AttentionItem } from '../../api/endpoint-registry/attention';
import type { AttentionStore } from '../../core/attention-store';
import type { AttentionCenterController, AttentionFocusTarget } from '../../surfaces/attention-center';
import type { SubmissionHubController } from '../../surfaces/submission-hub';
import type { CatalogConversation } from './live';
import type { DeskDocument, FailedWorkerIncident, Office, Team, Trophy } from './model';
import {
  formatPercent, formatTokenCompact, formatWageCny, formatWageUsd, localIsoDate,
  PERSONAL_DEPT_KEY, shiftIsoDate, type DepartmentPayroll, type OfficePayroll, type PayrollIndex,
} from './payroll';
import type { RouterOfficePayrollModel } from '../../api/router.generated';
import { ago } from './panel';

export type DrawerMode = 'closed' | 'payroll' | 'desk' | 'incidents';
export type DeskTab = 'inbox' | 'submissions' | 'sessions' | 'harness' | 'files';
export type SessionsFilter = 'all' | 'active' | 'personal' | 'projects' | 'idle';

export interface IncidentsViewState {
  team: Team;
  incidents: ReadonlyArray<FailedWorkerIncident>;
  totalFailed: number;
  now: number;
}

export interface DrawerPorts {
  openConversation(conversationId: string, title?: string, projectPath?: string): void;
  openAttentionConversation?(item: AttentionItem): void;
  openPersonBrief(personId: string): void;
  openDocument(documentId: string): void;
  newChat(): void;
  createProject?(): void;
  openResources?(): void;
  selectPayrollDate(date: string): void;
  refreshPayroll(): void;
  refreshDesk(): void;
  onDeskTabChange(tab: DeskTab): void;
  onFilterChange(filter: SessionsFilter): void;
  openAllFailures?(): void;
  attentionStore?: AttentionStore;
}

export interface PayrollViewState {
  payroll: OfficePayroll | null;
  status: 'idle' | 'loading' | 'ready' | 'error' | 'unsupported';
  date: string;
  now: number;
  teamColors: ReadonlyMap<string, string>;
  teamNames?: ReadonlyMap<string, string>;
}

export interface DeskViewState {
  tab: DeskTab;
  filter: SessionsFilter;
  office: Office | null;
  conversations: ReadonlyArray<CatalogConversation>;
  conversationsStatus: 'idle' | 'loading' | 'ready' | 'error';
  payroll: PayrollIndex | null;
  activity: BackgroundActivitySnapshot | null;
  attentionCount?: number;
  submissionsCount?: number;
  now: number;
}

function el<K extends keyof HTMLElementTagNameMap>(tag: K, className: string, parent?: HTMLElement): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  parent?.append(node);
  return node;
}

function deptLabel(dept: DepartmentPayroll, teamNames?: ReadonlyMap<string, string>): string {
  if (dept.kind === 'personal' || dept.key === PERSONAL_DEPT_KEY) return t('world.payroll.personalDept');
  if (dept.kind === 'router') return t('world.role.router');
  if (dept.kind === 'watchdog') return t('world.role.watchdog');
  const trimmed = dept.key.replace(/[\\/]+$/, '');
  return teamNames?.get(trimmed) || trimmed.split(/[\\/]/).pop() || dept.key;
}

function aggregateCompanyModels(departments: ReadonlyArray<DepartmentPayroll>): RouterOfficePayrollModel[] {
  const byModel = new Map<string, RouterOfficePayrollModel>();
  for (const dept of departments) {
    for (const m of dept.models) {
      const existing = byModel.get(m.model);
      if (existing) {
        existing.costCny += m.costCny;
        existing.costUsd += m.costUsd;
        existing.tokens += m.tokens;
        existing.rounds += m.rounds;
      } else {
        byModel.set(m.model, { ...m });
      }
    }
  }
  return [...byModel.values()].sort((a, b) => b.costCny - a.costCny || a.model.localeCompare(b.model));
}

function deptKindTag(kind: DepartmentPayroll['kind']): string {
  if (kind === 'router') return t('world.payroll.kind.router');
  if (kind === 'watchdog') return t('world.payroll.kind.watchdog');
  if (kind === 'personal') return t('world.payroll.kind.personal');
  return t('world.payroll.kind.project');
}

function shortModel(model: string): string {
  if (!model) return '';
  const tail = model.split('/').pop() || model;
  return tail.length > 26 ? `${tail.slice(0, 24)}…` : tail;
}

export function createOfficeDrawer(ports: DrawerPorts) {
  const root = el('section', 'w-drawer');
  root.hidden = true;
  root.tabIndex = -1;
  root.setAttribute('aria-labelledby', 'w-panel-name');

  // Persistent Payroll shell
  const payrollWrap = el('div', 'w-drawer-pane', root);
  payrollWrap.dataset.pane = 'payroll';
  payrollWrap.hidden = true;

  // Persistent Desk shell (keeps search input mounted across live refreshes)
  const deskWrap = el('div', 'w-drawer-pane', root);
  deskWrap.dataset.pane = 'desk';
  deskWrap.hidden = true;

  // Persistent Room Incident Board pane (unreviewed failed workers for one studio room)
  const incidentsWrap = el('div', 'w-drawer-pane', root);
  incidentsWrap.dataset.pane = 'incidents';
  incidentsWrap.hidden = true;

  const deskTabs = el('div', 'w-drawer-tabs', deskWrap);
  deskTabs.setAttribute('role', 'tablist');
  const makeTab = (id: DeskTab, label: string, icon: string) => {
    const btn = el('button', 'w-drawer-tab', deskTabs);
    btn.type = 'button';
    btn.setAttribute('role', 'tab');
    btn.dataset.deskTab = id;
    btn.innerHTML = `${iconHtml(icon)}<span></span><em class="w-drawer-tab-count"></em>`;
    btn.querySelector('span')!.textContent = label;
    btn.addEventListener('click', () => ports.onDeskTabChange(id));
    return btn;
  };
  const tabBtns: Record<DeskTab, HTMLButtonElement> = {
    inbox: makeTab('inbox', t('world.desk.tab.inbox'), 'bell'),
    submissions: makeTab('submissions', t('world.desk.tab.submissions'), 'file'),
    sessions: makeTab('sessions', t('world.desk.tab.sessions'), 'messageSquare'),
    harness: makeTab('harness', t('world.desk.tab.harness'), 'zap'),
    files: makeTab('files', t('world.desk.tab.files'), 'inbox'),
  };

  // Persistent controls inside sessions tab so search focus never drops
  const sessionsControls = el('div', 'w-desk-controls', deskWrap);
  const quickActions = el('div', 'w-desk-actions', sessionsControls);
  const newChatBtn = createButton({
    label: t('world.hud.newChat'),
    size: 'sm',
    variant: 'primary',
    onClick: () => ports.newChat(),
  });
  newChatBtn.classList.add('w-desk-new-chat');
  newChatBtn.dataset.worldDeskNewChat = '';
  quickActions.append(newChatBtn);
  if (ports.createProject) {
    const createProj = ports.createProject;
    const projBtn = createButton({
      label: t('world.desk.newProject'),
      size: 'sm',
      variant: 'secondary',
      onClick: () => createProj(),
    });
    projBtn.dataset.worldDeskNewProject = '';
    quickActions.append(projBtn);
  }
  const searchWrap = el('label', 'w-desk-search', sessionsControls);
  searchWrap.innerHTML = iconHtml('search');
  const searchInput = document.createElement('input');
  searchInput.type = 'search';
  searchInput.className = 'w-desk-search-input';
  searchInput.placeholder = t('world.desk.searchPlaceholder');
  searchInput.setAttribute('aria-label', t('world.desk.searchPlaceholder'));
  searchWrap.append(searchInput);

  const filterBar = el('div', 'w-desk-filters', sessionsControls);
  const filterDefs: Array<{ id: SessionsFilter; label: string }> = [
    { id: 'all', label: t('world.desk.filter.all') },
    { id: 'active', label: t('world.desk.filter.active') },
    { id: 'personal', label: t('world.desk.filter.personal') },
    { id: 'projects', label: t('world.desk.filter.projects') },
    { id: 'idle', label: t('world.desk.filter.idle') },
  ];
  const filterBtns = new Map<SessionsFilter, HTMLButtonElement>();
  for (const def of filterDefs) {
    const btn = el('button', 'w-filter-chip', filterBar);
    btn.type = 'button';
    btn.dataset.filter = def.id;
    btn.textContent = def.label;
    btn.addEventListener('click', () => ports.onFilterChange(def.id));
    filterBtns.set(def.id, btn);
  }

  const inboxHost = el('div', 'w-desk-inbox-host', deskWrap);
  inboxHost.hidden = true;
  const submissionsHost = el('div', 'w-desk-submissions-host', deskWrap);
  submissionsHost.hidden = true;
  const deskList = el('div', 'w-desk-body', deskWrap);

  let attentionCtrl: AttentionCenterController | null = null;
  let attentionLoading = false;
  let pendingAttentionFocus: AttentionFocusTarget | null = null;
  let submissionsCtrl: SubmissionHubController | null = null;
  let submissionsLoading = false;
  let disposed = false;

  const ensureSubmissionsMounted = () => {
    if (disposed || submissionsCtrl || submissionsLoading) return;
    submissionsLoading = true;
    void import('../../surfaces/submission-hub').then(({ mountSubmissionHub }) => {
      submissionsLoading = false;
      if (disposed || submissionsCtrl) return;
      submissionsCtrl = mountSubmissionHub(submissionsHost, {
        variant: 'embedded',
        onLocateLead: (leadConversationId) => {
          ports.openPersonBrief(leadConversationId);
        },
      });
    }).catch((error) => {
      submissionsLoading = false;
      console.warn('[WorldDrawer] submission hub load failed', error);
    });
  };

  const ensureInboxMounted = () => {
    if (disposed || attentionCtrl || attentionLoading) return;
    attentionLoading = true;
    void import('../../surfaces/attention-center').then(({ mountAttentionCenter }) => {
      attentionLoading = false;
      if (disposed || attentionCtrl) return;
      attentionCtrl = mountAttentionCenter(inboxHost, {
        store: ports.attentionStore,
        variant: 'embedded',
        onOpenConversation: (item) => {
          if (ports.openAttentionConversation) {
            ports.openAttentionConversation(item);
          } else if (item.source.conversationId) {
            ports.openConversation(
              item.source.conversationId,
              item.source.scopeLabel || item.headline,
              item.source.projectPath || '',
            );
          }
        },
        onLocatePerson: (conversationId) => {
          ports.openPersonBrief(conversationId);
        },
      });
      if (pendingAttentionFocus) {
        const target = pendingAttentionFocus;
        pendingAttentionFocus = null;
        attentionCtrl.focus(target);
      }
    }).catch((error) => {
      attentionLoading = false;
      console.warn('[WorldDrawer] attention center load failed', error);
    });
  };

  let mode: DrawerMode = 'closed';
  let searchQuery = '';
  let lastDeskState: DeskViewState | null = null;
  let lastMergedSessions: SessionEntry[] | null = null;
  let lastMergedSource: {
    office: Office | null;
    conversations: ReadonlyArray<CatalogConversation>;
    payroll: PayrollIndex | null;
    minuteBucket: number;
  } | null = null;
  let lastPayrollSig = '';
  let lastDeskSig = '';
  let lastIncidentsSig = '';
  let sessionListEl: HTMLUListElement | null = null;
  const sessionRowById = new Map<string, {
    li: HTMLLIElement;
    btn: HTMLButtonElement;
    dot: HTMLSpanElement;
    title: HTMLElement;
    meta: HTMLElement;
    right: HTMLSpanElement;
    wage: HTMLSpanElement | null;
    entry: SessionEntry;
  }>();
  const arrowIconMarkup = iconHtml('arrowRight');

  searchInput.addEventListener('input', () => {
    searchQuery = searchInput.value.trim().toLowerCase();
    lastDeskSig = '';
    if (lastDeskState && mode === 'desk') {
      renderDeskBody(lastDeskState, getMergedSessions(lastDeskState));
    }
  });

  function renderPayroll(view: PayrollViewState) {
    mode = 'payroll';
    root.hidden = false;
    payrollWrap.hidden = false;
    deskWrap.hidden = true;
    incidentsWrap.hidden = true;
    const today = localIsoDate(view.now);
    const activeDate = view.date || view.payroll?.date || today;
    const sig = `${view.status}|${activeDate}|${today}|${view.payroll?.company.costCny ?? 0}|${view.payroll?.company.apiRounds ?? 0}|${view.payroll?.company.totalTokens ?? 0}|${view.payroll?.departments.length ?? 0}|${view.payroll?.partial ? 1 : 0}`;
    if (sig === lastPayrollSig && payrollWrap.childElementCount > 0) return;
    lastPayrollSig = sig;
    payrollWrap.replaceChildren();

    // Date switcher bar
    const nav = el('div', 'w-payroll-nav', payrollWrap);
    const prevBtn = createButton({
      label: '‹',
      size: 'sm',
      variant: 'secondary',
      title: t('world.payroll.prevDay'),
      onClick: () => ports.selectPayrollDate(shiftIsoDate(activeDate, -1)),
    });
    prevBtn.dataset.payrollStep = '-1';
    prevBtn.setAttribute('aria-label', t('world.payroll.prevDay'));

    const dateBadge = el('div', 'w-payroll-date', nav);
    el('strong', '', dateBadge).textContent = activeDate;
    if (activeDate === today) {
      el('span', 'w-payroll-today', dateBadge).textContent = t('world.payroll.today');
    }

    const nextBtn = createButton({
      label: '›',
      size: 'sm',
      variant: 'secondary',
      disabled: activeDate >= today,
      title: t('world.payroll.nextDay'),
      onClick: () => ports.selectPayrollDate(shiftIsoDate(activeDate, 1)),
    });
    nextBtn.dataset.payrollStep = '1';
    nextBtn.setAttribute('aria-label', t('world.payroll.nextDay'));

    const refreshBtn = createButton({
      label: t('world.payroll.refresh'),
      size: 'sm',
      variant: 'ghost',
      onClick: () => ports.refreshPayroll(),
    });
    refreshBtn.classList.add('w-payroll-refresh');
    nav.prepend(prevBtn);
    nav.append(nextBtn, refreshBtn);

    if (view.status === 'loading' && !view.payroll) {
      el('p', 'w-empty-note', payrollWrap).textContent = t('world.payroll.loading');
      return;
    }
    if (view.status === 'unsupported') {
      el('p', 'w-empty-note', payrollWrap).textContent = t('world.payroll.unsupported');
      return;
    }
    if (view.status === 'error' && !view.payroll) {
      const note = el('p', 'w-empty-note', payrollWrap);
      note.textContent = t('world.payroll.error');
      const retry = createButton({ label: t('world.brief.retry'), size: 'sm', variant: 'secondary', onClick: () => ports.refreshPayroll() });
      note.append(' ', retry);
      return;
    }
    const data = view.payroll;
    if (!data) {
      el('p', 'w-empty-note', payrollWrap).textContent = t('world.payroll.empty');
      return;
    }
    if (data.partial) {
      el('p', 'w-payroll-partial', payrollWrap).textContent = t('world.payroll.partial');
    }

    // Company KPI strip
    const kpis = el('div', 'w-payroll-kpis', payrollWrap);
    const addKpi = (label: string, value: string, sub: string, tone = '') => {
      const card = el('div', `w-card w-kpi${tone ? ` w-kpi-${tone}` : ''}`, kpis);
      el('span', 'w-kpi-label', card).textContent = label;
      el('strong', 'w-kpi-value', card).textContent = value;
      if (sub) el('span', 'w-kpi-sub', card).textContent = sub;
    };
    addKpi(
      t('world.payroll.totalWage'),
      formatWageCny(data.company.costCny),
      `${formatWageUsd(data.company.costUsd)} · ${t('world.payroll.rate', { rate: data.usdToCny.toFixed(1) })}`,
      'gold',
    );
    addKpi(
      t('world.payroll.cacheSaved'),
      formatWageCny(data.company.cacheSavingsCny),
      t('world.payroll.cacheHit', { rate: formatPercent(data.company.cacheHitRate) }),
      'good',
    );
    addKpi(
      t('world.payroll.workload'),
      t('world.payroll.rounds', { count: data.company.apiRounds }),
      `${formatTokenCompact(data.company.totalTokens)} tok`,
    );

    // Department salary leaderboard
    const deptSection = el('section', 'w-brief-section', payrollWrap);
    deptSection.dataset.section = 'payroll-departments';
    const deptHead = el('h3', 'w-brief-head', deptSection);
    deptHead.textContent = t('world.payroll.departments');
    el('span', 'w-brief-count', deptHead).textContent = String(data.departments.length);

    if (!data.departments.length) {
      el('p', 'w-empty-note', deptSection).textContent = t('world.payroll.empty');
    } else {
      const maxCost = Math.max(0.0001, ...data.departments.map(d => d.costCny));
      const list = el('div', 'w-payroll-depts', deptSection);
      for (const dept of data.departments) {
        const card = el('article', 'w-card w-dept-card', list);
        card.dataset.deptKey = dept.key;
        const swatch = view.teamColors.get(dept.key.replace(/[\\/]+$/, ''))
          || (dept.kind === 'router' ? '#d9b25f' : dept.kind === 'watchdog' ? '#5b7fa6' : '#c99f4c');
        card.style.setProperty('--c', swatch);

        const top = el('div', 'w-dept-top', card);
        const titleWrap = el('div', 'w-dept-titles', top);
        const nameRow = el('div', 'w-dept-name-row', titleWrap);
        el('span', 'w-dept-dot', nameRow);
        const titleText = deptLabel(dept, view.teamNames);
        el('strong', 'w-dept-name', nameRow).textContent = titleText;
        el('span', 'w-dept-kind', nameRow).textContent = deptKindTag(dept.kind);
        const metaRow = el('p', 'w-meta w-dept-meta', titleWrap);
        const metaBits = [
          t('world.payroll.staffCount', { count: dept.staff.length }),
          t('world.payroll.rounds', { count: dept.apiRounds }),
          `${formatTokenCompact(dept.totalTokens)} tok`,
          dept.primaryModel ? shortModel(dept.primaryModel) : '',
        ].filter(Boolean);
        metaRow.textContent = metaBits.join(' · ');

        const payWrap = el('div', 'w-dept-pay', top);
        el('strong', 'w-dept-wage', payWrap).textContent = formatWageCny(dept.costCny);
        if (dept.cacheSavingsCny >= 0.01) {
          el('span', 'w-dept-saved', payWrap).textContent = t('world.payroll.savedPill', { saved: formatWageCny(dept.cacheSavingsCny, true) });
        }

        const meter = el('div', 'w-dept-bar', card);
        meter.style.setProperty('--share', String(Math.min(1, dept.costCny / maxCost)));

        // Action row for lead / department jump
        if (dept.coordinatorId) {
          const leadId = dept.coordinatorId;
          const actions = el('div', 'w-dept-actions', card);
          const openBrief = el('button', 'w-link', actions);
          openBrief.type = 'button';
          openBrief.textContent = t('world.payroll.inspectLead');
          openBrief.addEventListener('click', () => ports.openPersonBrief(leadId));
          const openChat = el('button', 'w-link w-link-primary', actions);
          openChat.type = 'button';
          openChat.textContent = t('world.panel.openChat');
          openChat.addEventListener('click', () => ports.openConversation(leadId, titleText, dept.kind === 'project' ? dept.key : ''));
        }

        // Staff payslips
        if (dept.staff.length) {
          const renderStaffRows = (parent: HTMLElement, rows: typeof dept.staff) => {
            const ul = el('ul', 'w-staff-slips', parent);
            for (const member of rows) {
              const li = el('li', 'w-staff-slip', ul);
              const btn = el('button', 'w-staff-btn', li);
              btn.type = 'button';
              const left = el('span', 'w-staff-left', btn);
              el('b', '', left).textContent = member.title || member.conversationId;
              const sub = [
                member.primaryModel ? shortModel(member.primaryModel) : '',
                t('world.payroll.rounds', { count: member.apiRounds }),
                `${formatTokenCompact(member.totalTokens)} tok`,
              ].filter(Boolean).join(' · ');
              el('small', '', left).textContent = sub;
              const right = el('span', 'w-staff-right', btn);
              el('strong', '', right).textContent = formatWageCny(member.costCny);
              if (member.cacheSavingsCny >= 0.01) {
                el('small', 'w-staff-saved', right).textContent = t('world.payroll.savedPill', { saved: formatWageCny(member.cacheSavingsCny, true) });
              }
              btn.addEventListener('click', () => {
                ports.openConversation(
                  member.conversationId,
                  member.title || member.conversationId,
                  dept.kind === 'project' ? dept.key : '',
                );
              });
            }
          };
          if (dept.staff.length <= 3) {
            renderStaffRows(card, dept.staff);
          } else {
            renderStaffRows(card, dept.staff.slice(0, 2));
            const fold = el('details', 'w-tasks-fold', card);
            const summary = createDisclosureSummary(document, t('world.payroll.moreStaff', { count: dept.staff.length - 2 }));
            summary.classList.add('w-tasks-summary');
            fold.append(summary);
            renderStaffRows(fold, dept.staff.slice(2));
          }
        }
      }
    }

    // Model cost breakdown (aggregated across departments)
    const companyModels = aggregateCompanyModels(data.departments);
    if (companyModels.length) {
      const modelSection = el('section', 'w-brief-section', payrollWrap);
      modelSection.dataset.section = 'payroll-models';
      const head = el('h3', 'w-brief-head', modelSection);
      head.textContent = t('world.payroll.models');
      el('span', 'w-brief-count', head).textContent = String(companyModels.length);
      const maxModel = Math.max(0.0001, ...companyModels.map(m => m.costCny));
      const list = el('ul', 'w-model-mix', modelSection);
      for (const m of companyModels) {
        const row = el('li', 'w-card w-model-row', list);
        const top = el('div', 'w-model-top', row);
        el('code', 'w-model-name', top).textContent = m.model;
        el('strong', 'w-model-cost', top).textContent = formatWageCny(m.costCny);
        const bar = el('div', 'w-dept-bar', row);
        bar.style.setProperty('--share', String(Math.min(1, m.costCny / maxModel)));
        el('p', 'w-meta', row).textContent = [
          t('world.payroll.rounds', { count: m.rounds }),
          `${formatTokenCompact(m.tokens)} tok`,
        ].filter(Boolean).join(' · ');
      }
    }
  }

  function renderDesk(view: DeskViewState) {
    mode = 'desk';
    lastDeskState = view;
    root.hidden = false;
    payrollWrap.hidden = true;
    deskWrap.hidden = false;
    incidentsWrap.hidden = true;

    const swarms = view.activity?.swarms ?? [];
    const commands = view.activity?.backgroundCommands ?? [];
    const harnessCount = swarms.length + commands.length;
    const filesCount = (view.office?.documents.length ?? 0) + (view.office?.trophies.length ?? 0);
    const sessions = getMergedSessions(view);
    const sessionCount = sessions.length;
    const inboxCount = view.attentionCount ?? ports.attentionStore?.getState().counts.actionRequired ?? 0;

    const counts: Record<DeskTab, number> = {
      inbox: inboxCount,
      submissions: view.submissionsCount ?? 0,
      sessions: sessionCount,
      harness: harnessCount,
      files: filesCount,
    };
    for (const id of ['inbox', 'submissions', 'sessions', 'harness', 'files'] as const) {
      const btn = tabBtns[id];
      btn.setAttribute('aria-selected', String(view.tab === id));
      btn.dataset.active = String(view.tab === id);
      const badge = btn.querySelector('.w-drawer-tab-count')!;
      const label = counts[id] > 0 ? String(counts[id]) : '';
      if (badge.textContent !== label) badge.textContent = label;
    }
    const isInbox = view.tab === 'inbox';
    const isSubmissions = view.tab === 'submissions';
    inboxHost.hidden = !isInbox;
    submissionsHost.hidden = !isSubmissions;
    deskList.hidden = isInbox || isSubmissions;
    sessionsControls.hidden = view.tab !== 'sessions';
    for (const [id, btn] of filterBtns) {
      btn.dataset.active = String(view.filter === id);
      btn.setAttribute('aria-pressed', String(view.filter === id));
    }

    if (isInbox) {
      ensureInboxMounted();
      return;
    }
    if (isSubmissions) {
      ensureSubmissionsMounted();
      return;
    }
    renderDeskBody(view, sessions);
  }

  interface SessionEntry {
    id: string;
    title: string;
    updatedAt: number;
    projectPath: string;
    teamName: string;
    teamColor: string;
    busy: boolean;
    isProject: boolean;
    wageCny: number;
    model: string;
  }

  function mergedSessions(view: DeskViewState): SessionEntry[] {
    const byId = new Map<string, SessionEntry>();
    const teamByPath = new Map<string, { name: string; color: string }>();
    const teamByLead = new Map<string, { name: string; color: string; key: string }>();
    for (const team of view.office?.teams ?? []) {
      teamByPath.set(team.key.replace(/[\\/]+$/, ''), { name: team.name, color: team.color });
      teamByLead.set(team.lead.id, { name: team.name, color: team.color, key: team.key });
    }
    for (const conv of view.conversations) {
      const person = view.office?.people.get(conv.id);
      const staffPay = view.payroll?.byPerson.get(conv.id);
      const trimmed = conv.projectPath.replace(/[\\/]+$/, '');
      const teamInfo = (trimmed ? teamByPath.get(trimmed) : undefined)
        || (conv.coordinatorId ? teamByLead.get(conv.coordinatorId) : undefined)
        || teamByLead.get(conv.id);
      const isProject = Boolean(trimmed || conv.coordinatorId || person);
      byId.set(conv.id, {
        id: conv.id,
        title: conv.title || person?.name || conv.id,
        updatedAt: conv.updatedAt,
        projectPath: conv.projectPath,
        teamName: teamInfo?.name || (trimmed ? trimmed.split(/[\\/]/).pop() || trimmed : ''),
        teamColor: teamInfo?.color || '',
        busy: Boolean(conv.busy || person?.state === 'working'),
        isProject,
        wageCny: staffPay?.costCny ?? person?.wageCny ?? 0,
        model: conv.model || staffPay?.primaryModel || person?.primaryModel || '',
      });
    }
    for (const person of view.office?.people.values() ?? []) {
      if (byId.has(person.id)) continue;
      const team = view.office?.teams.find(each => each.key === person.team);
      const staffPay = view.payroll?.byPerson.get(person.id);
      byId.set(person.id, {
        id: person.id,
        title: person.name,
        updatedAt: view.now,
        projectPath: team?.kind === 'project' ? team.key : '',
        teamName: team?.name || '',
        teamColor: team?.color || '',
        busy: person.state === 'working',
        isProject: true,
        wageCny: staffPay?.costCny ?? person.wageCny ?? 0,
        model: staffPay?.primaryModel || person.primaryModel || '',
      });
    }
    return [...byId.values()].sort((a, b) => Number(b.busy) - Number(a.busy) || b.updatedAt - a.updatedAt);
  }

  function getMergedSessions(view: DeskViewState): SessionEntry[] {
    const minuteBucket = Math.floor(view.now / 60_000);
    if (
      lastMergedSessions
      && lastMergedSource
      && lastMergedSource.office === view.office
      && lastMergedSource.conversations === view.conversations
      && lastMergedSource.payroll === view.payroll
      && lastMergedSource.minuteBucket === minuteBucket
    ) {
      return lastMergedSessions;
    }
    const merged = mergedSessions(view);
    lastMergedSessions = merged;
    lastMergedSource = {
      office: view.office,
      conversations: view.conversations,
      payroll: view.payroll,
      minuteBucket,
    };
    return merged;
  }

  function deskSignature(view: DeskViewState, sessions: ReadonlyArray<SessionEntry>): string {
    const parts: string[] = [
      view.tab,
      view.filter,
      searchQuery,
      view.conversationsStatus,
      String(Math.floor(view.now / 60_000)),
      String(view.activity?.swarms?.length ?? 0),
      String(view.activity?.backgroundCommands?.length ?? 0),
    ];
    if (view.tab === 'sessions') {
      parts.push(String(sessions.length));
      for (let i = 0; i < sessions.length; i += 1) {
        const s = sessions[i];
        parts.push(`${s.id}\u0001${s.title}\u0001${s.busy ? 1 : 0}\u0001${Math.round(s.wageCny * 100)}\u0001${Math.floor(s.updatedAt / 60_000)}`);
      }
    } else if (view.tab === 'files') {
      for (const d of view.office?.documents ?? []) parts.push(d.id);
      parts.push('|');
      for (const tr of view.office?.trophies ?? []) parts.push(tr.id);
    }
    return parts.join('\u0002');
  }

  function renderDeskBody(view: DeskViewState, sessions: SessionEntry[]) {
    const sig = deskSignature(view, sessions);
    if (sig === lastDeskSig && deskList.childElementCount > 0) return;
    lastDeskSig = sig;

    if (view.tab === 'sessions') {
      renderSessionsTab(view, sessions);
      return;
    }
    sessionListEl = null;
    sessionRowById.clear();
    deskList.replaceChildren();
    if (view.tab === 'harness') {
      renderHarnessTab(view);
    } else {
      renderFilesTab(view);
    }
  }

  function renderSessionsTab(view: DeskViewState, all: SessionEntry[]) {
    let filtered = all;
    if (view.filter === 'active') filtered = filtered.filter(s => s.busy);
    else if (view.filter === 'personal') filtered = filtered.filter(s => !s.isProject);
    else if (view.filter === 'projects') filtered = filtered.filter(s => s.isProject);
    else if (view.filter === 'idle') filtered = filtered.filter(s => !s.busy);
    if (searchQuery) {
      filtered = filtered.filter(s =>
        s.title.toLowerCase().includes(searchQuery)
        || s.teamName.toLowerCase().includes(searchQuery)
        || s.projectPath.toLowerCase().includes(searchQuery)
        || s.model.toLowerCase().includes(searchQuery),
      );
    }

    if (view.conversationsStatus === 'loading' && !filtered.length) {
      sessionListEl = null;
      sessionRowById.clear();
      deskList.replaceChildren();
      el('p', 'w-empty-note', deskList).textContent = t('common.loading');
      return;
    }
    if (!filtered.length) {
      sessionListEl = null;
      sessionRowById.clear();
      deskList.replaceChildren();
      el('p', 'w-empty-note', deskList).textContent = t('world.desk.noSessions');
      return;
    }

    if (!sessionListEl || sessionListEl.parentElement !== deskList) {
      deskList.replaceChildren();
      sessionRowById.clear();
      sessionListEl = el('ul', 'w-session-list', deskList);
      sessionListEl.addEventListener('click', (event) => {
        const btn = (event.target as HTMLElement | null)?.closest<HTMLButtonElement>('.w-session-btn');
        const id = btn?.dataset.conversationId;
        const row = id ? sessionRowById.get(id) : undefined;
        if (row) ports.openConversation(row.entry.id, row.entry.title, row.entry.projectPath);
      });
    }
    const list = sessionListEl;
    const keepIds = new Set<string>();
    let cursor: ChildNode | null = list.firstChild;
    for (const item of filtered) {
      keepIds.add(item.id);
      let row = sessionRowById.get(item.id);
      if (!row) {
        const li = document.createElement('li');
        li.className = 'w-card w-session-item';
        li.style.contentVisibility = 'auto';
        li.style.containIntrinsicSize = 'auto 56px';
        const btn = el('button', 'w-session-btn', li);
        btn.type = 'button';
        btn.dataset.conversationId = item.id;

        const dot = el('span', 'w-session-dot', btn);
        dot.setAttribute('aria-hidden', 'true');

        const info = el('span', 'w-session-info', btn);
        const title = el('b', 'w-session-title', info);
        const meta = el('small', 'w-session-meta', info);

        const right = el('span', 'w-session-right', btn);
        const openGlyph = el('span', 'w-session-arrow', right);
        openGlyph.innerHTML = arrowIconMarkup;

        row = { li, btn, dot, title, meta, right, wage: null, entry: item };
        sessionRowById.set(item.id, row);
      }
      row.entry = item;
      if (item.teamColor) {
        if (row.li.style.getPropertyValue('--c') !== item.teamColor) row.li.style.setProperty('--c', item.teamColor);
      } else if (row.li.style.getPropertyValue('--c')) {
        row.li.style.removeProperty('--c');
      }
      const busyText = String(item.busy);
      if (row.dot.dataset.busy !== busyText) row.dot.dataset.busy = busyText;
      if (row.title.textContent !== item.title) row.title.textContent = item.title;
      const metaText = [
        item.teamName || t('world.payroll.personalDept'),
        item.model ? shortModel(item.model) : '',
        item.updatedAt > 0 ? ago(item.updatedAt, view.now) : '',
      ].filter(Boolean).join(' · ');
      if (row.meta.textContent !== metaText) row.meta.textContent = metaText;
      if (item.wageCny > 0) {
        const wageText = formatWageCny(item.wageCny, true);
        if (!row.wage) {
          row.wage = document.createElement('span');
          row.wage.className = 'w-session-wage';
          row.right.insertBefore(row.wage, row.right.firstChild);
        }
        if (row.wage.textContent !== wageText) row.wage.textContent = wageText;
      } else if (row.wage) {
        row.wage.remove();
        row.wage = null;
      }
      if (cursor === row.li) {
        cursor = cursor.nextSibling;
      } else {
        list.insertBefore(row.li, cursor);
      }
    }
    for (const [id, row] of sessionRowById) {
      if (!keepIds.has(id)) {
        row.li.remove();
        sessionRowById.delete(id);
      }
    }
  }

  function renderHarnessTab(view: DeskViewState) {
    const swarms = view.activity?.swarms ?? [];
    const commands = view.activity?.backgroundCommands ?? [];

    const swarmSection = el('section', 'w-brief-section', deskList);
    const swarmHead = el('h3', 'w-brief-head', swarmSection);
    swarmHead.textContent = t('world.desk.swarms');
    el('span', 'w-brief-count', swarmHead).textContent = String(swarms.length);
    if (!swarms.length) {
      el('p', 'w-empty-note', swarmSection).textContent = t('world.desk.noSwarms');
    } else {
      const ul = el('ul', 'w-harness-list', swarmSection);
      for (const s of swarms) {
        const li = el('li', 'w-card w-harness-item', ul);
        const btn = el('button', 'w-harness-btn', li);
        btn.type = 'button';
        const counts = backgroundActivityCounts([s]);
        const totalAgents = Array.isArray(s.agents) ? s.agents.length : counts.agentsActive;
        const convId = String(s.conv_id || s.conversationId || '');
        const title = String(s.title || s.objective || s.goal || s.swarm_id || s.swarmId || convId);
        const coordTitle = String(s.conv_title || s.coordinatorTitle || '');
        const round = Number(s.round || 0);
        const top = el('span', 'w-harness-top', btn);
        el('b', '', top).textContent = title;
        el('span', 'w-kind', top).textContent = t('world.desk.swarmAgents', {
          running: counts.agentsRunning,
          total: totalAgents,
        });
        const meta = el('small', 'w-meta', btn);
        meta.textContent = [
          coordTitle,
          round > 0 ? t('world.desk.swarmRound', { round }) : '',
          counts.agentsQueued > 0 ? t('world.desk.swarmQueued', { count: counts.agentsQueued }) : '',
        ].filter(Boolean).join(' · ');
        btn.addEventListener('click', () => {
          if (convId) ports.openConversation(convId, coordTitle || title);
        });
      }
    }

    const cmdSection = el('section', 'w-brief-section', deskList);
    const cmdHead = el('h3', 'w-brief-head', cmdSection);
    cmdHead.textContent = t('world.desk.commands');
    el('span', 'w-brief-count', cmdHead).textContent = String(commands.length);
    if (!commands.length) {
      el('p', 'w-empty-note', cmdSection).textContent = t('world.desk.noCommands');
    } else {
      const ul = el('ul', 'w-harness-list', cmdSection);
      for (const c of commands) {
        const li = el('li', 'w-card w-harness-item', ul);
        const btn = el('button', 'w-harness-btn', li);
        btn.type = 'button';
        const convId = String(c.conv_id || c.conversationId || '');
        const cmdLabel = String(c.label || c.command || c.cmd_id || c.commandId || '');
        const convTitle = String(c.conv_title || c.conversationTitle || '');
        const startedAt = Number(c.started_at || c.startedAt || 0);
        const top = el('span', 'w-harness-top', btn);
        el('code', 'w-cmd-label', top).textContent = cmdLabel;
        const rawStatus = String(c.status || 'running').toLowerCase();
        const statusLabel = rawStatus === 'running' ? t('toolCard.status.running')
          : rawStatus === 'queued' ? t('toolCard.status.queued')
          : rawStatus === 'completed' ? t('toolCard.status.completed')
          : rawStatus === 'failed' ? t('toolCard.status.failed')
          : rawStatus === 'cancelled' ? t('toolCard.status.cancelled')
          : String(c.status || 'running');
        el('span', 'w-kind', top).textContent = statusLabel;
        const meta = el('small', 'w-meta', btn);
        meta.textContent = [convTitle, startedAt > 0 ? ago(startedAt, view.now) : ''].filter(Boolean).join(' · ');
        btn.addEventListener('click', () => {
          if (convId) ports.openConversation(convId, convTitle || cmdLabel);
        });
      }
    }

    if (ports.openResources) {
      const openRes = ports.openResources;
      const foot = el('div', 'w-desk-footer', deskList);
      foot.append(createButton({
        label: t('world.desk.openResources'),
        size: 'sm',
        variant: 'secondary',
        onClick: () => openRes(),
      }));
    }
  }

  function renderFilesTab(view: DeskViewState) {
    const docs: ReadonlyArray<DeskDocument> = view.office?.documents ?? [];
    const trophies: ReadonlyArray<Trophy> = view.office?.trophies ?? [];

    const docSection = el('section', 'w-brief-section', deskList);
    const docHead = el('h3', 'w-brief-head', docSection);
    docHead.textContent = t('world.desk.unreadDocs');
    el('span', 'w-brief-count', docHead).textContent = String(docs.length);
    if (!docs.length) {
      el('p', 'w-empty-note', docSection).textContent = t('world.desk.noDocs');
    } else {
      const ul = el('ul', 'w-harness-list', docSection);
      for (const doc of docs) {
        const li = el('li', 'w-card w-harness-item', ul);
        const btn = el('button', 'w-harness-btn', li);
        btn.type = 'button';
        const top = el('span', 'w-harness-top', btn);
        el('b', '', top).textContent = doc.title;
        el('span', 'w-kind', top).textContent = t(doc.kind === 'deliverable' ? 'world.doc.deliverable' : 'world.doc.report');
        const team = view.office?.teams.find(each => each.key === doc.team);
        el('small', 'w-meta', btn).textContent = [team?.name || '', doc.at ? ago(doc.at, view.now) : ''].filter(Boolean).join(' · ');
        btn.addEventListener('click', () => ports.openDocument(doc.id));
      }
    }

    const trophySection = el('section', 'w-brief-section', deskList);
    const trophyHead = el('h3', 'w-brief-head', trophySection);
    trophyHead.textContent = t('world.desk.trophies');
    el('span', 'w-brief-count', trophyHead).textContent = String(trophies.length);
    if (!trophies.length) {
      el('p', 'w-empty-note', trophySection).textContent = t('world.desk.noTrophies');
    } else {
      const ul = el('ul', 'w-harness-list', trophySection);
      for (const tr of trophies) {
        const li = el('li', 'w-card w-harness-item', ul);
        const btn = el('button', 'w-harness-btn', li);
        btn.type = 'button';
        const top = el('span', 'w-harness-top', btn);
        el('b', '', top).textContent = tr.title;
        const team = view.office?.teams.find(each => each.key === tr.team);
        el('small', 'w-meta', btn).textContent = team?.name || '';
        btn.addEventListener('click', () => ports.openDocument(tr.id));
      }
    }
  }

  function renderIncidents(view: IncidentsViewState) {
    mode = 'incidents';
    root.hidden = false;
    payrollWrap.hidden = true;
    deskWrap.hidden = true;
    incidentsWrap.hidden = false;
    const sig = `${view.team.key}|${view.totalFailed}|${view.incidents.map(i => `${i.id}:${i.assignmentId}:${i.errorSummary}`).join('|')}`;
    if (sig === lastIncidentsSig && incidentsWrap.childElementCount > 0) return;
    lastIncidentsSig = sig;
    incidentsWrap.replaceChildren();

    const header = el('div', 'w-incidents-head', incidentsWrap);
    const summary = el('p', 'w-meta', header);
    summary.textContent = view.totalFailed > 0
      ? t('world.incidents.summary', { count: view.totalFailed, team: view.team.name })
      : t('world.incidents.empty', { team: view.team.name });
    const actions = el('div', 'w-incidents-actions', header);
    actions.append(createButton({
      label: t('world.incidents.inspectLead'),
      size: 'sm',
      variant: 'secondary',
      onClick: () => ports.openPersonBrief(view.team.lead.id),
    }));
    if (ports.openAllFailures && view.totalFailed > 0) {
      const openAll = ports.openAllFailures;
      actions.append(createButton({
        label: t('world.incidents.openAttention'),
        size: 'sm',
        variant: 'primary',
        onClick: () => openAll(),
      }));
    }

    if (!view.incidents.length) {
      const note = el('p', 'w-empty-note', incidentsWrap);
      note.textContent = view.totalFailed > 0
        ? t('world.incidents.summaryOnly')
        : t('world.incidents.none');
      return;
    }

    const ul = el('ul', 'w-incidents-list', incidentsWrap);
    for (const item of view.incidents) {
      const li = el('li', 'w-card w-incident-item', ul);
      li.style.contentVisibility = 'auto';
      li.style.containIntrinsicSize = 'auto 88px';
      const top = el('div', 'w-incident-top', li);
      el('span', 'w-incident-dot', top).setAttribute('aria-hidden', 'true');
      el('b', 'w-incident-name', top).textContent = item.name;
      const errText = item.errorSummary || item.detail;
      if (errText) {
        const err = el('p', 'w-incident-error', li);
        err.textContent = errText;
      }
      const rowActions = el('div', 'w-incident-row-actions', li);
      rowActions.append(createButton({
        label: t('world.panel.modeBrief'),
        size: 'sm',
        variant: 'secondary',
        onClick: () => ports.openPersonBrief(item.id),
      }));
      rowActions.append(createButton({
        label: t('world.panel.openChat'),
        size: 'sm',
        variant: 'ghost',
        onClick: () => ports.openConversation(item.id, item.name, view.team.kind === 'project' ? view.team.key : ''),
      }));
    }
  }

  return {
    element: root,
    renderPayroll,
    renderDesk,
    renderIncidents,
    setSearch(query: string) {
      searchInput.value = query;
      searchQuery = query.trim().toLowerCase();
      lastDeskSig = '';
    },
    focusAttention(target: AttentionFocusTarget) {
      pendingAttentionFocus = target;
      if (attentionCtrl) {
        pendingAttentionFocus = null;
        attentionCtrl.focus(target);
      } else {
        ensureInboxMounted();
      }
    },
    mode: () => mode,
    isOpen: () => mode !== 'closed',
    hide() {
      mode = 'closed';
      root.hidden = true;
      payrollWrap.hidden = true;
      deskWrap.hidden = true;
      incidentsWrap.hidden = true;
      lastPayrollSig = '';
      lastDeskSig = '';
      lastIncidentsSig = '';
      lastMergedSessions = null;
      lastMergedSource = null;
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      attentionCtrl?.dispose();
      attentionCtrl = null;
      submissionsCtrl?.dispose();
      submissionsCtrl = null;
    },
    focus() {
      if (mode === 'desk' && lastDeskState?.tab === 'sessions') {
        searchInput.focus({ preventScroll: true });
      } else {
        root.focus({ preventScroll: true });
      }
    },
  };
}
export type OfficeDrawer = ReturnType<typeof createOfficeDrawer>;
