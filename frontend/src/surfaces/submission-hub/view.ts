/**
 * Declarative `lit-html` view for the DDL Smart Submission Hub (`submission-hub`).
 *
 * Shared by both `#/world` (Owner Command Desk `submissions` tab) and Paper Mode
 * (DDL modal / board). Renders:
 * - Campaign & smart-venue pill rail (zero-config grouping even before creating a DDL)
 * - Active campaign / venue hero with target progress, AoE countdown, readiness KPIs,
 *   official venue quota policy pill, and 1-click ZIP / local-dir artifact collection
 * - Cross-project paper cards with Lead attribution, verdict/Panel badges, inline
 *   OpenReview copy-paste card, per-paper status & single-paper ZIP download
 * - Manual pin picker and inline Create/Edit DDL campaign form
 */
import { html, nothing, type TemplateResult } from '../runtime';
import { repeat } from 'lit-html/directives/repeat.js';
import type {
  SmartVenueGroup,
  SubmissionBundleReceipt,
  SubmissionCampaign,
  SubmissionHubData,
  SubmissionPaperItem,
  SubmissionStage,
  VenuePresetItem,
} from '../../features/paper/submission-hub-client';
import {
  DEADLINE_TIMEZONES,
  SUBMISSION_STAGES,
  formatAbsoluteDeadline,
  formatBytesCompact,
  formatDeadlineCountdown,
  verdictTone,
} from './model';

export type SubmissionHubVariant = 'embedded' | 'modal';

export type SubmissionSelection =
  | { kind: 'campaign'; id: string }
  | { kind: 'venue'; key: string }
  | { kind: 'all' };

export interface CampaignDraftForm {
  editingId: string | null;
  title: string;
  venue: string;
  venueAliases: string;
  cycle: string;
  targetCount: string;
  abstractDeadline: string;
  submissionDeadline: string;
  deadlineTimezone: string;
  autoCollect: boolean;
  exportDir: string;
}

export interface SubmissionHubViewState {
  variant: SubmissionHubVariant;
  status: 'idle' | 'loading' | 'ready' | 'error';
  refreshing: boolean;
  error: string | null;
  data: SubmissionHubData | null;
  selection: SubmissionSelection;
  nowMs: number;
  formOpen: boolean;
  form: CampaignDraftForm;
  formSaving: boolean;
  formError: string | null;
  exportDrawerOpen: boolean;
  exportDirInput: string;
  exportMarkPackaged: boolean;
  collectingBusy: string | null;
  lastReceipt: SubmissionBundleReceipt | null;
  lastActionNotice: { tone: 'good' | 'bad'; text: string } | null;
  expandedOpenReviewKey: string | null;
  pinPickerOpen: boolean;
}

export interface SubmissionHubActions {
  t(key: string, vars?: Record<string, string | number>): string;
  onRefresh(): void;
  onClose?(): void;
  onSelect(selection: SubmissionSelection): void;
  onOpenCreateForm(prefill?: { venue?: string; title?: string; targetCount?: number }): void;
  onOpenEditForm(campaign: SubmissionCampaign): void;
  onCancelForm(): void;
  onUpdateForm(patch: Partial<CampaignDraftForm>): void;
  onSubmitForm(): void;
  onDeleteCampaign(campaign: SubmissionCampaign): void;
  onToggleExportDrawer(): void;
  onExportDirChange(val: string): void;
  onExportMarkPackagedChange(checked: boolean): void;
  onDownloadBundleZip(): void;
  onExportBundleDir(): void;
  onDownloadSingleZip(paper: SubmissionPaperItem): void;
  onOpenPaper(paper: SubmissionPaperItem): void;
  onLocateLead?(leadConversationId: string): void;
  onToggleOpenReviewCard(paperKey: string): void;
  onCopyText(text: string, label: string): void;
  onUpdatePaperStatus(campaignId: string, paper: SubmissionPaperItem, status: SubmissionStage): void;
  onExcludePaper(campaignId: string, paper: SubmissionPaperItem): void;
  onPinPaper(campaignId: string, paper: SubmissionPaperItem): void;
  onTogglePinPicker(): void;
}

const STAGE_KEYS: Record<SubmissionStage, string> = {
  drafting: 'paper.ddl.stage.drafting',
  auditing: 'paper.ddl.stage.auditing',
  ready: 'paper.ddl.stage.ready',
  packaged: 'paper.ddl.stage.packaged',
  submitted: 'paper.ddl.stage.submitted',
  withdrawn: 'paper.ddl.stage.withdrawn',
};

