/** Turn-level grounded evidence presentation: streaming inline [S#] numbered
 * citation chips, source cards in the Turn Sources section,
 * inline ![[M1,M2]] side-by-side media strips, automatic unembedded media strips,
 * and a right-docked Sources Drawer driven solely by TurnProjection.evidenceLedger
 * (zero remote metadata/favicon fetches; owner-scoped asset delivery only).
 */
import '../styles/application/03-rich-citations.css';
import { createButton, createDialog, createDrawer } from '../ui';
import { iconHtml } from '../icons';
import { request } from '../api/transport';
import type {
  TurnEvidenceLedger,
  TurnEvidenceMedia,
  TurnEvidenceSource,
} from '../api/conversation-sync.generated';
import { safeCitationUrl } from './citations';
import {
  evidenceLedgerSignature,
  registerEvidencePresenterHooks,
  resolveTurnEvidence,
} from './evidence-signature';
export { evidenceLedgerSignature, resolveTurnEvidence };

export interface EvidencePresenterPorts {
  text?(key: string, fallback: string): string;
  asset?(assetId: string, signal: AbortSignal): Promise<Blob>;
  previewImage?(source: string): void;
  resolveMediaUrl?(url: string): string;
}

const IMAGE_MIME_TYPES = new Set([
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/gif',
]);
const MEDIA_TOKEN_RE = /!\[\[(M[1-9][0-9]{0,5}(?:\s*,\s*M[1-9][0-9]{0,5})*)\]\]/g;
const COMBINED_TOKEN_RE = /!\[\[(M[1-9][0-9]{0,5}(?:\s*,\s*M[1-9][0-9]{0,5})*)\]\]|\[S([1-9][0-9]{0,5})\]/g;
const SKIP_ANCESTORS = 'pre,code,a,button,script,style,textarea,svg,math,.rich-evidence-pill,.rich-media-strip,.rich-response';

interface MountedEvidenceState {
  scope: string;
  inlineIdentity: string;
  footerIdentity: string;
  mutatedProse: boolean;
  citedIds: Set<string>;
  embeddedMediaIds: Set<string>;
  inlineCleanups: Array<() => void>;
  footerCleanups: Array<() => void>;
  activeDialog: { close(): void; key: string } | null;
  activeDrawer: { close(): void } | null;
}

const mountedByBody = new WeakMap<HTMLElement, MountedEvidenceState>();

function cleanDomain(url: string, supplied?: string): string {
  if (supplied && supplied.trim()) {
    return supplied.trim().replace(/^www\./i, '').toLowerCase();
  }
  try {
    return new URL(url).hostname.replace(/^www\./i, '').toLowerCase();
  } catch {
    return '';
  }
}

function sourceIndexLabel(sourceId: string): string {
  const match = /^S([1-9][0-9]{0,5})$/.exec(sourceId);
  return match ? match[1] : sourceId;
}

function domainMonogram(domain: string, title: string): string {
  const candidate = (domain || title).replace(/^[^A-Za-z0-9\u4e00-\u9fff]+/, '');
  const first = Array.from(candidate)[0];
  return first ? first.toUpperCase() : '•';
}

function mediaCountBucket(count: number): '1' | '2' | '3' | 'many' {
  if (count <= 1) return '1';
  if (count === 2) return '2';
  if (count === 3) return '3';
  return 'many';
}

function getOrCreateState(body: HTMLElement, scope: string): MountedEvidenceState {
  let state = mountedByBody.get(body);
  if (state && state.scope !== scope) {
    disposeTurnEvidence(body);
    state = undefined;
  }
  if (!state) {
    state = {
      scope,
      inlineIdentity: '',
      footerIdentity: '',
      mutatedProse: false,
      citedIds: new Set(),
      embeddedMediaIds: new Set(),
      inlineCleanups: [],
      footerCleanups: [],
      activeDialog: null,
      activeDrawer: null,
    };
    mountedByBody.set(body, state);
  }
  return state;
}

export function hasMutatedProseEvidence(body: HTMLElement): boolean {
  return mountedByBody.get(body)?.mutatedProse ?? false;
}

