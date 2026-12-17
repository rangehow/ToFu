/**
 * Lazy DOM mount for `#settingsModal`.
 *
 * Problem: `#settingsModal` and its server-injected `SETTINGS_PANEL:*`
 * fragments contribute ~1,386 dormant DOM nodes on every cold page load even
 * though the modal stays closed until the user opens Settings.
 * Decision: `index.html` keeps `#settingsModal` in the live DOM (preserving
 * backdrop/Escape listeners and `.classList.contains('open')` checks) while
 * holding its inner subtree inside `<template id="settingsModalTemplate">`.
 * On first open or tab switch, materialize the template fragment once, localize
 * the mounted subtree via `_applyI18n(modal)`, and bind the tab search filter.
 */
import { _applyI18n } from '../../i18n';
import { installSettingsTabFilter } from './tab-filter';

export const SETTINGS_MODAL_ID = 'settingsModal';
export const SETTINGS_MODAL_TEMPLATE_ID = 'settingsModalTemplate';

const initializedModals = new WeakSet<HTMLElement>();

/**
 * Materialize `#settingsModal`'s inert `<template>` subtree if still unmounted,
 * localize it once, and install its one-time tab-filter listener. Idempotent;
 * returns `true` only on the call that actually moved nodes out of the template.
 */
export function ensureSettingsModalMounted(doc: Document = document): boolean {
  const modal = doc.getElementById(SETTINGS_MODAL_ID);
  if (!modal) return false;
  let justMounted = false;
  const template = doc.getElementById(SETTINGS_MODAL_TEMPLATE_ID);
  if (template && 'content' in template && modal.contains(template)) {
    const content = (template as HTMLTemplateElement).content;
    modal.insertBefore(content, template);
    template.remove();
    justMounted = true;
  }
  if (!initializedModals.has(modal)) {
    initializedModals.add(modal);
    if (justMounted) {
      _applyI18n(modal);
    }
    installSettingsTabFilter(doc);
  }
  return justMounted;
}
