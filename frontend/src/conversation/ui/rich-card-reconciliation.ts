/**
 * Reconcile sanitized presenter HTML inside one Surface-owned rich leaf.
 * `reconcileRichCardHtml` patches rich leaves; `moveRetainedNodeBefore` protects
 * their Surface-owned ancestors during reordering; `preserveReaderState` takes
 * one focus/selection snapshot for a whole render. None installs handlers
 * or keeps state after the synchronous transaction.
 * Presenters may supply sibling-scoped `data-rich-key` identities; legacy
 * cards use existing domain IDs, structural classes and disclosure labels.
 * This is not a sanitizer: callers retain the existing safe-HTML boundary.
 */
import { programCardOpensItself } from '../presentation/program-batch-presentation';

type ReconciliationParent = Node & ParentNode;

type MovableParent = ReconciliationParent & {
  moveBefore?: (node: Node, before: Node | null) => void;
};

const SWARM_READER_CLASSES = ['sw-collapsed', 'sw-a-open', 'sw-tl-open'];
const READER_CLASSES = new Set([
  ...SWARM_READER_CLASSES, 'expanded', 'collapsed', 'eb-expanded', 'tp-expanded',
  'hg-selected', 'hg-submitting',
]);
const IDENTITY_ATTRIBUTES = [
  'data-rich-key', 'data-node-id', 'data-agent-id', 'data-call-id', 'id',
  'data-cmd-key', 'data-output-key', 'data-rn', 'data-prn',
];
const CMD_LIFECYCLE_IDENTITY_ATTRS = new Set(['data-cmd-key', 'data-output-key', 'data-rn']);
const FORM_IDENTITY_ATTRIBUTES = [
  'name', 'type', 'data-gid', 'data-option-index', 'data-batch-index', 'data-label',
];
const SCROLL_TRACKED_DOCS = new WeakMap<Document, Set<HTMLElement>>();

function ensureScrollTracker(doc: Document): Set<HTMLElement> {
  let tracked = SCROLL_TRACKED_DOCS.get(doc);
  if (!tracked) {
    tracked = new Set<HTMLElement>();
    const set = tracked;
    doc.addEventListener('scroll', (ev) => {
      const target = ev.target;
      if (!target || (target as Node).nodeType !== 1) return;
      const el = target as HTMLElement;
      if (el.scrollTop !== 0 || el.scrollLeft !== 0) set.add(el);
      else set.delete(el);
      // Opportunistically drop detached nodes so scroll tracking never pins evicted DOM subtrees.
      for (const candidate of set) {
        if (!candidate.isConnected) set.delete(candidate);
      }
    }, { capture: true, passive: true });
    SCROLL_TRACKED_DOCS.set(doc, tracked);
  }
  return tracked;
}

/** Register an element whose scroll position was mutated programmatically without a scroll event. */
export function noteScrolledElement(element: HTMLElement | null | undefined): void {
  if (!element || !element.isConnected) return;
  const tracked = ensureScrollTracker(element.ownerDocument);
  if (element.scrollTop !== 0 || element.scrollLeft !== 0) tracked.add(element);
  else tracked.delete(element);
}

function explicitIdentityKey(element: Element): string | null {
  const isCmdBlock = element.classList.contains('ptool-cmd-block');
  for (let i = 0; i < IDENTITY_ATTRIBUTES.length; i += 1) {
    const name = IDENTITY_ATTRIBUTES[i];
    if (isCmdBlock && CMD_LIFECYCLE_IDENTITY_ATTRS.has(name)) continue;
    const value = element.getAttribute(name);
    if (value) return `${name}\u0000${value}`;
  }
  return null;
}

function elementControlSignature(element: Element): string {
  const attrs = element.attributes;
  let actionsKey = '';
  let actionPairs: Array<[string, string]> | null = null;
  for (let i = 0; i < attrs.length; i += 1) {
    const attr = attrs[i];
    const name = attr.name;
    if (name === 'data-conversation-action' || name === 'data-tofu-action'
        || name.startsWith('data-tofu-action-')) {
      if (!actionPairs) actionPairs = [[name, attr.value]];
      else actionPairs.push([name, attr.value]);
    }
  }
  if (actionPairs) {
    if (actionPairs.length > 1) actionPairs.sort(([a], [b]) => a.localeCompare(b));
    for (let i = 0; i < actionPairs.length; i += 1) {
      actionsKey += `\u0001${actionPairs[i][0]}=${actionPairs[i][1]}`;
    }
  }
  let formKey = '';
  for (let i = 0; i < FORM_IDENTITY_ATTRIBUTES.length; i += 1) {
    const val = element.getAttribute(FORM_IDENTITY_ATTRIBUTES[i]);
    if (val !== null) formKey += `\u0002${i}=${val}`;
  }
  const href = element.tagName === 'A' ? (element.getAttribute('href') ?? '\u0003') : '';
  return `${actionsKey}\u0000${formKey}\u0000${href}`;
}

