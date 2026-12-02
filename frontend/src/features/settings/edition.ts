/** Settings → Edition & License panel owner.
 *
 * Reads live owner-scoped commercial entitlements from the pure-Rust
 * `tofu-front-host` `/api/v4/licensing/*` routes, supports instant offline
 * Ed25519 license activation/deactivation, USD/CNY pricing switch, and live
 * 10-feature capability matrix rendering. Lives strictly inside the lazy
 * `settings` chunk (zero first-paint bundle impact).
 */

import { apiTransport, ApiError } from '../../api/transport';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import {
  createLicensingEndpoints,
  type AccessDecision,
  type CommercialTier,
  type DeliverableLedgerSummary,
  type DeviceSeatSummary,
  type LicensingStatusResponse,
  type PlanCatalogEntry,
  type StudioCertificate,
} from '../../api/endpoint-registry/licensing';
import { resolveBrowserWorkstationIdentity } from '../licensing/upgrade-gate';
import { featureRegistry } from '../../feature-registry';
import { _i18nLang, t } from '../../i18n';
import { createButton } from '../../ui';

type Currency = 'usd' | 'cny';

const TOKEN_PATTERN = /^tofu\.license\.v1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/;

const FEATURE_LABELS = [
  ['paper_studio_clean_export', 'settings.editionFeatPaper'] as const,
  ['pdf_relayout_full_export', 'settings.editionFeatPdf'] as const,
  ['slides_morph_clean_export', 'settings.editionFeatSlides'] as const,
  ['motion_video_hd_export', 'settings.editionFeatVideo'] as const,
  ['office_world_full', 'settings.editionFeatOffice'] as const,
  ['cloud_channel_relay', 'settings.editionFeatRelay'] as const,
  ['multi_subscription_overflow', 'settings.editionFeatOverflow'] as const,
  ['resource_fabric_cluster', 'settings.editionFeatFabric'] as const,
  ['team_private_overlay', 'settings.editionFeatOverlay'] as const,
  ['priority_support', 'settings.editionFeatSupport'] as const,
];

const FALLBACK_PLANS: readonly PlanCatalogEntry[] = [
  {
    tier: 'community',
    priceUsdMonthly: 0,
    priceUsdYearly: 0,
    priceCnyMonthly: 0,
    priceCnyYearly: 0,
    maxDevices: 1,
    seats: 1,
    recommended: false,
  },
  {
    tier: 'pro',
    priceUsdMonthly: 29,
    priceUsdYearly: 199,
    priceCnyMonthly: 129,
    priceCnyYearly: 899,
    earlyBirdUsd: 199,
    earlyBirdCny: 799,
    maxDevices: 5,
    seats: 1,
    recommended: true,
  },
  {
    tier: 'lab',
    priceUsdMonthly: null,
    priceUsdYearly: 2900,
    priceCnyMonthly: null,
    priceCnyYearly: 19800,
    maxDevices: null,
    seats: 25,
    recommended: false,
  },
];

const FALLBACK_COMMUNITY: LicensingStatusResponse = {
  schema: 'tofu.commercial-entitlements/v1',
  tier: 'community',
  status: 'community_default',
  subject: { owner_user_id: 'local' },
  seats: 1,
  max_devices: 1,
  has_stored_license: false,
  trusted_keys_configured: 0,
  features: {
    paper_studio_clean_export: {
      verdict: 'preview_only',
      preview_limit: 'Full audit summary + first 3 pages preview',
      upgrade_tier: 'pro',
      reason: 'Upgrade to Pro',
    },
    pdf_relayout_full_export: {
      verdict: 'preview_only',
      preview_limit: 'First 3 pages layout-preserved preview',
      upgrade_tier: 'pro',
      reason: 'Upgrade to Pro',
    },
    slides_morph_clean_export: {
      verdict: 'preview_only',
      preview_limit: 'Watermarked PPTX preview export',
      upgrade_tier: 'pro',
      reason: 'Upgrade to Pro',
    },
    motion_video_hd_export: {
      verdict: 'preview_only',
      preview_limit: '720p watermarked preview video',
      upgrade_tier: 'pro',
      reason: 'Upgrade to Pro',
    },
    office_world_full: {
      verdict: 'preview_only',
      preview_limit: 'Standard single-room studio view',
      upgrade_tier: 'pro',
      reason: 'Upgrade to Pro',
    },
    cloud_channel_relay: { verdict: 'requires_upgrade', required_tier: 'pro', reason: 'Pro' },
    multi_subscription_overflow: { verdict: 'requires_upgrade', required_tier: 'pro', reason: 'Pro' },
    resource_fabric_cluster: { verdict: 'requires_upgrade', required_tier: 'pro', reason: 'Pro' },
    team_private_overlay: { verdict: 'requires_upgrade', required_tier: 'lab', reason: 'Lab' },
    priority_support: { verdict: 'requires_upgrade', required_tier: 'lab', reason: 'Lab' },
  },
  plans: [...FALLBACK_PLANS],
};

