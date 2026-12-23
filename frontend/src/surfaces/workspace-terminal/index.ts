/**
 * Server-Attached Multi-Tab Interactive Workspace Terminal Drawer (`⌘J`).
 *
 * Connects over authenticated WebSocket `/api/v4/conversations/{convId}/terminal/ws`
 * (`tofu.terminal.v1`), supports multi-tab shells, project script launching,
 * ANSI color rendering, drag-resize height persistence, and 1-click "Attach output
 * to Agent" context compilation. Zero startup bundle cost.
 */
import './surface.css';
import { defineSurface, type SurfaceHandle } from '../runtime';
import { resolveActiveConvId } from '../diff-review-drawer/checkpoints';
import {
  buildTerminalWsUrl,
  type WorkbenchScriptEntry,
} from '../../api/endpoint-registry/workbench';
import { copyTextToClipboard } from '../../core/clipboard';
import { asRecord } from '../../core/value-guards';
import { AnsiTerminalBuffer } from './ansi';
import {
  renderWorkspaceTerminalView,
  type TerminalTabState,
  type TerminalTabViewModel,
  type WorkspaceTerminalViewPorts,
  type WorkspaceTerminalViewProps,
} from './view';

const HEIGHT_STORAGE_KEY = 'tofu_workspace_terminal_height';
const MIN_HEIGHT = 200;
const MAX_HEIGHT = 560;
const DEFAULT_HEIGHT = 300;

export interface TerminalSocketLike {
  readonly readyState: number;
  send(data: string): void;
  close(): void;
  onopen: ((ev: Event) => void) | null;
  onmessage: ((ev: MessageEvent) => void) | null;
  onerror: ((ev: Event) => void) | null;
  onclose: ((ev: CloseEvent) => void) | null;
}

export interface WorkspaceTerminalHostPorts {
  readonly document?: Document;
  readonly window?: Window;
  readonly lang?: () => string;
  readonly getConvId?: () => string | null;
  readonly createSocket?: (url: string, protocol: string) => TerminalSocketLike;
  readonly fetchScripts?: (convId: string) => Promise<readonly WorkbenchScriptEntry[]>;
  readonly onAttachOutput?: (snippet: string) => void;
  readonly onCopyText?: (text: string) => Promise<void> | void;
}

export interface WorkspaceTerminalController {
  open(opts?: { readonly runCommand?: string; readonly title?: string }): void;
  toggle(): void;
  close(): void;
  isOpen(): boolean;
  dispose(): void;
}

interface LiveTab {
  readonly id: string;
  title: string;
  convId: string;
  state: TerminalTabState;
  cwd: string;
  exitCode: number | null;
  errorMessage: string | null;
  pendingCommand: string | null;
  readonly buffer: AnsiTerminalBuffer;
  socket: TerminalSocketLike | null;
}

const terminalSurface = defineSurface<WorkspaceTerminalViewProps, WorkspaceTerminalViewPorts>({
  id: 'workspace-terminal',
  owner: 'frontend/src/surfaces/workspace-terminal/index.ts',
  render: renderWorkspaceTerminalView,
});

function clampHeight(raw: number): number {
  if (!Number.isFinite(raw)) return DEFAULT_HEIGHT;
  return Math.max(MIN_HEIGHT, Math.min(MAX_HEIGHT, Math.round(raw)));
}

