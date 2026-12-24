// @ts-check
/* Generated lazy retained runtime: presence. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { t } from '../i18n/index';
import { escapeHtml } from '../html-safety';
import { entityRecordValues } from '../core/entity-record';
import { createProjectCoordinationSurface } from '../features/project-coordination-surface';
import { createGlobalRouterEntry } from '../features/global-router';
import { createRouterWatchdogEntry } from '../features/router-watchdog';
import { createSameTaskReadJoin } from '../features/project-coordination-read-join';
import { createCoordinatorConversationGroups } from '../features/coordinator-conversation-group';
import { coordinatorWorkerStatus } from '../features/coordinator-worker-status';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('presence runtime dependency is unavailable: Api');
const getActiveConv = runtimeScope.getActiveConv;
if (typeof getActiveConv !== 'function') throw new Error('presence runtime dependency is unavailable: getActiveConv');
const _getConvProjectPath = runtimeScope._getConvProjectPath;
if (typeof _getConvProjectPath !== 'function') throw new Error('presence runtime dependency is unavailable: _getConvProjectPath');
const projectState = runtimeScope.projectState;
if (!projectState || typeof projectState !== 'object') throw new Error('presence runtime dependency is unavailable: projectState');
const getFolders = runtimeScope.getFolders;
if (typeof getFolders !== 'function') throw new Error('presence runtime dependency is unavailable: getFolders');
const getActiveFolderId = runtimeScope.getActiveFolderId;
if (typeof getActiveFolderId !== 'function') throw new Error('presence runtime dependency is unavailable: getActiveFolderId');
const conversations = runtimeScope.conversations;
if (!conversations || typeof conversations !== 'object') throw new Error('presence runtime dependency is unavailable: conversations');
const pushSubscribe = runtimeScope.pushSubscribe;
if (typeof pushSubscribe !== 'function') throw new Error('presence runtime dependency is unavailable: pushSubscribe');
const pushUnsubscribe = runtimeScope.pushUnsubscribe;
if (typeof pushUnsubscribe !== 'function') throw new Error('presence runtime dependency is unavailable: pushUnsubscribe');
const pushOnReconnect = runtimeScope.pushOnReconnect;
if (typeof pushOnReconnect !== 'function') throw new Error('presence runtime dependency is unavailable: pushOnReconnect');
const _compareModelsByDisplayName = runtimeScope._compareModelsByDisplayName;
if (typeof _compareModelsByDisplayName !== 'function') throw new Error('presence runtime dependency is unavailable: _compareModelsByDisplayName');
const _modelShortName = runtimeScope._modelShortName;
if (typeof _modelShortName !== 'function') throw new Error('presence runtime dependency is unavailable: _modelShortName');
const _promptRenameFolder = runtimeScope._promptRenameFolder;
if (typeof _promptRenameFolder !== 'function') throw new Error('presence runtime dependency is unavailable: _promptRenameFolder');
const renderConversationList = runtimeScope.renderConversationList;
if (typeof renderConversationList !== 'function') throw new Error('presence runtime dependency is unavailable: renderConversationList');
const _projectConversationNavigation = runtimeScope._projectConversationNavigation;
if (!_projectConversationNavigation || typeof _projectConversationNavigation !== 'object') throw new Error('presence runtime dependency is unavailable: _projectConversationNavigation');
const openProjectCoordinationWorkspace = runtimeScope.openProjectCoordinationWorkspace;
if (typeof openProjectCoordinationWorkspace !== 'function') throw new Error('presence runtime dependency is unavailable: openProjectCoordinationWorkspace');
const openCoordinatorTaskHistory = runtimeScope.openCoordinatorTaskHistory;
if (typeof openCoordinatorTaskHistory !== 'function') throw new Error('presence runtime dependency is unavailable: openCoordinatorTaskHistory');
const showToast = runtimeScope.showToast;
if (typeof showToast !== 'function') throw new Error('presence runtime dependency is unavailable: showToast');
const loadConversation = runtimeScope.loadConversation;
if (typeof loadConversation !== 'function') throw new Error('presence runtime dependency is unavailable: loadConversation');
const mergeConversationCatalogRows = runtimeScope.mergeConversationCatalogRows;
if (typeof mergeConversationCatalogRows !== 'function') throw new Error('presence runtime dependency is unavailable: mergeConversationCatalogRows');
const _buildConvItemHTML = runtimeScope._buildConvItemHTML;
if (typeof _buildConvItemHTML !== 'function') throw new Error('presence runtime dependency is unavailable: _buildConvItemHTML');
const _conversationDisplayTitle = runtimeScope._conversationDisplayTitle;
if (typeof _conversationDisplayTitle !== 'function') throw new Error('presence runtime dependency is unavailable: _conversationDisplayTitle');
const _CONV_WINDOW_PAGE = runtimeScope._CONV_WINDOW_PAGE;
if (_CONV_WINDOW_PAGE === undefined) throw new Error('presence runtime dependency is unavailable: _CONV_WINDOW_PAGE');
const _CONV_WINDOW_PREFETCH_PX = runtimeScope._CONV_WINDOW_PREFETCH_PX;
if (_CONV_WINDOW_PREFETCH_PX === undefined) throw new Error('presence runtime dependency is unavailable: _CONV_WINDOW_PREFETCH_PX');
const _swapActiveConvItem = runtimeScope._swapActiveConvItem;
if (typeof _swapActiveConvItem !== 'function') throw new Error('presence runtime dependency is unavailable: _swapActiveConvItem');
const _convStatusFlags = runtimeScope._convStatusFlags;
if (typeof _convStatusFlags !== 'function') throw new Error('presence runtime dependency is unavailable: _convStatusFlags');
const _hasProjectComposerDraft = runtimeScope._hasProjectComposerDraft;
if (typeof _hasProjectComposerDraft !== 'function') throw new Error('presence runtime dependency is unavailable: _hasProjectComposerDraft');
const newChat = runtimeScope.newChat;
if (typeof newChat !== 'function') throw new Error('presence runtime dependency is unavailable: newChat');
const _saveConvProjectPath = runtimeScope._saveConvProjectPath;
if (typeof _saveConvProjectPath !== 'function') throw new Error('presence runtime dependency is unavailable: _saveConvProjectPath');
/* ===== migrated source: presence.js ===== */
/* Narrow retained adapter for the typed conversation-first project surface.
 * Delete with retained project/catalog navigation; no presentation state here. */
