/**
 * Single-authority Calm Editorial multimodal card component shared across:
 * 1. Direct composer generations (`renderImageGenerationBlock`)
 * 2. Standalone Creation Studio & Asset Gallery (`composer-bar.ts`)
 * 3. Agent multimodal tool calls (`generate_image`, `generate_video`,
 *    `generate_music`, `generate_audio_stem`, `generate_speech` in `motion-card/cinema.ts`)
 *
 * Zero neon/gacha styling; strict design-token geometry and WCAG AA contrast
 * across Dark, Light, and Tofu themes.
 */
import { formatBytes } from '../../core/format';
import { t } from '../../i18n';
import type {
  MediaAsset,
  MediaGenerationJob,
  MediaGenerationStatus,
  MediaModality,
  SubscriptionSource,
} from './types';
import {
  MODALITY_META,
  buildProgressSteps,
  computeWaveformBars,
  formatAudioClock,
  formatSubscriptionProvenance,
  isTerminalStatus,
} from './parameter-controls';

export interface UnifiedMediaAssetView {
  assetId?: string;
  url: string;
  downloadUrl?: string;
  modality: MediaModality;
  mimeType?: string;
  filename?: string;
  width?: number;
  height?: number;
  durationSeconds?: number;
  sizeBytes?: number;
  model?: string;
  providerId?: string;
  providerName?: string;
  aspectRatio?: string;
  prompt?: string;
  elapsedSeconds?: number;
  error?: string;
  errorType?: string;
  ok?: boolean;
}

export interface UnifiedMediaCardModel {
  generationId: string;
  modality: MediaModality;
  status: MediaGenerationStatus;
  progressPercent?: number;
  stageMessage?: string;
  prompt: string;
  revisedPrompt?: string;
  lyrics?: string;
  modelId: string;
  providerId?: string;
  providerName?: string;
  subscriptionSource?: SubscriptionSource;
  actualCostUsd?: number;
  currency?: string;
  elapsedSeconds?: number;
  createdAtMs?: number;
  assets: UnifiedMediaAssetView[];
  error?: string;
  errorCode?: string;
  compareMode?: boolean;
}

export interface MediaCardActionHandlers {
  onPreviewImage?: (asset: UnifiedMediaAssetView, index: number, card: UnifiedMediaCardModel) => void;
  onCancel?: (generationId: string) => void;
  onRetry?: (card: UnifiedMediaCardModel, slotIndex?: number) => void;
  onRemix?: (card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView) => void;
  onInsertChat?: (card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView) => void;
  onSharePublic?: (card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView) => void;
  onImportSlides?: (card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView) => void;
  onImportVideo?: (card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView) => void;
  onImportPaper?: (card: UnifiedMediaCardModel, asset?: UnifiedMediaAssetView) => void;
}

import { escapeHtml } from '../../html-safety';

export function sanitizeMediaCardUrl(raw: string | undefined): string {
  if (!raw) return '';
  const trimmed = raw.trim();
  if (/^(?:https?:|blob:)/i.test(trimmed)) return trimmed;
  // Reject SVG data URIs (script/event-handler vector); allow raster image and AV base64 data URIs.
  if (/^data:(?:image\/(?:png|jpe?g|webp|gif|avif|bmp|x-icon)|(?:video|audio)\/[a-z0-9.+-]+);base64,/i.test(trimmed)) {
    return trimmed;
  }
  // Reject protocol-relative `//host` URLs while permitting same-origin relative paths.
  if (/^(?:\/(?!\/)|\.\.?\/)/.test(trimmed)) return trimmed;
  return '';
}

function compactSize(bytes: number | undefined): string {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return '';
  return formatBytes(n);
}