function stageLabel(t: SubmissionHubActions['t'], stage: SubmissionStage): string {
  return t(STAGE_KEYS[stage] ?? 'paper.ddl.stage.drafting');
}

function verdictLabel(t: SubmissionHubActions['t'], verdict: string): string {
  switch ((verdict || '').toLowerCase()) {
    case 'green': return t('paper.submission.verdictGreen');
    case 'amber': return t('paper.submission.verdictAmber');
    case 'red': return t('paper.submission.verdictRed');
    default: return t('paper.submission.verdictUnknown');
  }
}

function resolveActiveContext(
  data: SubmissionHubData,
  selection: SubmissionSelection,
): {
  kind: 'campaign' | 'venue' | 'all';
  campaign: SubmissionCampaign | null;
  venueGroup: SmartVenueGroup | null;
  items: SubmissionPaperItem[];
} {
  if (selection.kind === 'campaign') {
    const campaign = data.campaigns.find(c => c.id === selection.id) ?? null;
    if (campaign) {
      return { kind: 'campaign', campaign, venueGroup: null, items: campaign.items };
    }
  }
  if (selection.kind === 'venue') {
    const group = data.smart_venue_groups.find(g => g.key === selection.key) ?? null;
    if (group) {
      return { kind: 'venue', campaign: null, venueGroup: group, items: group.items };
    }
  }
  return { kind: 'all', campaign: null, venueGroup: null, items: data.all_papers };
}

function renderPolicyStrip(
  policy: SubmissionCampaign['policy'],
  t: SubmissionHubActions['t'],
): TemplateResult | typeof nothing {
  if (!policy) return nothing;
  const firstRule = policy.rules.find(r => r.rule_id === 'first_author_submission_limit');
  const totalRule = policy.rules.find(r => r.rule_id === 'author_submission_limit');
  const bits = [
    policy.display_name,
    firstRule?.limit ? t('paper.ddl.policyFirstLimit', { limit: firstRule.limit }) : '',
    totalRule?.limit ? t('paper.ddl.policyTotalLimit', { limit: totalRule.limit }) : '',
  ].filter(Boolean);
  return html`<div class="sh-policy-strip" title=${policy.quote || policy.display_name}>
    <span class="sh-policy-dot" aria-hidden="true"></span>
    <span class="sh-policy-text">${bits.join(' · ')}</span>
  </div>`;
}

