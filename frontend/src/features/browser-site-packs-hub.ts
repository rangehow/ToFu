/** Authenticated Browser live status & Curated Site Pack quick-entry popover.
 *
 * Surfaces ToFu's Authenticated Browser capability directly in the topbar:
 * live Chrome extension online/offline state, 1-click install/domain access,
 * and curated Site Pack quick entries so users immediately see that ToFu reads
 * logged-in web pages and captures structured evidence.
 */
import { request as transportRequest, type RequestOptions } from '../api/transport';
import { goToWorkspace } from '../application-shell/page-host';
import { attachPendingComposerIntent } from '../conversation/application/turn-intent';
import { t } from '../i18n';
import { iconHtml } from '../icons';
import { createButton, createSpinner } from '../ui';
import type { DevicesStore } from './devices/live';
import { getDevicesStore } from './devices/shell';

export interface SitePackSummary {
  id: string;
  name: string;
  version?: number;
  domains: string[];
  layer?: string;
  writable?: boolean;
  auth_projected?: boolean;
  routing_hint?: string;
  operations?: Array<{ name?: string; description?: string; access?: string }>;
}

export interface BrowserSitePacksHubPorts {
  store?: DevicesStore;
  request?: <T = unknown>(path: string, options?: RequestOptions) => Promise<T>;
  openExtensionModal?: () => void;
  openDomainAccess?: () => void;
  openSitePacksSettings?: () => void;
  prefillPrompt?: (prompt: string) => void;
  doc?: Document;
}

/** Curated priority order: surface high-signal logged-in sites first while still
 * displaying every installed core/bundle/user Site Pack with zero truncation cap. */
const CURATED_PRIORITY = [
  'xiaohongshu',
  'douyin',
  'github',
  'zhihu',
  'bilibili',
  'x',
  'twitter',
  'reddit',
  'notion',
  'arxiv',
  'wechat',
];

export function sortCuratedSitePacks(packs: readonly SitePackSummary[]): SitePackSummary[] {
  const rank = (id: string) => {
    const idx = CURATED_PRIORITY.indexOf(id.toLowerCase());
    return idx === -1 ? CURATED_PRIORITY.length : idx;
  };
  return [...packs].sort((a, b) => {
    const ra = rank(a.id);
    const rb = rank(b.id);
    if (ra !== rb) return ra - rb;
    if (Boolean(b.auth_projected) !== Boolean(a.auth_projected)) {
      return Number(Boolean(b.auth_projected)) - Number(Boolean(a.auth_projected));
    }
    return a.name.localeCompare(b.name);
  });
}

export function buildSitePackEvidencePrompt(pack: SitePackSummary): string {
  const name = pack.name || pack.id;
  const domains = pack.domains.length ? pack.domains.join(', ') : pack.id;
  const translated = t('browserHub.quickPrompt', { name, domains });
  if (!translated || translated === 'browserHub.quickPrompt') {
    return `Use the authenticated browser with Site Pack "${name}" (${domains}) to read the live logged-in page and capture a structured evidence summary with citations: `;
  }
  return translated;
}

let activeClose: (() => void) | null = null;

export function closeBrowserSitePacksHub(): void {
  activeClose?.();
  activeClose = null;
}