export function jobToMediaCardModel(
  job: MediaGenerationJob,
  resolveUrl?: (raw: string) => string,
): UnifiedMediaCardModel {
  const mapUrl = (raw: string): string => sanitizeMediaCardUrl(resolveUrl ? resolveUrl(raw) : raw);
  const assets: UnifiedMediaAssetView[] = (job.assets || []).map((a: MediaAsset) => ({
    assetId: a.asset_id,
    url: mapUrl(a.asset_url),
    downloadUrl: mapUrl(`${a.asset_url}${a.asset_url.includes('?') ? '&' : '?'}download=1`),
    modality: a.modality,
    mimeType: a.mime_type,
    filename: a.filename,
    width: a.width,
    height: a.height,
    durationSeconds: a.duration_s,
    sizeBytes: a.size_bytes,
    model: job.model_id,
    providerId: job.provider_id,
    providerName: job.provider_name,
    prompt: job.prompt,
    ok: true,
  }));
  const elapsedSeconds = job.finished_at_ms && job.created_at_ms
    ? Math.max(0, (job.finished_at_ms - job.created_at_ms) / 1000)
    : undefined;
  const lyrics = typeof job.params?.lyrics === 'string' ? job.params.lyrics.trim() : undefined;
  return {
    generationId: job.generation_id,
    modality: job.modality,
    status: job.status,
    progressPercent: job.progress_percent,
    stageMessage: job.stage_message,
    prompt: job.prompt,
    revisedPrompt: job.revised_prompt,
    lyrics,
    modelId: job.model_id,
    providerId: job.provider_id,
    providerName: job.provider_name,
    subscriptionSource: job.subscription_source,
    actualCostUsd: job.actual_cost_usd,
    currency: job.currency,
    elapsedSeconds,
    createdAtMs: job.created_at_ms,
    assets,
    error: job.error,
    errorCode: job.error_code,
  };
}

function renderWaveformSvgHtml(seed: string, progressRatio = 0): string {
  const bars = computeWaveformBars(seed, 36);
  const width = 288;
  const height = 40;
  const step = width / bars.length;
  const barW = Math.max(3, step - 3);
  const playedIdx = Math.floor(progressRatio * bars.length);
  const rects = bars.map((amp, i) => {
    const barH = Math.max(4, Math.round(amp * (height - 6)));
    const x = (i * step + 1.5).toFixed(1);
    const y = ((height - barH) / 2).toFixed(1);
    const cls = i < playedIdx ? 'ms-wave-bar is-played' : 'ms-wave-bar';
    return `<rect class="${cls}" x="${x}" y="${y}" width="${barW.toFixed(1)}" height="${barH}" rx="2" data-bar-idx="${i}"/>`;
  }).join('');
  return `<svg class="ms-wave-svg" viewBox="0 0 ${width} ${height}" preserveAspectRatio="none" aria-hidden="true">${rects}</svg>`;
}

function renderProvenancePillsHtml(card: UnifiedMediaCardModel): string {
  const pills: string[] = [];
  const meta = MODALITY_META[card.modality] || MODALITY_META.image;
  pills.push(`<span class="ms-pill ms-pill-modality">${escapeHtml(meta.label)}</span>`);
  if (card.modelId) {
    pills.push(`<span class="ms-pill ms-pill-mono">${escapeHtml(card.modelId)}</span>`);
  }
  if (card.subscriptionSource) {
    pills.push(
      `<span class="ms-pill ms-pill-source" title="${escapeHtml(formatSubscriptionProvenance(card.subscriptionSource))}">`
      + `${escapeHtml(card.subscriptionSource.provider_name)}</span>`,
    );
  } else if (card.providerName || card.providerId) {
    pills.push(`<span class="ms-pill">${escapeHtml(card.providerName || card.providerId || '')}</span>`);
  }
  if (typeof card.actualCostUsd === 'number' && Number.isFinite(card.actualCostUsd)) {
    if (card.actualCostUsd === 0 && card.subscriptionSource?.channel_tier === 0) {
      pills.push(`<span class="ms-pill ms-pill-included">${escapeHtml(t('mediaStudio.card.includedPill'))}</span>`);
    } else if (card.actualCostUsd > 0) {
      const sym = card.currency === 'CNY' ? '¥' : '$';
      pills.push(`<span class="ms-pill ms-pill-mono">${sym}${card.actualCostUsd.toFixed(4)}</span>`);
    }
  }
  if (typeof card.elapsedSeconds === 'number' && card.elapsedSeconds > 0) {
    pills.push(`<span class="ms-pill ms-pill-mono">${card.elapsedSeconds.toFixed(1)}s</span>`);
  }
  return `<div class="ms-card-meta">${pills.join('')}</div>`;
}

