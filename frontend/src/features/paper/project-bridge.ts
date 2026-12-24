/**
 * Seamless bidirectional bridge between Project views (`#/world`, Project Coordinator)
 * and Paper Mode (`#/paper`).
 *
 * Owns the single source of truth for `(projectId, manuscriptId, activeSubTab,
 * highlightedStepId)`, per-manuscript completed fast-read checklist progress,
 * active LaTeX source inspection slot, pending navigation handoff, and
 * abort-fenced overview refreshes.
 */
import { goToWorkspace } from '../../application-shell/page-host';
import { featureRegistry } from '../../feature-registry';
import {
  fetchProjectPaperOverview,
  type PaperManuscriptOverview,
  type PaperProjectOverview,
} from './project-overview-client';

export type FastReadSubTab = 'roadmap' | 'outline' | 'figures' | 'checks';

export interface ProjectPaperHandoff {
  projectPath: string;
  projectId?: string;
  manuscriptId?: string;
  overview?: PaperProjectOverview;
  page?: number | null;
  sectionAnchor?: string;
  sourceFile?: string;
  line?: number | null;
  stepId?: string;
  guideView?: FastReadSubTab;
  tab?: 'overview' | 'qa' | 'report' | 'review';
}

export interface ActiveSourceInspection {
  projectPath: string;
  projectId: string;
  sourceFile: string;
  line: number | null;
}

export interface ActiveProjectPaperState {
  overview: PaperProjectOverview;
  manuscriptId: string;
  activeSubTab: FastReadSubTab;
  highlightedStepId: string;
  /** Completed reading-guide step IDs for the currently selected manuscript. */
  completedSteps: Set<string>;
  sourceInspection: ActiveSourceInspection | null;
}

type BridgeListener = () => void;

let pendingHandoff: ProjectPaperHandoff | null = null;
let activeState: ActiveProjectPaperState | null = null;
let refreshGeneration = 0;
let refreshController: AbortController | null = null;
const listeners = new Set<BridgeListener>();
/** Completed steps keyed by `${projectId}::${manuscriptId}` so sibling papers stay independent. */
const completedByManuscript = new Map<string, Set<string>>();
/** Deliberate, session-only snapshots. No manuscript text or reviewer prose. */
export const pinnedReviews = new Map<string, { hash: string; scores: Record<string, number> }>();
/** Last selected manuscript per project ID (and normalized path) so Showcase <-> Paper Mode stay synced. */
const selectedByProject = new Map<string, string>();

function normalizeProjectKey(raw: string): string {
  return raw.trim().replace(/[/\\]+$/, '');
}

function manuscriptProgressKey(projectId: string, manuscriptId: string): string {
  return `${projectId}::${manuscriptId}`;
}

function readCompletedSteps(projectId: string, manuscriptId: string): Set<string> {
  const existing = completedByManuscript.get(manuscriptProgressKey(projectId, manuscriptId));
  return existing ? new Set(existing) : new Set<string>();
}

function rememberSelectedManuscript(overview: PaperProjectOverview, manuscriptId: string): void {
  if (!manuscriptId) return;
  if (overview.project_id) selectedByProject.set(overview.project_id, manuscriptId);
  if (overview.project_path) selectedByProject.set(normalizeProjectKey(overview.project_path), manuscriptId);
}

export function getRememberedProjectManuscript(projectPathOrId: string): string {
  const key = normalizeProjectKey(projectPathOrId);
  return key ? selectedByProject.get(key) ?? '' : '';
}

export function setRememberedProjectManuscript(
  overview: PaperProjectOverview,
  manuscriptId: string,
): void {
  if (!overview.manuscripts.some(m => m.id === manuscriptId)) return;
  rememberSelectedManuscript(overview, manuscriptId);
  if (activeState && activeState.overview.project_id === overview.project_id && activeState.manuscriptId !== manuscriptId) {
    activeState.manuscriptId = manuscriptId;
    activeState.completedSteps = readCompletedSteps(overview.project_id, manuscriptId);
    activeState.sourceInspection = null;
    emit();
  }
}

export function cancelProjectPaperRefresh(): void {
  refreshGeneration += 1;
  refreshController?.abort();
  refreshController = null;
}

function emit(): void {
  for (const listener of [...listeners]) {
    try { listener(); } catch { /* isolated listener */ }
  }
}

export function subscribeProjectPaperBridge(listener: BridgeListener): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

export function getActiveProjectPaper(): ActiveProjectPaperState | null {
  return activeState;
}

export function getActiveProjectManuscript(): PaperManuscriptOverview | null {
  if (!activeState) return null;
  const list = activeState.overview.manuscripts;
  return list.find(m => m.id === activeState!.manuscriptId) ?? list[0] ?? null;
}

