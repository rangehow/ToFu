/** Track B: interactive review card for `paper_propose_edits` tool results.
 *
 * The settled tool round renders a pure-HTML skeleton (tool-result-presentation
 * owns that half); this owner hydrates it: fetch the proposal, list each hunk
 * as a bdiff-style diff with a status badge, and decide hunks individually or
 * wholesale. Accept/reject POST through the typed API client, the card updates
 * in place from the authoritative response, and a successful accept nudges
 * the preview rebuild through the same path as the editor save. */
import { apiFailure } from '../../api/errors';
import type {
  PaperDocumentsApi,
  PaperProposalEditV1,
  PaperProposalV1,
} from '../../api/paper-documents';
import type { Translator } from '../../i18n';
import { renderLineDiffHtml } from '../../conversation/presentation/tool-result-presentation';
import { html, nothing, repeat, safeLitRender, unsafeHTML } from './lit-render';

export interface PaperProposalCardDeps {
  api: Pick<PaperDocumentsApi, 'getProposal' | 'acceptProposal' | 'rejectProposal'>;
  tr: Translator;
  /** Successful-accept hook (preview rebuild nudge). */
  onApplied?(): void;
}

const MOUNTED_ATTR = 'data-paper-proposal-mounted';

function proposalStatusText(tr: Translator, status: string): string {
  switch (status) {
    case 'applied': return tr('paperProposal.status.applied');
    case 'partial': return tr('paperProposal.status.partial');
    case 'rejected': return tr('paperProposal.status.rejected');
    case 'failed': return tr('paperProposal.status.failed');
    default: return tr('paperProposal.status.pending');
  }
}

function hunkDiffHtml(edit: PaperProposalEditV1): string {
  return renderLineDiffHtml(edit.search ?? '', edit.replace ?? '');
}

function renderCardBody(
  host: HTMLElement,
  deps: PaperProposalCardDeps,
  proposal: PaperProposalV1,
  decide: (action: 'accept' | 'reject', indexes?: number[]) => void,
  busy = false,
): void {
  const { tr } = deps;
  const hasPending = proposal.edits.some(edit => edit.status === 'pending');
  const edits = proposal.edits.slice(0, 64);
  safeLitRender(
    html`<div class="paper-proposal-head">
        <span class="paper-proposal-title">${tr('paperProposal.title')}</span>
        <span class=${`paper-proposal-status paper-proposal-status-${proposal.status}`}>
          ${proposalStatusText(tr, proposal.status)}
        </span>
        ${hasPending
          ? html`<span class="paper-proposal-actions">
              <button
                type="button"
                class="paper-proposal-button paper-proposal-accept-all"
                ?disabled=${busy}
                @click=${() => decide('accept')}
              >${tr('paperProposal.acceptAll')}</button>
              <button
                type="button"
                class="paper-proposal-button paper-proposal-reject-all"
                ?disabled=${busy}
                @click=${() => decide('reject')}
              >${tr('paperProposal.rejectAll')}</button>
            </span>`
          : nothing}
      </div>
      ${!proposal.edits.length
        ? html`<p class="paper-proposal-empty">${tr('paperProposal.empty')}</p>`
        : nothing}
      <div class="paper-proposal-hunks">
        ${repeat(
          edits,
          edit => edit.index,
          edit => html`<details
            class=${`paper-proposal-hunk paper-proposal-hunk-${edit.status}`}
            data-proposal-index=${String(edit.index)}
          >
            <summary class="ui-disclosure paper-proposal-hunk-summary">
              <span class="paper-proposal-hunk-idx">${String(edit.index + 1)}</span>
              <span class="paper-proposal-hunk-path" title=${edit.path}>${edit.path}</span>
              <span class="paper-proposal-hunk-desc">${edit.description || edit.path}</span>
              <span class=${`paper-proposal-status paper-proposal-status-${edit.status}`}>
                ${proposalStatusText(tr, edit.status)}
              </span>
              ${edit.status === 'pending'
                ? html`<span class="paper-proposal-actions paper-proposal-hunk-actions">
                    <button
                      type="button"
                      class="paper-proposal-button paper-proposal-accept"
                      ?disabled=${busy}
                      @click=${(event: Event) => {
                        event.preventDefault();
                        decide('accept', [edit.index]);
                      }}
                    >${tr('paperProposal.accept')}</button>
                    <button
                      type="button"
                      class="paper-proposal-button paper-proposal-reject"
                      ?disabled=${busy}
                      @click=${(event: Event) => {
                        event.preventDefault();
                        decide('reject', [edit.index]);
                      }}
                    >${tr('paperProposal.reject')}</button>
                  </span>`
                : nothing}
            </summary>
            <div class="paper-proposal-hunk-diff">${unsafeHTML(hunkDiffHtml(edit))}</div>
            ${edit.error
              ? html`<div class="paper-proposal-hunk-error">${edit.error}</div>`
              : nothing}
          </details>`,
        )}
      </div>`,
    host,
  );
}