function firstStructuralClass(element: Element): string {
  const classList = element.classList;
  for (let i = 0; i < classList.length; i += 1) {
    const cls = classList[i];
    if (!READER_CLASSES.has(cls)) return cls;
  }
  return '';
}

interface NodeIdentity {
  family: string;
  explicit: boolean;
}

function nodeIdentity(node: Node): NodeIdentity {
  if (node.nodeType !== 1) {
    return {
      family: node.nodeType === 3 ? '#3' : node.nodeType === 8 ? '#8' : `#${node.nodeType}`,
      explicit: false,
    };
  }
  const element = node as Element;
  // Even an explicit ID cannot authorize reusing a focused control for a
  // different action (including keyboard actions), destination, or form field.
  const kind = `${element.namespaceURI ?? ''}\u0000${element.tagName}\u0000${elementControlSignature(element)}`;
  const explicitKey = explicitIdentityKey(element);
  if (explicitKey !== null) return { family: `${kind}\u0000@${explicitKey}`, explicit: true };
  return { family: `${kind}\u0000.${firstStructuralClass(element)}`, explicit: false };
}

/** Lazily computed only when multiple siblings share the same structural family. */
function nodeLabel(node: Node): string {
  if (node.nodeType !== 1) return '';
  const element = node as Element;
  let summary: Element | null = null;
  if (element.tagName === 'DETAILS') {
    for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
      if (child.tagName === 'SUMMARY') {
        summary = child;
        break;
      }
    }
  }
  if (summary) {
    // Batch-edit numbering/status changes are not edit identity. The existing
    // presenters already expose stable path/description spans in their summary.
    const editPath = summary.querySelector('.ptool-batch-path');
    const editDescription = summary.querySelector('.ptool-batch-desc');
    if (editPath || editDescription) {
      return `${editPath?.textContent ?? ''}\u0000${editDescription?.textContent ?? ''}`;
    }
    return summary.textContent?.trim() ?? '';
  }
  return element.getAttribute('href') || element.getAttribute('src')
    || element.querySelector('a[href]')?.getAttribute('href') || '';
}

/** A model round's sibling-program group; Surface and classic batches mark it. */
const PROGRAM_BATCH = '[data-program-batch]';
const BATCHED_OPEN_CARD = `${PROGRAM_BATCH} details.ptc-card[open]`;

/** A presenter that cannot see the batch (a Surface block) opens a handoff as
 * a lone program would. Inside a multi-program batch the head counts it, so a
 * newly mounted card keeps only the batched reveal. Mounting is never a
 * reader choice; retained cards keep theirs. */
function foldBatchedProgramCards(inserted: Node): void {
  if (inserted.nodeType !== 1) return;
  const element = inserted as Element;
  for (const card of [element, ...element.querySelectorAll('details.ptc-card[open]')]) {
    if (card.matches(BATCHED_OPEN_CARD)
        && !programCardOpensItself(card.getAttribute('data-program-attention'), true)) card.removeAttribute('open');
  }
}

