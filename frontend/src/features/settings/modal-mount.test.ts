// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import indexShell from '../../../../index.html?raw';
import knowledgePanel from '../../../../static/settings_panels/knowledge.html?raw';
import { collectDefaultCommands } from '../../surfaces/command-palette';
import { ensureSettingsModalMounted, SETTINGS_MODAL_ID, SETTINGS_MODAL_TEMPLATE_ID } from './modal-mount';

function renderShell(html: string): void {
  document.body.innerHTML = html;
}

afterEach(() => {
  document.body.innerHTML = '';
  vi.restoreAllMocks();
});

describe('ensureSettingsModalMounted', () => {
  it('keeps #settingsModal inner markup inert until first mount and splices lazy panels idempotently', () => {
    const assembled = indexShell
      .replace('<!-- SETTINGS_PANEL:knowledge -->', knowledgePanel);
    renderShell(assembled);

    const modal = document.getElementById(SETTINGS_MODAL_ID);
    expect(modal).not.toBeNull();
    // Only the <template> placeholder sits inside #settingsModal before first open.
    expect(modal!.querySelectorAll('*').length).toBe(1);
    expect(modal!.children[0]?.id).toBe(SETTINGS_MODAL_TEMPLATE_ID);
    expect(document.getElementById('settingsTabSearch')).toBeNull();
    expect(document.getElementById('settingLanguage')).toBeNull();
    expect(document.getElementById('settingsTab_general')).toBeNull();

    const totalBefore = document.querySelectorAll('*').length;
    expect(ensureSettingsModalMounted(document)).toBe(true);
    const totalAfter = document.querySelectorAll('*').length;

    expect(document.getElementById(SETTINGS_MODAL_TEMPLATE_ID)).toBeNull();
    expect(document.getElementById('settingsTabSearch')).not.toBeNull();
    expect(document.getElementById('settingLanguage')).not.toBeNull();
    expect(document.getElementById('settingsTab_general')).not.toBeNull();
    expect(document.getElementById('settingsTab_oauth')).not.toBeNull();
    expect(document.getElementById('settingsTab_database')).not.toBeNull();
    expect(document.getElementById('settingsTab_advanced')).not.toBeNull();
    expect(modal!.querySelectorAll('template[data-settings-panel]').length).toBe(0);
    expect(modal!.querySelectorAll('*').length).toBeGreaterThan(100);
    expect(totalAfter - totalBefore).toBeGreaterThan(100);

    // Language selector options are populated by _applyI18n(modal) on mount.
    const langSelect = document.getElementById('settingLanguage') as HTMLSelectElement;
    expect(langSelect.options.length).toBeGreaterThan(1);

    // Tab filter listener is active once mounted.
    const search = document.getElementById('settingsTabSearch') as HTMLInputElement;
    search.value = 'messaging';
    search.dispatchEvent(new Event('input', { bubbles: true }));
    const generalBtn = modal!.querySelector<HTMLButtonElement>('.settings-tab[data-tab="general"]');
    const messagingBtn = modal!.querySelector<HTMLButtonElement>('.settings-tab[data-tab="messaging"]');
    expect(generalBtn?.hidden).toBe(true);
    expect(messagingBtn?.hidden).toBe(false);

    // Subsequent calls are pure no-ops.
    const countAfterFirst = modal!.querySelectorAll('*').length;
    expect(ensureSettingsModalMounted(document)).toBe(false);
    expect(modal!.querySelectorAll('*').length).toBe(countAfterFirst);
  });

  it('supports pre-mounted fixtures without a template and binds the tab filter once', () => {
    renderShell(`
      <div id="settingsModal">
        <nav class="settings-tabs">
          <input id="settingsTabSearch" type="search" />
          <button class="settings-tab" data-tab="general">General</button>
          <button class="settings-tab" data-tab="system">System</button>
        </nav>
      </div>
    `);
    expect(ensureSettingsModalMounted(document)).toBe(false);
    const search = document.getElementById('settingsTabSearch') as HTMLInputElement;
    search.value = 'database';
    search.dispatchEvent(new Event('input', { bubbles: true }));
    expect(document.querySelector<HTMLButtonElement>('[data-tab="general"]')?.hidden).toBe(true);
    expect(document.querySelector<HTMLButtonElement>('[data-tab="system"]')?.hidden).toBe(false);
  });

  it('preserves #knowledgeModal when lifted from the template before mount and restored after mount', () => {
    const assembled = indexShell.replace('<!-- SETTINGS_PANEL:knowledge -->', knowledgePanel);
    renderShell(`${assembled}<div id="knowledgePageContainer"></div>`);

    expect(document.getElementById('knowledgeModal')).toBeNull();
    const template = document.getElementById(SETTINGS_MODAL_TEMPLATE_ID) as HTMLTemplateElement;
    const kbModal = template.content.getElementById('knowledgeModal');
    expect(kbModal).not.toBeNull();
    const originalParent = kbModal!.parentElement;
    const originalNextSibling = kbModal!.nextSibling;

    const host = document.getElementById('knowledgePageContainer')!;
    host.replaceChildren(kbModal!);
    expect(document.getElementById('knowledgeModal')).toBe(kbModal);

    // Mounting #settingsModal while #knowledgeModal is hosted leaves it in place.
    expect(ensureSettingsModalMounted(document)).toBe(true);
    expect(kbModal!.parentElement).toBe(host);
    expect(originalParent!.isConnected).toBe(true);

    // Restoring returns #knowledgeModal into the now-live #settingsTab_knowledge panel.
    originalParent!.insertBefore(kbModal!, originalNextSibling);
    expect(document.getElementById('settingsTab_knowledge')!.contains(kbModal)).toBe(true);
  });

  it('lets command palette discover settings tabs before #settingsModal mounts', () => {
    renderShell(indexShell);
    const entries = collectDefaultCommands(document, 'zh', () => {});
    const settingsEntries = entries.filter((entry) => entry.group === 'settings');
    expect(settingsEntries.some((entry) => entry.id === 'settings-general')).toBe(true);
    expect(settingsEntries.some((entry) => entry.id === 'settings-models-hub')).toBe(true);
    // Reading tabs must leave #settingsModal unmounted.
    expect(document.getElementById(SETTINGS_MODAL_TEMPLATE_ID)).not.toBeNull();
    expect(document.getElementById('settingsTabSearch')).toBeNull();
  });
});
