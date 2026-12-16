/**
 * Calm Editorial unified multimodal generation controller:
 * - Composer bar (`#igModeToolbar`): 4-modality switcher (图片 / 视频 / 音乐 / 配音),
 *   subscription-backed dynamic model picker (zero hardcoded models), schema-driven
 *   primary & advanced parameter controls, first/last frame & reference upload,
 *   subscription provenance & live cost estimate strip.
 * - Standalone Creation Studio & Asset Gallery (`#mediaStudioGalleryModal`):
 *   durable reload hydration from `GET /api/v4/media/generations`, real-time
 *   PushHub `media_generation` updates, in-flight progress cards with Cancel,
 *   lightbox preview, multi-image comparison, Remix, and one-click handoff to
 *   Slides (`produce_slides`) and Narrated Video (`Cinema Director`).
 */
import { apiTransport } from '../../api/transport';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import { createMediaEndpoints } from '../../api/endpoint-registry/media';
import { submitTurnIntent, type TypedTurnIntent } from '../../conversation/application/turn-intent';
import {
  isTaskPushConnected,
  subscribeTaskPushReconnect,
  subscribeTaskPushStatusChange,
} from '../../core/task-event-transport';
import { _i18nLang, t } from '../../i18n';

export type MediaStudioApiClient = ReturnType<typeof createMediaEndpoints>;
const _defaultMediaApi: MediaStudioApiClient = createMediaEndpoints(
  createEndpointPorts(apiTransport, () => _i18nLang || 'zh'),
);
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
  renderUnifiedMediaCardHtml,
  wireUnifiedMediaCardInteractions,
  type UnifiedMediaAssetView,
  type UnifiedMediaCardModel,
} from './media-card';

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