function renderForm(
  state: SubmissionHubViewState,
  presets: VenuePresetItem[],
  actions: SubmissionHubActions,
): TemplateResult {
  const { form, formSaving, formError } = state;
  const { t } = actions;
  const isEdit = Boolean(form.editingId);
  return html`<form
    class="sh-form"
    data-part="campaign-form"
    @submit=${(e: Event) => {
      e.preventDefault();
      actions.onSubmitForm();
    }}
  >
    <div class="sh-form-head">
      <h4 class="sh-form-title">${isEdit ? t('paper.ddl.editTitle') : t('paper.ddl.createTitle')}</h4>
      <button type="button" class="sh-btn sh-btn--ghost sh-btn--sm" @click=${actions.onCancelForm}>
        ${t('common.cancel')}
      </button>
    </div>

    ${presets.length
      ? html`<div class="sh-preset-row">
          <span class="sh-field-label">${t('paper.ddl.venuePresets')}</span>
          <div class="sh-preset-chips">
            ${presets.slice(0, 10).map(p => html`<button
              type="button"
              class="sh-chip-btn"
              data-active=${String(form.venue.toLowerCase() === p.label.toLowerCase())}
              @click=${() => actions.onUpdateForm({
                venue: p.label,
                title: form.title || t('paper.ddl.defaultTitle', { venue: p.label }),
              })}
            >${p.label}</button>`)}
          </div>
        </div>`
      : nothing}

    <div class="sh-form-grid">
      <label class="sh-field">
        <span class="sh-field-label">${t('paper.ddl.fieldTitle')}</span>
        <input
          type="text"
          class="sh-input"
          required
          maxlength="200"
          .value=${form.title}
          placeholder=${t('paper.ddl.fieldTitlePlaceholder')}
          @input=${(e: Event) => actions.onUpdateForm({ title: (e.target as HTMLInputElement).value })}
        />
      </label>

      <label class="sh-field">
        <span class="sh-field-label">${t('paper.ddl.fieldVenue')}</span>
        <input
          type="text"
          class="sh-input"
          required
          maxlength="128"
          .value=${form.venue}
          placeholder="ACL 2027"
          @input=${(e: Event) => actions.onUpdateForm({ venue: (e.target as HTMLInputElement).value })}
        />
      </label>

      <label class="sh-field">
        <span class="sh-field-label">${t('paper.ddl.fieldTargetCount')}</span>
        <input
          type="number"
          class="sh-input"
          min="1"
          max="100"
          .value=${form.targetCount}
          placeholder="5"
          @input=${(e: Event) => actions.onUpdateForm({ targetCount: (e.target as HTMLInputElement).value })}
        />
      </label>

      <label class="sh-field">
        <span class="sh-field-label">${t('paper.ddl.fieldTimezone')}</span>
        <select
          class="sh-select"
          .value=${form.deadlineTimezone}
          @change=${(e: Event) => actions.onUpdateForm({ deadlineTimezone: (e.target as HTMLSelectElement).value })}
        >
          ${DEADLINE_TIMEZONES.map(tz => html`<option value=${tz} ?selected=${form.deadlineTimezone === tz}>${tz}</option>`)}
        </select>
      </label>

      <label class="sh-field">
        <span class="sh-field-label">${t('paper.ddl.fieldSubmissionDdl')}</span>
        <input
          type="datetime-local"
          class="sh-input"
          .value=${form.submissionDeadline}
          @input=${(e: Event) => actions.onUpdateForm({ submissionDeadline: (e.target as HTMLInputElement).value })}
        />
      </label>

      <label class="sh-field">
        <span class="sh-field-label">${t('paper.ddl.fieldAbstractDdl')}</span>
        <input
          type="datetime-local"
          class="sh-input"
          .value=${form.abstractDeadline}
          @input=${(e: Event) => actions.onUpdateForm({ abstractDeadline: (e.target as HTMLInputElement).value })}
        />
      </label>

      <label class="sh-field sh-field--wide">
        <span class="sh-field-label">${t('paper.ddl.fieldExportDir')}</span>
        <input
          type="text"
          class="sh-input"
          .value=${form.exportDir}
          placeholder="~/submissions/acl-2027"
          @input=${(e: Event) => actions.onUpdateForm({ exportDir: (e.target as HTMLInputElement).value })}
        />
      </label>
    </div>

    <label class="sh-checkbox-row">
      <input
        type="checkbox"
        .checked=${form.autoCollect}
        @change=${(e: Event) => actions.onUpdateForm({ autoCollect: (e.target as HTMLInputElement).checked })}
      />
      <span>${t('paper.ddl.fieldAutoCollect')}</span>
    </label>

    ${formError ? html`<p class="sh-error-inline" role="alert">${formError}</p>` : nothing}

    <div class="sh-form-actions">
      <button type="submit" class="sh-btn sh-btn--primary" ?disabled=${formSaving}>
        ${formSaving ? t('common.saving') : (isEdit ? t('paper.ddl.saveBtn') : t('paper.ddl.createSubmit'))}
      </button>
    </div>
  </form>`;
}

