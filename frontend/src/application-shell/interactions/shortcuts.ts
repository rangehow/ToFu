/** Global shell shortcuts with user-customizable keybindings and explicit Escape priority. */
import type { LifecycleScope } from '../../lifecycle';
import {
  keybindingMatchesEvent,
  resolveAllKeybindings,
} from '../../core/keybindings';

export interface ShellShortcutPorts {
  toggleSearch(): void;
  closeSearch(): void;
  closeApply(): void;
  closePreview(): void;
  closeSettings(): void;
  closeProject(): void;
  closeBrowserExtension(): void;
  closeDailyReport(): void;
  openCommandPalette?(): void;
  openShortcutsHelp?(): void;
  openDiffReviewDrawer?(): void;
  openFilePicker?(): void;
  openWorkspaceSearch?(): void;
  toggleTerminal?(): void;
  toggleLivePreview?(): void;
  openSettings?(): void;
  toggleSidebar?(): void;
  toggleConversationDock?(): void;
  toggleAttentionCenter?(): void;
  closeMemory?(): void;
  closeUpdate?(): void;
  closeSysPrompt?(): void;
  closeProjectBrain?(): void;
}

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || target.isContentEditable;
}

export function installShellShortcuts(scope: LifecycleScope, document: Document, ports: ShellShortcutPorts): void {
  const priorities: readonly [string, (() => void) | undefined][] = [
    ['applyModal', ports.closeApply],
    ['previewModal', ports.closePreview],
    ['sysPromptModal', ports.closeSysPrompt],
    ['updateModal', ports.closeUpdate],
    ['memoryModal', ports.closeMemory],
    ['projectBrainOverlay', ports.closeProjectBrain],
    ['settingsModal', ports.closeSettings],
    ['projectModal', ports.closeProject],
    ['browserExtensionModal', ports.closeBrowserExtension],
    ['dailyReportModal', ports.closeDailyReport],
  ];
  scope.listen(document, 'keydown', event => {
    const e = event as KeyboardEvent;
    const mod = e.ctrlKey || e.metaKey;
    const openDialog = document.querySelector('dialog[open]');
    // Do not hijack keystrokes while recording a custom keybinding inside shortcuts-help.
    if (openDialog?.hasAttribute('data-recording-shortcut')) return;

    let storage: Storage | null = null;
    try {
      storage = document.defaultView?.localStorage ?? null;
    } catch {
      storage = null;
    }
    const bindings = resolveAllKeybindings(storage);

    if (keybindingMatchesEvent(bindings.commandPalette, e)) {
      e.preventDefault();
      if (ports.openCommandPalette) ports.openCommandPalette();
      else ports.toggleSearch();
      return;
    }
    if (ports.openFilePicker && keybindingMatchesEvent(bindings.filePicker, e)) {
      e.preventDefault();
      ports.openFilePicker();
      return;
    }
    if (ports.openWorkspaceSearch && keybindingMatchesEvent(bindings.workspaceSearch, e)) {
      e.preventDefault();
      ports.openWorkspaceSearch();
      return;
    }
    if (keybindingMatchesEvent(bindings.sidebarSearch, e)) {
      e.preventDefault();
      ports.toggleSearch();
      return;
    }
    if (ports.openDiffReviewDrawer && keybindingMatchesEvent(bindings.diffReview, e)) {
      e.preventDefault();
      ports.openDiffReviewDrawer();
      return;
    }
    if (ports.toggleTerminal && keybindingMatchesEvent(bindings.terminal, e)) {
      e.preventDefault();
      ports.toggleTerminal();
      return;
    }
    if (ports.toggleLivePreview && keybindingMatchesEvent(bindings.livePreview, e)) {
      e.preventDefault();
      ports.toggleLivePreview();
      return;
    }
    if (ports.openSettings && keybindingMatchesEvent(bindings.settings, e)) {
      e.preventDefault();
      ports.openSettings();
      return;
    }
    if (ports.toggleSidebar && keybindingMatchesEvent(bindings.sidebar, e) && !isEditableTarget(e.target)) {
      e.preventDefault();
      ports.toggleSidebar();
      return;
    }
    if (ports.toggleConversationDock && keybindingMatchesEvent(bindings.contextDock, e)) {
      e.preventDefault();
      ports.toggleConversationDock();
      return;
    }
    if (ports.toggleAttentionCenter && keybindingMatchesEvent(bindings.attentionCenter, e)) {
      e.preventDefault();
      ports.toggleAttentionCenter();
      return;
    }
    if (
      ports.openShortcutsHelp
      && (keybindingMatchesEvent(bindings.shortcutsHelp, e)
        || (!mod && !e.altKey && e.key === '?' && !isEditableTarget(e.target) && !openDialog))
    ) {
      e.preventDefault();
      ports.openShortcutsHelp();
      return;
    }
    if (e.key !== 'Escape') return;
    if (openDialog) return;
    const search = document.getElementById('sidebarSearchWrapper');
    if (search && search.style.display !== 'none') { ports.closeSearch(); e.preventDefault(); return; }
    for (const [id, close] of priorities) {
      if (!close) continue;
      if (!document.getElementById(id)?.classList.contains('open')) continue;
      close(); e.preventDefault(); return;
    }
  });
}
