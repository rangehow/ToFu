/** Pure declarative `lit-html` view for the Unified Resource Hub surface (v4).
 *
 * Human-first redesign:
 *  - Executive Summary Strip (clickable Total / Online / Attention / Offline
 *    KPI filters + proportional health distribution bar + quiet capacity
 *    highlights computed server-side).
 *  - Four human-readable category pills (Compute & Hosts, Storage & Drives,
 *    Services & Tunnels, Devices) + clean search.
 *  - Calm 3-line scannable resource cards: (1) icon + name + single status pill,
 *    (2) 1-line plain-language localized capability summary, (3) 1 primary
 *    action + Details chevron opening the slide-over Inspector.
 *  - Collapsible Supply Atlas (quiet by default unless failover is active).
 */
import { html, nothing, svg, type TemplateResult } from 'lit-html';
import { t } from '../../i18n';
import { uiButtonTpl, uiEmptyStateTpl } from '../../ui/lit';
import {
  CLOUD_DRIVE_SUBTYPES, isAvailableStatus, needsAttentionStatus,
  type HubCategory, type HubHealthStatus, type HubResourceItem, type HubSnapshot,
  type ResourceCharter, type ResourceCharterPatchPayload, type ResourceOpportunity,
  type ResourceStrategy, type SupplyTier, type SupplyWaterfallTier,
} from '../../features/devices/hub-model';
import {
  HUB_UI_GROUPS, buildHighlightLines, classifyUiGroup, groupCountFor,
  humanSummaryLine, isOfflineStatus, isUiGroup, resolveHubStats,
  uiGroupForLegacyCategory, uiGroupLabel, type HubUiGroup,
} from './stats';

export type HubFilterCategory = 'all' | HubUiGroup | HubCategory;
export type HubFilterStatus = 'all' | 'online' | 'attention' | 'offline' | 'custom';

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
  hasCredentialsPort?: boolean;
  savingCharter?: boolean;
  resettingHealth?: boolean;
}

export interface ResourceHubViewActions {
  onBack(): void;
  onRefresh(): void;
  onOpenConnect(): void;
  onOpenCredentials?(): void;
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
    default: return String(category ?? '');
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
    default: return String(status ?? '');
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
    default: return String(tier ?? '');
  }
}

export function strategyLabel(strategy: ResourceStrategy): string {
  switch (strategy) {
    case 'free_first': return t('devicesPage.hub.strategy.freeFirst');
    case 'balanced': return t('devicesPage.hub.strategy.balanced');
    case 'quality_first': return t('devicesPage.hub.strategy.qualityFirst');
    case 'local_private': return t('devicesPage.hub.strategy.localPrivate');
    default: return String(strategy ?? '');
  }
}

const STRATEGIES: readonly ResourceStrategy[] = ['free_first', 'balanced', 'quality_first', 'local_private'];

function formatCooldownRemaining(cooledUntilMs: number | undefined, refNowMs: number): string | null {
  if (typeof cooledUntilMs !== 'number' || !Number.isFinite(cooledUntilMs)) return null;
  const remSec = Math.ceil((cooledUntilMs - refNowMs) / 1000);
  if (remSec <= 0) return null;
  if (remSec >= 3600) {
    const h = Math.floor(remSec / 3600);
    const m = Math.floor((remSec % 3600) / 60);
    return m > 0 ? `${h}h ${m}m` : `${h}h`;
  }
  if (remSec >= 60) {
    const m = Math.floor(remSec / 60);
    const s = remSec % 60;
    return s > 0 ? `${m}m ${s}s` : `${m}m`;
  }
  return `${remSec}s`;
}

