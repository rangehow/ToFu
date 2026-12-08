/** Pure declarative `lit-html` view for the Unified Resource Hub surface.
 *
 * Zero `.innerHTML`, zero direct DOM mutation, 100% strict semantic tokens via
 * `surface.css` and `frontend/src/ui/lit.ts` primitives.
 */
import { html, nothing, svg, type TemplateResult } from 'lit-html';
import { t } from '../../i18n';
import { uiBadgeTpl, uiButtonTpl, uiEmptyStateTpl, type BadgeVariant } from '../../ui/lit';
import {
  CLOUD_DRIVE_SUBTYPES, HUB_CATEGORIES, isAvailableStatus, needsAttentionStatus,
  type HubCategory, type HubHealthStatus, type HubMetric, type HubResourceItem, type HubSnapshot,
} from '../../features/devices/hub-model';

export type HubFilterCategory = 'all' | HubCategory;
export type HubFilterStatus = 'all' | 'online' | 'attention';

export interface ResourceHubViewState {
  hub: HubSnapshot;
  disconnected: boolean;
  stale: boolean;
  syncedLabel: string;
  category: HubFilterCategory;
  statusFilter: HubFilterStatus;
  query: string;
  probingIds: ReadonlySet<string>;
  deletingIds: ReadonlySet<string>;
  canManage: boolean;
  hasColabPort: boolean;
}

export interface ResourceHubViewActions {
  onBack(): void;
  onRefresh(): void;
  onOpenConnect(): void;
  onOpenDefaults(): void;
  onSelectCategory(category: HubFilterCategory): void;
  onSelectStatus(status: HubFilterStatus): void;
  onQueryChange(query: string): void;
  onProbeItem(item: HubResourceItem): void;
  onEditItem(item: HubResourceItem): void;
  onDeleteItem(item: HubResourceItem): void;
  onPrimaryAction(item: HubResourceItem): void;
  onAskChat(item: HubResourceItem): void;
}

/** Static-literal i18n lookup required by `check_i18n_usage.mjs`. */
export function categoryLabel(category: HubCategory): string {
  switch (category) {
    case 'nodes': return t('devicesPage.hub.cat.nodes');
    case 'compute': return t('devicesPage.hub.cat.compute');
    case 'network': return t('devicesPage.hub.cat.network');
    case 'storage': return t('devicesPage.hub.cat.storage');
    case 'subscriptions': return t('devicesPage.hub.cat.subscriptions');
  }
}

export function statusLabel(status: HubHealthStatus): string {
  switch (status) {
    case 'online': return t('devicesPage.hub.status.online');
    case 'ready': return t('devicesPage.hub.status.ready');
    case 'degraded': return t('devicesPage.hub.status.degraded');
    case 'offline': return t('devicesPage.hub.status.offline');
    case 'attention': return t('devicesPage.hub.status.attention');
    case 'unconfigured': return t('devicesPage.hub.status.unconfigured');
  }
}

function statusBadgeVariant(status: HubHealthStatus): BadgeVariant {
  switch (status) {
    case 'online':
    case 'ready':
      return 'success';
    case 'attention':
    case 'degraded':
      return 'warning';
    case 'offline':
    case 'unconfigured':
      return 'neutral';
  }
}

function categoryIcon(category: HubCategory, subtype = ''): TemplateResult {
  if (subtype === 'google_colab') {
    return svg`<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 2L2 7l10 5 10-5-10-5z"/><path d="M2 17l10 5 10-5"/><path d="M2 12l10 5 10-5"/></svg>`;
  }
  if (CLOUD_DRIVE_SUBTYPES.has(subtype)) {
    return svg`<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/></svg>`;
  }
  switch (category) {
    case 'nodes':
      return svg`<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/></svg>`;
    case 'compute':
      return svg`<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="4" y="4" width="16" height="16" rx="2"/><rect x="9" y="9" width="6" height="6"/><path d="M9 1v3M15 1v3M9 20v3M15 20v3M20 9h3M20 14h3M1 9h3M1 14h3"/></svg>`;
    case 'network':
      return svg`<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="10"/><path d="M2 12h20M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>`;
    case 'storage':
      return svg`<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>`;
    case 'subscriptions':
      return svg`<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/></svg>`;
  }
}

