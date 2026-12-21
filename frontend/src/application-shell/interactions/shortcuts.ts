/** Global shell shortcuts with explicit Escape priority; no eager feature loading. */
import type { LifecycleScope } from '../../lifecycle';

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
    const key = e.key.toLowerCase();
    if (mod && !e.shiftKey && key === 'k') {
      e.preventDefault();
      if (ports.openCommandPalette) ports.openCommandPalette();
      else ports.toggleSearch();
      return;
    }
    if (mod && e.shiftKey && key === 'f') {
      e.preventDefault();
      ports.toggleSearch();
      return;
    }
    if (mod && e.shiftKey && key === 'd' && ports.openDiffReviewDrawer) {
      e.preventDefault();
      ports.openDiffReviewDrawer();
      return;
    }
    if (mod && !e.shiftKey && e.key === ',' && ports.openSettings) {
      e.preventDefault();
      ports.openSettings();
      return;
    }
    if (mod && !e.shiftKey && key === 'b' && ports.toggleSidebar && !isEditableTarget(e.target)) {
      e.preventDefault();
      ports.toggleSidebar();
      return;
    }
    if (mod && !e.shiftKey && !e.altKey && (e.key === '\\' || e.code === 'Backslash') && ports.toggleConversationDock) {
      e.preventDefault();
      ports.toggleConversationDock();
      return;
    }
    if (mod && !e.shiftKey && !e.altKey && key === 'i' && ports.toggleAttentionCenter) {
      e.preventDefault();
      ports.toggleAttentionCenter();
      return;
    }
    if (
      ports.openShortcutsHelp
      && ((mod && !e.shiftKey && e.key === '/')
        || (!mod && !e.altKey && e.key === '?' && !isEditableTarget(e.target) && !document.querySelector('dialog[open]')))
    ) {
      e.preventDefault();
      ports.openShortcutsHelp();
      return;
    }
    if (e.key !== 'Escape') return;
    // Every native <dialog> is shown modally, in the top layer above these
    // overlays; Escape is its platform close request. Handling it here would
    // close the overlay underneath and cancel that request, stranding the dialog.
    if (document.querySelector('dialog[open]')) return;
    const search = document.getElementById('sidebarSearchWrapper');
    if (search && search.style.display !== 'none') { ports.closeSearch(); e.preventDefault(); return; }
    for (const [id, close] of priorities) {
      if (!close) continue;
      if (!document.getElementById(id)?.classList.contains('open')) continue;
      close(); e.preventDefault(); return;
    }
  });
}
