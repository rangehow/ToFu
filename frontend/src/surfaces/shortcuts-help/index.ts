/**
 * Keyboard Shortcuts Reference (`⌘/` or `?`) — lazy declarative `lit-html` surface.
 *
 * Responsibility: zero-startup-cost discoverability for power-user Agent Harness
 * keyboard ergonomics, mounted inside a native `<dialog>` using `ui/lit.ts`.
 */
import './surface.css';
import { formatShortcutKeys, isMacPlatform } from '../../core/platform-shortcut';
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

export function buildShortcutSections(lang: string, isMac = isMacPlatform()): ShortcutSection[] {
  const isZh = lang === 'zh';
  const keys = (tokens: readonly string[]) => formatShortcutKeys(tokens, isMac);
  return [
    {
      title: isZh ? '导航与命令' : 'Navigation & Commands',
      items: [
        { label: isZh ? '打开统一命令面板' : 'Open Command Palette', keys: keys(['Mod', 'K']) },
        { label: isZh ? '全文搜索历史对话' : 'Full-Text Transcript Search', keys: keys(['Mod', 'Shift', 'F']) },
        { label: isZh ? '打开变更文件审查抽屉' : 'Open Files Changed Review Drawer', keys: keys(['Mod', 'Shift', 'D']) },
        { label: isZh ? '切换侧边栏显示' : 'Toggle Sidebar', keys: keys(['Mod', 'B']) },
        { label: isZh ? '打开待我处理中心' : 'Open Attention Center', keys: keys(['Mod', 'I']) },
        { label: isZh ? '切换右侧对话驾驶舱' : 'Toggle Session Context Dock', keys: keys(['Mod', '\\']) },
        { label: isZh ? '打开设置' : 'Open Settings', keys: keys(['Mod', ',']) },
        { label: isZh ? '查看键盘快捷键矩阵' : 'Show Keyboard Shortcut Matrix', keys: keys(['Mod', '/']) },
        { label: isZh ? '快捷键速查（非输入态）' : 'Quick Shortcut Sheet (non-editing)', keys: ['?'] },
      ],
    },
    {
      title: isZh ? '对话与命令面板' : 'Conversation & Palette',
      items: [
        { label: isZh ? '发送消息' : 'Send Message', keys: ['Enter'] },
        { label: isZh ? '输入框换行' : 'Insert Newline', keys: keys(['Shift', 'Enter']) },
        { label: isZh ? '关闭当前弹窗 / 浮层' : 'Close Active Modal / Overlay', keys: ['Esc'] },
        { label: isZh ? '命令面板切换分类' : 'Cycle Palette Category', keys: ['Tab'] },
        { label: isZh ? '命令面板上下选择' : 'Navigate Palette Results', keys: ['↑', '↓'] },
        { label: isZh ? '命令面板执行当前项' : 'Run Selected Command', keys: ['↵'] },
      ],
    },
    {
      title: isZh ? '变更文件审查抽屉' : 'Diff Review Drawer',
      items: [
        { label: isZh ? '聚焦文件路径筛选框' : 'Focus File Path Filter', keys: ['/'] },
        { label: isZh ? '切换下一个 / 上一个文件' : 'Next / Previous Changed File', keys: ['j', 'k'] },
        { label: isZh ? '一键复制当前文件路径' : 'Copy Active File Path', keys: ['c'] },
        { label: isZh ? '关闭审查抽屉' : 'Close Diff Review Drawer', keys: ['Esc'] },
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
  const dialog = doc.createElement('dialog');
  dialog.id = 'shortcutsHelpDialog';
  dialog.className = 'sh-dialog';
  dialog.setAttribute('aria-label', lang === 'zh' ? '键盘快捷键' : 'Keyboard Shortcuts');
  doc.body.appendChild(dialog);
  activeDialog = dialog;

  const close = (): void => {
    closeShortcutsHelp();
    ports.onClose?.();
  };

  activeHandle = shortcutsHelpSurface.mount(
    dialog,
    {
      lang,
      sections: buildShortcutSections(lang),
      onClose: close,
      onOpenCommandPalette: ports.onOpenCommandPalette,
    },
    {
      onBackdropClick: close,
      onDialogClose: close,
    },
  );

  if (typeof dialog.showModal === 'function') dialog.showModal();
  else dialog.setAttribute('open', '');

  return close;
}