function pillarMeta(category: HubCategory, hub: HubSnapshot): string {
  const h = hub.summary.highlights;
  switch (category) {
    case 'nodes':
      return h.browsers > 0
        ? t('devicesPage.hub.pillarMeta.nodesBrowsers', { browsers: String(h.browsers) })
        : t('devicesPage.hub.pillarMeta.nodes');
    case 'compute': {
      const parts: string[] = [];
      if (h.gpu_count > 0) parts.push(`${h.gpu_count} GPU`);
      if (h.colab_connected) parts.push('Colab');
      return parts.length ? parts.join(' · ') : t('devicesPage.hub.pillarMeta.compute');
    }
    case 'network':
      return h.proxies > 0
        ? t('devicesPage.hub.pillarMeta.networkProxies', { proxies: String(h.proxies) })
        : t('devicesPage.hub.pillarMeta.network');
    case 'storage':
      return t('devicesPage.hub.pillarMeta.storage', {
        drives: String(h.cloud_drives),
        workspaces: String(h.workspaces),
      });
    case 'subscriptions':
      return t('devicesPage.hub.pillarMeta.subscriptions', {
        subs: String(h.subscriptions),
        mcp: String(h.mcp_servers),
      });
  }
}

function primaryActionLabel(item: HubResourceItem): string | null {
  const kind = item.action?.kind;
  if (!kind) return null;
  switch (kind) {
    case 'open_colab':
      return item.status === 'online'
        ? t('devicesPage.hub.actionManageColab')
        : t('devicesPage.hub.actionConnectColab');
    case 'open_device':
      return t('devicesPage.hub.actionDetails');
    case 'observe_node':
      return t('devicesPage.observations.open');
    case 'open_settings_tab':
      return t('devicesPage.hub.actionConfigure');
    default:
      return null;
  }
}

function filterItems(state: ResourceHubViewState): HubResourceItem[] {
  const q = state.query.trim().toLocaleLowerCase();
  return state.hub.items.filter(item => {
    if (state.category !== 'all' && item.category !== state.category) return false;
    if (state.statusFilter === 'online' && !isAvailableStatus(item.status)) return false;
    if (state.statusFilter === 'attention' && !needsAttentionStatus(item.status)) return false;
    if (!q) return true;
    return [
      item.name,
      item.id,
      item.subtype,
      item.summary,
      item.provider ?? '',
      item.location ?? '',
      item.endpoint ?? '',
      item.mount_path ?? '',
      item.linked_subscription ?? '',
      item.notes ?? '',
      ...(item.tags ?? []),
    ].some(val => val.toLocaleLowerCase().includes(q));
  });
}

function renderMetricChips(metrics: readonly HubMetric[]): TemplateResult {
  const barMetrics = metrics.filter(m => typeof m.ratio === 'number');
  const chipMetrics = metrics.filter(m => typeof m.ratio !== 'number');
  return html`
    ${chipMetrics.length
      ? html`<div class="rh-metrics">
          ${chipMetrics.map(m => html`
            <span class=${m.tone === 'success' ? 'rh-metric rh-metric--success' : 'rh-metric'}>
              <span class="rh-metric__label">${m.label}</span>
              <span class="rh-metric__value">${m.value}</span>
            </span>
          `)}
        </div>`
      : nothing}
    ${barMetrics.map(m => {
      const pct = Math.round((m.ratio ?? 0) * 100);
      return html`
        <div class="rh-meter-block">
          <div class="rh-meter-block__head">
            <span>${m.label}</span>
            <strong>${m.value}</strong>
          </div>
          <div class="rh-meter" role="progressbar" aria-valuenow=${pct} aria-valuemin="0" aria-valuemax="100">
            <div class=${pct >= 85 ? 'rh-meter__fill rh-meter__fill--warn' : 'rh-meter__fill'} style=${`width:${pct}%`}></div>
          </div>
        </div>
      `;
    })}
  `;
}

