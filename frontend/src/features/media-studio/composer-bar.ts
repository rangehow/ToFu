/**
 * Calm Editorial unified multimodal generation controller:
 * - Composer bar (`#igModeToolbar`): 4-modality switcher (Image / Video / Music / Speech),
 *   subscription-backed dynamic model picker (zero hardcoded models), schema-driven
 *   primary & advanced parameter controls, first/last frame & reference upload,
 *   subscription provenance & live cost estimate strip — rendered declaratively with `lit-html`.
 * - Standalone Creation Studio & Asset Gallery (`#mediaStudioGalleryModal`):
 *   durable reload hydration from `GET /api/v4/media/generations`, real-time
 *   PushHub `media_generation` updates, visibility-aware sequential fallback polling,
 *   in-flight progress cards with Cancel, lightbox preview, multi-image comparison,
 *   Remix, and seamless handoffs to Slides, Cinema/Video, and Paper workspaces.
 */
import { html, nothing, svg, type TemplateResult } from 'lit-html';
import { live } from 'lit-html/directives/live.js';
import { repeat } from 'lit-html/directives/repeat.js';
import { apiTransport } from '../../api/transport';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import { createMediaEndpoints } from '../../api/endpoint-registry/media';
import { submitTurnIntent, type TypedTurnIntent } from '../../conversation/application/turn-intent';
import {
  isTaskPushConnected,
  subscribeTaskPushReconnect,
  subscribeTaskPushStatusChange,
} from '../../core/task-event-transport';
import { isDocumentEffectivelyHidden } from '../../core/native-bridge';
import { featureRegistry } from '../../feature-registry';
import { _i18nLang, t } from '../../i18n';
import type {
  CreateMediaGenerationRequest,
  MediaCapabilitiesCatalog,
  MediaGenerationJob,
  MediaInputRef,
  MediaInputRole,
  MediaModality,
  MediaModelCapability,
  ParameterField,
} from './types';
import {
  MODALITY_META,
  MODALITY_ORDER,
  defaultParamsForModel,
  formatPricingEstimate,
  formatSubscriptionProvenance,
  groupModelsByProvider,
  isTerminalStatus,
  modelsForModality,
  normalizeParamValue,
  quotaStatusBadge,
  splitParameterFields,
} from './parameter-controls';
import {
  jobToMediaCardModel,
  sanitizeMediaCardUrl,
  wireUnifiedMediaCardInteractions,
  type UnifiedMediaAssetView,
  type UnifiedMediaCardModel,
} from './media-card';
import { renderUnifiedMediaCardTemplate, safeLitRender } from './media-card-view';

export type MediaStudioApiClient = ReturnType<typeof createMediaEndpoints>;
const _defaultMediaApi: MediaStudioApiClient = createMediaEndpoints(
  createEndpointPorts(apiTransport, () => _i18nLang || 'zh'),
);

/** Fallback poll cadence when PushHub is disconnected (existing contract: 2500ms). */
const MEDIA_JOB_POLL_INTERVAL_MS = 2500;

export interface MediaStudioRuntimePorts {
  api?: MediaStudioApiClient;
  getActiveConversationId?: () => string | undefined;
  openSettings?: (tab?: string) => void;
  openLightbox?: (src: string, caption?: string) => void;
  focusPromptInput?: (text?: string) => void;
  exitCreativeMode?: () => void;
  enterCreativeMode?: () => void;
  onJobUpdated?: (job: MediaGenerationJob) => void;
  notify?: (message: string, level?: 'info' | 'success' | 'warn' | 'error') => void;
  submitIntent?: (convId: string, intent: TypedTurnIntent) => void | Promise<unknown>;
  subscribePush?: (
    channel: string,
    taskId: string,
    handler: (frame: Record<string, unknown>) => void,
  ) => (() => void) | void;
  sharePublicPage?: (payload: {
    media_asset_id?: string;
    title?: string;
    kind?: string;
    mime?: string;
    filename?: string;
    summary?: string;
  }) => Promise<void> | void;
}

export interface ExternalMediaHandoffPayload {
  modality?: MediaModality;
  assetUrl?: string;
  assetId?: string;
  name?: string;
  prompt?: string;
  role?: MediaInputRole;
  sourceStudio?: 'paper' | 'cinema' | 'slides' | string;
}

export interface MediaStudioStateSnapshot {
  modality: MediaModality;
  catalog: MediaCapabilitiesCatalog | null;
  loadingCatalog: boolean;
  selectedModelId: string;
  selectedProviderId: string;
  params: Record<string, unknown>;
  inputRefs: MediaInputRef[];
  advancedOpen: boolean;
  galleryOpen: boolean;
  galleryFilter: MediaModality | 'all';
  jobs: MediaGenerationJob[];
  submitting: boolean;
}

interface PollEntry {
  timer: ReturnType<typeof setTimeout> | null;
  inFlight: boolean;
  generation: number;
}

function defaultInputRoleForModality(modality: MediaModality): MediaInputRole {
  if (modality === 'video') return 'first_frame';
  if (modality === 'music' || modality === 'speech') return 'source_audio';
  return 'reference_image';
}

function svgIconTemplate(paths: readonly string[], size = 14): TemplateResult {
  return html`<svg
    width=${size}
    height=${size}
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="1.9"
    stroke-linecap="round"
    stroke-linejoin="round"
    aria-hidden="true"
  >
    ${paths.map((d) => svg`<path d=${d} />`)}
  </svg>`;
}

export class UnifiedMediaStudioController {
  private readonly doc: Document;
  private readonly ports: MediaStudioRuntimePorts;
  private readonly api: MediaStudioApiClient;
  private state: MediaStudioStateSnapshot = {
    modality: 'image',
    catalog: null,
    loadingCatalog: false,
    selectedModelId: '',
    selectedProviderId: '',
    params: {},
    inputRefs: [],
    advancedOpen: false,
    galleryOpen: false,
    galleryFilter: 'all',
    jobs: [],
    submitting: false,
  };
  private pollStates = new Map<string, PollEntry>();
  private pollGeneration = 0;
  private pushUnsubscribe: (() => void) | null = null;
  private reconnectUnsubscribe: (() => void) | null = null;
  private statusUnsubscribe: (() => void) | null = null;
  private lifecycleAbort: AbortController | null = null;
  private modelDropdownOpen = false;
  private mountedToolbar: HTMLElement | null = null;
  private galleryOverlay: HTMLElement | null = null;
  private galleryBackdropBound = false;
  private lightboxEl: HTMLElement | null = null;
  private lightboxState: { open: boolean; src: string; caption: string } = {
    open: false,
    src: '',
    caption: '',
  };
  private globalWired = false;
  private latestGalleryCards = new Map<string, UnifiedMediaCardModel>();

  constructor(doc: Document = document, ports: MediaStudioRuntimePorts = {}) {
    this.doc = doc;
    this.ports = ports;
    this.api = ports.api ?? _defaultMediaApi;
  }

  getState(): Readonly<MediaStudioStateSnapshot> {
    return this.state;
  }

