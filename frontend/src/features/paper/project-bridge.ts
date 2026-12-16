/**
 * Seamless bidirectional bridge between Project views (`#/world`, Project Coordinator)
 * and Paper Mode (`#/paper`).
 *
 * Owns the active project-bound paper state, pending navigation handoff,
 * completed fast-read checklist progress, and active LaTeX source inspection slot.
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
  completedSteps: Set<string>;
  sourceInspection: ActiveSourceInspection | null;
}

type BridgeListener = () => void;

let pendingHandoff: ProjectPaperHandoff | null = null;
let activeState: ActiveProjectPaperState | null = null;
const listeners = new Set<BridgeListener>();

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
  const prev = activeState;
  const sameProject = prev?.overview.project_id === overview.project_id;
  const chosenId = options.manuscriptId
    && overview.manuscripts.some(m => m.id === options.manuscriptId)
    ? options.manuscriptId
    : sameProject && overview.manuscripts.some(m => m.id === prev!.manuscriptId)
      ? prev!.manuscriptId
      : overview.primary_manuscript_id ?? overview.manuscripts[0]?.id ?? '';

  activeState = {
    overview,
    manuscriptId: chosenId,
    activeSubTab: options.guideView ?? (sameProject ? prev!.activeSubTab : 'roadmap'),
    highlightedStepId: options.stepId ?? '',
    completedSteps: sameProject ? new Set(prev!.completedSteps) : new Set<string>(),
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
  if (!activeState) return;
  activeState = null;
  emit();
}

export function setActiveFastReadSubTab(subTab: FastReadSubTab): void {
  if (!activeState || activeState.activeSubTab === subTab) return;
  activeState.activeSubTab = subTab;
  emit();
}

export function toggleFastReadStepCompleted(stepId: string): void {
  if (!activeState || !stepId) return;
  if (activeState.completedSteps.has(stepId)) activeState.completedSteps.delete(stepId);
  else activeState.completedSteps.add(stepId);
  emit();
}

export function openActiveProjectSource(sourceFile: string, line: number | null = null): void {
  if (!activeState || !sourceFile) return;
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
  activeState.sourceInspection = null;
  emit();
  return next;
}

export async function refreshActiveProjectPaper(): Promise<PaperProjectOverview | null> {
  if (!activeState) return null;
  const target = activeState.overview.project_path || activeState.overview.project_id;
  const fresh = await fetchProjectPaperOverview(target, { force: true });
  if (fresh && fresh.is_paper_project) {
    setActiveProjectPaper(fresh, { manuscriptId: activeState.manuscriptId });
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
