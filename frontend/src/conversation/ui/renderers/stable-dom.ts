/**
 * Retained HTML and detail disclosure primitives. Rich markup passes through
 * the existing reconciliation owner; no content policy.
 * Entry points: directClassChild, setStableData, setStableAttribute, setStableText, setStableHidden,
 * setManagedHtml, setStreamingMarkdownHtml, setCompletedMarkdownHtml,
 * setManagedRichHtml, resetManagedHtml, preserveDetailsOpen, endAnchoredScroller.
 * Dependencies: rich-card-reconciliation.
 */
import { reconcileRichCardHtml } from '../rich-card-reconciliation';

interface TableRowOffsetInfo {
  tbodyOpenEnd: number;
  wrapped: boolean;
  rowEnds: number[];
}

type ManagedHtmlElement = HTMLElement & {
  _tofuRenderedHtml?: string;
  _tofuTailOffset?: number;
  _tofuTailElement?: Element;
  _tofuListLiEnds?: number[];
  _tofuTableRowInfo?: TableRowOffsetInfo;
  _tofuPreCodeCloseOffset?: number;
};

const liOuterHtmlCache = new WeakMap<Element, string>();
const tableNodeOuterHtmlCache = new WeakMap<Element, string>();
/** Pre-enrichment HTML snapshot per mounted top-level block child, owned solely
 * by stable-dom so post-paint enrichments (expanded code blocks, async hljs,
 * KaTeX, inline citations) never break prefix matching and wipe siblings. */
const childSourceHtml = new WeakMap<Element, string>();

function recordAllChildrenSourceHtml(node: HTMLElement): void {
  for (let child = node.firstElementChild; child; child = child.nextElementSibling) {
    childSourceHtml.set(child, child.outerHTML);
  }
}

function recordFragmentChildrenSourceHtml(fragment: DocumentFragment): void {
  for (let child = fragment.firstElementChild; child; child = child.nextElementSibling) {
    childSourceHtml.set(child, child.outerHTML);
  }
}

function clearStreamingOffsets(node: ManagedHtmlElement): void {
  delete node._tofuTailOffset;
  delete node._tofuTailElement;
  delete node._tofuListLiEnds;
  delete node._tofuTableRowInfo;
  delete node._tofuPreCodeCloseOffset;
}

/** Fast check that `a` and `b` are identical across `[0, end)`.
 * In V8 `a.slice(0, end)` is a zero-copy SlicedString and `startsWith` runs SIMD memcmp. */
function samePrefixSlice(a: string, b: string, end: number): boolean {
  if (end === 0) return true;
  if (a.length < end || b.length < end) return false;
  return b.startsWith(a.slice(0, end));
}

function cachedLiOuterHtml(li: Element): string {
  let html = liOuterHtmlCache.get(li);
  if (html === undefined) {
    html = li.outerHTML;
    liOuterHtmlCache.set(li, html);
  }
  return html;
}

function cachedTableNodeOuterHtml(node: Element): string {
  let html = tableNodeOuterHtmlCache.get(node);
  if (html === undefined) {
    html = node.outerHTML;
    tableNodeOuterHtmlCache.set(node, html);
  }
  return html;
}

function isStreamingTable(el: Element): boolean {
  return el.tagName === 'TABLE' || (el.tagName === 'DIV' && el.classList.contains('md-table-wrapper'));
}

/** The row patcher owns one body with an optional leading head. Other table
 * sections require the complete parsed replacement, even on the suffix path. */
function hasSimpleTableSections(table: Element): boolean {
  const first = table.firstElementChild;
  const body = first?.tagName === 'THEAD' ? first.nextElementSibling : first;
  return !body || (body.tagName === 'TBODY' && !body.nextElementSibling);
}

function unwrapStreamingTable(el: Element): {
  table: Element;
  wrapper: HTMLElement | null;
  header: HTMLElement | null;
} | null {
  if (el.tagName === 'DIV' && el.classList.contains('md-table-wrapper')) {
    const header = directClassChild<HTMLElement>(el as HTMLElement, 'table-header');
    const table = directTagChild(el, 'TABLE');
    if (!table || !hasSimpleTableSections(table) || el.children.length !== (header ? 2 : 1)) return null;
    for (let child = el.firstChild; child; child = child.nextSibling) {
      if (child.nodeType === 3 && child.textContent?.trim()) return null;
    }
    return { table, wrapper: el as HTMLElement, header };
  }
  if (el.tagName === 'TABLE' && hasSimpleTableSections(el)) {
    return { table: el, wrapper: null, header: null };
  }
  return null;
}

function isPureTagContainer(parent: Element, tagName: string): boolean {
  for (let child = parent.firstChild; child; child = child.nextSibling) {
    if (child.nodeType === 1) {
      if ((child as Element).tagName !== tagName) return false;
    } else if (child.nodeType !== 3 || child.textContent?.trim()) {
      return false;
    }
  }
  return true;
}

function isPureCellContainer(row: Element): boolean {
  for (let child = row.firstChild; child; child = child.nextSibling) {
    if (child.nodeType === 1) {
      const tag = (child as Element).tagName;
      if (tag !== 'TD' && tag !== 'TH') return false;
    } else if (child.nodeType !== 3 || child.textContent?.trim()) {
      return false;
    }
  }
  return true;
}