export function setActiveProjectPaper(
  overview: PaperProjectOverview,
  options: {
    manuscriptId?: string;
    guideView?: FastReadSubTab;
    stepId?: string;
    sourceFile?: string;
    line?: number | null;
  } = {},
): ActiveProjectPaperState {
  cancelProjectPaperRefresh();
  const prev = activeState;
  const sameProject = prev?.overview.project_id === overview.project_id;
  const remembered = getRememberedProjectManuscript(overview.project_id)
    || getRememberedProjectManuscript(overview.project_path);

  const chosenId = options.manuscriptId
    && overview.manuscripts.some(m => m.id === options.manuscriptId)
    ? options.manuscriptId
    : sameProject && overview.manuscripts.some(m => m.id === prev!.manuscriptId)
      ? prev!.manuscriptId
      : remembered && overview.manuscripts.some(m => m.id === remembered)
        ? remembered
        : overview.primary_manuscript_id ?? overview.manuscripts[0]?.id ?? '';

  rememberSelectedManuscript(overview, chosenId);

  activeState = {
    overview,
    manuscriptId: chosenId,
    activeSubTab: options.guideView ?? (sameProject ? prev!.activeSubTab : 'roadmap'),
    highlightedStepId: options.stepId ?? '',
    completedSteps: readCompletedSteps(overview.project_id, chosenId),
    sourceInspection: options.sourceFile
      ? {
          projectPath: overview.project_path,
          projectId: overview.project_id,
          sourceFile: options.sourceFile,
          line: options.line ?? null,
        }
      : null,
  };
  emit();
  return activeState;
}

export function clearActiveProjectPaper(): void {
  cancelProjectPaperRefresh();
  if (!activeState) return;
  activeState = null;
  emit();
}

export function resetProjectPaperBridgeMemory(): void {
  pinnedReviews.clear();
  completedByManuscript.clear();
  selectedByProject.clear();
  clearActiveProjectPaper();
  pendingHandoff = null;
}

export function setActiveFastReadSubTab(subTab: FastReadSubTab): void {
  if (!activeState || activeState.activeSubTab === subTab) return;
  activeState.activeSubTab = subTab;
  activeState.sourceInspection = null;
  activeState.highlightedStepId = '';
  emit();
}

export function toggleFastReadStepCompleted(stepId: string): void {
  if (!activeState || !stepId) return;
  const key = manuscriptProgressKey(activeState.overview.project_id, activeState.manuscriptId);
  if (activeState.completedSteps.has(stepId)) activeState.completedSteps.delete(stepId);
  else activeState.completedSteps.add(stepId);
  completedByManuscript.set(key, new Set(activeState.completedSteps));
  emit();
}

export function openActiveProjectSource(sourceFile: string, line: number | null = null): void {
  if (!activeState || !sourceFile || sourceFile.endsWith('/')) return;
  activeState.sourceInspection = {
    projectPath: activeState.overview.project_path,
    projectId: activeState.overview.project_id,
    sourceFile,
    line,
  };
  emit();
}

export function closeActiveProjectSource(): void {
  if (!activeState || !activeState.sourceInspection) return;
  activeState.sourceInspection = null;
  emit();
}

export function selectActiveProjectManuscript(manuscriptId: string): PaperManuscriptOverview | null {
  if (!activeState) return null;
  const next = activeState.overview.manuscripts.find(m => m.id === manuscriptId);
  if (!next) return null;
  activeState.manuscriptId = next.id;
  activeState.highlightedStepId = '';
  activeState.completedSteps = readCompletedSteps(activeState.overview.project_id, next.id);
  activeState.sourceInspection = null;
  rememberSelectedManuscript(activeState.overview, next.id);
  emit();
  return next;
}

export async function refreshActiveProjectPaper(): Promise<PaperProjectOverview | null> {
  if (!activeState) return null;
  const startProjectId = activeState.overview.project_id;
  const startManuscriptId = activeState.manuscriptId;
  const target = activeState.overview.project_path || startProjectId;

  cancelProjectPaperRefresh();
  const generation = refreshGeneration;
  const controller = new AbortController();
  refreshController = controller;

  const fresh = await fetchProjectPaperOverview(target, { force: true, signal: controller.signal });
  if (
    controller.signal.aborted
    || generation !== refreshGeneration
    || !activeState
    || activeState.overview.project_id !== startProjectId
  ) {
    return null;
  }
  refreshController = null;
  if (fresh && fresh.is_paper_project) {
    const keepId = activeState.manuscriptId || startManuscriptId;
    setActiveProjectPaper(fresh, { manuscriptId: keepId });
  }
  return fresh;
}

export function peekPendingProjectHandoff(): ProjectPaperHandoff | null {
  return pendingHandoff;
}

export function consumePendingProjectHandoff(): ProjectPaperHandoff | null {
  const next = pendingHandoff;
  pendingHandoff = null;
  return next;
}

/**
 * Open a paper-centric project directly in Paper Mode (from `#/world`, Project
 * Coordinator, or inside Paper Mode's project switcher), landing on the exact
 * PDF page, Fast-Read Guide step, or LaTeX source file requested.
 */
export function openProjectInPaperMode(handoff: ProjectPaperHandoff): void {
  const registry = featureRegistry as unknown as Record<string, unknown>;
  const applyNow = registry._applyProjectPaperHandoff as
    | ((h: ProjectPaperHandoff) => Promise<void> | void)
    | undefined;

  if (registry.paperMode && typeof applyNow === 'function') {
    pendingHandoff = null;
    void applyNow(handoff);
    return;
  }

  pendingHandoff = handoff;
  goToWorkspace('paper');
}
