/** Compose page-scoped endpoint facades. No browser global, request or timer runs during construction.
 * Boot-critical domains stay synchronous; non-boot async domains load lazily on first method call
 * and replace their own slot on the registry for zero-overhead subsequent calls. */
import type { ApiTransport } from '../transport';
import type { EndpointPorts } from './contracts';
import { createEndpointPorts } from './ports';
import { createBootstrapEndpoints } from './bootstrap';
import { createFoldersEndpoints } from './folders';
import { createUsersEndpoints } from './users';
import type { createConversationsEndpoints } from './conversations';
import { createActivityEndpoints } from './activity';
import type { createAttentionEndpoints } from './attention';
import type { createClientErrorEndpoints } from './client-error';
import type { createArtifactsEndpoints } from './artifacts';
import type { createMotionEndpoints } from './motion';
import type { createTranslateEndpoints } from './translate';
import type { createChatEndpoints } from './chat';
import type { createHealthEndpoints } from './health';
import type { createClientCrashEndpoints } from './client-crash';
import type { createNetworkEndpoints } from './network';
import type { createServerConfigEndpoints } from './server-config';
import type { createFeaturesEndpoints } from './features';
import type { createProvidersEndpoints } from './providers';
import type { createTasksEndpoints } from './tasks';

export function createLazyAsyncDomain<T extends object>(
  owner: Record<string, unknown>,
  ports: EndpointPorts,
  key: string,
  load: () => Promise<(ports: EndpointPorts) => T>,
  syncMembers?: Partial<NoInfer<T>>,
): T {
  let loaded: T | null = null;
  let loading: Promise<T> | null = null;
  const ensure = (): Promise<T> => {
    if (loaded) return Promise.resolve(loaded);
    if (!loading) {
      loading = load().then((factory) => {
        const instance = factory(ports);
        loaded = instance;
        owner[key] = instance;
        return instance;
      }).catch((error: unknown) => {
        loading = null;
        throw error;
      });
    }
    return loading;
  };
  return new Proxy({} as T, {
    get(_target, prop) {
      if (prop === 'then') return undefined;
      if (loaded) return (loaded as Record<PropertyKey, unknown>)[prop];
      if (syncMembers && Object.prototype.hasOwnProperty.call(syncMembers, prop)) {
        return (syncMembers as Record<PropertyKey, unknown>)[prop];
      }
      return (...args: unknown[]) => ensure().then((instance) => {
        const member = (instance as Record<PropertyKey, unknown>)[prop];
        if (typeof member !== 'function') {
          throw new TypeError(`Api.${key}.${String(prop)} is not a function`);
        }
        return (member as (...a: unknown[]) => unknown).apply(instance, args);
      });
    },
  });
}