function syncElementAttributes(current: Element, next: Element): void {
  const currentClasses = current.classList;
  const nextClasses = next.classList;
  const isDetails = current.tagName === 'DETAILS';

  // Reveal a newly actionable program without replacing its source/focused nodes.
  // Same-attention refreshes retain the reader's fold, including dismissed errors.
  // Inside a multi-program batch a handoff is counted by the batch head instead.
  if (isDetails && next.tagName === 'DETAILS'
      && currentClasses.contains('ptc-card') && nextClasses.contains('ptc-card')) {
    const attention = next.getAttribute('data-program-attention');
    if (attention !== current.getAttribute('data-program-attention')
        && programCardOpensItself(attention, current.closest(PROGRAM_BATCH) !== null)) {
      current.setAttribute('open', '');
    }
  }
  // Read transition state BEFORE patching attributes. When a swarm agent
  // starts running or fails, the presenter's fold default wins (a failure
  // opens itself), unless the reader already chose a fold.
  let swarmReaderChoice = false;
  let presenterOwnsAgentFold = false;
  if (currentClasses.contains('sw-agent') && nextClasses.contains('sw-agent')) {
    const readerOpen = current.getAttribute('data-sw-reader-open');
    swarmReaderChoice = readerOpen === 'true' || readerOpen === 'false';
    if (!swarmReaderChoice) {
      const curStatus = current.getAttribute('data-sw-agent-status') ?? '';
      const nextStatus = next.getAttribute('data-sw-agent-status') ?? '';
      const curActive = curStatus === 'running' || curStatus === 'thinking';
      const nextActive = nextStatus === 'running' || nextStatus === 'thinking';
      const curFailed = curStatus === 'failed' || curStatus === 'error';
      const nextFailed = nextStatus === 'failed' || nextStatus === 'error';
      presenterOwnsAgentFold = (!curActive && nextActive) || (!curFailed && nextFailed);
    }
  }
  // Capture ownership before syncing: gaining data-collapsible is a new
  // control with presenter defaults, not a prior reader choice.
  const wasCollapsible = current.hasAttribute('data-collapsible')
    && next.hasAttribute('data-collapsible');
  const isCmdBlock = currentClasses.contains('ptool-cmd-block')
    && nextClasses.contains('ptool-cmd-block');
  const sameCommandPhase = isCmdBlock
    && currentClasses.contains('ptool-cmd-running') === nextClasses.contains('ptool-cmd-running');
  let keepCmdOpen = false;
  let keepOutputOpen = false;
  if (sameCommandPhase) {
    keepCmdOpen = current.hasAttribute('data-cmd-key')
      && current.getAttribute('data-cmd-key') === next.getAttribute('data-cmd-key');
    keepOutputOpen = current.hasAttribute('data-output-key')
      && current.getAttribute('data-output-key') === next.getAttribute('data-output-key');
  }
  const commandFold = nextClasses.contains('ptool-cmd-fold');
  const preserveAria = !commandFold && current.hasAttribute('aria-expanded')
    && next.hasAttribute('aria-expanded');
  // Lazily check guidancePending only when `disabled` is actually present on `current`.
  let guidancePending: boolean | null = null;
  const isGuidancePending = (): boolean => {
    if (guidancePending === null) {
      guidancePending = Boolean(
        current.closest('.hg-card.hg-submitting:not(.hg-expired)')
        && next.closest('.hg-card:not(.hg-expired)'),
      );
    }
    return guidancePending;
  };
  const keepAttribute = (name: string): boolean => (
    (name === 'open' && isDetails)
    || name === 'data-action-summary'
    || (name === 'data-sw-reader-open' && swarmReaderChoice)
    || (name === 'aria-expanded' && preserveAria)
    || (name === 'disabled' && current.hasAttribute('disabled') && isGuidancePending())
  );
  const currentAttrs = current.attributes;
  for (let i = currentAttrs.length - 1; i >= 0; i -= 1) {
    const name = currentAttrs[i].name;
    if (name !== 'class' && !keepAttribute(name) && !next.hasAttribute(name)) {
      current.removeAttribute(name);
    }
  }
  const nextAttrs = next.attributes;
  for (let i = 0; i < nextAttrs.length; i += 1) {
    const attr = nextAttrs[i];
    if (attr.name !== 'class' && !keepAttribute(attr.name)
        && current.getAttribute(attr.name) !== attr.value) {
      current.setAttribute(attr.name, attr.value);
    }
  }
  const currentClassAttr = current.getAttribute('class') ?? '';
  const nextClassAttr = next.getAttribute('class') ?? '';
  if (currentClassAttr !== nextClassAttr || currentClasses.length > 0) {
    let needsReaderMerge = keepCmdOpen || keepOutputOpen;
    if (!needsReaderMerge) {
      for (const name of READER_CLASSES) {
        if (currentClasses.contains(name) || nextClasses.contains(name)) {
          needsReaderMerge = true;
          break;
        }
      }
    }
    if (!needsReaderMerge) {
      if (currentClassAttr !== nextClassAttr) {
        if (nextClassAttr) current.setAttribute('class', nextClassAttr);
        else current.removeAttribute('class');
      }
    } else {
      const classes = new Set<string>();
      for (let i = 0; i < nextClasses.length; i += 1) classes.add(nextClasses[i]);
      // Same-phase snapshots must not close a command the reader just opened.
      // Across running/settled transitions (or output removal), the presenter and
      // its existing interaction-key sets remain authoritative: live output is
      // always visible, settled output is folded. Never globally pin output-open.
      for (const name of READER_CLASSES) {
        // Only an existing collapsible owns a reader choice. New controls use the
        // presenter's defaults. Command classes are included only within a phase.
        if (name === 'collapsed' && !wasCollapsible) continue;
        if (name === 'hg-submitting' && (
          !(currentClasses.contains('hg-card') && !currentClasses.contains('hg-expired'))
          || !(nextClasses.contains('hg-card') && !nextClasses.contains('hg-expired'))
        )) continue;
        if (name === 'hg-selected' && (
          !(current.tagName === 'BUTTON' && currentClasses.contains('hg-option-card'))
          || !(next.tagName === 'BUTTON' && nextClasses.contains('hg-option-card'))
        )) continue;
        if (name === 'sw-a-open' && presenterOwnsAgentFold) continue;
        if (currentClasses.contains(name)) classes.add(name);
        else classes.delete(name);
      }
      if (keepCmdOpen) {
        if (currentClasses.contains('cmd-open')) classes.add('cmd-open');
        else classes.delete('cmd-open');
      }
      if (keepOutputOpen) {
        if (currentClasses.contains('output-open')) classes.add('output-open');
        else classes.delete('output-open');
      }
      const className = Array.from(classes).join(' ');
      if (currentClassAttr !== className) {
        if (className) current.setAttribute('class', className);
        else current.removeAttribute('class');
      }
    }
  }

  if (commandFold) {
    const card = current.closest('.ptool-cmd-block');
    const stateClass = nextClasses.contains('ptool-cmd-fold-output')
      ? 'output-open' : 'cmd-open';
    if (card) current.setAttribute('aria-expanded', String(card.classList.contains(stateClass)));
  }
}

