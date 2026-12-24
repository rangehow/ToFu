/** Opening a lead deliverable: the one open handler of the classic conversation panel and the studio office.
 *
 * `open` shows the deliverable itself in the current mode: a published file, deck or document in the
 * artifact panel (its file preview and deck viewer), a delivery report as the readable report card
 * (the same `report_to_user` card the conversation shows) in a dialog, a merged Worker result at its
 * Turn. `openSource` is the secondary action: the lead's message that delivered it, scrolled to that
 * exact Turn. Modes differ only in `openTurn` (the studio docks the conversation column first).
 * Entry points: createDeliverableOpener, openConversationTurn.
 * Dependencies: the retained runtime's artifact panel, Turn navigation and markdown services (read
 * through feature-registry bindings, never window globals), ui dialog, and the demand-loaded
 * tool-card presentation for non-completion reports.
 */
import { t } from '../../i18n';
import { createDialog, createButton } from '../../ui';
import { readLiveRuntimeBinding } from '../../feature-registry';
import { deliverableCopy, deliverableTarget, type LeadDeliverable, type LeadDeliverableTurn } from './model';
import '../../styles/application/36-lead-deliverables.css';

export interface DeliverableOpenPorts {
  openArtifact(artifactId: string): void;
  openTurn(conversationId: string, turn: { turnId: string; ordinal?: number }): void;
  markdown(source: string): string;
}

export interface DeliverableOpener {
  /** Show the deliverable itself; false when the item names nothing openable. */
  open(item: LeadDeliverable): boolean;
  /** Go to the lead's message that delivered it; false when that message is unknown. */
  openSource(item: LeadDeliverable): boolean;
}

type OpenAtTurn = (conversationId: string, turn: { turnId: string; ordinal: number }) => Promise<void>;
interface TurnStoreRuntime { ensureRuntimeStore?(conversationId: string): { subscribe(changed: () => void): () => void } }

let pendingReveal: (() => void) | null = null;
/** A Turn without a known ordinal is a recent one: reveal it once the classic Turn store holds it;
 * the subscription ends at the reveal or the next open. */
function revealWhenReady(conversationId: string, turnId: string) {
  const presentation = readLiveRuntimeBinding('ConversationSurfacePresentation') as { revealTurn?(conversation: string, turn: string): boolean } | undefined;
  const turns = readLiveRuntimeBinding('ConversationTurnStore') as TurnStoreRuntime | undefined;
  const reveal = () => Boolean(presentation?.revealTurn?.(conversationId, turnId));
  const store = turns?.ensureRuntimeStore?.(conversationId);
  if (reveal() || !store) return;
  let frame = 0;
  const release = store.subscribe(() => {
    if (frame) return;
    frame = requestAnimationFrame(() => { frame = 0; if (reveal()) stop(); });
  });
  const stop = () => { if (frame) cancelAnimationFrame(frame); release(); if (pendingReveal === stop) pendingReveal = null; };
  pendingReveal = stop;
}

/** Open a conversation in the classic column at one Turn: paged in by ordinal when known, else revealed
 * when it arrives. The studio's "show in the conversation" uses this same owner. */
export function openConversationTurn(conversationId: string, turn: { turnId: string; ordinal?: number } | null): void {
  cancelPendingReveal();
  const openAt = readLiveRuntimeBinding('openConversationAtTurn') as OpenAtTurn | undefined;
  if (turn && typeof turn.ordinal === 'number' && typeof openAt === 'function') {
    void openAt(conversationId, { turnId: turn.turnId, ordinal: turn.ordinal });
    return;
  }
  const load = readLiveRuntimeBinding('loadConversation') as ((id: string) => unknown) | undefined;
  load?.(conversationId);
  if (turn) revealWhenReady(conversationId, turn.turnId);
}

export function cancelPendingReveal(): void { pendingReveal?.(); }

let warmedMarkdownEnsure: (() => unknown) | null = null;

/** Pre-warm the lazy markdown vendor chunk without blocking or rejecting the caller. */
function prewarmMarkdownVendors(): void {
  const ensure = readLiveRuntimeBinding('ensureMarkdownVendors') as (() => unknown) | undefined;
  if (typeof ensure !== 'function' || warmedMarkdownEnsure === ensure) return;
  warmedMarkdownEnsure = ensure;
  try {
    void Promise.resolve(ensure()).catch(() => {
      if (warmedMarkdownEnsure === ensure) warmedMarkdownEnsure = null;
    });
  } catch {
    if (warmedMarkdownEnsure === ensure) warmedMarkdownEnsure = null;
  }
}

/** The classic application's ports; a mode replaces only what it shows differently. */
export function runtimeOpenPorts(overrides: Partial<DeliverableOpenPorts> = {}): DeliverableOpenPorts {
  return {
    openArtifact(artifactId) {
      const artifacts = readLiveRuntimeBinding('Artifacts') as { open?(id: string): unknown } | undefined;
      void artifacts?.open?.(artifactId);
    },
    openTurn: openConversationTurn,
    markdown(source) {
      prewarmMarkdownVendors();
      const render = readLiveRuntimeBinding('renderMarkdown') as ((text: string) => string) | undefined;
      if (typeof render === 'function') return render(source);
      const node = document.createElement('p');
      node.textContent = source;
      return node.outerHTML;
    },
    ...overrides,
  };
}