export function isInlineEvidenceCurrent(
  body: HTMLElement,
  scope: string,
  proseSignature: string,
  evidenceSignature: string,
): boolean {
  const state = mountedByBody.get(body);
  if (!state || !state.mutatedProse || state.scope !== scope) return false;
  return state.inlineIdentity === `${proseSignature}\u0000${evidenceSignature}`;
}

export function disposeTurnEvidence(body: HTMLElement): void {
  const state = mountedByBody.get(body);
  if (!state) return;
  state.activeDialog?.close();
  state.activeDialog = null;
  state.activeDrawer?.close();
  state.activeDrawer = null;
  state.inlineCleanups.forEach((fn) => fn());
  state.inlineCleanups = [];
  state.footerCleanups.forEach((fn) => fn());
  state.footerCleanups = [];
  mountedByBody.delete(body);
}

function openSourceDialog(
  doc: Document,
  source: TurnEvidenceSource,
  trigger: HTMLElement,
  state: MountedEvidenceState,
  ports: EvidencePresenterPorts,
): void {
  const safeUrl = safeCitationUrl(source.url);
  if (!safeUrl) return;
  state.activeDialog?.close();

  const text = (key: string, fallback: string) => ports.text?.(key, fallback) ?? fallback;
  const domain = cleanDomain(safeUrl, source.domain);
  const body = doc.createElement('div');
  body.className = 'rich-citation-preview rich-evidence-dialog-body';

  const metaRow = doc.createElement('div');
  metaRow.className = 'rich-evidence-meta';
  const badge = doc.createElement('span');
  badge.className = 'rich-evidence-monogram';
  badge.setAttribute('aria-hidden', 'true');
  badge.textContent = domainMonogram(domain, source.title);
  metaRow.append(badge);

  const metaParts: string[] = [];
  if (domain) metaParts.push(domain);
  if (source.publisher && source.publisher.toLowerCase() !== domain) metaParts.push(source.publisher);
  if (source.published) metaParts.push(source.published);
  const metaText = doc.createElement('span');
  metaText.className = 'rich-evidence-meta-text';
  metaText.textContent = metaParts.join(' · ');
  metaRow.append(metaText);
  body.append(metaRow);

  if (source.excerpt) {
    const quote = doc.createElement('blockquote');
    quote.textContent = source.excerpt;
    body.append(quote);
  } else {
    const empty = doc.createElement('p');
    empty.textContent = text('rich.citationNoExcerpt', 'No excerpt supplied.');
    body.append(empty);
  }

  const link = doc.createElement('a');
  link.href = safeUrl;
  link.target = '_blank';
  link.rel = 'noopener noreferrer';
  link.textContent = `${text('rich.citationOpen', 'Open source')} · ${safeUrl}`;
  body.append(link);

  const closeButton = createButton({ label: text('rich.citationClose', 'Close'), size: 'sm' }, doc);
  body.append(closeButton);

  const handle = createDialog({ title: source.title, body });
  const dialog = doc.adoptNode(handle.el);
  dialog.setAttribute('aria-label', source.title);
  let closed = false;
  const close = () => {
    if (closed) return;
    closed = true;
    closeButton.removeEventListener('click', close);
    dialog.removeEventListener('cancel', onCancel);
    dialog.removeEventListener('close', close);
    handle.close();
    dialog.remove();
    if (state.activeDialog?.key === source.id) state.activeDialog = null;
    trigger.setAttribute('aria-expanded', 'false');
    if (trigger.isConnected) trigger.focus();
  };
  const onCancel = (event: Event) => {
    event.preventDefault();
    close();
  };
  closeButton.addEventListener('click', close);
  dialog.addEventListener('cancel', onCancel);
  dialog.addEventListener('close', close);
  doc.body.append(dialog);
  state.activeDialog = { close, key: source.id };
  trigger.setAttribute('aria-expanded', 'true');
  try {
    void handle.open();
    closeButton.focus();
  } catch {
    close();
  }
}