function renderActionBarHtml(card: UnifiedMediaCardModel, primaryAsset?: UnifiedMediaAssetView): string {
  const actions: string[] = [];
  const assetUrl = sanitizeMediaCardUrl(primaryAsset?.url);
  const dlUrl = sanitizeMediaCardUrl(primaryAsset?.downloadUrl || primaryAsset?.url);
  const dlName = primaryAsset?.filename || `tofu-${card.modality}-${card.generationId || 'asset'}`;

  if (dlUrl) {
    actions.push(
      `<a class="ms-action-btn" href="${escapeHtml(dlUrl)}" download="${escapeHtml(dlName)}" rel="noopener" title="${escapeHtml(t('mediaStudio.card.downloadTitle'))}">${escapeHtml(t('mediaStudio.card.download'))}</a>`,
    );
  }
  if (assetUrl && (card.modality === 'image' || card.modality === 'video')) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="remix" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-asset-id="${escapeHtml(primaryAsset?.assetId || '')}" data-modality="${escapeHtml(card.modality)}">${escapeHtml(t('mediaStudio.card.remix'))}</button>`,
    );
  }
  if (assetUrl) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="insert-chat" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-asset-id="${escapeHtml(primaryAsset?.assetId || '')}" data-modality="${escapeHtml(card.modality)}" data-prompt="${escapeHtml(card.prompt)}">${escapeHtml(t('mediaStudio.card.insertChat'))}</button>`,
    );
  }
  if (primaryAsset?.assetId) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="share-public" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-asset-id="${escapeHtml(primaryAsset.assetId)}" data-mime="${escapeHtml(primaryAsset.mimeType || '')}" data-filename="${escapeHtml(primaryAsset.filename || '')}" data-modality="${escapeHtml(card.modality)}" data-prompt="${escapeHtml(card.prompt)}">${escapeHtml(t('mediaStudio.card.sharePublic'))}</button>`,
    );
  }
  if (assetUrl && card.modality === 'image') {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="import-slides" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-prompt="${escapeHtml(card.prompt)}">${escapeHtml(t('mediaStudio.card.importSlides'))}</button>`,
    );
  }
  if (assetUrl) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="import-video" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-modality="${escapeHtml(card.modality)}" data-prompt="${escapeHtml(card.prompt)}">${escapeHtml(t('mediaStudio.card.importVideo'))}</button>`,
    );
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="import-paper" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-asset-id="${escapeHtml(primaryAsset?.assetId || '')}" data-modality="${escapeHtml(card.modality)}" data-prompt="${escapeHtml(card.prompt)}">${escapeHtml(t('mediaStudio.card.openInPaper'))}</button>`,
    );
  }
  if (!actions.length) return '';
  return `<div class="ms-card-actions">${actions.join('')}</div>`;
}

/**
 * Render one complete Calm Editorial multimodal card as pure HTML string
 * (consumed directly by string-based Agent tool receipts in `motion-card/cinema.ts`).
 */
