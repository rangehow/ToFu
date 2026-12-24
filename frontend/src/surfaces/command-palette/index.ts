/**
 * Unified Command Palette (⌘K / Ctrl+K) — lazy declarative lit-html surface.
 *
 * Responsibility: instant fuzzy command, model, conversation, project, mode,
 * workspace, and settings navigation inside a native `<dialog>` top-layer shell.
 * Fully localized across all 7 UI languages via `t()` and platform-aware shortcuts.
 */
import './surface.css';
import { formatShortcut, isMacPlatform } from '../../core/platform-shortcut';
import { _applyI18n, t, _i18nLang, type Translator } from '../../i18n';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderCommandPaletteView,
  type CommandEntry,
  type CommandGroup,
  type CommandPaletteViewProps,
} from './view';

export type { CommandEntry } from './view';

export interface CommandPaletteModelRecord {
  readonly model_id: string;
  readonly display_name?: string;
  readonly provider_name?: string;
  readonly creator_name?: string;
  readonly availability?: string;
}

export interface CommandPaletteConversationRecord {
  readonly id: string;
  readonly title?: string;
  readonly folderId?: string | null;
  readonly updatedAt?: number | string | null;
  readonly createdAt?: number | string | null;
}

export interface CommandPaletteFolderRecord {
  readonly id: string;
  readonly name: string;
}

export interface CommandPaletteHostPorts {
  readonly document?: Document;
  readonly lang?: () => string;
  readonly translate?: Translator;
  readonly isMac?: boolean;
  readonly getEntries?: () => CommandEntry[];
  readonly getModels?: () => readonly CommandPaletteModelRecord[];
  readonly getActiveModelId?: () => string;
  readonly getConversations?: () => readonly CommandPaletteConversationRecord[];
  readonly getFolders?: () => readonly CommandPaletteFolderRecord[];
  readonly invokeAction?: (name: string, ...args: unknown[]) => void;
  readonly onClose?: () => void;
}

export function scoreCommand(entry: CommandEntry, rawQuery: string): number {
  const q = rawQuery.trim().toLowerCase();
  if (!q) return 1;
  const hay = `${entry.title} ${entry.subtitle ?? ''} ${entry.keywords ?? ''}`.toLowerCase();
  const titleLower = entry.title.toLowerCase();
  if (titleLower === q) return 100;
  if (titleLower.startsWith(q)) return 80;
  if (titleLower.includes(q)) return 60;
  const words = titleLower.split(/[\s\-_/:→()]+/).filter(Boolean);
  if (q.length >= 2 && words.length >= q.length) {
    const initials = words.map((w) => w[0]).join('');
    if (initials.startsWith(q)) return 50;
  }
  if (hay.includes(q)) return 40;
  const tokens = q.split(/\s+/).filter(Boolean);
  if (tokens.length > 1 && tokens.every((tok) => hay.includes(tok))) return 30;
  let qi = 0;
  for (let i = 0; i < titleLower.length && qi < q.length; i += 1) {
    if (titleLower[i] === q[qi]) qi += 1;
  }
  return qi === q.length ? 15 : 0;
}

export function filterCommands(
  entries: readonly CommandEntry[],
  query: string,
  limit?: number,
): CommandEntry[] {
  const q = query.trim();
  if (!q) return typeof limit === 'number' ? entries.slice(0, limit) : entries.slice();
  const matched = entries
    .map((entry, idx) => ({ entry, score: scoreCommand(entry, q), idx }))
    .filter((row) => row.score > 0)
    .sort((a, b) => b.score - a.score || a.idx - b.idx)
    .map((row) => row.entry);
  return typeof limit === 'number' ? matched.slice(0, limit) : matched;
}

function fallbackInvoke(name: string, ...args: unknown[]): void {
  const fn = (window as unknown as Record<string, unknown>)[name];
  if (typeof fn === 'function') (fn as (...a: unknown[]) => unknown)(...args);
}

function formatConversationTimestamp(raw: number | string | null | undefined, lang: string): string {
  if (raw == null || raw === '') return '';
  const ts = typeof raw === 'number' ? (raw < 1e12 ? raw * 1000 : raw) : Date.parse(String(raw));
  if (!Number.isFinite(ts) || ts <= 0) return '';
  const date = new Date(ts);
  const now = new Date();
  const sameDay = date.getFullYear() === now.getFullYear()
    && date.getMonth() === now.getMonth()
    && date.getDate() === now.getDate();
  try {
    return new Intl.DateTimeFormat(lang || 'en', sameDay
      ? { hour: '2-digit', minute: '2-digit' }
      : { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }).format(date);
  } catch {
    return date.toISOString().slice(0, 16).replace('T', ' ');
  }
}

