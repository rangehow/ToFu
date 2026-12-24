/** Edition Settings projects the local licensing API and owns the license form,
 * plan comparison, licensed device list, export receipts and Lab estimate. */
import offers from '../../../../contracts/commercial_offers_v1.json';
import { apiTransport } from '../../api/transport';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import {
  createLicensingEndpoints,
  type CommercialTier,
  type DeliverableLedgerSummary,
  type DeviceSeatSummary,
  type LicensingStatusResponse,
  type StudioCertificate,
} from '../../api/endpoint-registry/licensing';
import { resolveBrowserWorkstationIdentity } from '../licensing/upgrade-gate';
import { featureRegistry } from '../../feature-registry';
import { _i18nLang, t } from '../../i18n';
import { createButton } from '../../ui';

type Currency = 'USD' | 'CNY';
type Feedback = 'edFeedback' | 'edOverviewFeedback' | 'edDeviceFeedback' | 'edLedgerFeedback' | 'edQuoteFeedback';

const TOKEN_PATTERN = /^tofu\.license\.v1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/;

const FEATURE_LABELS = [
  ['paper_studio_clean_export', 'settings.editionFeatPaper'],
  ['pdf_relayout_full_export', 'settings.editionFeatPdf'],
  ['slides_morph_clean_export', 'settings.editionFeatSlides'],
  ['motion_video_hd_export', 'settings.editionFeatVideo'],
  ['office_world_full', 'settings.editionFeatOffice'],
  ['cloud_channel_relay', 'settings.editionFeatRelay'],
  ['multi_subscription_overflow', 'settings.editionFeatOverflow'],
  ['resource_fabric_cluster', 'settings.editionFeatFabric'],
  ['team_private_overlay', 'settings.editionFeatOverlay'],
  ['priority_support', 'settings.editionFeatSupport'],
] as const;

const TIER_NAMES = {
  self_hosted: 'settings.editionTierSelfHosted',
  community: 'settings.editionTierCommunity',
  pro: 'settings.editionTierPro',
  lab: 'settings.editionTierLab',
  enterprise: 'settings.editionTierEnterprise',
} as const;

const STATUS_LABELS = {
  self_hosted: ['active', 'settings.editionStatusSelfHosted'],
  community_default: ['default', 'settings.editionStatusCommunity'],
  active: ['active', 'settings.editionStatusActive'],
  grace_period: ['grace', 'settings.editionStatusGrace'],
  expired: ['error', 'settings.editionStatusExpired'],
  invalid_signature: ['error', 'settings.editionStatusInvalid'],
  malformed: ['error', 'settings.editionStatusInvalid'],
  revoked: ['error', 'settings.editionStatusRevoked'],
} as const;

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

function tierName(tier: CommercialTier): string {
  return t(TIER_NAMES[tier]);
}

function defaultPorts(): EditionControllerPorts {
  return createLicensingEndpoints(
    createEndpointPorts(apiTransport, () => document.documentElement.lang || _i18nLang || 'zh'),
  );
}

