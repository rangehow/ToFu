/** Office HUD: one walnut bar across the top of the workspace. Hosts the live sync dot, clickable
 * status digest chips (decisions, exceptions, deliverables, working, reports, routine), the real
 * daily company payroll pill (clicking opens the Payroll Ledger), quick launchers for in-office
 * New Chat, Command Desk / All Sessions, Command Palette, Paper, My Day, Resources, Settings,
 * edition badge, clock, and the optional classic Session UI switch.
 * Entry point: createHud. Dependencies: i18n, icons, payroll formatter, ui button factory. */
import { safeIsoString, safeLocaleTime } from '../../core/format';
import { t } from '../../i18n';
import { iconHtml } from '../../icons';
import { createButton, createIconButton } from '../../ui';
import { formatWageCny } from './payroll';
import type { HudDeadlineBadge } from '../../surfaces/submission-hub/model';

export type PushState = 'live' | 'connecting' | 'offline';
export type HudChipKind =
  | 'decisions'
  | 'exceptions'
  | 'failedWorkers'
  | 'queueDepth'
  | 'deliverables'
  | 'working'
  | 'reports'
  | 'routine';

export interface HudView {
  push: PushState; now: number; working: number; routine: number; reports: number;
  decisions: number; exceptions: number; deliverables: number;
  failedWorkers?: number;
  queueDepth?: number;
  /** The office's first reads have not all answered, so what it shows may still change. */
  loading: boolean;
  /** Real daily company payroll total in CNY (from GET /api/v4/router/office/payroll). */
  companyWageCny?: number;
  /** Real daily prompt-cache rebate savings in CNY. */
  companyCacheSavingsCny?: number;
  payrollReady?: boolean;
  /** Active swarms / background shell commands for tooltip context. */
  swarms?: number;
  commands?: number;
  /** Compact DDL / paper submission progress badge (hidden when no paper projects exist). */
  ddlBadge?: HudDeadlineBadge | null;
}

export interface HudPorts {
  classic(): void;
  openEdition?(): void;
  openPayroll?(): void;
  openSubmissions?(): void;
  openDesk?(tab?: 'inbox' | 'submissions' | 'sessions' | 'harness' | 'files'): void;
  newChat?(): void;
  focusChip?(kind: HudChipKind): void;
  openCommandPalette?(): void;
  openPaper?(): void;
  openMyDay?(): void;
  openResources?(): void;
  openSettings?(): void;
}

function el<K extends keyof HTMLElementTagNameMap>(tag: K, className: string, parent?: HTMLElement): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  parent?.append(node);
  return node;
}
function glyph(name: string): HTMLElement {
  const holder = document.createElement('span');
  holder.className = 'w-glyph';
  holder.setAttribute('aria-hidden', 'true');
  holder.innerHTML = iconHtml(name);
  return holder;
}
/** The clock speaks the interface language, not the browser's. */
const clock = (ms: number) => safeLocaleTime(ms, '', document.documentElement.lang || [], { hour: '2-digit', minute: '2-digit' });

