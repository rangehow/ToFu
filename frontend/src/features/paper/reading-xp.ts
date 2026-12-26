import { featureRegistry } from '../../feature-registry';
import type { I18nKey } from '../../i18n';
import { html, nothing, safeLitRender, unsafeHTML, type TemplateResult } from './lit-render';
type JsonObject = Record<string, unknown>;

interface XPView extends JsonObject {
  kind?: string;
  containerId?: string;
  langKey?: () => string;
  meta?: unknown;
}

interface PaperReference {
  arxiv_id?: string;
  abs_url?: string;
  title?: string;
}

interface ConnectionItem {
  text?: string;
  paper?: PaperReference | null;
  anchor_idx?: number | null;
}

interface ProvocationItem {
  text?: string;
  anchor_idx?: number | null;
}

interface OpenProblemItem {
  text?: string;
  grounded_by?: PaperReference | null;
}

interface InsightItems {
  thesis?: string;
  opinion?: string;
  connections?: ConnectionItem[];
  provocations?: Array<ProvocationItem | string>;
  open_problems?: OpenProblemItem[];
}

interface CheckpointItem {
  anchor_idx?: number;
  question?: string;
  answer?: string;
}

interface InsightPayload {
  items?: InsightItems;
  markdown?: string;
}

interface CheckpointPayload {
  items?: CheckpointItem[];
}

interface SessionStats {
  minutes?: number;
  words?: number;
}

type PaperXPWindow = Window & {
  _activePaperId?: string;
  _getPaperSelectionRevision?: () => number;
  _paperHash?: string;
  _i18nLang?: string;
  t?: (key: string, params?: Readonly<Record<string, unknown>>) => string;
  renderMarkdown?: (markdown: string) => string;
  showToast?: (message: string) => void;
  debugLog?: (message: string, level?: string) => void;
  _paperAskQuestion?: (text: string) => void;
  _startResearchJob?: (text: string) => void;
  _paperDeepenAfterRender?: (
    article: Element,
    container: Element | null,
    view: XPView,
  ) => void;
  _paperNotesAfterRender?: (
    article: Element,
    container: Element | null,
    view: XPView,
  ) => void;
  _paperXpClickWired?: boolean;
  _paperXpSessionSummary?: typeof paperXpSessionSummary;
  _paperXpGet?: typeof paperXpGet;
  _paperXpSet?: typeof paperXpSet;
  _paperXpAfterRender?: typeof paperXpAfterRender;
  _paperXpHandleInsightEvent?: typeof paperXpHandleInsightEvent;
  _paperXpDistribute?: typeof paperXpDistribute;
  _paperXpDistributeCheckpoints?: typeof paperXpDistributeCheckpoints;
  _paperXpHandleCheckpointsEvent?: typeof paperXpHandleCheckpointsEvent;
  _destroyPaperXP?: typeof destroyPaperXP;
};

function globals(): PaperXPWindow {
  return featureRegistry as unknown as PaperXPWindow;
}

function translate(
  key: I18nKey,
  fallback: string = key,
  params?: Readonly<Record<string, unknown>>,
): string {
  const helper = globals().t;
  if (typeof helper === 'function') return helper(key, params);
  return params
    ? fallback.replace(/\{([A-Za-z0-9_]+)\}/g, (token, name: string) => (
      name in params ? String(params[name]) : token))
    : fallback;
}

const store: Record<string, JsonObject | undefined> = Object.create(null) as Record<
  string,
  JsonObject
>;

let storeSource = '';
const viewSources = new WeakMap<XPView, { source: string; names: Set<string> }>();
function xpKey(view: XPView | null | undefined): string {
  try {
    const state = globals();
    const source = JSON.stringify([state._activePaperId || '', state._paperHash || '', state._getPaperSelectionRevision?.()]);
    if (storeSource !== source) { for (const key of Object.keys(store)) delete store[key]; storeSource = source; }
    const lang = typeof view?.langKey === 'function' ? view.langKey() : '';
    return `${state._activePaperId || ''}::${view?.kind || ''}::${lang}`;
  } catch {
    return '';
  }
}