export function createEndpointRegistry(transport: ApiTransport, readLanguage: () => string) {
  const ports = createEndpointPorts(transport, readLanguage);
  const registry: Record<string, unknown> = {
    _ports: ports,
    request: ports.request,
    get: ports.get,
    post: ports.post,
    put: ports.put,
    patch: ports.patch,
    del: ports.del,
    stream: ports.stream,
    ApiError: transport.ApiError,
    _resolve: transport.resolvePath,
    pageRequestId: transport.pageRequestId,
    bootstrap: createBootstrapEndpoints(ports),
    folders: createFoldersEndpoints(ports),
    users: createUsersEndpoints(ports),
    activity: createActivityEndpoints(ports),
  };

  registry.tasks = createLazyAsyncDomain(registry, ports, 'tasks', () => import('./tasks').then(m => m.createTasksEndpoints));
  registry.attention = createLazyAsyncDomain(registry, ports, 'attention', () => import('./attention').then(m => m.createAttentionEndpoints));
  // Preserve synchronous exportMarkdownUrl without ports._resolve (matches conversations.ts).
  registry.conversations = createLazyAsyncDomain(
    registry,
    ports,
    'conversations',
    () => import('./conversations').then(m => m.createConversationsEndpoints),
    {
      exportMarkdownUrl: (convId: string) =>
        `/api/v4/conversations/${encodeURIComponent(convId)}/export?format=markdown`,
    },
  );
  registry.translate = createLazyAsyncDomain(registry, ports, 'translate', () => import('./translate').then(m => m.createTranslateEndpoints));
  // Preserve bindTaskAffinity's synchronous string return before ./chat loads.
  registry.chat = createLazyAsyncDomain(
    registry,
    ports,
    'chat',
    () => import('./chat').then(m => m.createChatEndpoints),
    { bindTaskAffinity: (taskId: string, convId: string, key: string) => ports._bindTaskAffinity(taskId, convId, key) },
  );
  registry.health = createLazyAsyncDomain(registry, ports, 'health', () => import('./health').then(m => m.createHealthEndpoints));
  registry.clientCrash = createLazyAsyncDomain(registry, ports, 'clientCrash', () => import('./client-crash').then(m => m.createClientCrashEndpoints));
  registry.clientError = createLazyAsyncDomain(registry, ports, 'clientError', () => import('./client-error').then(m => m.createClientErrorEndpoints));
  // Preserve synchronous URL builders before ./artifacts loads.
  registry.artifacts = createLazyAsyncDomain(
    registry,
    ports,
    'artifacts',
    () => import('./artifacts').then(m => m.createArtifactsEndpoints),
    {
      rawUrl: (id: string) => ports._resolve(`/api/artifacts/${encodeURIComponent(id)}/raw`),
      viewUrl: (id: string) => ports._resolve(`/api/artifacts/${encodeURIComponent(id)}/view`),
      downloadUrl: (id: string) => ports._resolve(`/api/artifacts/${encodeURIComponent(id)}/download`),
      exportPdfUrl: (id: string) => ports._resolve(`/api/artifacts/${encodeURIComponent(id)}/export?format=pdf`),
    },
  );
  // Preserve synchronous URL builders before ./motion loads.
  registry.motion = createLazyAsyncDomain(
    registry,
    ports,
    'motion',
    () => import('./motion').then(m => m.createMotionEndpoints),
    {
      fileUrl: (taskId: string, part: string) =>
        ports._resolve(`/api/v4/motion/videos/${encodeURIComponent(taskId)}/file` +
          (part ? '?part=' + encodeURIComponent(part) : '')),
      sceneFileUrl: (taskId: string, sceneId: string) =>
        ports._resolve(`/api/v4/motion/videos/${encodeURIComponent(taskId)}/scenes/${encodeURIComponent(sceneId)}/file`),
      cinemaFileUrl: (convId: string, filePath: string) =>
        ports._resolve(`/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(convId)}&path=${encodeURIComponent(filePath)}`),
      cinemaSlidesPageHtmlUrl: (convId: string, filePath: string, page: number, rev?: number) =>
        ports._resolve(
          `/api/v4/slides/page-html?conv_id=${encodeURIComponent(convId)}`
          + `&path=${encodeURIComponent(filePath)}&page=${encodeURIComponent(String(page))}`
          + (rev ? `&v=${encodeURIComponent(String(rev))}` : ''),
        ),
    },
  );
  registry.network = createLazyAsyncDomain(registry, ports, 'network', () => import('./network').then(m => m.createNetworkEndpoints));
  registry.serverConfig = createLazyAsyncDomain(registry, ports, 'serverConfig', () => import('./server-config').then(m => m.createServerConfigEndpoints));
  registry.features = createLazyAsyncDomain(registry, ports, 'features', () => import('./features').then(m => m.createFeaturesEndpoints));
  registry.providers = createLazyAsyncDomain(registry, ports, 'providers', () => import('./providers').then(m => m.createProvidersEndpoints));

  registry.paperFolders = createLazyAsyncDomain(registry, ports, 'paperFolders', () => import('./paper-folders').then(m => m.createPaperFoldersEndpoints));
  registry.pricing = createLazyAsyncDomain(registry, ports, 'pricing', () => import('./pricing').then(m => m.createPricingEndpoints));
  registry.orchestrations = createLazyAsyncDomain(registry, ports, 'orchestrations', () => import('./orchestrations').then(m => m.createOrchestrationsEndpoints));
  registry.tools = createLazyAsyncDomain(registry, ports, 'tools', () => import('./tools').then(m => m.createToolsEndpoints));
  registry.knowledge = createLazyAsyncDomain(registry, ports, 'knowledge', () => import('./knowledge').then(m => m.createKnowledgeEndpoints));
  registry.profile = createLazyAsyncDomain(registry, ports, 'profile', () => import('./profile').then(m => m.createProfileEndpoints));
  registry.userContext = createLazyAsyncDomain(registry, ports, 'userContext', () => import('./user-context').then(m => m.createUserContextEndpoints));
  registry.timer = createLazyAsyncDomain(registry, ports, 'timer', () => import('./timer').then(m => m.createTimerEndpoints));
  registry.scheduler = createLazyAsyncDomain(registry, ports, 'scheduler', () => import('./scheduler').then(m => m.createSchedulerEndpoints));
  registry.compactions = createLazyAsyncDomain(registry, ports, 'compactions', () => import('./compactions').then(m => m.createCompactionsEndpoints));
  registry.text = createLazyAsyncDomain(registry, ports, 'text', () => import('./text').then(m => m.createTextEndpoints));
  registry.logs = createLazyAsyncDomain(registry, ports, 'logs', () => import('./logs').then(m => m.createLogsEndpoints));
  registry.swarm = createLazyAsyncDomain(registry, ports, 'swarm', () => import('./swarm').then(m => m.createSwarmEndpoints));
  registry.desktop = createLazyAsyncDomain(registry, ports, 'desktop', () => import('./desktop').then(m => m.createDesktopEndpoints));
  registry.costExperiments = createLazyAsyncDomain(registry, ports, 'costExperiments', () => import('./cost-experiments').then(m => m.createCostExperimentsEndpoints));
  registry.localServe = createLazyAsyncDomain(registry, ports, 'localServe', () => import('./local-serve').then(m => m.createLocalServeEndpoints));
  registry.modelRouting = createLazyAsyncDomain(registry, ports, 'modelRouting', () => import('./model-routing').then(m => m.createModelRoutingEndpoints));
  registry.dispatch = createLazyAsyncDomain(registry, ports, 'dispatch', () => import('./dispatch').then(m => m.createDispatchEndpoints));
  registry.browser = createLazyAsyncDomain(registry, ports, 'browser', () => import('./browser').then(m => m.createBrowserEndpoints));
  registry.authSources = createLazyAsyncDomain(registry, ports, 'authSources', () => import('./auth-sources').then(m => m.createAuthSourcesEndpoints));
  registry.privateHosts = createLazyAsyncDomain(registry, ports, 'privateHosts', () => import('./private-hosts').then(m => m.createPrivateHostsEndpoints));
  registry.sitePacks = createLazyAsyncDomain(registry, ports, 'sitePacks', () => import('./site-packs').then(m => m.createSitePacksEndpoints));
  registry.credentials = createLazyAsyncDomain(registry, ports, 'credentials', () => import('./credentials').then(m => m.createCredentialsEndpoints));
  registry.project = createLazyAsyncDomain(registry, ports, 'project', () => import('./project').then(m => m.createProjectEndpoints));
  registry.images = createLazyAsyncDomain(registry, ports, 'images', () => import('./images').then(m => m.createImagesEndpoints));
  registry.pdf = createLazyAsyncDomain(registry, ports, 'pdf', () => import('./pdf').then(m => m.createPdfEndpoints));
  registry.doc = createLazyAsyncDomain(registry, ports, 'doc', () => import('./doc').then(m => m.createDocEndpoints));
  registry.media = createLazyAsyncDomain(registry, ports, 'media', () => import('./media').then(m => m.createMediaEndpoints));
  registry.audio = createLazyAsyncDomain(registry, ports, 'audio', () => import('./audio').then(m => m.createAudioEndpoints));
  registry.videos = createLazyAsyncDomain(registry, ports, 'videos', () => import('./videos').then(m => m.createVideosEndpoints));
  registry.workbench = createLazyAsyncDomain(registry, ports, 'workbench', () => import('./workbench').then(m => m.createWorkbenchEndpoints));

  return registry as {
    _ports: EndpointPorts;
    request: EndpointPorts['request'];
    get: EndpointPorts['get'];
    post: EndpointPorts['post'];
    put: EndpointPorts['put'];
    patch: EndpointPorts['patch'];
    del: EndpointPorts['del'];
    stream: EndpointPorts['stream'];
    ApiError: ApiTransport['ApiError'];
    _resolve: ApiTransport['resolvePath'];
    pageRequestId: ApiTransport['pageRequestId'];
    bootstrap: ReturnType<typeof createBootstrapEndpoints>;
    folders: ReturnType<typeof createFoldersEndpoints>;
    users: ReturnType<typeof createUsersEndpoints>;
    paperFolders: ReturnType<typeof import('./paper-folders').createPaperFoldersEndpoints>;
    tasks: ReturnType<typeof createTasksEndpoints>;
    conversations: ReturnType<typeof createConversationsEndpoints>;
    translate: ReturnType<typeof createTranslateEndpoints>;
    chat: ReturnType<typeof createChatEndpoints>;
    activity: ReturnType<typeof createActivityEndpoints>;
    attention: ReturnType<typeof createAttentionEndpoints>;
    health: ReturnType<typeof createHealthEndpoints>;
    pricing: ReturnType<typeof import('./pricing').createPricingEndpoints>;
    clientError: ReturnType<typeof createClientErrorEndpoints>;
    clientCrash: ReturnType<typeof createClientCrashEndpoints>;
    network: ReturnType<typeof createNetworkEndpoints>;
    serverConfig: ReturnType<typeof createServerConfigEndpoints>;
    features: ReturnType<typeof createFeaturesEndpoints>;
    providers: ReturnType<typeof createProvidersEndpoints>;
    artifacts: ReturnType<typeof createArtifactsEndpoints>;
    motion: ReturnType<typeof createMotionEndpoints>;
    orchestrations: ReturnType<typeof import('./orchestrations').createOrchestrationsEndpoints>;
    tools: ReturnType<typeof import('./tools').createToolsEndpoints>;
    knowledge: ReturnType<typeof import('./knowledge').createKnowledgeEndpoints>;
    profile: ReturnType<typeof import('./profile').createProfileEndpoints>;
    userContext: ReturnType<typeof import('./user-context').createUserContextEndpoints>;
    timer: ReturnType<typeof import('./timer').createTimerEndpoints>;
    scheduler: ReturnType<typeof import('./scheduler').createSchedulerEndpoints>;
    compactions: ReturnType<typeof import('./compactions').createCompactionsEndpoints>;
    text: ReturnType<typeof import('./text').createTextEndpoints>;
    logs: ReturnType<typeof import('./logs').createLogsEndpoints>;
    swarm: ReturnType<typeof import('./swarm').createSwarmEndpoints>;
    desktop: ReturnType<typeof import('./desktop').createDesktopEndpoints>;
    costExperiments: ReturnType<typeof import('./cost-experiments').createCostExperimentsEndpoints>;
    localServe: ReturnType<typeof import('./local-serve').createLocalServeEndpoints>;
    modelRouting: ReturnType<typeof import('./model-routing').createModelRoutingEndpoints>;
    dispatch: ReturnType<typeof import('./dispatch').createDispatchEndpoints>;
    browser: ReturnType<typeof import('./browser').createBrowserEndpoints>;
    authSources: ReturnType<typeof import('./auth-sources').createAuthSourcesEndpoints>;
    privateHosts: ReturnType<typeof import('./private-hosts').createPrivateHostsEndpoints>;
    sitePacks: ReturnType<typeof import('./site-packs').createSitePacksEndpoints>;
    credentials: ReturnType<typeof import('./credentials').createCredentialsEndpoints>;
    project: ReturnType<typeof import('./project').createProjectEndpoints>;
    images: ReturnType<typeof import('./images').createImagesEndpoints>;
    pdf: ReturnType<typeof import('./pdf').createPdfEndpoints>;
    doc: ReturnType<typeof import('./doc').createDocEndpoints>;
    media: ReturnType<typeof import('./media').createMediaEndpoints>;
    audio: ReturnType<typeof import('./audio').createAudioEndpoints>;
    videos: ReturnType<typeof import('./videos').createVideosEndpoints>;
    workbench: ReturnType<typeof import('./workbench').createWorkbenchEndpoints>;
  };
}