function reconcileNode(current: Node, next: Node, depth: number, explicitKey: boolean): void {
  if (current.nodeType === 3 || current.nodeType === 8) {
    if (current.nodeValue !== next.nodeValue) current.nodeValue = next.nodeValue;
    return;
  }
  if (current.nodeType !== 1) return;
  const currentEl = current as Element;
  const nextEl = next as Element;
  // Short-circuit unchanged leaf elements and explicitly-keyed card items
  // (depth > 0), skipping outer container wrappers so unchanged subtrees bail
  // in O(1) without O(D * N) redundant top-down isEqualNode sweeps.
  if (depth > 0
      && (explicitKey || (!currentEl.firstElementChild && !nextEl.firstElementChild))
      && currentEl.isEqualNode(nextEl)) {
    return;
  }
  syncElementAttributes(currentEl, nextEl);
  reconcileChildren(currentEl, nextEl, depth + 1);

  if (currentEl.classList.contains('timer-meta-more')) {
    const expanded = currentEl.parentElement?.querySelector('.timer-meta-val')
      ?.classList.contains('expanded');
    const label = currentEl.getAttribute(expanded ? 'data-less' : 'data-more');
    if (label !== null && currentEl.textContent !== label) currentEl.textContent = label;
  }
}

/** Zero-allocation positional fast path when current and next children already
 * match 1-to-1 in order with identical identities (the common live update case). */
