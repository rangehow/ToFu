/** Local Knowledge Settings tab lifecycle. Corpus state stays in the
 * demand-loaded knowledge presenter; this owner only coordinates visibility. */
import '../../styles/application/21-local-knowledge.css';
import {featureRegistry} from '../../feature-registry';
import {currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';
import {t} from '../../i18n';
import {goToWorkspace} from '../../application-shell/page-host';
import type {FeatureCallable} from '../../runtime-bridge';

let generation = 0;
let loaded = false;
let preloading = false;

export function preloadKnowledgeSettingsTab(): void {
  if (loaded || preloading) return;
  preloading = true;
  void import('../../runtime/knowledge-presenters.generated.js').then(
    () => { loaded = true; },
    () => { preloading = false; },
  );
}

function active(session: SettingsReadSession | null): boolean {
  return !!session?.isCurrent()
    && document.getElementById('settingsTab_knowledge')?.classList.contains('active') === true;
}

function close(): void {
  if (!loaded) return;
  const closeKnowledge = featureRegistry.closeKnowledgeBase as FeatureCallable | undefined;
  if (typeof closeKnowledge === 'function') closeKnowledge();
}

export function deactivateKnowledgeSettingsTab(tabId: string): void {
  if (tabId === 'knowledge') return;
  generation++;
  close();
}

export function openKnowledgeSettings(): void {
  const modal = document.getElementById('settingsModal');
  if (modal?.classList.contains('open')) {
    const closeSettings = featureRegistry.closeSettings as FeatureCallable | undefined;
    if (typeof closeSettings === 'function') closeSettings();
  }
  goToWorkspace('knowledge');
}

export async function populateKnowledgeSettingsTab(): Promise<void> {
  const session = currentSettingsReadSession();
  const request = ++generation;
  try {
    await import('../../runtime/knowledge-presenters.generated.js');
    loaded = true;
    if (request !== generation || !active(session)) { close(); return; }
    const openKnowledge = featureRegistry.openKnowledgeBase as FeatureCallable | undefined;
    if (typeof openKnowledge === 'function') openKnowledge();
  } catch (error) {
    if (request !== generation || !active(session)) return;
    const root = document.getElementById('knowledgeDocs');
    root?.replaceChildren();
    const message = document.createElement('p');
    message.className = 'settings-field-hint';
    message.textContent = error instanceof Error ? error.message : String(error);
    root?.append(message);
    (featureRegistry.showToast as FeatureCallable | undefined)?.(t('feature.loadFailed'), 'error');
  }
}

export function destroyKnowledgeSettingsTab(): void {
  generation++;
  close();
}

featureRegistry._deactivateKnowledgeSettingsTab = deactivateKnowledgeSettingsTab;
featureRegistry._populateKnowledgeTab = populateKnowledgeSettingsTab;
featureRegistry._destroyKnowledgeTab = destroyKnowledgeSettingsTab;
featureRegistry._preloadKnowledgeTab = preloadKnowledgeSettingsTab;