export function paperXpGet<T = unknown>(
  view: XPView | null | undefined,
  name: string,
): T | undefined {
  const saved = store[xpKey(view)];
  if (saved && saved[name] !== undefined) return saved[name] as T;
  if (view && viewSources.has(view) && viewSources.get(view)?.source !== storeSource) return undefined;
  return view?.[name] as T | undefined;
}

export function paperXpSet(
  view: XPView | null | undefined,
  name: string,
  value: unknown,
): void {
  const key = xpKey(view);
  if (key) {
    const saved = store[key] ??= {};
    saved[name] = value;
  }
  if (view) {
    let binding = viewSources.get(view);
    if (binding && binding.source !== storeSource) { for (const field of binding.names) delete view[field]; binding = undefined; }
    binding ??= { source: storeSource, names: new Set<string>() };
    binding.names.add(name); viewSources.set(view, binding); view[name] = value;
  }
}

function refLinkTemplate(reference: PaperReference | null | undefined): TemplateResult | typeof nothing {
  if (!reference?.arxiv_id) return nothing;
  const rawUrl = reference.abs_url || `https://arxiv.org/abs/${reference.arxiv_id}`;
  const url = /^https?:\/\//i.test(rawUrl) ? rawUrl : `https://arxiv.org/abs/${reference.arxiv_id}`;
  const title = reference.title || reference.arxiv_id;
  return html` (<a href=${url} target="_blank" rel="noopener">${title}</a>)`;
}

function renderCardElement(
  doc: Document,
  className: string,
  icon: string,
  title: string,
  body: TemplateResult,
): HTMLElement {
  const cardEl = doc.createElement('div');
  cardEl.className = `paper-xp-card ${className}`;
  cardEl.setAttribute('role', 'note');
  safeLitRender(
    html`<div class="paper-xp-card-head">
        ${icon}<span class="paper-xp-card-title">${title}</span>
      </div>
      <div class="paper-xp-card-body">${body}</div>`,
    cardEl,
  );
  return cardEl;
}

function connectionCardElement(doc: Document, item: ConnectionItem): HTMLElement {
  return renderCardElement(
    doc,
    'xp-conn',
    '🔗',
    translate('paper.xpConnTitle', 'Connections to your reading'),
    html`<div class="paper-xp-conn">${item.text || ''}${refLinkTemplate(item.paper)}</div>`,
  );
}

function actionButtonTemplate(
  kind: 'debate' | 'ideate',
  text: string,
  key: I18nKey,
  fallback: string,
): TemplateResult {
  return html`<button
    type="button"
    class=${`paper-xp-act xp-act-${kind}`}
    data-text=${text}
  >${translate(key, fallback)}</button>`;
}

function provocationCardElement(doc: Document, item: ProvocationItem | string): HTMLElement {
  const text = typeof item === 'string' ? item : item.text || '';
  return renderCardElement(
    doc,
    'xp-prov',
    '💭',
    translate('paper.xpProvTitle', 'Pause and think'),
    html`<div class="paper-xp-prov">${text}</div>
      <div class="paper-xp-actions">
        ${actionButtonTemplate('debate', text, 'paper.xpDebate', 'Debate this')}
      </div>`,
  );
}

function openProblemCardElement(doc: Document, item: OpenProblemItem): HTMLElement {
  const text = item.text || '';
  return renderCardElement(
    doc,
    'xp-open',
    '🧭',
    translate('paper.xpOpenTitle', 'Worth your Monday'),
    html`<div class="paper-xp-open">${text}${refLinkTemplate(item.grounded_by)}</div>
      <div class="paper-xp-actions">
        ${actionButtonTemplate('ideate', text, 'paper.xpIdeate', 'Turn into a proposal')}
      </div>`,
  );
}

function clearInsightNodes(article: Element): void {
  article.querySelectorAll(
    '.paper-xp-card, .paper-xp-section, .paper-xp-recap',
  ).forEach((node) => node.remove());
}

