/**
 * Keyboard Shortcuts Reference (`⌘/` or `?`) — lazy declarative `lit-html` surface.
 *
 * Responsibility: zero-startup-cost discoverability for power-user Agent Harness
 * keyboard ergonomics, mounted inside a native `<dialog>` using `ui/lit.ts`.
 */
import './surface.css';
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

export function buildShortcutSections(lang: string): ShortcutSection[] {
  const isZh = lang === 'zh';
  return [
    {
      title: isZh ? '导航与命令' : 'Navigation & Commands',
      items: [
        { label: isZh ? '打开统一命令面板' : 'Open Command Palette', keys: ['⌘', 'K'] },
        { label: isZh ? '全文搜索历史对话' : 'Full-Text Transcript Search', keys: ['⌘', '⇧', 'F'] },
        { label: isZh ? '切换侧边栏显示' : 'Toggle Sidebar', keys: ['⌘', 'B'] },
        { label: isZh ? '切换右侧对话驾驶舱' : 'Toggle Session Context Dock', keys: ['⌘', '\\'] },
        { label: isZh ? '打开设置' : 'Open Settings', keys: ['⌘', ','] },
        { label: isZh ? '查看键盘快捷键' : 'Show Keyboard Shortcuts', keys: ['⌘', '/'] },
      ],
    },
    {
      title: isZh ? '对话与编辑' : 'Conversation & Composer',
      items: [
        { label: isZh ? '发送消息' : 'Send Message', keys: ['Enter'] },
        { label: isZh ? '输入框换行' : 'Insert Newline', keys: ['⇧', 'Enter'] },
        { label: isZh ? '关闭当前弹窗 / 浮层' : 'Close Active Modal / Overlay', keys: ['Esc'] },
        { label: isZh ? '命令面板上下选择' : 'Navigate Palette Results', keys: ['↑', '↓'] },
        { label: isZh ? '命令面板执行当前项' : 'Run Selected Command', keys: ['↵'] },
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