  getSelectedModel(): MediaModelCapability | null {
    const models = modelsForModality(this.state.catalog, this.state.modality);
    if (!models.length) return null;
    if (this.state.selectedModelId) {
      const exact = models.find(
        (m) => m.model_id === this.state.selectedModelId
          && (!this.state.selectedProviderId || m.provider_id === this.state.selectedProviderId),
      );
      if (exact) return exact;
      const byModel = models.find((m) => m.model_id === this.state.selectedModelId);
      if (byModel) return byModel;
    }
    return models[0];
  }

  /** Hydrate catalog from `GET /api/v4/media/capabilities` and render toolbar. */
  async refreshCapabilities(): Promise<MediaCapabilitiesCatalog | null> {
    this.state.loadingCatalog = true;
    this.renderToolbar();
    try {
      const catalog = await this.api.capabilities();
      this.state.catalog = catalog;
      this.syncModelSelectionForModality(this.state.modality);
      return catalog;
    } finally {
      this.state.loadingCatalog = false;
      this.renderToolbar();
    }
  }

  /** Set a pre-loaded catalog directly (used by unit tests and visual audit harness). */
  setCatalog(catalog: MediaCapabilitiesCatalog): void {
    this.state.catalog = catalog;
    this.syncModelSelectionForModality(this.state.modality);
    this.renderToolbar();
  }

  /** Hydrate persisted jobs from `GET /api/v4/media/generations` (survives reload). */
  async refreshJobs(): Promise<MediaGenerationJob[]> {
    const resp = await this.api.listGenerations({ limit: 60 });
    if (resp && Array.isArray(resp.generations)) {
      const byId = new Map<string, MediaGenerationJob>();
      for (const job of resp.generations) {
        byId.set(job.generation_id, job);
      }
      for (const local of this.state.jobs) {
        const server = byId.get(local.generation_id);
        if (!server) {
          if (!isTerminalStatus(local.status)) byId.set(local.generation_id, local);
        } else if (local.updated_at_ms > server.updated_at_ms && !isTerminalStatus(server.status)) {
          byId.set(local.generation_id, local);
        }
      }
      this.state.jobs = Array.from(byId.values()).sort(
        (a, b) => (b.created_at_ms || 0) - (a.created_at_ms || 0),
      );
      for (const job of this.state.jobs) {
        if (!isTerminalStatus(job.status)) {
          this.ensureJobPolling(job.generation_id);
        }
      }
      this.renderGallery();
      this.renderToolbar();
    }
    return this.state.jobs;
  }

  /** Inject jobs directly (used by unit tests & 3-theme visual harness). */
  setJobs(jobs: MediaGenerationJob[]): void {
    this.state.jobs = [...jobs];
    this.renderGallery();
    this.renderToolbar();
  }

  mountToolbar(container: HTMLElement | null = this.doc.getElementById('igModeToolbar')): void {
    if (!container) return;
    this.mountedToolbar = container;
    this.ensureGlobalListeners();
    this.ensurePushSubscription();
    this.renderToolbar();
  }

  setModality(modality: MediaModality): void {
    if (!MODALITY_ORDER.includes(modality)) return;
    this.state.modality = modality;
    this.modelDropdownOpen = false;
    this.state.advancedOpen = false;
    this.syncModelSelectionForModality(modality);
    this.updatePromptInputPlaceholder();
    this.renderToolbar();
  }

  selectModel(modelId: string, providerId = ''): void {
    const models = modelsForModality(this.state.catalog, this.state.modality);
    const chosen = models.find(
      (m) => m.model_id === modelId && (!providerId || m.provider_id === providerId),
    ) || models.find((m) => m.model_id === modelId);
    if (!chosen) return;
    this.state.selectedModelId = chosen.model_id;
    this.state.selectedProviderId = chosen.provider_id;
    this.state.params = defaultParamsForModel(chosen, this.state.params);
    this.modelDropdownOpen = false;
    this.renderToolbar();
  }

  setParam(key: string, rawValue: unknown): void {
    const model = this.getSelectedModel();
    const field = model?.parameters.find((f) => f.key === key);
    this.state.params = {
      ...this.state.params,
      [key]: field ? normalizeParamValue(field, rawValue) : rawValue,
    };
    this.renderToolbar();
  }

  addInputRef(ref: MediaInputRef): void {
    if (ref.role === 'first_frame' || ref.role === 'last_frame') {
      this.state.inputRefs = [
        ...this.state.inputRefs.filter((r) => r.role !== ref.role),
        ref,
      ];
    } else {
      this.state.inputRefs = [...this.state.inputRefs, ref];
    }
    this.renderToolbar();
  }

  removeInputRef(index: number): void {
    this.state.inputRefs = this.state.inputRefs.filter((_, i) => i !== index);
    this.renderToolbar();
  }

  clearInputRefs(): void {
    this.state.inputRefs = [];
    this.renderToolbar();
  }

  openGallery(filter?: MediaModality | 'all'): void {
    if (filter) this.state.galleryFilter = filter;
    this.state.galleryOpen = true;
    this.ensureGlobalListeners();
    this.ensurePushSubscription();
    this.ensureGalleryModal();
    this.renderGallery();
    if (this.galleryOverlay) {
      this.galleryOverlay.classList.add('is-open');
    }
    void this.refreshJobs().catch((err) => {
      this.handleBackgroundRequestError('refreshJobs', err);
    });
  }

  closeGallery(): void {
    this.state.galleryOpen = false;
    this.galleryOverlay?.classList.remove('is-open');
  }

  /** Receive a figure, media asset, or creative prompt from Paper Studio, Slide Studio, or Cinema Director. */
  receiveExternalAsset(payload: ExternalMediaHandoffPayload): void {
    const safeUrl = payload.assetUrl ? sanitizeMediaCardUrl(payload.assetUrl) : '';
    const hasPrompt = Boolean(payload.prompt?.trim());
    if (!safeUrl && !payload.assetId && !hasPrompt) return;
    const targetModality: MediaModality = payload.modality && MODALITY_ORDER.includes(payload.modality)
      ? payload.modality
      : 'image';
    this.ports.enterCreativeMode?.();
    this.setModality(targetModality);
    if (safeUrl || payload.assetId) {
      const role: MediaInputRole = payload.role ?? defaultInputRoleForModality(targetModality);
      this.addInputRef({
        role,
        asset_id: payload.assetId,
        url: payload.assetId ? undefined : safeUrl,
        name: payload.name || t('mediaStudio.remixRefName'),
      });
    }
    this.closeGallery();
    this.ports.focusPromptInput?.(payload.prompt || '');
    if (safeUrl || payload.assetId) {
      this.ports.notify?.(t('mediaStudio.notify.remixLoaded'), 'info');
    }
  }

