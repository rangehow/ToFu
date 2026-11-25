/** The owner's standing delegation to the main coordinator (docs/ROUTER.md R9),
 * shown as "Act for me" (代我操作): a compact disclosure the main coordinator's
 * header hosts with the scopes the delegation covers and the last audited use.
 * There is no grant switch (owner decision 2026-11-25): every lead holds the
 * owner's delegation unless the owner explicitly revokes it at the gate. The
 * lifecycle approval gate on the server is the only authority. This module
 * keeps the last read state for presentation, starts no polling or timers,
 * reads once when created and again when the owner opens it. Static labels
 * carry data-i18n keys; the parameterized last-use line repaints on
 * `tofu:language-change`.
 */
import type { RouterOwnerDelegationState } from '../api/router.generated';
import { createDisclosureSummary } from '../ui';
import { t } from '../i18n';

export interface RouterOwnerDelegationPorts {
  /** GET /api/v4/router/owner-delegation: passive. */
  read(signal?: AbortSignal): Promise<RouterOwnerDelegationState>;
}

type Action = RouterOwnerDelegationState['actions'][number];
// Placeholder-free labels only: the runtime re-applies data-i18n keys without parameters.
type StaticKey = 'routerDelegation.summaryOff' | 'routerDelegation.summaryOn' | 'routerDelegation.hint'
  | 'routerDelegation.switch' | 'routerDelegation.noUse';

/** Current text now; the i18n runtime re-applies the key on ready() and on switches. */
function localized<E extends HTMLElement>(element: E, key: StaticKey): E {
  element.dataset.i18n = key;
  element.textContent = t(key);
  return element;
}

const failure = (error: unknown) => (error instanceof Error ? error.message : String(error));

export function createRouterOwnerDelegation(ports: RouterOwnerDelegationPorts) {
  let alive = true;
  let state: RouterOwnerDelegationState | null = null;
  let reading: AbortController | null = null;
  let readError: string | null = null;

  const settings = document.createElement('details');
  settings.className = 'router-owner-delegation';
  const summary = createDisclosureSummary(document);
  const body = document.createElement('div');
  body.className = 'router-owner-delegation-body';
  const hint = localized(document.createElement('p'), 'routerDelegation.hint');
  const coverage = document.createElement('p');
  coverage.className = 'router-owner-delegation-scopes';
  coverage.hidden = true;
  const lastUse = document.createElement('p');
  lastUse.className = 'router-owner-delegation-last';
  const actionDetail = document.createElement('p');
  actionDetail.className = 'router-owner-delegation-detail';
  actionDetail.hidden = true;
  const error = document.createElement('p');
  error.className = 'router-owner-delegation-error';
  error.setAttribute('role', 'alert');
  error.hidden = true;
  body.append(hint, coverage, lastUse, actionDetail, error);
  settings.append(summary, body);

  function renderCoverage() {
    if (!alive) return;
    const grant = state?.grant;
    coverage.hidden = !grant;
    if (!grant) {
      coverage.textContent = '';
      return;
    }
    const scopes = grant.scopes.map((scope) => t(`routerDelegation.op.${scope}`)).join(', ');
    coverage.textContent = t('routerDelegation.coversFull', { scopes });
  }

  function renderLastUse() {
    if (!alive) return;
    const action: Action | undefined = state?.actions[0];
    const detail = action?.detail || action?.code || '';
    actionDetail.textContent = detail;
    actionDetail.hidden = !detail;
    lastUse.hidden = !state;
    if (!state) {
      delete lastUse.dataset.i18n;
      lastUse.textContent = '';
      lastUse.removeAttribute('title');
      return;
    }
    if (!action) {
      localized(lastUse, 'routerDelegation.noUse');
      lastUse.removeAttribute('title');
      return;
    }
    delete lastUse.dataset.i18n;
    lastUse.textContent = t('routerDelegation.lastUse', {
      time: new Date(action.requestedAt * 1000).toLocaleString(),
      operation: t(`routerDelegation.op.${action.scope}`),
      status: t(`routerDelegation.status.${action.status}`),
      reason: action.reason,
    });
    if (detail) lastUse.title = detail; else lastUse.removeAttribute('title');
  }

  function adopt(next: RouterOwnerDelegationState) {
    if (!alive) return;
    state = next;
    reading = null;
    readError = null;
    error.hidden = true;
    repaint();
  }

  function repaint() {
    if (!alive) return;
    if (state) {
      localized(summary, state.active ? 'routerDelegation.summaryOn' : 'routerDelegation.summaryOff');
    } else {
      delete summary.dataset.i18n;
      summary.textContent = `${t('routerDelegation.switch')} · ${t(reading ? 'common.loading' : 'rich.unknown')}`;
    }
    if (readError !== null) {
      error.textContent = `${t('context.loadFailed')}: ${readError}`;
      error.hidden = false;
    }
    renderCoverage();
    renderLastUse();
  }

  function read() {
    reading?.abort();
    const current = reading = new AbortController();
    state = null;
    readError = null;
    error.hidden = true;
    repaint();
    ports.read(current.signal).then((next) => {
      if (alive && reading === current) adopt(next);
    }, (reason) => {
      if (!alive || reading !== current) return;
      reading = null;
      readError = failure(reason);
      repaint();
    });
  }

  // Opening it shows the latest audited use without polling.
  settings.addEventListener('toggle', () => { if (settings.open) read(); });
  window.addEventListener('tofu:language-change', repaint);
  repaint();
  read();

  return {
    /** The disclosure the main coordinator's header hosts. */
    settings,
    destroy() {
      alive = false;
      reading?.abort();
      window.removeEventListener('tofu:language-change', repaint);
      settings.remove();
    },
  };
}
