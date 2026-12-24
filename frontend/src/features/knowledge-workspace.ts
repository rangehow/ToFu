import '../styles/application/21-local-knowledge.css';
/**
 * Lazy top-level Knowledge Studio workspace (`#/knowledge`).
 *
 * Problem: Knowledge Studio previously lived inside the 20-tab Settings modal,
 * squeezed into a single column and disconnected from primary workspace navigation.
 * Decision: elevate Knowledge Studio to a first-class workspace (`#/knowledge`)
 * mounted inside `#knowledgePageContainer`, reusing the existing server-injected
 * `#knowledgeModal` workbench DOM and demand-loaded `knowledge-presenters.generated.js`
 * owner so zero corpus logic or markup is duplicated.
 *
 * Entry point: _mountKnowledgePage (invoked by application.ts workspace loader).
 * Dependencies: page-host mount lifetime, feature-registry, knowledge-presenters.
 */
import { _applyI18n, t } from '../i18n';
import { featureRegistry } from '../feature-registry';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import {
  goToWorkspace,
  hasMountedWorkspace,
  mountWorkspacePage,
  showWorkspace,
} from '../application-shell/page-host';

let presenterLoaded = false;

function ensureBackButton(workbench: HTMLElement): HTMLButtonElement {
  const existing = workbench.querySelector<HTMLButtonElement>('[data-kb-back-chat]');
  if (existing) {
    const label = existing.querySelector<HTMLElement>('[data-kb-back-label]');
    if (label) label.textContent = t('knowledge.backToChat');
    return existing;
  }
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'kb-back-btn';
  btn.dataset.kbBackChat = 'true';
  btn.innerHTML =
    '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="19" y1="12" x2="5" y2="12"/><polyline points="12 19 5 12 12 5"/></svg>'
    + `<span data-kb-back-label>${t('knowledge.backToChat')}</span>`;
  btn.addEventListener('click', () => goToWorkspace('chat'));
  const header = workbench.querySelector('.kb-header');
  if (header) header.prepend(btn);
  return btn;
}

export async function _mountKnowledgePage(): Promise<void> {
  if (hasMountedWorkspace('knowledge')) {
    showWorkspace('knowledge');
    return;
  }
  const legacy = featureRegistry as unknown as Record<string, unknown>;
  if (legacy.paperMode && typeof legacy.exitPaperMode === 'function') {
    (legacy.exitPaperMode as () => void)();
  }
  if (legacy.imageGenMode && typeof legacy.exitImageGenMode === 'function') {
    (legacy.exitImageGenMode as () => void)();
  }
  const settingsModal = document.getElementById('settingsModal');
  if (settingsModal?.classList.contains('open') && typeof legacy.closeSettings === 'function') {
    (legacy.closeSettings as () => void)();
  }

  showWorkspace('knowledge');
  const root = document.getElementById('knowledgePageContainer');
  if (!root) throw new Error('Knowledge page container is missing');

  let modal = document.getElementById('knowledgeModal');
  let mountedFromTemplate = false;
  if (!modal) {
    const template = document.getElementById('settingsModalTemplate');
    if (template && 'content' in template) {
      modal = (template as HTMLTemplateElement).content.getElementById('knowledgeModal');
      mountedFromTemplate = Boolean(modal);
    }
  }
  const originalParent = modal?.parentElement ?? null;
  const originalNextSibling = modal?.nextSibling ?? null;
  let disposed = false;

  if (modal && modal.parentElement !== root) {
    root.replaceChildren(modal);
    if (mountedFromTemplate) _applyI18n(modal);
  }
  const workbench = root.querySelector<HTMLElement>('.kb-workbench');
  if (workbench) ensureBackButton(workbench);

  const onLanguageChange = () => {
    if (disposed || !workbench) return;
    ensureBackButton(workbench);
  };
  window.addEventListener('tofu:language-change', onLanguageChange);

  mountWorkspacePage(() => {
    disposed = true;
    window.removeEventListener('tofu:language-change', onLanguageChange);
    if (presenterLoaded) {
      const closeKnowledge = featureRegistry.closeKnowledgeBase as FeatureCallable | undefined;
      if (typeof closeKnowledge === 'function') closeKnowledge();
    }
    if (modal && originalParent && modal.parentElement === root) {
      originalParent.insertBefore(modal, originalNextSibling);
    }
  }, () => { /* single-route workspace */ });

  try {
    await import('../runtime/knowledge-presenters.generated.js');
    presenterLoaded = true;
    if (disposed) {
      const closeKnowledge = featureRegistry.closeKnowledgeBase as FeatureCallable | undefined;
      if (typeof closeKnowledge === 'function') closeKnowledge();
      return;
    }
    const openKnowledge = featureRegistry.openKnowledgeBase as FeatureCallable | undefined;
    if (typeof openKnowledge === 'function') openKnowledge();
  } catch (error) {
    if (disposed) return;
    const docsRoot = document.getElementById('knowledgeDocs');
    docsRoot?.replaceChildren();
    const message = document.createElement('p');
    message.className = 'settings-field-hint';
    message.textContent = error instanceof Error ? error.message : String(error);
    docsRoot?.append(message);
    (featureRegistry.showToast as FeatureCallable | undefined)?.(t('feature.loadFailed'), 'error');
  }
}

(featureRegistry as unknown as Record<string, unknown>)._mountKnowledgePage = _mountKnowledgePage;

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('knowledge', name, args, stub);
}