function readRuntimeModels(): readonly CommandPaletteModelRecord[] {
  return [];
}

function readActiveModelId(): string {
  return '';
}

function readRuntimeConversations(): readonly CommandPaletteConversationRecord[] {
  return [];
}

function readRuntimeFolders(): readonly CommandPaletteFolderRecord[] {
  return [];
}

export interface CollectDefaultCommandsOptions {
  readonly translate?: Translator;
  readonly isMac?: boolean;
  readonly models?: readonly CommandPaletteModelRecord[];
  readonly activeModelId?: string;
  readonly conversations?: readonly CommandPaletteConversationRecord[];
  readonly folders?: readonly CommandPaletteFolderRecord[];
}

export function collectDefaultCommands(
  doc: Document,
  lang: string,
  invokeRuntimeAction: (name: string, ...args: unknown[]) => void = fallbackInvoke,
  options: CollectDefaultCommandsOptions = {},
): CommandEntry[] {
  const tr = options.translate ?? t;
  const mac = options.isMac ?? isMacPlatform();
  const kbd = (tokens: readonly string[]) => formatShortcut(tokens, mac);
  const activeTheme = doc.documentElement?.dataset?.theme || 'dark';
  const themeSubtitle = (id: string) => (activeTheme === id ? tr('cp.active') : undefined);

  const entries: CommandEntry[] = [
    {
      id: 'act-new-chat',
      group: 'actions',
      title: tr('cp.actNewChat'),
      subtitle: tr('cp.actNewChatSub'),
      keywords: 'new chat conversation 新建 对话',
      run: () => invokeRuntimeAction('newChat'),
    },
    {
      id: 'act-sidebar-search',
      group: 'actions',
      title: tr('cp.actSearch'),
      subtitle: tr('cp.actSearchSub'),
      keywords: 'search transcript history 搜索 历史',
      shortcut: kbd(['Mod', 'Shift', 'F']),
      run: () => invokeRuntimeAction('toggleSidebarSearch'),
    },
    {
      id: 'act-open-settings',
      group: 'actions',
      title: tr('cp.actSettings'),
      subtitle: tr('cp.actSettingsSub'),
      keywords: 'settings preferences config 设置 配置',
      shortcut: kbd(['Mod', ',']),
      run: () => invokeRuntimeAction('openSettings'),
    },
    {
      id: 'act-toggle-sidebar',
      group: 'actions',
      title: tr('cp.actSidebar'),
      keywords: 'sidebar collapse expand 侧边栏 折叠',
      shortcut: kbd(['Mod', 'B']),
      run: () => invokeRuntimeAction('toggleSidebar'),
    },
    {
      id: 'act-attention-center',
      group: 'actions',
      title: tr('cp.actAttention'),
      subtitle: tr('cp.actAttentionSub'),
      keywords: 'attention inbox decision approval action pending 待处理 拍板 审批 待办 收件箱',
      shortcut: kbd(['Mod', 'I']),
      run: () => invokeRuntimeAction('toggleAttentionCenter'),
    },
    {
      id: 'act-toggle-conv-dock',
      group: 'actions',
      title: tr('cp.actConvDock'),
      subtitle: tr('cp.actConvDockSub'),
      keywords: 'context dock right sidebar telemetry deliverables inspector 右侧 侧边栏 驾驶舱 上下文 交付物 遥测',
      shortcut: kbd(['Mod', '\\']),
      run: () => invokeRuntimeAction('toggleConversationDock'),
    },
    {
      id: 'act-diff-review-drawer',
      group: 'actions',
      title: tr('cp.actDiffDrawer'),
      subtitle: tr('cp.actDiffDrawerSub'),
      keywords: 'diff review drawer files changed patch git 差异 变更 文件 审查 抽屉',
      shortcut: kbd(['Mod', 'Shift', 'D']),
      run: () => invokeRuntimeAction('openDiffReviewDrawer'),
    },
    {
      id: 'act-git-uncommitted-pr',
      group: 'actions',
      title: lang === 'zh' ? 'Git 未提交差异、Worktree 与提交 / PR' : 'Git Diff, Worktrees & Commit / PR',
      subtitle: lang === 'zh' ? '切换分支、创建隔离 Worktree、暂存并一键提交/开 PR' : 'Inspect uncommitted/branch/commit diffs, isolate worktree, commit & open PR',
      keywords: 'git commit push pr pull request worktree branch stage diff 提交 分支 隔离',
      run: () => invokeRuntimeAction('openDiffReviewDrawer', { initialScope: 'uncommitted' }),
    },
    {
      id: 'act-file-picker',
      group: 'actions',
      title: lang === 'zh' ? '快速打开工作区文件' : 'Quick Open Workspace File',
      subtitle: lang === 'zh' ? '模糊查找文件、预览并引用 @文件 或代码行' : 'Fuzzy-open workspace files, preview, and attach @file or line ranges',
      keywords: 'file picker open path mention @file 文件 快速打开 引用',
      shortcut: kbd(['Mod', 'P']),
      run: () => invokeRuntimeAction('openWorkspaceExplorer', { initialTab: 'files' }),
    },
    {
      id: 'act-workspace-search',
      group: 'actions',
      title: lang === 'zh' ? '工作区代码全文检索' : 'Search Workspace Code',
      subtitle: lang === 'zh' ? '跨文件正则/大小写搜索并直达行号预览' : 'Grep across workspace files with case/regex/glob filters',
      keywords: 'code search grep find workspace 代码 搜索 检索',
      shortcut: kbd(['Mod', 'Shift', 'P']),
      run: () => invokeRuntimeAction('openWorkspaceExplorer', { initialTab: 'search' }),
    },
    {
      id: 'act-project-scripts',
      group: 'actions',
      title: lang === 'zh' ? '运行项目脚本' : 'Run Project Script',
      subtitle: lang === 'zh' ? '自动发现 t3.json / tofu.toolchains.json / package.json / Makefile / Cargo' : 'Auto-discovered scripts from t3.json, tofu.toolchains.json, package.json, Makefile & Cargo',
      keywords: 'script run test build dev make npm cargo t3 脚本 测试 构建',
      run: () => invokeRuntimeAction('openWorkspaceExplorer', { initialTab: 'scripts' }),
    },
    {
      id: 'act-workspace-terminal',
      group: 'actions',
      title: lang === 'zh' ? '切换交互式工作区终端' : 'Toggle Workspace Terminal',
      subtitle: lang === 'zh' ? '多标签实时终端，一键将输出/报错附给 Agent' : 'Multi-tab interactive workspace shell with 1-click attach output to Agent',
      keywords: 'terminal shell pty console bash 终端 命令行',
      shortcut: kbd(['Mod', 'J']),
      run: () => invokeRuntimeAction('toggleWorkspaceTerminal'),
    },
    {
      id: 'act-live-preview',
      group: 'actions',
      title: lang === 'zh' ? '实时应用预览分屏' : 'Live App / Dev Server Preview',
      subtitle: lang === 'zh' ? '预览本地开发服务并切换桌面/平板/手机视口' : 'Preview local dev servers with desktop/tablet/mobile viewports',
      keywords: 'preview browser dev server localhost viewport 预览 浏览器 开发服务',
      shortcut: kbd(['Mod', 'Shift', 'J']),
      run: () => invokeRuntimeAction('toggleLivePreview'),
    },
    {
      id: 'act-compact-context',
      group: 'actions',
      title: tr('cp.actCompact'),
      subtitle: tr('cp.actCompactSub'),
      keywords: 'compact context summarize memory headroom 压缩 上下文 摘要',
      run: () => invokeRuntimeAction('runManualCompaction'),
    },
    {
      id: 'act-project',
      group: 'actions',
      title: tr('cp.actProject'),
      subtitle: tr('cp.actProjectSub'),
      keywords: 'project workspace folder repo 项目 工作区 目录',
      run: () => invokeRuntimeAction('openProjectModal'),
    },
    {
      id: 'act-memory',
      group: 'actions',
      title: tr('cp.actMemory'),
      subtitle: tr('cp.actMemorySub'),
      keywords: 'memory skills 记忆 技能',
      run: () => invokeRuntimeAction('openMemoryModal'),
    },
    {
      id: 'act-knowledge',
      group: 'actions',
      title: tr('cp.actKnowledge'),
      subtitle: tr('cp.actKnowledgeSub'),
      keywords: 'knowledge studio base docs rag index 知识库 文档 资料 检索',
      run: () => invokeRuntimeAction('openKnowledgeBase'),
    },
    {
      id: 'act-paper',
      group: 'actions',
      title: tr('cp.actPaper'),
      subtitle: tr('cp.actPaperSub'),
      keywords: 'paper studio pdf arxiv report review 论文 精读 研报 审稿',
      run: () => invokeRuntimeAction('togglePaperMode'),
    },
    {
      id: 'act-media-studio',
      group: 'actions',
      title: tr('cp.actMediaStudio'),
      subtitle: tr('cp.actMediaStudioSub'),
      keywords: 'media studio image visual canvas generate 媒体 生图 视觉 创作',
      run: () => invokeRuntimeAction('enterImageGenMode'),
    },
    {
      id: 'act-myday',
      group: 'actions',
      title: tr('cp.actMyDay'),
      keywords: 'myday daily report tasks 我的一天 日报',
      run: () => invokeRuntimeAction('openDailyReport'),
    },
    {
      id: 'act-office-world',
      group: 'actions',
      title: tr('cp.actOffice'),
      keywords: 'world office agents team 办公室 世界 智能体',
      run: () => {
        if (typeof window !== 'undefined') window.location.hash = '#/world';
      },
    },
    {
      id: 'act-remote-access',
      group: 'actions',
      title: tr('cp.actRemoteAccess'),
      subtitle: tr('cp.actRemoteAccessSub'),
      keywords: 'remote access tunnel cloudflare tailscale frp mobile phone qr scan public 公网 穿透 隧道 手机 扫码 二维码 连接',
      run: () => invokeRuntimeAction('openRemoteAccess'),
    },
    {
      id: 'act-devices',
      group: 'actions',
      title: tr('cp.actResources'),
      subtitle: tr('cp.actResourcesSub'),
      keywords: 'resources devices nodes compute gpu colab gemini drive webdav s3 proxy browser 资源 中心 节点 算力 云盘 网盘 网络 设备',
      run: () => invokeRuntimeAction('openResources'),
    },
    {
      id: 'act-debug-inspector',
      group: 'actions',
      title: tr('cp.actDebugInspector'),
      subtitle: tr('cp.actDebugInspectorSub'),
      keywords: 'debug trace inspector request log payload 调试 诊断 请求 日志',
      run: () => invokeRuntimeAction('toggleDebug'),
    },
    {
      id: 'act-shortcuts',
      group: 'actions',
      title: tr('cp.actShortcuts'),
      subtitle: tr('cp.actShortcutsSub'),
      keywords: 'shortcuts keyboard help keys 快捷键 帮助',
      shortcut: kbd(['Mod', '/']),
      run: () => invokeRuntimeAction('openShortcutsHelp'),
    },
    {
      id: 'act-theme-tofu',
      group: 'actions',
      title: tr('cp.themeTofu'),
      subtitle: themeSubtitle('tofu'),
      keywords: 'theme tofu warm sepia 主题 豆腐',
      run: () => invokeRuntimeAction('selectTheme', 'tofu'),
    },
    {
      id: 'act-theme-dark',
      group: 'actions',
      title: tr('cp.themeDark'),
      subtitle: themeSubtitle('dark'),
      keywords: 'theme dark night 主题 暗色 深色',
      run: () => invokeRuntimeAction('selectTheme', 'dark'),
    },
    {
      id: 'act-theme-light',
      group: 'actions',
      title: tr('cp.themeLight'),
      subtitle: themeSubtitle('light'),
      keywords: 'theme light day 主题 亮色 浅色',
      run: () => invokeRuntimeAction('selectTheme', 'light'),
    },
    {
      id: 'act-effort-low',
      group: 'modes',
      title: tr('cp.effortLow'),
      keywords: 'thinking reasoning depth effort low 推理 深度 低',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'low'),
    },
    {
      id: 'act-effort-medium',
      group: 'modes',
      title: tr('cp.effortMedium'),
      keywords: 'thinking reasoning depth effort medium 推理 深度 中',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'medium'),
    },
    {
      id: 'act-effort-high',
      group: 'modes',
      title: tr('cp.effortHigh'),
      keywords: 'thinking reasoning depth effort high 推理 深度 高',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'high'),
    },
    {
      id: 'act-effort-max',
      group: 'modes',
      title: tr('cp.effortMax'),
      keywords: 'thinking reasoning depth effort max 推理 深度 最大 极深',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'max'),
    },
  ];

  // Instant model switching across all connected chat models
  const models = options.models ?? readRuntimeModels();
  const activeModelId = options.activeModelId ?? readActiveModelId();
  const seenModels = new Set<string>();
  for (const model of models) {
    if (!model?.model_id || seenModels.has(model.model_id)) continue;
    seenModels.add(model.model_id);
    const label = model.display_name || model.model_id;
    const provider = model.provider_name || model.creator_name || '';
    const isCurrent = activeModelId === model.model_id;
    entries.push({
      id: `model-${model.model_id}`,
      group: 'models',
      title: label,
      subtitle: isCurrent
        ? tr('cp.active')
        : (provider ? tr('cp.switchModelSub', { provider }) : model.model_id),
      keywords: `model switch ${model.model_id} ${label} ${provider} 模型 切换`,
      run: () => invokeRuntimeAction('selectModel', model.model_id),
    });
  }

  // Agent execution modes present in DOM
  const modeSelectors: ReadonlyArray<[string, string, string, string]> = [
    ['agentModeStandard', tr('cp.modeStandard'), tr('cp.modeStandardSub'), 'standard chat 常规'],
    ['delegateModeToggle', tr('cp.modeDelegate'), tr('cp.modeDelegateSub'), 'delegate swarm 委派 子智能体'],
    ['planModeToggle', tr('cp.modePlan'), tr('cp.modePlanSub'), 'plan readonly 计划 只读'],
    ['autopilotToggle', tr('cp.modeAutopilot'), tr('cp.modeAutopilotSub'), 'autopilot autonomous goal 目标 自主 推进 自动'],
  ];
  for (const [id, title, subtitle, keywords] of modeSelectors) {
    const btn = doc.getElementById(id);
    if (!btn) continue;
    entries.push({
      id: `mode-${id}`,
      group: 'modes',
      title,
      subtitle,
      keywords,
      run: () => btn.click(),
    });
  }

  // Full conversation catalog search (with folder name + timestamp instead of bare convId)
  const folders = options.folders ?? readRuntimeFolders();
  const folderById = new Map<string, string>();
  for (const f of folders) {
    if (f?.id && f?.name) folderById.set(f.id, f.name);
  }
  const conversations = options.conversations ?? readRuntimeConversations();
  const seenConvs = new Set<string>();
  const sortedConvs = conversations.slice().sort((a, b) => {
    const ta = Number(a.updatedAt ?? a.createdAt ?? 0);
    const tb = Number(b.updatedAt ?? b.createdAt ?? 0);
    return tb - ta;
  });
  for (const conv of sortedConvs) {
    if (!conv?.id || seenConvs.has(conv.id)) continue;
    seenConvs.add(conv.id);
    const title = String(conv.title || '').trim();
    if (!title) continue;
    const folderName = (conv.folderId && folderById.get(conv.folderId)) || tr('cp.convUnfiled');
    const timeStr = formatConversationTimestamp(conv.updatedAt ?? conv.createdAt, lang);
    const subtitle = timeStr ? `${folderName} · ${timeStr}` : folderName;
    entries.push({
      id: `conv-${conv.id}`,
      group: 'conversations',
      title,
      subtitle,
      keywords: `conversation chat ${folderName} ${title}`,
      run: () => invokeRuntimeAction('loadConversation', conv.id),
    });
  }
  // Fallback: include any mounted sidebar DOM conversations not already in the in-memory list
  const convNodes = Array.from(doc.querySelectorAll<HTMLElement>('#convList .conv-item[data-conv-id]'));
  for (const node of convNodes) {
    const convId = node.dataset.convId;
    if (!convId || seenConvs.has(convId)) continue;
    const title = (node.querySelector('.conv-title, .conv-item-title')?.textContent || node.textContent || '').trim();
    if (!title) continue;
    seenConvs.add(convId);
    const folderName = (node.dataset.folderId && folderById.get(node.dataset.folderId)) || tr('cp.convUnfiled');
    const domTime = (node.querySelector('.conv-time, .conv-item-time')?.textContent || '').trim();
    const subtitle = domTime ? `${folderName} · ${domTime}` : folderName;
    entries.push({
      id: `conv-${convId}`,
      group: 'conversations',
      title,
      subtitle,
      keywords: `conversation chat ${folderName} ${title}`,
      run: () => invokeRuntimeAction('loadConversation', convId),
    });
  }

  // Project folder tabs currently mounted in the sidebar rail
  const folderNodes = Array.from(doc.querySelectorAll<HTMLElement>('#folderTabs .folder-tab[data-folder-id]'));
  for (const node of folderNodes) {
    const name = (node.querySelector('.folder-tab-name')?.textContent || node.getAttribute('title') || '').trim();
    if (!name) continue;
    entries.push({
      id: `folder-${node.dataset.folderId || name}`,
      group: 'projects',
      title: name,
      subtitle: tr('cp.switchProjectSub'),
      keywords: `project folder workspace 项目 ${name}`,
      run: () => node.click(),
    });
  }

  // Settings tabs directly discovered from #settingsModal DOM (or its inert
  // lazy-mount <template> before the first open).
  let settingsTabs = Array.from(doc.querySelectorAll<HTMLButtonElement>('#settingsModal .settings-tab[data-tab]'));
  if (!settingsTabs.length) {
    const template = doc.getElementById('settingsModalTemplate');
    if (template && 'content' in template) {
      const content = (template as HTMLTemplateElement).content;
      const nav = content.querySelector('.settings-tabs');
      if (nav && !options.translate) _applyI18n(nav);
      settingsTabs = Array.from(content.querySelectorAll<HTMLButtonElement>('.settings-tab[data-tab]'));
    }
  }
  for (const tabBtn of settingsTabs) {
    const tabId = tabBtn.dataset.tab;
    const label = (tabBtn.textContent || '').trim();
    if (!tabId || !label) continue;
    entries.push({
      id: `settings-${tabId}`,
      group: 'settings',
      title: tr('cp.settingsPrefix', { label }),
      keywords: `settings ${tabId} ${label} 设置`,
      run: () => {
        invokeRuntimeAction('openSettings');
        invokeRuntimeAction('switchSettingsTab', tabId);
      },
    });
  }

  return entries;
}

