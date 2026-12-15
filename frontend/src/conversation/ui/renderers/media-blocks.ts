/**
 * Image generation, artifact and attachment DOM projections. Resolves media
 * through injected ports and rejects unsupported URL schemes.
 * Entry points: renderImageGenerationBlock, renderArtifactsBlock,
 * renderAttachmentsBlock.
 * Dependencies: conversation-view-model, ports, icons, localized-copy.
 */
import '../../../styles/application/02-image-results.css';
import '../../../styles/application/02-image-batch.css';
import type { ConversationBlockViewModel } from '../../presentation/conversation-view-model';
import type { ClassicConversationRendererPorts } from './ports';
import {
  ensureDocumentMediaCardDelegation,
  renderUnifiedMediaCardHtml,
  type UnifiedMediaAssetView,
  type UnifiedMediaCardModel,
} from '../../../features/media-studio/media-card';
import {
  documentAttachmentGlyph,
  lineSvgIcon,
} from './icons';
import {
  textFor,
  formatDuration,
  displayJson,
} from './localized-copy';

function safeMediaUrl(
  raw: string | undefined,
  ports: ClassicConversationRendererPorts,
): string {
  if (!raw) return '';
  const resolved = (ports.resolveMediaUrl?.(raw) ?? raw).trim();
  if (/^(?:https?:|blob:)/i.test(resolved)) return resolved;
  if (/^data:image\/(?:avif|gif|jpe?g|png|webp);base64,/i.test(resolved)) {
    return resolved;
  }
  if (/^(?:\/|\.\.?\/)/.test(resolved)) return resolved;
  return '';
}

