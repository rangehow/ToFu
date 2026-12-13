/** Pure declarative `lit-html` view for the Unified Resource Hub surface (v3).
 *
 * Calm editorial visual design across all 6 resource pillars (Nodes, Compute,
 * Cloud Drives & Storage, Knowledge & Data, Network & Channels, Subscriptions & APIs),
 * highlighting native domestic Chinese & global cloud drives, 1-click Auto-Discover
 * and Batch Probe, collapsible Supply Atlas, and unified file-browser launch.
 */
import { html, nothing, svg, type TemplateResult } from 'lit-html';
import { t } from '../../i18n';
import { uiButtonTpl, uiEmptyStateTpl } from '../../ui/lit';
import {
  CLOUD_DRIVE_SUBTYPES, DOMESTIC_DRIVE_SUBTYPES, HUB_CATEGORIES, isAvailableStatus, needsAttentionStatus,
  type HubCategory, type HubHealthStatus, type HubMetric, type HubResourceItem, type HubSnapshot,
  type ResourceCharter, type ResourceCharterPatchPayload, type ResourceOpportunity,
  type ResourceStrategy, type SupplyTier, type SupplyWaterfallTier,
} from '../../features/devices/hub-model';

export type HubFilterCategory = 'all' | HubCategory;
export type HubFilterStatus = 'all' | 'online' | 'attention' | 'unconfigured' | 'custom';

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
  probingAll?: boolean;
  atlasCollapsed?: boolean;
  canManage: boolean;
  hasColabPort: boolean;
  hasRemoteAccessPort?: boolean;
  hasDiscoverPort?: boolean;
  hasProbeAllPort?: boolean;
  savingCharter?: boolean;
  resettingHealth?: boolean;
}

export interface ResourceHubViewActions {
  onBack(): void;
  onRefresh(): void;
  onOpenConnect(): void;
  onOpenDiscover?(): void;
  onProbeAll?(): void;
  onToggleAtlas?(): void;
  onOpenRemoteAccess?(): void;
  onOpenDefaults(): void;
  onSelectCategory(category: HubFilterCategory): void;
  onSelectStatus(status: HubFilterStatus): void;
  onQueryChange(query: string): void;
  onProbeItem(item: HubResourceItem): void;
  onEditItem(item: HubResourceItem): void;
  onDeleteItem(item: HubResourceItem): void;
  onInspectItem(item: HubResourceItem): void;
  onPrimaryAction(item: HubResourceItem): void;
  onAskChat(item: HubResourceItem): void;
  onSaveCharter?(patch: ResourceCharterPatchPayload): void;
  onResetSupplyHealth?(supplyId?: string): void;
  onOpportunityAction?(opp: ResourceOpportunity): void;
}

const DATABASE_SUBTYPES = new Set(['postgres', 'mysql', 'redis', 'qdrant', 'database_engine']);

