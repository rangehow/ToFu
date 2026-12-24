/**
 * Keyboard Shortcuts Reference & Customizer (`⌘/` or `?`) — lazy declarative `lit-html` surface.
 */
import './surface.css';
import { formatShortcutKeys, isMacPlatform } from '../../core/platform-shortcut';
import {
  captureKeybindingFromEvent,
  findKeybindingConflict,
  keybindingToTokens,
  loadKeybindingOverrides,
  resetAllKeybindings,
  resolveAllKeybindings,
  saveKeybindingOverride,
  type KeybindingActionId,
} from '../../core/keybindings';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderShortcutsHelpView,
  type ShortcutSection,
  type ShortcutsHelpViewProps,
} from './view';

export interface ShortcutsHelpPorts {
  readonly document?: Document;
  readonly lang?: () => string;
  readonly onOpenCommandPalette?: () => void;
  readonly onClose?: () => void;
}

export function buildShortcutSections(
  lang: string,
  isMac = isMacPlatform(),
  storage?: Pick<Storage, 'getItem'> | null,
): ShortcutSection[] {
  const isZh = lang === 'zh';
  const keys = (tokens: readonly string[]) => formatShortcutKeys(tokens, isMac);
  const resolved = resolveAllKeybindings(storage);
  const overrides = loadKeybindingOverrides(storage);
  const bind = (actionId: KeybindingActionId, label: string) => ({
    actionId,
    label,
    keys: keys(keybindingToTokens(resolved[actionId])),
    customized: Boolean(overrides[actionId]),
  });

  return [
    {
      title: isZh ? '开发者工作台与导航' : 'Workbench & Navigation',
      items: [
        bind('commandPalette', isZh ? '打开统一命令面板' : 'Open Command Palette'),
        bind('filePicker', isZh ? '快速打开工作区文件' : 'Quick Open Workspace File'),
        bind('workspaceSearch', isZh ? '工作区代码全文检索' : 'Workspace Code Search'),
        bind('diffReview', isZh ? '打开变更文件审查与 Git/PR' : 'Files Changed Review & Git/PR'),
        bind('terminal', isZh ? '切换交互式工作区终端' : 'Toggle Workspace Terminal'),
        bind('livePreview', isZh ? '打开实时应用预览分屏' : 'Toggle Live App Preview'),
        bind('attentionCenter', isZh ? '打开待我处理中心' : 'Open Attention Center'),
        bind('contextDock', isZh ? '切换右侧对话驾驶舱' : 'Toggle Session Context Dock'),
        bind('sidebarSearch', isZh ? '搜索历史对话' : 'Search Conversation History'),
        bind('sidebar', isZh ? '切换侧边栏显示' : 'Toggle Sidebar'),
        bind('settings', isZh ? '打开设置' : 'Open Settings'),
        bind('shortcutsHelp', isZh ? '查看与自定义快捷键' : 'Keyboard Shortcuts'),
      ],
    },
    {
      title: isZh ? '流式对话与无打断输入' : 'Composer & Streaming Flow',
      items: [
        { label: isZh ? '发送（生成中自动排队/插话）' : 'Send (Queue/Steer while streaming)', keys: ['Enter'] },
        { label: isZh ? '生成中反选方式立即发送' : 'Opposite Queue/Steer while streaming', keys: keys(['Mod', 'Enter']) },
        { label: isZh ? '输入框换行' : 'Insert Newline', keys: keys(['Shift', 'Enter']) },
        { label: isZh ? '输入框内引用工作区文件' : 'Mention Workspace File in Composer', keys: ['@'] },
        { label: isZh ? '关闭当前弹窗 / 浮层' : 'Close Active Modal / Overlay', keys: ['Esc'] },
      ],
    },
    {
      title: isZh ? 'Diff 审查抽屉' : 'Diff Review Drawer',
      items: [
        { label: isZh ? '聚焦文件路径筛选框' : 'Focus File Path Filter', keys: ['/'] },
        { label: isZh ? '切换下一个 / 上一个文件' : 'Next / Previous Changed File', keys: ['j', 'k'] },
        { label: isZh ? '切换单栏 / 左右分栏视图' : 'Toggle Unified / Split Diff', keys: ['s'] },
        { label: isZh ? '一键复制当前文件路径' : 'Copy Active File Path', keys: ['c'] },
      ],
    },
  ];
}

