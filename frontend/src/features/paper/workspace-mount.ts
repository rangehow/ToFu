/**
 * Lazy DOM mount for `#paperModeContainer`.
 *
 * Problem: Shipping the 33 KB Paper split-view markup inside `GET /` added
 * ~33 KB of dormant HTML to every cold boot even when the user never opened
 * Paper mode.
 * Decision: `paper_workspace.html` keeps only the empty `#paperModeContainer`
 * wrapper in `index.html`, while this module (bundled exclusively in the lazy
 * `paper` chunk) hydrates its inner markup once on first Paper entry and
 * localizes it via `_applyI18n`.
 */
import { ensureTemplateMounted } from '../../application-shell/template-mount';
import { _applyI18n } from '../../i18n';
import paperWorkspaceMarkup from './workspace-template.html?raw';

export const PAPER_WORKSPACE_CONTAINER_ID = 'paperModeContainer';

export function ensurePaperWorkspaceMounted(doc: Document = document): boolean {
  const container = doc.getElementById(PAPER_WORKSPACE_CONTAINER_ID);
  if (!container) return false;
  if (ensureTemplateMounted(PAPER_WORKSPACE_CONTAINER_ID, `${PAPER_WORKSPACE_CONTAINER_ID}Template`, doc)) {
    return true;
  }
  if (container.childElementCount > 0 || container.querySelector('#paperPdfViewer')) {
    return false;
  }
  const parser = doc.createElement('template');
  parser.innerHTML = paperWorkspaceMarkup;
  container.appendChild(parser.content);
  _applyI18n(container);
  return true;
}