export function toggleBrowserSitePacksHub(
  trigger: HTMLElement | null,
  ports: BrowserSitePacksHubPorts = {},
): () => void {
  if (activeClose) {
    closeBrowserSitePacksHub();
    return () => {};
  }
  const doc = ports.doc ?? document;
  const store = ports.store ?? getDevicesStore();
  const req = ports.request ?? transportRequest;

  const popover = doc.createElement('div');
  popover.id = 'browserSitePacksPopover';
  popover.className = 'browser-hub-popover';
  popover.setAttribute('role', 'dialog');
  popover.setAttribute('aria-label', t('browserHub.panelTitle'));

  let packs: SitePackSummary[] = [];
  let loading = true;
  let closed = false;
  const controller = new AbortController();

  const invokeRuntime = (name: string, ...args: unknown[]) => {
    const fn = (window as unknown as {
      TofuModules?: { resolveAction?: (n: string) => ((...a: unknown[]) => void) | undefined };
    }).TofuModules?.resolveAction?.(name);
    fn?.(...args);
  };

  async function loadPacks(): Promise<void> {
    loading = true;
    render();
    try {
      const res = await req<{ packs?: SitePackSummary[] }>('/api/v4/site-packs', {
        method: 'GET',
        signal: controller.signal,
        onError: 'throw',
      });
      if (controller.signal.aborted) return;
      packs = sortCuratedSitePacks(Array.isArray(res?.packs) ? res.packs : []);
    } catch {
      if (controller.signal.aborted) return;
      packs = [];
    } finally {
      loading = false;
      if (!closed && !controller.signal.aborted) render();
    }
  }

  function render(): void {
    if (closed) return;
    popover.replaceChildren();

    const snap = store.snapshot();
    const browsers = snap.sources?.browsers?.state === 'ok' ? snap.sources.browsers.value : [];
    const connected = browsers.length > 0;

    const head = doc.createElement('div');
    head.className = 'browser-hub-popover__head';
    const title = doc.createElement('strong');
    title.textContent = t('browserHub.panelTitle');
    const closeBtn = doc.createElement('button');
    closeBtn.type = 'button';
    closeBtn.className = 'browser-hub-popover__close';
    closeBtn.setAttribute('aria-label', t('common.close'));
    closeBtn.title = t('common.close');
    const closeIcon = doc.createElement('span');
    closeIcon.setAttribute('aria-hidden', 'true');
    closeIcon.innerHTML = iconHtml('x', 15, 'display:block;vertical-align:0');
    closeBtn.append(closeIcon);
    closeBtn.addEventListener('click', dispose);
    head.append(title, closeBtn);
    popover.append(head);

    // 1. Live Chrome extension status card
    const statusCard = doc.createElement('div');
    statusCard.className = connected
      ? 'browser-hub-popover__status is-online'
      : 'browser-hub-popover__status is-offline';
    statusCard.dataset.browserConnected = connected ? 'true' : 'false';

    const statusRow = doc.createElement('div');
    statusRow.className = 'browser-hub-popover__status-row';
    const dot = doc.createElement('span');
    dot.className = 'browser-hub-popover__dot';
    const text = doc.createElement('span');
    text.className = 'browser-hub-popover__status-text';
    text.textContent = connected ? t('browserHub.statusOnline') : t('browserHub.statusOffline');
    statusRow.append(dot, text);
    statusCard.append(statusRow);

    const statusActions = doc.createElement('div');
    statusActions.className = 'browser-hub-popover__status-actions';
    statusActions.append(
      createButton({
        label: t('browserHub.installBtn'),
        variant: connected ? 'secondary' : 'primary',
        size: 'sm',
        onClick: () => {
          dispose();
          if (ports.openExtensionModal) ports.openExtensionModal();
          else invokeRuntime('openBrowserExtensionModal');
        },
      }, doc),
      createButton({
        label: t('browserHub.accessBtn'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          dispose();
          if (ports.openDomainAccess) ports.openDomainAccess();
          else invokeRuntime('openSettingsTab', 'search');
        },
      }, doc),
    );
    statusCard.append(statusActions);
    popover.append(statusCard);

    // 2. Curated Site Packs quick entries
    const section = doc.createElement('div');
    section.className = 'browser-hub-popover__packs';
    const heading = doc.createElement('div');
    heading.className = 'browser-hub-popover__section-title';
    heading.textContent = t('browserHub.curatedHeading');
    section.append(heading);

    if (loading) {
      const spin = doc.createElement('div');
      spin.className = 'browser-hub-popover__loading';
      spin.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }));
      section.append(spin);
    } else if (!packs.length) {
      const empty = doc.createElement('p');
      empty.className = 'browser-hub-popover__empty';
      empty.textContent = t('browserHub.emptyPacks');
      section.append(empty);
    } else {
      const list = doc.createElement('div');
      list.className = 'browser-hub-popover__list';
      for (const pack of packs) {
        const row = doc.createElement('div');
        row.className = 'browser-hub-popover__pack';
        row.dataset.sitePackId = pack.id;

        const info = doc.createElement('div');
        info.className = 'browser-hub-popover__pack-info';
        const nameRow = doc.createElement('div');
        nameRow.className = 'browser-hub-popover__pack-name-row';
        const nameEl = doc.createElement('strong');
        nameEl.textContent = pack.name || pack.id;
        nameEl.title = nameEl.textContent;
        nameRow.append(nameEl);
        if (pack.auth_projected) {
          const authBadge = doc.createElement('span');
          authBadge.className = 'browser-hub-popover__badge';
          authBadge.textContent = t('browserHub.packAuthBadge');
          nameRow.append(authBadge);
        }
        const metaEl = doc.createElement('span');
        metaEl.className = 'browser-hub-popover__pack-meta';
        const opsCount = Array.isArray(pack.operations) ? pack.operations.length : 0;
        const opsText = opsCount > 0 ? t('browserHub.packOpsCount', { count: String(opsCount) }) : '';
        metaEl.textContent = [
          pack.domains.slice(0, 2).join(', '),
          opsText,
        ].filter(Boolean).join(' · ');
        metaEl.title = [pack.domains.join(', '), opsText].filter(Boolean).join(' · ');
        info.append(nameRow, metaEl);

        const launchBtn = createButton({
          label: t('browserHub.usePackBtn'),
          variant: 'secondary',
          size: 'sm',
          onClick: () => {
            dispose();
            const label = pack.name || pack.id;
            if (ports.prefillPrompt) {
              ports.prefillPrompt(buildSitePackEvidencePrompt(pack));
            } else {
              goToWorkspace('chat');
              attachPendingComposerIntent(
                {
                  intent: 'browser.site_pack.capture',
                  params: {
                    packId: pack.id,
                    packName: label,
                    domains: pack.domains,
                  },
                  displayLabel: `Site Pack: ${label}`,
                },
                { doc },
              );
            }
          },
        }, doc);
        launchBtn.dataset.sitePackLaunch = pack.id;
        row.append(info, launchBtn);
        list.append(row);
      }
      section.append(list);
    }
    popover.append(section);

    // 3. Footer
    const footer = doc.createElement('div');
    footer.className = 'browser-hub-popover__footer';
    footer.append(createButton({
      label: t('browserHub.managePacksBtn'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => {
        dispose();
        if (ports.openSitePacksSettings) ports.openSitePacksSettings();
        else invokeRuntime('openSettingsTab', 'search');
      },
    }, doc));
    popover.append(footer);
  }

  doc.body.append(popover);
  if (trigger) {
    const rect = trigger.getBoundingClientRect();
    if (rect.bottom > 0) {
      const margin = 12;
      const viewportWidth = doc.defaultView?.innerWidth ?? window.innerWidth;
      const popoverWidth = Math.min(420, Math.max(240, viewportWidth - margin * 2));
      const maxRight = Math.max(margin, viewportWidth - margin - popoverWidth);
      const desiredRight = Math.round(viewportWidth - rect.right);
      popover.style.top = `${Math.round(rect.bottom + 8)}px`;
      popover.style.right = `${Math.min(maxRight, Math.max(margin, desiredRight))}px`;
    }
    trigger.setAttribute('aria-expanded', 'true');
  }

  const unsub = store.subscribe(() => render());
  void store.refresh();
  void loadPacks();

  const onDocClick = (ev: MouseEvent) => {
    const target = ev.target as Node | null;
    if (!target) return;
    if (popover.contains(target) || (trigger && trigger.contains(target))) return;
    dispose();
  };
  const onKeyDown = (ev: KeyboardEvent) => {
    if (ev.key === 'Escape') {
      ev.stopPropagation();
      dispose();
    }
  };
  setTimeout(() => {
    if (!closed) {
      doc.addEventListener('click', onDocClick);
      doc.addEventListener('keydown', onKeyDown);
    }
  }, 0);

  function dispose(): void {
    if (closed) return;
    closed = true;
    controller.abort();
    unsub();
    doc.removeEventListener('click', onDocClick);
    doc.removeEventListener('keydown', onKeyDown);
    popover.remove();
    trigger?.setAttribute('aria-expanded', 'false');
    if (activeClose === dispose) activeClose = null;
  }

  activeClose = dispose;
  render();
  return dispose;
}