function openSourcesDrawer(
  doc: Document,
  sources: readonly TurnEvidenceSource[],
  citedIds: ReadonlySet<string>,
  trigger: HTMLElement,
  state: MountedEvidenceState,
  ports: EvidencePresenterPorts,
): void {
  state.activeDrawer?.close();
  const text = (key: string, fallback: string) => ports.text?.(key, fallback) ?? fallback;

  const list = doc.createElement('div');
  list.className = 'rich-sources-drawer-list';

  // Cited sources rise to the top while preserving deterministic Turn order within each group.
  const ordered = [
    ...sources.filter((s) => citedIds.has(s.id)),
    ...sources.filter((s) => !citedIds.has(s.id)),
  ];

  for (const source of ordered) {
    const safeUrl = safeCitationUrl(source.url);
    if (!safeUrl) continue;
    const domain = cleanDomain(safeUrl, source.domain);
    const card = doc.createElement('article');
    card.className = 'rich-source-card';
    if (citedIds.has(source.id)) card.dataset.cited = 'true';

    const header = doc.createElement('div');
    header.className = 'rich-source-card-header';

    const monogram = doc.createElement('span');
    monogram.className = 'rich-evidence-monogram';
    monogram.setAttribute('aria-hidden', 'true');
    monogram.textContent = domainMonogram(domain, source.title);

    const domainEl = doc.createElement('span');
    domainEl.className = 'rich-source-card-domain';
    domainEl.textContent = domain || source.publisher || source.id;

    const idBadge = doc.createElement('span');
    idBadge.className = 'rich-source-card-id';
    idBadge.textContent = source.id;

    header.append(monogram, domainEl, idBadge);
    if (citedIds.has(source.id)) {
      const citedTag = doc.createElement('span');
      citedTag.className = 'rich-source-card-cited';
      citedTag.textContent = text('rich.evidence.cited', 'Cited');
      header.append(citedTag);
    }
    card.append(header);

    const titleLink = doc.createElement('a');
    titleLink.className = 'rich-source-card-title';
    titleLink.href = safeUrl;
    titleLink.target = '_blank';
    titleLink.rel = 'noopener noreferrer';
    titleLink.textContent = source.title;
    card.append(titleLink);

    if (source.published) {
      const pub = doc.createElement('p');
      pub.className = 'rich-source-card-meta';
      pub.textContent = source.published;
      card.append(pub);
    }
    if (source.excerpt) {
      const excerpt = doc.createElement('p');
      excerpt.className = 'rich-source-card-excerpt';
      excerpt.textContent = source.excerpt;
      card.append(excerpt);
    }
    list.append(card);
  }

  const title = `${text('rich.evidence.sources', 'Sources')} (${sources.length})`;
  const drawer = createDrawer({
    title,
    body: list,
    closeLabel: text('rich.citationClose', 'Close'),
    onClose: () => {
      state.activeDrawer = null;
      trigger.setAttribute('aria-expanded', 'false');
      if (trigger.isConnected) trigger.focus();
    },
  });
  const dialog = doc.adoptNode(drawer.el);
  doc.body.append(dialog);
  let closed = false;
  const close = () => {
    if (closed) return;
    closed = true;
    drawer.close();
    dialog.remove();
    state.activeDrawer = null;
    trigger.setAttribute('aria-expanded', 'false');
  };
  state.activeDrawer = { close };
  trigger.setAttribute('aria-expanded', 'true');
  try {
    void drawer.open();
  } catch {
    close();
  }
}