/** Static-literal i18n lookup required by `check_i18n_usage.mjs`. */
export function categoryLabel(category: HubCategory): string {
  switch (category) {
    case 'nodes': return t('devicesPage.hub.cat.nodes');
    case 'compute': return t('devicesPage.hub.cat.compute');
    case 'storage': return t('devicesPage.hub.cat.storage');
    case 'knowledge': return t('devicesPage.hub.cat.knowledge');
    case 'network': return t('devicesPage.hub.cat.network');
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

export function supplyTierLabel(tier: SupplyTier): string {
  switch (tier) {
    case 'free': return t('devicesPage.hub.tier.free');
    case 'local_hosted': return t('devicesPage.hub.tier.localHosted');
    case 'expiring_quota': return t('devicesPage.hub.tier.expiringQuota');
    case 'companion_credit': return t('devicesPage.hub.tier.companionCredit');
    case 'subscription': return t('devicesPage.hub.tier.subscription');
    case 'paid_byo': return t('devicesPage.hub.tier.paidByo');
  }
}

export function strategyLabel(strategy: ResourceStrategy): string {
  switch (strategy) {
    case 'free_first': return t('devicesPage.hub.strategy.freeFirst');
    case 'balanced': return t('devicesPage.hub.strategy.balanced');
    case 'quality_first': return t('devicesPage.hub.strategy.qualityFirst');
    case 'local_private': return t('devicesPage.hub.strategy.localPrivate');
  }
}

const STRATEGIES: readonly ResourceStrategy[] = ['free_first', 'balanced', 'quality_first', 'local_private'];

function renderSupplyAtlas(
  hub: HubSnapshot,
  state: ResourceHubViewState,
  actions: ResourceHubViewActions,
): TemplateResult | typeof nothing {
  const waterfall: readonly SupplyWaterfallTier[] = hub.supply_waterfall ?? [];
  const visibleTiers = waterfall.filter(w => w.total > 0);
  const charter: ResourceCharter | undefined = hub.charter;
  const opportunities: readonly ResourceOpportunity[] = hub.opportunities ?? [];
  const cooledCount = hub.resilience?.length ?? 0;

  if (!visibleTiers.length && !charter && !opportunities.length) return nothing;

  const collapsed = Boolean(state.atlasCollapsed);

  return html`
    <section class=${collapsed ? 'rh-atlas rh-atlas--collapsed' : 'rh-atlas'} aria-label=${t('devicesPage.hub.atlasAria')}>
      <div class="rh-atlas__head">
        <span class="rh-waterfall__title">${t('devicesPage.hub.waterfallTitle')}</span>
        <span class="rh-waterfall__sub">${t('devicesPage.hub.waterfallDesc')}</span>
        ${cooledCount > 0 && state.canManage && actions.onResetSupplyHealth
          ? uiButtonTpl({
              label: state.resettingHealth
                ? t('devicesPage.hub.probing')
                : t('devicesPage.hub.resetCooldowns', { count: String(cooledCount) }),
              variant: 'secondary',
              size: 'sm',
              disabled: Boolean(state.resettingHealth),
              onClick: () => actions.onResetSupplyHealth?.(),
            })
          : nothing}
        ${actions.onToggleAtlas
          ? uiButtonTpl({
              label: collapsed ? t('devicesPage.hub.atlasToggleShow') : t('devicesPage.hub.atlasToggleHide'),
              variant: 'ghost',
              size: 'sm',
              onClick: () => actions.onToggleAtlas?.(),
            })
          : nothing}
      </div>

      ${!collapsed
        ? html`
            ${visibleTiers.length
              ? html`
                  <div class="rh-waterfall" data-hub-waterfall="true">
                    <ol class="rh-waterfall__track">
                      ${visibleTiers.map((tier, idx) => html`
                        <li class=${tier.cooled > 0 && tier.healthy === 0 ? 'rh-tier-step rh-tier-step--cooled' : 'rh-tier-step'} data-supply-tier=${tier.tier}>
                          <span class="rh-tier-step__name">${supplyTierLabel(tier.tier)}</span>
                          <span class="rh-tier-step__count">${tier.healthy}/${tier.total}</span>
                          ${tier.cooled > 0
                            ? html`<span class="rh-tier-step__warn">${t('devicesPage.hub.cooledShort', { count: String(tier.cooled) })}</span>`
                            : nothing}
                        </li>
                        ${idx < visibleTiers.length - 1
                          ? html`<li class="rh-tier-arrow" aria-hidden="true">→</li>`
                          : nothing}
                      `)}
                    </ol>
                  </div>
                `
              : nothing}

            ${charter
              ? html`
                  <div class="rh-charter" data-hub-charter="true">
                    <div class="rh-charter__group">
                      <span class="rh-charter__label">${t('devicesPage.hub.strategyLabel')}</span>
                      <div class="rh-charter__pills" role="group" aria-label=${t('devicesPage.hub.strategyLabel')}>
                        ${STRATEGIES.map(strat => html`
                          <button
                            type="button"
                            class=${charter.strategy === strat ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                            aria-pressed=${charter.strategy === strat ? 'true' : 'false'}
                            data-charter-strategy=${strat}
                            ?disabled=${!state.canManage || Boolean(state.savingCharter)}
                            @click=${() => actions.onSaveCharter?.({ strategy: strat })}
                          >${strategyLabel(strat)}</button>
                        `)}
                      </div>
                    </div>
                    <div class="rh-charter__group">
                      <span class="rh-charter__label">${t('devicesPage.hub.workerGrantsLabel')}</span>
                      <div class="rh-charter__pills">
                        <button
                          type="button"
                          class=${charter.allow_free_external_workers ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                          aria-pressed=${charter.allow_free_external_workers ? 'true' : 'false'}
                          data-charter-toggle="free_workers"
                          ?disabled=${!state.canManage || Boolean(state.savingCharter)}
                          @click=${() => actions.onSaveCharter?.({ allow_free_external_workers: !charter.allow_free_external_workers })}
                        >${t('devicesPage.hub.grantFreeWorkers')}</button>
                        <button
                          type="button"
                          class=${charter.auto_fallback_on_free_failure ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                          aria-pressed=${charter.auto_fallback_on_free_failure ? 'true' : 'false'}
                          data-charter-toggle="auto_failover"
                          ?disabled=${!state.canManage || Boolean(state.savingCharter)}
                          @click=${() => actions.onSaveCharter?.({ auto_fallback_on_free_failure: !charter.auto_fallback_on_free_failure })}
                        >${t('devicesPage.hub.grantAutoFailover')}</button>
                        <button
                          type="button"
                          class=${charter.worker_grants.compute ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                          aria-pressed=${charter.worker_grants.compute ? 'true' : 'false'}
                          data-charter-toggle="compute"
                          ?disabled=${!state.canManage || Boolean(state.savingCharter)}
                          @click=${() => actions.onSaveCharter?.({ worker_grants: { ...charter.worker_grants, compute: !charter.worker_grants.compute } })}
                        >${t('devicesPage.hub.grantCompute')}</button>
                        <button
                          type="button"
                          class=${charter.worker_grants.storage ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                          aria-pressed=${charter.worker_grants.storage ? 'true' : 'false'}
                          data-charter-toggle="storage"
                          ?disabled=${!state.canManage || Boolean(state.savingCharter)}
                          @click=${() => actions.onSaveCharter?.({ worker_grants: { ...charter.worker_grants, storage: !charter.worker_grants.storage } })}
                        >${t('devicesPage.hub.grantStorage')}</button>
                        <button
                          type="button"
                          class=${charter.worker_grants.network ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                          aria-pressed=${charter.worker_grants.network ? 'true' : 'false'}
                          data-charter-toggle="network"
                          ?disabled=${!state.canManage || Boolean(state.savingCharter)}
                          @click=${() => actions.onSaveCharter?.({ worker_grants: { ...charter.worker_grants, network: !charter.worker_grants.network } })}
                        >${t('devicesPage.hub.grantNetwork')}</button>
                        <button
                          type="button"
                          class=${charter.worker_grants.isolated_browser ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                          aria-pressed=${charter.worker_grants.isolated_browser ? 'true' : 'false'}
                          data-charter-toggle="isolated_browser"
                          ?disabled=${!state.canManage || Boolean(state.savingCharter)}
                          @click=${() => actions.onSaveCharter?.({ worker_grants: { ...charter.worker_grants, isolated_browser: !charter.worker_grants.isolated_browser } })}
                        >${t('devicesPage.hub.grantIsolatedBrowser')}</button>
                      </div>
                    </div>
                  </div>
                `
              : nothing}

            ${opportunities.length
              ? html`
                  <div class="rh-radar" data-hub-radar="true">
                    ${opportunities.slice(0, 4).map(opp => html`
                      <div class=${`rh-radar__item rh-radar__item--${opp.tone}`} data-opportunity-id=${opp.id}>
                        <div class="rh-radar__text">
                          <strong class="rh-radar__title">${opp.title}</strong>
                          <span class="rh-radar__detail">${opp.detail}</span>
                        </div>
                        ${opp.action_kind && actions.onOpportunityAction
                          ? uiButtonTpl({
                              label: opp.action_kind === 'reset_supply_health'
                                ? t('devicesPage.hub.resetCooldownsShort')
                                : opp.action_kind === 'open_connect'
                                  ? t('devicesPage.hub.actionConnectNow')
                                  : t('devicesPage.hub.actionConfigure'),
                              variant: 'ghost',
                              size: 'sm',
                              onClick: () => actions.onOpportunityAction?.(opp),
                            })
                          : nothing}
                      </div>
                    `)}
                  </div>
                `
              : nothing}
          `
        : nothing}
    </section>
  `;
}

function categoryIcon(category: HubCategory, subtype = ''): TemplateResult {
  if (subtype === 'google_colab') {
    return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 2L2 7l10 5 10-5-10-5z"/><path d="M2 17l10 5 10-5"/><path d="M2 12l10 5 10-5"/></svg>`;
  }
  if (subtype === 'remote_access') {
    return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="5" y="2" width="14" height="20" rx="2"/><path d="M12 18h.01"/></svg>`;
  }
  if (subtype === 'channel') {
    return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/></svg>`;
  }
  if (DATABASE_SUBTYPES.has(subtype)) {
    return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>`;
  }
  if (CLOUD_DRIVE_SUBTYPES.has(subtype)) {
    return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/></svg>`;
  }
  switch (category) {
    case 'nodes':
      return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/></svg>`;
    case 'compute':
      return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="4" y="4" width="16" height="16" rx="2"/><rect x="9" y="9" width="6" height="6"/><path d="M9 1v3M15 1v3M9 20v3M15 20v3M20 9h3M20 14h3M1 9h3M1 14h3"/></svg>`;
    case 'storage':
      return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>`;
    case 'knowledge':
      return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 19.5v-15A2.5 2.5 0 0 1 6.5 2H20v20H6.5a2.5 2.5 0 0 1 0-5H20"/></svg>`;
    case 'network':
      return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="10"/><path d="M2 12h20M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>`;
    case 'subscriptions':
      return svg`<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/></svg>`;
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
    case 'open_gdrive':
      return item.status === 'online'
        ? t('devicesPage.hub.actionBrowseGdrive')
        : t('devicesPage.hub.actionConnectGdrive');
    case 'browse_drive':
      return t('devicesPage.hub.actionBrowseDrive');
    case 'open_remote_access':
      return item.status === 'online'
        ? t('devicesPage.hub.actionManageRemote')
        : t('devicesPage.hub.actionSetupRemote');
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
    if (state.statusFilter === 'unconfigured' && item.status !== 'unconfigured') return false;
    if (state.statusFilter === 'custom' && !item.managed) return false;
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
      item.last_probe?.account_label ?? '',
      ...(item.tags ?? []),
    ].some(val => val.toLocaleLowerCase().includes(q));
  });
}

function renderSpecs(metrics: readonly HubMetric[]): TemplateResult {
  const barMetrics = metrics.filter(m => typeof m.ratio === 'number');
  const textMetrics = metrics.filter(m => typeof m.ratio !== 'number').slice(0, 3);
  return html`
    ${textMetrics.length
      ? html`<div class="rh-specs">
          ${textMetrics.map(m => html`
            <span class="rh-spec">
              <span class="rh-spec__label">${m.label}</span>
              <span class=${m.tone === 'success' ? 'rh-spec__value rh-spec__value--accent' : 'rh-spec__value'}>${m.value}</span>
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
  const isAttention = needsAttentionStatus(item.status);
  const isPaused = item.enabled === false;
  const cardClass = [
    'rh-card',
    isAttention ? 'rh-card--attention' : '',
    isPaused ? 'rh-card--paused' : '',
  ].filter(Boolean).join(' ');
  const customId = item.managed
    ? (typeof item.meta?.custom_id === 'string' ? item.meta.custom_id : item.id.replace(/^custom:/, ''))
    : '';
  const probing = customId ? state.probingIds.has(customId) : false;
  const deleting = customId ? state.deletingIds.has(customId) : false;
  const primaryLabel = primaryActionLabel(item);
  const subParts = [item.provider, item.linked_subscription].filter(Boolean).join(' · ');
  const pathText = item.mount_path || item.endpoint || '';
  const isDomestic = DOMESTIC_DRIVE_SUBTYPES.has(item.subtype);
  const hasNativeCloudDriver = typeof item.meta?.cloud_driver === 'string' && Boolean(item.meta.cloud_driver);

  return html`
    <article
      class=${cardClass}
      data-resource-id=${item.id}
      data-resource-category=${item.category}
      data-resource-subtype=${item.subtype}
    >
      <div class="rh-card__head">
        <span class=${`rh-card__icon rh-card__icon--${item.category}`}>
          ${categoryIcon(item.category, item.subtype)}
        </span>
        <div class="rh-card__identity">
          <div class="rh-card__title-row">
            <h3 class="rh-card__name">${item.name}</h3>
            ${isDomestic
              ? html`<span class="rh-badge-cn">${t('devicesPage.hub.badgeDomestic')}</span>`
              : nothing}
            ${hasNativeCloudDriver && !isDomestic
              ? html`<span class="rh-badge-native">${t('devicesPage.hub.badgeNativeApi')}</span>`
              : nothing}
            ${isPaused
              ? html`<span class="rh-badge-paused">${t('devicesPage.hub.badgePaused')}</span>`
              : nothing}
            ${item.supply_tier
              ? html`<span class=${`rh-tier-tag rh-tier-tag--${item.supply_tier}`}>${supplyTierLabel(item.supply_tier)}</span>`
              : item.free_quota
                ? html`<span class="rh-tier-tag rh-tier-tag--free">${t('devicesPage.hub.tier.free')}</span>`
                : nothing}
          </div>
          ${subParts ? html`<span class="rh-card__provider">${subParts}</span>` : nothing}
        </div>
        <span class="rh-card__status" data-status=${item.status}>
          <span class=${`rh-status-dot rh-status-dot--${item.status}`} aria-hidden="true"></span>
          <span>${statusLabel(item.status)}</span>
        </span>
      </div>

      ${item.summary ? html`<p class="rh-card__summary">${item.summary}</p>` : nothing}

      ${pathText
        ? html`<code class="rh-card__path" title=${pathText}>${pathText}</code>`
        : nothing}

      ${item.metrics?.length ? renderSpecs(item.metrics) : nothing}

      <div class="rh-card__footer">
        <div class="rh-card__actions">
          ${primaryLabel
            ? uiButtonTpl({
                label: primaryLabel,
                variant: item.subtype === 'google_colab'
                  || item.subtype === 'google_drive'
                  || item.subtype === 'remote_access'
                  || item.action?.kind === 'browse_drive'
                  ? 'primary' : 'secondary',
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
          ${uiButtonTpl({
            label: t('devicesPage.resources.openInChat'),
            variant: 'ghost',
            size: 'sm',
            onClick: () => actions.onAskChat(item),
          })}
          ${item.action?.kind !== 'open_device' && item.action?.kind !== 'open_colab'
            ? uiButtonTpl({
                label: t('devicesPage.hub.actionDetails'),
                variant: 'ghost',
                size: 'sm',
                disabled: deleting,
                onClick: () => actions.onInspectItem(item),
              })
            : nothing}
        </div>
        ${item.last_probe?.latency_ms !== undefined
          ? html`<span class="rh-card__latency">${item.last_probe.latency_ms} ms</span>`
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

  const h = hub.summary.highlights;
  const customCount = hub.items.filter(item => item.managed).length;
  const unconfiguredCount = hub.items.filter(item => item.status === 'unconfigured').length;

  return html`
    <section class="rh-shell" aria-labelledby="resourceHubTitle">
      <header class="rh-topbar">
        <div class="rh-topbar__left">
          ${uiButtonTpl({
            label: `← ${t('topbar.backToChat')}`,
            variant: 'ghost',
            size: 'sm',
            focusKey: 'back',
            onClick: actions.onBack,
          })}
          <span class="rh-topbar__sep" aria-hidden="true"></span>
          <h1 class="rh-topbar__title" id="resourceHubTitle">${t('devicesPage.hub.title')}</h1>
          <span class=${syncClass}>
            <span class="rh-sync-pill__dot" aria-hidden="true"></span>
            <span>${t('devicesPage.dock.readySummary', { online: String(hub.summary.online), total: String(hub.summary.total) })}</span>
          </span>
        </div>
        <div class="rh-topbar__right">
          ${state.hasDiscoverPort && actions.onOpenDiscover
            ? uiButtonTpl({
                label: t('devicesPage.hub.discover.btn'),
                variant: 'secondary',
                size: 'sm',
                focusKey: 'discover',
                onClick: actions.onOpenDiscover,
              })
            : nothing}
          ${state.canManage && state.hasProbeAllPort && actions.onProbeAll && customCount > 0
            ? uiButtonTpl({
                label: state.probingAll ? t('devicesPage.hub.probingAll') : t('devicesPage.hub.probeAllBtn'),
                variant: 'secondary',
                size: 'sm',
                focusKey: 'probe-all',
                disabled: Boolean(state.probingAll),
                onClick: actions.onProbeAll,
              })
            : nothing}
          ${state.hasRemoteAccessPort && actions.onOpenRemoteAccess
            ? uiButtonTpl({
                label: h.remote_access_active
                  ? t('devicesPage.hub.mobileConnectLive')
                  : t('devicesPage.hub.mobileConnectBtn'),
                variant: 'secondary',
                size: 'sm',
                focusKey: 'remote',
                onClick: actions.onOpenRemoteAccess,
              })
            : nothing}
          ${uiButtonTpl({
            label: t('devicesPage.colab.refresh'),
            variant: 'ghost',
            size: 'sm',
            focusKey: 'hub-refresh',
            onClick: actions.onRefresh,
          })}
          ${state.canManage
            ? uiButtonTpl({
                label: `+ ${t('devicesPage.hub.connectTitle')}`,
                variant: 'primary',
                size: 'sm',
                focusKey: 'add',
                onClick: actions.onOpenConnect,
              })
            : nothing}
        </div>
      </header>

      <div class="rh-command-strip">
        <nav class="rh-seg-bar" aria-label=${t('devicesPage.hub.pillarsAria')}>
          <button
            type="button"
            class=${state.category === 'all' ? 'rh-seg rh-seg--active' : 'rh-seg'}
            aria-pressed=${state.category === 'all' ? 'true' : 'false'}
            data-hub-all="true"
            @click=${() => actions.onSelectCategory('all')}
          >
            <span>${t('devicesPage.hub.cat.all')}</span>
            <span class="rh-seg__count">${hub.summary.total}</span>
          </button>
          ${HUB_CATEGORIES.map(cat => {
            const counts = hub.summary.by_category[cat] ?? { total: 0, online: 0, attention: 0 };
            const active = state.category === cat;
            return html`
              <button
                type="button"
                class=${active ? 'rh-seg rh-seg--active' : 'rh-seg'}
                aria-pressed=${active ? 'true' : 'false'}
                data-hub-pillar=${cat}
                @click=${() => actions.onSelectCategory(active ? 'all' : cat)}
              >
                <span>${categoryLabel(cat)}</span>
                <span class="rh-seg__count">${counts.online}/${counts.total}</span>
                ${counts.attention > 0 ? html`<span class="rh-seg__dot-warn" aria-hidden="true"></span>` : nothing}
              </button>
            `;
          })}
        </nav>

        <div class="rh-filter-row">
          <div class="rh-search">
            <span class="rh-search__icon" aria-hidden="true">
              ${svg`<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>`}
            </span>
            <input
              type="search"
              class="rh-search__input"
              data-focus-key="hub-search"
              .value=${state.query}
              placeholder=${t('devicesPage.hub.searchPlaceholder')}
              aria-label=${t('devicesPage.hub.searchPlaceholder')}
              @input=${(e: Event) => actions.onQueryChange((e.target as HTMLInputElement).value)}
            />
            ${state.query
              ? html`<button
                  type="button"
                  class="rh-search__clear"
                  aria-label=${t('devicesPage.hub.clearFilters')}
                  @click=${() => actions.onQueryChange('')}
                >×</button>`
              : nothing}
          </div>

          <div class="rh-status-pills" role="group" aria-label=${t('devicesPage.hub.categoryFilterAria')}>
            <button
              type="button"
              class="rh-pill-btn"
              aria-pressed=${state.statusFilter === 'all' ? 'true' : 'false'}
              @click=${() => actions.onSelectStatus('all')}
            >${t('memory.all')}</button>
            <button
              type="button"
              class="rh-pill-btn"
              aria-pressed=${state.statusFilter === 'online' ? 'true' : 'false'}
              @click=${() => actions.onSelectStatus('online')}
            >${t('devicesPage.hub.onlyOnline')}</button>
            ${hub.summary.attention > 0
              ? html`<button
                  type="button"
                  class="rh-pill-btn"
                  aria-pressed=${state.statusFilter === 'attention' ? 'true' : 'false'}
                  @click=${() => actions.onSelectStatus('attention')}
                >${t('devicesPage.hub.onlyAttention')} (${hub.summary.attention})</button>`
              : nothing}
            ${unconfiguredCount > 0
              ? html`<button
                  type="button"
                  class="rh-pill-btn"
                  aria-pressed=${state.statusFilter === 'unconfigured' ? 'true' : 'false'}
                  @click=${() => actions.onSelectStatus('unconfigured')}
                >${t('devicesPage.hub.onlyUnconfigured')} (${unconfiguredCount})</button>`
              : nothing}
            ${customCount > 0
              ? html`<button
                  type="button"
                  class="rh-pill-btn"
                  aria-pressed=${state.statusFilter === 'custom' ? 'true' : 'false'}
                  @click=${() => actions.onSelectStatus('custom')}
                >${t('devicesPage.hub.onlyCustom')} (${customCount})</button>`
              : nothing}
          </div>

          <div class="rh-highlights">
            ${(h.domestic_drives ?? 0) > 0
              ? html`<span class="rh-highlight rh-highlight--ok">${t('devicesPage.hub.domesticDrivesShort', { count: String(h.domestic_drives) })}</span>`
              : nothing}
            ${(h.free_models ?? 0) > 0
              ? html`<span class="rh-highlight rh-highlight--ok">${t('devicesPage.hub.freeModelsShort', { count: String(h.free_models) })}</span>`
              : nothing}
            ${(h.companion_credits ?? 0) > 0
              ? html`<span class="rh-highlight rh-highlight--ok">${t('devicesPage.hub.creditsShort', { count: String(h.companion_credits) })}</span>`
              : nothing}
            ${h.remote_access_active
              ? html`<span class="rh-highlight rh-highlight--ok">${t('devicesPage.remote.highlightLive')}</span>`
              : nothing}
            ${h.gdrive_connected
              ? html`<span class="rh-highlight rh-highlight--ok">${t('devicesPage.gdrive.highlightConnected')}</span>`
              : nothing}
            ${h.colab_connected
              ? html`<span class="rh-highlight rh-highlight--ok">${t('devicesPage.colab.allocatedReady')}</span>`
              : nothing}
            ${h.gpu_count > 0
              ? html`<span class="rh-highlight">${h.gpu_count} GPU</span>`
              : nothing}
            ${h.cloud_drives > 0
              ? html`<span class="rh-highlight">${t('devicesPage.dock.drivesShort', { count: String(h.cloud_drives) })}</span>`
              : nothing}
            ${(h.knowledge_sources ?? 0) > 0
              ? html`<span class="rh-highlight">${t('devicesPage.hub.knowledgeShort', { count: String(h.knowledge_sources) })}</span>`
              : nothing}
            ${(h.channels ?? 0) > 0
              ? html`<span class="rh-highlight">${t('devicesPage.hub.channelsShort', { count: String(h.channels) })}</span>`
              : nothing}
            <span class="rh-highlight rh-highlight--agent">${t('devicesPage.hub.agentAwareChip')}</span>
          </div>
        </div>
      </div>

      ${renderSupplyAtlas(hub, state, actions)}

      ${matched.length === 0
        ? uiEmptyStateTpl({
            title: t('devicesPage.hub.emptyTitle'),
            description: t('devicesPage.hub.emptyDesc'),
            action: state.query || state.category !== 'all' || state.statusFilter !== 'all'
              ? {
                  label: t('devicesPage.hub.clearFilters'),
                  onClick: () => {
                    actions.onSelectCategory('all');
                    actions.onSelectStatus('all');
                    actions.onQueryChange('');
                  },
                }
              : state.canManage
                ? {
                    label: `+ ${t('devicesPage.hub.connectTitle')}`,
                    onClick: actions.onOpenConnect,
                  }
                : undefined,
          })
        : html`
            <div class="rh-sections">
              ${groupedCategories.map(cat => {
                const sectionItems = matched.filter(item => item.category === cat);
                if (!sectionItems.length) return nothing;
                return html`
                  <section class="rh-section" data-hub-section=${cat}>
                    <header class="rh-section__head">
                      <h2 class="rh-section__title">${categoryLabel(cat)}</h2>
                      <span class="rh-section__count">${sectionItems.length}</span>
                    </header>
                    <div class="rh-grid">
                      ${sectionItems.map(item => renderCard(item, state, actions))}
                    </div>
                  </section>
                `;
              })}
            </div>
          `}
    </section>
  `;
}