function reportCard(
  item: LeadDeliverable,
  ports: DeliverableOpenPorts,
): { host: HTMLElement; load?: (isCurrent: () => boolean) => void } {
  const copy = deliverableCopy(item);
  prewarmMarkdownVendors();
  if (item.kind === 'completion') {
    // No report message exists: the task's final progress note, under what it is.
    const host = document.createElement('div');
    host.className = 'lead-deliverable-report lead-deliverable-report--completion';
    const label = document.createElement('p');
    label.className = 'lead-deliverable-report__label';
    label.textContent = t('leadDeliverables.completionNote');
    const body = document.createElement('div');
    body.className = 'md-content';
    body.innerHTML = ports.markdown(copy.summary || t('leadDeliverables.completionEmpty'));
    host.append(label, body);
    return { host };
  }
  const host = document.createElement('div');
  host.className = 'lead-deliverable-report';
  const slot = document.createElement('div');
  const loading = document.createElement('p');
  loading.className = 'lead-deliverable-report__label';
  loading.setAttribute('role', 'status');
  loading.textContent = t('common.loading');
  slot.append(loading);
  host.append(slot);

  const renderFallback = () => {
    const note = document.createElement('p');
    note.className = 'lead-deliverable-report__label';
    note.setAttribute('role', 'alert');
    note.textContent = t('leadDeliverables.error');
    if (!copy.summary) {
      slot.replaceChildren(note);
      return;
    }
    const fallback = document.createElement('div');
    fallback.className = 'md-content';
    try {
      fallback.innerHTML = ports.markdown(copy.summary);
    } catch {
      fallback.textContent = copy.summary;
    }
    slot.replaceChildren(note, fallback);
  };

  return {
    host,
    load(isCurrent) {
      // Load the tool-card registry only when a non-completion report opens so `#/world` boot stays lean.
      void import('../../conversation/ui/tool-cards').then(({ createToolCardPresentation }) => {
        if (!isCurrent()) return;
        const cards = createToolCardPresentation({
          translate: t, markdown: source => ports.markdown(source), conversationTitle: () => undefined,
        });
        const html = cards.renderCardHtml({
          toolName: 'report_to_user', status: 'done', roundNum: 0,
          toolArgs: { title: copy.title, message: copy.summary, kind: item.reportKind || 'delivery' },
          toolContent: JSON.stringify({ conversationId: item.source?.conversationId || '', turnId: item.source?.turnId || '', published: true }),
        }, { iconHtml: '' });
        if (!html) {
          renderFallback();
          return;
        }
        slot.innerHTML = html;
        slot.querySelector('details')?.setAttribute('open', '');
      }).catch(() => {
        if (!isCurrent()) return;
        renderFallback();
      });
    },
  };
}

/** The files a report attached, each opening the file itself. */
function reportFiles(item: LeadDeliverable, open: (artifactId: string) => void): HTMLElement | null {
  if (!item.files?.length) return null;
  const group = document.createElement('ul');
  group.className = 'lead-deliverable-report__files';
  group.setAttribute('role', 'list');
  group.setAttribute('aria-label', t('leadDeliverables.files'));
  for (const file of item.files) {
    const entry = document.createElement('li');
    const chip = createButton({
      label: file.filename, title: file.path || file.filename, variant: 'secondary', size: 'sm', wrap: true,
      onClick: () => open(file.artifactId),
    });
    entry.append(chip);
    group.append(entry);
  }
  return group;
}

export function createDeliverableOpener(ports: DeliverableOpenPorts): DeliverableOpener {
  function openSource(item: LeadDeliverable): boolean {
    if (!item.source) return false;
    ports.openTurn(item.source.conversationId, { turnId: item.source.turnId, ordinal: item.source.ordinal });
    return true;
  }

  let openToken = 0;
  let activeDialog: ReturnType<typeof createDialog> | null = null;

  function showReport(item: LeadDeliverable) {
    const token = ++openToken;
    activeDialog?.close(null);
    const { host, load } = reportCard(item, ports);
    let closed = false;
    const files = reportFiles(item, artifactId => {
      dialog.close(null);
      ports.openArtifact(artifactId);
    });
    if (files) host.append(files);
    const dialog = createDialog({
      title: deliverableCopy(item).title, body: host, appearance: 'reading',
      onClose: () => {
        closed = true;
        if (activeDialog === dialog) activeDialog = null;
      },
      actions: [
        ...(item.kind !== 'completion' ? [{ id: 'share', label: t('publicShare.btnLabel'), variant: 'secondary' as const }] : []),
        ...(item.source ? [{ id: 'source', label: t('leadDeliverables.source'), variant: 'ghost' as const }] : []),
        { id: 'close', label: t('leadDeliverables.close') },
      ],
    });
    activeDialog = dialog;
    dialog.el.classList.add('lead-deliverable-dialog');
    void dialog.open().then(action => {
      if (action === 'source') {
        openSource(item);
      } else if (action === 'share') {
        const copy = deliverableCopy(item);
        void import('../deliverable-public-share').then(mod => mod.publishDeliverablePublicPage(
          item.artifactId
            ? { artifact_id: item.artifactId, title: copy.title, kind: 'report' }
            : { title: copy.title, content: copy.summary || copy.title, format: 'markdown', kind: 'report', summary: copy.summary },
        )).catch((error: unknown) => {
          console.warn('[LeadDeliverables] public share failed:', error);
        });
      }
    }).catch((error: unknown) => {
      console.warn('[LeadDeliverables] report dialog failed:', error);
    });
    load?.(() => token === openToken && !closed && dialog.el.isConnected && dialog.el.open);
  }

  return {
    open(item) {
      const target = deliverableTarget(item);
      if (!target) return false;
      if (target.kind === 'artifact') ports.openArtifact(target.artifactId);
      else if (target.kind === 'report') showReport(target.item);
      else ports.openTurn(target.turn.conversationId, { turnId: target.turn.turnId, ordinal: target.turn.ordinal });
      return true;
    },
    openSource,
  };
}


export type { LeadDeliverableTurn };