export function createEditionPanelController(
  ports: EditionControllerPorts = defaultPorts(),
  doc: Document = document,
) {
  const lifetime = new AbortController();
  let read: AbortController | null = null;
  let current: LicensingStatusResponse | null = null;
  let devices: DeviceSeatSummary | null = null;
  let ledger: DeliverableLedgerSummary | null = null;
  let busy = false;
  let loading = false;
  let deviceBusy = false;
  let currency: Currency = (_i18nLang || doc.documentElement.lang).startsWith('zh') ? 'CNY' : 'USD';

  const el = <T extends HTMLElement = HTMLElement>(id: string) => doc.getElementById(id) as T | null;
  const input = el<HTMLTextAreaElement>('edTokenInput');
  const currencyPicker = el<HTMLSelectElement>('edCurrencyToggle');
  const seatsPicker = el<HTMLSelectElement>('edQuoteSeats');
  const yearsPicker = el<HTMLSelectElement>('edQuoteYears');
  const alive = () => !lifetime.signal.aborted;
  const language = () => doc.documentElement.lang || _i18nLang || undefined;

  function node<Tag extends keyof HTMLElementTagNameMap>(
    tag: Tag, className: string, value?: string,
  ): HTMLElementTagNameMap[Tag] {
    const element = doc.createElement(tag);
    if (className) element.className = className;
    if (value !== undefined) element.textContent = value;
    return element;
  }

  function feedback(id: Feedback, tone: 'ok' | 'error' | null, message = ''): void {
    const target = el(id);
    if (!target || !alive()) return;
    target.hidden = !message;
    target.textContent = message;
    if (tone) target.dataset.tone = tone;
    else delete target.dataset.tone;
  }

  function message(error: unknown, fallback: string): string {
    return error instanceof Error && error.message ? error.message : fallback;
  }

  function formatDate(seconds: number): string {
    return new Intl.DateTimeFormat(language(), { dateStyle: 'medium' }).format(seconds * 1000);
  }

  function money(value: number): string {
    return new Intl.NumberFormat(language(), {
      style: 'currency', currency, currencyDisplay: 'narrowSymbol', minimumFractionDigits: 0,
    }).format(value);
  }

  function facts(host: HTMLElement, rows: [string, string][], className: string): void {
    host.replaceChildren(...rows.map(([label, value]) => {
      const fact = node('div', className);
      fact.append(node('dt', '', label), node('dd', '', value));
      return fact;
    }));
    host.hidden = rows.length === 0;
  }

  function renderHero(): void {
    const card = el('edHeroCard');
    const tier = el('edTierName');
    const seal = el('edStatusSeal');
    const stats = el('edStatsStrip');
    if (!card || !tier || !seal || !stats) return;

    if (current) card.dataset.tier = current.tier;
    else delete card.dataset.tier;
    tier.textContent = current ? tierName(current.tier) : loading ? t('settings.loadingStatus') : '—';
    seal.hidden = !current;
    const rows: [string, string][] = [];
    if (current) {
      const [tone, label] = STATUS_LABELS[current.status];
      seal.dataset.tone = tone;
      seal.textContent = t(label);
      if (current.max_devices !== undefined) {
        rows.push([t('settings.editionStatDevices'), current.max_devices === null
          ? t('settings.editionUnlimited') : String(current.max_devices)]);
      }
      if (current.seats > 1) rows.push([t('settings.editionStatSeats'), String(current.seats)]);
      if (current.has_stored_license) {
        const timestamp = (seconds: number) => new Intl.DateTimeFormat(language(), {
          dateStyle: 'medium', timeStyle: 'long',
        }).format(seconds * 1000);
        if (current.expires_at != null) {
          rows.push([t('settings.editionStatExpires'), timestamp(current.expires_at)]);
        } else if (current.status === 'active') {
          rows.push([t('settings.editionStatExpires'), t('settings.editionPerpetual')]);
        }
        if (current.status === 'grace_period' && current.grace_until != null) {
          rows.push([t('settings.editionGraceUntil'), timestamp(current.grace_until)]);
        }
      }
    }
    facts(stats, rows, 'ed-stat');
    const vaultTitle = el('edVaultTitle');
    if (vaultTitle) {
      const key = current?.has_stored_license ? 'settings.editionReplaceLicense' : 'settings.editionVaultTitle';
      vaultTitle.dataset.i18n = key;
      vaultTitle.textContent = t(key);
    }

    const host = el('edHeroActions');
    if (host) {
      const refreshButton = host.querySelector('button') ?? createButton({
        label: '', size: 'sm', variant: 'secondary',
        onClick: () => { void refresh(); },
      }, doc);
      refreshButton.textContent = t('settings.editionRefresh');
      refreshButton.disabled = loading || busy || deviceBusy;
      if (!refreshButton.isConnected) host.append(refreshButton);

      let adminLink = host.querySelector<HTMLAnchorElement>('[data-edition-admin-console]');
      if (current && !current.commercial_enforced) {
        if (!adminLink) {
          adminLink = node('a', 'ed-admin-link');
          adminLink.href = '/admin';
          adminLink.target = '_blank';
          adminLink.rel = 'noopener noreferrer';
          adminLink.dataset.editionAdminConsole = 'true';
          host.append(adminLink);
        }
        adminLink.textContent = t('settings.editionOpenIssuerConsole');
      } else {
        adminLink?.remove();
      }
    }
  }

  function renderVaultControls(): void {
    const host = el('edVaultControls');
    if (!host) return;
    let activate = host.querySelector<HTMLButtonElement>('[data-edition-activate]');
    if (!activate) {
      activate = createButton({ label: '', variant: 'primary', onClick: () => { void handleActivate(); } }, doc);
      activate.dataset.editionActivate = '';
      host.append(activate);
    }
    activate.textContent = t(busy ? 'settings.editionActivating' : 'settings.editionActivate');
    activate.disabled = busy || deviceBusy;
    let remove = host.querySelector<HTMLButtonElement>('[data-edition-deactivate]');
    if (!current?.has_stored_license) { remove?.remove(); return; }
    if (!remove) {
      remove = createButton({ label: '', variant: 'ghost', onClick: () => { void handleDeactivate(); } }, doc);
      remove.dataset.editionDeactivate = '';
      host.prepend(remove);
    }
    remove.textContent = t('settings.editionDeactivate');
    remove.disabled = busy || deviceBusy;
  }

  function unavailable(host: HTMLElement): void {
    host.replaceChildren(node('p', 'ed-empty-note', t(loading
      ? 'settings.loading' : 'settings.editionDetailsUnavailable')));
  }

  function inquiry(title: string, details: string): HTMLAnchorElement {
    const link = node('a', 'ed-plan-note', t('settings.editionContact', { email: offers.contact }));
    const subject = encodeURIComponent(`ToFu · ${title} · ${currency}`);
    link.href = `mailto:${offers.contact}?subject=${subject}&body=${encodeURIComponent(details)}`;
    return link;
  }

  function renderPlans(): void {
    const grid = el('edPlansGrid');
    if (!grid) return;
    const plans = current?.plans;
    if (!plans?.length) {
      unavailable(grid);
      if (currencyPicker) currencyPicker.disabled = true;
      return;
    }
    if (currencyPicker) currencyPicker.disabled = false;
    grid.replaceChildren();
    const descriptions = {
      community: 'settings.editionPlanCommunitySub',
      pro: 'settings.editionPlanProSummary',
      lab: 'settings.editionPlanLabSub',
    } as const;
    for (const plan of plans) {
      const card = node('article', 'ed-plan-card');
      card.dataset.tier = plan.tier;
      const isCurrent = current?.tier === plan.tier;
      card.dataset.current = String(isCurrent);
      const detail = node('div', 'ed-plan-details');
      const name = node('div', 'ed-plan-top');
      name.append(node('h4', 'ed-plan-name', tierName(plan.tier)));
      if (isCurrent) name.append(node('span', 'ed-plan-pill', t('settings.editionBadgeCurrent')));
      detail.append(name);
      if (plan.tier !== 'enterprise' && plan.tier !== 'self_hosted') {
        detail.append(node('p', 'ed-plan-note', t(descriptions[plan.tier])));
      }
      const capacity = [t('settings.editionPlanDevices', {
        devices: plan.maxDevices === null ? t('settings.editionUnlimited') : plan.maxDevices,
      })];
      if (plan.seats > 1) capacity.push(t('settings.editionPlanSeats', { seats: plan.seats }));
      detail.append(node('p', 'ed-plan-note', capacity.join(' · ')));
      const prices = node('div', 'ed-plan-price-block');
      const monthly = currency === 'CNY' ? plan.priceCnyMonthly : plan.priceUsdMonthly;
      const yearly = currency === 'CNY' ? plan.priceCnyYearly : plan.priceUsdYearly;
      if (monthly === 0 && yearly === 0) {
        prices.append(node('span', 'ed-plan-price', t('settings.editionFree')));
      } else {
        const hasMonthly = monthly !== null;
        const amount = node('div', '');
        amount.append(node('span', 'ed-plan-price', money(hasMonthly ? monthly : yearly)));
        amount.append(node('span', 'ed-price-period', t(hasMonthly
          ? 'settings.editionPriceMonthly' : 'settings.editionPriceYearly')));
        prices.append(amount);
        if (hasMonthly) prices.append(node('span', 'ed-plan-note', t('settings.editionAnnualPrice', {
          price: money(yearly),
        })));
        const earlyBird = currency === 'CNY' ? plan.earlyBirdCny : plan.earlyBirdUsd;
        if (earlyBird !== undefined && earlyBird !== yearly) {
          prices.append(node('span', 'ed-plan-note', t('settings.editionEarlyBirdPrice', {
            price: money(earlyBird),
          })));
        }
      }
      if (plan.tier === 'pro' && current?.commercial_enforced) {
        const planName = tierName(plan.tier);
        detail.append(inquiry(planName, [planName, ...Array.from(prices.children, el => el.textContent)].join('\n')));
      }
      card.append(detail, prices);
      grid.append(card);
    }
  }

  function renderMatrix(): void {
    const grid = el('edMatrixGrid');
    if (!grid) return;
    if (!current) { unavailable(grid); return; }
    grid.replaceChildren();
    for (const [feature, key] of FEATURE_LABELS) {
      const decision = current.features[feature];
      if (!decision) continue;
      const row = node('div', 'ed-feature-row');
      row.dataset.feature = feature;
      const copy = node('div', 'ed-feature-copy');
      copy.append(node('span', 'ed-feature-name', t(key)));
      if (decision.verdict === 'preview_only') {
        copy.append(node('span', 'ed-feature-detail', decision.preview_limit));
      }
      const verdict = node('span', 'ed-verdict', decision.verdict === 'requires_upgrade'
        ? tierName(decision.required_tier)
        : t(decision.verdict === 'allowed' ? 'settings.editionVerdictUnlocked' : 'settings.editionVerdictPreview'));
      verdict.dataset.verdict = decision.verdict;
      row.append(copy, verdict);
      grid.append(row);
    }
    if (!grid.childElementCount) unavailable(grid);
  }

  function renderLedger(): void {
    const kpis = el('edLedgerKpis');
    const list = el('edReceiptsList');
    const action = el('edCertAction');
    if (!kpis || !list || !action) return;
    action.replaceChildren();
    if (!ledger) {
      facts(kpis, [], 'ed-kpi-cell');
      unavailable(list);
      return;
    }
    facts(kpis, [
      [t('settings.editionKpiTotal'), String(ledger.total_exports)],
      [t('settings.editionKpiClean'), String(ledger.clean_exports)],
      [t('settings.editionKpiPreview'), String(ledger.preview_exports)],
    ], 'ed-kpi-cell');
    if (ports.certificate) {
      const copy = createButton({
        label: t('settings.editionCopyCert'), variant: 'secondary', size: 'sm',
        onClick: () => { void handleCopyCertificate(); },
      }, doc);
      copy.dataset.editionCopyCert = 'true';
      action.append(copy);
    }
    list.replaceChildren();
    if (!ledger.recent.length) {
      list.append(node('p', 'ed-empty-note', t('settings.editionLedgerEmpty')));
    }
    for (const item of ledger.recent.slice(0, 4)) {
      const row = node('div', 'ed-receipt-row');
      const meta = node('div', 'ed-row-meta');
      meta.append(node('span', 'ed-row-title', item.title),
        node('span', 'ed-row-sub', formatDate(item.created_at)));
      const full = item.mode === 'clean_export';
      const outcome = node('span', 'ed-verdict', t(full ? 'settings.editionKpiClean' : 'settings.editionVerdictPreview'));
      outcome.dataset.verdict = full ? 'allowed' : 'preview_only';
      row.append(meta, outcome);
      list.append(row);
    }
  }

  function renderDevices(): void {
    const meter = el('edSeatMeter');
    const list = el('edDevicesList');
    const action = el('edDeviceEnrollAction');
    if (!meter || !list || !action) return;
    meter.textContent = '';
    action.replaceChildren();
    if (!devices) { unavailable(list); return; }
    meter.textContent = devices.max_devices === null
      ? t('settings.editionSeatsUnlimited', { used: devices.used_devices })
      : t('settings.editionSeatsCount', { used: devices.used_devices, max: devices.max_devices });
    if (ports.registerDevice) {
      const enroll = createButton({
        label: t('settings.editionEnrollDevice'), variant: 'secondary', size: 'sm',
        disabled: busy || deviceBusy, onClick: () => { void handleEnrollCurrentDevice(); },
      }, doc);
      enroll.dataset.editionEnrollDevice = 'true';
      action.append(enroll);
    }
    list.replaceChildren();
    if (!devices.devices.length) {
      list.append(node('p', 'ed-empty-note', t('settings.editionDevicesEmpty')));
    }
    for (const device of devices.devices) {
      const row = node('div', 'ed-device-row');
      row.dataset.deviceId = device.device_id;
      const meta = node('div', 'ed-row-meta');
      meta.append(node('span', 'ed-row-title', device.label), node('span', 'ed-row-sub', device.platform));
      row.append(meta);
      if (ports.revokeDevice) {
        const revoke = createButton({
          label: t('settings.editionRevokeDevice'), variant: 'ghost', size: 'sm',
          disabled: busy || deviceBusy, onClick: () => { void handleRevokeDevice(device.device_id); },
        }, doc);
        revoke.setAttribute('aria-label', t('settings.editionRevokeDeviceLabel', { device: device.label }));
        revoke.dataset.editionRevokeDevice = device.device_id;
        row.append(revoke);
      }
      list.append(row);
    }
  }

  function renderLabQuote(): void {
    const quote = el<HTMLDetailsElement>('edLabQuoteCard');
    const host = el('edQuoteSummary');
    const plan = current?.plans?.find(item => item.tier === 'lab');
    if (!quote || !host) return;
    quote.hidden = !plan;
    if (!plan || !seatsPicker || !yearsPicker) return;
    const seats = Number(seatsPicker.value);
    const years = Number(yearsPicker.value);
    const base = currency === 'CNY' ? plan.priceCnyYearly : plan.priceUsdYearly;
    const terms = offers.lab;
    const annual = seats === terms.departmentSeats ? terms.departmentAnnual[currency]
      : base + Math.max(0, seats - plan.seats) * terms.extraSeat[currency];
    const discount = terms.discountPercent[years as 1 | 2 | 3];
    const total = Math.round(annual * years * (100 - discount) / 100);
    const amount = money(total);
    const caption = t('settings.editionQuoteSummaryLine', {
      seats, years, perSeat: money(Math.round(total / (seats * years * 12))),
    });
    const summary = node('div', '');
    summary.append(node('div', 'ed-quote-total', amount), node('div', 'ed-quote-detail', caption));
    const copy = createButton({
      label: t('settings.editionCopyQuote'), variant: 'secondary', size: 'sm',
      onClick: () => {
        const text = [t('settings.editionQuoteTitle'), `${amount} (${currency})`, caption].join('\n');
        void copyText(text, 'edQuoteFeedback', t('settings.editionQuoteCopied'));
      },
    }, doc);
    copy.dataset.editionCopyQuote = 'true';
    if (current?.commercial_enforced) {
      summary.append(inquiry(t('settings.editionQuoteTitle'), `${caption}\n${amount} (${currency})`));
    }
    host.replaceChildren(summary, copy);
  }

  async function copyText(value: string, id: Feedback, success: string): Promise<void> {
    try {
      const clipboard = doc.defaultView?.navigator.clipboard;
      if (!clipboard) throw new Error();
      await clipboard.writeText(value);
      feedback(id, 'ok', success);
    } catch {
      feedback(id, 'error', t('settings.editionCopyFailed'));
    }
  }

  async function handleCopyCertificate(): Promise<void> {
    if (!ports.certificate) return;
    try {
      const cert = await ports.certificate();
      if (alive()) {
        await copyText(JSON.stringify(cert, null, 2), 'edLedgerFeedback', t('settings.editionCertCopied'));
      }
    } catch (error) {
      feedback('edLedgerFeedback', 'error', message(error, t('settings.editionDetailsUnavailable')));
    }
  }

  async function updateDevices(run: () => Promise<DeviceSeatSummary>, success: string): Promise<void> {
    if (busy || deviceBusy || !alive()) return;
    deviceBusy = true;
    read?.abort();
    read = null;
    loading = false;
    renderHero();
    renderVaultControls();
    renderDevices();
    feedback('edDeviceFeedback', null);
    try {
      const updated = await run();
      if (!alive()) return;
      devices = updated;
      feedback('edDeviceFeedback', 'ok', success);
    } catch (error) {
      feedback('edDeviceFeedback', 'error', message(error, t('settings.editionDetailsUnavailable')));
    } finally {
      deviceBusy = false;
      if (alive()) {
        renderHero();
        renderVaultControls();
        renderDevices();
      }
    }
  }

  async function handleEnrollCurrentDevice(): Promise<void> {
    if (!ports.registerDevice) return;
    const identity = resolveBrowserWorkstationIdentity();
    const register = ports.registerDevice;
    await updateDevices(() => register(identity), t('settings.editionDeviceEnrolled', { label: identity.label }));
  }

  async function handleRevokeDevice(id: string): Promise<void> {
    const revoke = ports.revokeDevice;
    if (revoke) await updateDevices(() => revoke(id), t('settings.editionDeviceRevoked'));
  }

  function renderStatus(): void {
    renderHero();
    renderVaultControls();
    renderPlans();
    renderMatrix();
    renderLabQuote();
  }

  function validateToken(): void {
    if (!input) return;
    const hint = el('edTokenHint');
    if (!hint) return;
    const value = input.value.trim();
    const valid = TOKEN_PATTERN.test(value);
    hint.hidden = !value || valid;
    hint.textContent = hint.hidden ? '' : t('settings.editionTokenFormatHint');
    if (value) hint.dataset.valid = String(valid);
    else delete hint.dataset.valid;
    if (hint.hidden) input.removeAttribute('aria-invalid');
    else input.setAttribute('aria-invalid', 'true');
  }

  const listener = { signal: lifetime.signal };
  input?.addEventListener('input', validateToken, listener);
  if (currencyPicker) {
    currencyPicker.value = currency.toLowerCase();
    currencyPicker.addEventListener('change', () => {
      currency = currencyPicker.value === 'cny' ? 'CNY' : 'USD';
      feedback('edQuoteFeedback', null);
      renderPlans();
      renderLabQuote();
    }, listener);
  }
  for (const picker of [seatsPicker, yearsPicker]) {
    picker?.addEventListener('change', () => {
      feedback('edQuoteFeedback', null);
      renderLabQuote();
    }, listener);
  }
  doc.defaultView?.addEventListener('tofu:language-change', () => {
    renderStatus();
    validateToken();
    renderLedger();
    renderDevices();
  }, listener);

  async function refresh(): Promise<void> {
    if (busy || deviceBusy || !alive()) return;
    read?.abort();
    const operation = new AbortController();
    read = operation;
    const { signal } = operation;
    loading = true;
    feedback('edOverviewFeedback', null);
    renderStatus();
    renderDevices();
    renderLedger();

    await Promise.all([
      ports.status({ signal }).then(status => {
        if (signal.aborted) return;
        current = status;
      }).catch(() => {
        if (signal.aborted) return;
        feedback('edOverviewFeedback', 'error', t('settings.editionStatusUnavailable'));
      }).finally(() => {
        if (signal.aborted) return;
        loading = false;
        renderStatus();
      }),
      ports.devices?.({ signal }).then(value => {
        if (!signal.aborted) devices = value;
      }, () => { if (!signal.aborted) devices = null; }).then(() => {
        if (!signal.aborted) renderDevices();
      }),
      ports.ledger?.({ signal }).then(value => {
        if (!signal.aborted) ledger = value;
      }, () => { if (!signal.aborted) ledger = null; }).then(() => {
        if (!signal.aborted) renderLedger();
      }),
    ]);
  }

  async function updateLicense(run: () => Promise<LicensingStatusResponse>, activated: boolean): Promise<void> {
    if (busy || deviceBusy || !alive()) return;
    read?.abort();
    read = null;
    busy = true;
    loading = false;
    feedback('edFeedback', null);
    renderStatus();
    renderDevices();
    let changed = false;
    try {
      const updated = await run();
      if (!alive()) return;
      current = updated;
      changed = true;
      devices = null;
      feedback('edOverviewFeedback', null);
      if (activated && input) {
        input.value = '';
        validateToken();
      }
      feedback('edFeedback', 'ok', activated
        ? t('settings.editionActivatedOk', { tier: tierName(updated.tier) })
        : t('settings.editionDeactivatedOk'));
    } catch (error) {
      feedback('edFeedback', 'error', message(error, t('settings.editionActivateFailed')));
    } finally {
      busy = false;
      if (alive()) {
        renderStatus();
        renderDevices();
      }
    }
    if (changed && ports.devices && alive()) {
      const operation = new AbortController();
      read = operation;
      try {
        const updated = await ports.devices({ signal: operation.signal });
        if (!operation.signal.aborted) devices = updated;
      } catch {
        if (!operation.signal.aborted) devices = null;
      }
      if (!operation.signal.aborted) renderDevices();
    }
  }

  async function handleActivate(): Promise<void> {
    const token = input?.value.trim();
    if (!token) {
      feedback('edFeedback', 'error', t('settings.editionTokenRequired'));
      input?.focus();
      return;
    }
    await updateLicense(() => ports.activate(token), true);
  }

  async function handleDeactivate(): Promise<void> {
    await updateLicense(() => ports.deactivate(), false);
  }

  function destroy(): void {
    lifetime.abort();
    read?.abort();
    el('edHeroActions')?.replaceChildren();
    el('edVaultControls')?.replaceChildren();
  }

  return { refresh, destroy, handleActivate, handleDeactivate };
}

let activeController: ReturnType<typeof createEditionPanelController> | null = null;
const target = featureRegistry as unknown as Record<string, unknown>;
target._populateEditionTab = () => {
  activeController ??= createEditionPanelController();
  void activeController.refresh();
};
target._destroyEditionTab = () => {
  activeController?.destroy();
  activeController = null;
};