  /** Submit current prompt + schema-driven params to `POST /api/v4/media/generations`. */
  async submitFromPrompt(promptRaw: string): Promise<MediaGenerationJob | null> {
    const prompt = promptRaw.trim();
    if (!prompt) {
      this.ports.notify?.(t('mediaStudio.notify.enterPrompt'), 'warn');
      return null;
    }
    const model = this.getSelectedModel();
    if (!model) {
      this.ports.notify?.(MODALITY_META[this.state.modality].emptyGuide, 'warn');
      return null;
    }
    this.state.submitting = true;
    this.renderToolbar();
    try {
      const waitSync = model.execution_protocol === 'sync'
        && (this.state.modality === 'image' || this.state.modality === 'speech');
      const req: CreateMediaGenerationRequest = {
        modality: this.state.modality,
        prompt,
        model_id: model.model_id,
        provider_id: model.provider_id,
        conversation_id: this.ports.getActiveConversationId?.(),
        params: { ...this.state.params },
        input_refs: this.applicableInputRefs(model).map((entry) => entry.ref),
        wait: waitSync,
      };
      const job = await this.api.createGeneration(req);
      this.upsertJob(job);
      if (!isTerminalStatus(job.status)) {
        this.ensureJobPolling(job.generation_id);
        this.openGallery(job.modality);
      }
      return job;
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.ports.notify?.(t('mediaStudio.notify.failed', { error: msg }), 'error');
      return null;
    } finally {
      this.state.submitting = false;
      this.renderToolbar();
    }
  }

  async cancelJob(generationId: string): Promise<void> {
    const updated = await this.api.cancelGeneration(generationId);
    if (updated) {
      this.upsertJob(updated);
      this.stopJobPolling(generationId);
    }
  }

  async cancelActiveJobs(): Promise<void> {
    const active = this.state.jobs.filter((job) => !isTerminalStatus(job.status));
    await Promise.all(active.map((job) => this.cancelJob(job.generation_id).catch(() => undefined)));
  }

  remixFromCard(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): void {
    this.ports.enterCreativeMode?.();
    const targetModality: MediaModality = MODALITY_ORDER.includes(card.modality)
      ? card.modality
      : 'image';
    this.setModality(targetModality);
    if (card.modelId) {
      this.selectModel(card.modelId, card.providerId || '');
    }
    const chosenAsset = asset || card.assets[0];
    if (chosenAsset && (chosenAsset.assetId || chosenAsset.url)) {
      this.addInputRef({
        role: defaultInputRoleForModality(targetModality),
        asset_id: chosenAsset.assetId,
        url: chosenAsset.assetId ? undefined : chosenAsset.url,
        name: chosenAsset.filename || t('mediaStudio.remixRefName'),
      });
    }
    this.closeGallery();
    this.ports.focusPromptInput?.(card.prompt || '');
    this.ports.notify?.(t('mediaStudio.notify.remixLoaded'), 'info');
  }

  insertIntoChat(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): void {
    const chosen = asset || card.assets[0];
    const refUrl = chosen?.url || '';
    const label = MODALITY_META[card.modality]?.label || card.modality;
    this.closeGallery();
    this.ports.exitCreativeMode?.();
    const continueLead = t('mediaStudio.chatSnippetImage', { label });
    const snippet = card.modality === 'image' && refUrl
      ? `![${card.prompt || label}](${refUrl})\n\n${continueLead}`
      : `[${t('mediaStudio.chatSnippetAsset', { label, name: card.prompt || chosen?.filename || card.generationId })}](${refUrl})\n\n${continueLead}`;
    this.ports.focusPromptInput?.(snippet);
    this.ports.notify?.(t('mediaStudio.notify.insertedChat'), 'success');
  }

  async shareAssetPublic(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): Promise<void> {
    const chosen = asset || card.assets[0];
    if (!chosen?.assetId) {
      this.ports.notify?.(t('mediaStudio.notify.notPersisted'), 'warn');
      return;
    }
    const kind = card.modality === 'video'
      ? 'video'
      : card.modality === 'music' || card.modality === 'speech'
        ? 'audio'
        : 'image';
    const title = (card.prompt || chosen.filename || MODALITY_META[card.modality]?.label || card.modality).slice(0, 80);
    if (this.ports.sharePublicPage) {
      await this.ports.sharePublicPage({
        media_asset_id: chosen.assetId,
        title,
        kind,
        mime: chosen.mimeType,
        filename: chosen.filename,
        summary: card.prompt || undefined,
      });
      return;
    }
    const mod = await import('../deliverable-public-share');
    await mod.publishDeliverablePublicPage({
      media_asset_id: chosen.assetId,
      title,
      kind,
      mime: chosen.mimeType,
      filename: chosen.filename,
      summary: card.prompt || undefined,
    });
  }

  handoffToSlides(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): void {
    const chosen = asset || card.assets[0];
    const refUrl = chosen?.url || '';
    const convId = this.ports.getActiveConversationId?.() || '';
    const intent: TypedTurnIntent = {
      intent: 'slides.from_media',
      params: {
        assetUrl: refUrl,
        ...(chosen?.assetId ? { assetId: chosen.assetId } : {}),
        prompt: card.prompt || '',
      },
      displayLabel: t('mediaStudio.intent.slidesFromMedia'),
    };
    this.closeGallery();
    this.ports.exitCreativeMode?.();
    const dispatch = this.ports.submitIntent
      ? Promise.resolve(this.ports.submitIntent(convId, intent))
      : submitTurnIntent(convId, intent);
    void dispatch.then(() => {
      this.ports.notify?.(t('mediaStudio.notify.slidesIntentSent'), 'success');
    }).catch((err) => {
      const msg = err instanceof Error ? err.message : String(err);
      this.ports.notify?.(msg, 'error');
    });
  }

  handoffToVideo(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): void {
    const chosen = asset || card.assets[0];
    const refUrl = chosen?.url || '';
    const convId = this.ports.getActiveConversationId?.() || '';
    const intent: TypedTurnIntent = {
      intent: 'video.from_media',
      params: {
        assetUrl: refUrl,
        ...(chosen?.assetId ? { assetId: chosen.assetId } : {}),
        modality: card.modality,
        prompt: card.prompt || '',
      },
      displayLabel: t('mediaStudio.intent.videoFromMedia'),
    };
    this.closeGallery();
    this.ports.exitCreativeMode?.();
    const dispatch = this.ports.submitIntent
      ? Promise.resolve(this.ports.submitIntent(convId, intent))
      : submitTurnIntent(convId, intent);
    void dispatch.then(() => {
      this.ports.notify?.(t('mediaStudio.notify.videoIntentSent'), 'success');
    }).catch((err) => {
      const msg = err instanceof Error ? err.message : String(err);
      this.ports.notify?.(msg, 'error');
    });
  }

  /** Cross-studio handoff: send a generated media asset to the Paper workspace via typed `paper.chat.ask` TurnIntent. */
  handoffToPaper(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): void {
    const chosen = asset || card.assets[0];
    const refUrl = chosen?.url || '';
    const convId = this.ports.getActiveConversationId?.() || '';
    const intent: TypedTurnIntent = {
      intent: 'paper.chat.ask',
      params: {
        assetUrl: refUrl,
        ...(chosen?.assetId ? { assetId: chosen.assetId } : {}),
        modality: card.modality,
        prompt: card.prompt || '',
      },
      displayLabel: t('mediaStudio.intent.paperFromMedia'),
    };
    this.closeGallery();
    this.ports.exitCreativeMode?.();
    const dispatch = this.ports.submitIntent
      ? Promise.resolve(this.ports.submitIntent(convId, intent))
      : submitTurnIntent(convId, intent);
    void dispatch.then(() => {
      this.ports.notify?.(t('mediaStudio.notify.paperHandoffSent'), 'success');
    }).catch((err) => {
      const msg = err instanceof Error ? err.message : String(err);
      this.ports.notify?.(msg, 'error');
    });
  }