function renderPaperCard(
  paper: SubmissionPaperItem,
  campaign: SubmissionCampaign | null,
  state: SubmissionHubViewState,
  actions: SubmissionHubActions,
): TemplateResult {
  const { t } = actions;
  const vTone = verdictTone(paper.verdict);
  const venueDisplay = paper.normalized_venue?.display || paper.target_venue || paper.venue_hint;
  const isCardOpen = state.expandedOpenReviewKey === paper.key;
  const isDownloadingThis = state.collectingBusy === `single:${paper.key}`;
  const panelText = paper.panel_score !== null
    ? (paper.panel_scale_max ? `${paper.panel_score.toFixed(2)}/${paper.panel_scale_max}` : paper.panel_score.toFixed(2))
    : null;

  return html`<article class="sh-paper-card" data-paper-key=${paper.key} data-verdict=${paper.verdict}>
    <div class="sh-paper-top">
      <div class="sh-paper-head">
        <span class="sh-status-dot" data-tone=${vTone} aria-hidden="true"></span>
        <button
          type="button"
          class="sh-paper-title-btn"
          title=${paper.main_tex_path ? `${paper.title} · ${paper.main_tex_path}` : paper.title}
          @click=${() => actions.onOpenPaper(paper)}
        >${paper.title}</button>
      </div>
      <div class="sh-paper-badges">
        <span class="sh-badge" data-tone=${vTone}>${verdictLabel(t, paper.verdict)}</span>
        ${paper.force_submit
          ? html`<span class="sh-badge" data-tone="warn">${t('paper.submission.overrideBadge')}</span>`
          : nothing}
        ${panelText
          ? html`<span class="sh-badge" data-tone=${paper.panel_accepted_ccfa ? 'good' : 'neutral'}>
              ${t('paper.ddl.panelScore', { score: panelText })}
            </span>`
          : nothing}
      </div>
    </div>

    <div class="sh-paper-meta">
      <span class="sh-origin-group">
        ${paper.lead_conversation_id && actions.onLocateLead
          ? html`<button
              type="button"
              class="sh-lead-link"
              title=${paper.project_path}
              @click=${() => actions.onLocateLead?.(paper.lead_conversation_id!)}
            >${paper.lead_name || paper.project_name}</button>`
          : html`<span class="sh-project-tag" title=${paper.project_path}>${paper.project_name}</span>`}
      </span>
      ${venueDisplay ? html`<span class="sh-meta-pill">${venueDisplay}</span>` : nothing}
      ${paper.compile_status === 'compiled' && paper.page_count > 0
        ? html`<span class="sh-meta-text">${t('paper.showcase.pagesCount', { count: paper.page_count })}</span>`
        : html`<span class="sh-meta-text" data-tone="warn">${t('paper.ddl.noPdfShort')}</span>`}
      ${paper.pdf_is_stale
        ? html`<span class="sh-badge" data-tone="warn">${t('paper.showcase.staleBadge')}</span>`
        : nothing}
      ${paper.open_blocker_count > 0
        ? html`<span class="sh-badge" data-tone="bad">${t('paper.ddl.blockersCount', { count: paper.open_blocker_count })}</span>`
        : nothing}
      ${paper.has_audit_receipts
        ? html`<span class="sh-meta-text">${t('paper.ddl.hasAuditReceipts')}</span>`
        : nothing}
      ${paper.source_origin === 'pinned'
        ? html`<span class="sh-meta-pill">${t('paper.ddl.pinnedTag')}</span>`
        : nothing}
    </div>

    <div class="sh-paper-actions">
      ${campaign
        ? html`<select
            class="sh-stage-select"
            aria-label=${t('paper.ddl.stageLabel')}
            .value=${paper.submission_status}
            @change=${(e: Event) => actions.onUpdatePaperStatus(
              campaign.id,
              paper,
              (e.target as HTMLSelectElement).value as SubmissionStage,
            )}
          >
            ${SUBMISSION_STAGES.map(st => html`<option value=${st} ?selected=${paper.submission_status === st}>
              ${stageLabel(t, st)}
            </option>`)}
          </select>`
        : nothing}

      <button
        type="button"
        class="sh-btn sh-btn--secondary sh-btn--sm"
        @click=${() => actions.onOpenPaper(paper)}
      >${t('paper.ddl.openInPaperMode')}</button>

      <button
        type="button"
        class="sh-btn sh-btn--ghost sh-btn--sm"
        aria-expanded=${String(isCardOpen)}
        @click=${() => actions.onToggleOpenReviewCard(paper.key)}
      >${t('paper.ddl.openReviewCard')}</button>

      <button
        type="button"
        class="sh-btn sh-btn--ghost sh-btn--sm"
        ?disabled=${Boolean(state.collectingBusy)}
        @click=${() => actions.onDownloadSingleZip(paper)}
      >${isDownloadingThis ? t('paper.ddl.packaging') : t('paper.ddl.downloadSingleZip')}</button>

      ${campaign
        ? html`<button
            type="button"
            class="sh-btn sh-btn--ghost sh-btn--sm sh-btn--danger"
            title=${t('paper.ddl.excludePaper')}
            @click=${() => actions.onExcludePaper(campaign.id, paper)}
          >${t('paper.ddl.excludePaper')}</button>`
        : nothing}
    </div>

    ${isCardOpen
      ? html`<div class="sh-or-card" data-part="openreview-card">
          <div class="sh-or-head">
            <strong>${t('paper.ddl.openReviewCardTitle')}</strong>
            <div class="sh-or-copy-row">
              <button
                type="button"
                class="sh-btn sh-btn--ghost sh-btn--sm"
                @click=${() => actions.onCopyText(paper.title, t('paper.ddl.copyTitle'))}
              >${t('paper.ddl.copyTitle')}</button>
              ${paper.abstract_text
                ? html`<button
                    type="button"
                    class="sh-btn sh-btn--ghost sh-btn--sm"
                    @click=${() => actions.onCopyText(paper.abstract_text, t('paper.ddl.copyAbstract'))}
                  >${t('paper.ddl.copyAbstract')}</button>`
                : nothing}
            </div>
          </div>
          ${paper.authors.length
            ? html`<p class="sh-or-meta">${paper.authors.join(', ')}</p>`
            : nothing}
          <p class="sh-or-abstract">
            ${paper.abstract_text || t('paper.ddl.noAbstractExtracted')}
          </p>
          ${paper.blocking_gaps.length
            ? html`<ul class="sh-or-gaps">
                ${paper.blocking_gaps.slice(0, 4).map(gap => html`<li>${gap}</li>`)}
              </ul>`
            : nothing}
        </div>`
      : nothing}
  </article>`;
}

