/**
 * Unified Command Palette (⌘K) — lazy declarative lit-html surface.
 *
 * Responsibility: instant fuzzy command/conversation/project/mode/settings
 * navigation inside a native `<dialog>` top-layer shell. Zero startup bundle
 * weight; loaded on demand when the user invokes ⌘K or clicks the command trigger.
 */
import './surface.css';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderCommandPaletteView,
  type CommandEntry,
  type CommandGroup,
  type CommandPaletteViewProps,
} from './view';

export type { CommandEntry } from './view';

export interface CommandPaletteHostPorts {
  readonly document?: Document;
  readonly lang?: () => string;
  readonly getEntries?: () => CommandEntry[];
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
  // Acronym / word-initial match on title (e.g. "drd" -> "Diff Review Drawer", "nc" -> "New Chat")
  const words = titleLower.split(/[\s\-_/:→()]+/).filter(Boolean);
  if (q.length >= 2 && words.length >= q.length) {
    const initials = words.map((w) => w[0]).join('');
    if (initials.startsWith(q)) return 50;
  }
  if (hay.includes(q)) return 40;
  // Ordered token subsequence match across space-separated terms
  const tokens = q.split(/\s+/).filter(Boolean);
  if (tokens.length > 1 && tokens.every((tok) => hay.includes(tok))) return 30;
  // Lightweight fuzzy subsequence on title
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

export function collectDefaultCommands(
  doc: Document,
  lang: string,
  invokeRuntimeAction: (name: string, ...args: unknown[]) => void = fallbackInvoke,
): CommandEntry[] {
  const isZh = lang === 'zh';
  const activeTheme = doc.documentElement?.dataset?.theme || 'dark';
  const themeSubtitle = (id: string) => (
    activeTheme === id ? (isZh ? '当前激活' : 'Active') : undefined
  );
  const entries: CommandEntry[] = [
    {
      id: 'act-new-chat',
      group: 'actions',
      title: isZh ? '新建对话' : 'New Chat',
      subtitle: isZh ? '开始一个全新会话' : 'Start a fresh conversation',
      keywords: 'new chat conversation 新建 对话',
      shortcut: '⌘N',
      run: () => invokeRuntimeAction('newChat'),
    },
    {
      id: 'act-sidebar-search',
      group: 'actions',
      title: isZh ? '全文搜索历史对话' : 'Search Conversation Transcripts',
      subtitle: isZh ? '按关键词搜索全部消息内容' : 'Full-text search across all turns',
      keywords: 'search transcript history 搜索 历史',
      shortcut: '⌘⇧F',
      run: () => invokeRuntimeAction('toggleSidebarSearch'),
    },
    {
      id: 'act-open-settings',
      group: 'actions',
      title: isZh ? '打开设置' : 'Open Settings',
      subtitle: isZh ? '模型、服务商、MCP、网络与偏好' : 'Models, providers, MCP, network & preferences',
      keywords: 'settings preferences config 设置 配置',
      shortcut: '⌘,',
      run: () => invokeRuntimeAction('openSettings'),
    },
    {
      id: 'act-toggle-sidebar',
      group: 'actions',
      title: isZh ? '切换侧边栏显示' : 'Toggle Sidebar',
      keywords: 'sidebar collapse expand 侧边栏 折叠',
      shortcut: '⌘B',
      run: () => invokeRuntimeAction('toggleSidebar'),
    },
    {
      id: 'act-toggle-conv-dock',
      group: 'actions',
      title: isZh ? '切换右侧对话驾驶舱' : 'Toggle Session Context Dock',
      subtitle: isZh ? '查看模型遥测、上下文水位、任务进度、交付物与工作区溯源' : 'Telemetry, context meter, live tasks, deliverables & workspace context',
      keywords: 'context dock right sidebar telemetry deliverables inspector 右侧 侧边栏 驾驶舱 上下文 交付物 遥测',
      shortcut: '⌘\\',
      run: () => invokeRuntimeAction('toggleConversationDock'),
    },
    {
      id: 'act-diff-review-drawer',
      group: 'actions',
      title: isZh ? '打开变更文件审查抽屉' : 'Open Files Changed Review Drawer',
      subtitle: isZh ? '按文件树浏览词级高亮 Diff、展开上下文与一键复制路径' : 'Review word-level diffs, filter changed files & copy paths',
      keywords: 'diff review drawer files changed patch git 差异 变更 文件 审查 抽屉',
      shortcut: '⌘⇧D',
      run: () => invokeRuntimeAction('openDiffReviewDrawer'),
    },
    {
      id: 'act-compact-context',
      group: 'actions',
      title: isZh ? '立即压缩上下文' : 'Compact Conversation Context',
      subtitle: isZh ? '整理较早对话历史以释放上下文余量' : 'Summarize older history to reclaim context headroom',
      keywords: 'compact context summarize memory headroom 压缩 上下文 摘要',
      run: () => invokeRuntimeAction('runManualCompaction'),
    },
    {
      id: 'act-project',
      group: 'actions',
      title: isZh ? '绑定或管理项目工作区' : 'Attach / Manage Project Workspace',
      subtitle: isZh ? '打开 Project Co-Pilot 工作区配置' : 'Open Project Co-Pilot workspace panel',
      keywords: 'project workspace folder repo 项目 工作区 目录',
      run: () => invokeRuntimeAction('openProjectModal'),
    },
    {
      id: 'act-memory',
      group: 'actions',
      title: isZh ? '打开记忆库 (Memory)' : 'Open Memory',
      subtitle: isZh ? '查看与编辑长期偏好和项目记忆' : 'Inspect and edit persistent agent memories',
      keywords: 'memory skills 记忆 技能',
      run: () => invokeRuntimeAction('openMemoryModal'),
    },
    {
      id: 'act-paper',
      group: 'actions',
      title: isZh ? '切换到论文阅读' : 'Switch to Paper Reader',
      keywords: 'paper pdf arxiv 论文 阅读',
      run: () => invokeRuntimeAction('togglePaperMode'),
    },
    {
      id: 'act-myday',
      group: 'actions',
      title: isZh ? '打开我的一天 (My Day)' : 'Open My Day',
      keywords: 'myday daily report tasks 我的一天 日报',
      run: () => invokeRuntimeAction('openDailyReport'),
    },
    {
      id: 'act-office-world',
      group: 'actions',
      title: isZh ? '切换到办公室 (Office World)' : 'Switch to Office World',
      keywords: 'world office agents team 办公室 世界 智能体',
      run: () => {
        if (typeof window !== 'undefined') window.location.hash = '#/world';
      },
    },
    {
      id: 'act-remote-access',
      group: 'actions',
      title: isZh ? '公网穿透与手机扫码连接' : 'Public Tunnel & Mobile QR Connect',
      subtitle: isZh ? '开启加密 HTTPS 公网地址，生成手机免密登录二维码' : 'Start an encrypted HTTPS tunnel and generate a one-scan mobile login QR',
      keywords: 'remote access tunnel cloudflare tailscale frp mobile phone qr scan public 公网 穿透 隧道 手机 扫码 二维码 连接',
      run: () => invokeRuntimeAction('openRemoteAccess'),
    },
    {
      id: 'act-devices',
      group: 'actions',
      title: isZh ? '打开资源中心 (节点 / 算力 / Colab / 云盘)' : 'Open Resource Hub (Nodes, Compute, Colab, Drives)',
      subtitle: isZh ? '统一查看节点、GPU、Gemini Colab、网络代理与云盘存储' : 'Unified view of nodes, GPUs, Colab, network & cloud drives',
      keywords: 'resources devices nodes compute gpu colab gemini drive webdav s3 proxy browser 资源 中心 节点 算力 云盘 网盘 网络 设备',
      run: () => invokeRuntimeAction('openResources'),
    },
    {
      id: 'act-shortcuts',
      group: 'actions',
      title: isZh ? '查看键盘快捷键' : 'Keyboard Shortcuts',
      subtitle: isZh ? '浏览全部高频快捷键' : 'View all keyboard shortcuts',
      keywords: 'shortcuts keyboard help keys 快捷键 帮助',
      shortcut: '⌘/',
      run: () => invokeRuntimeAction('openShortcutsHelp'),
    },
    {
      id: 'act-theme-tofu',
      group: 'actions',
      title: isZh ? '切换主题：豆腐 (Tofu)' : 'Theme: Tofu Paper',
      subtitle: themeSubtitle('tofu'),
      keywords: 'theme tofu warm sepia 主题 豆腐',
      run: () => invokeRuntimeAction('selectTheme', 'tofu'),
    },
    {
      id: 'act-theme-dark',
      group: 'actions',
      title: isZh ? '切换主题：暗色 (Dark)' : 'Theme: Warm Charcoal Dark',
      subtitle: themeSubtitle('dark'),
      keywords: 'theme dark night 主题 暗色 深色',
      run: () => invokeRuntimeAction('selectTheme', 'dark'),
    },
    {
      id: 'act-theme-light',
      group: 'actions',
      title: isZh ? '切换主题：亮色 (Light)' : 'Theme: Editorial Light',
      subtitle: themeSubtitle('light'),
      keywords: 'theme light day 主题 亮色 浅色',
      run: () => invokeRuntimeAction('selectTheme', 'light'),
    },
    {
      id: 'act-effort-low',
      group: 'modes',
      title: isZh ? '推理深度：低 (Low)' : 'Reasoning Effort: Low',
      keywords: 'thinking reasoning depth effort low 推理 深度 低',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'low'),
    },
    {
      id: 'act-effort-medium',
      group: 'modes',
      title: isZh ? '推理深度：中 (Medium)' : 'Reasoning Effort: Medium',
      keywords: 'thinking reasoning depth effort medium 推理 深度 中',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'medium'),
    },
    {
      id: 'act-effort-high',
      group: 'modes',
      title: isZh ? '推理深度：高 (High)' : 'Reasoning Effort: High',
      keywords: 'thinking reasoning depth effort high 推理 深度 高',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'high'),
    },
    {
      id: 'act-effort-max',
      group: 'modes',
      title: isZh ? '推理深度：极深 (Max)' : 'Reasoning Effort: Max',
      keywords: 'thinking reasoning depth effort max 推理 深度 最大 极深',
      run: () => invokeRuntimeAction('selectThinkingDepth', 'max'),
    },
  ];

  // Agent execution modes present in DOM
  const modeSelectors: ReadonlyArray<[string, string, string, string]> = [
    ['agentModeStandard', isZh ? '常规模式' : 'Standard Mode', isZh ? '直接回复与工具调用' : 'Direct response and tools', 'standard chat 常规'],
    ['delegateModeToggle', isZh ? '委派模式 (Delegate)' : 'Delegate Mode', isZh ? '主智能体规划调度，子智能体执行' : 'Lead plans, sub-agents execute', 'delegate swarm 委派 子智能体'],
    ['planModeToggle', isZh ? '计划模式 (Plan)' : 'Plan Mode', isZh ? '只读探索，确认后再修改' : 'Read-only exploration before editing', 'plan readonly 计划 只读'],
    ['autopilotToggle', isZh ? '自主推进模式' : 'Autonomous Mode', isZh ? '围绕目标持续自主推进，直到完成或需你确认' : 'Autonomous multi-step goal execution', 'autopilot autonomous goal 目标 自主 推进 自动'],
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

  // Recent conversations currently mounted in the sidebar
  const convNodes = Array.from(doc.querySelectorAll<HTMLElement>('#convList .conv-item[data-conv-id]'));
  for (const node of convNodes) {
    const convId = node.dataset.convId;
    const title = (node.querySelector('.conv-title, .conv-item-title')?.textContent || node.textContent || '').trim();
    if (!convId || !title) continue;
    entries.push({
      id: `conv-${convId}`,
      group: 'conversations',
      title,
      subtitle: convId,
      keywords: `conversation chat ${convId}`,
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
      subtitle: isZh ? '切换项目视图' : 'Switch project workspace',
      keywords: `project folder workspace 项目 ${name}`,
      run: () => node.click(),
    });
  }

  // Settings tabs directly discovered from #settingsModal DOM
  const settingsTabs = Array.from(doc.querySelectorAll<HTMLButtonElement>('#settingsModal .settings-tab[data-tab]'));
  for (const tabBtn of settingsTabs) {
    const tabId = tabBtn.dataset.tab;
    const label = (tabBtn.textContent || '').trim();
    if (!tabId || !label) continue;
    entries.push({
      id: `settings-${tabId}`,
      group: 'settings',
      title: `${isZh ? '设置' : 'Settings'} → ${label}`,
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

  const lang = ports.lang?.() ?? (doc.documentElement.lang?.startsWith('en') ? 'en' : 'zh');
  const allEntries = ports.getEntries
    ? ports.getEntries()
    : collectDefaultCommands(doc, lang, ports.invokeAction ?? fallbackInvoke);

  const dialog = doc.createElement('dialog');
  dialog.id = 'commandPaletteDialog';
  dialog.className = 'cp-dialog';
  dialog.setAttribute('aria-label', lang === 'zh' ? '命令面板' : 'Command Palette');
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
    ...(['actions', 'modes', 'conversations', 'projects', 'settings'] as const)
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