function renderSupplyAtlas(
  hub: HubSnapshot,
  state: ResourceHubViewState,
  actions: ResourceHubViewActions,
): TemplateResult | typeof nothing {
  const waterfall: readonly SupplyWaterfallTier[] = hub.supply_waterfall ?? [];
  const visibleTiers = waterfall.filter(w => w.total > 0);
  const charter: ResourceCharter | undefined = hub.charter;
  const opportunities: readonly ResourceOpportunity[] = hub.opportunities ?? [];
  const resilience = hub.resilience ?? [];
  const cooledCount = resilience.length;

  if (!visibleTiers.length && !charter && !opportunities.length && !cooledCount) return nothing;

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

            ${cooledCount > 0
              ? html`
                  <div class="rh-resilience" data-hub-resilience-list="true">
                    ${resilience.slice(0, 8).map(rec => {
                      const remaining = formatCooldownRemaining(rec.cooled_until_ms, hub.generated_at_ms);
                      const recoveryNote = remaining
                        ? `~${remaining}`
                        : (rec.status === 'attention' || rec.status === 'evicted'
                            ? 'Until config update'
                            : '');
                      return html`
                        <div class=${`rh-resilience__item rh-resilience__item--${rec.status}`} data-resilience-supply-id=${rec.supply_id}>
                          <div class="rh-resilience__head">
                            <span class=${`rh-resilience__badge rh-resilience__badge--${rec.status}`}>${rec.status}</span>
                            <code class="rh-resilience__id">${rec.supply_id}</code>
                            ${rec.failure_class
                              ? html`<span class="rh-resilience__meta">${rec.failure_class}</span>`
                              : nothing}
                            ${recoveryNote
                              ? html`<span class="rh-resilience__meta rh-resilience__eta">${recoveryNote}</span>`
                              : nothing}
                          </div>
                          ${rec.detail
                            ? html`<span class="rh-resilience__detail">${rec.detail}</span>`
                            : nothing}
                        </div>
                      `;
                    })}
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
    return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 2L2 7l10 5 10-5-10-5z"/><path d="M2 17l10 5 10-5"/><path d="M2 12l10 5 10-5"/></svg>`;
  }
  if (subtype === 'remote_access') {
    return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="5" y="2" width="14" height="20" rx="2"/><path d="M12 18h.01"/></svg>`;
  }
  if (subtype === 'channel' || subtype.startsWith('channel_')) {
    return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/></svg>`;
  }
  if (DATABASE_SUBTYPES.has(subtype)) {
    return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>`;
  }
  if (CLOUD_DRIVE_SUBTYPES.has(subtype)) {
    return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/></svg>`;
  }
  switch (category) {
    case 'nodes':
      return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/></svg>`;
    case 'compute':
      return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="4" y="4" width="16" height="16" rx="2"/><rect x="9" y="9" width="6" height="6"/><path d="M9 1v3M15 1v3M9 20v3M15 20v3M20 9h3M20 14h3M1 9h3M1 14h3"/></svg>`;
    case 'storage':
      return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>`;
    case 'knowledge':
      return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 19.5v-15A2.5 2.5 0 0 1 6.5 2H20v20H6.5a2.5 2.5 0 0 1 0-5H20"/></svg>`;
    case 'network':
      return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="10"/><path d="M2 12h20M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>`;
    case 'subscriptions':
      return svg`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/></svg>`;
  }
}

interface CardPrimaryAction {
  label: string;
  variant: 'primary' | 'secondary';
  disabled?: boolean;
  onClick: () => void;
}

function resolvePrimaryAction(
  item: HubResourceItem,
  state: ResourceHubViewState,
  actions: ResourceHubViewActions,
  probing: boolean,
  deleting: boolean,
): CardPrimaryAction {
  const kind = item.action?.kind;
  switch (kind) {
    case 'open_colab':
      return {
        label: item.status === 'online'
          ? t('devicesPage.hub.actionManageColab')
          : t('devicesPage.hub.actionConnectColab'),
        variant: 'primary',
        onClick: () => actions.onPrimaryAction(item),
      };
    case 'open_gdrive':
      return {
        label: item.status === 'online'
          ? t('devicesPage.hub.actionBrowseGdrive')
          : t('devicesPage.hub.actionConnectGdrive'),
        variant: 'primary',
        onClick: () => actions.onPrimaryAction(item),
      };
    case 'browse_drive':
      return {
        label: t('devicesPage.hub.actionBrowseDrive'),
        variant: 'primary',
        onClick: () => actions.onPrimaryAction(item),
      };
    case 'open_remote_access':
      return {
        label: item.status === 'online'
          ? t('devicesPage.hub.actionManageRemote')
          : t('devicesPage.hub.actionSetupRemote'),
        variant: 'primary',
        onClick: () => actions.onPrimaryAction(item),
      };
    case 'open_device':
      return {
        label: t('devicesPage.hub.actionOpenDevice'),
        variant: 'secondary',
        onClick: () => actions.onPrimaryAction(item),
      };
    case 'observe_node':
      return {
        label: t('devicesPage.observations.open'),
        variant: 'secondary',
        onClick: () => actions.onPrimaryAction(item),
      };
    case 'open_settings_tab':
      return {
        label: t('devicesPage.hub.actionConfigure'),
        variant: 'secondary',
        onClick: () => actions.onPrimaryAction(item),
      };
    default:
      if (item.managed && state.canManage) {
        return {
          label: probing ? t('devicesPage.hub.probing') : t('devicesPage.hub.actionProbe'),
          variant: 'secondary',
          disabled: probing || deleting,
          onClick: () => actions.onProbeItem(item),
        };
      }
      return {
        label: t('devicesPage.resources.openInChat'),
        variant: 'secondary',
        onClick: () => actions.onAskChat(item),
      };
  }
}

