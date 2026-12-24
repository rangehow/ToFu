/** Shared action summary decoration for native intent headers;
 * evidence, disclosures, actions and reconciliation remain with their owners.
 * Used by Surface/default and classic rich rendering (including lazy hydration).
 */
import type { ConversationBlockViewModel } from '../presentation/conversation-view-model';
import { parseToolRowIntent } from '../presentation/tool-row-presentation';
import { toolCategoryOf, toolFilterBucketOf, toolSummaryIdentity } from '../presentation/tool-summary-identity';
import { setStableData } from './renderers/stable-dom';

const INTENT_SELECTOR = '.ptool-text, .ptool-cmd-desc-inline, .conversation-tool-card__title, '
  + '.ptc-title, .hg-title, .sw-header-title';

const COMPOUND_INTENT_CHILD = '.ptool-coord-title, .ptool-repo-map-params, .ptool-artifact-header, a[href]';

const decoratedSummaryByNode = new WeakMap<
  HTMLElement,
  {
    block: WeakRef<ConversationBlockViewModel>;
    header: WeakRef<HTMLElement>;
    intent: WeakRef<HTMLElement> | null;
    intentFirstChild: WeakRef<ChildNode> | null;
    firstChild: WeakRef<ChildNode> | null;
    childCount: number;
  }
>();

function extractPlainIntentText(label: HTMLElement): { raw: string; errorReason: HTMLElement | null } | null {
  if (label.querySelector(COMPOUND_INTENT_CHILD)) return null;
  let errorReason: HTMLElement | null = null;
  let raw = '';
  for (const child of Array.from(label.childNodes)) {
    if (child.nodeType === 3) {
      raw += child.textContent ?? '';
    } else if (child.nodeType === 1) {
      const el = child as HTMLElement;
      if (el.tagName === 'BR') {
        raw += '\n';
      } else if (el.classList.contains('ptool-error-reason') && !errorReason) {
        errorReason = el;
      } else if (el.classList.contains('ptool-row-verb')
        || el.classList.contains('ptool-row-target')
        || el.classList.contains('ptool-row-path')
        || el.classList.contains('ptool-row-range')
        || el.classList.contains('ptool-row-scope')) {
        // Already formatted on a retained label node.
        return null;
      } else {
        return null;
      }
    }
  }
  return { raw, errorReason };
}

function formatIntentLabel(label: HTMLElement, toolName: string): void {
  const extracted = extractPlainIntentText(label);
  if (!extracted || !extracted.raw.trim()) return;
  const isCommand = label.classList.contains('ptool-cmd-desc-command');
  const parts = parseToolRowIntent(extracted.raw, { command: isCommand, toolName });
  if (!parts) return;
  const doc = label.ownerDocument;
  const fragment = doc.createDocumentFragment();

  if (parts.verb) {
    const verb = doc.createElement('span');
    verb.className = parts.isCommand ? 'ptool-row-verb ptool-row-verb--command' : 'ptool-row-verb';
    verb.textContent = parts.verb;
    fragment.append(verb);
  }
  if (parts.separator) fragment.append(parts.separator);
  if (parts.pathFile !== undefined) {
    const pathWrap = doc.createElement('span');
    pathWrap.className = 'ptool-row-path';
    if (parts.pathDir) {
      const dir = doc.createElement('span');
      dir.className = 'ptool-row-dir';
      dir.textContent = parts.pathDir;
      pathWrap.append(dir);
    }
    const file = doc.createElement('span');
    file.className = 'ptool-row-file';
    file.textContent = parts.pathFile;
    pathWrap.append(file);
    fragment.append(pathWrap);
  } else if (parts.target) {
    const target = doc.createElement('span');
    target.className = parts.targetKind === 'code'
      ? 'ptool-row-target ptool-row-target--code'
      : 'ptool-row-target';
    target.textContent = parts.target;
    fragment.append(target);
  }
  if (parts.range) {
    const range = doc.createElement('span');
    range.className = 'ptool-row-range';
    range.textContent = parts.range;
    fragment.append(' ', range);
  }
  if (parts.scope) {
    const scope = doc.createElement('span');
    scope.className = 'ptool-row-scope';
    scope.textContent = parts.scope;
    fragment.append(scope);
  }
  if (extracted.errorReason) {
    fragment.append(extracted.errorReason);
  }
  label.replaceChildren(fragment);
}

