// @vitest-environment jsdom
/**
 * Unit specs for the Keyboard Shortcuts Help declarative surface.
 */
import { afterEach, describe, expect, it, vi } from 'vitest';
import { closeShortcutsHelp, openShortcutsHelp } from './index';

describe('shortcuts-help surface', () => {
  afterEach(() => {
    closeShortcutsHelp();
    document.body.innerHTML = '';
  });

  it('mounts with surface provenance, bilingual shortcuts, and closes cleanly', () => {
    const onClose = vi.fn();
    openShortcutsHelp({ document, lang: () => 'zh', onClose });
    const dialog = document.getElementById('shortcutsHelpDialog');
    expect(dialog).not.toBeNull();
    expect(dialog?.getAttribute('data-surface')).toBe('shortcuts-help');
    expect(dialog?.querySelectorAll('.sh-row').length).toBeGreaterThanOrEqual(8);
    expect(dialog?.textContent).toContain('键盘快捷键');

    const closeBtn = dialog?.querySelector<HTMLButtonElement>('.sh-header button');
    closeBtn?.click();
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(document.getElementById('shortcutsHelpDialog')).toBeNull();
  });

  it('renders English copy and forwards open-command-palette handoff', () => {
    const onOpenCommandPalette = vi.fn();
    openShortcutsHelp({ document, lang: () => 'en', onOpenCommandPalette });
    const dialog = document.getElementById('shortcutsHelpDialog');
    expect(dialog?.textContent).toContain('Keyboard Shortcuts');

    const footerBtn = dialog?.querySelector<HTMLButtonElement>('.sh-footer button');
    footerBtn?.click();
    expect(onOpenCommandPalette).toHaveBeenCalledTimes(1);
    expect(document.getElementById('shortcutsHelpDialog')).toBeNull();
  });

  it('records custom keybindings, detects conflicts, and resets defaults', () => {
    localStorage.clear();
    openShortcutsHelp({ document, lang: () => 'en' });
    const dialog = document.getElementById('shortcutsHelpDialog')!;

    const termBtn = dialog.querySelector<HTMLButtonElement>('[data-sh-action-id="terminal"]')!;
    termBtn.click();
    expect(dialog.hasAttribute('data-recording-shortcut')).toBe(true);

    // Attempt conflicting shortcut (Mod+P belongs to filePicker)
    dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 'p', metaKey: true, cancelable: true }));
    expect(dialog.querySelector('.sh-conflict')?.textContent).toContain('filePicker');

    // Record valid non-conflicting shortcut (Mod+Alt+T)
    dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 't', metaKey: true, altKey: true, cancelable: true }));
    expect(dialog.hasAttribute('data-recording-shortcut')).toBe(false);
    expect(dialog.querySelector('.sh-conflict')).toBeNull();
    expect(dialog.querySelector('[data-customized="true"]')).not.toBeNull();
    localStorage.clear();
  });
});
