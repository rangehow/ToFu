/**
 * Retained HTML and detail disclosure primitives. Rich markup passes through
 * the existing reconciliation owner; no content policy.
 * Entry points: directClassChild, setStableData, setStableAttribute, setStableText, setStableHidden,
 * setManagedHtml, setStreamingMarkdownHtml, setCompletedMarkdownHtml,
 * setManagedRichHtml, resetManagedHtml, preserveDetailsOpen, endAnchoredScroller.
 * Dependencies: rich-card-reconciliation.
 */
import { reconcileRichCardHtml } from '../rich-card-reconciliation';

type ManagedHtmlElement = HTMLElement & {
  _tofuRenderedHtml?: string;
  _tofuTailOffset?: number;
  _tofuTailElement?: Element;
  _tofuListLiEnds?: number[];
};

const liOuterHtmlCache = new WeakMap<Element, string>();

function clearStreamingOffsets(node: ManagedHtmlElement): void {
  delete node._tofuTailOffset;
  delete node._tofuTailElement;
  delete node._tofuListLiEnds;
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
    const serialized = tail.outerHTML;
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
  } else {
    delete managedNode._tofuListLiEnds;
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
  managedNode._tofuRenderedHtml = html;
  updateTailOffset(managedNode, html, 0);
  return true;
}

function replaceChangedMarkdownSuffix(node: HTMLElement, html: string, previous?: string): boolean {
  let boundary = 0;
  let retained: Element | null = null;
  if (previous) {
    // Compute the shared boundary once; comparing every growing prefix would
    // make completion quadratic in the number of already-rendered blocks.
    let unchangedLength = 0;
    while (unchangedLength < previous.length && unchangedLength < html.length
        && previous.charCodeAt(unchangedLength) === html.charCodeAt(unchangedLength)) {
      unchangedLength++;
    }
    for (const child of Array.from(node.children)) {
      const serialized = child.outerHTML;
      const start = previous.indexOf(serialized, boundary);
      const end = start + serialized.length;
      if (start < 0 || previous.slice(boundary, start).trim()
          || end > unchangedLength) break;
      retained = child;
      boundary = end;
    }
  }
  if (!retained) return setManagedHtml(node, html);
  // Only complete parser/sanitizer output authorizes this replacement. A
  // changed multi-block tail must not destroy an identical reading prefix.
  const template = node.ownerDocument.createElement('template');
  template.innerHTML = html.slice(boundary);
  while (retained.nextSibling) node.removeChild(retained.nextSibling);
  const appendedSingleElement = template.content.children.length === 1;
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

function patchStreamingPre(tail: Element, nextTail: Element): boolean {
  if (tail.tagName !== 'PRE' || nextTail.tagName !== 'PRE') return false;
  const tailCode = directTagChild(tail, 'CODE');
  const nextCode = directTagChild(nextTail, 'CODE');
  if (!tailCode || !nextCode) return false;
  if (!isPlainTextElement(tailCode) || !isPlainTextElement(nextCode)) return false;
  if (!sameAttributes(tailCode, nextCode)) return false;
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
  if (!nextText.startsWith(prevText)) return false;

  appendPlainTextDelta(tailCode, nextText);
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
  // If the first differing <li> is a plain-text growing item, patch its Text node in place.
  if (retainedCount < oldItems.length && retainedCount < newItems.length) {
    const oldLi = oldItems[retainedCount];
    const newLi = newItems[retainedCount];
    if (!oldLi.attributes.length && !newLi.attributes.length
        && isPlainTextElement(oldLi) && isPlainTextElement(newLi)
        && (newLi.textContent ?? '').startsWith(oldLi.textContent ?? '')) {
      appendPlainTextDelta(oldLi, newLi.textContent ?? '');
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
  // If the first differing old <li> is a plain-text growing item, patch its Text node in place.
  if (retainedCount < oldLen && suffixIndex < newSuffixItems.length) {
    const oldLi = tail.children[retainedCount];
    const newLi = newSuffixItems[suffixIndex];
    if (!oldLi.attributes.length && !newLi.attributes.length
        && isPlainTextElement(oldLi) && isPlainTextElement(newLi)
        && (newLi.textContent ?? '').startsWith(oldLi.textContent ?? '')) {
      appendPlainTextDelta(oldLi, newLi.textContent ?? '');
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
  const hadTrailingSiblings = template.content.children.length > 0;
  node.appendChild(template.content);
  managedNode._tofuRenderedHtml = html;
  if (!hadTrailingSiblings && node.lastElementChild === tail) {
    managedNode._tofuTailElement = tail;
    managedNode._tofuTailOffset = boundary;
    managedNode._tofuListLiEnds = recordListLiEnds(
      tail, html, boundary, liEnds, Math.max(0, retainedCount - 1),
    );
  } else {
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
    const oldTail = tail.outerHTML;
    const found = previous.lastIndexOf(oldTail);
    if (found < 0 || previous.slice(found + oldTail.length).trim()
        || !samePrefixSlice(previous, html, found)) {
      return replaceChangedMarkdownSuffix(node, html, previous);
    }
    boundary = found;
  }

  // O(delta) growing-list fast path: skips re-parsing all settled leading <li> items.
  if ((tail.tagName === 'UL' || tail.tagName === 'OL') && managedNode._tofuListLiEnds
      && patchStreamingListFromOffsets(node, managedNode, tail, previous, html, boundary, managedNode._tofuListLiEnds)) {
    return true;
  }

  const template = node.ownerDocument.createElement('template');
  template.innerHTML = html.slice(boundary);
  const nextTail = template.content.firstChild;
  const trailingSiblingCount = template.content.children.length - 1;
  // Growing plain paragraphs, growing plain-text <pre><code> blocks, and
  // growing <ul>/<ol> lists patch O(delta) in place to preserve Text-node
  // identity, scrollLeft, and native selection. Any other final block is
  // replaced alone without re-serializing earlier blocks.
  let patchedInPlace = false;
  if (tail.tagName === 'P' && !tail.attributes.length
      && tail.childNodes.length === 1 && tail.firstChild?.nodeType === 3
      && nextTail?.nodeType === 1 && (nextTail as Element).tagName === 'P'
      && !(nextTail as Element).attributes.length
      && nextTail.childNodes.length === 1 && nextTail.firstChild?.nodeType === 3
      && nextTail.textContent!.startsWith(tail.textContent ?? '')) {
    (tail.firstChild as Text).appendData(nextTail.textContent!.slice(tail.textContent!.length));
    patchedInPlace = true;
  } else if (nextTail?.nodeType === 1
      && (patchStreamingPre(tail, nextTail as Element)
        || patchStreamingList(tail, nextTail as Element))) {
    patchedInPlace = true;
  }
  if (patchedInPlace && nextTail) {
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
    if (pinned) scroller.scrollTop = scroller.scrollHeight;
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