/** Distribute grounded insight cards around their resolved report headings. */
export function paperXpDistribute(article: Element, view: XPView): void {
  const payload = paperXpGet<InsightPayload>(view, '_xpInsight');
  const items = payload?.items;
  clearInsightNodes(article);
  if (!items) return;
  const doc = article.ownerDocument;
  const headings = article.querySelectorAll<HTMLElement>('h2, h3');
  const connections = Array.isArray(items.connections) ? items.connections : [];
  const endConnections: ConnectionItem[] = [];
  connections.forEach((item) => {
    if (!item?.text?.trim()) return;
    const index = typeof item.anchor_idx === 'number' ? item.anchor_idx : null;
    if (index != null && headings[index]) {
      headings[index].insertAdjacentElement('afterend', connectionCardElement(doc, item));
    } else {
      endConnections.push(item);
    }
  });

  const provocations = Array.isArray(items.provocations) ? items.provocations : [];
  const endProvocations: string[] = [];
  provocations.forEach((item) => {
    const text = typeof item === 'string' ? item : item?.text || '';
    if (!text.trim()) return;
    const index = typeof item === 'object' && typeof item.anchor_idx === 'number'
      ? item.anchor_idx : null;
    if (index != null && headings[index]) {
      headings[index].insertAdjacentElement('afterend', provocationCardElement(doc, item));
    } else {
      endProvocations.push(text);
    }
  });

  const labels = {
    section: translate('paper.xpSectionTitle', '## 💡 Insight & Ideas'),
    thesis: translate('paper.xpThesisTitle', 'The Bet'),
    connections: translate('paper.xpConnTitle', 'Connections to your reading'),
    opinion: translate('paper.xpOpinionTitle', 'A Take'),
    open: translate('paper.xpOpenTitle', 'Worth your Monday'),
    provocations: translate('paper.xpProvocationsHeading', 'Provocations'),
    takeawayPrefix: translate('paper.xpKeyTakeawayPrefix', '> Key takeaway: '),
    recapBet: translate('paper.xpRecapBetLabel', 'The bet'),
  };
  const thesis = (items.thesis || '').trim();
  const opinion = (items.opinion || '').trim();
  const openProblems = (Array.isArray(items.open_problems)
    ? items.open_problems : []).filter((item) => Boolean(item?.text?.trim()));
  const markdown: string[] = [];
  const hasEnd = Boolean(
    thesis || opinion || endConnections.length
    || openProblems.length || endProvocations.length,
  );
  if (hasEnd) {
    markdown.push(labels.section, '');
    if (thesis) {
      markdown.push(
        `### ${labels.thesis}`, '',
        `${labels.takeawayPrefix}${thesis}`, '',
      );
    }
    if (endConnections.length) {
      markdown.push(`### ${labels.connections}`, '');
      endConnections.forEach((item) => {
        const reference = item.paper;
        let safeAbsUrl = '';
        if (reference?.abs_url) {
          try {
            const parsed = new URL(reference.abs_url);
            if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
              safeAbsUrl = parsed.href;
            }
          } catch { /* fallback to canonical arXiv URL */ }
        }
        const suffix = reference?.arxiv_id
          ? ` ([${reference.title || reference.arxiv_id}](`
            + `${safeAbsUrl || `https://arxiv.org/abs/${encodeURIComponent(reference.arxiv_id)}`}))`
          : '';
        markdown.push(`- ${(item.text || '').trim()}${suffix}`);
      });
      markdown.push('');
    }
    if (opinion) markdown.push(`### ${labels.opinion}`, '', opinion, '');
    const section = doc.createElement('div');
    section.className = 'paper-xp-section';
    const render = globals().renderMarkdown;
    const mdSource = markdown.join('\n');
    safeLitRender(
      html`${typeof render === 'function' ? unsafeHTML(render(mdSource)) : mdSource}`,
      section,
    );
    if (openProblems.length) {
      const title = doc.createElement('h3');
      title.textContent = labels.open;
      section.appendChild(title);
      openProblems.forEach((item) => {
        section.appendChild(openProblemCardElement(doc, item));
      });
    }
    if (endProvocations.length) {
      const title = doc.createElement('h3');
      title.textContent = labels.provocations;
      section.appendChild(title);
      endProvocations.forEach((item) => {
        section.appendChild(provocationCardElement(doc, item));
      });
    }
    article.appendChild(section);
  }

  if (thesis || connections.length || openProblems.length) {
    const recap = doc.createElement('div');
    recap.className = 'paper-xp-recap';
    recap.setAttribute('role', 'note');
    safeLitRender(
      html`<div class="paper-xp-recap-head">
          📦 ${translate('paper.xpRecapTitle', 'What you are taking away')}
        </div>
        ${thesis
          ? html`<div class="paper-xp-recap-row"><b>${labels.recapBet}:</b> ${thesis}</div>`
          : nothing}
        ${connections.slice(0, 2).map((item) => html`<div class="paper-xp-recap-row">🔗 ${item.text || ''}</div>`)}
        ${openProblems.length
          ? html`<div class="paper-xp-recap-row">🧭 ${openProblems[0].text || ''}</div>`
          : nothing}`,
      recap,
    );
    article.appendChild(recap);
  }
}