/** Hydrate one skeleton element (`data-paper-proposal="<id>"`). Idempotent:
 * a mounted host is marked and never fetched twice. */
export async function mountPaperProposalCard(
  host: HTMLElement,
  deps: PaperProposalCardDeps,
): Promise<void> {
  const proposalId = host.dataset.paperProposal ?? '';
  if (!proposalId || host.hasAttribute(MOUNTED_ATTR)) return;
  host.setAttribute(MOUNTED_ATTR, '1');
  const { tr } = deps;
  const fail = (error: unknown): void => {
    if (!host.isConnected) return;
    const notice = document.createElement('p');
    notice.className = 'paper-proposal-error';
    notice.textContent = tr('paperProposal.loadFailed', { message: apiFailure(error).message });
    host.replaceChildren(notice);
  };

  let proposal: PaperProposalV1;
  try {
    proposal = await deps.api.getProposal({ proposal_id: proposalId }, new AbortController().signal);
  } catch (error) {
    fail(error);
    return;
  }
  if (!host.isConnected) return;

  let busy = false;
  const decide = (action: 'accept' | 'reject', indexes?: number[]): void => {
    if (busy) return;
    busy = true;
    host.classList.add('paper-proposal-busy');
    host.querySelectorAll('button').forEach(button => { button.disabled = true; });
    const body = { proposal_id: proposalId, ...(indexes ? { indexes } : {}) };
    const pending = action === 'accept'
      ? deps.api.acceptProposal(body, new AbortController().signal)
      : deps.api.rejectProposal(body, new AbortController().signal);
    void pending
      .then(result => {
        if (!host.isConnected) return;
        renderCardBody(host, deps, result, decide);
        if (action === 'accept') {
          const results = 'results' in result && Array.isArray(result.results)
            ? result.results
            : [];
          const applied = results.some(row => row.ok)
            || result.edits.some(edit => edit.status === 'applied');
          if (applied) deps.onApplied?.();
        }
      })
      .catch(error => {
        if (!host.isConnected) return;
        host.classList.remove('paper-proposal-busy');
        host.querySelectorAll('button').forEach(button => { button.disabled = false; });
        const notice = document.createElement('p');
        notice.className = 'paper-proposal-error';
        notice.textContent = apiFailure(error).message;
        host.append(notice);
        window.setTimeout(() => notice.remove(), 4200);
      })
      .finally(() => { busy = false; });
  };
  renderCardBody(host, deps, proposal, decide);
}

const SKELETON_SELECTOR = `.paper-proposal[data-paper-proposal]:not([${MOUNTED_ATTR}])`;

/** Watch the chat timeline for proposal skeletons and hydrate them as they
 * mount. Returns the teardown. */
export function installPaperProposalObserver(
  deps: PaperProposalCardDeps,
  root: ParentNode = document,
): () => void {
  const mountAll = (scope: ParentNode): void => {
    if (scope instanceof Element && scope.matches(SKELETON_SELECTOR)) {
      void mountPaperProposalCard(scope as HTMLElement, deps);
    }
    scope.querySelectorAll?.(SKELETON_SELECTOR).forEach(element => {
      void mountPaperProposalCard(element as HTMLElement, deps);
    });
  };
  mountAll(root);
  const target = root instanceof Document
    ? (root.body ?? root.documentElement)
    : root;
  if (!target || typeof MutationObserver !== 'function') return () => undefined;
  const observer = new MutationObserver(records => {
    for (const record of records) {
      for (const node of record.addedNodes) {
        if (node.nodeType === 1) mountAll(node as Element);
      }
    }
  });
  observer.observe(target, { childList: true, subtree: true });
  return () => observer.disconnect();
}

/* Re-exported for the skeleton half and for tests; the presentation owner
 * renders this exact attribute contract. */
export const PAPER_PROPOSAL_SELECTOR = SKELETON_SELECTOR;