function buildMediaStripElement(
  doc: Document,
  items: readonly TurnEvidenceMedia[],
  ports: EvidencePresenterPorts,
  cleanups: Array<() => void>,
): HTMLElement {
  const text = (key: string, fallback: string) => ports.text?.(key, fallback) ?? fallback;
  const strip = doc.createElement('div');
  strip.className = 'rich-media-strip';
  strip.dataset.mediaCount = mediaCountBucket(items.length);
  strip.setAttribute('role', 'group');
  strip.setAttribute('aria-label', text('rich.evidence.mediaGallery', 'Visual media'));

  for (const item of items) {
    const figure = doc.createElement('figure');
    figure.className = 'rich-media-tile';
    figure.dataset.mediaId = item.id;

    const frame = doc.createElement('div');
    frame.className = 'rich-media-frame';
    if (item.width && item.height && item.width > 0 && item.height > 0) {
      frame.style.aspectRatio = `${item.width} / ${item.height}`;
    }

    const status = doc.createElement('span');
    status.className = 'rich-media-status';
    status.setAttribute('role', 'status');
    const message = doc.createElement('span');
    message.textContent = text('rich.loading', 'Loading image…');
    status.append(message);
    if (item.assetId && /^[A-Za-z0-9_-]+$/.test(item.assetId)) {
      const download = doc.createElement('a');
      const path = `/api/response-assets/${item.assetId}`;
      download.href = ports.resolveMediaUrl?.(path) ?? path;
      download.download = '';
      download.textContent = text('rich.download', 'Download');
      status.append(' ', download);
    }
    frame.append(status);

    const abort = new AbortController();
    let objectUrl = '';
    let imgEl: HTMLImageElement | null = null;
    let imgListenerCleanup: (() => void) | null = null;

    const clearImg = () => {
      imgListenerCleanup?.();
      imgListenerCleanup = null;
      imgEl?.remove();
      imgEl = null;
      if (objectUrl) {
        URL.revokeObjectURL(objectUrl);
        objectUrl = '';
      }
    };

    const mountImg = (src: string, isObjectUrl: boolean) => {
      if (abort.signal.aborted) {
        if (isObjectUrl) URL.revokeObjectURL(src);
        return;
      }
      const img = doc.createElement('img');
      img.className = 'rich-media-img';
      img.alt = item.alt;
      img.decoding = 'async';
      // Hidden until load: lazy images may never get a layout box to intersect.
      img.loading = 'eager';
      img.hidden = true;
      imgEl = img;
      if (isObjectUrl) objectUrl = src;

      const onLoad = () => {
        if (abort.signal.aborted || imgEl !== img) return;
        img.hidden = false;
        status.hidden = true;
        figure.dataset.loaded = 'true';
      };
      const onError = () => {
        if (abort.signal.aborted || imgEl !== img) return;
        img.hidden = true;
        status.hidden = false;
        message.textContent = text('rich.imageError', 'Image unavailable.');
      };
      const openPreview = () => {
        if (img.hidden) return;
        const previewSrc = isObjectUrl ? objectUrl : src;
        if (previewSrc) ports.previewImage?.(previewSrc);
      };
      const onKeydown = (event: KeyboardEvent) => {
        if (event.key !== 'Enter' && event.key !== ' ') return;
        event.preventDefault();
        openPreview();
      };
      if (ports.previewImage) {
        img.classList.add('rich-image-preview');
        img.tabIndex = 0;
        img.setAttribute('role', 'button');
        img.setAttribute('aria-label', `${text('markdown.previewImage', 'Enlarge image')}: ${item.alt}`);
        img.addEventListener('click', openPreview);
        img.addEventListener('keydown', onKeydown);
      }
      img.addEventListener('load', onLoad);
      img.addEventListener('error', onError);
      imgListenerCleanup = () => {
        img.removeEventListener('load', onLoad);
        img.removeEventListener('error', onError);
        img.removeEventListener('click', openPreview);
        img.removeEventListener('keydown', onKeydown);
        img.removeAttribute('src');
      };
      frame.prepend(img);
      img.src = src;
    };

    const load = async () => {
      if (item.assetId) {
        try {
          const blob = await (ports.asset?.(item.assetId, abort.signal)
            ?? request<Blob>(`/api/response-assets/${encodeURIComponent(item.assetId)}`, {
              parse: 'blob',
              signal: abort.signal,
            }));
          if (abort.signal.aborted) return;
          if (!IMAGE_MIME_TYPES.has(blob.type) || !blob.size) {
            throw new Error('Invalid image blob');
          }
          mountImg(URL.createObjectURL(blob), true);
        } catch {
          if (!abort.signal.aborted) {
            status.hidden = false;
            message.textContent = text('rich.imageError', 'Image unavailable.');
          }
        }
      } else if (item.url) {
        const resolved = (ports.resolveMediaUrl?.(item.url) ?? item.url).trim();
        const safeMedia = /^(?:https?:|blob:)/i.test(resolved)
          || /^\/(?!\/)/.test(resolved)
          || /^data:image\/(?:png|jpe?g|webp|gif|avif|bmp);base64,/i.test(resolved);
        if (safeMedia) {
          mountImg(resolved, false);
        } else {
          status.hidden = false;
          message.textContent = text('rich.imageError', 'Image unavailable.');
        }
      } else {
        message.textContent = text('rich.imageError', 'Image unavailable.');
      }
    };

    cleanups.push(() => {
      abort.abort();
      clearImg();
    });

    figure.append(frame);
    const captionText = item.caption?.trim() || item.alt;
    if (captionText) {
      const cap = doc.createElement('figcaption');
      cap.className = 'rich-media-caption';
      cap.textContent = captionText;
      figure.append(cap);
    }
    strip.append(figure);
    void load();
  }

  return strip;
}