/** Normalize native outer summaries without duplicating their tool identity. */
export function decorateToolSummary(node: HTMLElement, block: ConversationBlockViewModel): void {
  const prev = decoratedSummaryByNode.get(node);
  const prevHeader = prev?.header.deref();
  const prevIntent = prev?.intent ? prev.intent.deref() : null;
  const intentIntact = prev?.intent === null
    || (Boolean(prevIntent && prevHeader?.contains(prevIntent))
      && (prev?.intentFirstChild ? prev.intentFirstChild.deref() : null) === prevIntent?.firstChild);
  if (prev && prev.block.deref() === block
      && prevHeader && node.contains(prevHeader)
      && prevHeader.dataset.actionSummary === 'true'
      && intentIntact
      && (prev.firstChild ? prev.firstChild.deref() : null) === node.firstChild
      && prev.childCount === node.childNodes.length) {
    return;
  }
  const identity = toolSummaryIdentity(block);
  if (!identity.name) return;
  let header = node.querySelector<HTMLElement>(
    '.ptool-cmd-header, .ptool-result-header, .ptool-results-header, .ptool-line, '
    + '.ptc-head, .conversation-tool-card__summary, .sw-header, .hg-header, .ptool-todo-header, '
    + '.timer-watcher-header, .conversation-tool-summary');
  if (!header && node.hasChildNodes()) {
    // Structured/custom bodies without an action heading use this same outer
    // grammar. Never wrap/reparent their form, media or interactive evidence.
    header = node.ownerDocument.createElement('div');
    header.className = 'conversation-tool-summary';
    header.dataset.toolSummaryGenerated = 'true';
    const title = node.ownerDocument.createElement('span'); title.className = 'ptool-text';
    header.append(title); node.prepend(header);
  }
  if (!header) return;

  // Stamp semantic category & filter bucket on the block for icon tinting and
  // one-click header filtering (zero reparenting).
  setStableData(node, 'toolCategory', toolCategoryOf(identity.name));
  setStableData(node, 'toolBucket', toolFilterBucketOf(identity.name));

  // A renderer-authored summary row (a question's title) keeps its own text.
  if (header.dataset.toolSummaryGenerated === 'true') {
    const title = header.querySelector('.ptool-text')!;
    if (title.textContent !== identity.intent) title.textContent = identity.intent;
  }
  setStableData(header, 'actionSummary', 'true');

  // Exact identity stays available on demand without another header line.
  // A title the native renderer set is authoritative.
  const value = identity.name + (identity.target ? `  ${identity.target}` : '');
  const intent = header.querySelector<HTMLElement>(INTENT_SELECTOR);
  if (intent && (!intent.title || intent.dataset.intentTitle === 'true')) {
    const full = [intent.textContent?.trim() ?? '', value].filter(Boolean).join('\n');
    if (intent.title !== full) intent.title = full;
    setStableData(intent, 'intentTitle', 'true');
  }
  if (intent && (intent.classList.contains('ptool-text') || intent.classList.contains('ptool-cmd-desc-inline'))) {
    formatIntentLabel(intent, identity.name);
  }

  // Routine terminal labels repeat the return itself. Preserve all meaningful
  // counts, exit codes, partial effects, warnings and unknown/custom badges.
  for (const badge of header.querySelectorAll<HTMLElement>(
    '.ptool-badge, .conversation-tool-card__chip, .conversation-tool-card__badge')) {
    const routine = /^(?:done|completed|success|ok|完成|已完成|成功)(?:\s*·\s*\d+(?:\.\d+)?s)?$/i
      .test(badge.textContent?.trim() ?? '');
    if (badge.hidden !== routine) badge.hidden = routine;
  }
  decoratedSummaryByNode.set(node, {
    block: new WeakRef(block),
    header: new WeakRef(header),
    intent: intent ? new WeakRef(intent) : null,
    intentFirstChild: intent?.firstChild ? new WeakRef(intent.firstChild) : null,
    firstChild: node.firstChild ? new WeakRef(node.firstChild) : null,
    childCount: node.childNodes.length,
  });
}