export function mountWorkspaceTerminal(
  host: HTMLElement,
  ports: WorkspaceTerminalHostPorts = {},
): WorkspaceTerminalController {
  const doc = ports.document ?? host.ownerDocument;
  const win = ports.window ?? doc.defaultView ?? window;
  const readLang = () => ports.lang?.() || (doc.documentElement.lang?.startsWith('zh') ? 'zh' : 'en');

  let disposed = false;
  let open = false;
  let heightPx = (() => {
    try {
      const saved = win.localStorage.getItem(HEIGHT_STORAGE_KEY);
      return saved ? clampHeight(Number(saved)) : DEFAULT_HEIGHT;
    } catch {
      return DEFAULT_HEIGHT;
    }
  })();

  let tabs: LiveTab[] = [];
  let activeTabId = '';
  let tabSeq = 0;
  let commandInput = '';
  let scripts: readonly WorkbenchScriptEntry[] = [];
  let scriptsConvId = '';
  let scriptsAbort: AbortController | null = null;
  let copiedToast = false;
  let dragCleanup: (() => void) | null = null;
  let handle: SurfaceHandle<WorkspaceTerminalViewProps> | null = null;

  const toViewModels = (): TerminalTabViewModel[] => tabs.map((t) => ({
    id: t.id,
    title: t.title,
    state: t.state,
    cwd: t.cwd,
    exitCode: t.exitCode,
    errorMessage: t.errorMessage,
    lines: t.buffer.getLines(),
  }));

  const scrollOutputToBottom = (): void => {
    queueMicrotask(() => {
      if (disposed) return;
      const el = host.querySelector<HTMLElement>('[data-wt-output]');
      if (el) el.scrollTop = el.scrollHeight;
    });
  };

  const paint = (): void => {
    if (disposed || !handle) return;
    host.hidden = !open;
    handle.update({
      lang: readLang(),
      open,
      heightPx,
      tabs: toViewModels(),
      activeTabId,
      commandInput,
      scripts,
      copiedToast,
    });
  };

  const sendJson = (tab: LiveTab, payload: Record<string, unknown>): void => {
    if (!tab.socket || tab.socket.readyState !== 1) return;
    try {
      tab.socket.send(JSON.stringify(payload));
    } catch { /* ignore send on closing socket */ }
  };

  const resolveConvId = (): string | null => ports.getConvId?.() ?? resolveActiveConvId(doc);

  const loadScriptsIfNeeded = async (convId: string): Promise<void> => {
    if (!convId || scriptsConvId === convId) return;
    scriptsAbort?.abort();
    const controller = new AbortController();
    scriptsAbort = controller;
    try {
      let nextScripts: readonly WorkbenchScriptEntry[] | null = null;
      if (ports.fetchScripts) {
        const fetched = await ports.fetchScripts(convId);
        if (disposed || controller.signal.aborted || resolveConvId() !== convId) return;
        nextScripts = Array.isArray(fetched) ? fetched : [];
      } else if (typeof fetch === 'function') {
        const resp = await fetch(`/api/v4/conversations/${encodeURIComponent(convId)}/workbench/scripts`, {
          credentials: 'same-origin',
          signal: controller.signal,
        });
        if (disposed || controller.signal.aborted || resolveConvId() !== convId) return;
        if (!resp.ok) return;
        const parsed = asRecord(await resp.json());
        const data = asRecord(parsed?.data);
        nextScripts = Array.isArray(data?.scripts) ? (data.scripts as WorkbenchScriptEntry[]) : [];
      }
      if (nextScripts === null || disposed || controller.signal.aborted || resolveConvId() !== convId) return;
      scripts = nextScripts;
      scriptsConvId = convId;
      paint();
    } catch { /* optional scripts */ }
    finally {
      if (scriptsAbort === controller) scriptsAbort = null;
    }
  };

  const spawnTab = (opts: { title?: string; runCommand?: string } = {}): LiveTab | null => {
    const convId = resolveConvId();
    const isZh = readLang() === 'zh';
    if (!convId) {
      tabSeq += 1;
      const errTab: LiveTab = {
        id: `wt-${tabSeq}`,
        title: opts.title || (isZh ? `终端 ${tabSeq}` : `Shell ${tabSeq}`),
        convId: '',
        state: 'error',
        cwd: '',
        exitCode: null,
        errorMessage: isZh
          ? '请先打开一个已关联本地工作区的对话以启动终端。'
          : 'Attach a local project workspace to this conversation to launch a terminal.',
        pendingCommand: null,
        buffer: new AnsiTerminalBuffer(),
        socket: null,
      };
      tabs = [...tabs, errTab];
      activeTabId = errTab.id;
      paint();
      return errTab;
    }

    void loadScriptsIfNeeded(convId);
    tabSeq += 1;
    const tab: LiveTab = {
      id: `wt-${tabSeq}`,
      title: opts.title || (isZh ? `终端 ${tabSeq}` : `Shell ${tabSeq}`),
      convId,
      state: 'connecting',
      cwd: '',
      exitCode: null,
      errorMessage: null,
      pendingCommand: opts.runCommand?.trim() || null,
      buffer: new AnsiTerminalBuffer(),
      socket: null,
    };
    tabs = [...tabs, tab];
    activeTabId = tab.id;
    paint();

    const url = buildTerminalWsUrl(convId, 120, 30, win.location);
    let socket: TerminalSocketLike;
    try {
      socket = ports.createSocket
        ? ports.createSocket(url, 'tofu.terminal.v1')
        : new WebSocket(url, 'tofu.terminal.v1') as unknown as TerminalSocketLike;
    } catch {
      tab.state = 'error';
      tab.errorMessage = readLang() === 'zh'
        ? '无法连接到工作区终端（WebSocket 初始化失败）。'
        : 'Could not connect to workspace terminal (failed to open WebSocket).';
      paint();
      return tab;
    }
    tab.socket = socket;

    socket.onmessage = (ev) => {
      if (disposed) return;
      try {
        const frame = asRecord(JSON.parse(String(ev.data)));
        if (!frame) return;
        const type = String(frame.type || '');
        if (type === 'ready') {
          tab.state = 'ready';
          tab.cwd = String(frame.cwd || '');
          tab.errorMessage = null;
          if (tab.pendingCommand) {
            const cmd = tab.pendingCommand;
            tab.pendingCommand = null;
            sendJson(tab, { type: 'input', data: `${cmd}\n` });
          }
        } else if (type === 'output') {
          tab.buffer.write(String(frame.data || ''));
        } else if (type === 'exit') {
          tab.state = 'exited';
          tab.exitCode = typeof frame.code === 'number' ? frame.code : null;
        } else if (type === 'error') {
          tab.state = 'error';
          tab.errorMessage = String(frame.message || 'Terminal error');
        }
        paint();
        if (tab.id === activeTabId) scrollOutputToBottom();
      } catch { /* ignore malformed frame */ }
    };

    socket.onerror = () => {
      if (disposed) return;
      if (tab.state === 'connecting') {
        tab.state = 'error';
        tab.errorMessage = readLang() === 'zh'
          ? '无法连接到工作区终端（请确认当前对话已绑定本地工作区目录）。'
          : 'Could not connect to workspace terminal (ensure a local project folder is attached).';
        paint();
      }
    };

    socket.onclose = () => {
      if (disposed) return;
      if (tab.state === 'ready' || tab.state === 'connecting') {
        tab.state = 'exited';
        paint();
      }
    };

    return tab;
  };

  const closeTab = (id: string): void => {
    const idx = tabs.findIndex((t) => t.id === id);
    if (idx === -1) return;
    const target = tabs[idx];
    try { target.socket?.close(); } catch { /* ignore */ }
    tabs = tabs.filter((t) => t.id !== id);
    if (activeTabId === id) {
      activeTabId = tabs[Math.max(0, idx - 1)]?.id ?? '';
    }
    paint();
  };

  const getActiveTab = (): LiveTab | null => tabs.find((t) => t.id === activeTabId) ?? tabs[0] ?? null;

  handle = terminalSurface.mount(
    host,
    {
      lang: readLang(),
      open,
      heightPx,
      tabs: toViewModels(),
      activeTabId,
      commandInput,
      scripts,
      copiedToast,
    },
    {
      onSelectTab: (id) => {
        activeTabId = id;
        copiedToast = false;
        paint();
        scrollOutputToBottom();
      },
      onNewTab: () => {
        spawnTab();
      },
      onCloseTab: closeTab,
      onCommandInput: (value) => {
        commandInput = value;
        paint();
      },
      onSubmitCommand: () => {
        const tab = getActiveTab();
        if (!tab) return;
        const cmd = commandInput;
        commandInput = '';
        sendJson(tab, { type: 'input', data: `${cmd}\n` });
        paint();
      },
      onSendInterrupt: () => {
        const tab = getActiveTab();
        if (tab) sendJson(tab, { type: 'signal', signal: 'SIGINT' });
      },
      onClearActive: () => {
        const tab = getActiveTab();
        if (tab) {
          tab.buffer.clear();
          paint();
        }
      },
      onRunScript: (script) => {
        spawnTab({ title: script.name, runCommand: script.command });
      },
      onCopyOutput: () => {
        const tab = getActiveTab();
        if (!tab) return;
        const text = tab.buffer.getTailText(200);
        if (ports.onCopyText) {
          void ports.onCopyText(text);
        } else {
          void copyTextToClipboard(text);
        }
        copiedToast = true;
        paint();
      },
      onAttachOutputToComposer: () => {
        const tab = getActiveTab();
        if (!tab) return;
        const sel = win.getSelection?.()?.toString()?.trim() || '';
        const body = sel || tab.buffer.getTailText(60);
        if (!body) return;
        const header = readLang() === 'zh'
          ? `以下是终端 \`${tab.title}\` 的输出，请协助分析/处理：`
          : `Here is output from terminal \`${tab.title}\`:`;
        const formatted = `${header}\n\`\`\`text\n${body}\n\`\`\``;
        if (ports.onAttachOutput) {
          ports.onAttachOutput(formatted);
        } else {
          const input = doc.getElementById('userInput') as HTMLTextAreaElement | null;
          if (input) {
            input.value = input.value.trim() ? `${input.value.trim()}\n\n${formatted}` : formatted;
            input.dispatchEvent(new Event('input', { bubbles: true }));
            input.focus();
          }
        }
      },
      onStartResize: (event) => {
        if (event.button !== 0) return;
        event.preventDefault();
        dragCleanup?.();
        const startY = event.clientY;
        const startH = heightPx;
        const onMove = (me: PointerEvent) => {
          heightPx = clampHeight(startH + (startY - me.clientY));
          paint();
        };
        const finish = () => {
          try { win.localStorage.setItem(HEIGHT_STORAGE_KEY, String(heightPx)); } catch { /* ignore */ }
          dragCleanup?.();
          dragCleanup = null;
        };
        win.addEventListener('pointermove', onMove);
        win.addEventListener('pointerup', finish, { once: true });
        win.addEventListener('pointercancel', finish, { once: true });
        dragCleanup = () => {
          win.removeEventListener('pointermove', onMove);
          win.removeEventListener('pointerup', finish);
          win.removeEventListener('pointercancel', finish);
        };
      },
      onCloseDrawer: () => {
        open = false;
        paint();
      },
    },
  );

  return {
    open(opts = {}) {
      if (disposed) return;
      open = true;
      if (opts.runCommand) {
        spawnTab({ title: opts.title || opts.runCommand.slice(0, 24), runCommand: opts.runCommand });
      } else if (tabs.length === 0) {
        spawnTab({ title: opts.title });
      } else {
        const convId = resolveConvId();
        if (convId) void loadScriptsIfNeeded(convId);
        paint();
      }
      queueMicrotask(() => {
        host.querySelector<HTMLInputElement>('[data-wt-cmd-input]')?.focus();
      });
    },
    toggle() {
      if (open) {
        open = false;
        paint();
      } else {
        this.open();
      }
    },
    close() {
      open = false;
      paint();
    },
    isOpen: () => open,
    dispose() {
      if (disposed) return;
      disposed = true;
      scriptsAbort?.abort();
      scriptsAbort = null;
      dragCleanup?.();
      for (const tab of tabs) {
        try { tab.socket?.close(); } catch { /* ignore */ }
      }
      tabs = [];
      handle?.dispose();
      handle = null;
    },
  };
}
