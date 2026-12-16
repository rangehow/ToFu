/**
 * Declarative `lit-html` view for the Calm Editorial multimodal card.
 * Kept separate from SSR-safe `media-card.ts` so headless Node consumers
 * (`motion-card/cinema.ts`) never pull browser-only `lit-html` at import time.
 */
import { html, nothing, render, svg, type RootPart, type TemplateResult } from 'lit-html';
import { t } from '../../i18n';
import {
  MODALITY_META,
  buildProgressSteps,
  computeWaveformBars,
  formatAudioClock,
  formatSubscriptionProvenance,
  isTerminalStatus,
} from './parameter-controls';
import {
  sanitizeMediaCardUrl,
  wireUnifiedMediaCardInteractions,
  type MediaCardActionHandlers,
  type UnifiedMediaAssetView,
  type UnifiedMediaCardModel,
} from './media-card';

type LitHostElement = HTMLElement & { _$litPart$?: RootPart };

export function safeLitRender(template: TemplateResult | typeof nothing, container: HTMLElement): void {
  const host = container as LitHostElement;
  const part = host._$litPart$;
  if (part && part.startNode?.parentNode !== container) {
    delete host._$litPart$;
  }
  if (!host._$litPart$ && container.childNodes.length > 0) {
    container.replaceChildren();
  }
  render(template, container, { creationScope: container.ownerDocument });
}