  openImageLightbox(src: string, caption = ''): void {
    if (this.ports.openLightbox) {
      this.ports.openLightbox(src, caption);
      return;
    }
    const safeSrc = sanitizeMediaCardUrl(src);
    if (!this.lightboxEl || !this.doc.body.contains(this.lightboxEl)) {
      const box = this.doc.createElement('div');
      box.className = 'ms-lightbox';
      this.doc.body.appendChild(box);
      this.lightboxEl = box;
    }
    this.lightboxState = { open: true, src: safeSrc, caption };
    this.renderLightbox();
  }

  private closeImageLightbox(): void {
    this.lightboxState = { ...this.lightboxState, open: false };
    this.renderLightbox();
  }

  private renderLightbox(): void {
    if (!this.lightboxEl) return;
    this.lightboxEl.classList.toggle('is-open', this.lightboxState.open);
    const { src, caption } = this.lightboxState;
    safeLitRender(
      html`<div class="ms-lightbox-backdrop" data-ms-lightbox-close="1" @click=${() => this.closeImageLightbox()}></div>
        <div class="ms-lightbox-stage" role="dialog" aria-modal="true" aria-label=${t('mediaStudio.lightbox.ariaLabel')}>
          <button
            type="button"
            class="ms-lightbox-close"
            data-ms-lightbox-close="1"
            aria-label=${t('mediaStudio.lightbox.close')}
            @click=${() => this.closeImageLightbox()}
          >×</button>
          <img class="ms-lightbox-img" src=${src} alt=${caption || t('mediaStudio.lightbox.previewAlt')} />
          <p class="ms-lightbox-caption">${caption}</p>
        </div>`,
      this.lightboxEl,
    );
  }

  dispose(): void {
    for (const generationId of [...this.pollStates.keys()]) {
      this.stopJobPolling(generationId);
    }
    this.pollStates.clear();
    this.pollGeneration += 1;
    this.lifecycleAbort?.abort();
    this.lifecycleAbort = null;
    this.globalWired = false;
    this.galleryBackdropBound = false;
    this.pushUnsubscribe?.();
    this.pushUnsubscribe = null;
    this.reconnectUnsubscribe?.();
    this.reconnectUnsubscribe = null;
    this.statusUnsubscribe?.();
    this.statusUnsubscribe = null;
    this.lightboxEl?.remove();
    this.lightboxEl = null;
  }

  private syncModelSelectionForModality(modality: MediaModality): void {
    const models = modelsForModality(this.state.catalog, modality);
    if (!models.length) {
      this.state.selectedModelId = '';
      this.state.selectedProviderId = '';
      this.state.params = {};
      return;
    }
    const existing = models.find(
      (m) => m.model_id === this.state.selectedModelId
        && (!this.state.selectedProviderId || m.provider_id === this.state.selectedProviderId),
    );
    const summary = this.state.catalog?.modalities.find((s) => s.modality === modality);
    const chosen = existing
      || (summary?.default_model_id
        ? models.find((m) => m.model_id === summary.default_model_id)
        : undefined)
      || models[0];
    this.state.selectedModelId = chosen.model_id;
    this.state.selectedProviderId = chosen.provider_id;
    this.state.params = defaultParamsForModel(chosen, this.state.params);
  }

  private updatePromptInputPlaceholder(): void {
    const textarea = this.doc.getElementById('userInput') as HTMLTextAreaElement | null;
    if (textarea) {
      textarea.placeholder = MODALITY_META[this.state.modality].placeholder;
    }
  }

  private upsertJob(job: MediaGenerationJob): void {
    const idx = this.state.jobs.findIndex((j) => j.generation_id === job.generation_id);
    if (idx >= 0) {
      this.state.jobs = [
        ...this.state.jobs.slice(0, idx),
        job,
        ...this.state.jobs.slice(idx + 1),
      ];
    } else {
      this.state.jobs = [job, ...this.state.jobs];
    }
    this.ports.onJobUpdated?.(job);
    this.renderGallery();
    this.renderToolbar();
  }

  private handleBackgroundRequestError(context: string, err: unknown): void {
    const msg = err instanceof Error ? err.message : String(err);
    console.warn(`[media-studio] ${context} failed:`, msg);
  }

  private ensurePushSubscription(): void {
    if (this.pushUnsubscribe || !this.ports.subscribePush) return;
    const unsub = this.ports.subscribePush('media_generation', '*', (frame) => {
      const genId = typeof frame.generationId === 'string' ? frame.generationId : '';
      if (!genId) return;
      const type = typeof frame.type === 'string' ? frame.type : '';
      if (type === 'media_generation.updated') {
        const existing = this.state.jobs.find((j) => j.generation_id === genId);
        if (existing) {
          this.upsertJob({
            ...existing,
            status: (frame.status as MediaGenerationJob['status']) || existing.status,
            progress_percent: typeof frame.progressPercent === 'number'
              ? frame.progressPercent : existing.progress_percent,
            stage_message: typeof frame.stageMessage === 'string'
              ? frame.stageMessage : existing.stage_message,
            model_id: typeof frame.modelId === 'string' ? frame.modelId : existing.model_id,
            provider_id: typeof frame.providerId === 'string' ? frame.providerId : existing.provider_id,
            updated_at_ms: typeof frame.updatedAtMs === 'number' ? frame.updatedAtMs : Date.now(),
          });
        } else {
          void this.api.getGeneration(genId).then((job: MediaGenerationJob | null) => {
            if (job) this.upsertJob(job);
          }).catch((err) => {
            this.handleBackgroundRequestError('getGeneration', err);
          });
        }
      } else if (type === 'media_generation.settled') {
        this.stopJobPolling(genId);
        void this.api.getGeneration(genId).then((job: MediaGenerationJob | null) => {
          if (job) this.upsertJob(job);
        }).catch((err) => {
          this.handleBackgroundRequestError('getGeneration', err);
        });
      }
    });
    if (typeof unsub === 'function') this.pushUnsubscribe = unsub;
    if (!this.reconnectUnsubscribe) {
      this.reconnectUnsubscribe = subscribeTaskPushReconnect(() => {
        if (this.state.jobs.some((job) => !isTerminalStatus(job.status))) {
          void this.refreshJobs().catch((err) => {
            this.handleBackgroundRequestError('refreshJobs', err);
          });
        }
      });
    }
    if (!this.statusUnsubscribe) {
      this.statusUnsubscribe = subscribeTaskPushStatusChange((connected) => {
        if (!connected) {
          for (const job of this.state.jobs) {
            if (!isTerminalStatus(job.status)) this.ensureJobPolling(job.generation_id);
          }
        } else {
          for (const jobId of [...this.pollStates.keys()]) {
            this.stopJobPolling(jobId);
          }
        }
      });
    }
  }

  /**
   * Start strictly sequential, visibility-aware fallback polling for an in-flight job:
   * - Zero overlapping async requests (`inFlight` gate)
   * - Pauses timer while `document.hidden === true`, resumes immediately on wake
   * - Push-first: arms zero timers while PushHub is connected
   */
  private ensureJobPolling(generationId: string): void {
    if (this.pollStates.has(generationId)) return;
    if (this.pushUnsubscribe && isTaskPushConnected()) return;
    this.ensureGlobalListeners();
    const entry: PollEntry = {
      timer: null,
      inFlight: false,
      generation: ++this.pollGeneration,
    };
    this.pollStates.set(generationId, entry);
    this.scheduleNextPollTick(generationId, entry);
  }