function tryReconcileChildrenInOrder(
  currentParent: ReconciliationParent,
  nextParent: ReconciliationParent,
  depth: number,
): boolean {
  const len = currentParent.childNodes.length;
  if (len !== nextParent.childNodes.length) return false;
  let seenSingleNonExplicit = '';
  let seenNonExplicitSet: Set<string> | null = null;
  let cur = currentParent.firstChild;
  let nxt = nextParent.firstChild;
  while (cur && nxt) {
    if (cur.nodeType !== nxt.nodeType) return false;
    if (cur.nodeType === 1) {
      const cEl = cur as Element;
      const nEl = nxt as Element;
      if (cEl.tagName !== nEl.tagName || cEl.namespaceURI !== nEl.namespaceURI) return false;
      const cExp = explicitIdentityKey(cEl);
      const nExp = explicitIdentityKey(nEl);
      if (cExp !== nExp) return false;
      if (cEl.attributes.length > 0 || nEl.attributes.length > 0) {
        if (elementControlSignature(cEl) !== elementControlSignature(nEl)) return false;
      }
      if (cExp === null) {
        if (cEl.tagName === 'DETAILS') return false;
        const cCls = firstStructuralClass(cEl);
        const nCls = firstStructuralClass(nEl);
        if (cCls !== nCls) return false;
        // Multiple non-explicit siblings with the same tag+class may require
        // label-based pairing if reordered; fall back to full keyed matching.
        const slot = `${cEl.tagName}\u0000${cCls}`;
        if (!seenSingleNonExplicit) {
          seenSingleNonExplicit = slot;
        } else if (seenNonExplicitSet) {
          if (seenNonExplicitSet.has(slot)) return false;
          seenNonExplicitSet.add(slot);
        } else if (seenSingleNonExplicit === slot) {
          return false;
        } else {
          seenNonExplicitSet = new Set([seenSingleNonExplicit, slot]);
        }
      }
    }
    cur = cur.nextSibling;
    nxt = nxt.nextSibling;
  }
  if (cur || nxt) return false;
  cur = currentParent.firstChild;
  nxt = nextParent.firstChild;
  while (cur && nxt) {
    const isExplicit = cur.nodeType === 1 && explicitIdentityKey(cur as Element) !== null;
    reconcileNode(cur, nxt, depth, isExplicit);
    cur = cur.nextSibling;
    nxt = nxt.nextSibling;
  }
  return true;
}

function reconcileChildren(currentParent: ReconciliationParent, nextParent: ReconciliationParent, depth = 0): void {
  if (!currentParent.firstChild && !nextParent.firstChild) return;
  if (currentParent.childNodes.length === 1 && nextParent.childNodes.length === 1
      && currentParent.firstChild!.nodeType === 3 && nextParent.firstChild!.nodeType === 3) {
    if (currentParent.firstChild!.nodeValue !== nextParent.firstChild!.nodeValue) {
      currentParent.firstChild!.nodeValue = nextParent.firstChild!.nodeValue;
    }
    return;
  }
  if (tryReconcileChildrenInOrder(currentParent, nextParent, depth)) return;
  const currentNodes = Array.from(currentParent.childNodes);
  const nextNodes = Array.from(nextParent.childNodes);
  const currentIdentities = new Array<NodeIdentity>(currentNodes.length);
  const nextIdentities = new Array<NodeIdentity>(nextNodes.length);
  const counts = new Map<string, { current: number; next: number }>();
  for (let i = 0; i < currentNodes.length; i += 1) {
    const identity = nodeIdentity(currentNodes[i]);
    currentIdentities[i] = identity;
    let count = counts.get(identity.family);
    if (!count) {
      count = { current: 1, next: 0 };
      counts.set(identity.family, count);
    } else {
      count.current += 1;
    }
  }
  for (let i = 0; i < nextNodes.length; i += 1) {
    const identity = nodeIdentity(nextNodes[i]);
    nextIdentities[i] = identity;
    let count = counts.get(identity.family);
    if (!count) {
      count = { current: 0, next: 1 };
      counts.set(identity.family, count);
    } else {
      count.next += 1;
    }
  }
  const keyFor = (node: Node, identity: NodeIdentity): string => {
    if (identity.explicit) return identity.family;
    const count = counts.get(identity.family)!;
    // Unique structural slots can update their label/count. Repeated legacy
    // disclosures need semantic labels so an insertion cannot steal state.
    // Indistinguishable duplicate keys pair by occurrence, never last wins.
    return count.current > 1 || count.next > 1
      ? `${identity.family}\u0000L\u0000${nodeLabel(node)}`
      : identity.family;
  };
  const byKey = new Map<string, { nodes: Node[]; used: number }>();
  for (let i = 0; i < currentNodes.length; i += 1) {
    const current = currentNodes[i];
    const key = keyFor(current, currentIdentities[i]);
    let queue = byKey.get(key);
    if (!queue) {
      queue = { nodes: [current], used: 0 };
      byKey.set(key, queue);
    } else {
      queue.nodes.push(current);
    }
  }
  const movable = currentParent as MovableParent;
  const moveBefore = movable.moveBefore;
  for (let index = 0; index < nextNodes.length; index += 1) {
    const next = nextNodes[index];
    const nextIdentity = nextIdentities[index];
    const queue = byKey.get(keyFor(next, nextIdentity));
    const current = queue && queue.used < queue.nodes.length ? queue.nodes[queue.used++] : undefined;
    const retained = current ?? next.cloneNode(true);
    if (current) reconcileNode(current, next, depth, nextIdentity.explicit);
    const atIndex = currentParent.childNodes[index] ?? null;
    if (retained !== atIndex) {
      // New Chromium supports a state-preserving move. Other browsers use
      // insertBefore plus the call-scoped focus/selection/scroll snapshot.
      if (moveBefore && retained.parentNode === currentParent
          && retained.isConnected) moveBefore.call(currentParent, retained, atIndex);
      else currentParent.insertBefore(retained, atIndex);
    }
    if (!current) foldBatchedProgramCards(retained);
  }
  for (const queue of byKey.values()) {
    for (let index = queue.used; index < queue.nodes.length; index += 1) {
      currentParent.removeChild(queue.nodes[index]);
    }
  }
}