export function renderUnifiedMediaCardHtml(card: UnifiedMediaCardModel): string {
  const active = !isTerminalStatus(card.status);
  const safeAssets = (card.assets || []).filter((a) => a.ok !== false && Boolean(sanitizeMediaCardUrl(a.url)));
  const firstAsset = safeAssets[0];

  if (active && safeAssets.length === 0) {
    const pct = Math.max(4, Math.min(100, Number(card.progressPercent ?? 12)));
    const steps = buildProgressSteps(card.status);
    const stepsHtml = steps
      .map((s) => `<span class="ms-step is-${escapeHtml(s.state)}">${escapeHtml(s.label)}</span>`)
      .join('');
    return `<article class="ms-card ms-card-progress" data-generation-id="${escapeHtml(card.generationId)}" data-modality="${escapeHtml(card.modality)}" data-status="${escapeHtml(card.status)}">`
      + `<header class="ms-card-head">`
      + `<div class="ms-card-title-row"><span class="ms-status-dot is-live"></span><span class="ms-card-stage">${escapeHtml(card.stageMessage || t('mediaStudio.card.generating'))}</span><span class="ms-card-pct">${pct}%</span></div>`
      + renderProvenancePillsHtml(card)
      + `</header>`
      + `<div class="ms-progress-track" role="progressbar" aria-valuenow="${pct}" aria-valuemin="0" aria-valuemax="100"><div class="ms-progress-fill" style="width:${pct}%"></div></div>`
      + `<div class="ms-stepper">${stepsHtml}</div>`
      + `<p class="ms-card-prompt">${escapeHtml(card.prompt)}</p>`
      + `<footer class="ms-card-foot"><button type="button" class="ms-action-btn ms-action-danger" data-media-action="cancel" data-gen-id="${escapeHtml(card.generationId)}">${escapeHtml(t('mediaStudio.card.cancelTask'))}</button></footer>`
      + `</article>`;
  }

  if ((card.status === 'failed' || card.status === 'cancelled') && safeAssets.length === 0) {
    const isCancel = card.status === 'cancelled';
    return `<article class="ms-card ms-card-error" data-generation-id="${escapeHtml(card.generationId)}" data-modality="${escapeHtml(card.modality)}" data-status="${escapeHtml(card.status)}">`
      + `<header class="ms-card-head">`
      + `<div class="ms-card-title-row"><span class="ms-status-dot is-err"></span><span class="ms-card-stage">${escapeHtml(isCancel ? t('mediaStudio.card.cancelledTitle') : t('mediaStudio.card.failedTitle'))}</span></div>`
      + renderProvenancePillsHtml(card)
      + `</header>`
      + `<p class="ms-error-detail">${escapeHtml(card.error || (isCancel ? t('mediaStudio.card.cancelledDetail') : t('mediaStudio.card.failedDetail')))}</p>`
      + `<footer class="ms-card-foot">`
      + `<button type="button" class="ms-action-btn ms-action-primary" data-media-action="retry" data-gen-id="${escapeHtml(card.generationId)}">${escapeHtml(t('mediaStudio.card.retry'))}</button>`
      + `</footer>`
      + `</article>`;
  }

  let bodyHtml = '';
  if (card.modality === 'image') {
    const multi = safeAssets.length > 1;
    const compareToggle = multi
      ? `<div class="ms-compare-bar"><span class="ms-compare-count">${escapeHtml(t('mediaStudio.card.compareCount', { count: safeAssets.length }))}</span>`
        + `<button type="button" class="ms-action-btn" data-media-action="toggle-compare" data-gen-id="${escapeHtml(card.generationId)}">${escapeHtml(card.compareMode ? t('mediaStudio.card.gridView') : t('mediaStudio.card.compareView'))}</button></div>`
      : '';
    const gridClass = multi
      ? `ms-image-grid ${card.compareMode ? 'is-compare' : `is-cols-${Math.min(safeAssets.length, 2)}`}`
      : 'ms-image-single';
    const itemsHtml = safeAssets.map((asset, idx) => {
      const url = sanitizeMediaCardUrl(asset.url);
      const dims = asset.width && asset.height ? `${asset.width}×${asset.height}` : '';
      const badgeParts = [asset.model && asset.model !== card.modelId ? asset.model : '', dims, compactSize(asset.sizeBytes)].filter(Boolean);
      return `<figure class="ms-image-tile" data-slot-idx="${idx}">`
        + `<button type="button" class="ms-image-btn" data-media-action="preview" data-conversation-action="preview-generated-image" data-operation="${idx}" data-src="${escapeHtml(url)}" data-caption="${escapeHtml(card.prompt)}" aria-label="${escapeHtml(card.prompt || t('mediaStudio.card.viewFullImage'))}">`
        + `<img src="${escapeHtml(url)}" alt="${escapeHtml(card.prompt || t('mediaStudio.card.generatedImageAlt'))}" loading="lazy" />`
        + `</button>`
        + (badgeParts.length ? `<figcaption class="ms-tile-caption">${escapeHtml(badgeParts.join(' · '))}</figcaption>` : '')
        + `</figure>`;
    }).join('');
    bodyHtml = `${compareToggle}<div class="${gridClass}">${itemsHtml}</div>`;
  } else if (card.modality === 'video') {
    const url = sanitizeMediaCardUrl(firstAsset?.url);
    const metaTags = [
      firstAsset?.width && firstAsset?.height ? `${firstAsset.width}×${firstAsset.height}` : '',
      typeof firstAsset?.durationSeconds === 'number' ? `${firstAsset.durationSeconds.toFixed(1)}s` : '',
      compactSize(firstAsset?.sizeBytes),
    ].filter(Boolean);
    bodyHtml = `<div class="ms-video-stage">`
      + `<video class="ms-video-player" src="${escapeHtml(url)}" controls playsinline preload="metadata"></video>`
      + (metaTags.length ? `<div class="ms-stage-caption">${escapeHtml(metaTags.join(' · '))}</div>` : '')
      + `</div>`;
  } else {
    const url = sanitizeMediaCardUrl(firstAsset?.url);
    const seed = `${card.generationId}:${card.prompt}:${card.modelId}`;
    const totalDur = typeof firstAsset?.durationSeconds === 'number' ? formatAudioClock(firstAsset.durationSeconds) : '--:--';
    const lyricsHtml = card.lyrics
      ? `<details class="ms-lyrics-box"><summary class="ui-disclosure">${escapeHtml(t('mediaStudio.card.viewLyrics'))}</summary><pre class="ms-lyrics-body">${escapeHtml(card.lyrics)}</pre></details>`
      : '';
    bodyHtml = `<div class="ms-audio-player" data-audio-src="${escapeHtml(url)}">`
      + `<audio class="ms-audio-native" src="${escapeHtml(url)}" preload="metadata"></audio>`
      + `<button type="button" class="ms-audio-play-btn" data-media-action="audio-toggle" aria-label="${escapeHtml(t('mediaStudio.card.audioPlayPause'))}">`
      + `<svg class="ms-audio-icon-play" width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><polygon points="6 4 20 12 6 20 6 4"/></svg>`
      + `<svg class="ms-audio-icon-pause" width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="4" width="4" height="16"/><rect x="14" y="4" width="4" height="16"/></svg>`
      + `</button>`
      + `<div class="ms-wave-wrap" data-media-action="audio-seek" role="slider" tabindex="0" aria-label="${escapeHtml(t('mediaStudio.card.audioSeek'))}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0">`
      + renderWaveformSvgHtml(seed, 0)
      + `</div>`
      + `<span class="ms-audio-time"><span class="ms-audio-curr">00:00</span> / <span class="ms-audio-dur">${escapeHtml(totalDur)}</span></span>`
      + `</div>${lyricsHtml}`;
  }

  return `<article class="ms-card ms-card-ready ig-result-card" data-generation-id="${escapeHtml(card.generationId)}" data-modality="${escapeHtml(card.modality)}" data-status="${escapeHtml(card.status)}">`
    + bodyHtml
    + `<footer class="ms-card-foot ms-card-foot-rich">`
    + `<div class="ms-card-copy">`
    + `<p class="ms-card-prompt" title="${escapeHtml(card.prompt)}">${escapeHtml(card.prompt || card.modelId)}</p>`
    + renderProvenancePillsHtml(card)
    + `</div>`
    + renderActionBarHtml(card, firstAsset)
    + `</footer>`
    + `</article>`;
}