export function renderSubmissionHubView(
  state: SubmissionHubViewState,
  actions: SubmissionHubActions,
): TemplateResult {
  const { t } = actions;
  const data = state.data;
  const campaigns = data?.campaigns ?? [];
  const smartGroups = data?.smart_venue_groups ?? [];
  const presets = data?.venue_presets ?? [];

  const active = data ? resolveActiveContext(data, state.selection) : null;
  const campaign = active?.campaign ?? null;
  const venueGroup = active?.venueGroup ?? null;
  const items = active?.items ?? [];

  const canCollect = items.length > 0;
  const isCollectingAll = state.collectingBusy === 'all-zip' || state.collectingBusy === 'all-export';

  const unpinnedPool = campaign && data
    ? data.all_papers.filter(p => !campaign.items.some(ci => ci.key === p.key))
    : [];

  return html`<section class="sh-shell" data-variant=${state.variant} data-part="submission-hub">
    <header class="sh-header">
      <div class="sh-header-titles">
        <h3 class="sh-title">${t('paper.ddl.hubTitle')}</h3>
        <span class="sh-subtitle">${t('paper.ddl.hubSubtitle')}</span>
      </div>
      <div class="sh-header-actions">
        <button
          type="button"
          class="sh-btn sh-btn--primary sh-btn--sm"
          data-action="create-ddl"
          @click=${() => actions.onOpenCreateForm()}
        >${t('paper.ddl.newDdlBtn')}</button>
        <button
          type="button"
          class="sh-btn sh-btn--ghost sh-btn--sm"
          ?disabled=${state.refreshing}
          @click=${actions.onRefresh}
        >${state.refreshing ? t('common.loading') : t('paper.showcase.refresh')}</button>
        ${state.variant === 'modal' && actions.onClose
          ? html`<button
              type="button"
              class="sh-btn sh-btn--ghost sh-btn--sm"
              aria-label=${t('common.close')}
              @click=${actions.onClose}
            >✕</button>`
          : nothing}
      </div>
    </header>

    ${state.formOpen ? renderForm(state, presets, actions) : nothing}

    ${state.lastActionNotice
      ? html`<div class="sh-notice" data-tone=${state.lastActionNotice.tone} role="status">
          ${state.lastActionNotice.text}
        </div>`
      : nothing}

    ${state.status === 'loading' && !data
      ? html`<div class="sh-empty"><p>${t('common.loading')}</p></div>`
      : state.status === 'error' && !data
        ? html`<div class="sh-empty">
            <p>${state.error || t('paper.ddl.loadError')}</p>
            <button type="button" class="sh-btn sh-btn--secondary sh-btn--sm" @click=${actions.onRefresh}>
              ${t('paper.showcase.retry')}
            </button>
          </div>`
        : !data
          ? nothing
          : html`
            <nav class="sh-rail" role="tablist" aria-label=${t('paper.ddl.railLabel')}>
              ${campaigns.map(c => {
                const selected = active?.kind === 'campaign' && campaign?.id === c.id;
                const progress = c.target_count ? `${c.collected_count}/${c.target_count}` : String(c.collected_count);
                const cd = formatDeadlineCountdown(c.submission_deadline_ms, state.nowMs, t);
                return html`<button
                  type="button"
                  role="tab"
                  class="sh-rail-pill"
                  data-kind="campaign"
                  data-active=${String(selected)}
                  aria-selected=${String(selected)}
                  @click=${() => actions.onSelect({ kind: 'campaign', id: c.id })}
                >
                  <span class="sh-rail-name">${c.title}</span>
                  <span class="sh-rail-count">${progress}</span>
                  ${cd ? html`<span class="sh-rail-cd" data-tone=${cd.tone}>${cd.label}</span>` : nothing}
                </button>`;
              })}

              ${smartGroups.map(g => {
                const selected = active?.kind === 'venue' && venueGroup?.key === g.key;
                return html`<button
                  type="button"
                  role="tab"
                  class="sh-rail-pill"
                  data-kind="venue"
                  data-active=${String(selected)}
                  aria-selected=${String(selected)}
                  @click=${() => actions.onSelect({ kind: 'venue', key: g.key })}
                >
                  <span class="sh-rail-tag">${t('paper.ddl.smartTag')}</span>
                  <span class="sh-rail-name">${g.key === 'unassigned' ? t('paper.ddl.unassignedVenue') : g.venue}</span>
                  <span class="sh-rail-count">${g.paper_count}</span>
                </button>`;
              })}

              ${data.all_papers.length > 0
                ? html`<button
                    type="button"
                    role="tab"
                    class="sh-rail-pill"
                    data-kind="all"
                    data-active=${String(active?.kind === 'all')}
                    aria-selected=${String(active?.kind === 'all')}
                    @click=${() => actions.onSelect({ kind: 'all' })}
                  >
                    <span class="sh-rail-name">${t('paper.ddl.allPapersTab')}</span>
                    <span class="sh-rail-count">${data.all_papers.length}</span>
                  </button>`
                : nothing}
            </nav>

            <div class="sh-body">
              ${campaign
                ? renderCampaignHero(campaign, state, canCollect, isCollectingAll, actions)
                : venueGroup
                  ? renderVenueGroupHero(venueGroup, state, canCollect, isCollectingAll, actions)
                  : renderAllPapersHero(data, state, canCollect, isCollectingAll, actions)}

              ${state.exportDrawerOpen && canCollect
                ? html`<div class="sh-export-box" data-part="export-box">
                    <div class="sh-export-row">
                      <label class="sh-field sh-field--grow">
                        <span class="sh-field-label">${t('paper.ddl.exportDirLabel')}</span>
                        <input
                          type="text"
                          class="sh-input"
                          .value=${state.exportDirInput}
                          placeholder="~/submissions/acl-2027"
                          @input=${(e: Event) => actions.onExportDirChange((e.target as HTMLInputElement).value)}
                        />
                      </label>
                      <button
                        type="button"
                        class="sh-btn sh-btn--primary"
                        ?disabled=${isCollectingAll || !state.exportDirInput.trim()}
                        @click=${actions.onExportBundleDir}
                      >${state.collectingBusy === 'all-export' ? t('paper.ddl.packaging') : t('paper.ddl.confirmExport')}</button>
                    </div>
                    ${campaign
                      ? html`<label class="sh-checkbox-row">
                          <input
                            type="checkbox"
                            .checked=${state.exportMarkPackaged}
                            @change=${(e: Event) => actions.onExportMarkPackagedChange((e.target as HTMLInputElement).checked)}
                          />
                          <span>${t('paper.ddl.markPackagedAfterExport')}</span>
                        </label>`
                      : nothing}
                  </div>`
                : nothing}

              ${state.lastReceipt
                ? html`<div class="sh-receipt-banner" data-part="export-receipt" role="status">
                    <div class="sh-receipt-top">
                      <strong>${t('paper.ddl.exportDoneTitle', { count: state.lastReceipt.paper_count })}</strong>
                      <span class="sh-meta-text">${formatBytesCompact(state.lastReceipt.total_bytes)}</span>
                    </div>
                    ${state.lastReceipt.export_path
                      ? html`<code class="sh-receipt-path">${state.lastReceipt.export_path}</code>`
                      : nothing}
                    <div class="sh-receipt-stats">
                      <span class="sh-badge" data-tone="good">${t('paper.ddl.readyCount', { count: state.lastReceipt.ready_count })}</span>
                      ${state.lastReceipt.warning_count > 0
                        ? html`<span class="sh-badge" data-tone="warn">${t('paper.ddl.warnCount', { count: state.lastReceipt.warning_count })}</span>`
                        : nothing}
                      ${state.lastReceipt.missing_pdf_count > 0
                        ? html`<span class="sh-badge" data-tone="bad">${t('paper.ddl.missingPdfCount', { count: state.lastReceipt.missing_pdf_count })}</span>`
                        : nothing}
                    </div>
                  </div>`
                : nothing}

              ${items.length === 0
                ? html`<div class="sh-empty">
                    <p>${t('paper.ddl.emptyList')}</p>
                    <span class="sh-subtitle">${t('paper.ddl.emptyHint')}</span>
                  </div>`
                : html`<div class="sh-paper-list">
                    ${repeat(
                      items,
                      p => p.key,
                      p => renderPaperCard(p, campaign, state, actions),
                    )}
                  </div>`}

              ${campaign && unpinnedPool.length > 0
                ? html`<div class="sh-pin-section">
                    <button
                      type="button"
                      class="sh-btn sh-btn--ghost sh-btn--sm"
                      aria-expanded=${String(state.pinPickerOpen)}
                      @click=${actions.onTogglePinPicker}
                    >${t('paper.ddl.pinMorePapers', { count: unpinnedPool.length })}</button>
                    ${state.pinPickerOpen
                      ? html`<div class="sh-pin-list">
                          ${unpinnedPool.map(p => html`<div class="sh-pin-row">
                            <div class="sh-pin-info">
                              <strong>${p.title}</strong>
                              <span class="sh-meta-text">${[p.project_name, p.normalized_venue?.display || p.venue_hint || ''].filter(Boolean).join(' · ')}</span>
                            </div>
                            <button
                              type="button"
                              class="sh-btn sh-btn--secondary sh-btn--sm"
                              @click=${() => actions.onPinPaper(campaign.id, p)}
                            >${t('paper.ddl.pinBtn')}</button>
                          </div>`)}
                        </div>`
                      : nothing}
                  </div>`
                : nothing}
            </div>`}
  </section>`;
}

