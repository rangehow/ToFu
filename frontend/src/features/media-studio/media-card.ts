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
}

function escapeHtml(raw: string): string {
  return String(raw)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

export function sanitizeMediaCardUrl(raw: string | undefined): string {
  if (!raw) return '';
  const trimmed = raw.trim();
  if (/^(?:https?:|blob:)/i.test(trimmed)) return trimmed;
  if (/^data:(?:image|video|audio)\/[a-z0-9.+-]+;base64,/i.test(trimmed)) return trimmed;
  if (/^(?:\/|\.\.?\/)/.test(trimmed)) return trimmed;
  return '';
}

function compactSize(bytes: number | undefined): string {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return '';
  if (n < 1024) return `${Math.round(n)} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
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
      pills.push('<span class="ms-pill ms-pill-included">订阅内</span>');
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
      `<a class="ms-action-btn" href="${escapeHtml(dlUrl)}" download="${escapeHtml(dlName)}" rel="noopener" title="下载资产">下载</a>`,
    );
  }
  if (assetUrl && (card.modality === 'image' || card.modality === 'video')) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="remix" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-asset-id="${escapeHtml(primaryAsset?.assetId || '')}" data-modality="${card.modality}">Remix 重绘</button>`,
    );
  }
  if (assetUrl) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="insert-chat" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-asset-id="${escapeHtml(primaryAsset?.assetId || '')}" data-modality="${card.modality}" data-prompt="${escapeHtml(card.prompt)}">插入对话</button>`,
    );
  }
  if (primaryAsset?.assetId) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="share-public" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-asset-id="${escapeHtml(primaryAsset.assetId)}" data-mime="${escapeHtml(primaryAsset.mimeType || '')}" data-filename="${escapeHtml(primaryAsset.filename || '')}" data-modality="${card.modality}" data-prompt="${escapeHtml(card.prompt)}">公网分享</button>`,
    );
  }
  if (assetUrl && card.modality === 'image') {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="import-slides" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-prompt="${escapeHtml(card.prompt)}">导入幻灯片</button>`,
    );
  }
  if (assetUrl) {
    actions.push(
      `<button type="button" class="ms-action-btn" data-media-action="import-video" data-gen-id="${escapeHtml(card.generationId)}" data-asset-url="${escapeHtml(assetUrl)}" data-modality="${card.modality}" data-prompt="${escapeHtml(card.prompt)}">导入解说视频</button>`,
    );
  }
  if (!actions.length) return '';
  return `<div class="ms-card-actions">${actions.join('')}</div>`;
}

/**
 * Render one complete Calm Editorial multimodal card as pure HTML string
 * (consumed directly by `motion-card/cinema.ts` for Agent tool calls AND as the
 * template basis for gallery / composer DOM rendering).
 */
export function renderUnifiedMediaCardHtml(card: UnifiedMediaCardModel): string {
  const active = !isTerminalStatus(card.status);
  const safeAssets = (card.assets || []).filter((a) => a.ok !== false && Boolean(sanitizeMediaCardUrl(a.url)));
  const firstAsset = safeAssets[0];

  // 1. In-flight persistent async progress card.
  if (active && safeAssets.length === 0) {
    const pct = Math.max(4, Math.min(100, Number(card.progressPercent ?? 12)));
    const steps = buildProgressSteps(card.status);
    const stepsHtml = steps
      .map((s) => `<span class="ms-step is-${s.state}">${escapeHtml(s.label)}</span>`)
      .join('');
    return `<article class="ms-card ms-card-progress" data-generation-id="${escapeHtml(card.generationId)}" data-modality="${card.modality}" data-status="${card.status}">`
      + `<header class="ms-card-head">`
      + `<div class="ms-card-title-row"><span class="ms-status-dot is-live"></span><span class="ms-card-stage">${escapeHtml(card.stageMessage || '正在生成…')}</span><span class="ms-card-pct">${pct}%</span></div>`
      + renderProvenancePillsHtml(card)
      + `</header>`
      + `<div class="ms-progress-track" role="progressbar" aria-valuenow="${pct}" aria-valuemin="0" aria-valuemax="100"><div class="ms-progress-fill" style="width:${pct}%"></div></div>`
      + `<div class="ms-stepper">${stepsHtml}</div>`
      + `<p class="ms-card-prompt">${escapeHtml(card.prompt)}</p>`
      + `<footer class="ms-card-foot"><button type="button" class="ms-action-btn ms-action-danger" data-media-action="cancel" data-gen-id="${escapeHtml(card.generationId)}">取消任务</button></footer>`
      + `</article>`;
  }

  // 2. Failed or cancelled card with clean Retry action.
  if ((card.status === 'failed' || card.status === 'cancelled') && safeAssets.length === 0) {
    const isCancel = card.status === 'cancelled';
    return `<article class="ms-card ms-card-error" data-generation-id="${escapeHtml(card.generationId)}" data-modality="${card.modality}" data-status="${card.status}">`
      + `<header class="ms-card-head">`
      + `<div class="ms-card-title-row"><span class="ms-status-dot is-err"></span><span class="ms-card-stage">${isCancel ? '任务已取消' : '生成未完成'}</span></div>`
      + renderProvenancePillsHtml(card)
      + `</header>`
      + `<p class="ms-error-detail">${escapeHtml(card.error || (isCancel ? '用户取消了生成任务' : '上游服务未返回有效媒体资产'))}</p>`
      + `<footer class="ms-card-foot">`
      + `<button type="button" class="ms-action-btn ms-action-primary" data-media-action="retry" data-gen-id="${escapeHtml(card.generationId)}">重新生成</button>`
      + `</footer>`
      + `</article>`;
  }

  // 3. Settled visual / audio / video surface.
  let bodyHtml = '';
  if (card.modality === 'image') {
    const multi = safeAssets.length > 1;
    const compareToggle = multi
      ? `<div class="ms-compare-bar"><span class="ms-compare-count">共 ${safeAssets.length} 张对比</span>`
        + `<button type="button" class="ms-action-btn" data-media-action="toggle-compare" data-gen-id="${escapeHtml(card.generationId)}">${card.compareMode ? '网格视图' : '并排对比'}</button></div>`
      : '';
    const gridClass = multi
      ? `ms-image-grid ${card.compareMode ? 'is-compare' : `is-cols-${Math.min(safeAssets.length, 2)}`}`
      : 'ms-image-single';
    const itemsHtml = safeAssets.map((asset, idx) => {
      const url = sanitizeMediaCardUrl(asset.url);
      const dims = asset.width && asset.height ? `${asset.width}×${asset.height}` : '';
      const badgeParts = [asset.model && asset.model !== card.modelId ? asset.model : '', dims, compactSize(asset.sizeBytes)].filter(Boolean);
      return `<figure class="ms-image-tile" data-slot-idx="${idx}">`
        + `<button type="button" class="ms-image-btn" data-media-action="preview" data-conversation-action="preview-generated-image" data-operation="${idx}" data-src="${escapeHtml(url)}" data-caption="${escapeHtml(card.prompt)}" aria-label="${escapeHtml(card.prompt || '查看大图')}">`
        + `<img src="${escapeHtml(url)}" alt="${escapeHtml(card.prompt || 'Generated image')}" loading="lazy" />`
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
    // Music & Speech: bespoke Calm Editorial SVG waveform player.
    const url = sanitizeMediaCardUrl(firstAsset?.url);
    const seed = `${card.generationId}:${card.prompt}:${card.modelId}`;
    const totalDur = typeof firstAsset?.durationSeconds === 'number' ? formatAudioClock(firstAsset.durationSeconds) : '--:--';
    const lyricsHtml = card.lyrics
      ? `<details class="ms-lyrics-box"><summary class="ui-disclosure">查看歌词 / 文本</summary><pre class="ms-lyrics-body">${escapeHtml(card.lyrics)}</pre></details>`
      : '';
    bodyHtml = `<div class="ms-audio-player" data-audio-src="${escapeHtml(url)}">`
      + `<audio class="ms-audio-native" src="${escapeHtml(url)}" preload="metadata"></audio>`
      + `<button type="button" class="ms-audio-play-btn" data-media-action="audio-toggle" aria-label="播放 / 暂停">`
      + `<svg class="ms-audio-icon-play" width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><polygon points="6 4 20 12 6 20 6 4"/></svg>`
      + `<svg class="ms-audio-icon-pause" width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="4" width="4" height="16"/><rect x="14" y="4" width="4" height="16"/></svg>`
      + `</button>`
      + `<div class="ms-wave-wrap" data-media-action="audio-seek" role="slider" tabindex="0" aria-label="音频进度" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0">`
      + renderWaveformSvgHtml(seed, 0)
      + `</div>`
      + `<span class="ms-audio-time"><span class="ms-audio-curr">00:00</span> / <span class="ms-audio-dur">${escapeHtml(totalDur)}</span></span>`
      + `</div>${lyricsHtml}`;
  }

  return `<article class="ms-card ms-card-ready ig-result-card" data-generation-id="${escapeHtml(card.generationId)}" data-modality="${card.modality}" data-status="${card.status}">`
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
        compareBtn.textContent = nextCompare ? '网格视图' : '并排对比';
      }
    }
  });
}