function renderCard(
  item: HubResourceItem,
  state: ResourceHubViewState,
  actions: ResourceHubViewActions,
): TemplateResult {
  const isFeatured = item.subtype === 'google_colab' || CLOUD_DRIVE_SUBTYPES.has(item.subtype);
  const isAttention = needsAttentionStatus(item.status);
  const cardClass = [
    'rh-card',
    isFeatured ? 'rh-card--featured' : '',
    isAttention ? 'rh-card--attention' : '',
  ].filter(Boolean).join(' ');
  const customId = item.managed
    ? (typeof item.meta?.custom_id === 'string' ? item.meta.custom_id : item.id.replace(/^custom:/, ''))
    : '';
  const probing = customId ? state.probingIds.has(customId) : false;
  const deleting = customId ? state.deletingIds.has(customId) : false;
  const primaryLabel = primaryActionLabel(item);
  const subParts = [item.provider, item.linked_subscription].filter(Boolean).join(' · ');

  return html`
    <article class=${cardClass} data-resource-id=${item.id} data-resource-category=${item.category} data-resource-subtype=${item.subtype}>
      <div class="rh-card__head">
        <span class=${`rh-card__icon rh-card__icon--${item.category}`}>
          ${categoryIcon(item.category, item.subtype)}
        </span>
        <div class="rh-card__identity">
          <h3 class="rh-card__name">${item.name}</h3>
          ${subParts ? html`<span class="rh-card__provider">${subParts}</span>` : nothing}
        </div>
        ${uiBadgeTpl({ label: statusLabel(item.status), variant: statusBadgeVariant(item.status) })}
      </div>

      ${item.summary ? html`<p class="rh-card__summary">${item.summary}</p>` : nothing}

      ${item.endpoint || item.mount_path
        ? html`
            <div class="rh-card__code-row">
              ${item.endpoint ? html`<code class="rh-card__code" title=${item.endpoint}>${item.endpoint}</code>` : nothing}
              ${item.mount_path && item.mount_path !== item.endpoint
                ? html`<code class="rh-card__code" title=${item.mount_path}>${item.mount_path}</code>`
                : nothing}
            </div>
          `
        : nothing}

      ${item.metrics?.length ? renderMetricChips(item.metrics) : nothing}

      ${item.tags?.length
        ? html`<div class="rh-card__tags">${item.tags.slice(0, 5).map(tag => html`<span class="rh-tag">${tag}</span>`)}</div>`
        : nothing}

      <div class="rh-card__footer">
        <div class="rh-card__actions">
          ${primaryLabel
            ? uiButtonTpl({
                label: primaryLabel,
                variant: item.subtype === 'google_colab' ? 'primary' : 'secondary',
                size: 'sm',
                onClick: () => actions.onPrimaryAction(item),
              })
            : nothing}
          ${item.managed && state.canManage
            ? uiButtonTpl({
                label: probing ? t('devicesPage.hub.probing') : t('devicesPage.hub.actionProbe'),
                variant: 'secondary',
                size: 'sm',
                disabled: probing || deleting,
                onClick: () => actions.onProbeItem(item),
              })
            : nothing}
          ${item.managed && state.canManage
            ? uiButtonTpl({
                label: t('devicesPage.hub.actionEdit'),
                variant: 'ghost',
                size: 'sm',
                disabled: deleting,
                onClick: () => actions.onEditItem(item),
              })
            : nothing}
          ${uiButtonTpl({
            label: t('devicesPage.resources.openInChat'),
            variant: 'ghost',
            size: 'sm',
            onClick: () => actions.onAskChat(item),
          })}
          ${item.managed && state.canManage
            ? uiButtonTpl({
                label: t('devicesPage.hub.actionDelete'),
                variant: 'ghost',
                size: 'sm',
                disabled: deleting,
                onClick: () => actions.onDeleteItem(item),
              })
            : nothing}
        </div>
        ${item.last_probe?.detail
          ? html`<span class="rh-card__probe-meta">${item.last_probe.detail}</span>`
          : nothing}
      </div>
    </article>
  `;
}