function renderCampaignHero(
  campaign: SubmissionCampaign,
  state: SubmissionHubViewState,
  canCollect: boolean,
  isCollectingAll: boolean,
  actions: SubmissionHubActions,
): TemplateResult {
  const { t } = actions;
  const subCd = formatDeadlineCountdown(campaign.submission_deadline_ms, state.nowMs, t);
  const absCd = formatDeadlineCountdown(campaign.abstract_deadline_ms, state.nowMs, t);
  const target = campaign.target_count;
  const pct = target && target > 0 ? Math.min(100, Math.round((campaign.collected_count / target) * 100)) : null;

  return html`<div class="sh-hero" data-part="campaign-hero">
    <div class="sh-hero-top">
      <div class="sh-hero-titles">
        <div class="sh-hero-title-row">
          <h4 class="sh-hero-title">${campaign.title}</h4>
          <span class="sh-meta-pill">${campaign.normalized_venue?.display || campaign.venue}</span>
          ${campaign.auto_collect
            ? html`<span class="sh-badge" data-tone="good">${t('paper.ddl.autoCollectOn')}</span>`
            : nothing}
        </div>
        <div class="sh-hero-deadlines">
          ${subCd
            ? html`<span class="sh-ddl-chip" data-tone=${subCd.tone}>
                ${t('paper.ddl.fullPaperLabel')}: ${subCd.label}
                (${formatAbsoluteDeadline(campaign.submission_deadline_ms, campaign.deadline_timezone)})
              </span>`
            : nothing}
          ${absCd
            ? html`<span class="sh-ddl-chip" data-tone=${absCd.tone}>
                ${t('paper.ddl.abstractLabel')}: ${absCd.label}
              </span>`
            : nothing}
        </div>
      </div>
      <div class="sh-hero-manage">
        <button
          type="button"
          class="sh-btn sh-btn--ghost sh-btn--sm"
          @click=${() => actions.onOpenEditForm(campaign)}
        >${t('paper.ddl.editBtn')}</button>
        <button
          type="button"
          class="sh-btn sh-btn--ghost sh-btn--sm sh-btn--danger"
          @click=${() => actions.onDeleteCampaign(campaign)}
        >${t('common.delete')}</button>
      </div>
    </div>

    ${pct !== null
      ? html`<div class="sh-progress-wrap">
          <div class="sh-progress-label">
            <span>${t('paper.ddl.targetProgress', { collected: campaign.collected_count, target: target! })}</span>
            <span>${pct}%</span>
          </div>
          <div class="sh-progress-track">
            <div class="sh-progress-fill" style=${`width:${pct}%`}></div>
          </div>
        </div>`
      : nothing}

    <div class="sh-kpi-strip">
      <span class="sh-kpi" data-tone="neutral">${t('paper.ddl.collectedCount', { count: campaign.collected_count })}</span>
      <span class="sh-kpi" data-tone="good">${t('paper.ddl.readyCount', { count: campaign.ready_count })}</span>
      ${campaign.attention_count > 0
        ? html`<span class="sh-kpi" data-tone="warn">${t('paper.ddl.attentionCount', { count: campaign.attention_count })}</span>`
        : nothing}
      ${campaign.blocker_count > 0
        ? html`<span class="sh-kpi" data-tone="bad">${t('paper.ddl.blockerPapersCount', { count: campaign.blocker_count })}</span>`
        : nothing}
      ${campaign.submitted_count > 0
        ? html`<span class="sh-kpi" data-tone="good">${t('paper.ddl.submittedCount', { count: campaign.submitted_count })}</span>`
        : nothing}
    </div>

    ${renderPolicyStrip(campaign.policy, t)}

    <div class="sh-collect-bar">
      <button
        type="button"
        class="sh-btn sh-btn--primary"
        data-action="collect-zip"
        ?disabled=${!canCollect || isCollectingAll}
        @click=${actions.onDownloadBundleZip}
      >${state.collectingBusy === 'all-zip' ? t('paper.ddl.packaging') : t('paper.ddl.collectZipCta')}</button>
      <button
        type="button"
        class="sh-btn sh-btn--secondary"
        data-action="collect-dir-toggle"
        ?disabled=${!canCollect || isCollectingAll}
        @click=${actions.onToggleExportDrawer}
      >${t('paper.ddl.exportDirCta')}</button>
    </div>
  </div>`;
}