export function createHud(ports: HudPorts) {
  const bar = el('header', 'w-hud');
  const brand = el('div', 'w-brand', bar);
  const dot = el('i', 'w-live', brand);
  el('b', '', brand).textContent = 'Tofu';

  const digest = el('p', 'w-digest', bar);
  digest.setAttribute('aria-live', 'polite');
  const makeChip = (kind: HudChipKind, tone?: string) => {
    const node = el('button', 'w-chip w-chip-btn', digest);
    node.type = 'button';
    node.dataset.chip = kind;
    if (tone) node.dataset.tone = tone;
    node.addEventListener('click', () => ports.focusChip?.(kind));
    return node;
  };
  const loadingChip = el('span', 'w-chip', digest);
  loadingChip.dataset.tone = 'loading';
  const chips = {
    loading: loadingChip,
    decisions: makeChip('decisions', 'decision'),
    failedWorkers: makeChip('failedWorkers', 'exception'),
    queueDepth: makeChip('queueDepth', 'decision'),
    exceptions: makeChip('exceptions', 'exception'),
    deliverables: makeChip('deliverables', 'deliverable'),
    working: makeChip('working'),
    reports: makeChip('reports'),
    routine: makeChip('routine'),
  };

  // Real company payroll ticker pill — clicks open the Payroll Ledger drawer
  let payrollBtn: HTMLButtonElement | null = null;
  let payrollAmount: HTMLSpanElement | null = null;
  if (ports.openPayroll) {
    const openPayroll = ports.openPayroll;
    payrollBtn = el('button', 'w-payroll-pill', bar);
    payrollBtn.type = 'button';
    payrollBtn.dataset.worldPayroll = '';
    payrollBtn.title = t('world.hud.payrollHint');
    const icon = el('span', 'w-payroll-icon', payrollBtn);
    icon.innerHTML = iconHtml('chart');
    payrollAmount = el('span', 'w-payroll-amount', payrollBtn);
    payrollAmount.textContent = t('world.hud.payroll', { wage: '¥0.00' });
    payrollBtn.addEventListener('click', () => openPayroll());
  }

  // Compact DDL smart submission badge — hidden when user has no paper projects/campaigns
  let ddlBtn: HTMLButtonElement | null = null;
  let ddlText: HTMLSpanElement | null = null;
  if (ports.openSubmissions) {
    const openSubmissions = ports.openSubmissions;
    ddlBtn = el('button', 'w-ddl-pill', bar);
    ddlBtn.type = 'button';
    ddlBtn.hidden = true;
    ddlBtn.dataset.worldDdl = '';
    const dot = el('span', 'w-ddl-dot', ddlBtn);
    dot.setAttribute('aria-hidden', 'true');
    ddlText = el('span', 'w-ddl-text', ddlBtn);
    ddlBtn.addEventListener('click', () => openSubmissions());
  }

  // In-office Session & workspace launcher cluster
  const tools = el('div', 'w-hud-tools', bar);
  if (ports.newChat) {
    const newChat = ports.newChat;
    const btn = createButton({
      label: t('world.hud.newChat'),
      size: 'sm',
      variant: 'primary',
      onClick: () => newChat(),
    });
    btn.classList.add('w-hud-new-chat');
    btn.dataset.worldNewChat = '';
    tools.append(btn);
  }
  if (ports.openDesk) {
    const openDesk = ports.openDesk;
    const btn = createButton({
      label: t('world.hud.sessions'),
      size: 'sm',
      variant: 'secondary',
      onClick: () => openDesk('sessions'),
    });
    btn.classList.add('w-hud-sessions');
    btn.dataset.worldDesk = '';
    tools.append(btn);
  }
  const addIconTool = (icon: string, label: string, attr: string, handler?: () => void) => {
    if (!handler) return;
    const btn = createIconButton({ icon: glyph(icon), label, size: 'sm', onClick: () => handler() });
    btn.classList.add('w-hud-icon');
    btn.title = label;
    btn.dataset[attr] = '';
    tools.append(btn);
  };
  addIconTool('search', t('world.hud.commandPalette'), 'worldCommand', ports.openCommandPalette);
  addIconTool('file', t('world.hud.paper'), 'worldPaper', ports.openPaper);
  addIconTool('calendar', t('world.hud.myDay'), 'worldMyday', ports.openMyDay);
  addIconTool('monitor', t('world.hud.resources'), 'worldResources', ports.openResources);
  addIconTool('cog', t('world.hud.settings'), 'worldSettings', ports.openSettings);
  tools.hidden = tools.childElementCount === 0;

  const time = el('time', 'w-clock', bar);
  let editionBtn: HTMLButtonElement | null = null;
  if (ports.openEdition) {
    const openEdition = ports.openEdition;
    editionBtn = createButton({
      label: t('world.hud.edition'),
      size: 'sm',
      onClick: () => openEdition(),
    });
    editionBtn.classList.add('w-edition');
    editionBtn.dataset.worldEdition = '';
    editionBtn.title = t('world.hud.editionTitle');
    bar.append(editionBtn);
  }
  const classic = createButton({ label: t('world.hud.classic'), size: 'sm', onClick: () => ports.classic() });
  classic.classList.add('w-classic');
  classic.dataset.worldClassic = '';
  bar.append(classic);

  return {
    element: bar,
    setEditionBadge(tier: 'self_hosted' | 'community' | 'pro' | 'lab' | 'enterprise') {
      if (!editionBtn) return;
      editionBtn.dataset.tier = tier;
      editionBtn.textContent = tier === 'self_hosted'
        ? t('world.hud.editionSelfHosted')
        : tier === 'pro'
          ? 'Studio · PRO'
          : tier === 'lab'
            ? 'Studio · LAB'
            : tier === 'enterprise'
              ? 'Studio · ENT'
              : t('world.hud.edition');
    },
    update(view: HudView) {
      dot.dataset.state = view.push;
      dot.title = t(view.push === 'live' ? 'world.sync.live' : view.push === 'connecting' ? 'world.sync.connecting' : 'world.sync.offline');
      const set = (node: HTMLElement, count: number, text: string) => {
        node.hidden = count === 0;
        if (node.textContent !== text) node.textContent = text;
      };
      set(chips.loading, view.loading ? 1 : 0, t('common.loading'));
      set(chips.decisions, view.decisions, t('world.hud.decisions', { count: view.decisions }));
      set(chips.failedWorkers, view.failedWorkers ?? 0, t('world.hud.failedWorkers', { count: view.failedWorkers ?? 0 }));
      set(chips.queueDepth, view.queueDepth ?? 0, t('world.hud.queueDepth', { count: view.queueDepth ?? 0 }));
      set(chips.exceptions, view.exceptions, t('world.hud.exceptions', { count: view.exceptions }));
      set(chips.deliverables, view.deliverables, t('world.hud.deliverables', { count: view.deliverables }));
      set(chips.working, view.working, t('world.hud.working', { count: view.working }));
      set(chips.reports, view.reports, t('world.hud.reports', { count: view.reports }));
      set(chips.routine, view.routine, t('world.hud.routine', { count: view.routine }));
      if (payrollBtn && payrollAmount) {
        const wage = view.companyWageCny ?? 0;
        const saved = view.companyCacheSavingsCny ?? 0;
        const formatted = formatWageCny(wage);
        const label = t('world.hud.payroll', { wage: formatted });
        if (payrollAmount.textContent !== label) payrollAmount.textContent = label;
        payrollBtn.dataset.wage = formatted;
        payrollBtn.dataset.active = String(view.working > 0);
        payrollBtn.title = saved >= 0.01
          ? t('world.hud.payrollHintSaved', { wage: formatted, saved: formatWageCny(saved) })
          : t('world.hud.payrollHint');
      }
      if (ddlBtn && ddlText) {
        const badge = view.ddlBadge ?? null;
        ddlBtn.hidden = !badge;
        if (badge) {
          if (ddlText.textContent !== badge.label) ddlText.textContent = badge.label;
          if (ddlBtn.title !== badge.title) ddlBtn.title = badge.title;
          if (ddlBtn.dataset.tone !== badge.tone) ddlBtn.dataset.tone = badge.tone;
        }
      }
      const text = clock(view.now);
      if (time.textContent !== text) time.textContent = text;
      time.dateTime = safeIsoString(view.now);
    },
  };
}