/* Root of the synchronous render whose reader state is preserved as a whole;
 * set and cleared within one preserveReaderState call. */
let readerStateRoot: Node | null = null;

/**
 * One focus/selection snapshot around a synchronous render, taken before its
 * first DOM write, instead of one per moved node. Chromium answers a Selection
 * read after a DOM write with a forced style recalculation (`rangeCount`
 * computes the visible selection), so per-move snapshots recalculated style
 * once per moved block: 425 ms instead of 20 ms for 31 blocks on a
 * 6,000-element page (docs/TURN_RENDERING_PERFORMANCE.md).
 */
export function preserveReaderState(root: HTMLElement, render: () => void): void {
  if (readerStateRoot?.contains(root)) {
    render();
    return;
  }
  const restore = captureReaderState(root, false);
  const enclosing = readerStateRoot;
  readerStateRoot = root;
  try {
    render();
  } finally {
    readerStateRoot = enclosing;
    restore();
  }
}

/** A synchronous DOM transaction, not a second browser-state authority. */
function captureReaderState(
  root: HTMLElement,
  preserveScroll = true,
  preserveFocusSelection = true,
): () => void {
  // A new or detached subtree cannot own the document's focus or selection.
  // Reading Selection.anchorNode/scroll offsets here flushed layout between
  // every newly inserted tool card on conversation switch.
  if (!root.isConnected || !root.hasChildNodes()) return () => {};
  const document = root.ownerDocument;
  let focused: HTMLElement | null = null;
  let input: HTMLInputElement | HTMLTextAreaElement | null = null;
  let inputSelection: { start: number; end: number; direction: 'forward' | 'backward' | 'none'; value: string } | null = null;
  let selection: Selection | null = null;
  let selected: { anchor: Node; focus: Node; anchorOffset: number; focusOffset: number; text: string } | null = null;
  if (preserveFocusSelection) {
    const active = document.activeElement;
    focused = active && root.contains(active) ? active as HTMLElement : null;
    input = focused && (focused.tagName === 'INPUT' || focused.tagName === 'TEXTAREA')
      ? focused as HTMLInputElement | HTMLTextAreaElement : null;
    inputSelection = input && input.selectionStart !== null ? {
      start: input.selectionStart, end: input.selectionEnd!, direction: input.selectionDirection!,
      value: input.value,
    } : null;
    selection = document.getSelection();
    const anchor = selection?.anchorNode ?? null;
    const focus = selection?.focusNode ?? null;
    selected = anchor && focus && (root.contains(anchor) || root.contains(focus)) ? {
      anchor, focus, anchorOffset: selection!.anchorOffset, focusOffset: selection!.focusOffset,
      text: selection!.toString(),
    } : null;
  }
  const scrolled: Array<{ element: HTMLElement; top: number; left: number }> = [];
  if (preserveScroll) {
    // Only inspect elements that actually received a passive capture `scroll`
    // event (or called noteScrolledElement). Reading scrollTop/scrollLeft on
    // unscrolled roots or <pre>/<textarea> leaves forces a synchronous layout
    // flush on every single reconciled card during streaming and switching.
    const tracked = ensureScrollTracker(document);
    if (tracked.size > 0) {
      let seen: Set<HTMLElement> | null = null;
      const record = (element: HTMLElement): void => {
        const top = element.scrollTop;
        const left = element.scrollLeft;
        if (top !== 0 || left !== 0) {
          if (!seen) seen = new Set<HTMLElement>();
          if (!seen.has(element)) {
            seen.add(element);
            scrolled.push({ element, top, left });
          }
        }
      };
      for (const element of tracked) {
        if (!element.isConnected) {
          tracked.delete(element);
          continue;
        }
        if (element === root || root.contains(element)) record(element);
      }
    }
  }
  if (!focused && !selected && scrolled.length === 0) return () => {};
  return () => {
    if (focused && root.contains(focused)) {
      // Return focus a move dropped; never undo a render that moved it on purpose.
      const current = document.activeElement;
      if (current !== focused && (!current || current === document.body)) focused.focus({ preventScroll: true });
      if (input && inputSelection && input.value === inputSelection.value) {
        if (input.selectionStart !== inputSelection.start || input.selectionEnd !== inputSelection.end
            || input.selectionDirection !== inputSelection.direction) {
          input.setSelectionRange(inputSelection.start, inputSelection.end, inputSelection.direction);
        }
      }
    }
    if (selection && selected && selected.anchor.isConnected && selected.focus.isConnected
        && selected.anchorOffset <= (selected.anchor.nodeType === 3
          ? selected.anchor.textContent!.length : selected.anchor.childNodes.length)
        && selected.focusOffset <= (selected.focus.nodeType === 3
          ? selected.focus.textContent!.length : selected.focus.childNodes.length)
        && (selection.anchorNode !== selected.anchor || selection.focusNode !== selected.focus
          || selection.anchorOffset !== selected.anchorOffset || selection.focusOffset !== selected.focusOffset)) {
      // Appending to an endpoint text node may clear a still-valid selection.
      // Validate the entire selected range, not the entire endpoint nodes;
      // this also refuses to select removed/revised middle output.
      const range = document.createRange();
      range.setStart(selected.anchor, selected.anchorOffset);
      range.setEnd(selected.focus, selected.focusOffset);
      if (range.collapsed && selected.anchor !== selected.focus) {
        range.setStart(selected.focus, selected.focusOffset);
        range.setEnd(selected.anchor, selected.anchorOffset);
      } else if (range.collapsed && selected.anchorOffset > selected.focusOffset) {
        range.setStart(selected.focus, selected.focusOffset);
        range.setEnd(selected.anchor, selected.anchorOffset);
      }
      if (range.toString() === selected.text) {
        selection.setBaseAndExtent(selected.anchor, selected.anchorOffset, selected.focus, selected.focusOffset);
      }
    }
    for (let i = 0; i < scrolled.length; i += 1) {
      const { element, top, left } = scrolled[i];
      if (root.contains(element)) {
        if (element.scrollTop !== top) element.scrollTop = top;
        if (element.scrollLeft !== left) element.scrollLeft = left;
      }
    }
  };
}

