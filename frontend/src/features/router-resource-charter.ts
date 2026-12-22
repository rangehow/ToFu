/** Compact Resource Strategy / Charter control for Global Router and Project Coordinators.
 *
 * Sits cleanly beside `createRouterWorkerModel` so owners can govern each Lead's
 * free-first / balanced / quality-first / local-private supply routing and automatic
 * free-resource failover directly from the Coordinator surface without leaving to Settings.
 */
import { request as transportRequest } from '../api/transport';
import type { ResourceCharter, ResourceCharterPatchPayload, ResourceStrategy } from './devices/hub-model';
import { createField, setFieldError } from '../ui';
import { t } from '../i18n';

export interface RouterResourceCharterPorts {
  read(path: string, signal: AbortSignal): Promise<{ charter: ResourceCharter; inherited_from_global: boolean }>;
  write(payload: ResourceCharterPatchPayload): Promise<{ charter: ResourceCharter; inherited_from_global: boolean }>;
}

export function defaultRouterResourceCharterPorts(): RouterResourceCharterPorts {
  return {
    read: (projectPath, signal) => transportRequest<{ charter: ResourceCharter; inherited_from_global: boolean }>(
      '/api/v4/resources/charter',
      { method: 'GET', signal, query: projectPath ? { path: projectPath } : undefined, onError: 'throw' },
    ),
    write: payload => transportRequest<{ charter: ResourceCharter; inherited_from_global: boolean }>(
      '/api/v4/resources/charter',
      { method: 'PUT', json: payload, onError: 'throw' },
    ),
  };
}

const STRATEGIES: readonly ResourceStrategy[] = ['free_first', 'balanced', 'quality_first', 'local_private'];

function labelFor(strategy: ResourceStrategy): string {
  switch (strategy) {
    case 'free_first': return t('devicesPage.hub.strategy.freeFirst');
    case 'balanced': return t('devicesPage.hub.strategy.balanced');
    case 'quality_first': return t('devicesPage.hub.strategy.qualityFirst');
    case 'local_private': return t('devicesPage.hub.strategy.localPrivate');
    default: return String(strategy ?? '');
  }
}

export type RouterResourceCharterControl = ReturnType<typeof createRouterResourceCharter>;

export function createRouterResourceCharter(
  path: string,
  ports: RouterResourceCharterPorts = defaultRouterResourceCharterPorts(),
) {
  let alive = true;
  let writing = false;
  let current: ResourceStrategy | null = null;
  let writeError = '';
  let reading: AbortController | null = null;

  const el = document.createElement('div');
  el.className = 'router-resource-charter';
  const field = createField({ label: t('devicesPage.hub.strategyLabel'), choices: [], size: 'sm' });
  const labelEl = field.el.querySelector('label');
  labelEl?.setAttribute('data-i18n', 'devicesPage.hub.strategyLabel');
  const select = field.control as HTMLSelectElement;
  select.dataset.coordinationFocus = 'router-resource-charter';
  for (const node of [field.el, select]) {
    node.dataset.i18nTitle = 'devicesPage.hub.waterfallDesc';
    node.title = t('devicesPage.hub.waterfallDesc');
  }
  el.append(field.el);

  function renderOptions() {
    if (!alive) return;
    if (labelEl) labelEl.textContent = t('devicesPage.hub.strategyLabel');
    for (const node of [field.el, select]) node.title = t('devicesPage.hub.waterfallDesc');
    const opts = STRATEGIES.map(strat => {
      const opt = document.createElement('option');
      opt.value = strat;
      opt.textContent = labelFor(strat);
      return opt;
    });
    if (current === null) {
      const loading = document.createElement('option');
      loading.value = '';
      loading.textContent = t('common.loading');
      select.replaceChildren(loading, ...opts);
      select.value = '';
    } else {
      select.replaceChildren(...opts);
      select.value = current;
    }
  }

  function render() {
    if (!alive) return;
    renderOptions();
    setFieldError(field, writeError || null);
    select.disabled = writing || current === null;
    if (writing) el.setAttribute('aria-busy', 'true');
    else el.removeAttribute('aria-busy');
  }

  function load() {
    if (!alive || reading) return;
    const ctrl = new AbortController();
    reading = ctrl;
    render();
    let req: Promise<{ charter: ResourceCharter; inherited_from_global: boolean }>;
    try {
      req = ports.read(path, ctrl.signal);
    } catch (error) {
      req = Promise.reject(error);
    }
    req.then(res => {
      if (!alive || reading !== ctrl) return;
      current = res?.charter?.strategy ?? 'free_first';
    }, () => {
      if (!alive || reading !== ctrl) return;
      // Gracefully keep hidden if older server doesn't serve charter yet.
      el.hidden = true;
    }).finally(() => {
      if (reading === ctrl) reading = null;
      render();
    });
  }

  select.addEventListener('change', async () => {
    const next = select.value as ResourceStrategy;
    if (!alive || writing || !STRATEGIES.includes(next)) return;
    writing = true;
    writeError = '';
    render();
    try {
      const res = await ports.write({ path: path || undefined, strategy: next });
      if (alive) current = res.charter.strategy;
    } catch (err) {
      if (alive) writeError = err instanceof Error ? err.message : String(err);
    } finally {
      writing = false;
      render();
    }
  });

  const onLang = () => render();
  window.addEventListener('tofu:language-change', onLang);
  load();

  return {
    el,
    path,
    destroy() {
      alive = false;
      reading?.abort();
      reading = null;
      window.removeEventListener('tofu:language-change', onLang);
      el.remove();
    },
  };
}