/**
 * Enhance rendered prose DOM in `body` with streaming `[S#]` citation pills and
 * `![[M1,M2]]` inline side-by-side media strips, and mount the Turn-level
 * auto-media strip + Sources Bar on `blockNode`.
 */
export function mountTurnEvidence(
  blockNode: HTMLElement,
  body: HTMLElement,
  ledger: TurnEvidenceLedger | null,
  options: {
    scope: string;
    proseSignature: string;
    evidenceSignature: string;
    terminal: boolean;
    deliverable: boolean;
  },
  ports: EvidencePresenterPorts,
): boolean {
  const existingAutoMedia = blockNode.querySelector<HTMLElement>(':scope > .rich-evidence-media-auto');
  const existingSourcesBar = blockNode.querySelector<HTMLElement>(':scope > .rich-sources-bar');

  if (!ledger || (ledger.sources.length === 0 && ledger.media.length === 0)) {
    disposeTurnEvidence(body);
    existingAutoMedia?.remove();
    existingSourcesBar?.remove();
    return false;
  }

  const state = getOrCreateState(body, options.scope);
  const inlineIdentity = `${options.proseSignature}\u0000${options.evidenceSignature}`;

  if (state.inlineIdentity !== inlineIdentity) {
    state.inlineCleanups.forEach((fn) => fn());
    state.inlineCleanups = [];
    state.citedIds = new Set();
    state.embeddedMediaIds = new Set();
    state.mutatedProse = false;

    const sourcesById = new Map(ledger.sources.map((s) => [s.id, s]));
    const mediaById = new Map(ledger.media.map((m) => [m.id, m]));
    const doc = body.ownerDocument;
    const walker = doc.createTreeWalker(body, 4 /* NodeFilter.SHOW_TEXT */);
    const candidates: Text[] = [];
    while (walker.nextNode()) {
      const textNode = walker.currentNode as Text;
      const val = textNode.textContent ?? '';
      if ((!val.includes('[S') && !val.includes('![[')) || textNode.parentElement?.closest(SKIP_ANCESTORS)) {
        continue;
      }
      candidates.push(textNode);
    }

    for (const textNode of candidates) {
      const value = textNode.textContent ?? '';
      COMBINED_TOKEN_RE.lastIndex = 0;
      const matches = Array.from(value.matchAll(COMBINED_TOKEN_RE));
      if (matches.length === 0) continue;

      let replacedAny = false;
      const fragment = doc.createDocumentFragment();
      let cursor = 0;

      for (const match of matches) {
        const start = match.index ?? 0;
        const full = match[0];
        const mediaGroup = match[1];
        const sourceNum = match[2];

        if (mediaGroup) {
          const mediaItems = mediaGroup
            .split(',')
            .map((part) => part.trim())
            .map((id) => mediaById.get(id))
            .filter((item): item is TurnEvidenceMedia => Boolean(item));
          if (mediaItems.length > 0) {
            if (start > cursor) fragment.append(doc.createTextNode(value.slice(cursor, start)));
            mediaItems.forEach((m) => state.embeddedMediaIds.add(m.id));
            fragment.append(buildMediaStripElement(doc, mediaItems, ports, state.inlineCleanups));
            cursor = start + full.length;
            replacedAny = true;
            continue;
          }
        } else if (sourceNum) {
          const sourceId = `S${sourceNum}`;
          const source = sourcesById.get(sourceId);
          const safeUrl = source && safeCitationUrl(source.url);
          if (source && safeUrl) {
            if (start > cursor) fragment.append(doc.createTextNode(value.slice(cursor, start)));
            state.citedIds.add(sourceId);
            const domain = cleanDomain(safeUrl, source.domain);
            const button = doc.createElement('button');
            button.type = 'button';
            button.className = 'rich-evidence-pill';
            button.dataset.evidenceSource = sourceId;
            button.setAttribute('aria-haspopup', 'dialog');
            button.setAttribute('aria-expanded', 'false');
            button.setAttribute(
              'aria-label',
              `${ports.text?.('rich.citationPreview', 'Source preview') ?? 'Source preview'}: ${source.title} (${sourceId})`,
            );
            button.title = `${source.title} — ${domain || safeUrl}`;
            button.textContent = sourceIndexLabel(sourceId);
            const onClick = () => openSourceDialog(doc, source, button, state, ports);
            button.addEventListener('click', onClick);
            state.inlineCleanups.push(() => button.removeEventListener('click', onClick));
            fragment.append(button);
            cursor = start + full.length;
            replacedAny = true;
            continue;
          }
        }
      }

      if (replacedAny) {
        if (cursor < value.length) fragment.append(doc.createTextNode(value.slice(cursor)));
        // If a standalone <p> contains ONLY an inline media strip, unwrap <p> cleanly.
        const parent = textNode.parentElement;
        if (
          parent?.tagName === 'P'
          && parent.childNodes.length === 1
          && fragment.childNodes.length === 1
          && fragment.firstChild instanceof HTMLElement
          && fragment.firstChild.classList.contains('rich-media-strip')
        ) {
          parent.replaceWith(fragment);
        } else {
          textNode.replaceWith(fragment);
        }
        state.mutatedProse = true;
      }
    }

    state.inlineIdentity = inlineIdentity;
  }

  // Footer surfaces (auto unembedded media strip + Turn Sources Bar) mount on
  // the deliverable/terminal answer block so mid-turn narrations don't duplicate them.
  const showFooter = options.deliverable || options.terminal;
  const citedList = Array.from(state.citedIds).sort().join(',');
  const embeddedList = Array.from(state.embeddedMediaIds).sort().join(',');
  const footerIdentity = `${showFooter ? '1' : '0'}|${options.evidenceSignature}|${citedList}|${embeddedList}`;

  if (state.footerIdentity === footerIdentity) {
    return state.mutatedProse;
  }

  state.footerCleanups.forEach((fn) => fn());
  state.footerCleanups = [];
  existingAutoMedia?.remove();
  existingSourcesBar?.remove();

  const doc = blockNode.ownerDocument;
  const insertAnchor = body.nextSibling;

  if (showFooter) {
    const unembeddedMedia = ledger.media.filter((item) => !state.embeddedMediaIds.has(item.id));
    if (unembeddedMedia.length > 0 && !body.querySelector('img.md-image')) {
      const autoHost = doc.createElement('div');
      autoHost.className = 'rich-evidence-media-auto';
      autoHost.append(buildMediaStripElement(doc, unembeddedMedia, ports, state.footerCleanups));
      blockNode.insertBefore(autoHost, insertAnchor);
    }

    const validSources = ledger.sources.filter((s) => Boolean(safeCitationUrl(s.url)));
    if (validSources.length > 0) {
      const text = (key: string, fallback: string) => ports.text?.(key, fallback) ?? fallback;
      const sourcesWord = text('rich.evidence.sources', 'Sources');
      const openAllLabel = `${text('rich.evidence.openAll', 'Open all sources')} · ${sourcesWord} (${validSources.length})`;

      const bar = doc.createElement('div');
      bar.className = 'rich-sources-bar';

      const head = doc.createElement('div');
      head.className = 'rich-sources-head';

      const trigger = doc.createElement('button');
      trigger.type = 'button';
      trigger.className = 'rich-sources-trigger';
      trigger.setAttribute('aria-haspopup', 'dialog');
      trigger.setAttribute('aria-expanded', 'false');
      trigger.setAttribute('aria-label', openAllLabel);
      trigger.title = openAllLabel;

      const triggerIcon = doc.createElement('span');
      triggerIcon.className = 'rich-sources-trigger-icon';
      triggerIcon.setAttribute('aria-hidden', 'true');
      triggerIcon.innerHTML = iconHtml('globe', 14);

      const label = doc.createElement('span');
      label.className = 'rich-sources-label';
      label.textContent = sourcesWord;

      const count = doc.createElement('span');
      count.className = 'rich-sources-count';
      count.textContent = String(validSources.length);

      trigger.append(triggerIcon, label, count);
      head.append(trigger);

      if (state.citedIds.size > 0) {
        const citedMeta = doc.createElement('span');
        citedMeta.className = 'rich-sources-cited-count';
        citedMeta.textContent = text('rich.evidence.citedCount', '{n} cited')
          .replace('{n}', String(state.citedIds.size));
        head.append(citedMeta);
      }

      const strip = doc.createElement('div');
      strip.className = 'rich-sources-strip';
      strip.setAttribute('role', 'group');
      strip.setAttribute('aria-label', sourcesWord);
      for (const source of validSources) {
        const safeUrl = safeCitationUrl(source.url);
        if (!safeUrl) continue;
        const domain = cleanDomain(safeUrl, source.domain);
        const card = doc.createElement('button');
        card.type = 'button';
        card.className = 'rich-sources-card';
        card.dataset.evidenceSource = source.id;
        if (state.citedIds.has(source.id)) card.dataset.cited = 'true';
        card.setAttribute('aria-haspopup', 'dialog');
        card.setAttribute('aria-expanded', 'false');
        card.setAttribute('aria-label', `${text('rich.citationPreview', 'Source preview')}: ${source.title} (${source.id})`);
        card.title = `${source.title} — ${domain || safeUrl}`;

        const top = doc.createElement('span');
        top.className = 'rich-sources-card-top';

        const monogram = doc.createElement('span');
        monogram.className = 'rich-evidence-monogram';
        monogram.setAttribute('aria-hidden', 'true');
        monogram.textContent = domainMonogram(domain, source.title);

        const domainEl = doc.createElement('span');
        domainEl.className = 'rich-sources-card-domain';
        domainEl.textContent = domain || source.publisher || source.title;

        const indexEl = doc.createElement('span');
        indexEl.className = 'rich-sources-card-index';
        indexEl.setAttribute('aria-hidden', 'true');
        indexEl.textContent = sourceIndexLabel(source.id);

        top.append(monogram, domainEl, indexEl);

        const titleEl = doc.createElement('span');
        titleEl.className = 'rich-sources-card-title';
        titleEl.textContent = source.title;

        card.append(top, titleEl);
        const onOpenCard = () => openSourceDialog(doc, source, card, state, ports);
        card.addEventListener('click', onOpenCard);
        state.footerCleanups.push(() => card.removeEventListener('click', onOpenCard));
        strip.append(card);
      }

      const onOpenDrawer = () => openSourcesDrawer(doc, validSources, state.citedIds, trigger, state, ports);
      trigger.addEventListener('click', onOpenDrawer);
      state.footerCleanups.push(() => trigger.removeEventListener('click', onOpenDrawer));
      bar.append(head, strip);
      blockNode.insertBefore(bar, insertAnchor);
    }
  }

  state.footerIdentity = footerIdentity;
  return state.mutatedProse;
}

registerEvidencePresenterHooks({
  dispose: disposeTurnEvidence,
  hasMutatedProse: hasMutatedProseEvidence,
  isInlineCurrent: isInlineEvidenceCurrent,
});