export function renderResourceHubView(
  state: ResourceHubViewState,
  actions: ResourceHubViewActions,
): TemplateResult {
  const { hub } = state;
  const matched = filterItems(state);
  const groupedCategories = state.category === 'all'
    ? HUB_CATEGORIES.filter(cat => matched.some(item => item.category === cat))
    : [state.category];

  const syncClass = state.disconnected
    ? 'rh-sync-pill rh-sync-pill--off'
    : state.stale
      ? 'rh-sync-pill rh-sync-pill--warn'
      : 'rh-sync-pill';

  return html`
    <div class="rh-shell">
      <header class="rh-topbar" data-part="header">
        <div class="rh-topbar__left">
          <button type="button" class="ui-btn ui-btn--ghost ui-btn--sm" data-focus-key="back" @click=${actions.onBack}>
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M19 12H5m7-7-7 7 7 7"/></svg>
            <span>${t('topbar.backToChat')}</span>
          </button>
          <span class=${syncClass}>
            <span class="rh-sync-pill__dot" aria-hidden="true"></span>
            <span>${state.syncedLabel}</span>
          </span>
        </div>
        <div class="rh-topbar__right">
          ${uiButtonTpl({
            label: t('devicesPage.colab.refresh'),
            variant: 'ghost',
            size: 'sm',
            onClick: actions.onRefresh,
          })}
          ${uiButtonTpl({
            label: t('devicesPage.hub.defaultsBtn'),
            variant: 'secondary',
            size: 'sm',
            onClick: actions.onOpenDefaults,
          })}
          <button type="button" class="ui-btn ui-btn--primary ui-btn--sm" data-focus-key="add" @click=${actions.onOpenConnect}>
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><path d="M12 5v14M5 12h14"/></svg>
            <span>${t('devicesPage.add')}</span>
          </button>
        </div>
      </header>

      <div class="rh-hero" data-part="hero">
        <div class="rh-hero__copy">
          <h1 class="rh-hero__title" id="devicesPageTitle">${t('devicesPage.hub.title')}</h1>
          <p class="rh-hero__subtitle">${t('devicesPage.hub.subtitle')}</p>
        </div>
        <div class="rh-hero__highlights">
          ${uiBadgeTpl({
            label: t('devicesPage.dock.readySummary', {
              online: String(hub.summary.online),
              total: String(hub.summary.total),
            }),
            variant: hub.summary.online > 0 ? 'success' : 'neutral',
          })}
          ${hub.summary.highlights.colab_connected
            ? uiBadgeTpl({ label: 'Google Colab · Gemini', variant: 'info' })
            : nothing}
          ${hub.summary.highlights.cloud_drives > 0
            ? uiBadgeTpl({
                label: t('devicesPage.dock.drivesShort', { count: String(hub.summary.highlights.cloud_drives) }),
                variant: 'info',
              })
            : nothing}
          ${hub.summary.attention > 0
            ? uiBadgeTpl({
                label: t('devicesPage.pill.attention', { count: String(hub.summary.attention) }),
                variant: 'warning',
              })
            : nothing}
        </div>
      </div>

      <section class="rh-pillars" data-part="pillars" aria-label=${t('devicesPage.hub.pillarsAria')}>
        ${HUB_CATEGORIES.map(cat => {
          const counts = hub.summary.by_category[cat];
          const active = state.category === cat;
          return html`
            <button
              type="button"
              class=${active ? 'rh-pillar rh-pillar--active' : 'rh-pillar'}
              aria-pressed=${active ? 'true' : 'false'}
              data-hub-pillar=${cat}
              @click=${() => actions.onSelectCategory(active ? 'all' : cat)}
            >
              <span class="rh-pillar__head">
                <span class=${`rh-pillar__icon rh-pillar__icon--${cat}`}>
                  ${categoryIcon(cat)}
                </span>
                ${counts.attention > 0
                  ? uiBadgeTpl({ label: `!${counts.attention}`, variant: 'warning' })
                  : nothing}
              </span>
              <span class="rh-pillar__count">
                ${counts.online}<span class="rh-pillar__count-total">/${counts.total}</span>
              </span>
              <span class="rh-pillar__label">${categoryLabel(cat)}</span>
              <span class="rh-pillar__meta">${pillarMeta(cat, hub)}</span>
            </button>
          `;
        })}
      </section>

      <section class="rh-toolbar" data-part="toolbar">
        <div class="rh-toolbar__row">
          <div class="rh-search">
            <span class="rh-search__icon" aria-hidden="true">
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"><circle cx="11" cy="11" r="7"/><line x1="16.5" y1="16.5" x2="21" y2="21"/></svg>
            </span>
            <input
              type="search"
              class="rh-search__input"
              data-focus-key="hub-search"
              .value=${state.query}
              placeholder=${t('devicesPage.hub.searchPlaceholder')}
              aria-label=${t('devicesPage.resources.search')}
              @input=${(e: Event) => actions.onQueryChange((e.target as HTMLInputElement).value)}
            />
            ${state.query
              ? html`
                  <button
                    type="button"
                    class="rh-search__clear"
                    aria-label=${t('common.close')}
                    @click=${() => actions.onQueryChange('')}
                  >×</button>
                `
              : nothing}
          </div>
          <div class="rh-filter-toggle">
            <button
              type="button"
              class="rh-tab"
              aria-pressed=${state.statusFilter === 'online' ? 'true' : 'false'}
              @click=${() => actions.onSelectStatus(state.statusFilter === 'online' ? 'all' : 'online')}
            >${t('devicesPage.hub.onlyOnline')}</button>
            ${hub.summary.attention > 0
              ? html`
                  <button
                    type="button"
                    class="rh-tab"
                    aria-pressed=${state.statusFilter === 'attention' ? 'true' : 'false'}
                    @click=${() => actions.onSelectStatus(state.statusFilter === 'attention' ? 'all' : 'attention')}
                  >${t('devicesPage.hub.onlyAttention')}</button>
                `
              : nothing}
          </div>
        </div>
        <div class="rh-tabs" role="group" aria-label=${t('devicesPage.hub.categoryFilterAria')}>
          <button
            type="button"
            class="rh-tab"
            aria-pressed=${state.category === 'all' ? 'true' : 'false'}
            @click=${() => actions.onSelectCategory('all')}
          >
            <span>${t('devicesPage.hub.cat.all')}</span>
            <span class="rh-tab__count">${hub.summary.total}</span>
          </button>
          ${HUB_CATEGORIES.map(cat => html`
            <button
              type="button"
              class="rh-tab"
              aria-pressed=${state.category === cat ? 'true' : 'false'}
              @click=${() => actions.onSelectCategory(cat)}
            >
              <span>${categoryLabel(cat)}</span>
              <span class="rh-tab__count">${hub.summary.by_category[cat].total}</span>
            </button>
          `)}
        </div>
      </section>

      <div class="rh-sections" data-part="grid">
        ${matched.length === 0
          ? uiEmptyStateTpl({
              title: t('devicesPage.hub.emptyTitle'),
              description: t('devicesPage.hub.emptyDesc'),
              action: state.query || state.category !== 'all' || state.statusFilter !== 'all'
                ? {
                    label: t('devicesPage.hub.clearFilters'),
                    variant: 'secondary',
                    onClick: () => {
                      actions.onQueryChange('');
                      actions.onSelectCategory('all');
                      actions.onSelectStatus('all');
                    },
                  }
                : {
                    label: t('devicesPage.add'),
                    variant: 'primary',
                    onClick: actions.onOpenConnect,
                  },
            })
          : groupedCategories.map(cat => {
              const catItems = matched.filter(item => item.category === cat);
              if (!catItems.length) return nothing;
              return html`
                <section class="rh-section" data-hub-section=${cat}>
                  <div class="rh-section__head">
                    <div class="rh-section__title-wrap">
                      <h2 class="rh-section__title">${categoryLabel(cat)}</h2>
                      <span class="rh-section__count">${catItems.length}</span>
                    </div>
                  </div>
                  <div class="rh-grid">
                    ${catItems.map(item => renderCard(item, state, actions))}
                  </div>
                </section>
              `;
            })}
      </div>
    </div>
  `;
}