/** Protect retained Surface ancestors as well as the rich leaves themselves. */
export function moveRetainedNodeBefore(
  parent: HTMLElement, node: HTMLElement, before: Node | null,
): void {
  const movable = parent as MovableParent;
  const nativeMove = node.parentNode === parent && node.isConnected
    ? movable.moveBefore : undefined;
  // Native moves retain descendant scroll offsets, but Chromium may clear
  // selection. Keep that transaction without scanning every descendant's
  // layout; insertBefore and content edits still need the full scroll guard.
  // A native move inside a preserved render is covered by its one snapshot.
  const coveredFocusSelection = readerStateRoot?.contains(node) === true;
  const covered = nativeMove !== undefined && coveredFocusSelection;
  const restore = node.isConnected && !covered
    ? captureReaderState(node, !nativeMove, !coveredFocusSelection) : null;
  try {
    if (nativeMove) {
      nativeMove.call(parent, node, before);
    } else {
      parent.insertBefore(node, before);
    }
  } finally {
    restore?.();
  }
}

/** The caller owns render caching and leaf teardown; no nodes escape this call. */
export function reconcileRichCardHtml(root: HTMLElement, safeHtml: string): void {
  const template = root.ownerDocument.createElement('template');
  template.innerHTML = safeHtml;
  const coveredFocusSelection = readerStateRoot?.contains(root) === true;
  const restore = captureReaderState(root, true, !coveredFocusSelection);
  reconcileChildren(root, template.content);
  restore();
}
