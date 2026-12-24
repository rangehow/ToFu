/**
 * Shared lazy DOM mount for hidden application-shell containers whose inner
 * markup stays inside a `<template id="<id>Template">` child until first open
 * (mirroring `features/settings/modal-mount.ts`).
 *
 * Problem: dormant overlays, drawers, the mobile options sheet, and the paper
 * workspace add ~700 static live elements to the cold initial parse even while
 * hidden.
 * Decision: keep each outer wrapper element in the live DOM (preserving
 * backdrop `data-tofu-action` handlers, Escape-key `.open` / `hidden` checks,
 * and `style.display` toggles) and hold its inner subtree in an inert
 * `<template>`. On first open, move the fragment into the wrapper once and
 * localize it via `_applyI18n`.
 *
 * Entry point: ensureTemplateMounted.
 */
import { _applyI18n } from '../i18n';

/**
 * Materialize `#<containerId>`'s inert `<template id="<templateId>">` child if
 * still unmounted and localize the newly mounted subtree once. Idempotent;
 * returns `true` only on the call that actually moved nodes out of the template.
 */
export function ensureTemplateMounted(
  containerId: string,
  templateId = `${containerId}Template`,
  doc: Document = document,
): boolean {
  const container = doc.getElementById(containerId);
  if (!container) return false;
  const template = doc.getElementById(templateId);
  if (!template || !('content' in template) || !container.contains(template)) {
    return false;
  }
  container.insertBefore((template as HTMLTemplateElement).content, template);
  template.remove();
  _applyI18n(container);
  return true;
}