(function wireProjectProjectionBar() {
  if (runtimeScope.__presenceWired) return;
  runtimeScope.__presenceWired = true;
  function norm(value) { return String(value || '').replace(/[/\\]+$/, ''); }
  function projectPath() {
    try {
      var conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
      var path = conv
        ? (typeof _getConvProjectPath === 'function'
          ? _getConvProjectPath(conv) : conv.projectPath)
        : '';
      if (!path && typeof projectState !== 'undefined' && projectState?.active) {
        path = projectState.path || '';
      }
      return norm(path);
    } catch (_error) { return ''; }
  }

  function sidebarFolder() {
    return typeof getFolders === 'function' && typeof getActiveFolderId === 'function'
      ? getFolders().find(function (item) { return item.id === getActiveFolderId(); }) : null;
  }
  function sidebarPath() {
    var folder = sidebarFolder();
    // The uncategorized view (!folder) has no selected project folder: its
    // sidebar leader slot always belongs to the Global Router (总负责人), never
    // to an unfiled chat's working directory, a stale projectState path, or a
    // pre-load race before GET /api/v4/router or getFolders() resolves.
    return folder ? norm(folder.projectPaths?.[0] || folder.projectPath || '') : '';
  }
  function scope(sidebarOnly) {
    var resolvePath = sidebarOnly ? sidebarPath : projectPath;
    var root = resolvePath();
    // The router home and the Watchdog location are not projects: the main
    // coordinator's card stands in that slot instead of a project Coordinator row.
    if (sidebarOnly && isRouterManaged(root)) return null;
    return projectScope(root, resolvePath, sidebarOnly);
  }
  function projectScope(root, resolvePath, sidebarOnly) {
    var conv = typeof getActiveConv === 'function' ? getActiveConv() : null;
    if (root !== projectPath()) conv = null;
    var api = typeof Api !== 'undefined' ? Api.project : null;
    if (!root || !api) return null;
    // Every surface reads through one join: identical reads in one task share a request.
    // While subscribed to project push invalidations at the same epoch, non-Coordinator
    // conversation switches inside the same project reuse settled project-level facts
    // without repeating coordination/reports/progress requests on every click.
    function sharedRead(endpoint, args, signal) {
      if (signal && signal.aborted) return Promise.reject(signal.reason);
      // A live demand follows the project read epoch. When a newer project
      // frame, reconnect, progress observation or mutation retires the request
      // while it is in flight, its abort is not an API failure for the caller:
      // the same demand reads again in the current epoch and only the current
      // epoch's answer reaches it.
      function attempt() {
        if (signal && signal.aborted) return Promise.reject(signal.reason);
        var epoch = projectReadEpoch;
        var leader = typeof surface !== 'undefined' && surface ? surface.coordinatorId() : '';
        var openingCoordinator = !sidebarOnly && !!conv?.id && !!leader && conv.id === leader;
        var cacheable = projectReadOwnerWired && !!EPOCH_CACHEABLE[endpoint];
        var cacheKey = cacheable ? JSON.stringify([epoch, endpoint].concat(args)) : '';
        if (cacheable && !openingCoordinator && epochReadCache.has(cacheKey)) {
          return Promise.resolve(epochReadCache.get(cacheKey));
        }
        var flight = joinRead([epoch, endpoint].concat(args), signal, function (shared) {
          return api[endpoint].apply(api, args.concat([shared]));
        }, projectReadRecovery);
        return flight.then(function (value) {
          if (epoch !== projectReadEpoch) return attempt();
          if (cacheable && projectReadOwnerWired) epochReadCache.set(cacheKey, value);
          return value;
        }, function (error) {
          if (epoch !== projectReadEpoch && !(signal && signal.aborted)) return attempt();
          throw error;
        });
      }
      return attempt();
    }
    return {
          path: root, currentConversationId: conv?.id || '', currentPath: resolvePath,

          currentConversation: function () { return root === projectPath() ? (getActiveConv()?.id || '') : ''; },
          conversations: function () {
            return conversations.filter(function (item) {
              return !item._localOnly && !item.archived && !item.readOnly
                && norm(typeof _getConvProjectPath === 'function' ? _getConvProjectPath(item) : item.projectPath) === root;
            }).map(function (item) { return { id: item.id, title: item.title || item.id,
              turnCount: item._serverTurnCount ?? runtimeScope.ConversationTurnRead?.ordered?.(item)?.length ?? null,
              coordinatorId: item._coordinatorSource || null }; });
          },
          subscribe: function (refresh) {
            wireProjectReadOwner();
            projectReadListeners.add(refresh);
            return function () { projectReadListeners.delete(refresh); };
          },
          binding: function (path, signal) { return sharedRead('coordination', [path], signal); },
          // One owner-wide summary read per epoch, joined by the canvas and sidebar
          // surfaces and shared with the task board's owner names + all-coordinators overview.
          summary: typeof api.coordinationSummary === 'function'
            ? function (signal) { return sharedRead('coordinationSummary', [], signal); }
            : undefined,
          followUp: { read: api.projectFollowUp, change: api.changeProjectFollowUp },

          workerConversations: function (path, cursor, signal) { return sharedRead('workerConversations', [path, cursor], signal); },
          dispatch: {
            recipients: function () {
              return conversations.filter(function (item) {
                return !item._localOnly && !item.archived && !item.readOnly && item.id !== conv?.id
                  && norm(typeof _getConvProjectPath === 'function' ? _getConvProjectPath(item) : item.projectPath) === root;
              }).map(function (item) { return { id: item.id, title: item.title || item.id }; });
            },
            humanTurns: function () {
              // Coordinator settings open the workspace from the sidebar, where no conversation of
              // this project may be open: there is then no human Turn to cite, and the store refuses no id.
              if (!conv?.id) return [];
              var state = runtimeScope.ConversationTurnStore?.readRuntimeState?.(conv.id);
              return entityRecordValues(state?.turnsById || {}).filter(function (turn) {
                return turn?.actor === 'human' && turn.projectionRevision > 0;
              }).map(function (turn) {
                return { actor: 'human', turnId: turn.turnId, projectionRevision: turn.projectionRevision,
                  promptPreview: typeof turn.projection?.content === 'string' ? turn.projection.content.slice(0, 120) : '' };
              });
            },
            commandId: function () { return api.newAssignmentCommandId(); },
            list: function (path, commandId, options, signal) { return sharedRead('coordinationAssignments', [path, commandId, options], signal); },
            grant: function (request, commandId) { return api.grantAssignment(request, commandId); },
            dispatch: function (request) { return api.dispatchAssignment(request); },
            revoke: function (request) { return api.revokeAssignment(request); },
            review: function (request) { return api.reviewAssignment(request); },

            publish: function (request) { return api.publishAssignment(request); },
          },

          scopeChanges: {
            list: async function (path) { return (await api.coordinationScopeChanges(path)).scopeChanges; },
            apply: function (body, key) { return api.applyScopeChange(body, key); },
            retry: function (body, key) { return api.retryScopeChange(body, key); },
          },
          responsibilities: {
            list: async function (path) { return (await api.coordinationResponsibilities(path)).responsibilities; },
            create: function (body, key) { return api.createResponsibility(body, key); },
            pause: function (body, key) { return api.pauseResponsibility(body, key); },
            cancel: function (body, key) { return api.cancelResponsibility(body, key); },
            reconcile: function (body, key) { return api.reconcileResponsibility(body, key); },
          },
          sharedFiles: {
            list: function (path, cursor) { return api.coordinationSharedFiles(path, cursor); },
            read: function (_path, body) { return api.readSharedFile(body, api.newAssignmentCommandId()); },

            register: function (body, key) { return api.registerSharedFile(body, key); },
            refresh: function (body, key) { return api.refreshSharedFile(body, key); },
          },
          memory: isRouterWatchdog(root) ? undefined : {
            read: function (path, signal) { return api.projectMemory(path, signal); },
            mutate: function (body) { return api.mutateProjectMemory(body); },
            sync: function (path, conversationId) { return api.syncProjectMemory(path, conversationId); },
            exportBundle: function (path) { return api.exportProjectMemory(path); },
            importBundle: function (path, bundle) { return api.importProjectMemory(path, bundle); },
          },

          reports: {
            read: function (path, signal) { return sharedRead('coordinatorReports', [path], signal); },
            markRead: function (body) { return Promise.resolve(api.markCoordinatorReportRead(body)).then(function (r) { resetProjectReadEpoch(false); return r; }); },
          },
          budget: {
            read: function (path, signal) { return sharedRead('coordinatorBudget', [path], signal); },
          },
          // The router home's control lives in the main coordinator's header instead;
          // the Watchdog never delegates, so it has no Worker model and no task board.
          workerModel: sidebarOnly || isRouterManaged(root) ? undefined : routerWorkerModelPorts,
          resourceCharter: sidebarOnly || isRouterManaged(root) ? undefined : routerResourceCharterPorts,
          progress: isRouterWatchdog(root) ? undefined : {
            read: function (path, signal) { return sharedRead('coordinatorProgress', [path], signal); },
            prune: function (body) { return api.pruneCoordinatorProgress(body); },
            revive: function (body) { return api.reviveCoordinatorProgress(body); },
          },
          // The task board expands each task to its reports and files (Lead deliverables).
          deliverables: isRouterWatchdog(root) ? undefined : {
            read: function (id, path, query, signal) { return api.leadDeliverables(id, path, query, signal); },
            subscribe: function (changed) {
              pushSubscribe('project', '*', changed);
              var stopReconnect = typeof pushOnReconnect === 'function' ? pushOnReconnect(function () { changed({}); }) : null;
              return function () { pushUnsubscribe('project', '*', changed); stopReconnect?.(); };
            },
          },
          messages: function (path, id, beforeId) { return api.coordinationMessages(path, id, beforeId); },
          board: function (path, signal) { return sharedRead('board', [path], signal); },
          bind: function (path, id, revision) { return Promise.resolve(api.bindCoordinator(path, id, revision)).then(function (r) { resetProjectReadEpoch(false); return r; }); },

          create: function (path, revision) {
            var folderId = typeof getActiveFolderId === 'function' ? getActiveFolderId() : '';
            return Promise.resolve(api.createCoordinator(path, folderId, revision)).then(function (r) { resetProjectReadEpoch(false); return r; });
          },
          navigate: function (id) { if (typeof loadConversation === 'function') loadConversation(id); },

          diagnose: function (id) {
            var prepared = _projectConversationNavigation.prepareDraft(
              t('projectCoordination.diagnosePrompt', { id: id, path: root }), {
                hasDraft: _hasProjectComposerDraft,
                startDraft: function () { newChat(); _saveConvProjectPath(root, [], [root]); },
                writeText: function (text) {
                  var input = document.getElementById('userInput');
                  input.value = text;
                  input.dispatchEvent(new Event('input', { bubbles: true }));
                  input.focus();
                },
              });
            if (!prepared) showToast(t('projectCoordination.diagnoseDraftConflict'), 'warning');
          },
          openEvidence: function () { runtimeScope.openProjectBrain?.({ tab: 'integration' }); },

    };
  }
  // A conversation is the Global Router when its project is the router home
  // the Global Router owner last read; the binding there is the identity.
  function isRouterHome(path) {
    var home = globalRouter.home();
    return !!home && norm(home) === norm(path);
  }
  function isRouterWatchdog(path) {
    var location = routerWatchdog.location();
    return !!location && norm(location) === norm(path);
  }
  function isRouterManaged(path) { return isRouterHome(path) || isRouterWatchdog(path); }
  // Worker model choices are the composer model picker's catalog and policy.
  var routerWorkerModelPorts = {
    read: function (path, signal) { return Api.project.routerWorkerModel(path, signal); },
    write: function (path, model) { return Api.project.setRouterWorkerModel(path, model); },
    catalog: {
      models: function () {
        var list = runtimeScope._registeredModels;
        return list || [];
      },
      visible: function (model) {
        var hidden = runtimeScope._hiddenModels;
        if (hidden && typeof hidden.has === 'function' && hidden.has(model.model_id)) return false;
        return typeof runtimeScope.isChatModel !== 'function' || runtimeScope.isChatModel(model);
      },
      compare: function (left, right) {
        return typeof _compareModelsByDisplayName === 'function' ? _compareModelsByDisplayName(left, right) : 0;
      },
      label: function (id) { return typeof _modelShortName === 'function' ? _modelShortName(id) : id; },
    },
  };
  var routerResourceCharterPorts = (typeof Api !== 'undefined' && typeof Api.project?.resourceCharter === 'function' && typeof Api.project?.saveResourceCharter === 'function')
    ? {
        read: function (path, signal) { return Api.project.resourceCharter(path, signal); },
        write: function (payload) { return Api.project.saveResourceCharter(payload); },
      }
    : undefined;
  var host = document.getElementById('presenceStrip');
  var list = document.getElementById('convList');
  if (!host || !list) return;
  var joinRead = createSameTaskReadJoin();
  var EPOCH_CACHEABLE = { coordination: true, coordinatorReports: true, coordinatorProgress: true, coordinationSummary: true };
  var epochReadCache = new Map();
  var projectReadEpoch = 0;
  var projectReadRecovery = false;
  var projectReadListeners = new Set();
  var projectReadOwnerWired = false;
  var projectReadPushHandler = null;
  var stopProjectReadPush = null, stopProjectReadReconnect = null;
  var projectPushCoalescing = false;
  var projectPushGroupsRevalidated = false;
  function resetProjectReadEpoch(recovery) {
    projectReadEpoch++;
    projectReadRecovery = !!recovery;
    epochReadCache.clear();
    joinRead.beginEpoch();
  }
  function clearCoalescedProjectPush() {
    projectPushCoalescing = false;
    projectPushGroupsRevalidated = false;
  }
  function wireProjectReadOwner() {
    if (projectReadOwnerWired) return;
    projectReadOwnerWired = true;
    projectReadPushHandler = function (frame) {
      // Ignore frames targeting a different project/conversation than anything
      // currently mounted so cross-project worker traffic never aborts/refetches
      // the open project board.
      if (frame && (typeof frame.projectKey === 'string' || typeof frame.conversationId === 'string')) {
        var normP = function (p) { return typeof p === 'string' ? p.replace(/[/\\]+$/, '') : ''; };
        var frameProj = normP(frame.projectKey);
        var frameConv = typeof frame.conversationId === 'string' ? frame.conversationId : '';
        var activeProj = normP(projectPath());
        var sideProj = normP(sidebarPath());
        var activeConv = activeRouterConversationId();
        var mountedCoord = sidebar.querySelector('[data-coordinator-id]')?.dataset.coordinatorId || '';
        var matchesProject = frameProj && (frameProj === activeProj || frameProj === sideProj);
        var matchesConv = frameConv && (frameConv === activeConv || frameConv === mountedCoord);
        if (!matchesProject && !matchesConv && (activeProj || sideProj || activeConv)) return;
      }
      var isCoordinatorProgress = Boolean(frame && frame.kind === 'coordinator_progress');
      // Leading-edge microtask single-flight coalescing (zero timers):
      // the first frame in a turn advances the read epoch and notifies listeners
      // synchronously; back-to-back frames arriving in the same microtask burst
      // reuse that live epoch instead of repeatedly aborting and re-firing
      // 4-6 parallel HTTP reads.
      if (projectPushCoalescing) {
        if (isCoordinatorProgress && !projectPushGroupsRevalidated) {
          projectPushGroupsRevalidated = true;
          runtimeScope.coordinatorConversationGroups?.revalidate?.({ force: true });
        }
        return;
      }
      projectPushCoalescing = true;
      projectPushGroupsRevalidated = isCoordinatorProgress;
      queueMicrotask(clearCoalescedProjectPush);
      resetProjectReadEpoch(false);
      if (isCoordinatorProgress) {
        runtimeScope.coordinatorConversationGroups?.revalidate?.({ force: true });
      }
      for (var listener of Array.from(projectReadListeners)) listener('frame');
    };
    var subscribed = pushSubscribe('project', '*', projectReadPushHandler);
    stopProjectReadPush = typeof subscribed === 'function' ? subscribed : function () {
      if (typeof pushUnsubscribe === 'function' && projectReadPushHandler) {
        pushUnsubscribe('project', '*', projectReadPushHandler);
      }
      projectReadPushHandler = null;
    };
    stopProjectReadReconnect = typeof pushOnReconnect === 'function' ? pushOnReconnect(function () {
      projectPushCoalescing = false;
      projectPushGroupsRevalidated = false;
      // One connection generation for both surfaces: stale joined reads are
      // retired here, before either surface's synchronous reconnect refresh.
      resetProjectReadEpoch(true);
      globalRouter.recover?.();
      runtimeScope.coordinatorConversationGroups?.revalidate?.({ force: true });
      for (var listener of Array.from(projectReadListeners)) listener('reconnect');
    }) : null;
  }
  var sidebar = document.createElement('div');
  sidebar.id = 'projectCoordinatorEntry';
  var column = document.createElement('div');
  column.className = 'coordination-conversation-column';
  list.before(column);
  column.append(sidebar, list);
  host.hidden = false;
  function createSurface(sidebarOnly) {
    return createProjectCoordinationSurface({
    sidebar: sidebarOnly ? sidebar : document.createElement('div'),
    canvas: sidebarOnly ? document.createElement('div') : host,
    mode: sidebarOnly ? 'sidebar' : 'canvas',
    scope: function () { return scope(sidebarOnly); }, sidebarPath: sidebarPath,
    // Who owns a directory: the Global Router's home, the Watchdog location, or a project folder.
    owner: function (path) {
      if (isRouterHome(path)) return { kind: 'router' };
      if (isRouterWatchdog(path)) return { kind: 'watchdog' };
      var root = norm(path);
      var folders = typeof getFolders === 'function' ? (getFolders() || []) : [];
      var folder = folders.find(function (item) {
        if (!root || !item) return false;
        if (typeof item.projectPath === 'string' && norm(item.projectPath) === root) return true;
        return Array.isArray(item.projectPaths) && item.projectPaths.some(function (p) { return norm(p) === root; });
      });
      return { kind: 'project', folderName: folder && folder.name ? String(folder.name) : '' };
    },
    // A selected folder that names no directory has no project to bind yet;
    // its Coordinator row opens that folder's settings, where one is added.
    folderSetup: sidebarOnly ? function () {
      var folder = sidebarFolder();
      if (!folder || sidebarPath()) return null;
      return function () { if (typeof _promptRenameFolder === 'function') _promptRenameFolder(folder.id); };
    } : undefined,

    changed: function () { if (typeof renderConversationList === 'function') renderConversationList(); },
    liveActivity: function (id) { return runtimeScope.conversationLiveActivity?.(id) || null; },
    canCreate: function () { return typeof getActiveFolderId === 'function' && !!getActiveFolderId(); },
    create: async function (ports, binding) {
      var folderId = typeof getActiveFolderId === 'function' ? getActiveFolderId() : '';

      var navigationCurrent = _projectConversationNavigation.checkpoint();
      var created = await Api.project.createCoordinator(ports.path, folderId || '', binding.revision);
      if (!navigationCurrent() || folderId !== getActiveFolderId()
          || norm(ports.currentPath()) !== norm(ports.path)) return;
      if (created.availability === 'available') ports.navigate(created.conversationId);
    },
    details: function (ports) {
      openProjectCoordinationWorkspace(ports).then(function () { resetProjectReadEpoch(false); surface.refresh(true); sidebarSurface.refresh(true); }).catch(function (error) {
        if (typeof showToast === 'function') showToast(error.message || String(error), 'error');
      });
    },
    history: function (ports, changes) {
      openCoordinatorTaskHistory({
        read: function (query, signal) { return Api.project.coordinatorProgressHistory(ports.path, query, signal); },
        subscribe: changes.subscribe,
      }).catch(function (error) {
        if (typeof showToast === 'function') showToast(error.message || String(error), 'error');
      });
    },
  });
  }
  var surface = createSurface(false);
  var sidebarSurface = createSurface(true);
  // Narrow bridge to the typed Global Router and Watchdog owners
  // (features/global-router.ts, features/router-watchdog.ts); delete with the
  // retained sidebar and conversation navigation. The main coordinator's card
  // takes the leader slot wherever the list has no project of its own.
  var routerEntryHost = document.createElement('div');
  routerEntryHost.id = 'globalRouterEntry';
  column.insertBefore(routerEntryHost, sidebar);
  var routerHeaderHost = document.createElement('div');
  var watchdogHeaderHost = document.createElement('div');
  host.before(routerHeaderHost, watchdogHeaderHost);
  function openRouterConversation(id) { if (typeof loadConversation === 'function') loadConversation(id); }
  function activeRouterConversationId() {
    return String((typeof getActiveConv === 'function' && getActiveConv()?.id)
      || runtimeScope.activeConvId || '');
  }
  function notifyRouterError(message) { if (typeof showToast === 'function') showToast(message, 'error'); }
  // A new router identity changes which rows the list hides; the list render refreshes presence.
  function routerIdentityChanged() {
    if (_worldHidesClassicChrome()) {
      _presenceDeferred = true;
      return;
    }
    if (typeof renderConversationList === 'function') renderConversationList();
    else runtimeScope.presenceRefresh?.();
  }
  var routerWatchdog = createRouterWatchdogEntry({
    read: function (signal) { return Api.project.routerWatchdog(signal); },
    ensure: function () { return Api.project.ensureRouterWatchdog(); },
    open: openRouterConversation,
    back: function () { if (globalRouter.conversationId()) openRouterConversation(globalRouter.conversationId()); },
    activeConversationId: activeRouterConversationId,
    notifyError: notifyRouterError,
    changed: routerIdentityChanged,
  }, { header: watchdogHeaderHost });
  var globalRouter = createGlobalRouterEntry({
    read: function (signal) { return Api.project.globalRouter(signal); },
    ensure: function () { return Api.project.ensureGlobalRouter(); },
    open: openRouterConversation,
    activeConversationId: activeRouterConversationId,
    liveActivity: function (id) { return runtimeScope.conversationLiveActivity?.(id) || null; },
    notifyError: notifyRouterError,
    changed: routerIdentityChanged,
    // Ensuring the main coordinator also turns its health checks on (docs/ROUTER.md R7).
    ensured: function () { routerWatchdog.reload(); },
    workerModel: routerWorkerModelPorts,
    resourceCharter: routerResourceCharterPorts,
    instructions: {
      list: function (cursor, signal) { return Api.project.routerInstructions(cursor, signal); },
      pause: function (id) { return Api.project.pauseRouterInstruction(id); },
      resume: function (id) { return Api.project.resumeRouterInstruction(id); },
      cancel: function (id) { return Api.project.cancelRouterInstruction(id); },
    },
  }, { sidebar: routerEntryHost, header: routerHeaderHost,
    controls: [routerWatchdog.settings] });
  // Other surfaces (the studio's compute-stall dialog) ensure the Watchdog through its
  // owner, so the header and composer steering adopt the binding they open.
  runtimeScope.ensureRouterWatchdogConversation = function () { return routerWatchdog.ensure(); };
  // A selected folder is a project before it names a directory: its own
  // Coordinator row, not the main coordinator's card, takes the slot.
  function sidebarHasProject() {
    var root = sidebarPath();
    return root ? !isRouterManaged(root) : !!sidebarFolder();
  }
  /* A bound Coordinator's composer steers its live reply without asking
   * (_promptInjectMode). Each owner names one from a server binding: the open
   * chat's project, the browsed folder's project, the Global Router and the
   * Watchdog, so browsing another folder never changes the answer. */
  runtimeScope.isCoordinatorConversation = function (id) {
    return !!id && (id === surface.coordinatorId() || id === sidebarSurface.coordinatorId()
      || id === globalRouter.conversationId() || id === routerWatchdog.conversationId());
  };
  runtimeScope.coordinatorRoleForConversation = function (id) {
    if (!id) return null;
    if (id === globalRouter.conversationId()) return 'router';
    if (id === routerWatchdog.conversationId()) return 'watchdog';
    if (id === surface.coordinatorId() || id === sidebarSurface.coordinatorId()
        || (typeof id === 'string' && id.startsWith('coordinator-'))) return 'lead';
    return null;
  };
  let _presenceDeferred = false;
  let _presenceRecoverDeferred = false;
  const _pendingCoordinatorProgress = new Map();
  function _worldHidesClassicChrome() {
    if (typeof runtimeScope._worldHidesClassicChrome === 'function') {
      return runtimeScope._worldHidesClassicChrome();
    }
    return typeof document !== 'undefined'
      && document.body?.dataset?.workspace === 'world'
      && document.body?.dataset?.conversationDock !== 'chat';
  }
  function coordinatorProgressKey(progress) {
    if (!progress || typeof progress !== 'object') return '__latest__';
    var project = typeof progress.projectPath === 'string' ? norm(progress.projectPath) : '';
    var conv = typeof progress.conversationId === 'string' ? progress.conversationId : '';
    var binding = Number.isInteger(progress.bindingRevision) ? String(progress.bindingRevision) : '';
    return (project || conv || binding) ? project + '\0' + conv + '\0' + binding : '__latest__';
  }
  function recordPendingCoordinatorProgress(progress) {
    if (!progress) return;
    var key = coordinatorProgressKey(progress);
    var existing = _pendingCoordinatorProgress.get(key);
    if (existing && Number.isInteger(existing.revision) && Number.isInteger(progress.revision)
        && progress.revision < existing.revision) {
      return;
    }
    _pendingCoordinatorProgress.set(key, progress);
  }
  // Progress rounds seen in the open conversation (ui/tool_rounds.js) refresh the board.
  runtimeScope.observeCoordinatorProgress = function (progress) {
    if (_worldHidesClassicChrome()) {
      recordPendingCoordinatorProgress(progress);
      return;
    }
    resetProjectReadEpoch(false);
    surface.observeProgress(progress); sidebarSurface.observeProgress(progress);
  };
  // The shared revalidation (core/conversation_invalidation.js) retries failed binding reads.
  runtimeScope.recoverProjectCoordination = function () {
    if (_worldHidesClassicChrome()) {
      _presenceRecoverDeferred = true;
      return;
    }
    resetProjectReadEpoch(false);
    surface.recover(); sidebarSurface.recover();
    globalRouter.recover?.();
  };
  // Reached from the main coordinator's card and settings, never as list rows.
  runtimeScope.routerConversationIds = function () {
    return [globalRouter.conversationId(), routerWatchdog.conversationId()].filter(Boolean);
  };
  runtimeScope.presenceRefresh = function () {
    if (_worldHidesClassicChrome()) {
      _presenceDeferred = true;
      return;
    }
    _presenceDeferred = false;
    // Every sidebar render reaches here; re-hiding still rewrites the attribute.
    var routerEntryHidden = sidebarHasProject();
    if (routerEntryHost.hidden !== routerEntryHidden) routerEntryHost.hidden = routerEntryHidden;
    // The router home and the Watchdog location are internal coordination
    // homes, not projects the owner attaches, detaches or edits.
    var projectBar = document.getElementById('projectBar');
    var projectBarHidden = isRouterManaged(projectPath());
    if (projectBar && projectBar.hidden !== projectBarHidden) projectBar.hidden = projectBarHidden;
    surface.refresh(); sidebarSurface.refresh(); globalRouter.refresh(); routerWatchdog.refresh();
  };
  runtimeScope.flushDeferredPresence = function () {
    if (_worldHidesClassicChrome()) return;
    runtimeScope.flushDeferredVoice?.();
    runtimeScope.flushDeferredBusyWakes?.();
    if (typeof runtimeScope.ensureBackgroundActivityRuntime === 'function') {
      void runtimeScope.ensureBackgroundActivityRuntime();
    }
    var shouldRefresh = _presenceDeferred;
    var shouldRecover = _presenceRecoverDeferred;
    var pendingProgress = _pendingCoordinatorProgress.size > 0
      ? Array.from(_pendingCoordinatorProgress.values())
      : [];
    if (!shouldRefresh && !shouldRecover && pendingProgress.length === 0) return;
    _presenceDeferred = false;
    _presenceRecoverDeferred = false;
    _pendingCoordinatorProgress.clear();
    // Reset the shared read epoch once before starting any refresh, progress,
    // or recovery reads so later hooks in the same flush do not abort earlier ones.
    if (pendingProgress.length > 0 || shouldRecover) {
      resetProjectReadEpoch(false);
    }
    if (shouldRefresh) {
      runtimeScope.presenceRefresh();
    }
    for (var i = 0; i < pendingProgress.length; i += 1) {
      surface.observeProgress(pendingProgress[i]);
      sidebarSurface.observeProgress(pendingProgress[i]);
    }
    if (shouldRecover) {
      surface.recover();
      sidebarSurface.recover();
      globalRouter.recover?.();
    }
  };
  // Remove with the retained catalog bridge; grouping policy, rendering and
  // provenance live in the typed group and existing conversation owners.
  /* The server stamps busy on catalog rows while a Worker job is live; a
   * row waiting for its Turn hydration still counts as running so the group's
   * tally and status match every actually-running child. */
  function coordinatorWorkerFlags(c) {
    var flags = _convStatusFlags(c);
    if (c._serverBusy === true && !runtimeScope.ConversationTurnRead?.state?.(c)) {
      flags = Object.assign({}, flags, { streaming: true });
    }
    return flags;
  }
  var coordinatorConversationGroups = createCoordinatorConversationGroups({
    listHost: list,
    pinned: function () {
      var pins = [];
      // Each group follows its lead's sidebar entry.
      var project = sidebar.querySelector('[data-coordinator-id]')?.dataset.coordinatorId;
      if (project) pins.push({ id: project, path: sidebarPath(), host: sidebar });
      // Both router conversations stay reserved, so neither becomes a replaced
      // Coordinator's row. Only the main coordinator groups its work, and only
      // beneath its card while the card is shown; the Watchdog never delegates.
      if (globalRouter.conversationId()) pins.push({
        id: globalRouter.conversationId(), path: routerEntryHost.hidden ? '' : globalRouter.home() || '', host: routerEntryHost,
      });
      if (routerWatchdog.conversationId()) pins.push({ id: routerWatchdog.conversationId(), path: '', host: routerEntryHost });
      return pins;
    },
    historySettled: function () { return !sidebar.querySelector('.coordination-leader[aria-busy="true"]'); },
    projectPath: function (c) { return _getConvProjectPath(c); },
    rows: function () { return conversations; },
    readPage: function (path, cursor, signal) { return Api.project.workerConversations(path, cursor, signal); },
    adoptCoordinator: function (id, path) {
      if (!id || !path) return;
      mergeConversationCatalogRows([{ id: id, settings: { projectPath: path } }]);
    },
    adoptPage: function (page) {
      if (!page || !Array.isArray(page.conversations) || page.conversations.length === 0) return;
      var batch = [];
      var ids = new Set();
      for (var i = 0; i < page.conversations.length; i += 1) {
        var item = page.conversations[i];
        batch.push({
          id: item.conversationId, title: item.title, msgCount: item.turnCount,
          createdAt: item.createdAt, updatedAt: item.updatedAt, busy: item.busy === true,
          ...(typeof item.errorSummary === 'string' && item.errorSummary ? { errorSummary: item.errorSummary } : {}),
          settings: { _coordinatorSource: item.coordinatorId, folderId: item.folderId },
        });
        ids.add(item.conversationId);
      }
      mergeConversationCatalogRows(batch);
      for (var j = 0; j < conversations.length; j += 1) {
        if (ids.has(conversations[j].id)) conversations[j]._localOnly = false;
      }
    },
    open: function (id) { if (typeof loadConversation === 'function') loadConversation(id); },
    renderRow: function (c) {
      return _buildConvItemHTML(c, escapeHtml(_conversationDisplayTitle(c.title, t('chat.newConversation'))), '');
    },
    activeConversationId: activeRouterConversationId,
    // The sidebar list's existing row-window bound: a project can have
    // thousands of Workers, and this group must not render them all.
    pageSize: typeof _CONV_WINDOW_PAGE === 'number' ? _CONV_WINDOW_PAGE : undefined,
    pagePrefetchPx: typeof _CONV_WINDOW_PREFETCH_PX === 'number' ? _CONV_WINDOW_PREFETCH_PX : undefined,
    refresh: function () { renderConversationList(); },
    refreshActive: function () {
      if (_swapActiveConvItem(activeRouterConversationId())) renderConversationList();
    },
    isRunning: function (c) {
      var flags = coordinatorWorkerFlags(c);
      return flags.streaming || flags.waiting || Boolean(flags.background && !flags.background.queuedOnly);
    },
    status: function (c) {
      if (typeof coordinatorWorkerStatus !== 'function') return null;
      return coordinatorWorkerStatus(coordinatorWorkerFlags(c),
        !!(runtimeScope.ConversationTurnRead?.ordered?.(c) || []).length);
    },
    errorSummary: function (c) {
      if (typeof c?.errorSummary === 'string' && c.errorSummary.trim()) return c.errorSummary.trim();
      var ordered = runtimeScope.ConversationTurnRead?.ordered?.(c) || [];
      for (var k = ordered.length - 1; k >= 0; k -= 1) {
        var turn = ordered[k];
        var err = turn?.settlement?.error;
        if (err) {
          if (typeof err === 'string' && err.trim()) return err.trim();
          if (typeof err?.message === 'string' && err.message.trim()) return err.message.trim();
        }
      }
      return null;
    },
  });
  runtimeScope.coordinatorConversationGroups = coordinatorConversationGroups;
  const refreshPresence = runtimeScope.presenceRefresh;
  /* The list render reconciles the groups against its current view right
   * after its presence refresh; reconciling them first against the previous
   * view doubled that work on every render. */
  runtimeScope.presenceRefresh = function (options) {
    if (_worldHidesClassicChrome()) {
      _presenceDeferred = true;
      return;
    }
    refreshPresence();
    if (!options || !options.withoutGroups) coordinatorConversationGroups.refresh();
  };
  window.addEventListener('pagehide', function (event) {
    if (!event.persisted) {
      delete runtimeScope.recoverProjectCoordination;
      _presenceDeferred = false;
      _presenceRecoverDeferred = false;
      _pendingCoordinatorProgress.clear();
      projectPushCoalescing = false;
      projectPushGroupsRevalidated = false;
      projectReadOwnerWired = false;
      stopProjectReadReconnect?.(); stopProjectReadPush?.();
      epochReadCache.clear();
      projectReadListeners.clear();
      surface.destroy(); sidebarSurface.destroy(); globalRouter.destroy(); routerWatchdog.destroy();
      coordinatorConversationGroups.destroy();
    }
  });
  runtimeScope.presenceRefresh();
})();

// BEGIN GENERATED LAZY RUNTIME PORTS — presence
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — presence
// END GENERATED LAZY RUNTIME ACTIONS