function checkpointCardElement(doc: Document, item: CheckpointItem): HTMLElement {
  const title = translate('paper.xpCheckpointTitle', 'Checkpoint');
  const hint = translate('paper.xpFlipHint', 'tap to reveal the answer');
  const flip = doc.createElement('div');
  flip.className = 'paper-xp-flip';
  flip.setAttribute('role', 'button');
  flip.setAttribute('tabindex', '0');
  flip.setAttribute('aria-label', item.question || '');
  safeLitRender(
    html`<div class="paper-xp-flip-face paper-xp-flip-front">
        <div class="paper-xp-card-head">
          🧠<span class="paper-xp-card-title">${title}</span>
          <span class="paper-xp-flip-hint">${hint}</span>
        </div>
        <div class="paper-xp-flip-q">${item.question || ''}</div>
      </div>
      <div class="paper-xp-flip-face paper-xp-flip-back">
        <div class="paper-xp-card-head">
          ✅<span class="paper-xp-card-title">${title}</span>
        </div>
        <div class="paper-xp-flip-a">${item.answer || ''}</div>
      </div>`,
    flip,
  );
  return flip;
}

/** Insert checkpoint cards immediately before the next section heading. */
export function paperXpDistributeCheckpoints(article: Element, view: XPView): void {
  const payload = paperXpGet<CheckpointPayload>(view, '_xpCheckpoints');
  article.querySelectorAll('.paper-xp-flip').forEach((node) => node.remove());
  if (!Array.isArray(payload?.items) || !payload.items.length) return;
  const doc = article.ownerDocument;
  const headings = article.querySelectorAll<HTMLElement>('h2, h3');
  payload.items.forEach((item) => {
    const index = item?.anchor_idx;
    if (typeof index !== 'number' || !headings[index]) return;
    let boundary = headings[index].nextElementSibling;
    while (boundary && !/^H[23]$/.test(boundary.tagName || '')) {
      boundary = boundary.nextElementSibling;
    }
    const cardEl = checkpointCardElement(doc, item);
    if (boundary) boundary.insertAdjacentElement('beforebegin', cardEl);
    else article.appendChild(cardEl);
  });
}

export function paperXpHandleCheckpointsEvent(
  stream: JsonObject,
  event: JsonObject,
  view: XPView,
): boolean {
  if (event.type !== 'checkpoints' || !Array.isArray(event.items)) return false;
  if (stream._checkpointsApplied) return true;
  stream._checkpointsApplied = true;
  const payload: CheckpointPayload = { items: event.items as CheckpointItem[] };
  stream._xpCheckpoints = payload;
  paperXpSet(view, '_xpCheckpoints', payload);
  try {
    const article = document.getElementById(view.containerId || '')
      ?.querySelector('.paper-report-article');
    if (article) paperXpDistributeCheckpoints(article, view);
  } catch (error: unknown) {
    console.warn('[Paper:XP] live checkpoint distribute failed (non-fatal):', error);
  }
  return true;
}