function recordTableRowInfo(
  tail: Element,
  html: string,
  boundary: number,
  existing?: TableRowOffsetInfo,
  startIndex = 0,
): TableRowOffsetInfo | undefined {
  const unwrapped = unwrapStreamingTable(tail);
  if (!unwrapped) return undefined;
  const tbody = directTagChild(unwrapped.table, 'TBODY');
  if (!tbody || !isPureTagContainer(tbody, 'TR') || tbody.children.length === 0) return undefined;
  let tbodyOpenEnd: number;
  if (existing && startIndex > 0) {
    tbodyOpenEnd = existing.tbodyOpenEnd;
  } else {
    const tbodyStart = html.indexOf('<tbody', boundary);
    if (tbodyStart < 0) return undefined;
    tbodyOpenEnd = html.indexOf('>', tbodyStart);
    if (tbodyOpenEnd < 0) return undefined;
  }
  let cursor = startIndex > 0 && existing && existing.rowEnds.length >= startIndex
    ? existing.rowEnds[startIndex - 1]
    : tbodyOpenEnd + 1;
  const rowEnds = startIndex > 0 && existing
    ? existing.rowEnds.slice(0, startIndex)
    : [];
  const rows = tbody.children;
  for (let i = startIndex; i < rows.length; i += 1) {
    const tr = rows[i];
    const serialized = cachedTableNodeOuterHtml(tr);
    const pos = html.indexOf(serialized, cursor);
    if (pos < 0 || html.slice(cursor, pos).trim()) return undefined;
    cursor = pos + serialized.length;
    rowEnds.push(cursor);
  }
  return { tbodyOpenEnd, wrapped: Boolean(unwrapped.wrapper), rowEnds };
}

function preCloseTagOffset(tail: Element, html: string, boundary: number): number | undefined {
  if (tail.tagName !== 'PRE') return undefined;
  const code = directTagChild(tail, 'CODE');
  if (!code || !isPlainTextElement(code)) return undefined;
  for (const suffix of ['\n</code></pre>\n', '</code></pre>\n', '\n</code></pre>', '</code></pre>']) {
    if (html.endsWith(suffix)) {
      const off = html.length - suffix.length;
      if (off > boundary) return off;
    }
  }
  return undefined;
}

