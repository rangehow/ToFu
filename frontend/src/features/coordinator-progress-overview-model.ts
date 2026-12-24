/** Owner labels and the all-coordinators overview model.
 *
 * The task progress board belongs to one coordinator at a time; this module
 * names that owner and projects the owner-wide GET /api/v4/project/coordination/summary
 * into the "全部负责人" overview: pinned groups first (needs_owner_decision,
 * needs_external_resource) built from the shared wait-kind classifier, then
 * every coordinator's remaining open tasks. Pure; no DOM or reads.
 */
import type { CoordinationProjectSummary, CoordinationSummary } from '../api/endpoint-registry/project';
import type { CoordinatorProgressWaitKind } from '../api/project-coordination.generated';
import { t } from '../i18n';
import { localizeRoleTitle } from '../conversation/presentation/shell-localization';
import {
  classifyPendingTask, coordinatorProgressText, coordinatorTaskStatus, pendingTaskWaitDetail,
} from './coordinator-progress-summary';

export type CoordinatorOwnerKind = 'router' | 'watchdog' | 'project';

export interface CoordinatorOwnerIdentity {
  kind: CoordinatorOwnerKind;
  projectPath: string;
  /** Folder name of the owning project, when a folder names its directory. */
  folderName?: string;
}

export interface CoordinatorOverviewItem {
  ownerKey: string;
  ownerKind: CoordinatorOwnerKind;
  ownerLabel: string;
  projectPath: string;
  conversationId: string;
  /** True when this coordinator can be opened (available conversation). */
  available: boolean;
  title: string;
  detail: string;
  status: string;
  waitKind?: CoordinatorProgressWaitKind;
  taskKey?: string;
}

export interface CoordinatorOverviewGroup {
  key: string;
  label: string;
  items: CoordinatorOverviewItem[];
}

export interface CoordinatorOverviewOwnerGroup {
  key: string;
  label: string;
  items: CoordinatorOverviewItem[];
}

export interface CoordinatorOverviewModel {
  state: 'ready' | 'empty' | 'unavailable';
  /** Pinned groups in fixed order: needs_owner_decision, then needs_external_resource. */
  pinned: CoordinatorOverviewGroup[];
  /** Remaining open tasks grouped by coordinator, in owner order. */
  owners: CoordinatorOverviewOwnerGroup[];
}

const normPath = (path: string) => String(path || '').replace(/[/\\]+$/, '');
const say = (translation: Parameters<typeof coordinatorProgressText>[0], text: string) =>
  coordinatorProgressText(translation, text);

/** The summary item of one owner; router/watchdog are single slots, projects match by path. */
export function coordinatorSummaryItem(
  summary: CoordinationSummary | null | undefined,
  owner: { kind: CoordinatorOwnerKind; projectPath: string },
): CoordinationProjectSummary | null {
  if (!summary || typeof summary !== 'object') return null;
  if (owner.kind === 'router') return summary.router ?? null;
  if (owner.kind === 'watchdog') return summary.watchdog ?? null;
  const path = normPath(owner.projectPath);
  return (Array.isArray(summary.projects) ? summary.projects : [])
    .find(item => item && typeof item.projectPath === 'string' && normPath(item.projectPath) === path) ?? null;
}

/** The server-supplied coordinator name, when present and non-empty. */
export function coordinatorTitleOf(item: CoordinationProjectSummary | null | undefined): string {
  const raw = (item as { coordinatorTitle?: unknown } | null | undefined)?.coordinatorTitle;
  return typeof raw === 'string' ? raw.trim() : '';
}

/** Project display name: the registered folder name, then the directory basename. */
export function coordinatorProjectName(folderName: string | undefined, projectPath: string): string {
  const folder = (folderName ?? '').trim();
  if (folder) return folder;
  return normPath(projectPath).split(/[/\\]/).filter(Boolean).pop() ?? '';
}

/** Role/folder fallback when the summary carries no coordinator name. */
export function coordinatorOwnerFallback(kind: CoordinatorOwnerKind, folderName: string | undefined, projectPath: string): string {
  if (kind === 'router') return t('globalRouter.entry');
  if (kind === 'watchdog') return t('routerWatchdog.entry');
  return coordinatorProjectName(folderName, projectPath) || t('projectCoordination.coordinator');
}

/** Single owner-label resolver shared by the card heading, sidebar row and overview.
 *
 * Router and Watchdog keep their server coordinatorTitle (role fallback when
 * absent). A project is always named by its project (registered folder name or
 * directory basename) so projects sharing a generic coordinatorTitle stay
 * distinguishable; a differing coordinatorTitle is kept as a suffix, and the
 * title alone (or the role fallback) answers only when no project name exists. */
export function coordinatorOwnerLabelOf(
  kind: CoordinatorOwnerKind,
  projectPath: string,
  folderName: string | undefined,
  summaryItem: CoordinationProjectSummary | null | undefined,
): string {
  const rawTitle = coordinatorTitleOf(summaryItem);
  const title = rawTitle ? localizeRoleTitle(rawTitle, t) : '';
  if (kind === 'router') return title || t('globalRouter.entry');
  if (kind === 'watchdog') return title || t('routerWatchdog.entry');
  const name = coordinatorProjectName(folderName, projectPath);
  if (!name) return title || t('projectCoordination.coordinator');
  if (!title || title.toLowerCase() === name.toLowerCase()) return name;
  return `${name} · ${title}`;
}

/** Owner label resolved through the one project/router/watchdog precedence. */
export function coordinatorOwnerLabel(
  owner: CoordinatorOwnerIdentity,
  summary: CoordinationSummary | null | undefined,
): string {
  return coordinatorOwnerLabelOf(owner.kind, owner.projectPath, owner.folderName, coordinatorSummaryItem(summary, owner));
}