function filterItems(state: ResourceHubViewState): HubResourceItem[] {
  const q = state.query.trim().toLocaleLowerCase();
  return state.hub.items.filter(item => {
    if (state.category !== 'all') {
      if (isUiGroup(state.category)) {
        if (classifyUiGroup(item) !== state.category) return false;
      } else if (item.category !== state.category) {
        return false;
      }
    }
    if (state.statusFilter === 'online' && !isAvailableStatus(item.status)) return false;
    if (state.statusFilter === 'attention' && !needsAttentionStatus(item.status)) return false;
    if (state.statusFilter === 'offline' && !isOfflineStatus(item.status)) return false;
    if (state.statusFilter === 'custom' && !item.managed) return false;
    if (!q) return true;
    return [
      item.name,
      item.id,
      item.subtype,
      item.summary,
      humanSummaryLine(item),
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

/** Scannable 3-line resource card:
 *  Line 1: Category icon + Resource name + single status pill
 *  Line 2: 1-line plain-language localized capability summary
 *  Line 3: 1 primary action button + Details chevron opening slide-over Inspector
 */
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
  const primary = resolvePrimaryAction(item, state, actions, probing, deleting);
  const summaryLine = humanSummaryLine(item);
  const statusText = isPaused ? t('devicesPage.hub.badgePaused') : statusLabel(item.status);
  const uiGroup = classifyUiGroup(item);

  return html`
    <article
      class=${cardClass}
      data-resource-id=${item.id}
      data-resource-category=${item.category}
      data-resource-group=${uiGroup}
      data-resource-subtype=${item.subtype}
    >
      <div class="rh-card__head">
        <span class=${`rh-card__icon rh-card__icon--${item.category}`}>
          ${categoryIcon(item.category, item.subtype)}
        </span>
        <h3 class="rh-card__name" title=${item.name}>${item.name}</h3>
        <span class="rh-card__status" data-status=${isPaused ? 'offline' : item.status}>
          <span class=${`rh-status-dot rh-status-dot--${isPaused ? 'offline' : item.status}`} aria-hidden="true"></span>
          <span>${statusText}</span>
        </span>
      </div>

      <p class="rh-card__summary" title=${summaryLine}>${summaryLine}</p>

      <div class="rh-card__footer">
        ${uiButtonTpl({
          label: primary.label,
          variant: primary.variant,
          size: 'sm',
          disabled: Boolean(primary.disabled),
          onClick: primary.onClick,
        })}
        <button
          type="button"
          class="rh-card__inspect-btn"
          data-hub-inspect="true"
          title=${t('devicesPage.hub.actionDetails')}
          ?disabled=${deleting}
          @click=${() => actions.onInspectItem(item)}
        >
          <span>${t('devicesPage.hub.actionInspect')}</span>
          ${svg`<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m9 18 6-6-6-6"/></svg>`}
        </button>
      </div>
    </article>
  `;
}

export function renderResourceHubView(
  state: ResourceHubViewState,
  actions: ResourceHubViewActions,
): TemplateResult {
  const { hub } = state;
  const stats = resolveHubStats(hub);
  const matched = filterItems(state);
  const h = hub.summary.highlights;
  const customCount = hub.items.filter(item => item.managed).length;
  const highlightLines = buildHighlightLines(stats, h);

  const total = stats.total;
  const onlinePct = total > 0 ? Math.round((stats.by_health.online / total) * 100) : 0;
  const attentionPct = total > 0 ? Math.round((stats.by_health.attention / total) * 100) : 0;
  const offlinePct = total > 0 ? Math.max(0, 100 - onlinePct - attentionPct) : 0;

  const activeGroup: HubUiGroup | null = state.category === 'all'
    ? null
    : isUiGroup(state.category)
      ? state.category
      : uiGroupForLegacyCategory(state.category);
  const legacyCategoryFilter: HubCategory | null = state.category !== 'all' && !isUiGroup(state.category)
    ? state.category
    : null;

  const visibleGroups: readonly HubUiGroup[] = state.category === 'all'
    ? HUB_UI_GROUPS.filter(group => matched.some(item => classifyUiGroup(item) === group))
    : activeGroup
      ? [activeGroup]
      : [];

  const syncClass = state.disconnected
    ? 'rh-sync-pill rh-sync-pill--off'
    : state.stale
      ? 'rh-sync-pill rh-sync-pill--warn'
      : 'rh-sync-pill';

  const toggleHealthFilter = (target: 'online' | 'attention' | 'offline') => {
    actions.onSelectStatus(state.statusFilter === target ? 'all' : target);
  };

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
          <span class=${syncClass} title=${state.syncedLabel}>
            <span class="rh-sync-pill__dot" aria-hidden="true"></span>
            <span>${t('devicesPage.dock.readySummary', { online: String(stats.by_health.online), total: String(stats.total) })}</span>
          </span>
        </div>
        <div class="rh-topbar__right">
          ${state.hasCredentialsPort && actions.onOpenCredentials
            ? uiButtonTpl({
                label: (hub.credentials?.length ?? 0) > 0
                  ? t('devicesPage.hub.credentials.topbarBtnCount', { count: String(hub.credentials!.length) })
                  : t('devicesPage.hub.credentials.topbarBtn'),
                variant: 'secondary',
                size: 'sm',
                focusKey: 'credentials',
                onClick: actions.onOpenCredentials,
              })
            : nothing}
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
                label: stats.highlights.remote_access_active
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

      <section class="rh-summary" aria-label=${t('devicesPage.hub.statsAria')} data-hub-summary="true">
        <div class="rh-kpi-grid" role="group" aria-label=${t('devicesPage.hub.categoryFilterAria')}>
          <button
            type="button"
            class=${state.statusFilter === 'all' ? 'rh-kpi rh-kpi--active' : 'rh-kpi'}
            aria-pressed=${state.statusFilter === 'all' ? 'true' : 'false'}
            data-hub-kpi="all"
            title=${t('memory.all')}
            @click=${() => actions.onSelectStatus('all')}
          >
            <span class="rh-kpi__label">${t('devicesPage.hub.kpiTotal')}</span>
            <strong class="rh-kpi__value">${stats.total}</strong>
          </button>

          <button
            type="button"
            class=${state.statusFilter === 'online' ? 'rh-kpi rh-kpi--ok rh-kpi--active' : 'rh-kpi rh-kpi--ok'}
            aria-pressed=${state.statusFilter === 'online' ? 'true' : 'false'}
            data-hub-kpi="online"
            title=${t('devicesPage.hub.onlyOnline')}
            @click=${() => toggleHealthFilter('online')}
          >
            <span class="rh-kpi__label">
              <span class="rh-status-dot rh-status-dot--online" aria-hidden="true"></span>
              <span>${t('devicesPage.hub.kpiOnline')}</span>
            </span>
            <strong class="rh-kpi__value">${stats.by_health.online}</strong>
          </button>

          <button
            type="button"
            class=${state.statusFilter === 'attention' ? 'rh-kpi rh-kpi--warn rh-kpi--active' : 'rh-kpi rh-kpi--warn'}
            aria-pressed=${state.statusFilter === 'attention' ? 'true' : 'false'}
            data-hub-kpi="attention"
            title=${t('devicesPage.hub.onlyAttention')}
            @click=${() => toggleHealthFilter('attention')}
          >
            <span class="rh-kpi__label">
              <span class="rh-status-dot rh-status-dot--attention" aria-hidden="true"></span>
              <span>${t('devicesPage.hub.kpiAttention')}</span>
            </span>
            <strong class="rh-kpi__value">${stats.by_health.attention}</strong>
          </button>

          <button
            type="button"
            class=${state.statusFilter === 'offline' ? 'rh-kpi rh-kpi--off rh-kpi--active' : 'rh-kpi rh-kpi--off'}
            aria-pressed=${state.statusFilter === 'offline' ? 'true' : 'false'}
            data-hub-kpi="offline"
            title=${stats.by_health.unconfigured > 0
              ? `${t('devicesPage.hub.kpiOffline')} · ${t('devicesPage.hub.onlyUnconfigured')} (${stats.by_health.unconfigured})`
              : t('devicesPage.hub.kpiOffline')}
            @click=${() => toggleHealthFilter('offline')}
          >
            <span class="rh-kpi__label">
              <span class="rh-status-dot rh-status-dot--offline" aria-hidden="true"></span>
              <span>${t('devicesPage.hub.kpiOffline')}</span>
            </span>
            <strong class="rh-kpi__value">${stats.by_health.offline}</strong>
          </button>
        </div>

        ${total > 0
          ? html`
              <div
                class="rh-health-bar"
                data-hub-health-bar="true"
                role="img"
                aria-label=${t('devicesPage.hub.distributionAria', {
                  online: String(stats.by_health.online),
                  attention: String(stats.by_health.attention),
                  offline: String(stats.by_health.offline),
                })}
              >
                ${onlinePct > 0
                  ? html`<span class="rh-health-bar__seg rh-health-bar__seg--ok" style=${`width:${onlinePct}%`}></span>`
                  : nothing}
                ${attentionPct > 0
                  ? html`<span class="rh-health-bar__seg rh-health-bar__seg--warn" style=${`width:${attentionPct}%`}></span>`
                  : nothing}
                ${offlinePct > 0
                  ? html`<span class="rh-health-bar__seg rh-health-bar__seg--off" style=${`width:${offlinePct}%`}></span>`
                  : nothing}
              </div>
            `
          : nothing}

        ${highlightLines.length > 0
          ? html`
              <div class="rh-summary__highlights" data-hub-highlights="true">
                ${highlightLines.map((line, idx) => html`
                  ${idx > 0 ? html`<span class="rh-summary__sep" aria-hidden="true">·</span>` : nothing}
                  <span class="rh-summary__hl-item">${line}</span>
                `)}
              </div>
            `
          : nothing}
      </section>

      <div class="rh-toolbar">
        <nav class="rh-seg-bar" aria-label=${t('devicesPage.hub.pillarsAria')}>
          <button
            type="button"
            class=${state.category === 'all' ? 'rh-seg rh-seg--active' : 'rh-seg'}
            aria-pressed=${state.category === 'all' ? 'true' : 'false'}
            data-hub-all="true"
            @click=${() => actions.onSelectCategory('all')}
          >
            <span>${t('devicesPage.hub.cat.all')}</span>
            <span class="rh-seg__count">${stats.total}</span>
          </button>
          ${HUB_UI_GROUPS.map(group => {
            const counts = groupCountFor(stats, group);
            const active = activeGroup === group;
            return html`
              <button
                type="button"
                class=${active ? 'rh-seg rh-seg--active' : 'rh-seg'}
                aria-pressed=${active ? 'true' : 'false'}
                data-hub-group=${group}
                @click=${() => actions.onSelectCategory(state.category === group ? 'all' : group)}
              >
                <span>${uiGroupLabel(group)}</span>
                <span class="rh-seg__count">${counts.total}</span>
                ${counts.attention > 0 ? html`<span class="rh-seg__dot-warn" aria-hidden="true"></span>` : nothing}
              </button>
            `;
          })}
        </nav>

        <div class="rh-toolbar__right">
          ${legacyCategoryFilter
            ? html`
                <button
                  type="button"
                  class="rh-pill-btn rh-pill-btn--active"
                  data-hub-subfilter=${legacyCategoryFilter}
                  @click=${() => actions.onSelectCategory('all')}
                >${categoryLabel(legacyCategoryFilter)} ×</button>
              `
            : nothing}
          ${customCount > 0
            ? html`
                <button
                  type="button"
                  class=${state.statusFilter === 'custom' ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn'}
                  aria-pressed=${state.statusFilter === 'custom' ? 'true' : 'false'}
                  data-hub-filter="custom"
                  @click=${() => actions.onSelectStatus(state.statusFilter === 'custom' ? 'all' : 'custom')}
                >${t('devicesPage.hub.onlyCustom')} (${customCount})</button>
              `
            : nothing}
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
        </div>
      </div>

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
              ${visibleGroups.map(group => {
                const sectionItems = matched.filter(item => classifyUiGroup(item) === group);
                if (!sectionItems.length) return nothing;
                const heading = legacyCategoryFilter ? categoryLabel(legacyCategoryFilter) : uiGroupLabel(group);
                return html`
                  <section class="rh-section" data-hub-section=${group}>
                    <header class="rh-section__head">
                      <h2 class="rh-section__title">${heading}</h2>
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

      ${renderSupplyAtlas(hub, state, actions)}
    </section>
  `;
}