export function paperXpAfterRender(
  article: Element,
  container: Element | null,
  view: XPView,
): void {
  try {
    if (paperXpGet(view, '_xpInsight')) paperXpDistribute(article, view);
    if (paperXpGet(view, '_xpCheckpoints')) {
      paperXpDistributeCheckpoints(article, view);
    }
    globals()._paperDeepenAfterRender?.(article, container, view);
    globals()._paperNotesAfterRender?.(article, container, view);
  } catch (error: unknown) {
    console.warn('[Paper:XP] after-render distribute failed (non-fatal):', error);
  }
}

export function paperXpHandleInsightEvent(
  stream: JsonObject,
  event: JsonObject,
  view: XPView,
): boolean {
  if (!event.items || typeof event.items !== 'object') return false;
  stream._insightRunning = false;
  if (stream._insightApplied) return true;
  stream._insightApplied = true;
  const markdown = typeof event.insight === 'string' ? event.insight : '';
  stream.insightText = markdown;
  const payload: InsightPayload = {
    items: event.items as InsightItems,
    markdown,
  };
  stream._xpInsight = payload;
  paperXpSet(view, '_xpInsight', payload);
  try {
    const article = document.getElementById(view.containerId || '')
      ?.querySelector('.paper-report-article');
    if (article) paperXpDistribute(article, view);
  } catch (error: unknown) {
    console.warn('[Paper:XP] live distribute failed (non-fatal):', error);
  }
  return true;
}

export function paperXpSessionSummary(
  stats: SessionStats | null | undefined,
  view: XPView,
): void {
  if (!stats?.minutes) return;
  const minutes = Math.max(1, Math.round(stats.minutes));
  const words = Math.max(0, Math.round(stats.words || 0));
  const notes = paperXpGet<unknown[]>(view, '_paperNotes');
  const noteCount = Array.isArray(notes) ? notes.length : 0;
  const message = translate('paper.xpReadingStats', '~{minutes} min read · ~{words} words covered',
    { minutes, words })
    + (noteCount ? translate('paper.xpReadingNotes', ' · {n} notes', { n: noteCount }) : '');
  const state = globals();
  if (typeof state.showToast === 'function') state.showToast(message);
  else state.debugLog?.(message, 'info');
}

const clickHandler = (event: Event): void => {
  const target = event.target as (Element & { closest?: Element['closest'] }) | null;
  const button = typeof target?.closest === 'function'
    ? target.closest<HTMLElement>('.paper-xp-act') : null;
  const flip = typeof target?.closest === 'function'
    ? target.closest<HTMLElement>('.paper-xp-flip') : null;
  if (button) {
    const text = button.getAttribute('data-text') || '';
    if (button.classList.contains('xp-act-debate')) {
      globals()._paperAskQuestion?.(text);
    } else if (button.classList.contains('xp-act-ideate')) {
      globals()._startResearchJob?.(text);
    }
    return;
  }
  flip?.classList.toggle('is-flipped');
};

export function destroyPaperXP(): void {
  for (const key of Object.keys(store)) delete store[key];
  storeSource = '';
  document.removeEventListener('click', clickHandler);
  globals()._paperXpClickWired = false;
}

export function installPaperXPGlobals(): void {
  const target = globals();
  target._paperXpSessionSummary = paperXpSessionSummary;
  target._paperXpGet = paperXpGet;
  target._paperXpSet = paperXpSet;
  target._paperXpAfterRender = paperXpAfterRender;
  target._paperXpHandleInsightEvent = paperXpHandleInsightEvent;
  target._paperXpDistribute = paperXpDistribute;
  target._paperXpDistributeCheckpoints = paperXpDistributeCheckpoints;
  target._paperXpHandleCheckpointsEvent = paperXpHandleCheckpointsEvent;
  target._destroyPaperXP = destroyPaperXP;
  if (!target._paperXpClickWired) {
    target._paperXpClickWired = true;
    document.addEventListener('click', clickHandler);
  }
}

installPaperXPGlobals();