const _delegatedDocs = new WeakSet<Document>();

/**
 * Install one lightweight document-level delegate for `.ms-audio-player`
 * play/pause & waveform seek so Agent tool cards rendered via HTML strings
 * inside conversation streams are immediately interactive.
 */
export function ensureDocumentMediaCardDelegation(doc: Document | null | undefined): void {
  if (!doc || _delegatedDocs.has(doc)) return;
  _delegatedDocs.add(doc);
  const syncPlayer = (player: HTMLElement): void => {
    const audio = player.querySelector<HTMLAudioElement>('.ms-audio-native');
    const waveWrap = player.querySelector<HTMLElement>('.ms-wave-wrap');
    const currEl = player.querySelector<HTMLElement>('.ms-audio-curr');
    const durEl = player.querySelector<HTMLElement>('.ms-audio-dur');
    if (!audio || !waveWrap) return;
    const dur = audio.duration;
    const cur = audio.currentTime || 0;
    const ratio = Number.isFinite(dur) && dur > 0 ? Math.min(1, Math.max(0, cur / dur)) : 0;
    if (currEl) currEl.textContent = formatAudioClock(cur);
    if (durEl && Number.isFinite(dur) && dur > 0) durEl.textContent = formatAudioClock(dur);
    waveWrap.setAttribute('aria-valuenow', String(Math.round(ratio * 100)));
    const bars = waveWrap.querySelectorAll<SVGRectElement>('.ms-wave-bar');
    const playedCount = Math.floor(ratio * bars.length);
    bars.forEach((bar, i) => {
      bar.classList.toggle('is-played', i < playedCount);
    });
  };
  const bindAudioEvents = (player: HTMLElement, audio: HTMLAudioElement): void => {
    if (player.dataset.msAudioBound === '1') return;
    player.dataset.msAudioBound = '1';
    audio.addEventListener('play', () => player.classList.add('is-playing'));
    audio.addEventListener('pause', () => player.classList.remove('is-playing'));
    audio.addEventListener('ended', () => {
      player.classList.remove('is-playing');
      syncPlayer(player);
    });
    audio.addEventListener('loadedmetadata', () => syncPlayer(player));
    audio.addEventListener('timeupdate', () => syncPlayer(player));
  };
  doc.addEventListener('click', (ev) => {
    const target = ev.target as HTMLElement | null;
    const toggle = target?.closest<HTMLElement>('[data-media-action="audio-toggle"]');
    if (toggle) {
      if (toggle.closest('[data-ms-card-actions-wired="1"]') || toggle.closest('.ms-audio-player[data-ms-audio-wired="1"]')) {
        return;
      }
      const player = toggle.closest<HTMLElement>('.ms-audio-player');
      const audio = player?.querySelector<HTMLAudioElement>('.ms-audio-native');
      if (player && audio) {
        bindAudioEvents(player, audio);
        if (audio.paused) void audio.play().catch(() => {});
        else audio.pause();
      }
      return;
    }
    const wave = target?.closest<HTMLElement>('[data-media-action="audio-seek"]');
    if (wave) {
      if (wave.closest('[data-ms-card-actions-wired="1"]') || wave.closest('.ms-audio-player[data-ms-audio-wired="1"]')) {
        return;
      }
      const player = wave.closest<HTMLElement>('.ms-audio-player');
      const audio = player?.querySelector<HTMLAudioElement>('.ms-audio-native');
      if (player && audio && Number.isFinite(audio.duration) && audio.duration > 0) {
        bindAudioEvents(player, audio);
        const rect = wave.getBoundingClientRect();
        if (rect.width > 0) {
          const ratio = Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width));
          audio.currentTime = ratio * audio.duration;
          syncPlayer(player);
        }
      }
      return;
    }
    const compareBtn = target?.closest<HTMLElement>('[data-media-action="toggle-compare"]');
    if (compareBtn && !compareBtn.closest('[data-ms-card-actions-wired="1"]')) {
      const article = compareBtn.closest<HTMLElement>('.ms-card');
      const grid = article?.querySelector<HTMLElement>('.ms-image-grid');
      if (grid) {
        const nextCompare = !grid.classList.contains('is-compare');
        grid.classList.toggle('is-compare', nextCompare);
        compareBtn.textContent = nextCompare
          ? t('mediaStudio.card.gridView')
          : t('mediaStudio.card.compareView');
      }
    }
  });
}