function compactFileSize(bytes: number | undefined): string {
  const value = Number(bytes || 0);
  if (!Number.isFinite(value) || value <= 0) return '';
  if (value < 1024) return `${Math.round(value)} B`;
  if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KB`;
  return `${(value / (1024 * 1024)).toFixed(1)} MB`;
}

export function renderImageGenerationBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'image-generation' }>,
  ports: ClassicConversationRendererPorts,
): void {
  const generation = block.value;
  const document = node.ownerDocument;
  ensureDocumentMediaCardDelegation(document);
  node.className = 'conversation-block conversation-block--image-generation message-body';
  const wrapper = document.createElement('div');
  wrapper.className = generation.mode === 'batch'
    ? 'ig-batch-wrapper' : 'ig-result-wrapper';

  const okResults = generation.results
    .map((result, index) => ({ result, index, source: safeMediaUrl(result.imageUrl, ports) }))
    .filter((entry) => entry.result.ok && Boolean(entry.source));

  // When all settled entries succeeded, render through the single shared Calm
  // Editorial multimodal card (multi-image comparison, Remix, Download, Slides & Video handoff).
  if (generation.status !== 'running' && okResults.length > 0 && okResults.length === generation.results.length) {
    const first = okResults[0].result;
    const assets: UnifiedMediaAssetView[] = okResults.map(({ result, source }) => ({
      url: source,
      downloadUrl: source,
      modality: 'image',
      model: result.model,
      providerId: result.providerId,
      aspectRatio: result.aspectRatio,
      sizeBytes: result.fileSize,
      elapsedSeconds: result.elapsedSeconds,
      prompt: result.prompt,
      ok: true,
    }));
    const cardModel: UnifiedMediaCardModel = {
      generationId: generation.blockId || `ig-${Date.now()}`,
      modality: 'image',
      status: 'ready',
      prompt: first.prompt || first.model || '',
      modelId: first.model || '',
      providerId: first.providerId || '',
      elapsedSeconds: first.elapsedSeconds,
      assets,
    };
    wrapper.innerHTML = renderUnifiedMediaCardHtml(cardModel);
    node.replaceChildren(wrapper);
    return;
  }

  if (generation.mode === 'batch' || generation.results.length !== 1) {
    const banner = document.createElement('div');
    banner.className = 'ig-batch-banner';
    const successes = okResults.length;
    banner.textContent = generation.status === 'running'
      ? textFor(ports, 'chat.igGenerating', 'Generating…')
      : `${generation.results.length} results · ${successes} succeeded`;
    wrapper.appendChild(banner);
  }
  const grid = document.createElement('div');
  grid.className = generation.mode === 'batch'
    ? `ig-batch-grid ig-cols-${Math.min(Math.max(generation.results.length, 1), 2)}`
    : 'ig-result-card-grid';
  generation.results.forEach((result, index) => {
    const slot = document.createElement('div');
    slot.className = 'ig-batch-slot';
    slot.dataset.slotIdx = String(index);
    const source = safeMediaUrl(result.imageUrl, ports);
    if (result.ok && source) {
      const cardModel: UnifiedMediaCardModel = {
        generationId: `${generation.blockId || 'ig'}-${index}`,
        modality: 'image',
        status: 'ready',
        prompt: result.prompt || result.model || '',
        modelId: result.model || '',
        providerId: result.providerId || '',
        elapsedSeconds: result.elapsedSeconds,
        assets: [{
          url: source,
          downloadUrl: source,
          modality: 'image',
          model: result.model,
          providerId: result.providerId,
          aspectRatio: result.aspectRatio,
          sizeBytes: result.fileSize,
          elapsedSeconds: result.elapsedSeconds,
          prompt: result.prompt,
          ok: true,
        }],
      };
      slot.innerHTML = renderUnifiedMediaCardHtml(cardModel);
      const previewBtn = slot.querySelector<HTMLElement>('.ms-image-btn');
      if (previewBtn) {
        previewBtn.dataset.operation = String(index);
      }
    } else if (generation.status === 'running' || result.error === 'pending') {
      slot.classList.add('ig-generating', 'ig-batch-loading');
      const spinner = document.createElement('div');
      spinner.className = 'ig-gen-spinner';
      const title = document.createElement('div');
      title.className = 'ig-gen-title';
      title.textContent = result.model || 'Generating…';
      const status = document.createElement('div');
      status.className = 'ig-gen-subtitle';
      status.textContent = textFor(ports, 'chat.igGenerating', 'Generating…');
      slot.append(spinner, title, status);
    } else {
      const error = document.createElement('div');
      error.className = `ig-batch-error ig-error-${result.errorType || 'generic'}`;
      const title = document.createElement('div');
      title.className = 'ig-error-title';
      title.textContent = result.model || 'Image generation';
      const detail = document.createElement('div');
      detail.className = 'ig-error-text';
      detail.textContent = result.error || 'Generation failed';
      const retry = document.createElement('button');
      retry.type = 'button';
      retry.className = 'ig-slot-retry-btn';
      retry.dataset.conversationAction = 'retry-image-generation';
      retry.dataset.operation = String(index);
      retry.textContent = textFor(ports, 'chat.retry', 'Retry');
      error.append(title, detail, retry);
      slot.appendChild(error);
    }
    grid.appendChild(slot);
  });
  if (!generation.results.length && generation.error != null) {
    const error = document.createElement('div');
    error.className = 'ig-batch-error ig-error-generic';
    error.textContent = typeof generation.error === 'string'
      ? generation.error : displayJson(generation.error);
    grid.appendChild(error);
  }
  wrapper.appendChild(grid);
  if (generation.status === 'running') {
    const cancel = document.createElement('button');
    cancel.type = 'button';
    cancel.className = 'ig-gen-cancel';
    cancel.dataset.conversationAction = 'cancel-image-generation';
    cancel.textContent = textFor(ports, 'chat.cancelGeneration', 'Cancel');
    wrapper.appendChild(cancel);
  }
  node.replaceChildren(wrapper);
}

function appendBadgeText(
  parent: HTMLElement,
  name: string,
  meta: string,
  iconText = '',
): void {
  if (iconText) {
    const icon = parent.ownerDocument.createElement('span');
    icon.className = 'reply-quote-badge-icon';
    icon.textContent = iconText;
    parent.appendChild(icon);
  }
  const info = parent.ownerDocument.createElement('span');
  info.className = 'reply-quote-badge-info';
  const title = parent.ownerDocument.createElement('span');
  title.className = 'reply-quote-badge-name';
  title.textContent = name;
  const metadata = parent.ownerDocument.createElement('span');
  metadata.className = 'reply-quote-badge-meta';
  metadata.textContent = meta;
  info.append(title, metadata);
  parent.appendChild(info);
}

export function renderAttachmentsBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'attachments' }>,
  ports: ClassicConversationRendererPorts,
): void {
  node.className = 'conversation-block conversation-block--attachments message-body';
  const document = node.ownerDocument;
  const children: HTMLElement[] = [];
  /* A unified image attachment (a channel file, a lead's attached image) shows
   * as the thumbnail a human's uploaded image does. */
  const isImageMedia = (item: typeof block.mediaAttachments[number]): boolean =>
    ((item.kind as string) === 'image'
      || (item.kind === 'document' && /^image\//i.test(item.mimeType ?? '')))
    && Boolean(safeMediaUrl(item.sourceUrl, ports));
  const imageMedia = block.mediaAttachments.filter(isImageMedia);
  if (block.images.length || imageMedia.length) {
    const grid = document.createElement('div');
    grid.className = 'msg-image-grid';
    const sourceLabels: Readonly<Record<string, string>> = {
      clip_render: 'CLIP', vector_clip: 'VEC', page_render: 'SCAN',
      embedded: 'RAW', pixmap_fallback: 'PIX', pymupdf4llm: 'FIG',
      figure_page_render: 'FIG',
    };
    block.images.forEach((item, index) => {
      const source = safeMediaUrl(item.preview, ports);
      const interactive = Boolean(source && !source.endsWith('...'));
      const thumb = document.createElement(interactive ? 'button' : 'div');
      thumb.className = `msg-img-thumb conversation-attachment-button${
        item.pdfPage ? ' pdf-page' : ''}${interactive ? '' : ' placeholder'}`;
      if (interactive) {
        (thumb as HTMLButtonElement).type = 'button';
        thumb.dataset.conversationAction = 'preview-image';
        thumb.dataset.operation = String(index);
        thumb.setAttribute('aria-label', item.caption || 'Preview image');
      }
      if (item.caption) thumb.title = item.caption;
      if (interactive) {
        const image = document.createElement('img');
        image.src = source;
        image.alt = item.caption || 'Image attachment';
        image.width = 80;
        image.height = 80;
        image.loading = 'lazy';
        thumb.appendChild(image);
      } else {
        const placeholder = document.createElement('span');
        placeholder.className = 'msg-img-placeholder-icon';
        placeholder.textContent = 'IMG';
        thumb.appendChild(placeholder);
      }
      const sourceLabel = sourceLabels[item.pdfImageSource ?? '']
        || (item.pdfPage ? 'PDF' : '');
      if (sourceLabel) {
        const badge = document.createElement('span');
        badge.className = 'msg-img-badge';
        badge.textContent = sourceLabel;
        thumb.appendChild(badge);
      }
      const size = document.createElement('span');
      size.className = 'msg-img-size';
      const imgSizeBytes = (item as { sizeBytes?: number }).sizeBytes;
      const sizeText = item.sizeKB != null
        ? `${item.sizeKB}KB`
        : (compactFileSize(imgSizeBytes) || '?KB');
      size.textContent = item.pdfPage
        ? `P${item.pdfPage}/${item.pdfTotal ?? '?'} · ${sizeText}`
        : sizeText;
      thumb.appendChild(size);
      grid.appendChild(thumb);
    });
    imageMedia.forEach((item) => {
      const thumb = document.createElement('button');
      thumb.type = 'button';
      thumb.className = 'msg-img-thumb conversation-attachment-button';
      thumb.dataset.conversationAction = 'open-media';
      thumb.dataset.operation = item.attachmentId;
      thumb.title = item.name ?? '';
      thumb.setAttribute('aria-label', item.name || 'Preview image');
      const image = document.createElement('img');
      image.src = safeMediaUrl(item.sourceUrl, ports);
      image.alt = item.name || 'Image attachment';
      image.width = 80;
      image.height = 80;
      image.loading = 'lazy';
      thumb.appendChild(image);
      const size = document.createElement('span');
      size.className = 'msg-img-size';
      size.textContent = compactFileSize(item.sizeBytes) || '?KB';
      thumb.appendChild(size);
      grid.appendChild(thumb);
    });
    children.push(grid);
  }
  const videoItems = [
    ...block.videos.map((item, index) => ({ item, legacyIndex: index })),
    ...block.mediaAttachments.filter((item) => item.kind === 'video')
      .map((item) => ({ item, legacyIndex: null })),
  ];
  if (videoItems.length) {
    const list = document.createElement('div');
    list.className = 'msg-video-list';
    videoItems.forEach(({ item, legacyIndex }) => {
      const unified = legacyIndex === null
        ? item as typeof block.mediaAttachments[number] : null;
      const legacy = legacyIndex === null
        ? null
        : item as (typeof block.videos[number] & {
            sourceUrl?: string;
            previewUrl?: string;
            durationSeconds?: number;
            frameCount?: number;
            sizeBytes?: number;
            status?: string;
            attachmentId?: string;
          });
      const card = document.createElement('button');
      card.type = 'button';
      card.className = 'msg-video-card conversation-attachment-button';
      const videoUrl = safeMediaUrl(
        unified?.sourceUrl ?? legacy?.sourceUrl ?? legacy?.video_url, ports);
      if (videoUrl) {
        card.dataset.conversationAction = unified ? 'open-media' : 'open-video';
        card.dataset.operation = unified
          ? unified.attachmentId : String(legacyIndex);
      } else {
        card.disabled = true;
      }
      const itemName = unified?.name ?? legacy?.name ?? 'video';
      card.title = itemName;
      const thumb = document.createElement('span');
      thumb.className = 'msg-video-thumb';
      const poster = safeMediaUrl(
        unified?.previewUrl ?? legacy?.previewUrl ?? legacy?.poster, ports);
      if (poster) {
        const image = document.createElement('img');
        image.src = poster;
        image.alt = `${itemName} poster`;
        image.width = 72;
        image.height = 44;
        image.loading = 'lazy';
        thumb.appendChild(image);
      }
      const play = document.createElement('span');
      play.className = 'msg-video-play';
      play.appendChild(lineSvgIcon(document, [
        'M5.5 3.75 12 8l-6.5 4.25v-8.5Z',
      ]));
      thumb.appendChild(play);
      const info = document.createElement('span');
      info.className = 'msg-video-info';
      const name = document.createElement('span');
      name.className = 'msg-video-name';
      name.textContent = itemName;
      const metadata = document.createElement('span');
      metadata.className = 'msg-video-meta';
      const frameCount = unified
        ? (unified.frameCount ?? 0)
        : (legacy?.frameCount ?? legacy?.frame_count ?? legacy?.frames?.length ?? 0);
      const durationSeconds = unified?.durationSeconds ?? legacy?.durationSeconds ?? legacy?.duration_s;
      const videoSizeText = compactFileSize(unified?.sizeBytes ?? legacy?.sizeBytes);
      metadata.textContent = [
        durationSeconds ? formatDuration(durationSeconds) : '',
        frameCount > 0 || !videoSizeText
          ? `${frameCount} ${textFor(ports, 'upload.videoFrames', 'frames')}`
          : videoSizeText,
        unified
          ? unified.status
          : (legacy?.status
            || (legacy?.transcript
              ? textFor(ports, 'upload.videoTranscript', 'transcript') : '')),
      ].filter(Boolean).join(' · ');
      info.append(name, metadata);
      card.append(thumb, info);
      list.appendChild(card);
    });
    children.push(list);
  }
  const documentItems = [
    ...block.pdfTexts.map((item, index) => ({ item, legacyIndex: index })),
    ...block.mediaAttachments.filter((item) => item.kind === 'document' && !isImageMedia(item))
      .map((item) => ({ item, legacyIndex: null })),
  ];
  if (documentItems.length) {
    const documents = document.createElement('div');
    documents.className = 'pdf-attachments-indicator';
    documentItems.forEach(({ item, legacyIndex }) => {
      const unified = legacyIndex === null
        ? item as typeof block.mediaAttachments[number] : null;
      const legacy = legacyIndex === null
        ? null : item as typeof block.pdfTexts[number];
      /* An archive has no text body to preview: it is a labelled, inert
       * badge naming the stored file. */
      const archive = legacy?.kind === 'archive';
      const badge = document.createElement(archive ? 'span' : 'button');
      badge.className = `pdf-attach-badge${archive ? ' pdf-attach-badge--archive' : ' conversation-attachment-button'}`;
      if (!archive) {
        (badge as HTMLButtonElement).type = 'button';
        badge.dataset.conversationAction = unified ? 'open-media' : 'preview-document';
        badge.dataset.operation = unified
          ? unified.attachmentId : String(legacyIndex);
      }
      badge.title = archive && legacy?.archivePath
        ? `${legacy.name ?? 'archive'}\n${legacy.archivePath}`
        : (unified?.name ?? legacy?.name ?? 'Document');
      const icon = document.createElement('span');
      icon.className = 'pdf-attach-icon';
      icon.textContent = documentAttachmentGlyph(unified?.name ?? legacy?.name ?? '');
      const info = document.createElement('span');
      info.className = 'pdf-attach-info';
      const name = document.createElement('span');
      name.className = 'pdf-attach-name';
      const fullName = unified?.name ?? legacy?.name ?? 'Document';
      name.textContent = fullName.length > 25 ? `${fullName.slice(0, 23)}…` : fullName;
      const metadata = document.createElement('span');
      metadata.className = 'pdf-attach-meta';
      const length = unified
        ? (unified.textChars ?? 0)
        : (legacy?.textLength ?? legacy?.text?.length ?? 0);
      const lengthText = length >= 1024 ? `${(length / 1024).toFixed(1)}KB`
        : `${length} chars`;
      metadata.textContent = archive ? [
        compactFileSize(legacy?.sizeBytes),
        textFor(ports, 'archive.notExtracted', 'not extracted'),
      ].filter(Boolean).join(' · ') : [
        `${unified?.pages ?? legacy?.pages ?? '?'} pages`, lengthText,
        unified ? unified.status : (legacy?.isScanned ? 'scanned' : ''),
        (unified?.method ?? legacy?.method) === 'vlm' ? 'VLM' : '',
      ].filter(Boolean).join(' · ');
      info.append(name, metadata);
      badge.append(icon, info);
      documents.appendChild(badge);
    });
    children.push(documents);
  }
  for (const quote of block.replyQuotes) {
    const badge = document.createElement('div');
    badge.className = 'reply-quote-badge';
    const preview = quote.replace(/\s+/g, ' ').slice(0, 80);
    badge.title = quote.slice(0, 300);
    const lines = quote.split('\n').length;
    appendBadgeText(badge, `${preview}${quote.length > 80 ? '…' : ''}`,
      `${quote.length} chars · ${lines} line${lines === 1 ? '' : 's'}`);
    children.push(badge);
  }
  for (const reference of block.conversationReferences) {
    const badge = document.createElement('div');
    badge.className = 'reply-quote-badge conv-ref-badge';
    const title = reference.title || reference.id || 'Conversation';
    badge.title = title;
    appendBadgeText(badge, title,
      textFor(ports, 'chat.convRefMeta', 'Conversation reference'), '@');
    children.push(badge);
  }
  node.replaceChildren(...children);
}