function renderVenueGroupHero(
  group: SmartVenueGroup,
  state: SubmissionHubViewState,
  canCollect: boolean,
  isCollectingAll: boolean,
  actions: SubmissionHubActions,
): TemplateResult {
  const { t } = actions;
  const label = group.key === 'unassigned' ? t('paper.ddl.unassignedVenue') : group.venue;
  return html`<div class="sh-hero" data-part="venue-hero">
    <div class="sh-hero-top">
      <div class="sh-hero-titles">
        <div class="sh-hero-title-row">
          <h4 class="sh-hero-title">${label}</h4>
          <span class="sh-meta-pill">${t('paper.ddl.smartAutoCollected')}</span>
        </div>
        <span class="sh-subtitle">${t('paper.ddl.smartHeroHint')}</span>
      </div>
      ${group.key !== 'unassigned'
        ? html`<button
            type="button"
            class="sh-btn sh-btn--secondary sh-btn--sm"
            data-action="save-smart-as-ddl"
            @click=${() => actions.onOpenCreateForm({
              venue: group.venue,
              title: t('paper.ddl.defaultTitle', { venue: group.venue }),
              targetCount: Math.max(group.paper_count, 5),
            })}
          >${t('paper.ddl.saveAsDdl')}</button>`
        : nothing}
    </div>

    <div class="sh-kpi-strip">
      <span class="sh-kpi" data-tone="neutral">${t('paper.ddl.collectedCount', { count: group.paper_count })}</span>
      <span class="sh-kpi" data-tone="good">${t('paper.ddl.readyCount', { count: group.ready_count })}</span>
      ${group.attention_count > 0
        ? html`<span class="sh-kpi" data-tone="warn">${t('paper.ddl.attentionCount', { count: group.attention_count })}</span>`
        : nothing}
      ${group.blocker_count > 0
        ? html`<span class="sh-kpi" data-tone="bad">${t('paper.ddl.blockerPapersCount', { count: group.blocker_count })}</span>`
        : nothing}
    </div>

    ${renderPolicyStrip(group.policy, t)}

    <div class="sh-collect-bar">
      <button
        type="button"
        class="sh-btn sh-btn--primary"
        data-action="collect-zip"
        ?disabled=${!canCollect || isCollectingAll}
        @click=${actions.onDownloadBundleZip}
      >${state.collectingBusy === 'all-zip' ? t('paper.ddl.packaging') : t('paper.ddl.collectZipCta')}</button>
      <button
        type="button"
        class="sh-btn sh-btn--secondary"
        data-action="collect-dir-toggle"
        ?disabled=${!canCollect || isCollectingAll}
        @click=${actions.onToggleExportDrawer}
      >${t('paper.ddl.exportDirCta')}</button>
    </div>
  </div>`;
}

function renderAllPapersHero(
  data: SubmissionHubData,
  state: SubmissionHubViewState,
  canCollect: boolean,
  isCollectingAll: boolean,
  actions: SubmissionHubActions,
): TemplateResult {
  const { t } = actions;
  return html`<div class="sh-hero" data-part="all-hero">
    <div class="sh-hero-top">
      <div class="sh-hero-titles">
        <h4 class="sh-hero-title">${t('paper.ddl.allPapersTitle', { count: data.all_papers.length })}</h4>
        <span class="sh-subtitle">${t('paper.ddl.allPapersHint')}</span>
      </div>
    </div>
    <div class="sh-collect-bar">
      <button
        type="button"
        class="sh-btn sh-btn--primary"
        ?disabled=${!canCollect || isCollectingAll}
        @click=${actions.onDownloadBundleZip}
      >${state.collectingBusy === 'all-zip' ? t('paper.ddl.packaging') : t('paper.ddl.collectZipCta')}</button>
      <button
        type="button"
        class="sh-btn sh-btn--secondary"
        ?disabled=${!canCollect || isCollectingAll}
        @click=${actions.onToggleExportDrawer}
      >${t('paper.ddl.exportDirCta')}</button>
    </div>
  </div>`;
}