  private scheduleNextPollTick(generationId: string, entry: PollEntry): void {
    if (entry.timer !== null) {
      clearTimeout(entry.timer);
      entry.timer = null;
    }
    if (this.pollStates.get(generationId) !== entry) return;
    if (entry.inFlight || isDocumentEffectivelyHidden(this.doc)) return;
    if (this.pushUnsubscribe && isTaskPushConnected()) {
      this.stopJobPolling(generationId);
      return;
    }
    entry.timer = setTimeout(() => {
      entry.timer = null;
      void this.runPollTick(generationId, entry);
    }, MEDIA_JOB_POLL_INTERVAL_MS);
  }

  private async runPollTick(generationId: string, entry: PollEntry): Promise<void> {
    if (this.pollStates.get(generationId) !== entry || entry.inFlight || isDocumentEffectivelyHidden(this.doc)) return;
    if (entry.timer !== null) {
      clearTimeout(entry.timer);
      entry.timer = null;
    }
    entry.inFlight = true;
    try {
      const job = await this.api.getGeneration(generationId);
      if (this.pollStates.get(generationId) !== entry) return;
      if (!job) {
        this.stopJobPolling(generationId);
        return;
      }
      this.upsertJob(job);
      if (isTerminalStatus(job.status)) {
        this.stopJobPolling(generationId);
        return;
      }
    } catch {
      // Transient poll failure: schedule next sequential tick if still active.
    } finally {
      entry.inFlight = false;
      if (this.pollStates.get(generationId) === entry) {
        this.scheduleNextPollTick(generationId, entry);
      }
    }
  }

  private stopJobPolling(generationId: string): void {
    const entry = this.pollStates.get(generationId);
    if (!entry) return;
    if (entry.timer !== null) {
      clearTimeout(entry.timer);
      entry.timer = null;
    }
    this.pollStates.delete(generationId);
  }

  private ensureLifecycleSignal(): AbortSignal {
    if (!this.lifecycleAbort || this.lifecycleAbort.signal.aborted) {
      const AbortCtor = this.doc.defaultView?.AbortController ?? AbortController;
      this.lifecycleAbort = new AbortCtor();
    }
    return this.lifecycleAbort.signal;
  }

  private ensureGlobalListeners(): void {
    if (this.globalWired) return;
    this.globalWired = true;
    const signal = this.ensureLifecycleSignal();

    this.doc.addEventListener('visibilitychange', () => {
      if (isDocumentEffectivelyHidden(this.doc)) {
        for (const entry of this.pollStates.values()) {
          if (entry.timer !== null) {
            clearTimeout(entry.timer);
            entry.timer = null;
          }
        }
        return;
      }
      for (const [generationId, entry] of [...this.pollStates.entries()]) {
        if (!entry.inFlight) {
          void this.runPollTick(generationId, entry);
        }
      }
    }, { signal });

    this.doc.addEventListener('click', (ev) => {
      const target = ev.target as HTMLElement | null;
      if (this.modelDropdownOpen && !target?.closest('.ms-model-picker')) {
        this.modelDropdownOpen = false;
        this.renderToolbar();
      }
      if (this.state.advancedOpen && !target?.closest('.ms-adv-popover') && !target?.closest('[data-ms-action="toggle-advanced"]')) {
        this.state.advancedOpen = false;
        this.renderToolbar();
      }
      // Catch Remix / Insert / Share / Slides / Video / Paper actions emitted by Agent tool cards in conversation stream.
      const actionBtn = target?.closest<HTMLElement>('[data-media-action]');
      if (actionBtn && !actionBtn.closest('#mediaStudioGalleryModal') && !actionBtn.closest('#igModeToolbar')) {
        const action = actionBtn.dataset.mediaAction;
        if (
          action === 'remix'
          || action === 'insert-chat'
          || action === 'share-public'
          || action === 'import-slides'
          || action === 'import-video'
          || action === 'import-paper'
        ) {
          const genId = actionBtn.dataset.genId || '';
          const existing = this.state.jobs.find((j) => j.generation_id === genId);
          const card: UnifiedMediaCardModel = existing
            ? jobToMediaCardModel(existing)
            : {
                generationId: genId,
                modality: (actionBtn.dataset.modality as MediaModality) || 'image',
                status: 'ready',
                prompt: actionBtn.dataset.prompt || '',
                modelId: '',
                assets: actionBtn.dataset.assetUrl
                  ? [{
                      url: actionBtn.dataset.assetUrl,
                      assetId: actionBtn.dataset.assetId || undefined,
                      mimeType: actionBtn.dataset.mime || undefined,
                      filename: actionBtn.dataset.filename || undefined,
                      modality: (actionBtn.dataset.modality as MediaModality) || 'image',
                      ok: true,
                    }]
                  : [],
              };
          if (action === 'remix') this.remixFromCard(card);
          else if (action === 'insert-chat') this.insertIntoChat(card);
          else if (action === 'share-public') void this.shareAssetPublic(card);
          else if (action === 'import-slides') this.handoffToSlides(card);
          else if (action === 'import-video') this.handoffToVideo(card);
          else if (action === 'import-paper') this.handoffToPaper(card);
        }
      }
    }, { signal });
  }

  private renderPrimaryParamControl(field: ParameterField): TemplateResult {
    const val = this.state.params[field.key] ?? field.default_value;
    if (field.control_type === 'enum' && field.options?.length) {
      if (field.options.length <= 5) {
        return html`<div class="ig-seg ms-param-seg" role="group" aria-label=${field.label}>
          ${repeat(
            field.options,
            (opt) => String(opt.value),
            (opt) => {
              const active = String(val) === String(opt.value);
              return html`<button
                type="button"
                class=${`ig-pill${active ? ' active' : ''}`}
                data-ms-param-key=${field.key}
                data-ms-param-val=${String(opt.value)}
                title=${opt.hint || opt.label}
                aria-pressed=${active ? 'true' : 'false'}
                @click=${() => this.setParam(field.key, opt.value)}
              >${opt.label}</button>`;
            },
          )}
        </div>`;
      }
      return html`<label class="ms-select-wrap">
        <span class="ms-select-label">${field.label}</span>
        <select
          class="ms-select"
          data-ms-param-select=${field.key}
          aria-label=${field.label}
          .value=${live(String(val ?? ''))}
          @change=${(ev: Event) => this.setParam(field.key, (ev.currentTarget as HTMLSelectElement).value)}
        >
          ${field.options.map((opt) => html`<option value=${String(opt.value)} ?selected=${String(val) === String(opt.value)}>${opt.label}</option>`)}
        </select>
      </label>`;
    }
    if (field.control_type === 'boolean') {
      const checked = Boolean(val);
      return html`<button
        type="button"
        class=${`ms-toggle-pill${checked ? ' active' : ''}`}
        data-ms-param-bool=${field.key}
        aria-pressed=${checked ? 'true' : 'false'}
        @click=${() => this.setParam(field.key, !Boolean(this.state.params[field.key]))}
      >${field.label}</button>`;
    }
    return html`<label class="ms-num-wrap">
      <span class="ms-select-label">${field.label}</span>
      <input
        type="number"
        class="ms-num-input"
        data-ms-param-input=${field.key}
        .value=${live(String(val ?? ''))}
        min=${field.min != null ? String(field.min) : nothing}
        max=${field.max != null ? String(field.max) : nothing}
        step=${field.step != null ? String(field.step) : nothing}
        @change=${(ev: Event) => this.setParam(field.key, (ev.currentTarget as HTMLInputElement).value)}
      />
      ${field.unit ? html`<span class="ms-num-unit">${field.unit}</span>` : nothing}
    </label>`;
  }