function escapeHtml(raw: string): string {
  return String(raw)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function svgIcon(paths: readonly string[], size = 14): string {
  const body = paths.map((d) => `<path d="${d}"/>`).join('');
  return `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${body}</svg>`;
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
  private pollTimers = new Map<string, ReturnType<typeof setInterval>>();
  private pushUnsubscribe: (() => void) | null = null;
  private reconnectUnsubscribe: (() => void) | null = null;
  private statusUnsubscribe: (() => void) | null = null;
  private modelDropdownOpen = false;
  private mountedToolbar: HTMLElement | null = null;
  private galleryOverlay: HTMLElement | null = null;
  private lightboxEl: HTMLElement | null = null;
  private globalWired = false;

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
      // Preserve locally-known newer or in-flight jobs if a concurrent list read is stale.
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
    this.ensureGalleryModal();
    this.renderGallery();
    if (this.galleryOverlay) {
      this.galleryOverlay.classList.add('is-open');
    }
    void this.refreshJobs();
  }

  closeGallery(): void {
    this.state.galleryOpen = false;
    this.galleryOverlay?.classList.remove('is-open');
  }

  /** Submit current prompt + schema-driven params to `POST /api/v4/media/generations`. */
  async submitFromPrompt(promptRaw: string): Promise<MediaGenerationJob | null> {
    const prompt = promptRaw.trim();
    if (!prompt) {
      this.ports.notify?.('请先输入创作描述词', 'warn');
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
      this.ports.notify?.(`生成失败：${msg}`, 'error');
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
    const targetModality: MediaModality = card.modality === 'video' ? 'video' : 'image';
    this.setModality(targetModality);
    if (card.modelId) {
      this.selectModel(card.modelId, card.providerId || '');
    }
    const chosenAsset = asset || card.assets[0];
    if (chosenAsset && (chosenAsset.assetId || chosenAsset.url)) {
      this.addInputRef({
        role: targetModality === 'video' ? 'first_frame' : 'reference_image',
        asset_id: chosenAsset.assetId,
        url: chosenAsset.assetId ? undefined : chosenAsset.url,
        name: chosenAsset.filename || 'Remix 参考',
      });
    }
    this.closeGallery();
    this.ports.focusPromptInput?.(card.prompt || '');
    this.ports.notify?.('已载入 Remix 参考资产与提示词', 'info');
  }

  insertIntoChat(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): void {
    const chosen = asset || card.assets[0];
    const refUrl = chosen?.url || '';
    const label = MODALITY_META[card.modality]?.label || card.modality;
    this.closeGallery();
    this.ports.exitCreativeMode?.();
    const snippet = card.modality === 'image' && refUrl
      ? `![${card.prompt || label}](${refUrl})\n\n请基于这张${label}继续：`
      : `[${label}资产：${card.prompt || chosen?.filename || card.generationId}](${refUrl})\n\n请基于这份${label}资产继续：`;
    this.ports.focusPromptInput?.(snippet);
    this.ports.notify?.('已将资产插入当前对话输入框', 'success');
  }

  async shareAssetPublic(card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView): Promise<void> {
    const chosen = asset || card.assets[0];
    if (!chosen?.assetId) {
      this.ports.notify?.('该资产尚未持久化到资产库，暂不支持公网分享', 'warn');
      return;
    }
    const kind = card.modality === 'video'
      ? 'video'
      : card.modality === 'music' || card.modality === 'speech'
        ? 'audio'
        : 'image';
    const title = (card.prompt || chosen.filename || `${MODALITY_META[card.modality]?.label || 'Media'} Creation`).slice(0, 80);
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
      displayLabel: '将已生成视觉素材融入演示幻灯片',
    };
    this.closeGallery();
    this.ports.exitCreativeMode?.();
    const dispatch = this.ports.submitIntent
      ? Promise.resolve(this.ports.submitIntent(convId, intent))
      : submitTurnIntent(convId, intent);
    void dispatch.then(() => {
      this.ports.notify?.('已发送幻灯片制作意图', 'success');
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
      displayLabel: '将已生成素材导入解说视频制作流程',
    };
    this.closeGallery();
    this.ports.exitCreativeMode?.();
    const dispatch = this.ports.submitIntent
      ? Promise.resolve(this.ports.submitIntent(convId, intent))
      : submitTurnIntent(convId, intent);
    void dispatch.then(() => {
      this.ports.notify?.('已发送解说视频制作意图', 'success');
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
    if (!this.lightboxEl) {
      const box = this.doc.createElement('div');
      box.className = 'ms-lightbox';
      box.innerHTML = `<div class="ms-lightbox-backdrop" data-ms-lightbox-close="1"></div>`
        + `<div class="ms-lightbox-stage" role="dialog" aria-modal="true" aria-label="图片预览">`
        + `<button type="button" class="ms-lightbox-close" data-ms-lightbox-close="1" aria-label="关闭">×</button>`
        + `<img class="ms-lightbox-img" alt="" />`
        + `<p class="ms-lightbox-caption"></p>`
        + `</div>`;
      box.addEventListener('click', (ev) => {
        if ((ev.target as HTMLElement | null)?.closest('[data-ms-lightbox-close]')) {
          box.classList.remove('is-open');
        }
      });
      this.doc.body.appendChild(box);
      this.lightboxEl = box;
    }
    const img = this.lightboxEl.querySelector<HTMLImageElement>('.ms-lightbox-img');
    const cap = this.lightboxEl.querySelector<HTMLElement>('.ms-lightbox-caption');
    if (img) {
      img.src = src;
      img.alt = caption || 'Preview';
    }
    if (cap) cap.textContent = caption;
    this.lightboxEl.classList.add('is-open');
  }

  dispose(): void {
    for (const timer of this.pollTimers.values()) clearInterval(timer);
    this.pollTimers.clear();
    this.pushUnsubscribe?.();
    this.pushUnsubscribe = null;
    this.reconnectUnsubscribe?.();
    this.reconnectUnsubscribe = null;
    this.statusUnsubscribe?.();
    this.statusUnsubscribe = null;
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
          });
        }
      } else if (type === 'media_generation.settled') {
        this.stopJobPolling(genId);
        void this.api.getGeneration(genId).then((job: MediaGenerationJob | null) => {
          if (job) this.upsertJob(job);
        });
      }
    });
    if (typeof unsub === 'function') this.pushUnsubscribe = unsub;
    if (!this.reconnectUnsubscribe) {
      this.reconnectUnsubscribe = subscribeTaskPushReconnect(() => {
        if (this.state.jobs.some((job) => !isTerminalStatus(job.status))) {
          void this.refreshJobs();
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
          for (const jobId of [...this.pollTimers.keys()]) {
            this.stopJobPolling(jobId);
          }
        }
      });
    }
  }

  private ensureJobPolling(generationId: string): void {
    if (this.pollTimers.has(generationId)) return;
    // Push-first: when PushHub is connected and subscribed on `media_generation`,
    // live frames + onReconnect drive progress with zero periodic polling.
    if (this.pushUnsubscribe && isTaskPushConnected()) return;
    const timer = setInterval(() => {
      void this.api.getGeneration(generationId).then((job: MediaGenerationJob | null) => {
        if (!job) {
          this.stopJobPolling(generationId);
          return;
        }
        this.upsertJob(job);
        if (isTerminalStatus(job.status)) {
          this.stopJobPolling(generationId);
        }
      });
    }, 2500);
    this.pollTimers.set(generationId, timer);
  }

  private stopJobPolling(generationId: string): void {
    const timer = this.pollTimers.get(generationId);
    if (timer) {
      clearInterval(timer);
      this.pollTimers.delete(generationId);
    }
  }

  private ensureGlobalListeners(): void {
    if (this.globalWired) return;
    this.globalWired = true;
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
      // Also catch Remix / Insert / Share / Slides / Video actions emitted by Agent tool cards in conversation stream!
      const actionBtn = target?.closest<HTMLElement>('[data-media-action]');
      if (actionBtn && !actionBtn.closest('#mediaStudioGalleryModal') && !actionBtn.closest('#igModeToolbar')) {
        const action = actionBtn.dataset.mediaAction;
        if (
          action === 'remix'
          || action === 'insert-chat'
          || action === 'share-public'
          || action === 'import-slides'
          || action === 'import-video'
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
        }
      }
    });
  }

  private renderPrimaryParamControl(field: ParameterField): string {
    const val = this.state.params[field.key] ?? field.default_value;
    if (field.control_type === 'enum' && field.options?.length) {
      if (field.options.length <= 5) {
        const pills = field.options.map((opt) => {
          const active = String(val) === String(opt.value);
          return `<button type="button" class="ig-pill${active ? ' active' : ''}" data-ms-param-key="${escapeHtml(field.key)}" data-ms-param-val="${escapeHtml(opt.value)}" title="${escapeHtml(opt.hint || opt.label)}" aria-pressed="${active ? 'true' : 'false'}">${escapeHtml(opt.label)}</button>`;
        }).join('');
        return `<div class="ig-seg ms-param-seg" role="group" aria-label="${escapeHtml(field.label)}">${pills}</div>`;
      }
      const opts = field.options.map((opt) => {
        const sel = String(val) === String(opt.value) ? ' selected' : '';
        return `<option value="${escapeHtml(opt.value)}"${sel}>${escapeHtml(opt.label)}</option>`;
      }).join('');
      return `<label class="ms-select-wrap"><span class="ms-select-label">${escapeHtml(field.label)}</span><select class="ms-select" data-ms-param-select="${escapeHtml(field.key)}" aria-label="${escapeHtml(field.label)}">${opts}</select></label>`;
    }
    if (field.control_type === 'boolean') {
      const checked = Boolean(val);
      return `<button type="button" class="ms-toggle-pill${checked ? ' active' : ''}" data-ms-param-bool="${escapeHtml(field.key)}" aria-pressed="${checked ? 'true' : 'false'}">${escapeHtml(field.label)}</button>`;
    }
    const unit = field.unit ? `<span class="ms-num-unit">${escapeHtml(field.unit)}</span>` : '';
    return `<label class="ms-num-wrap"><span class="ms-select-label">${escapeHtml(field.label)}</span>`
      + `<input type="number" class="ms-num-input" data-ms-param-input="${escapeHtml(field.key)}" value="${escapeHtml(String(val ?? ''))}"`
      + (field.min != null ? ` min="${field.min}"` : '')
      + (field.max != null ? ` max="${field.max}"` : '')
      + (field.step != null ? ` step="${field.step}"` : '')
      + `/>${unit}</label>`;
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

  private renderAdvancedField(field: ParameterField): string {
    const val = this.state.params[field.key] ?? field.default_value ?? '';
    if (field.control_type === 'media_ref' || field.control_type === 'media_ref_list') {
      const role: MediaInputRole = field.key === 'first_frame'
        ? 'first_frame'
        : field.key === 'last_frame'
          ? 'last_frame'
          : 'reference_image';
      const existing = this.state.inputRefs.filter((r) => r.role === role);
      return `<div class="ms-adv-field">`
        + `<div class="ms-adv-label">${escapeHtml(field.label)}${existing.length ? `（已选 ${existing.length}）` : ''}</div>`
        + `<label class="ms-file-btn">选择本地图片<input type="file" accept="image/*" class="ms-file-input" data-ms-ref-role="${role}" /></label>`
        + `</div>`;
    }
    if (field.control_type === 'textarea') {
      return `<label class="ms-adv-field"><span class="ms-adv-label">${escapeHtml(field.label)}</span>`
        + `<textarea class="ms-adv-textarea" rows="3" data-ms-param-input="${escapeHtml(field.key)}" placeholder="${escapeHtml(field.placeholder || '')}">${escapeHtml(String(val))}</textarea></label>`;
    }
    if (field.control_type === 'enum' && field.options?.length) {
      const opts = field.options.map((opt) => `<option value="${escapeHtml(opt.value)}"${String(val) === String(opt.value) ? ' selected' : ''}>${escapeHtml(opt.label)}</option>`).join('');
      return `<label class="ms-adv-field"><span class="ms-adv-label">${escapeHtml(field.label)}</span><select class="ms-adv-input" data-ms-param-select="${escapeHtml(field.key)}">${opts}</select></label>`;
    }
    if (field.control_type === 'boolean') {
      const checked = Boolean(val);
      return `<label class="ms-adv-field ms-adv-check"><input type="checkbox" data-ms-param-checkbox="${escapeHtml(field.key)}"${checked ? ' checked' : ''} /><span>${escapeHtml(field.label)}</span></label>`;
    }
    const inputType = field.control_type === 'integer' || field.control_type === 'number' ? 'number' : 'text';
    return `<label class="ms-adv-field"><span class="ms-adv-label">${escapeHtml(field.label)}</span>`
      + `<input type="${inputType}" class="ms-adv-input" data-ms-param-input="${escapeHtml(field.key)}" value="${escapeHtml(String(val))}" placeholder="${escapeHtml(field.placeholder || '')}"`
      + (field.min != null ? ` min="${field.min}"` : '')
      + (field.max != null ? ` max="${field.max}"` : '')
      + (field.step != null ? ` step="${field.step}"` : '')
      + ` /></label>`;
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

    // 1. Unified 4-modality switcher tabs
    const modalityTabsHtml = MODALITY_ORDER.map((m) => {
      const info = MODALITY_META[m];
      const summary = this.state.catalog?.modalities.find((s) => s.modality === m);
      const count = summary?.model_count ?? modelsForModality(this.state.catalog, m).length;
      const unlocked = summary ? summary.unlocked : count > 0;
      const isActive = m === modality;
      return `<button type="button" class="ms-mod-tab${isActive ? ' active' : ''}${unlocked ? '' : ' is-locked'}" data-ms-modality="${m}" aria-pressed="${isActive ? 'true' : 'false'}" title="${escapeHtml(unlocked ? `${info.label}（${count} 个可用模型）` : info.emptyGuide)}">`
        + `<span class="ms-mod-icon">${svgIcon(info.iconPaths, 14)}</span>`
        + `<span class="ms-mod-label">${escapeHtml(info.shortLabel)}</span>`
        + `<span class="ms-mod-count">${count}</span>`
        + `</button>`;
    }).join('');

    // 2. Dynamic model dropdown grouped by subscription/provider
    const modelGroups = groupModelsByProvider(models);
    const dropdownItemsHtml = modelGroups.length
      ? modelGroups.map((grp) => {
          const badge = quotaStatusBadge(grp.source);
          const rows = grp.models.map((m) => {
            const isSel = activeModel?.model_id === m.model_id && activeModel?.provider_id === m.provider_id;
            const costText = formatPricingEstimate(m.pricing_estimate, this.state.params);
            return `<button type="button" class="ig-model-option${isSel ? ' active' : ''}" data-ms-select-model="${escapeHtml(m.model_id)}" data-ms-select-provider="${escapeHtml(m.provider_id)}">`
              + `<span class="ig-model-info"><span class="ig-model-name">${escapeHtml(m.display_name || m.model_id)}</span>`
              + `<span class="ms-model-subline">${escapeHtml(m.model_id)}${costText ? ` · ${escapeHtml(costText)}` : ''}</span></span>`
              + `<span class="ig-model-check" aria-hidden="true">${isSel ? '✓' : ''}</span>`
              + `</button>`;
          }).join('');
          return `<div class="ig-model-section"><span>${escapeHtml(grp.providerName)}</span><span class="ms-quota-tag is-${badge.tone}">${escapeHtml(badge.label)}</span></div>${rows}`;
        }).join('')
      : `<div class="ms-dropdown-empty"><p>${escapeHtml(modMeta.emptyGuide)}</p><button type="button" class="ms-action-btn ms-action-primary" data-ms-action="open-settings">前往绑定订阅 / 凭证</button></div>`;

    const modelLabel = this.state.loadingCatalog
      ? '正在同步能力…'
      : activeModel
        ? (activeModel.display_name || activeModel.model_id)
        : '未解锁模型';

    // 3. Inline primary parameter controls
    const primaryControlsHtml = grouped.primary.map((f) => this.renderPrimaryParamControl(f)).join('');

    // 4. Advanced & Reference popover
    const extraFields = [...grouped.reference, ...grouped.advanced];
    const hasExtra = extraFields.length > 0;
    const advPopoverHtml = hasExtra && this.state.advancedOpen
      ? `<div class="ms-adv-popover" role="dialog" aria-label="高级参数与参考素材">`
        + `<div class="ms-adv-head"><span>参数与参考素材</span><button type="button" class="ms-adv-close" data-ms-action="close-advanced" aria-label="关闭">×</button></div>`
        + `<div class="ms-adv-grid">${extraFields.map((f) => this.renderAdvancedField(f)).join('')}</div>`
        + `</div>`
      : '';

    // 5. Provenance, cost estimate & active reference strip (filtered to model's supported inputs)
    const promptVal = (this.doc.getElementById('userInput') as HTMLTextAreaElement | null)?.value || '';
    const activeRefs = this.applicableInputRefs(activeModel);
    const refChipsHtml = activeRefs.map(({ ref, index }) => {
      const roleLabel = ref.role === 'first_frame'
        ? '首帧'
        : ref.role === 'last_frame'
          ? '尾帧'
          : '参考图';
      return `<span class="ms-ref-chip"><span>${roleLabel}：${escapeHtml(ref.name || '已选择')}</span>`
        + `<button type="button" class="ms-ref-remove" data-ms-remove-ref="${index}" aria-label="移除参考">×</button></span>`;
    }).join('');

    const provenanceHtml = activeModel
      ? `<div class="ms-provenance-row">`
        + `<span class="ms-prov-badge">${escapeHtml(formatSubscriptionProvenance(activeModel.subscription_source))}</span>`
        + `<span class="ms-cost-badge">${escapeHtml(formatPricingEstimate(activeModel.pricing_estimate, this.state.params, promptVal))}</span>`
        + (refChipsHtml ? `<div class="ms-ref-list">${refChipsHtml}</div>` : '')
        + `</div>`
      : `<div class="ms-provenance-row is-empty">`
        + `<span class="ms-empty-guide">${escapeHtml(modMeta.emptyGuide)}</span>`
        + `<button type="button" class="ms-link-inline" data-ms-action="open-settings">绑定订阅</button>`
        + `</div>`;

    container.className = 'ig-toolbar ms-toolbar';
    container.innerHTML = `<div class="ms-toolbar-primary">`
      + `<button type="button" class="ig-exit" data-ms-action="exit-creative" title="${escapeHtml(t('toolbar.exitCreativeTooltip'))}" aria-label="${escapeHtml(t('toolbar.exitCreativeTooltip'))}">`
      + `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>`
      + `</button>`
      + `<div class="ms-modality-bar" role="tablist" aria-label="生成模态">${modalityTabsHtml}</div>`
      + `<div class="preset-toggle-wrapper ig-model-wrapper ms-model-picker${this.modelDropdownOpen ? ' open' : ''}" id="igModelPicker">`
      + `<button type="button" class="preset-toggle ig-preset" data-ms-action="toggle-model-dropdown" aria-expanded="${this.modelDropdownOpen ? 'true' : 'false'}">`
      + `<span class="ps-label" id="igModelLabel">${escapeHtml(modelLabel)}</span>`
      + `<span class="ps-arrow"><svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"><polyline points="6 9 12 15 18 9"/></svg></span>`
      + `</button>`
      + `<div class="preset-dropdown ig-preset-dropdown" id="igModelDropdown">${dropdownItemsHtml}</div>`
      + `</div>`
      + `<div class="ms-primary-params">${primaryControlsHtml}</div>`
      + `<span class="ig-flex"></span>`
      + (hasExtra
        ? `<button type="button" class="ms-tool-btn${this.state.advancedOpen ? ' active' : ''}" data-ms-action="toggle-advanced" aria-expanded="${this.state.advancedOpen ? 'true' : 'false'}">参数${activeRefs.length ? ` (${activeRefs.length})` : ''}</button>`
        : '')
      + `<button type="button" class="ms-tool-btn" data-ms-action="open-gallery">资产库${inflightCount ? `<span class="ms-live-pill">${inflightCount}</span>` : (this.state.jobs.length ? ` (${this.state.jobs.length})` : '')}</button>`
      + `<button type="button" class="ig-generate-btn" id="igGenerateBtn" data-ms-action="generate"${(!activeModel || this.state.submitting) ? ' disabled' : ''}>`
      + `<span class="ig-gen-text">${this.state.submitting ? '提交中…' : escapeHtml(modMeta.actionLabel)}</span>`
      + `</button>`
      + `</div>`
      + provenanceHtml
      + advPopoverHtml;

    this.bindToolbarEvents(container);
  }

  private bindToolbarEvents(container: HTMLElement): void {
    container.querySelectorAll<HTMLElement>('[data-ms-modality]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const mod = btn.dataset.msModality as MediaModality | undefined;
        if (mod) this.setModality(mod);
      });
    });
    container.querySelectorAll<HTMLElement>('[data-ms-select-model]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const modelId = btn.dataset.msSelectModel || '';
        const providerId = btn.dataset.msSelectProvider || '';
        this.selectModel(modelId, providerId);
      });
    });
    container.querySelectorAll<HTMLElement>('[data-ms-param-key]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const key = btn.dataset.msParamKey || '';
        const val = btn.dataset.msParamVal ?? '';
        if (key) this.setParam(key, val);
      });
    });
    container.querySelectorAll<HTMLSelectElement>('[data-ms-param-select]').forEach((sel) => {
      sel.addEventListener('change', () => {
        const key = sel.dataset.msParamSelect || '';
        if (key) this.setParam(key, sel.value);
      });
    });
    container.querySelectorAll<HTMLElement>('[data-ms-param-bool]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const key = btn.dataset.msParamBool || '';
        if (key) this.setParam(key, !Boolean(this.state.params[key]));
      });
    });
    container.querySelectorAll<HTMLInputElement>('[data-ms-param-checkbox]').forEach((cb) => {
      cb.addEventListener('change', () => {
        const key = cb.dataset.msParamCheckbox || '';
        if (key) this.setParam(key, cb.checked);
      });
    });
    container.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('[data-ms-param-input]').forEach((inp) => {
      inp.addEventListener('change', () => {
        const key = inp.dataset.msParamInput || '';
        if (key) this.setParam(key, inp.value);
      });
    });
    container.querySelectorAll<HTMLInputElement>('[data-ms-ref-role]').forEach((fileInput) => {
      fileInput.addEventListener('change', () => {
        const file = fileInput.files?.[0];
        const role = (fileInput.dataset.msRefRole as MediaInputRole) || 'reference_image';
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
      });
    });
    container.querySelectorAll<HTMLElement>('[data-ms-remove-ref]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const idx = Number(btn.dataset.msRemoveRef);
        if (Number.isFinite(idx)) this.removeInputRef(idx);
      });
    });
    container.querySelectorAll<HTMLElement>('[data-ms-action]').forEach((btn) => {
      btn.addEventListener('click', (ev) => {
        ev.stopPropagation();
        const act = btn.dataset.msAction;
        if (act === 'exit-creative') this.ports.exitCreativeMode?.();
        else if (act === 'toggle-model-dropdown') {
          this.modelDropdownOpen = !this.modelDropdownOpen;
          this.renderToolbar();
        } else if (act === 'toggle-advanced') {
          this.state.advancedOpen = !this.state.advancedOpen;
          this.renderToolbar();
        } else if (act === 'close-advanced') {
          this.state.advancedOpen = false;
          this.renderToolbar();
        } else if (act === 'open-gallery') {
          this.openGallery('all');
        } else if (act === 'open-settings') {
          this.ports.openSettings?.('models-hub');
        } else if (act === 'generate') {
          const input = this.doc.getElementById('userInput') as HTMLTextAreaElement | null;
          void this.submitFromPrompt(input?.value || '');
        }
      });
    });
  }

  private ensureGalleryModal(): void {
    if (this.galleryOverlay && this.doc.body.contains(this.galleryOverlay)) return;
    let existing = this.doc.getElementById('mediaStudioGalleryModal');
    if (!existing) {
      existing = this.doc.createElement('div');
      existing.id = 'mediaStudioGalleryModal';
      existing.className = 'ms-gallery-overlay';
      this.doc.body.appendChild(existing);
    }
    this.galleryOverlay = existing;
    this.galleryOverlay.addEventListener('click', (ev) => {
      if (ev.target === this.galleryOverlay) this.closeGallery();
    });
  }

  renderGallery(): void {
    if (!this.galleryOverlay) return;
    const filter = this.state.galleryFilter;
    const filtered = filter === 'all'
      ? this.state.jobs
      : this.state.jobs.filter((j) => j.modality === filter);

    const tabs: Array<{ id: MediaModality | 'all'; label: string }> = [
      { id: 'all', label: `全部 (${this.state.jobs.length})` },
      ...MODALITY_ORDER.map((m) => ({
        id: m,
        label: `${MODALITY_META[m].label} (${this.state.jobs.filter((j) => j.modality === m).length})`,
      })),
    ];

    const tabsHtml = tabs.map((t) => `<button type="button" class="ms-gallery-tab${t.id === filter ? ' active' : ''}" data-ms-gallery-filter="${t.id}">${escapeHtml(t.label)}</button>`).join('');

    const cardsById = new Map<string, UnifiedMediaCardModel>();
    const cardsHtml = filtered.length
      ? filtered.map((job) => {
          const model = jobToMediaCardModel(job);
          cardsById.set(model.generationId, model);
          return renderUnifiedMediaCardHtml(model);
        }).join('')
      : `<div class="ms-gallery-empty"><p>还没有保存的创作资产</p><span>在输入框切换到图片、视频、音乐或配音即可生成并自动归档至此。</span></div>`;

    this.galleryOverlay.innerHTML = `<div class="ms-gallery-panel" role="dialog" aria-modal="true" aria-label="多模态创作资产库">`
      + `<header class="ms-gallery-head">`
      + `<div class="ms-gallery-title-group"><h3>多模态创作资产库</h3><span class="ms-gallery-sub">支持后台持久渲染、页面刷新不丢与一键导入幻灯片 / 解说视频</span></div>`
      + `<button type="button" class="ms-gallery-close" data-ms-gallery-close="1" aria-label="关闭">×</button>`
      + `</header>`
      + `<nav class="ms-gallery-tabs" aria-label="按模态筛选">${tabsHtml}</nav>`
      + `<div class="ms-gallery-grid">${cardsHtml}</div>`
      + `</div>`;

    this.galleryOverlay.querySelector('[data-ms-gallery-close]')?.addEventListener('click', () => this.closeGallery());
    this.galleryOverlay.querySelectorAll<HTMLElement>('[data-ms-gallery-filter]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const next = (btn.dataset.msGalleryFilter as MediaModality | 'all') || 'all';
        this.state.galleryFilter = next;
        this.renderGallery();
      });
    });

    const grid = this.galleryOverlay.querySelector<HTMLElement>('.ms-gallery-grid');
    if (grid) {
      wireUnifiedMediaCardInteractions(grid, (id) => cardsById.get(id), {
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
      });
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

export function resetMediaStudioControllerForTests(): void {
  _singleton?.dispose();
  _singleton = null;
}