export interface EditionControllerPorts {
  status(options?: { signal?: AbortSignal }): Promise<LicensingStatusResponse>;
  activate(token: string): Promise<LicensingStatusResponse>;
  deactivate(): Promise<LicensingStatusResponse>;
  devices?(options?: { signal?: AbortSignal }): Promise<DeviceSeatSummary>;
  registerDevice?(payload: { device_id: string; label?: string; platform?: string }): Promise<DeviceSeatSummary>;
  revokeDevice?(deviceId: string): Promise<DeviceSeatSummary>;
  ledger?(options?: { signal?: AbortSignal }): Promise<DeliverableLedgerSummary>;
  certificate?(options?: { signal?: AbortSignal }): Promise<StudioCertificate>;
}

function defaultPorts(): EditionControllerPorts {
  return createLicensingEndpoints(
    createEndpointPorts(apiTransport, () => document.documentElement.lang || _i18nLang || 'zh'),
  );
}

function tierDisplayName(tier: CommercialTier): string {
  switch (tier) {
    case 'pro':
      return t('settings.editionTierPro');
    case 'lab':
      return t('settings.editionTierLab');
    case 'enterprise':
      return t('settings.editionTierEnterprise');
    default:
      return t('settings.editionTierCommunity');
  }
}

function formatDate(unixSeconds: number | null | undefined): string {
  if (!unixSeconds || unixSeconds <= 0) return t('settings.editionPerpetual');
  try {
    return new Date(unixSeconds * 1000).toLocaleDateString(
      document.documentElement.lang || _i18nLang || undefined,
      { year: 'numeric', month: 'short', day: 'numeric' },
    );
  } catch {
    return String(unixSeconds);
  }
}

function el(id: string, doc: Document): HTMLElement | null {
  return doc.getElementById(id);
}