function ownerKeyOf(item: CoordinationProjectSummary, kind: CoordinatorOwnerKind): string {
  return `${kind}:${normPath(item.projectPath)}:${item.conversationId || ''}`;
}

function ownerLabelOf(
  item: CoordinationProjectSummary,
  kind: CoordinatorOwnerKind,
  folderNameFor: ((path: string) => string | undefined) | undefined,
): string {
  return coordinatorOwnerLabelOf(kind, item.projectPath, folderNameFor?.(item.projectPath), item);
}

function openItemsOf(
  item: CoordinationProjectSummary,
  ownerKey: string,
  ownerLabel: string,
  kind: CoordinatorOwnerKind,
): CoordinatorOverviewItem[] {
  const board = item.progress?.board;
  if (!board || !Array.isArray(board.tasks) || board.tasks.length === 0) return [];
  const translation = item.progress?.translation;
  const keys = item.progress?.taskKeys?.length === board.tasks.length ? item.progress.taskKeys : undefined;
  const keyedEvidence = keys && item.progress?.progressEvidence
    ? new Map(item.progress.progressEvidence.map(row => [row.taskKey, row]))
    : null;
  const positionalEvidence = !keys && item.progress?.progressEvidence?.length === board.tasks.length
    ? item.progress.progressEvidence : undefined;
  const openQuestionIds = new Set((item.openQuestions ?? [])
    .map(question => typeof question.guidanceId === 'string' ? question.guidanceId.trim() : '')
    .filter(Boolean));
  const available = item.availability === 'available' && !!item.conversationId;
  const items: CoordinatorOverviewItem[] = [];
  board.tasks.forEach((task, index) => {
    const status = coordinatorTaskStatus(task.status, task.reason, task.blocker);
    if (status === 'completed' || status === 'cancelled') return;
    const key = keys?.[index];
    const evidence = key ? keyedEvidence?.get(key) : positionalEvidence?.[index];
    const waitKind = classifyPendingTask(task, evidence, openQuestionIds);
    const detail = pendingTaskWaitDetail(task, waitKind, text => say(translation, text));
    items.push({
      ownerKey, ownerKind: kind, ownerLabel,
      projectPath: item.projectPath || '', conversationId: item.conversationId || '', available,
      title: say(translation, task.title), detail, status, waitKind,
      ...(key ? { taskKey: key } : {}),
    });
  });
  return items;
}

function pinKeyOf(waitKind: CoordinatorProgressWaitKind | undefined): 'needs_owner_decision' | 'needs_external_resource' | undefined {
  if (waitKind === 'owner_decision' || waitKind === 'owner_action' || waitKind === 'dangling_decision') return 'needs_owner_decision';
  if (waitKind === 'external_resource' || waitKind === 'terminal_limit') return 'needs_external_resource';
  return undefined;
}

const PIN_ORDER = ['needs_owner_decision', 'needs_external_resource'] as const;
const PIN_LABEL_KEY = {
  needs_owner_decision: 'coordinatorProgress.overview.pin.needs_owner_decision',
  needs_external_resource: 'coordinatorProgress.overview.pin.needs_external_resource',
} as const;

/** Builds the owner-wide overview. Pinned blocker groups come first; a task
 * appears once there, never again under its coordinator's remaining work. */
export function buildCoordinatorOverview(
  summary: CoordinationSummary | null | undefined,
  folderNameFor?: (path: string) => string | undefined,
): CoordinatorOverviewModel {
  const emptyPinned = (): CoordinatorOverviewGroup[] => PIN_ORDER.map(key => ({
    key, label: t(PIN_LABEL_KEY[key]), items: [],
  }));
  if (!summary || typeof summary !== 'object'
    || (!summary.router && !summary.watchdog && !Array.isArray(summary.projects))) {
    return { state: 'unavailable', pinned: emptyPinned(), owners: [] };
  }
  const owners: Array<{ item: CoordinationProjectSummary; kind: CoordinatorOwnerKind }> = [];
  if (summary.router) owners.push({ item: summary.router, kind: 'router' });
  if (summary.watchdog) owners.push({ item: summary.watchdog, kind: 'watchdog' });
  const seen = new Set<string>();
  for (const project of Array.isArray(summary.projects) ? summary.projects : []) {
    if (!project || typeof project.projectPath !== 'string') continue;
    const norm = normPath(project.projectPath);
    if (seen.has(norm)) continue;
    seen.add(norm);
    owners.push({ item: project, kind: 'project' });
  }
  const pinnedByKey = new Map(PIN_ORDER.map(key => [key, [] as CoordinatorOverviewItem[]]));
  const ownerGroups: CoordinatorOverviewOwnerGroup[] = [];
  let total = 0;
  for (const { item, kind } of owners) {
    const label = ownerLabelOf(item, kind, folderNameFor);
    const ownerKey = ownerKeyOf(item, kind);
    const items = openItemsOf(item, ownerKey, label, kind);
    const remaining: CoordinatorOverviewItem[] = [];
    for (const entry of items) {
      total += 1;
      const pin = pinKeyOf(entry.waitKind);
      if (pin) pinnedByKey.get(pin)!.push(entry);
      else remaining.push(entry);
    }
    if (remaining.length) ownerGroups.push({ key: ownerKey, label, items: remaining });
  }
  const pinned = PIN_ORDER.map(key => ({
    key, label: t(PIN_LABEL_KEY[key]), items: pinnedByKey.get(key) ?? [],
  }));
  return { state: total === 0 ? 'empty' : 'ready', pinned, owners: ownerGroups };
}