function decodeSimpleHtmlEntities(raw: string): string | null {
  if (!raw.includes('&')) return raw;
  let valid = true;
  const decoded = raw.replace(/&([^;\s]+);/g, (_m, entity: string) => {
    if (entity === 'amp') return '&';
    if (entity === 'lt') return '<';
    if (entity === 'gt') return '>';
    if (entity === 'quot') return '"';
    if (entity === '#39') return "'";
    valid = false;
    return '';
  });
  if (!valid) return null;
  // Reject bare/unterminated ampersands that could indicate a split entity.
  if (raw.replace(/&(?:amp|lt|gt|quot|#39);/g, '').includes('&')) return null;
  return decoded;
}

function recordListLiEnds(
  list: Element,
  html: string,
  boundary: number,
  existingEnds?: number[],
  startIndex = 0,
): number[] | undefined {
  if (!isPureListContainer(list)) return undefined;
  const openTagEnd = html.indexOf('>', boundary);
  if (openTagEnd < 0) return undefined;
  let cursor = startIndex > 0 && existingEnds && existingEnds.length >= startIndex
    ? existingEnds[startIndex - 1]
    : openTagEnd + 1;
  const ends = startIndex > 0 && existingEnds
    ? existingEnds.slice(0, startIndex)
    : [];
  const children = list.children;
  for (let i = startIndex; i < children.length; i += 1) {
    const li = children[i];
    const serialized = cachedLiOuterHtml(li);
    const pos = html.indexOf(serialized, cursor);
    if (pos < 0 || html.slice(cursor, pos).trim()) return undefined;
    cursor = pos + serialized.length;
    ends.push(cursor);
  }
  return ends;
}

function updateTailOffset(
  managedNode: ManagedHtmlElement,
  html: string,
  searchFrom = 0,
  knownTailOffset?: number,
): void {
  const tail = managedNode.lastElementChild;
  if (!tail) {
    clearStreamingOffsets(managedNode);
    return;
  }
  for (let sibling = tail.nextSibling; sibling; sibling = sibling.nextSibling) {
    if (sibling.nodeType !== 3 || sibling.textContent?.trim()) {
      clearStreamingOffsets(managedNode);
      return;
    }
  }
  let offset = knownTailOffset;
  if (offset === undefined) {
    // Only serialize the final block (or locate it within the small tail slice)
    // once when the tail element changes; steady-state in-place patches keep
    // their exact `knownTailOffset` in O(1) without calling `tail.outerHTML`.
    const serialized = childSourceHtml.get(tail) ?? tail.outerHTML;
    const found = html.lastIndexOf(serialized);
    if (found < searchFrom || html.slice(found + serialized.length).trim()) {
      clearStreamingOffsets(managedNode);
      return;
    }
    offset = found;
  }
  managedNode._tofuTailElement = tail;
  managedNode._tofuTailOffset = offset;
  if (tail.tagName === 'UL' || tail.tagName === 'OL') {
    managedNode._tofuListLiEnds = recordListLiEnds(tail, html, offset);
    delete managedNode._tofuTableRowInfo;
    delete managedNode._tofuPreCodeCloseOffset;
  } else if (tail.tagName === 'PRE') {
    managedNode._tofuPreCodeCloseOffset = preCloseTagOffset(tail, html, offset);
    delete managedNode._tofuListLiEnds;
    delete managedNode._tofuTableRowInfo;
  } else if (isStreamingTable(tail)) {
    managedNode._tofuTableRowInfo = recordTableRowInfo(tail, html, offset);
    delete managedNode._tofuListLiEnds;
    delete managedNode._tofuPreCodeCloseOffset;
  } else {
    delete managedNode._tofuListLiEnds;
    delete managedNode._tofuTableRowInfo;
    delete managedNode._tofuPreCodeCloseOffset;
  }
}

export function directClassChild<T extends HTMLElement>(
  parent: HTMLElement,
  className: string,
): T | null {
  for (let child = parent.firstElementChild; child; child = child.nextElementSibling) {
    if (child.classList.contains(className)) return child as T;
  }
  return null;
}

/** Write one data attribute only when it changes; undefined removes it.
 * Rewriting an equal value still queues a DOM mutation and restyles the node. */
export function setStableData(node: HTMLElement, key: string, value: string | undefined): void {
  if (value === undefined) {
    if (key in node.dataset) delete node.dataset[key];
  } else if (node.dataset[key] !== value) {
    node.dataset[key] = value;
  }
}

/** The same rule for any attribute; null removes it. */
export function setStableAttribute(node: Element, name: string, value: string | null): void {
  if (value === null) {
    if (node.hasAttribute(name)) node.removeAttribute(name);
  } else if (node.getAttribute(name) !== value) {
    node.setAttribute(name, value);
  }
}

/** An equal `textContent` assignment still replaces the Text node. */
export function setStableText(node: Node, text: string): void {
  if (node.textContent !== text) node.textContent = text;
}

/** Re-hiding a hidden node rewrites its `hidden` attribute. */
export function setStableHidden(node: HTMLElement, hidden: boolean): void {
  if (node.hidden !== hidden) node.hidden = hidden;
}

export function setManagedHtml(node: HTMLElement, html: string): boolean {
  const managedNode = node as ManagedHtmlElement;
  if (managedNode._tofuRenderedHtml === html) return false;
  node.innerHTML = html;
  recordAllChildrenSourceHtml(node);
  managedNode._tofuRenderedHtml = html;
  updateTailOffset(managedNode, html, 0);
  return true;
}

function commonPrefixLength(previous: string, next: string): number {
  let length = 0;
  while (length < previous.length && length < next.length
    && previous.charCodeAt(length) === next.charCodeAt(length)) {
    length++;
  }
  return length;
}

function replaceChangedMarkdownSuffix(node: HTMLElement, html: string, previous?: string): boolean {
  let boundary = 0;
  let retained: Element | null = null;
  let hasPatchableBlock = false;
  if (previous) {
    // Compute the shared boundary once; comparing every growing prefix would
    // make completion quadratic in the number of already-rendered blocks.
    const unchangedLength = commonPrefixLength(previous, html);
    const children = Array.from(node.children);
    const tail = node.lastElementChild;
    hasPatchableBlock = (tail !== null && (tail.tagName === 'P' || tail.tagName === 'OL'
      || tail.tagName === 'UL' || isStreamingTable(tail)))
      || children.some(isExpandedCodeBlock);
    for (const child of children) {
      const serialized = childSourceHtml.get(child) ?? child.outerHTML;
      const start = previous.indexOf(serialized, boundary);
      const end = start + serialized.length;
      if (start < 0 || previous.slice(boundary, start).trim()
          || end > unchangedLength) break;
      retained = child;
      boundary = end;
    }
  }
  if (!retained && !hasPatchableBlock) return setManagedHtml(node, html);
  // Only complete parser/sanitizer output authorizes this replacement. A
  // changed multi-block tail must not destroy an identical reading prefix.
  const template = node.ownerDocument.createElement('template');
  template.innerHTML = html.slice(boundary);
  recordFragmentChildrenSourceHtml(template.content);
  const appendedSingleElement = template.content.children.length === 1;
  // The last tokens can arrive with highlighting. Keep expanded fences and
  // the reader's place in the final paragraph, list or table through settlement.
  if (hasPatchableBlock) {
    let current = retained ? retained.nextElementSibling : node.firstElementChild;
    for (const next of Array.from(template.content.children)) {
      if (!current) break;
      const nextSourceHtml = childSourceHtml.get(next) ?? next.outerHTML;
      if ((current === node.lastElementChild
        && (patchInlinePrefix(current, next) || patchStreamingList(current, next) || patchStreamingTable(current, next)))
        || (isExpandedCodeBlock(current) && patchStreamingPre(current, next))) {
        childSourceHtml.set(current, nextSourceHtml);
        while (current.previousSibling && current.previousSibling !== retained) {
          current.previousSibling.remove();
        }
        while (template.content.firstChild !== next) {
          node.insertBefore(template.content.firstChild!, current);
        }
        next.remove();
        retained = current;
      }
      current = current.nextElementSibling;
    }
  }
  while (node.lastChild && node.lastChild !== retained) node.lastChild.remove();
  node.appendChild(template.content);
  const managedNode = node as ManagedHtmlElement;
  managedNode._tofuRenderedHtml = html;
  // When a single new element was appended cleanly right after `retained` (ignoring leading whitespace),
  // compute its exact start offset inside the new slice without re-scanning the entire document.
  if (appendedSingleElement && node.lastElementChild) {
    let start = boundary;
    while (start < html.length && html.charCodeAt(start) <= 32) start += 1;
    updateTailOffset(managedNode, html, boundary, start < html.length ? start : undefined);
  } else {
    updateTailOffset(managedNode, html, boundary);
  }
  return true;
}

/** Preserve authorized unchanged reader blocks when terminal formatting arrives. */
export function setCompletedMarkdownHtml(node: HTMLElement, html: string): boolean {
  const previous = (node as ManagedHtmlElement)._tofuRenderedHtml;
  if (previous === html) return false;
  return replaceChangedMarkdownSuffix(node, html, previous);
}

function directTagChild(parent: Element, tagName: string): HTMLElement | null {
  for (let child = parent.firstElementChild; child; child = child.nextElementSibling) {
    if (child.tagName === tagName) return child as HTMLElement;
  }
  return null;
}

function isPlainTextElement(node: Element): boolean {
  return node.childNodes.length === 0
    || (node.childNodes.length === 1 && node.firstChild?.nodeType === 3);
}

function appendPlainTextDelta(target: Element, nextText: string): void {
  const prevText = target.textContent ?? '';
  const delta = nextText.slice(prevText.length);
  if (!delta) return;
  if (target.firstChild && target.firstChild.nodeType === 3) {
    (target.firstChild as Text).appendData(delta);
  } else {
    target.appendChild(target.ownerDocument.createTextNode(delta));
  }
}

function syncElementAttributes(target: Element, source: Element): void {
  for (const attr of Array.from(target.attributes)) {
    if (!source.hasAttribute(attr.name)) target.removeAttribute(attr.name);
  }
  for (const attr of Array.from(source.attributes)) {
    setStableAttribute(target, attr.name, attr.value);
  }
}

function sameAttributes(a: Element, b: Element): boolean {
  if (a.attributes.length !== b.attributes.length) return false;
  for (const attr of Array.from(a.attributes)) {
    if (b.getAttribute(attr.name) !== attr.value) return false;
  }
  return true;
}

function codeHeaderLanguage(header: Element): string {
  return (header.querySelector('span')?.textContent ?? '').split(' · ')[0];
}

function isExpandedCodeBlock(element: Element): boolean {
  return element.tagName === 'PRE' && element.getAttribute('data-collapsed') === 'false'
    && element.classList.contains('code-long');
}

/** Retain only the matching inline prefix. A revised link target, for example,
 * must replace the link even if its visible label is unchanged. */
function patchInlinePrefix(tail: Element, nextTail: Element): boolean {
  if ((tail.tagName !== 'P' && tail.tagName !== 'LI') || nextTail.tagName !== tail.tagName
    || tail.attributes.length || nextTail.attributes.length) return false;
  return patchInlineChildren(tail, nextTail);
}

function patchInlineChildren(tail: Element, nextTail: Element): boolean {
  let retained: ChildNode | null = null;
  let next = nextTail.firstChild;
  for (let child = tail.firstChild; child && next; child = child.nextSibling) {
    if (child.nodeType === 3 && next.nodeType === 3) {
      const text = child as Text;
      const value = (next as Text).data;
      if (value.startsWith(text.data)) {
        if (value.length > text.length) text.appendData(value.slice(text.length));
      } else {
        // Markdown delimiters can rewrite the end of a selected text node.
        const prefix = commonPrefixLength(text.data, value);
        if (!prefix) break;
        text.replaceData(prefix, text.length - prefix, value.slice(prefix));
      }
    } else if (!child.isEqualNode(next)) break;
    retained = child;
    next = next.nextSibling;
  }
  if (!retained) return false;
  replaceChildSuffix(tail, retained, next);
  return true;
}

function replaceChildSuffix(tail: Element, retained: ChildNode | null, next: ChildNode | null): void {
  while (tail.lastChild && tail.lastChild !== retained) tail.lastChild.remove();
  while (next) {
    const sibling = next.nextSibling;
    tail.appendChild(next);
    next = sibling;
  }
}

function patchStreamingPre(tail: Element, nextTail: Element): boolean {
  if (tail.tagName !== 'PRE' || nextTail.tagName !== 'PRE') return false;
  const tailCode = directTagChild(tail, 'CODE');
  const nextCode = directTagChild(nextTail, 'CODE');
  if (!tailCode || !nextCode) return false;
  const tailHeader = directClassChild<HTMLElement>(tail as HTMLElement, 'code-header');
  const nextHeader = directClassChild<HTMLElement>(nextTail as HTMLElement, 'code-header');
  if (Boolean(tailHeader) !== Boolean(nextHeader)) return false;
  if (tailHeader && nextHeader && codeHeaderLanguage(tailHeader) !== codeHeaderLanguage(nextHeader)) {
    return false;
  }
  // Ensure no unexpected sibling elements inside <pre> beyond optional .code-header and <code>.
  const expectedChildren = tailHeader ? 2 : 1;
  if (tail.children.length !== expectedChildren || nextTail.children.length !== expectedChildren) {
    return false;
  }
  const prevText = tailCode.textContent ?? '';
  const nextText = nextCode.textContent ?? '';
  const append = nextText.startsWith(prevText);
  // Markdown can terminate a still-growing line with a synthetic newline.
  const beforeNewline = !append && prevText.endsWith('\n') && nextText.endsWith('\n')
    && nextText.startsWith(prevText.slice(0, -1));
  if (!append && !beforeNewline) return false;

  const toggle = isExpandedCodeBlock(tail) && tailHeader?.querySelector('button.code-collapse-btn');
  const nextToggle = toggle && nextHeader?.querySelector('button.code-collapse-btn');
  const expanded = toggle && nextToggle && nextTail.getAttribute('data-collapsed') === 'true'
    && sameAttributes(toggle, nextToggle);
  const plain = isPlainTextElement(tailCode) && isPlainTextElement(nextCode);
  if (!expanded && (!plain || !sameAttributes(tailCode, nextCode))) return false;
  if (expanded) {
    syncElementAttributes(tailCode, nextCode);
    // Keep the reader's choice and the label supplied by the delegated action.
    nextTail.setAttribute('data-collapsed', 'false');
    setStableText(nextToggle, toggle.textContent ?? '');
  }
  if (!plain) {
    // Upgrade the markup without detaching the horizontal scroll container.
    if (!tailCode.isEqualNode(nextCode)) {
      const contents = nextCode.ownerDocument.createRange();
      contents.selectNodeContents(nextCode);
      tailCode.replaceChildren(contents.extractContents());
    }
  } else if (append) {
    appendPlainTextDelta(tailCode, nextText);
  } else {
    const inserted = nextText.slice(prevText.length - 1, nextText.length - 1);
    if (inserted) {
      if (tailCode.firstChild && tailCode.firstChild.nodeType === 3) {
        (tailCode.firstChild as Text).insertData(prevText.length - 1, inserted);
      } else {
        setStableText(tailCode, nextText);
      }
    }
  }
  syncElementAttributes(tail, nextTail);
  if (tailHeader && nextHeader && tailHeader.innerHTML !== nextHeader.innerHTML) {
    const tailSpan = tailHeader.querySelector('span');
    const nextSpan = nextHeader.querySelector('span');
    if (tailSpan && nextSpan && tailHeader.children.length === nextHeader.children.length
        && tailSpan.nextElementSibling?.outerHTML === nextSpan.nextElementSibling?.outerHTML) {
      setStableText(tailSpan, nextSpan.textContent ?? '');
      if (tailHeader.innerHTML !== nextHeader.innerHTML) {
        tail.replaceChild(nextHeader, tailHeader);
      }
    } else {
      tail.replaceChild(nextHeader, tailHeader);
    }
  }
  return true;
}

function isPureListContainer(list: Element): boolean {
  for (let child = list.firstChild; child; child = child.nextSibling) {
    if (child.nodeType === 1) {
      if ((child as Element).tagName !== 'LI') return false;
    } else if (child.nodeType !== 3 || child.textContent?.trim()) {
      return false;
    }
  }
  return true;
}

function patchStreamingList(tail: Element, nextTail: Element): boolean {
  if ((tail.tagName !== 'UL' && tail.tagName !== 'OL') || nextTail.tagName !== tail.tagName) {
    return false;
  }
  if (!sameAttributes(tail, nextTail)) return false;
  if (!isPureListContainer(tail) || !isPureListContainer(nextTail)) return false;
  const oldItems = Array.from(tail.children);
  const newItems = Array.from(nextTail.children);
  let retainedCount = 0;
  while (retainedCount < oldItems.length && retainedCount < newItems.length
      && cachedLiOuterHtml(oldItems[retainedCount]) === newItems[retainedCount].outerHTML) {
    retainedCount++;
  }
  // The first changed item can still contain a focused link.
  if (retainedCount < oldItems.length && retainedCount < newItems.length) {
    const oldLi = oldItems[retainedCount];
    const newLi = newItems[retainedCount];
    if (patchInlinePrefix(oldLi, newLi)) {
      liOuterHtmlCache.delete(oldLi);
      retainedCount++;
    }
  }
  if (retainedCount === 0) return false;
  const tailAnchor = oldItems[retainedCount - 1];
  const nextAnchor = newItems[retainedCount - 1];
  while (tailAnchor.nextSibling) tail.removeChild(tailAnchor.nextSibling);
  let cursor = nextAnchor.nextSibling;
  while (cursor) {
    const next = cursor.nextSibling;
    tail.appendChild(cursor);
    cursor = next;
  }
  return true;
}

function patchTableRowInPlace(oldTr: Element, newTr: Element): boolean {
  if (!sameAttributes(oldTr, newTr) || !isPureCellContainer(oldTr) || !isPureCellContainer(newTr)) {
    return false;
  }
  const oldCells = Array.from(oldTr.children);
  const newCells = Array.from(newTr.children);
  if (oldCells.length !== newCells.length) return false;
  for (let i = 0; i < oldCells.length; i += 1) {
    const oldCell = oldCells[i];
    const newCell = newCells[i];
    if (oldCell.tagName !== newCell.tagName || !sameAttributes(oldCell, newCell)) {
      oldTr.replaceChild(newCell, oldCell);
    } else if (!patchInlineChildren(oldCell, newCell)) {
      replaceChildSuffix(oldCell, null, newCell.firstChild);
    }
  }
  tableNodeOuterHtmlCache.delete(oldTr);
  return true;
}

function patchStreamingTable(tail: Element, nextTail: Element): boolean {
  const oldParts = unwrapStreamingTable(tail);
  const newParts = unwrapStreamingTable(nextTail);
  if (!oldParts || !newParts) return false;
  if (Boolean(oldParts.wrapper) !== Boolean(newParts.wrapper)) return false;
  if (oldParts.wrapper && newParts.wrapper && !sameAttributes(oldParts.wrapper, newParts.wrapper)) {
    return false;
  }
  if (Boolean(oldParts.header) !== Boolean(newParts.header)) return false;
  if (oldParts.header && newParts.header && oldParts.header.outerHTML !== newParts.header.outerHTML) {
    return false;
  }
  const oldTable = oldParts.table;
  const newTable = newParts.table;
  if (!sameAttributes(oldTable, newTable)) return false;
  const oldHead = directTagChild(oldTable, 'THEAD');
  const newHead = directTagChild(newTable, 'THEAD');
  if (Boolean(oldHead) !== Boolean(newHead)) return false;
  const oldBody = directTagChild(oldTable, 'TBODY');
  const newBody = directTagChild(newTable, 'TBODY');
  // Validate the body before moving a changed head out of the fallback markup.
  if (oldBody && newBody && (!sameAttributes(oldBody, newBody)
    || !isPureTagContainer(oldBody, 'TR') || !isPureTagContainer(newBody, 'TR'))) return false;
  if (oldHead && newHead && cachedTableNodeOuterHtml(oldHead) !== newHead.outerHTML) {
    tableNodeOuterHtmlCache.delete(oldHead);
    oldTable.replaceChild(newHead, oldHead);
  }
  if (!oldBody || !newBody) {
    if (newBody) oldTable.appendChild(newBody);
    else oldBody?.remove();
    return true;
  }
  const oldRows = Array.from(oldBody.children);
  const newRows = Array.from(newBody.children);
  let retainedCount = 0;
  while (retainedCount < oldRows.length && retainedCount < newRows.length
      && cachedTableNodeOuterHtml(oldRows[retainedCount]) === newRows[retainedCount].outerHTML) {
    retainedCount += 1;
  }
  if (retainedCount < oldRows.length && retainedCount < newRows.length) {
    if (patchTableRowInPlace(oldRows[retainedCount], newRows[retainedCount])) {
      retainedCount += 1;
    }
  }
  // Keep the parser's row separators so a completed table still matches the
  // serialized prefix when a following paragraph settles.
  replaceChildSuffix(oldBody, retainedCount ? oldRows[retainedCount - 1] : null,
    retainedCount ? newRows[retainedCount - 1].nextSibling : newBody.firstChild);
  return true;
}

/** O(delta) streaming table patch: verifies settled leading `<tr>` bytes against
 * tracked end offsets and parses ONLY the changed suffix `<tr>` rows (plus any
 * trailing blocks after the table), retaining `.md-table-wrapper` scrollLeft,
 * `<table>`, `<thead>`, and every unchanged leading `<tr>` DOM node. */
function patchStreamingTableFromOffsets(
  node: HTMLElement,
  managedNode: ManagedHtmlElement,
  tail: Element,
  previous: string,
  html: string,
  boundary: number,
  rowInfo: TableRowOffsetInfo,
): boolean {
  const parts = unwrapStreamingTable(tail);
  if (!parts || Boolean(parts.wrapper) !== rowInfo.wrapped) return false;
  const tbody = directTagChild(parts.table, 'TBODY');
  if (!tbody || !isPureTagContainer(tbody, 'TR')) return false;
  const oldLen = tbody.children.length;
  if (oldLen === 0 || oldLen !== rowInfo.rowEnds.length) return false;
  if (!samePrefixSlice(previous, html, rowInfo.tbodyOpenEnd + 1)) return false;
  let retainedCount = 0;
  if (samePrefixSlice(previous, html, rowInfo.rowEnds[oldLen - 1])) {
    retainedCount = oldLen;
  } else if (oldLen >= 2 && samePrefixSlice(previous, html, rowInfo.rowEnds[oldLen - 2])) {
    retainedCount = oldLen - 1;
  } else {
    let lo = 0;
    let hi = oldLen - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (samePrefixSlice(previous, html, rowInfo.rowEnds[mid - 1])) lo = mid;
      else hi = mid - 1;
    }
    retainedCount = lo;
  }
  if (retainedCount === 0) return false;
  const resumeOffset = rowInfo.rowEnds[retainedCount - 1];
  const openWrapper = rowInfo.wrapped
    ? '<div class="md-table-wrapper"><table><tbody>'
    : '<table><tbody>';
  const template = node.ownerDocument.createElement('template');
  template.innerHTML = openWrapper + html.slice(resumeOffset);
  const parsedRoot = template.content.firstChild;
  if (!parsedRoot || parsedRoot.nodeType !== 1) return false;
  const parsedParts = unwrapStreamingTable(parsedRoot as Element);
  if (!parsedParts || Boolean(parsedParts.wrapper) !== rowInfo.wrapped) return false;
  const suffixBody = directTagChild(parsedParts.table, 'TBODY');
  if (!suffixBody || !isPureTagContainer(suffixBody, 'TR')) return false;

  const newSuffixRows = Array.from(suffixBody.children);
  let suffixIndex = 0;
  if (retainedCount < oldLen && suffixIndex < newSuffixRows.length) {
    if (patchTableRowInPlace(tbody.children[retainedCount], newSuffixRows[suffixIndex])) {
      retainedCount += 1;
      suffixIndex += 1;
    }
  }
  replaceChildSuffix(tbody, tbody.children[retainedCount - 1],
    suffixIndex ? newSuffixRows[suffixIndex - 1].nextSibling : suffixBody.firstChild);
  while (tail.nextSibling) node.removeChild(tail.nextSibling);
  template.content.removeChild(parsedRoot);
  recordFragmentChildrenSourceHtml(template.content);
  const firstTrailing = template.content.firstElementChild;
  const hadTrailingSiblings = template.content.children.length > 0;
  node.appendChild(template.content);
  managedNode._tofuRenderedHtml = html;
  if (!hadTrailingSiblings && node.lastElementChild === tail) {
    childSourceHtml.set(tail, html.slice(boundary).trimEnd());
    managedNode._tofuTailElement = tail;
    managedNode._tofuTailOffset = boundary;
    managedNode._tofuTableRowInfo = recordTableRowInfo(
      tail, html, boundary, rowInfo, Math.max(0, retainedCount - 1),
    );
  } else {
    const firstTrailingHtml = firstTrailing ? childSourceHtml.get(firstTrailing) : undefined;
    const tailEnd = firstTrailingHtml ? html.indexOf(firstTrailingHtml, resumeOffset) : -1;
    if (tailEnd > boundary) childSourceHtml.set(tail, html.slice(boundary, tailEnd).trimEnd());
    else childSourceHtml.delete(tail);
    updateTailOffset(managedNode, html, resumeOffset);
  }
  return true;
}

/** O(delta) intra-line `<pre><code>` streaming append: bypasses `<template>`
 * parsing completely when only trailing plain-text code bytes were appended
 * before `</code></pre>`. */
function patchStreamingPreFromOffsets(
  managedNode: ManagedHtmlElement,
  tail: Element,
  previous: string,
  html: string,
  prevClose: number,
): boolean {
  if (tail.tagName !== 'PRE' || html.length <= previous.length) return false;
  const closeTag = previous.slice(prevClose);
  const hasTrailingNewline = closeTag === '\n</code></pre>\n' || closeTag === '\n</code></pre>';
  if ((!hasTrailingNewline && closeTag !== '</code></pre>' && closeTag !== '</code></pre>\n')
      || !samePrefixSlice(previous, html, prevClose)
      || !html.endsWith(closeTag)) {
    return false;
  }
  const rawDelta = html.slice(prevClose, html.length - closeTag.length);
  if (!rawDelta || rawDelta.includes('<')) return false;
  const decoded = decodeSimpleHtmlEntities(rawDelta);
  if (decoded === null) return false;
  const tailCode = directTagChild(tail, 'CODE');
  if (!tailCode || !isPlainTextElement(tailCode)) return false;
  if (tailCode.firstChild && tailCode.firstChild.nodeType === 3) {
    const textNode = tailCode.firstChild as Text;
    if (hasTrailingNewline && textNode.data.endsWith('\n')) {
      textNode.insertData(textNode.data.length - 1, decoded);
    } else {
      textNode.appendData(decoded);
    }
  } else {
    tailCode.appendChild(tailCode.ownerDocument.createTextNode(hasTrailingNewline ? `${decoded}\n` : decoded));
  }
  managedNode._tofuRenderedHtml = html;
  managedNode._tofuPreCodeCloseOffset = html.length - closeTag.length;
  if (managedNode._tofuTailOffset !== undefined && managedNode._tofuTailOffset <= html.length) {
    childSourceHtml.set(tail, html.slice(managedNode._tofuTailOffset).trimEnd());
  }
  return true;
}

/** O(delta) streaming list patch: verifies settled leading `<li>` bytes against
 * tracked end offsets and parses ONLY the changed suffix `<li>` items (plus any
 * trailing blocks after the list), eliminating O(L^2) re-parsing and `.outerHTML` scans. */
function patchStreamingListFromOffsets(
  node: HTMLElement,
  managedNode: ManagedHtmlElement,
  tail: Element,
  previous: string,
  html: string,
  boundary: number,
  liEnds: number[],
): boolean {
  const oldLen = tail.children.length;
  if (oldLen === 0 || oldLen !== liEnds.length || !isPureListContainer(tail)) return false;
  const openTagEnd = previous.indexOf('>', boundary);
  if (openTagEnd < 0 || !samePrefixSlice(previous, html, openTagEnd + 1)) return false;
  // Find the longest unchanged leading prefix of top-level <li> items.
  // Common case on growing lists: either all old items (new item appended) or
  // all but the last item (last item growing) match on the first check.
  let retainedCount = 0;
  if (samePrefixSlice(previous, html, liEnds[oldLen - 1])) {
    retainedCount = oldLen;
  } else if (oldLen >= 2 && samePrefixSlice(previous, html, liEnds[oldLen - 2])) {
    retainedCount = oldLen - 1;
  } else {
    let lo = 0;
    let hi = oldLen - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (samePrefixSlice(previous, html, liEnds[mid - 1])) lo = mid;
      else hi = mid - 1;
    }
    retainedCount = lo;
  }
  if (retainedCount === 0) return false;
  const resumeOffset = liEnds[retainedCount - 1];
  const openTag = previous.slice(boundary, openTagEnd + 1);
  const template = node.ownerDocument.createElement('template');
  template.innerHTML = openTag + html.slice(resumeOffset);
  const parsedList = template.content.firstChild;
  if (!parsedList || parsedList.nodeType !== 1 || (parsedList as Element).tagName !== tail.tagName) {
    return false;
  }
  const suffixList = parsedList as Element;
  if (!isPureListContainer(suffixList)) return false;

  const newSuffixItems = Array.from(suffixList.children);
  let suffixIndex = 0;
  // Keep the same inline prefix as the full-list path.
  if (retainedCount < oldLen && suffixIndex < newSuffixItems.length) {
    const oldLi = tail.children[retainedCount];
    const newLi = newSuffixItems[suffixIndex];
    if (patchInlinePrefix(oldLi, newLi)) {
      liOuterHtmlCache.delete(oldLi);
      retainedCount += 1;
      suffixIndex += 1;
    }
  }
  const tailAnchor = tail.children[retainedCount - 1];
  while (tailAnchor.nextSibling) tail.removeChild(tailAnchor.nextSibling);
  const startNode = suffixIndex === 0
    ? suffixList.firstChild
    : newSuffixItems[suffixIndex - 1].nextSibling;
  let cursor = startNode;
  while (cursor) {
    const next = cursor.nextSibling;
    tail.appendChild(cursor);
    cursor = next;
  }
  while (tail.nextSibling) node.removeChild(tail.nextSibling);
  template.content.removeChild(parsedList);
  recordFragmentChildrenSourceHtml(template.content);
  const firstTrailing = template.content.firstElementChild;
  const hadTrailingSiblings = template.content.children.length > 0;
  node.appendChild(template.content);
  managedNode._tofuRenderedHtml = html;
  if (!hadTrailingSiblings && node.lastElementChild === tail) {
    childSourceHtml.set(tail, html.slice(boundary).trimEnd());
    managedNode._tofuTailElement = tail;
    managedNode._tofuTailOffset = boundary;
    managedNode._tofuListLiEnds = recordListLiEnds(
      tail, html, boundary, liEnds, Math.max(0, retainedCount - 1),
    );
  } else {
    const firstTrailingHtml = firstTrailing ? childSourceHtml.get(firstTrailing) : undefined;
    const tailEnd = firstTrailingHtml ? html.indexOf(firstTrailingHtml, resumeOffset) : -1;
    if (tailEnd > boundary) childSourceHtml.set(tail, html.slice(boundary, tailEnd).trimEnd());
    else childSourceHtml.delete(tail);
    updateTailOffset(managedNode, html, resumeOffset);
  }
  return true;
}

export function setStreamingMarkdownHtml(node: HTMLElement, html: string): boolean {
  const managedNode = node as ManagedHtmlElement;
  const previous = managedNode._tofuRenderedHtml;
  if (previous === html) return false;
  const tail = node.lastElementChild;
  if (!previous || !tail) return replaceChangedMarkdownSuffix(node, html, previous);
  for (let sibling = tail.nextSibling; sibling; sibling = sibling.nextSibling) {
    if (sibling.nodeType !== 3 || sibling.textContent?.trim()) {
      return replaceChangedMarkdownSuffix(node, html, previous);
    }
  }
  // Fast path: reuse the tracked tail offset when the prefix bytes before `tail`
  // are unchanged, avoiding O(N) `tail.outerHTML` + `lastIndexOf` + prefix slicing.
  let boundary = -1;
  const trackedOffset = managedNode._tofuTailOffset;
  if (managedNode._tofuTailElement === tail && trackedOffset !== undefined
      && trackedOffset <= previous.length && samePrefixSlice(previous, html, trackedOffset)) {
    boundary = trackedOffset;
  } else {
    // Fallback verifies canonical serialization when offsets were not seeded.
    const oldTail = childSourceHtml.get(tail) ?? tail.outerHTML;
    const found = previous.lastIndexOf(oldTail);
    if (found < 0 || previous.slice(found + oldTail.length).trim()
        || !samePrefixSlice(previous, html, found)) {
      return replaceChangedMarkdownSuffix(node, html, previous);
    }
    boundary = found;
  }

  // O(delta) intra-line <pre><code> fast path: avoids <template> parsing on pure appends.
  if (tail.tagName === 'PRE' && managedNode._tofuTailElement === tail
      && managedNode._tofuPreCodeCloseOffset !== undefined
      && patchStreamingPreFromOffsets(managedNode, tail, previous, html, managedNode._tofuPreCodeCloseOffset)) {
    return true;
  }

  // O(delta) growing-list fast path: skips re-parsing all settled leading <li> items.
  if ((tail.tagName === 'UL' || tail.tagName === 'OL') && managedNode._tofuListLiEnds
      && patchStreamingListFromOffsets(node, managedNode, tail, previous, html, boundary, managedNode._tofuListLiEnds)) {
    return true;
  }

  // O(delta) growing-table fast path: skips re-parsing all settled leading <tr> rows.
  if (managedNode._tofuTableRowInfo
      && patchStreamingTableFromOffsets(node, managedNode, tail, previous, html, boundary, managedNode._tofuTableRowInfo)) {
    return true;
  }

  const template = node.ownerDocument.createElement('template');
  template.innerHTML = html.slice(boundary);
  recordFragmentChildrenSourceHtml(template.content);
  const nextTail = template.content.firstChild;
  const nextTailSourceHtml = nextTail?.nodeType === 1
    ? childSourceHtml.get(nextTail as Element)
    : undefined;
  const trailingSiblingCount = template.content.children.length - 1;
  // Patch growing blocks in place to preserve focus, scroll and native selection.
  const patchedInPlace = nextTail?.nodeType === 1
    && (patchInlinePrefix(tail, nextTail as Element)
      || patchStreamingPre(tail, nextTail as Element)
      || patchStreamingList(tail, nextTail as Element)
      || patchStreamingTable(tail, nextTail as Element));
  if (patchedInPlace && nextTail) {
    if (nextTailSourceHtml !== undefined) childSourceHtml.set(tail, nextTailSourceHtml);
    while (tail.nextSibling) node.removeChild(tail.nextSibling);
    template.content.removeChild(nextTail);
    node.appendChild(template.content);
  } else {
    while (tail.nextSibling) node.removeChild(tail.nextSibling);
    node.replaceChild(template.content, tail);
  }
  managedNode._tofuRenderedHtml = html;
  if (trailingSiblingCount === 0 && node.lastElementChild) {
    updateTailOffset(managedNode, html, boundary, boundary);
  } else {
    updateTailOffset(managedNode, html, boundary);
  }
  return true;
}

export function setManagedRichHtml(node: HTMLElement, html: string): boolean {
  const managedNode = node as ManagedHtmlElement;
  if (managedNode._tofuRenderedHtml === html) return false;
  reconcileRichCardHtml(node, html);
  managedNode._tofuRenderedHtml = html;
  clearStreamingOffsets(managedNode);
  return true;
}

export function resetManagedHtml(node: HTMLElement): void {
  const managedNode = node as ManagedHtmlElement;
  delete managedNode._tofuRenderedHtml;
  clearStreamingOffsets(managedNode);
  for (let child = node.firstElementChild; child; child = child.nextElementSibling) {
    childSourceHtml.delete(child);
  }
}

/* Unified disclosure-state semantic for the replaceChildren-style blocks:
 * a disclosure's open state is USER INTENT, and the block's default state
 * applies only when the disclosure is first created. Re-rendering a block —
 * for a sibling's arrival, an unrelated field change, or (for a growing
 * system-note-group) a new member that defeats the sameBlock short-circuit —
 * must preserve the disclosure the reader already set, never snap it back to
 * the default. Reads the live <details> (first descendant) before the block
 * rebuilds its node; the caller then sets the rebuilt disclosure's open to
 * the returned value. Returns `defaultOpen` when no prior disclosure exists
 * (first paint, or a renderer-mode switch). */
export function preserveDetailsOpen(
  node: HTMLElement,
  defaultOpen: boolean,
): boolean {
  return node.querySelector('details')?.open ?? defaultOpen;
}

/** Newest-first bounded scroller: it rests at its end (newest content) on
 * first layout, on growth and on `pin()`, until the reader scrolls away from
 * the end; returning to the end resumes following. Layout changes (mounting,
 * opening a fold, streamed growth) re-anchor through a ResizeObserver on the
 * scroller and its content, so a scroller built while detached still opens at
 * its end. One anchor per scroller; `dispose` releases the observer. */
export interface EndAnchoredScroller {
  readonly pinned: boolean;
  pin(): void;
  follow(): void;
  dispose(): void;
}

const endAnchoredScrollers = new WeakMap<HTMLElement, EndAnchoredScroller>();

export function endAnchoredScroller(scroller: HTMLElement, content: HTMLElement): EndAnchoredScroller {
  const existing = endAnchoredScrollers.get(scroller);
  if (existing) return existing;
  let pinned = true;
  const follow = (): void => {
    // A hidden or detached scroller has no visible scroll range; skipping
    // scrollHeight avoids forcing a synchronous Blink style recalc + layout
    // inside commit() for every folded narration well.
    if (!pinned || scroller.hidden || !scroller.isConnected) return;
    scroller.scrollTop = scroller.scrollHeight;
  };
  // A closed or detached scroller has no layout and records no intent.
  const onScroll = (): void => {
    if (scroller.clientHeight === 0) return;
    pinned = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 1;
  };
  scroller.addEventListener('scroll', onScroll, { passive: true });
  const Resize = scroller.ownerDocument.defaultView?.ResizeObserver;
  const observer = Resize ? new Resize(follow) : null;
  observer?.observe(scroller);
  observer?.observe(content);
  const anchor: EndAnchoredScroller = {
    get pinned() { return pinned; },
    pin() { pinned = true; follow(); },
    follow,
    dispose() {
      scroller.removeEventListener('scroll', onScroll);
      observer?.disconnect();
      endAnchoredScrollers.delete(scroller);
    },
  };
  endAnchoredScrollers.set(scroller, anchor);
  return anchor;
}