export function createEditionPanelController(
  ports: EditionControllerPorts = defaultPorts(),
  doc: Document = document,
) {
  let currency: Currency = (_i18nLang || doc.documentElement.lang || 'zh').startsWith('zh') ? 'cny' : 'usd';
  let current: LicensingStatusResponse = FALLBACK_COMMUNITY;
  let currentDevices: DeviceSeatSummary | null = null;
  let currentLedger: DeliverableLedgerSummary | null = null;
  let quoteSeats = 25;
  let quoteYears = 1;
  let controller: AbortController | null = null;
  let busy = false;
  let deviceBusy = false;
  let wired = false;

  function setFeedback(tone: 'ok' | 'error' | null, message = ''): void {
    const node = el('edFeedback', doc);
    if (!node) return;
    if (!tone || !message) {
      node.hidden = true;
      node.textContent = '';
      delete node.dataset.tone;
      return;
    }
    node.hidden = false;
    node.dataset.tone = tone;
    node.textContent = message;
  }

  function renderCurrencyToggle(): void {
    const host = el('edCurrencyToggle', doc);
    if (!host) return;
    host.replaceChildren();
    for (const [code, label] of [['usd', 'USD ($)'], ['cny', 'CNY (¥)']] as const) {
      const btn = doc.createElement('button');
      btn.type = 'button';
      btn.className = 'ed-currency-btn';
      btn.setAttribute('role', 'radio');
      btn.setAttribute('aria-checked', String(currency === code));
      btn.dataset.currency = code;
      btn.textContent = label;
      btn.onclick = () => {
        currency = code;
        renderCurrencyToggle();
        renderPlans();
        renderLabQuote();
      };
      host.append(btn);
    }
  }

  function renderHero(): void {
    const card = el('edHeroCard', doc);
    const tierEl = el('edTierName', doc);
    const sealEl = el('edStatusSeal', doc);
    const summaryEl = el('edTierSummary', doc);
    const statsEl = el('edStatsStrip', doc);
    const runwayEl = el('edRunway', doc);
    const runwayFill = el('edRunwayFill', doc);
    const runwayLabel = el('edRunwayLabel', doc);
    const actionsEl = el('edHeroActions', doc);
    if (!card || !tierEl || !sealEl || !summaryEl || !statsEl) return;

    card.dataset.tier = current.tier;
    tierEl.textContent = tierDisplayName(current.tier);

    let sealTone = 'default';
    let sealText = t('settings.editionStatusCommunity');
    if (current.status === 'active') {
      sealTone = 'active';
      sealText = t('settings.editionStatusActive');
    } else if (current.status === 'grace_period') {
      sealTone = 'grace';
      sealText = t('settings.editionStatusGrace');
    } else if (
      current.status === 'expired' ||
      current.status === 'invalid_signature' ||
      current.status === 'revoked' ||
      current.status === 'malformed'
    ) {
      sealTone = 'error';
      sealText = t('settings.editionStatusInvalid');
    }
    sealEl.dataset.tone = sealTone;
    sealEl.textContent = sealText;

    summaryEl.textContent =
      current.tier === 'community'
        ? t('settings.editionSummaryCommunity')
        : t('settings.editionSummaryPaid');

    const devicesLabel =
      current.max_devices == null
        ? t('settings.editionUnlimited')
        : String(current.max_devices);
    const stats: readonly [string, string][] = [
      [t('settings.editionStatSeats'), String(current.seats || 1)],
      [t('settings.editionStatDevices'), devicesLabel],
      [t('settings.editionStatExpires'), formatDate(current.expires_at)],
      [t('settings.editionStatKey'), current.key_id || '—'],
    ];
    statsEl.replaceChildren();
    for (const [label, value] of stats) {
      const box = doc.createElement('div');
      box.className = 'ed-stat';
      const dt = doc.createElement('dt');
      dt.textContent = label;
      const dd = doc.createElement('dd');
      dd.textContent = value;
      box.append(dt, dd);
      statsEl.append(box);
    }

    if (runwayEl && runwayFill && runwayLabel) {
      if (current.issued_at && current.expires_at && current.expires_at > current.issued_at) {
        const now = Math.floor(Date.now() / 1000);
        const total = current.expires_at - current.issued_at;
        const remaining = Math.max(0, current.expires_at - now);
        const pct = Math.max(4, Math.min(100, Math.round((remaining / total) * 100)));
        const daysLeft = Math.ceil(remaining / 86_400);
        runwayEl.hidden = false;
        runwayFill.style.width = `${pct}%`;
        runwayLabel.textContent = t('settings.editionDaysLeft', { days: daysLeft });
      } else {
        runwayEl.hidden = true;
      }
    }

    if (actionsEl) {
      actionsEl.replaceChildren();
      const refreshBtn = createButton(
        {
          label: t('settings.editionRefresh'),
          size: 'sm',
          variant: 'secondary',
          onClick: () => {
            void refresh();
          },
        },
        doc,
      );
      actionsEl.append(refreshBtn);
    }
  }

  function renderVaultControls(): void {
    const host = el('edVaultControls', doc);
    if (!host) return;
    host.replaceChildren();

    if (current.has_stored_license) {
      const removeBtn = createButton(
        {
          label: t('settings.editionDeactivate'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            void handleDeactivate();
          },
        },
        doc,
      );
      removeBtn.disabled = busy;
      removeBtn.dataset.editionDeactivate = '';
      host.append(removeBtn);
    }

    const activateBtn = createButton(
      {
        label: busy ? t('settings.editionActivating') : t('settings.editionActivate'),
        size: 'sm',
        variant: 'primary',
        onClick: () => {
          void handleActivate();
        },
      },
      doc,
    );
    activateBtn.disabled = busy;
    activateBtn.dataset.editionActivate = '';
    host.append(activateBtn);
  }

  function renderPlans(): void {
    const grid = el('edPlansGrid', doc);
    if (!grid) return;
    const plans = current.plans?.length ? current.plans : FALLBACK_PLANS;
    grid.replaceChildren();

    for (const plan of plans) {
      const card = doc.createElement('article');
      card.className = 'ed-plan-card';
      const isCurrent = current.tier === plan.tier;
      card.dataset.tier = plan.tier;
      card.dataset.featured = String(plan.recommended);
      card.dataset.current = String(isCurrent);

      const top = doc.createElement('div');
      top.className = 'ed-plan-top';
      const name = doc.createElement('span');
      name.className = 'ed-plan-name';
      name.textContent = tierDisplayName(plan.tier);
      top.append(name);

      if (isCurrent || plan.recommended) {
        const pill = doc.createElement('span');
        pill.className = 'ed-plan-pill';
        pill.dataset.current = String(isCurrent);
        pill.textContent = isCurrent
          ? t('settings.editionBadgeCurrent')
          : t('settings.editionBadgeRecommended');
        top.append(pill);
      }

      const price = doc.createElement('div');
      price.className = 'ed-plan-price';
      const cadence = doc.createElement('div');
      cadence.className = 'ed-plan-cadence';

      if (plan.tier === 'community') {
        price.textContent = currency === 'cny' ? '¥0' : '$0';
        cadence.textContent = t('settings.editionPlanCommunitySub');
      } else if (plan.tier === 'pro') {
        price.textContent =
          currency === 'cny'
            ? `¥${plan.priceCnyMonthly ?? 129}`
            : `$${plan.priceUsdMonthly ?? 29}`;
        cadence.textContent =
          currency === 'cny'
            ? t('settings.editionPlanProSubCny')
            : t('settings.editionPlanProSubUsd');
      } else {
        price.textContent =
          currency === 'cny'
            ? `¥${(plan.priceCnyYearly ?? 19800).toLocaleString()}`
            : `$${(plan.priceUsdYearly ?? 2900).toLocaleString()}`;
        cadence.textContent = t('settings.editionPlanLabSub');
      }

      const list = doc.createElement('ul');
      list.className = 'ed-plan-points';
      const bulletKeys =
        plan.tier === 'community'
          ? (['settings.editionBulletCommunity1', 'settings.editionBulletCommunity2'] as const)
          : plan.tier === 'pro'
            ? (['settings.editionBulletPro1', 'settings.editionBulletPro2', 'settings.editionBulletPro3'] as const)
            : (['settings.editionBulletLab1', 'settings.editionBulletLab2', 'settings.editionBulletLab3'] as const);
      for (const key of bulletKeys) {
        const li = doc.createElement('li');
        li.textContent = t(key);
        list.append(li);
      }

      const headWrap = doc.createElement('div');
      headWrap.append(top, price, cadence, list);
      card.append(headWrap);
      grid.append(card);
    }
  }

  function renderMatrix(): void {
    const grid = el('edMatrixGrid', doc);
    if (!grid) return;
    grid.replaceChildren();

    for (const [featureId, labelKey] of FEATURE_LABELS) {
      const decision: AccessDecision = current.features?.[featureId] ?? {
        verdict: 'requires_upgrade',
        required_tier: 'pro',
        reason: 'Upgrade required',
      };
      const row = doc.createElement('div');
      row.className = 'ed-feature-row';
      row.dataset.feature = featureId;

      const copy = doc.createElement('div');
      copy.className = 'ed-feature-copy';
      const title = doc.createElement('span');
      title.className = 'ed-feature-name';
      title.textContent = t(labelKey);
      const detail = doc.createElement('span');
      detail.className = 'ed-feature-detail';
      if (decision.verdict === 'allowed') {
        detail.textContent = t('settings.editionDetailUnlocked');
      } else if (decision.verdict === 'preview_only') {
        detail.textContent = decision.preview_limit;
      } else {
        detail.textContent = decision.reason;
      }
      copy.append(title, detail);

      const badge = doc.createElement('span');
      badge.className = 'ed-verdict';
      badge.dataset.verdict = decision.verdict;
      if (decision.verdict === 'allowed') {
        badge.textContent = t('settings.editionVerdictUnlocked');
      } else if (decision.verdict === 'preview_only') {
        badge.textContent = t('settings.editionVerdictPreview');
      } else {
        badge.textContent = tierDisplayName(decision.required_tier);
      }

      row.append(copy, badge);
      grid.append(row);
    }
  }

  async function copyTextSafe(text: string): Promise<boolean> {
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
        return true;
      }
    } catch {
      // Fallback below
    }
    return false;
  }

  function renderLedger(): void {
    const kpis = el('edLedgerKpis', doc);
    const list = el('edReceiptsList', doc);
    const certAction = el('edCertAction', doc);
    if (!kpis || !list) return;

    const summary: DeliverableLedgerSummary = currentLedger ?? {
      owner_user_id: current.subject?.owner_user_id || 'local',
      total_exports: 0,
      clean_exports: 0,
      preview_exports: 0,
      upgrade_prompts: 0,
      by_kind: {},
      recent: [],
    };

    kpis.replaceChildren();
    const cells: Array<[string, string]> = [
      [t('settings.editionKpiTotal'), String(summary.total_exports)],
      [t('settings.editionKpiClean'), String(summary.clean_exports)],
      [t('settings.editionKpiPreview'), String(summary.preview_exports)],
    ];
    for (const [label, value] of cells) {
      const box = doc.createElement('div');
      box.className = 'ed-kpi-cell';
      const dt = doc.createElement('dt');
      dt.textContent = label;
      const dd = doc.createElement('dd');
      dd.textContent = value;
      box.append(dt, dd);
      kpis.append(box);
    }

    if (certAction) {
      certAction.replaceChildren();
      if (ports.certificate) {
        const copyCertBtn = createButton(
          {
            label: t('settings.editionCopyCert'),
            variant: 'secondary',
            size: 'sm',
            onClick: () => {
              void handleCopyCertificate();
            },
          },
          doc,
        );
        copyCertBtn.dataset.editionCopyCert = 'true';
        certAction.append(copyCertBtn);
      }
    }

    list.replaceChildren();
    if (!summary.recent.length) {
      const empty = doc.createElement('p');
      empty.className = 'ed-empty-note';
      empty.textContent = t('settings.editionLedgerEmpty');
      list.append(empty);
      return;
    }

    for (const item of summary.recent.slice(0, 4)) {
      const row = doc.createElement('div');
      row.className = 'ed-receipt-row';
      const meta = doc.createElement('div');
      meta.className = 'ed-row-meta';
      const title = doc.createElement('span');
      title.className = 'ed-row-title';
      title.textContent = item.title;
      const sub = doc.createElement('span');
      sub.className = 'ed-row-sub';
      sub.textContent = `${item.kind} · #${item.receipt_sha256.slice(0, 10)}`;
      meta.append(title, sub);

      const badge = doc.createElement('span');
      badge.className = 'ed-verdict';
      badge.dataset.verdict = item.mode === 'clean_export' ? 'allowed' : 'preview_only';
      badge.textContent = item.mode === 'clean_export'
        ? t('settings.editionVerdictUnlocked')
        : t('settings.editionVerdictPreview');
      row.append(meta, badge);
      list.append(row);
    }
  }

  function renderDevices(): void {
    const meter = el('edSeatMeter', doc);
    const list = el('edDevicesList', doc);
    const enrollHost = el('edDeviceEnrollAction', doc);
    if (!meter || !list) return;

    const summary: DeviceSeatSummary = currentDevices ?? {
      owner_user_id: current.subject?.owner_user_id || 'local',
      tier: current.tier,
      max_devices: current.max_devices ?? null,
      used_devices: 0,
      remaining_devices: current.max_devices ?? null,
      devices: [],
    };

    meter.replaceChildren();
    const label = doc.createElement('span');
    label.textContent = summary.max_devices === null
      ? t('settings.editionSeatsUnlimited', { used: String(summary.used_devices) })
      : t('settings.editionSeatsCount', {
          used: String(summary.used_devices),
          max: String(summary.max_devices),
        });
    meter.append(label);

    if (summary.max_devices !== null && summary.max_devices <= 10) {
      const dots = doc.createElement('span');
      dots.className = 'ed-seat-dots';
      for (let i = 0; i < summary.max_devices; i += 1) {
        const dot = doc.createElement('span');
        dot.className = 'ed-seat-dot';
        dot.dataset.used = String(i < summary.used_devices);
        dots.append(dot);
      }
      meter.append(dots);
    }

    if (enrollHost) {
      enrollHost.replaceChildren();
      if (ports.registerDevice) {
        const enrollBtn = createButton(
          {
            label: t('settings.editionEnrollDevice'),
            variant: 'secondary',
            size: 'sm',
            disabled: deviceBusy,
            onClick: () => {
              void handleEnrollCurrentDevice();
            },
          },
          doc,
        );
        enrollBtn.dataset.editionEnrollDevice = 'true';
        enrollHost.append(enrollBtn);
      }
    }

    list.replaceChildren();
    if (!summary.devices.length) {
      const empty = doc.createElement('p');
      empty.className = 'ed-empty-note';
      empty.textContent = t('settings.editionDevicesEmpty');
      list.append(empty);
      return;
    }

    for (const dev of summary.devices) {
      const row = doc.createElement('div');
      row.className = 'ed-device-row';
      row.dataset.deviceId = dev.device_id;
      const meta = doc.createElement('div');
      meta.className = 'ed-row-meta';
      const title = doc.createElement('span');
      title.className = 'ed-row-title';
      title.textContent = dev.label;
      const sub = doc.createElement('span');
      sub.className = 'ed-row-sub';
      sub.textContent = `${dev.platform} · ${dev.device_id}`;
      meta.append(title, sub);
      row.append(meta);

      if (ports.revokeDevice) {
        const revokeBtn = createButton(
          {
            label: t('settings.editionRevokeDevice'),
            variant: 'ghost',
            size: 'sm',
            disabled: deviceBusy,
            onClick: () => {
              void handleRevokeDevice(dev.device_id);
            },
          },
          doc,
        );
        revokeBtn.dataset.editionRevokeDevice = dev.device_id;
        row.append(revokeBtn);
      }
      list.append(row);
    }
  }

  function computeLabQuote() {
    const extraSeats = Math.max(0, quoteSeats - 25);
    const base = currency === 'cny' ? 19800 : 2900;
    const perExtra = currency === 'cny' ? 590 : 89;
    const annual = base + extraSeats * perExtra;
    const discountPct = quoteYears >= 3 ? 15 : quoteYears === 2 ? 10 : 0;
    const gross = annual * quoteYears;
    const total = Math.round(gross * (1 - discountPct / 100));
    const perSeatMonth = Math.round(total / (quoteSeats * quoteYears * 12));
    const sym = currency === 'cny' ? '¥' : '$';
    return { annual, discountPct, total, perSeatMonth, sym };
  }

  function renderLabQuote(): void {
    const controls = el('edQuoteControls', doc);
    const summaryHost = el('edQuoteSummary', doc);
    if (!controls || !summaryHost) return;

    controls.replaceChildren();
    const seatsGroup = doc.createElement('div');
    seatsGroup.className = 'ed-quote-group';
    const seatsLbl = doc.createElement('span');
    seatsLbl.className = 'ed-quote-group-label';
    seatsLbl.textContent = t('settings.editionQuoteSeatsLabel');
    seatsGroup.append(seatsLbl);
    for (const s of [10, 25, 50, 100]) {
      const btn = doc.createElement('button');
      btn.type = 'button';
      btn.className = 'ed-pill-btn';
      btn.dataset.quoteSeats = String(s);
      btn.setAttribute('aria-pressed', String(quoteSeats === s));
      btn.textContent = `${s}`;
      btn.addEventListener('click', () => {
        quoteSeats = s;
        renderLabQuote();
      });
      seatsGroup.append(btn);
    }

    const yearsGroup = doc.createElement('div');
    yearsGroup.className = 'ed-quote-group';
    const yearsLbl = doc.createElement('span');
    yearsLbl.className = 'ed-quote-group-label';
    yearsLbl.textContent = t('settings.editionQuoteTermLabel');
    yearsGroup.append(yearsLbl);
    for (const y of [1, 2, 3]) {
      const btn = doc.createElement('button');
      btn.type = 'button';
      btn.className = 'ed-pill-btn';
      btn.dataset.quoteYears = String(y);
      btn.setAttribute('aria-pressed', String(quoteYears === y));
      btn.textContent = y === 1 ? '1Y' : y === 2 ? '2Y (-10%)' : '3Y (-15%)';
      btn.addEventListener('click', () => {
        quoteYears = y;
        renderLabQuote();
      });
      yearsGroup.append(btn);
    }
    controls.append(seatsGroup, yearsGroup);

    const q = computeLabQuote();
    summaryHost.replaceChildren();
    const left = doc.createElement('div');
    const totalEl = doc.createElement('div');
    totalEl.className = 'ed-quote-total';
    totalEl.textContent = `${q.sym}${q.total.toLocaleString()}`;
    const detailEl = doc.createElement('div');
    detailEl.className = 'ed-quote-detail';
    detailEl.textContent = t('settings.editionQuoteSummaryLine', {
      seats: String(quoteSeats),
      years: String(quoteYears),
      perSeat: `${q.sym}${q.perSeatMonth}`,
    });
    left.append(totalEl, detailEl);

    const copyBtn = createButton(
      {
        label: t('settings.editionCopyQuote'),
        variant: 'primary',
        size: 'sm',
        onClick: () => {
          const text = [
            'ToFu Studio — Research Lab Edition Procurement Quote',
            `Seats: ${quoteSeats} | Term: ${quoteYears} year(s) | Discount: ${q.discountPct}%`,
            `Total Due: ${q.sym}${q.total.toLocaleString()} (${currency.toUpperCase()}) · ~${q.sym}${q.perSeatMonth}/seat/month`,
            'Deployment: Intranet / Air-Gapped GPU Cluster, Offline Ed25519 Signed License, Zero Telemetry, BYOK',
            'Includes: 11-stage CCF-A Paper & Citation Gate Studio, Bilingual PDF Relayout, Morph PPTX, HD Motion Video, Unlimited Resource Fabric Nodes',
          ].join('\n');
          void copyTextSafe(text).then(() => {
            setFeedback('ok', t('settings.editionQuoteCopied'));
          });
        },
      },
      doc,
    );
    copyBtn.dataset.editionCopyQuote = 'true';
    summaryHost.append(left, copyBtn);
  }

  async function handleCopyCertificate(): Promise<void> {
    if (!ports.certificate) return;
    try {
      const cert = await ports.certificate();
      await copyTextSafe(JSON.stringify(cert, null, 2));
      setFeedback(
        'ok',
        t('settings.editionCertCopied', { hash: cert.certificate_sha256.slice(0, 12) }),
      );
    } catch (error: unknown) {
      setFeedback('error', error instanceof Error ? error.message : t('settings.editionActivateFailed'));
    }
  }

  async function handleEnrollCurrentDevice(): Promise<void> {
    if (!ports.registerDevice) return;
    deviceBusy = true;
    renderDevices();
    setFeedback(null);
    try {
      const identity = resolveBrowserWorkstationIdentity();
      currentDevices = await ports.registerDevice(identity);
      renderDevices();
      setFeedback('ok', t('settings.editionDeviceEnrolled', { label: identity.label }));
    } catch (error: unknown) {
      const detail = error instanceof ApiError
        ? error.message
        : error instanceof Error
          ? error.message
          : t('settings.editionActivateFailed');
      setFeedback('error', detail);
    } finally {
      deviceBusy = false;
      renderDevices();
    }
  }

  async function handleRevokeDevice(deviceId: string): Promise<void> {
    if (!ports.revokeDevice) return;
    deviceBusy = true;
    renderDevices();
    setFeedback(null);
    try {
      currentDevices = await ports.revokeDevice(deviceId);
      renderDevices();
      setFeedback('ok', t('settings.editionDeviceRevoked'));
    } catch (error: unknown) {
      setFeedback('error', error instanceof Error ? error.message : t('settings.editionActivateFailed'));
    } finally {
      deviceBusy = false;
      renderDevices();
    }
  }

  function renderAll(): void {
    renderCurrencyToggle();
    renderHero();
    renderVaultControls();
    renderPlans();
    renderMatrix();
    renderLedger();
    renderDevices();
    renderLabQuote();
  }

  function wireInput(): void {
    if (wired) return;
    const input = el('edTokenInput', doc) as HTMLTextAreaElement | null;
    const hint = el('edTokenHint', doc);
    if (!input || !hint) return;
    wired = true;
    input.addEventListener('input', () => {
      const trimmed = input.value.trim();
      if (!trimmed) {
        delete hint.dataset.valid;
        hint.textContent = t('settings.editionOfflineGuarantee');
        return;
      }
      const looksValid = TOKEN_PATTERN.test(trimmed);
      hint.dataset.valid = String(looksValid);
      hint.textContent = looksValid
        ? t('settings.editionTokenLooksValid')
        : t('settings.editionTokenFormatHint');
    });
  }

  async function refresh(): Promise<void> {
    controller?.abort();
    controller = new AbortController();
    const signal = controller.signal;
    wireInput();
    try {
      const [statusData, devicesData, ledgerData] = await Promise.all([
        ports.status({ signal }),
        ports.devices ? ports.devices({ signal }).catch(() => null) : Promise.resolve(null),
        ports.ledger ? ports.ledger({ signal }).catch(() => null) : Promise.resolve(null),
      ]);
      if (signal.aborted) return;
      current = statusData;
      currentDevices = devicesData;
      currentLedger = ledgerData;
      renderAll();
    } catch (error: unknown) {
      if (signal.aborted) return;
      current = FALLBACK_COMMUNITY;
      currentDevices = null;
      currentLedger = null;
      renderAll();
      if (error instanceof ApiError && error.status === 404) {
        setFeedback(null);
      }
    }
  }

  async function handleActivate(): Promise<void> {
    const input = el('edTokenInput', doc) as HTMLTextAreaElement | null;
    const token = input?.value.trim() || '';
    if (!token) {
      setFeedback('error', t('settings.editionTokenRequired'));
      return;
    }
    busy = true;
    renderVaultControls();
    setFeedback(null);
    try {
      const updated = await ports.activate(token);
      current = updated;
      if (input) input.value = '';
      renderAll();
      setFeedback('ok', t('settings.editionActivatedOk', { tier: tierDisplayName(updated.tier) }));
    } catch (error: unknown) {
      const detail =
        error instanceof ApiError
          ? error.message
          : error instanceof Error
            ? error.message
            : t('settings.editionActivateFailed');
      setFeedback('error', detail);
    } finally {
      busy = false;
      renderVaultControls();
    }
  }

  async function handleDeactivate(): Promise<void> {
    busy = true;
    renderVaultControls();
    setFeedback(null);
    try {
      current = await ports.deactivate();
      renderAll();
      setFeedback('ok', t('settings.editionDeactivatedOk'));
    } catch (error: unknown) {
      const detail = error instanceof Error ? error.message : t('settings.editionActivateFailed');
      setFeedback('error', detail);
    } finally {
      busy = false;
      renderVaultControls();
    }
  }

  function destroy(): void {
    controller?.abort();
    controller = null;
  }

  return { refresh, destroy, handleActivate, handleDeactivate };
}

let activeController: ReturnType<typeof createEditionPanelController> | null = null;

function ensureController() {
  if (!activeController) activeController = createEditionPanelController();
  return activeController;
}

const target = featureRegistry as unknown as Record<string, unknown>;
target._populateEditionTab = () => {
  void ensureController().refresh();
};
target._destroyEditionTab = () => {
  activeController?.destroy();
  activeController = null;
};
