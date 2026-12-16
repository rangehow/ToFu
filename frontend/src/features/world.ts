import '../styles/application/27-world-office.css';
/** Lazy office-world composition: only this adapter knows the application shell. The world reads live
 * data itself (read-only) and reaches the shell through explicit ports: the application's push owner for
 * wake hints, the right dock (`brief` / `chat` / `payroll` / `desk` + wide toggle), unsuspending the
 * shared ConversationTurnStore transport ONLY while docked `chat` is open, launching in-office chats,
 * questions, Settings, Command Palette, My Day, Project Brain, Debug Inspector and New Project dialogs
 * without forcing the user back to the classic Session UI. */
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { featureRegistry, readLiveRuntimeBinding } from '../feature-registry';
import { goToWorkspace, hasMountedWorkspace, mountWorkspacePage, showWorkspace } from '../application-shell/page-host';
import { rememberLanding } from '../application-shell/landing';
import { mountWorld, type WorldShell } from './world/app';
import type { PushFrame, PushPort } from './world/live';
import type { ChoicePorts } from '../rich-response/choices';
import { cancelPendingReveal, openConversationTurn } from './lead-deliverables/open';
import { apiTransport } from '../api/transport';
import { createEndpointPorts } from '../api/endpoint-registry/ports';
import { createProjectEndpoints } from '../api/endpoint-registry/project';
import { createArtifactsEndpoints } from '../api/endpoint-registry/artifacts';

const artifactUrls = createArtifactsEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));

type PushHandler = (frame: PushFrame) => void;

function pushPort(): PushPort | null {
  const subscribe = readLiveRuntimeBinding('pushSubscribe') as ((channel: string, taskId: string, handler: PushHandler) => void) | undefined;
  const unsubscribe = readLiveRuntimeBinding('pushUnsubscribe') as ((channel: string, taskId: string, handler: PushHandler) => void) | undefined;
  const connected = readLiveRuntimeBinding('pushIsConnected') as (() => boolean) | undefined;
  const reconnect = readLiveRuntimeBinding('pushOnReconnect') as ((listener: () => void) => () => void) | undefined;
  if (typeof subscribe !== 'function' || typeof unsubscribe !== 'function') return null;
  return {
    subscribe(channel, handler) {
      subscribe(channel, '*', handler);
      return () => unsubscribe(channel, '*', handler);
    },
    connected: () => typeof connected === 'function' && connected(),
    onReconnect: listener => (typeof reconnect === 'function' ? reconnect(listener) : () => {}),
  };
}

function invokeAppAction(name: string, args: unknown[] = []): void {
  const modules = window.TofuModules as {
    resolveAction?(key: string): ((...a: unknown[]) => unknown) | undefined;
    invokeFeature?(key: string, a: readonly unknown[], fn: (...x: unknown[]) => unknown): unknown;
  } | undefined;
  const action = modules?.resolveAction?.(name);
  if (typeof action === 'function') {
    if (typeof modules?.invokeFeature === 'function') {
      void modules.invokeFeature(name, args, action);
    } else {
      action(...args);
    }
    return;
  }
  const bound = readLiveRuntimeBinding(name) as ((...a: unknown[]) => unknown) | undefined;
  if (typeof bound === 'function') { bound(...args); return; }
  const fallback = (featureRegistry as unknown as Record<string, unknown>)[name];
  if (typeof fallback === 'function') (fallback as (...a: unknown[]) => unknown)(...args);
}

type OpenAtQuestion = (conversationId: string, question: { turnId: string; ordinal?: number; guidanceId: string } | null) => Promise<boolean>;
type AnswerPorts = (conversationId: string, turnId: string,
  options?: { deferDisplayTranslation?: boolean }) => ChoicePorts;

let activeWorldPage: ReturnType<typeof mountWorld> | null = null;