/**
 * Hydrate interactive audio waveform playback, side-by-side compare toggle,
 * and action callbacks inside any container holding unified media cards.
 */
export function wireUnifiedMediaCardInteractions(
  root: HTMLElement,
  cardLookup: (generationId: string) => UnifiedMediaCardModel | undefined,
  handlers: MediaCardActionHandlers = {},
): void {
  // 1. Wire HTML5 audio elements <-> SVG waveform bars.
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

    playBtn.addEventListener('click', () => {
      if (audio.paused) {
        void audio.play().catch(() => {});
      } else {
        audio.pause();
      }
    });
    audio.addEventListener('play', () => player.classList.add('is-playing'));
    audio.addEventListener('pause', () => player.classList.remove('is-playing'));
    audio.addEventListener('ended', () => {
      player.classList.remove('is-playing');
      syncBars();
    });
    audio.addEventListener('loadedmetadata', syncBars);
    audio.addEventListener('timeupdate', syncBars);
    waveWrap.addEventListener('click', (ev) => {
      if (!Number.isFinite(audio.duration) || audio.duration <= 0) return;
      const rect = waveWrap.getBoundingClientRect();
      if (rect.width <= 0) return;
      const ratio = Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width));
      audio.currentTime = ratio * audio.duration;
      syncBars();
    });
  });

  // 2. Wire delegated button actions once per root.
  if (root.dataset.msCardActionsWired === '1') return;
  root.dataset.msCardActionsWired = '1';
  root.addEventListener('click', (ev) => {
    const target = (ev.target as HTMLElement | null)?.closest<HTMLElement>('[data-media-action]');
    if (!target) return;
    const action = target.dataset.mediaAction;
    if (!action || action === 'audio-toggle' || action === 'audio-seek') return;
    const genId = target.dataset.genId || target.closest<HTMLElement>('[data-generation-id]')?.dataset.generationId || '';
    const card = cardLookup(genId);

    if (action === 'toggle-compare') {
      const article = target.closest<HTMLElement>('.ms-card');
      const grid = article?.querySelector<HTMLElement>('.ms-image-grid');
      if (grid) {
        const nextCompare = !grid.classList.contains('is-compare');
        grid.classList.toggle('is-compare', nextCompare);
        target.textContent = nextCompare ? '网格视图' : '并排对比';
      }
      return;
    }
    if (action === 'preview' && card && handlers.onPreviewImage) {
      const idx = Number(target.dataset.operation || '0') || 0;
      const asset = card.assets[idx] || card.assets[0];
      if (asset) handlers.onPreviewImage(asset, idx, card);
      return;
    }
    if (action === 'cancel' && handlers.onCancel && genId) {
      handlers.onCancel(genId);
      return;
    }
    if (action === 'retry' && card && handlers.onRetry) {
      handlers.onRetry(card);
      return;
    }
    if (action === 'remix' && handlers.onRemix) {
      if (card) {
        handlers.onRemix(card, card.assets[0]);
      } else {
        const assetUrl = target.dataset.assetUrl || '';
        const modality = (target.dataset.modality as MediaModality) || 'image';
        handlers.onRemix({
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
    if (action === 'insert-chat' && handlers.onInsertChat) {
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
      handlers.onInsertChat(synthetic, synthetic.assets[0]);
      return;
    }
    if (action === 'share-public' && handlers.onSharePublic) {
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
      handlers.onSharePublic(synthetic, synthetic.assets[0]);
      return;
    }
    if (action === 'import-slides' && handlers.onImportSlides) {
      const assetUrl = target.dataset.assetUrl || card?.assets[0]?.url || '';
      const synthetic: UnifiedMediaCardModel = card || {
        generationId: genId,
        modality: 'image',
        status: 'ready',
        prompt: target.dataset.prompt || '',
        modelId: '',
        assets: assetUrl ? [{ url: assetUrl, modality: 'image', ok: true }] : [],
      };
      handlers.onImportSlides(synthetic, synthetic.assets[0]);
      return;
    }
    if (action === 'import-video' && handlers.onImportVideo) {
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
      handlers.onImportVideo(synthetic, synthetic.assets[0]);
    }
  });
}

/** Render a Calm Editorial DOM element for one `UnifiedMediaCardModel`. */
export function renderUnifiedMediaCardElement(
  doc: Document,
  card: UnifiedMediaCardModel,
  handlers: MediaCardActionHandlers = {},
): HTMLElement {
  const host = doc.createElement('div');
  host.className = 'ms-card-host';
  host.innerHTML = renderUnifiedMediaCardHtml(card);
  wireUnifiedMediaCardInteractions(host, () => card, handlers);
  return host;
}