interface ShortcutsHelpSetupPorts {
  readonly onBackdropClick: () => void;
  readonly onDialogClose: () => void;
}

const shortcutsHelpSurface = defineSurface<ShortcutsHelpViewProps, ShortcutsHelpSetupPorts>({
  id: 'shortcuts-help',
  owner: 'frontend/src/surfaces/shortcuts-help/index.ts',
  render: (props) => renderShortcutsHelpView(props),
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
let activeHandle: SurfaceHandle<ShortcutsHelpViewProps> | null = null;

export function closeShortcutsHelp(): void {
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

export function openShortcutsHelp(ports: ShortcutsHelpPorts = {}): () => void {
  const doc = ports.document ?? document;
  if (activeDialog?.isConnected) {
    closeShortcutsHelp();
    return closeShortcutsHelp;
  }

  const lang = ports.lang?.() ?? (doc.documentElement.lang?.startsWith('en') ? 'en' : 'zh');
  const storage = doc.defaultView?.localStorage;
  const dialog = doc.createElement('dialog');
  dialog.id = 'shortcutsHelpDialog';
  dialog.className = 'sh-dialog';
  dialog.setAttribute('aria-label', lang === 'zh' ? '键盘快捷键' : 'Keyboard Shortcuts');
  doc.body.appendChild(dialog);
  activeDialog = dialog;

  let recordingActionId: KeybindingActionId | null = null;
  let conflictMessage: string | null = null;

  const paint = (): void => {
    if (!activeHandle) return;
    if (recordingActionId) dialog.setAttribute('data-recording-shortcut', '1');
    else dialog.removeAttribute('data-recording-shortcut');
    const overrides = loadKeybindingOverrides(storage);
    activeHandle.update({
      lang,
      sections: buildShortcutSections(lang, isMacPlatform(), storage),
      recordingActionId,
      conflictMessage,
      hasCustomBindings: Object.keys(overrides).length > 0,
      onStartRecording: (actionId) => {
        recordingActionId = actionId;
        conflictMessage = null;
        paint();
      },
      onCancelRecording: () => {
        recordingActionId = null;
        conflictMessage = null;
        paint();
      },
      onResetAll: () => {
        resetAllKeybindings(storage);
        recordingActionId = null;
        conflictMessage = null;
        paint();
      },
      onClose: close,
      onOpenCommandPalette: ports.onOpenCommandPalette,
    });
  };

  const onRecordKeyDown = (e: KeyboardEvent): void => {
    if (!recordingActionId) return;
    e.preventDefault();
    e.stopPropagation();
    if (e.key === 'Escape') {
      recordingActionId = null;
      conflictMessage = null;
      paint();
      return;
    }
    const spec = captureKeybindingFromEvent(e);
    if (!spec) return;
    const all = resolveAllKeybindings(storage);
    const conflict = findKeybindingConflict(recordingActionId, spec, all);
    if (conflict) {
      conflictMessage = lang === 'zh'
        ? `该组合键与 "${conflict}" 冲突，请换一个组合键。`
        : `Shortcut conflicts with "${conflict}". Choose another combination.`;
      paint();
      return;
    }
    saveKeybindingOverride(recordingActionId, spec, storage);
    recordingActionId = null;
    conflictMessage = null;
    paint();
  };

  const close = (): void => {
    dialog.removeEventListener('keydown', onRecordKeyDown, true);
    closeShortcutsHelp();
    ports.onClose?.();
  };

  activeHandle = shortcutsHelpSurface.mount(
    dialog,
    {
      lang,
      sections: buildShortcutSections(lang, isMacPlatform(), storage),
      onClose: close,
      onOpenCommandPalette: ports.onOpenCommandPalette,
    },
    {
      onBackdropClick: close,
      onDialogClose: close,
    },
  );
  dialog.addEventListener('keydown', onRecordKeyDown, true);
  paint();

  if (typeof dialog.showModal === 'function') dialog.showModal();
  else dialog.setAttribute('open', '');

  return close;
}