export function openWorld(): void {
  // Arriving in the office (the classic top bar's link, an address or the landing) makes it the landing view.
  rememberLanding('world');
  if (hasMountedWorkspace('world')) { showWorkspace('world'); return; }
  if (activeWorldPage) {
    activeWorldPage.dispose();
    activeWorldPage = null;
  }
  const legacy = featureRegistry as unknown as Record<string, any>;
  if (legacy.paperMode) legacy.exitPaperMode?.();
  if (legacy.imageGenMode) legacy.exitImageGenMode?.();
  showWorkspace('world');
  const root = document.getElementById('worldPageContainer');
  if (!root) throw new Error('World page container is missing');
  let leaving = false;
  let handoff: (() => void) | null = null;
  const leaveFor = (open: () => void) => {
    handoff = open;
    goToWorkspace('chat');
  };
  let page: ReturnType<typeof mountWorld> | null = null;
  const shell: WorldShell = {
    openConversation(conversationId, turn) {
      leaveFor(() => openConversationTurn(conversationId, turn));
    },
    openQuestion(conversationId, question) {
      leaveFor(() => {
        cancelPendingReveal();
        const openAt = readLiveRuntimeBinding('openConversationAtQuestion') as OpenAtQuestion | undefined;
        if (typeof openAt === 'function') void openAt(conversationId, question);
        else legacy.loadConversation?.(conversationId);
      });
    },
    setChatSuspended(suspended) {
      if (leaving) return;
      const turns = readLiveRuntimeBinding('ConversationTurnStore') as { setTransportSuspended?(s: boolean): void } | undefined;
      turns?.setTransportSuspended?.(suspended);
    },
    openDockedConversation(conversationId, turn) {
      cancelPendingReveal();
      openConversationTurn(conversationId, turn);
    },
    openDockedQuestion(conversationId, question) {
      cancelPendingReveal();
      const openAt = readLiveRuntimeBinding('openConversationAtQuestion') as OpenAtQuestion | undefined;
      if (typeof openAt === 'function') void openAt(conversationId, question);
      else legacy.loadConversation?.(conversationId);
    },
    startNewChat() {
      cancelPendingReveal();
      invokeAppAction('newChat');
    },
    answerPorts(conversationId, turnId) {
      const ports = readLiveRuntimeBinding('guidanceAnswerPorts') as AnswerPorts | undefined;
      // The office panel shows the question as written first; its reading-language copy follows.
      return typeof ports === 'function' ? ports(conversationId, turnId, { deferDisplayTranslation: true }) : undefined;
    },
    downloadUrl: artifactId => artifactUrls.downloadUrl(artifactId),
    async confirmDefault(coordinatorId, guidanceId) {
      const project = createProjectEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));
      await project.confirmOwnerQuestionDefault({ coordinatorId, guidanceId });
    },
    async reviveBoard(request) {
      const project = createProjectEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));
      return project.reviveCoordinatorProgress(request);
    },
    async archiveLimits(projectPath) {
      const project = createProjectEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));
      return project.pruneCoordinatorProgress({
        path: projectPath,
        prune_completed: false,
        prune_cancelled: false,
        prune_limits: true,
        prune_orphaned_dispatches: false,
      });
    },
    // The dock is the body's data-conversation-dock (01-workspace-dock.css places the column from it).
    dock: mode => {
      if (!leaving) {
        document.body.dataset.conversationDock = mode;
        if (mode === 'chat') {
          (readLiveRuntimeBinding('flushDeferredPresence') as (() => void) | undefined)?.();
        }
      }
    },
    setDockWide: wide => {
      if (leaving) return;
      if (wide) document.body.dataset.dockWide = 'true';
      else delete document.body.dataset.dockWide;
    },
    classic: () => { rememberLanding('chat'); goToWorkspace('chat'); },
    async activateOffice() {
      const project = createProjectEndpoints(createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'));
      const router = await project.ensureGlobalRouter();
      if (router?.conversationId && page) {
        page.openDockedChat(router.conversationId, null);
      } else {
        goToWorkspace('chat');
      }
    },
    openPaper: () => { goToWorkspace('paper'); },
    openResources: () => { goToWorkspace('resources'); },
    openSettings: () => { invokeAppAction('openSettings'); },
    openCommandPalette: () => { invokeAppAction('openCommandPalette'); },
    openMyDay: () => { invokeAppAction('openDailyReport'); },
    openProjectBrain: projectPath => {
      invokeAppAction('openProjectBrain', projectPath ? [{ path: projectPath }] : []);
    },
    toggleDebug: () => { invokeAppAction('toggleDebug'); },
    createProject: () => { invokeAppAction('_promptCreateFolder'); },
    openSubscriptions: () => { invokeAppAction('jumpToSetting', ['oauth']); },
    openEdition: () => { invokeAppAction('jumpToSetting', ['edition']); },
    async readEditionTier() {
      const { createLicensingEndpoints } = await import('../api/endpoint-registry/licensing');
      const endpoints = createLicensingEndpoints(
        createEndpointPorts(apiTransport, () => document.documentElement.lang || 'zh'),
      );
      const status = await endpoints.status();
      return status?.tier ?? null;
    },
    push: pushPort(),
  };
  page = mountWorld(root, shell);
  activeWorldPage = page;
  // The dock belongs to the office: leaving it leaves no dock behind in the next workspace.
  mountWorkspacePage(() => {
    leaving = true;
    cancelPendingReveal();
    if (activeWorldPage === page) activeWorldPage = null;
    page?.dispose();
    delete document.body.dataset.conversationDock;
    delete document.body.dataset.dockWide;
    const open = handoff;
    handoff = null;
    open?.();
    queueMicrotask(() => {
      (readLiveRuntimeBinding('flushDeferredPresence') as (() => void) | undefined)?.();
    });
  }, page.route);
}
(featureRegistry as unknown as Record<string, unknown>).openWorld = openWorld;
export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  return invokeFeatureEntry('world', name, args, stub);
}