  private applicableInputRefs(
    model: MediaModelCapability | null,
  ): Array<{ ref: MediaInputRef; index: number }> {
    if (!model) return [];
    const inputMods = new Set(model.input_modalities || []);
    const paramKeys = new Set((model.parameters || []).map((p) => p.key));
    const hasRefParam = (model.parameters || []).some(
      (p) => p.control_type === 'media_ref' || p.control_type === 'media_ref_list',
    );
    return this.state.inputRefs
      .map((ref, index) => ({ ref, index }))
      .filter(({ ref }) => {
        if (ref.role === 'first_frame') {
          return paramKeys.has('first_frame')
            || paramKeys.has('first_frame_image')
            || (model.modality === 'video' && inputMods.has('image'));
        }
        if (ref.role === 'last_frame') {
          return paramKeys.has('last_frame') || paramKeys.has('last_frame_image');
        }
        if (ref.role === 'source_audio') {
          return inputMods.has('audio');
        }
        if (ref.role === 'source_video') {
          return inputMods.has('video');
        }
        return inputMods.has('image') || hasRefParam;
      });
  }

  private handleReferenceFileChange(ev: Event, role: MediaInputRole): void {
    const fileInput = ev.currentTarget as HTMLInputElement;
    const file = fileInput.files?.[0];
    if (!file) return;
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result === 'string') {
        this.addInputRef({
          role,
          data_uri: reader.result,
          mime_type: file.type || 'image/png',
          name: file.name,
        });
      }
    };
    reader.readAsDataURL(file);
  }

  private renderAdvancedField(field: ParameterField): TemplateResult {
    const val = this.state.params[field.key] ?? field.default_value ?? '';
    if (field.control_type === 'media_ref' || field.control_type === 'media_ref_list') {
      const role: MediaInputRole = field.key === 'first_frame'
        ? 'first_frame'
        : field.key === 'last_frame'
          ? 'last_frame'
          : 'reference_image';
      const existing = this.state.inputRefs.filter((r) => r.role === role);
      return html`<div class="ms-adv-field">
        <div class="ms-adv-label">${field.label}${existing.length ? t('mediaStudio.toolbar.selectedCount', { count: existing.length }) : ''}</div>
        <label class="ms-file-btn">
          ${t('mediaStudio.toolbar.chooseLocalImage')}
          <input
            type="file"
            accept="image/*"
            class="ms-file-input"
            data-ms-ref-role=${role}
            @change=${(ev: Event) => this.handleReferenceFileChange(ev, role)}
          />
        </label>
      </div>`;
    }
    if (field.control_type === 'textarea') {
      return html`<label class="ms-adv-field">
        <span class="ms-adv-label">${field.label}</span>
        <textarea
          class="ms-adv-textarea"
          rows="3"
          data-ms-param-input=${field.key}
          placeholder=${field.placeholder || ''}
          .value=${live(String(val))}
          @change=${(ev: Event) => this.setParam(field.key, (ev.currentTarget as HTMLTextAreaElement).value)}
        ></textarea>
      </label>`;
    }
    if (field.control_type === 'enum' && field.options?.length) {
      return html`<label class="ms-adv-field">
        <span class="ms-adv-label">${field.label}</span>
        <select
          class="ms-adv-input"
          data-ms-param-select=${field.key}
          .value=${live(String(val))}
          @change=${(ev: Event) => this.setParam(field.key, (ev.currentTarget as HTMLSelectElement).value)}
        >
          ${field.options.map((opt) => html`<option value=${String(opt.value)} ?selected=${String(val) === String(opt.value)}>${opt.label}</option>`)}
        </select>
      </label>`;
    }
    if (field.control_type === 'boolean') {
      const checked = Boolean(val);
      return html`<label class="ms-adv-field ms-adv-check">
        <input
          type="checkbox"
          data-ms-param-checkbox=${field.key}
          .checked=${live(checked)}
          @change=${(ev: Event) => this.setParam(field.key, (ev.currentTarget as HTMLInputElement).checked)}
        />
        <span>${field.label}</span>
      </label>`;
    }
    const inputType = field.control_type === 'integer' || field.control_type === 'number' ? 'number' : 'text';
    return html`<label class="ms-adv-field">
      <span class="ms-adv-label">${field.label}</span>
      <input
        type=${inputType}
        class="ms-adv-input"
        data-ms-param-input=${field.key}
        .value=${live(String(val))}
        placeholder=${field.placeholder || ''}
        min=${field.min != null ? String(field.min) : nothing}
        max=${field.max != null ? String(field.max) : nothing}
        step=${field.step != null ? String(field.step) : nothing}
        @change=${(ev: Event) => this.setParam(field.key, (ev.currentTarget as HTMLInputElement).value)}
      />
    </label>`;
  }

  renderToolbar(): void {
    const container = this.mountedToolbar;
    if (!container) return;

    const modality = this.state.modality;
    const modMeta = MODALITY_META[modality];
    const models = modelsForModality(this.state.catalog, modality);
    const activeModel = this.getSelectedModel();
    const grouped = splitParameterFields(activeModel);
    const inflightCount = this.state.jobs.filter((j) => !isTerminalStatus(j.status)).length;
    const modelGroups = groupModelsByProvider(models);
    const modelLabel = this.state.loadingCatalog
      ? t('mediaStudio.toolbar.syncingCapabilities')
      : activeModel
        ? (activeModel.display_name || activeModel.model_id)
        : t('mediaStudio.toolbar.noUnlockedModel');

    const extraFields = [...grouped.reference, ...grouped.advanced];
    const hasExtra = extraFields.length > 0;
    const promptVal = (this.doc.getElementById('userInput') as HTMLTextAreaElement | null)?.value || '';
    const activeRefs = this.applicableInputRefs(activeModel);

    container.className = 'ig-toolbar ms-toolbar';
    safeLitRender(
      html`
        <div class="ms-toolbar-primary">
          <button
            type="button"
            class="ig-exit"
            data-ms-action="exit-creative"
            title=${t('toolbar.exitCreativeTooltip')}
            aria-label=${t('toolbar.exitCreativeTooltip')}
            @click=${(ev: Event) => { ev.stopPropagation(); this.ports.exitCreativeMode?.(); }}
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
          </button>

          <div class="ms-modality-bar" role="tablist" aria-label=${t('mediaStudio.toolbar.modalityTabsAria')}>
            ${repeat(
              MODALITY_ORDER,
              (m) => m,
              (m) => {
                const info = MODALITY_META[m];
                const summary = this.state.catalog?.modalities.find((s) => s.modality === m);
                const count = summary?.model_count ?? modelsForModality(this.state.catalog, m).length;
                const unlocked = summary ? summary.unlocked : count > 0;
                const isActive = m === modality;
                return html`<button
                  type="button"
                  class=${`ms-mod-tab${isActive ? ' active' : ''}${unlocked ? '' : ' is-locked'}`}
                  data-ms-modality=${m}
                  aria-pressed=${isActive ? 'true' : 'false'}
                  title=${unlocked
                    ? t('mediaStudio.toolbar.modalityCountTitle', { label: info.label, count })
                    : info.emptyGuide}
                  @click=${() => this.setModality(m)}
                >
                  <span class="ms-mod-icon">${svgIconTemplate(info.iconPaths, 14)}</span>
                  <span class="ms-mod-label">${info.shortLabel}</span>
                  <span class="ms-mod-count">${count}</span>
                </button>`;
              },
            )}
          </div>

          <div class=${`preset-toggle-wrapper ig-model-wrapper ms-model-picker${this.modelDropdownOpen ? ' open' : ''}`} id="igModelPicker">
            <button
              type="button"
              class="preset-toggle ig-preset"
              data-ms-action="toggle-model-dropdown"
              aria-expanded=${this.modelDropdownOpen ? 'true' : 'false'}
              @click=${(ev: Event) => {
                ev.stopPropagation();
                this.modelDropdownOpen = !this.modelDropdownOpen;
                this.renderToolbar();
              }}
            >
              <span class="ps-label" id="igModelLabel">${modelLabel}</span>
              <span class="ps-arrow"><svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"><polyline points="6 9 12 15 18 9"/></svg></span>
            </button>
            <div class="preset-dropdown ig-preset-dropdown" id="igModelDropdown">
              ${modelGroups.length
                ? repeat(
                    modelGroups,
                    (grp) => grp.providerId,
                    (grp) => {
                      const badge = quotaStatusBadge(grp.source);
                      return html`
                        <div class="ig-model-section">
                          <span>${grp.providerName}</span>
                          <span class=${`ms-quota-tag is-${badge.tone}`}>${badge.label}</span>
                        </div>
                        ${repeat(
                          grp.models,
                          (m) => `${m.provider_id}:${m.model_id}`,
                          (m) => {
                            const isSel = activeModel?.model_id === m.model_id && activeModel?.provider_id === m.provider_id;
                            const costText = formatPricingEstimate(m.pricing_estimate, this.state.params);
                            return html`<button
                              type="button"
                              class=${`ig-model-option${isSel ? ' active' : ''}`}
                              data-ms-select-model=${m.model_id}
                              data-ms-select-provider=${m.provider_id}
                              @click=${() => this.selectModel(m.model_id, m.provider_id)}
                            >
                              <span class="ig-model-info">
                                <span class="ig-model-name">${m.display_name || m.model_id}</span>
                                <span class="ms-model-subline">${m.model_id}${costText ? ` · ${costText}` : ''}</span>
                              </span>
                              <span class="ig-model-check" aria-hidden="true">${isSel ? '✓' : ''}</span>
                            </button>`;
                          },
                        )}
                      `;
                    },
                  )
                : html`<div class="ms-dropdown-empty">
                    <p>${modMeta.emptyGuide}</p>
                    <button
                      type="button"
                      class="ms-action-btn ms-action-primary"
                      data-ms-action="open-settings"
                      @click=${(ev: Event) => { ev.stopPropagation(); this.ports.openSettings?.('models-hub'); }}
                    >${t('mediaStudio.toolbar.bindCredentials')}</button>
                  </div>`}
            </div>
          </div>

          <div class="ms-primary-params">
            ${repeat(grouped.primary, (f) => `${modality}:${f.key}`, (f) => this.renderPrimaryParamControl(f))}
          </div>

          <span class="ig-flex"></span>

          ${hasExtra
            ? html`<button
                type="button"
                class=${`ms-tool-btn${this.state.advancedOpen ? ' active' : ''}`}
                data-ms-action="toggle-advanced"
                aria-expanded=${this.state.advancedOpen ? 'true' : 'false'}
                @click=${(ev: Event) => {
                  ev.stopPropagation();
                  this.state.advancedOpen = !this.state.advancedOpen;
                  this.renderToolbar();
                }}
              >${t('mediaStudio.toolbar.paramsButton')}${activeRefs.length ? ` (${activeRefs.length})` : ''}</button>`
            : nothing}

          <button
            type="button"
            class="ms-tool-btn"
            data-ms-action="open-gallery"
            @click=${(ev: Event) => { ev.stopPropagation(); this.openGallery('all'); }}
          >${t('mediaStudio.toolbar.galleryButton')}${inflightCount
            ? html`<span class="ms-live-pill">${inflightCount}</span>`
            : (this.state.jobs.length ? ` (${this.state.jobs.length})` : '')}</button>

          <button
            type="button"
            class="ig-generate-btn"
            id="igGenerateBtn"
            data-ms-action="generate"
            ?disabled=${!activeModel || this.state.submitting}
            @click=${(ev: Event) => {
              ev.stopPropagation();
              const input = this.doc.getElementById('userInput') as HTMLTextAreaElement | null;
              void this.submitFromPrompt(input?.value || '');
            }}
          >
            <span class="ig-gen-text">${this.state.submitting ? t('mediaStudio.toolbar.submitting') : modMeta.actionLabel}</span>
          </button>
        </div>

        ${activeModel
          ? html`<div class="ms-provenance-row">
              <span class="ms-prov-badge">${formatSubscriptionProvenance(activeModel.subscription_source)}</span>
              <span class="ms-cost-badge">${formatPricingEstimate(activeModel.pricing_estimate, this.state.params, promptVal)}</span>
              ${activeRefs.length
                ? html`<div class="ms-ref-list">
                    ${repeat(
                      activeRefs,
                      ({ ref, index }) => `${index}:${ref.role}:${ref.asset_id || ref.name || ''}`,
                      ({ ref, index }) => {
                        const roleLabel = ref.role === 'first_frame'
                          ? t('mediaStudio.toolbar.refFirstFrame')
                          : ref.role === 'last_frame'
                            ? t('mediaStudio.toolbar.refLastFrame')
                            : t('mediaStudio.toolbar.refImage');
                        return html`<span class="ms-ref-chip">
                          <span>${roleLabel}: ${ref.name || t('mediaStudio.toolbar.refSelected')}</span>
                          <button
                            type="button"
                            class="ms-ref-remove"
                            data-ms-remove-ref=${index}
                            aria-label=${t('mediaStudio.toolbar.removeRefAria')}
                            @click=${() => this.removeInputRef(index)}
                          >×</button>
                        </span>`;
                      },
                    )}
                  </div>`
                : nothing}
            </div>`
          : html`<div class="ms-provenance-row is-empty">
              <span class="ms-empty-guide">${modMeta.emptyGuide}</span>
              <button
                type="button"
                class="ms-link-inline"
                data-ms-action="open-settings"
                @click=${(ev: Event) => { ev.stopPropagation(); this.ports.openSettings?.('models-hub'); }}
              >${t('mediaStudio.toolbar.bindSubscription')}</button>
            </div>`}

        ${hasExtra && this.state.advancedOpen
          ? html`<div class="ms-adv-popover" role="dialog" aria-label=${t('mediaStudio.toolbar.advancedDialogAria')}>
              <div class="ms-adv-head">
                <span>${t('mediaStudio.toolbar.advancedTitle')}</span>
                <button
                  type="button"
                  class="ms-adv-close"
                  data-ms-action="close-advanced"
                  aria-label=${t('mediaStudio.lightbox.close')}
                  @click=${(ev: Event) => {
                    ev.stopPropagation();
                    this.state.advancedOpen = false;
                    this.renderToolbar();
                  }}
                >×</button>
              </div>
              <div class="ms-adv-grid">
                ${repeat(extraFields, (f) => `${modality}:${f.key}`, (f) => this.renderAdvancedField(f))}
              </div>
            </div>`
          : nothing}
      `,
      container,
    );
  }

  private ensureGalleryModal(): void {
    if (this.galleryOverlay && this.doc.body.contains(this.galleryOverlay)) {
      if (!this.galleryBackdropBound) {
        this.galleryBackdropBound = true;
        this.galleryOverlay.addEventListener('click', (ev) => {
          if (ev.target === this.galleryOverlay) this.closeGallery();
        }, { signal: this.ensureLifecycleSignal() });
      }
      return;
    }
    let existing = this.doc.getElementById('mediaStudioGalleryModal');
    if (!existing) {
      existing = this.doc.createElement('div');
      existing.id = 'mediaStudioGalleryModal';
      existing.className = 'ms-gallery-overlay';
      this.doc.body.appendChild(existing);
    }
    this.galleryOverlay = existing;
    this.galleryBackdropBound = true;
    this.galleryOverlay.addEventListener('click', (ev) => {
      if (ev.target === this.galleryOverlay) this.closeGallery();
    }, { signal: this.ensureLifecycleSignal() });
  }

  renderGallery(): void {
    if (!this.galleryOverlay) return;
    const filter = this.state.galleryFilter;
    const filtered = filter === 'all'
      ? this.state.jobs
      : this.state.jobs.filter((j) => j.modality === filter);

    const tabs: Array<{ id: MediaModality | 'all'; label: string }> = [
      { id: 'all', label: t('mediaStudio.gallery.filterAll', { count: this.state.jobs.length }) },
      ...MODALITY_ORDER.map((m) => ({
        id: m,
        label: t('mediaStudio.gallery.filterModality', {
          label: MODALITY_META[m].label,
          count: this.state.jobs.filter((j) => j.modality === m).length,
        }),
      })),
    ];

    const cardsById = new Map<string, UnifiedMediaCardModel>();
    const models = filtered.map((job) => {
      const model = jobToMediaCardModel(job);
      cardsById.set(model.generationId, model);
      return model;
    });
    this.latestGalleryCards = cardsById;

    safeLitRender(
      html`<div class="ms-gallery-panel" role="dialog" aria-modal="true" aria-label=${t('mediaStudio.gallery.title')}>
        <header class="ms-gallery-head">
          <div class="ms-gallery-title-group">
            <h3>${t('mediaStudio.gallery.title')}</h3>
            <span class="ms-gallery-sub">${t('mediaStudio.gallery.subtitle')}</span>
          </div>
          <button
            type="button"
            class="ms-gallery-close"
            data-ms-gallery-close="1"
            aria-label=${t('mediaStudio.lightbox.close')}
            @click=${() => this.closeGallery()}
          >×</button>
        </header>
        <nav class="ms-gallery-tabs" aria-label=${t('mediaStudio.gallery.filterAria')}>
          ${repeat(
            tabs,
            (tab) => tab.id,
            (tab) => html`<button
              type="button"
              class=${`ms-gallery-tab${tab.id === filter ? ' active' : ''}`}
              data-ms-gallery-filter=${tab.id}
              @click=${() => {
                this.state.galleryFilter = tab.id;
                this.renderGallery();
              }}
            >${tab.label}</button>`,
          )}
        </nav>
        <div class="ms-gallery-grid">
          ${models.length
            ? repeat(models, (card) => card.generationId, (card) => renderUnifiedMediaCardTemplate(card))
            : html`<div class="ms-gallery-empty">
                <p>${t('mediaStudio.gallery.emptyTitle')}</p>
                <span>${t('mediaStudio.gallery.emptyHint')}</span>
              </div>`}
        </div>
      </div>`,
      this.galleryOverlay,
    );

    const grid = this.galleryOverlay.querySelector<HTMLElement>('.ms-gallery-grid');
    if (grid) {
      wireUnifiedMediaCardInteractions(
        grid,
        (id) => this.latestGalleryCards.get(id),
        {
          onPreviewImage: (asset, _idx, card) => this.openImageLightbox(asset.url, card.prompt),
          onCancel: (id) => { void this.cancelJob(id); },
          onRetry: (card) => {
            this.setModality(card.modality);
            if (card.modelId) this.selectModel(card.modelId, card.providerId || '');
            void this.submitFromPrompt(card.prompt);
          },
          onRemix: (card, asset) => this.remixFromCard(card, asset),
          onInsertChat: (card, asset) => this.insertIntoChat(card, asset),
          onSharePublic: (card, asset) => { void this.shareAssetPublic(card, asset); },
          onImportSlides: (card, asset) => this.handoffToSlides(card, asset),
          onImportVideo: (card, asset) => this.handoffToVideo(card, asset),
          onImportPaper: (card, asset) => this.handoffToPaper(card, asset),
        },
        { signal: this.ensureLifecycleSignal() },
      );
    }
  }
}