interface CommandPaletteSetupPorts {
  readonly onBackdropClick: () => void;
  readonly onDialogClose: () => void;
}

const commandPaletteSurface = defineSurface<CommandPaletteViewProps, CommandPaletteSetupPorts>({
  id: 'command-palette',
  owner: 'frontend/src/surfaces/command-palette/index.ts',
  render: (props) => renderCommandPaletteView(props),
  setup: (host, ports, signal) => {
    host.addEventListener('click', (event) => {
      if (event.target === host) ports.onBackdropClick();
    }, { signal });
    host.addEventListener('close', () => {
      ports.onDialogClose();
    }, { signal });
  },
});

let activeDialog: HTMLDialogElement | null = null;
let activeHandle: SurfaceHandle<CommandPaletteViewProps> | null = null;

export function closeCommandPalette(): void {
  if (activeHandle) {
    activeHandle.dispose();
    activeHandle = null;
  }
  if (activeDialog) {
    if (activeDialog.open && typeof activeDialog.close === 'function') activeDialog.close();
    activeDialog.remove();
    activeDialog = null;
  }
}

export function openCommandPalette(ports: CommandPaletteHostPorts = {}): () => void {
  const doc = ports.document ?? document;
  if (activeDialog?.isConnected) {
    closeCommandPalette();
    return closeCommandPalette;
  }

  const lang = ports.lang?.() ?? _i18nLang ?? (doc.documentElement.lang || 'zh');
  const tr = ports.translate ?? t;
  const mac = ports.isMac ?? isMacPlatform();
  const allEntries = ports.getEntries
    ? ports.getEntries()
    : collectDefaultCommands(doc, lang, ports.invokeAction ?? fallbackInvoke, {
        translate: tr,
        isMac: mac,
        models: ports.getModels?.(),
        activeModelId: ports.getActiveModelId?.(),
        conversations: ports.getConversations?.(),
        folders: ports.getFolders?.(),
      });

  const dialog = doc.createElement('dialog');
  dialog.id = 'commandPaletteDialog';
  dialog.className = 'cp-dialog';
  dialog.setAttribute('aria-label', tr('cp.ariaLabel'));
  doc.body.appendChild(dialog);
  activeDialog = dialog;

  let query = '';
  let activeGroup: 'all' | CommandGroup = 'all';
  const groupCounts = new Map<CommandGroup, number>();
  for (const entry of allEntries) {
    groupCounts.set(entry.group, (groupCounts.get(entry.group) ?? 0) + 1);
  }
  const availableGroups: Array<'all' | CommandGroup> = [
    'all',
    ...(['actions', 'models', 'modes', 'conversations', 'projects', 'settings'] as const)
      .filter((g) => (groupCounts.get(g) ?? 0) > 0),
  ];

  const computeItems = (): CommandEntry[] => {
    const scoped = activeGroup === 'all'
      ? allEntries
      : allEntries.filter((entry) => entry.group === activeGroup);
    return filterCommands(scoped, query);
  };

  let items = computeItems();
  let activeIndex = 0;

  const paint = () => {
    if (!activeHandle) return;
    activeHandle.update({
      query,
      items,
      activeIndex,
      activeGroup,
      availableGroups,
      totalCount: allEntries.length,
      lang,
      translate: tr,
      isMac: mac,
      onSelectGroup: (group) => {
        activeGroup = group;
        items = computeItems();
        activeIndex = 0;
        paint();
        dialog.querySelector<HTMLInputElement>('#commandPaletteInput')?.focus();
      },
      onQueryInput: (val) => {
        query = val;
        items = computeItems();
        activeIndex = 0;
        paint();
      },
      onKeyDown: (event) => {
        if (event.key === 'Tab' && availableGroups.length > 1) {
          event.preventDefault();
          const curIdx = availableGroups.indexOf(activeGroup);
          const step = event.shiftKey ? -1 : 1;
          activeGroup = availableGroups[(curIdx + step + availableGroups.length) % availableGroups.length];
          items = computeItems();
          activeIndex = 0;
          paint();
        } else if (event.key === 'Home' && items.length > 0) {
          event.preventDefault();
          activeIndex = 0;
          paint();
          dialog.querySelector<HTMLElement>('#cp-opt-0')?.scrollIntoView?.({ block: 'nearest' });
        } else if (event.key === 'End' && items.length > 0) {
          event.preventDefault();
          activeIndex = items.length - 1;
          paint();
          dialog.querySelector<HTMLElement>(`#cp-opt-${activeIndex}`)?.scrollIntoView?.({ block: 'nearest' });
        } else if (event.key === 'ArrowDown') {
          event.preventDefault();
          if (items.length > 0) {
            activeIndex = (activeIndex + 1) % items.length;
            paint();
            dialog.querySelector<HTMLElement>(`#cp-opt-${activeIndex}`)?.scrollIntoView?.({ block: 'nearest' });
          }
        } else if (event.key === 'ArrowUp') {
          event.preventDefault();
          if (items.length > 0) {
            activeIndex = (activeIndex - 1 + items.length) % items.length;
            paint();
            dialog.querySelector<HTMLElement>(`#cp-opt-${activeIndex}`)?.scrollIntoView?.({ block: 'nearest' });
          }
        } else if (event.key === 'Enter') {
          event.preventDefault();
          const chosen = items[activeIndex];
          if (chosen) {
            closeCommandPalette();
            chosen.run();
          }
        }
      },
      onSelectIndex: (idx) => {
        const chosen = items[idx];
        if (chosen) {
          closeCommandPalette();
          chosen.run();
        }
      },
      onHoverIndex: (idx) => {
        if (idx !== activeIndex) {
          activeIndex = idx;
          paint();
        }
      },
    });
  };

  activeHandle = commandPaletteSurface.mount(dialog, {
    query,
    items,
    activeIndex,
    activeGroup,
    availableGroups,
    totalCount: allEntries.length,
    lang,
    translate: tr,
    isMac: mac,
    onSelectGroup: () => {},
    onQueryInput: () => {},
    onKeyDown: () => {},
    onSelectIndex: () => {},
    onHoverIndex: () => {},
  }, {
    onBackdropClick: () => closeCommandPalette(),
    onDialogClose: () => {
      if (activeDialog === dialog) {
        closeCommandPalette();
        ports.onClose?.();
      }
    },
  });
  paint();

  if (typeof dialog.showModal === 'function') {
    dialog.showModal();
  } else {
    dialog.setAttribute('open', '');
  }
  const input = dialog.querySelector<HTMLInputElement>('#commandPaletteInput');
  input?.focus();

  return closeCommandPalette;
}