interface WiredCardRegistry {
  cardLookup: (generationId: string) => UnifiedMediaCardModel | undefined;
  handlers: MediaCardActionHandlers;
}

const _wiredCardRoots = new WeakMap<HTMLElement, WiredCardRegistry>();

/**
 * Hydrate interactive audio waveform playback, side-by-side compare toggle,
 * and action callbacks inside any container holding unified media cards.
 */
export function wireUnifiedMediaCardInteractions(
  root: HTMLElement,
  cardLookup: (generationId: string) => UnifiedMediaCardModel | undefined,
  handlers: MediaCardActionHandlers = {},
  options?: { signal?: AbortSignal },
): void {
  const signal = options?.signal;
  // 1. Wire HTML5 audio elements <-> SVG waveform bars (idempotent per player node).
  root.querySelectorAll<HTMLElement>('.ms-audio-player').forEach((player) => {
    if (player.dataset.msAudioWired === '1') return;
    player.dataset.msAudioWired = '1';
    const audio = player.querySelector<HTMLAudioElement>('.ms-audio-native');
    const playBtn = player.querySelector<HTMLButtonElement>('.ms-audio-play-btn');
    const waveWrap = player.querySelector<HTMLElement>('.ms-wave-wrap');
    const currEl = player.querySelector<HTMLElement>('.ms-audio-curr');
    const durEl = player.querySelector<HTMLElement>('.ms-audio-dur');
    if (!audio || !playBtn || !waveWrap) return;

    const syncBars = (): void => {
      const dur = audio.duration;
      const cur = audio.currentTime || 0;
      const ratio = Number.isFinite(dur) && dur > 0 ? Math.min(1, Math.max(0, cur / dur)) : 0;
      if (currEl) currEl.textContent = formatAudioClock(cur);
      if (durEl && Number.isFinite(dur) && dur > 0) durEl.textContent = formatAudioClock(dur);
      waveWrap.setAttribute('aria-valuenow', String(Math.round(ratio * 100)));
      const bars = waveWrap.querySelectorAll<SVGRectElement>('.ms-wave-bar');
      const playedCount = Math.floor(ratio * bars.length);
      bars.forEach((bar, i) => {
        bar.classList.toggle('is-played', i < playedCount);
      });
    };

    const listenerOpts = signal ? { signal } : undefined;
    playBtn.addEventListener('click', () => {
      if (audio.paused) {
        void audio.play().catch(() => {});
      } else {
        audio.pause();
      }
    }, listenerOpts);
    audio.addEventListener('play', () => player.classList.add('is-playing'), listenerOpts);
    audio.addEventListener('pause', () => player.classList.remove('is-playing'), listenerOpts);
    audio.addEventListener('ended', () => {
      player.classList.remove('is-playing');
      syncBars();
    }, listenerOpts);
    audio.addEventListener('loadedmetadata', syncBars, listenerOpts);
    audio.addEventListener('timeupdate', syncBars, listenerOpts);
    waveWrap.addEventListener('click', (ev) => {
      if (!Number.isFinite(audio.duration) || audio.duration <= 0) return;
      const rect = waveWrap.getBoundingClientRect();
      if (rect.width <= 0) return;
      const ratio = Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width));
      audio.currentTime = ratio * audio.duration;
      syncBars();
    }, listenerOpts);
  });

  // 2. Refresh lookup/handlers registry and wire delegated actions once per root.
  const existing = _wiredCardRoots.get(root);
  if (existing) {
    existing.cardLookup = cardLookup;
    existing.handlers = handlers;
    return;
  }
  const registry: WiredCardRegistry = { cardLookup, handlers };
  _wiredCardRoots.set(root, registry);
  root.dataset.msCardActionsWired = '1';
  if (signal) {
    signal.addEventListener('abort', () => {
      _wiredCardRoots.delete(root);
      delete root.dataset.msCardActionsWired;
    }, { once: true });
  }
  root.addEventListener('click', (ev) => {
    const target = (ev.target as HTMLElement | null)?.closest<HTMLElement>('[data-media-action]');
    if (!target) return;
    const action = target.dataset.mediaAction;
    if (!action || action === 'audio-toggle' || action === 'audio-seek') return;
    const genId = target.dataset.genId || target.closest<HTMLElement>('[data-generation-id]')?.dataset.generationId || '';
    const card = registry.cardLookup(genId);
    const activeHandlers = registry.handlers;

    if (action === 'toggle-compare') {
      const article = target.closest<HTMLElement>('.ms-card');
      const grid = article?.querySelector<HTMLElement>('.ms-image-grid');
      if (grid) {
        const nextCompare = !grid.classList.contains('is-compare');
        grid.classList.toggle('is-compare', nextCompare);
        target.textContent = nextCompare
          ? t('mediaStudio.card.gridView')
          : t('mediaStudio.card.compareView');
      }
      return;
    }
    if (action === 'preview' && card && activeHandlers.onPreviewImage) {
      const idx = Number(target.dataset.operation || '0') || 0;
      const asset = card.assets[idx] || card.assets[0];
      if (asset) activeHandlers.onPreviewImage(asset, idx, card);
      return;
    }
    if (action === 'cancel' && activeHandlers.onCancel && genId) {
      activeHandlers.onCancel(genId);
      return;
    }
    if (action === 'retry' && card && activeHandlers.onRetry) {
      activeHandlers.onRetry(card);
      return;
    }
    if (action === 'remix' && activeHandlers.onRemix) {
      if (card) {
        activeHandlers.onRemix(card, card.assets[0]);
      } else {
        const assetUrl = target.dataset.assetUrl || '';
        const modality = (target.dataset.modality as MediaModality) || 'image';
        activeHandlers.onRemix({
          generationId: genId,
          modality,
          status: 'ready',
          prompt: target.dataset.prompt || '',
          modelId: '',
          assets: assetUrl ? [{ url: assetUrl, modality, assetId: target.dataset.assetId || undefined, ok: true }] : [],
        });
      }
      return;
    }
    if (action === 'insert-chat' && activeHandlers.onInsertChat) {
      const assetUrl = target.dataset.assetUrl || card?.assets[0]?.url || '';
      const modality = (target.dataset.modality as MediaModality) || card?.modality || 'image';
      const synthetic: UnifiedMediaCardModel = card || {
        generationId: genId,
        modality,
        status: 'ready',
        prompt: target.dataset.prompt || '',
        modelId: '',
        assets: assetUrl ? [{ url: assetUrl, assetId: target.dataset.assetId || undefined, modality, ok: true }] : [],
      };
      activeHandlers.onInsertChat(synthetic, synthetic.assets[0]);
      return;
    }
    if (action === 'share-public' && activeHandlers.onSharePublic) {
      const assetUrl = target.dataset.assetUrl || card?.assets[0]?.url || '';
      const modality = (target.dataset.modality as MediaModality) || card?.modality || 'image';
      const synthetic: UnifiedMediaCardModel = card || {
        generationId: genId,
        modality,
        status: 'ready',
        prompt: target.dataset.prompt || '',
        modelId: '',
        assets: assetUrl ? [{
          url: assetUrl,
          assetId: target.dataset.assetId || undefined,
          mimeType: target.dataset.mime || undefined,
          filename: target.dataset.filename || undefined,
          modality,
          ok: true,
        }] : [],
      };
      activeHandlers.onSharePublic(synthetic, synthetic.assets[0]);
      return;
    }
    if (action === 'import-slides' && activeHandlers.onImportSlides) {
      const assetUrl = target.dataset.assetUrl || card?.assets[0]?.url || '';
      const synthetic: UnifiedMediaCardModel = card || {
        generationId: genId,
        modality: 'image',
        status: 'ready',
        prompt: target.dataset.prompt || '',
        modelId: '',
        assets: assetUrl ? [{ url: assetUrl, modality: 'image', ok: true }] : [],
      };
      activeHandlers.onImportSlides(synthetic, synthetic.assets[0]);
      return;
    }
    if (action === 'import-video' && activeHandlers.onImportVideo) {
      const assetUrl = target.dataset.assetUrl || card?.assets[0]?.url || '';
      const modality = (target.dataset.modality as MediaModality) || card?.modality || 'image';
      const synthetic: UnifiedMediaCardModel = card || {
        generationId: genId,
        modality,
        status: 'ready',
        prompt: target.dataset.prompt || '',
        modelId: '',
        assets: assetUrl ? [{ url: assetUrl, modality, ok: true }] : [],
      };
      activeHandlers.onImportVideo(synthetic, synthetic.assets[0]);
      return;
    }
    if (action === 'import-paper' && activeHandlers.onImportPaper) {
      const assetUrl = target.dataset.assetUrl || card?.assets[0]?.url || '';
      const modality = (target.dataset.modality as MediaModality) || card?.modality || 'image';
      const synthetic: UnifiedMediaCardModel = card || {
        generationId: genId,
        modality,
        status: 'ready',
        prompt: target.dataset.prompt || '',
        modelId: '',
        assets: assetUrl ? [{ url: assetUrl, assetId: target.dataset.assetId || undefined, modality, ok: true }] : [],
      };
      activeHandlers.onImportPaper(synthetic, synthetic.assets[0]);
    }
  }, signal ? { signal } : undefined);
}