let _singleton: UnifiedMediaStudioController | null = null;

export function getMediaStudioController(ports?: MediaStudioRuntimePorts): UnifiedMediaStudioController {
  if (!_singleton) {
    _singleton = new UnifiedMediaStudioController(document, ports);
  }
  return _singleton;
}

/** Cross-studio handoff entry point for Paper Studio, Slide Studio, and Cinema Director. */
export function openAssetInMediaStudio(payload: ExternalMediaHandoffPayload): void {
  const win = window as unknown as Record<string, unknown>;
  const existing = win.__TOFU_MEDIA_STUDIO__ as UnifiedMediaStudioController | undefined;
  const enterCreative = featureRegistry.enterImageGenMode as (() => void) | undefined;
  const controller = existing ?? getMediaStudioController({
    enterCreativeMode: () => {
      const isActive = document.querySelector('.input-box')?.classList.contains('ig-active');
      if (!isActive) enterCreative?.();
    },
    focusPromptInput: (text) => {
      const input = document.getElementById('userInput') as HTMLTextAreaElement | null;
      if (!input) return;
      if (typeof text === 'string') {
        input.value = text;
        input.dispatchEvent(new Event('input', { bubbles: true }));
      }
      input.focus();
    },
    notify: (msg, level) => {
      const toast = featureRegistry.showToast as ((m: string, l?: string) => void) | undefined;
      toast?.(msg, level || 'info');
    },
  });
  controller.receiveExternalAsset(payload);
}

featureRegistry._openInMediaStudio = openAssetInMediaStudio;

export function resetMediaStudioControllerForTests(): void {
  _singleton?.dispose();
  _singleton = null;
}