function compactSize(bytes: number | undefined): string {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return '';
  if (n < 1024) return `${Math.round(n)} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

function renderWaveformSvgTemplate(seed: string, progressRatio = 0): TemplateResult {
  const bars = computeWaveformBars(seed, 36);
  const width = 288;
  const height = 40;
  const step = width / bars.length;
  const barW = Math.max(3, step - 3);
  const playedIdx = Math.floor(progressRatio * bars.length);
  return html`<svg
    class="ms-wave-svg"
    viewBox="0 0 ${width} ${height}"
    preserveAspectRatio="none"
    aria-hidden="true"
  >
    ${bars.map((amp, i) => {
      const barH = Math.max(4, Math.round(amp * (height - 6)));
      const x = (i * step + 1.5).toFixed(1);
      const y = ((height - barH) / 2).toFixed(1);
      const cls = i < playedIdx ? 'ms-wave-bar is-played' : 'ms-wave-bar';
      return svg`<rect class=${cls} x=${x} y=${y} width=${barW.toFixed(1)} height=${barH} rx="2" data-bar-idx=${i}/>`;
    })}
  </svg>`;
}

function renderProvenancePillsTemplate(card: UnifiedMediaCardModel): TemplateResult {
  const meta = MODALITY_META[card.modality] || MODALITY_META.image;
  const hasCost = typeof card.actualCostUsd === 'number' && Number.isFinite(card.actualCostUsd);
  const isIncluded = hasCost && card.actualCostUsd === 0 && card.subscriptionSource?.channel_tier === 0;
  const paidCost = hasCost && (card.actualCostUsd ?? 0) > 0
    ? `${card.currency === 'CNY' ? '¥' : '$'}${(card.actualCostUsd ?? 0).toFixed(4)}`
    : '';
  return html`<div class="ms-card-meta">
    <span class="ms-pill ms-pill-modality">${meta.label}</span>
    ${card.modelId ? html`<span class="ms-pill ms-pill-mono">${card.modelId}</span>` : nothing}
    ${card.subscriptionSource
      ? html`<span class="ms-pill ms-pill-source" title=${formatSubscriptionProvenance(card.subscriptionSource)}>${card.subscriptionSource.provider_name}</span>`
      : (card.providerName || card.providerId)
        ? html`<span class="ms-pill">${card.providerName || card.providerId || ''}</span>`
        : nothing}
    ${isIncluded
      ? html`<span class="ms-pill ms-pill-included">${t('mediaStudio.card.includedPill')}</span>`
      : paidCost
        ? html`<span class="ms-pill ms-pill-mono">${paidCost}</span>`
        : nothing}
    ${typeof card.elapsedSeconds === 'number' && card.elapsedSeconds > 0
      ? html`<span class="ms-pill ms-pill-mono">${card.elapsedSeconds.toFixed(1)}s</span>`
      : nothing}
  </div>`;
}

function renderActionBarTemplate(card: UnifiedMediaCardModel, primaryAsset?: UnifiedMediaAssetView): TemplateResult | typeof nothing {
  const assetUrl = sanitizeMediaCardUrl(primaryAsset?.url);
  const dlUrl = sanitizeMediaCardUrl(primaryAsset?.downloadUrl || primaryAsset?.url);
  const dlName = primaryAsset?.filename || `tofu-${card.modality}-${card.generationId || 'asset'}`;
  if (!dlUrl && !assetUrl && !primaryAsset?.assetId) return nothing;
  return html`<div class="ms-card-actions">
    ${dlUrl
      ? html`<a class="ms-action-btn" href=${dlUrl} download=${dlName} rel="noopener" title=${t('mediaStudio.card.downloadTitle')}>${t('mediaStudio.card.download')}</a>`
      : nothing}
    ${assetUrl && (card.modality === 'image' || card.modality === 'video')
      ? html`<button
          type="button"
          class="ms-action-btn"
          data-media-action="remix"
          data-gen-id=${card.generationId}
          data-asset-url=${assetUrl}
          data-asset-id=${primaryAsset?.assetId || ''}
          data-modality=${card.modality}
        >${t('mediaStudio.card.remix')}</button>`
      : nothing}
    ${assetUrl
      ? html`<button
          type="button"
          class="ms-action-btn"
          data-media-action="insert-chat"
          data-gen-id=${card.generationId}
          data-asset-url=${assetUrl}
          data-asset-id=${primaryAsset?.assetId || ''}
          data-modality=${card.modality}
          data-prompt=${card.prompt}
        >${t('mediaStudio.card.insertChat')}</button>`
      : nothing}
    ${primaryAsset?.assetId
      ? html`<button
          type="button"
          class="ms-action-btn"
          data-media-action="share-public"
          data-gen-id=${card.generationId}
          data-asset-url=${assetUrl}
          data-asset-id=${primaryAsset.assetId}
          data-mime=${primaryAsset.mimeType || ''}
          data-filename=${primaryAsset.filename || ''}
          data-modality=${card.modality}
          data-prompt=${card.prompt}
        >${t('mediaStudio.card.sharePublic')}</button>`
      : nothing}
    ${assetUrl && card.modality === 'image'
      ? html`<button
          type="button"
          class="ms-action-btn"
          data-media-action="import-slides"
          data-gen-id=${card.generationId}
          data-asset-url=${assetUrl}
          data-prompt=${card.prompt}
        >${t('mediaStudio.card.importSlides')}</button>`
      : nothing}
    ${assetUrl
      ? html`<button
          type="button"
          class="ms-action-btn"
          data-media-action="import-video"
          data-gen-id=${card.generationId}
          data-asset-url=${assetUrl}
          data-modality=${card.modality}
          data-prompt=${card.prompt}
        >${t('mediaStudio.card.importVideo')}</button>`
      : nothing}
    ${assetUrl
      ? html`<button
          type="button"
          class="ms-action-btn"
          data-media-action="import-paper"
          data-gen-id=${card.generationId}
          data-asset-url=${assetUrl}
          data-asset-id=${primaryAsset?.assetId || ''}
          data-modality=${card.modality}
          data-prompt=${card.prompt}
        >${t('mediaStudio.card.openInPaper')}</button>`
      : nothing}
  </div>`;
}

/**
 * Declarative `lit-html` Calm Editorial multimodal card template.
 * Preserves DOM identity, audio/video playback state, and XSS-safe bindings across updates.
 */
export function renderUnifiedMediaCardTemplate(card: UnifiedMediaCardModel): TemplateResult {
  const active = !isTerminalStatus(card.status);
  const safeAssets = (card.assets || []).filter((a) => a.ok !== false && Boolean(sanitizeMediaCardUrl(a.url)));
  const firstAsset = safeAssets[0];

  if (active && safeAssets.length === 0) {
    const pct = Math.max(4, Math.min(100, Number(card.progressPercent ?? 12)));
    const steps = buildProgressSteps(card.status);
    return html`<article
      class="ms-card ms-card-progress"
      data-generation-id=${card.generationId}
      data-modality=${card.modality}
      data-status=${card.status}
    >
      <header class="ms-card-head">
        <div class="ms-card-title-row">
          <span class="ms-status-dot is-live"></span>
          <span class="ms-card-stage">${card.stageMessage || t('mediaStudio.card.generating')}</span>
          <span class="ms-card-pct">${pct}%</span>
        </div>
        ${renderProvenancePillsTemplate(card)}
      </header>
      <div class="ms-progress-track" role="progressbar" aria-valuenow=${pct} aria-valuemin="0" aria-valuemax="100">
        <div class="ms-progress-fill" style=${`width:${pct}%`}></div>
      </div>
      <div class="ms-stepper">
        ${steps.map((s) => html`<span class=${`ms-step is-${s.state}`}>${s.label}</span>`)}
      </div>
      <p class="ms-card-prompt">${card.prompt}</p>
      <footer class="ms-card-foot">
        <button type="button" class="ms-action-btn ms-action-danger" data-media-action="cancel" data-gen-id=${card.generationId}>
          ${t('mediaStudio.card.cancelTask')}
        </button>
      </footer>
    </article>`;
  }

  if ((card.status === 'failed' || card.status === 'cancelled') && safeAssets.length === 0) {
    const isCancel = card.status === 'cancelled';
    return html`<article
      class="ms-card ms-card-error"
      data-generation-id=${card.generationId}
      data-modality=${card.modality}
      data-status=${card.status}
    >
      <header class="ms-card-head">
        <div class="ms-card-title-row">
          <span class="ms-status-dot is-err"></span>
          <span class="ms-card-stage">${isCancel ? t('mediaStudio.card.cancelledTitle') : t('mediaStudio.card.failedTitle')}</span>
        </div>
        ${renderProvenancePillsTemplate(card)}
      </header>
      <p class="ms-error-detail">${card.error || (isCancel ? t('mediaStudio.card.cancelledDetail') : t('mediaStudio.card.failedDetail'))}</p>
      <footer class="ms-card-foot">
        <button type="button" class="ms-action-btn ms-action-primary" data-media-action="retry" data-gen-id=${card.generationId}>
          ${t('mediaStudio.card.retry')}
        </button>
      </footer>
    </article>`;
  }

  let body: TemplateResult;
  if (card.modality === 'image') {
    const multi = safeAssets.length > 1;
    const gridClass = multi
      ? `ms-image-grid ${card.compareMode ? 'is-compare' : `is-cols-${Math.min(safeAssets.length, 2)}`}`
      : 'ms-image-single';
    body = html`
      ${multi
        ? html`<div class="ms-compare-bar">
            <span class="ms-compare-count">${t('mediaStudio.card.compareCount', { count: safeAssets.length })}</span>
            <button type="button" class="ms-action-btn" data-media-action="toggle-compare" data-gen-id=${card.generationId}>
              ${card.compareMode ? t('mediaStudio.card.gridView') : t('mediaStudio.card.compareView')}
            </button>
          </div>`
        : nothing}
      <div class=${gridClass}>
        ${safeAssets.map((asset, idx) => {
          const url = sanitizeMediaCardUrl(asset.url);
          const dims = asset.width && asset.height ? `${asset.width}×${asset.height}` : '';
          const badgeParts = [asset.model && asset.model !== card.modelId ? asset.model : '', dims, compactSize(asset.sizeBytes)].filter(Boolean);
          return html`<figure class="ms-image-tile" data-slot-idx=${idx}>
            <button
              type="button"
              class="ms-image-btn"
              data-media-action="preview"
              data-conversation-action="preview-generated-image"
              data-operation=${idx}
              data-src=${url}
              data-caption=${card.prompt}
              aria-label=${card.prompt || t('mediaStudio.card.viewFullImage')}
            >
              <img src=${url} alt=${card.prompt || t('mediaStudio.card.generatedImageAlt')} loading="lazy" />
            </button>
            ${badgeParts.length ? html`<figcaption class="ms-tile-caption">${badgeParts.join(' · ')}</figcaption>` : nothing}
          </figure>`;
        })}
      </div>`;
  } else if (card.modality === 'video') {
    const url = sanitizeMediaCardUrl(firstAsset?.url);
    const metaTags = [
      firstAsset?.width && firstAsset?.height ? `${firstAsset.width}×${firstAsset.height}` : '',
      typeof firstAsset?.durationSeconds === 'number' ? `${firstAsset.durationSeconds.toFixed(1)}s` : '',
      compactSize(firstAsset?.sizeBytes),
    ].filter(Boolean);
    body = html`<div class="ms-video-stage">
      <video class="ms-video-player" src=${url} controls playsinline preload="metadata"></video>
      ${metaTags.length ? html`<div class="ms-stage-caption">${metaTags.join(' · ')}</div>` : nothing}
    </div>`;
  } else {
    const url = sanitizeMediaCardUrl(firstAsset?.url);
    const seed = `${card.generationId}:${card.prompt}:${card.modelId}`;
    const totalDur = typeof firstAsset?.durationSeconds === 'number' ? formatAudioClock(firstAsset.durationSeconds) : '--:--';
    body = html`<div class="ms-audio-player" data-audio-src=${url}>
        <audio class="ms-audio-native" src=${url} preload="metadata"></audio>
        <button type="button" class="ms-audio-play-btn" data-media-action="audio-toggle" aria-label=${t('mediaStudio.card.audioPlayPause')}>
          <svg class="ms-audio-icon-play" width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><polygon points="6 4 20 12 6 20 6 4"/></svg>
          <svg class="ms-audio-icon-pause" width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="4" width="4" height="16"/><rect x="14" y="4" width="4" height="16"/></svg>
        </button>
        <div class="ms-wave-wrap" data-media-action="audio-seek" role="slider" tabindex="0" aria-label=${t('mediaStudio.card.audioSeek')} aria-valuemin="0" aria-valuemax="100" aria-valuenow="0">
          ${renderWaveformSvgTemplate(seed, 0)}
        </div>
        <span class="ms-audio-time"><span class="ms-audio-curr">00:00</span> / <span class="ms-audio-dur">${totalDur}</span></span>
      </div>
      ${card.lyrics
        ? html`<details class="ms-lyrics-box"><summary class="ui-disclosure">${t('mediaStudio.card.viewLyrics')}</summary><pre class="ms-lyrics-body">${card.lyrics}</pre></details>`
        : nothing}`;
  }

  return html`<article
    class="ms-card ms-card-ready ig-result-card"
    data-generation-id=${card.generationId}
    data-modality=${card.modality}
    data-status=${card.status}
  >
    ${body}
    <footer class="ms-card-foot ms-card-foot-rich">
      <div class="ms-card-copy">
        <p class="ms-card-prompt" title=${card.prompt}>${card.prompt || card.modelId}</p>
        ${renderProvenancePillsTemplate(card)}
      </div>
      ${renderActionBarTemplate(card, firstAsset)}
    </footer>
  </article>`;
}

/** Render a Calm Editorial DOM element for one `UnifiedMediaCardModel` via lit-html. */
export function renderUnifiedMediaCardElement(
  doc: Document,
  card: UnifiedMediaCardModel,
  handlers: MediaCardActionHandlers = {},
): HTMLElement {
  const host = doc.createElement('div');
  host.className = 'ms-card-host';
  safeLitRender(renderUnifiedMediaCardTemplate(card), host);
  wireUnifiedMediaCardInteractions(host, () => card, handlers);
  return host;
}
