/**
 * Pure HTML presentation for settled tool results.
 *
 * Responsibility: render compaction visibility, write/edit diffs, batch-edit
 * summaries, and the bounded generic result viewer from projected tool-round
 * values. Entry points are returned by `createToolResultPresentation`.
 * Dependencies: generated i18n, shared HTML escaping, and the typed write-gate
 * refusal presenter. The caller supplies already-rendered trusted header slots;
 * this owner reads no DOM, browser global, or mutable runtime state.
 */

import { escapeHtmlText } from '../../html-safety';
import { renderSendAgentMessageHtml } from './send-agent-message-presentation';
import { renderToolArtifactHeaderHtml, renderToolArtifactRequestHtml } from './tool-artifact-presentation';
import { toolFailureText } from './tool-failure-presentation';
import { toolEffectOutcome, toolEffectReturned } from './tool-effect-presentation';
import { toolResourceReviewPresentation, type ToolResourceReviewRequest } from './resource-review';
import { renderRepoMapHeaderHtml } from './tool-repo-map-presentation';
import { toolResultSurfacePolicy } from './tool-result-surfaces';
import {
  detectCodeLanguage,
  highlightCodeToHtml,
} from './code-highlight';
import { renderRepairKindsHtml } from './tool-edit-outcome-parsing';
import {
  COMPACTION_LAYER_EXPLANATIONS,
  PAPER_PROPOSAL_SUMMARY_MAX_CHARS,
  PAPER_PROPOSAL_TOOL_NAME,
  RESULT_VIEW_MAX_CHARS,
  authoritativeResultText,
  extractPaperProposalId,
  formatTokenCount,
  positiveFiniteNumber,
  record,
  renderAwaitScopeBadgeHtml,
  stringField,
  type ToolResultHeaderHtml,
  type ToolResultPresentation,
  type ToolResultPresentationDependencies,
  type UnknownRecord,
} from './tool-result-primitives';
import { createWriteResultRenderers } from './tool-write-result-presentation';

export {
  PAPER_PROPOSAL_TOOL_NAME,
  extractPaperProposalId,
  renderLineDiffHtml,
  type ToolResultHeaderHtml,
  type ToolResultPresentation,
  type ToolResultPresentationDependencies,
} from './tool-result-primitives';

export function createToolResultPresentation(
  dependencies: ToolResultPresentationDependencies,
): ToolResultPresentation {
  const { translate, writeGateRefusal } = dependencies;

  function renderCompactionLabelHtml(roundValue: unknown): string {
    const round = record(roundValue);
    const rawLayer = stringField(round, 'compactionLayer').trim();
    if (!rawLayer) return '';
    const layerCssToken = rawLayer.toLowerCase().replace(/[^a-z0-9_-]/g, '-');
    const compactedFromChars = positiveFiniteNumber(round.compactedFromChars);
    const compactedToChars = positiveFiniteNumber(round.compactedToChars);
    // L0/unchanged stamp real pre/post token counts server-side; other
    // layers only carry char deltas, so keep the chars/4 estimate there.
    const useRealTokens = rawLayer === 'L0' || rawLayer === 'unchanged';
    const rawTokens = useRealTokens
      ? positiveFiniteNumber(round.rawToolTokens)
      : null;
    const fromTokens = rawTokens ?? (compactedFromChars
      ? Math.max(1, Math.round(compactedFromChars / 4))
      : null);
    const toTokens = positiveFiniteNumber(round.toolTokens) ?? (
      compactedToChars ? Math.max(1, Math.round(compactedToChars / 4)) : null);
    const reduction = fromTokens && toTokens
      ? `${formatTokenCount(fromTokens)}→${formatTokenCount(toTokens)}`
      : '';
    const explanation = COMPACTION_LAYER_EXPLANATIONS[rawLayer]
      || 'This tool result has been replaced by a placeholder.';
    const title = `Compacted (${rawLayer})${
      reduction ? ` — ${reduction} tokens` : ''
    }\n${explanation}`;
    return `<span class="ptool-compaction-label ptool-compaction-${
      layerCssToken
    }" title="${escapeHtmlText(title)}">`
      + `<span class="ptool-compaction-text">COMPACTED ${
        escapeHtmlText(rawLayer)
      }</span>`
      + (reduction
        ? `<span class="ptool-compaction-delta">${reduction}</span>`
        : '')
      + '</span>';
  }

  const { renderWriteResultHtml } = createWriteResultRenderers({
    translate,
    writeGateRefusal,
    renderCompactionLabelHtml,
  });

  /* Proposal review skeleton: the round header keeps the standard tool-row
   * chrome; the body carries the model-authored summary plus a mount point
   * the proposal-card owner hydrates into per-hunk diffs and decisions. */
  function renderProposalSkeletonHtml(
    round: UnknownRecord,
    header: ToolResultHeaderHtml,
    proposalId: string,
    summary: string,
  ): string {
    const summaryHtml = summary
      ? `<p class="paper-proposal-summary">${escapeHtmlText(summary)}</p>`
      : '';
    return `<details class="ptool-result-block paper-proposal-block" data-rn="${
      escapeHtmlText(round.roundNum)
    }" open>
       <summary class="ptool-line ptool-result-header">
         <span class="ptool-icon">${header.iconHtml}</span>
         ${renderCompactionLabelHtml(round)}
         ${header.rootPillHtml}
         <span class="ptool-text">${header.queryHtml}</span>
         ${header.badgeHtml}
       </summary>
       <div class="ptool-result-body">
         ${summaryHtml}
         <div class="paper-proposal" data-paper-proposal="${
           escapeHtmlText(proposalId)
         }"><p class="paper-proposal-loading">${escapeHtmlText(translate('paperProposal.loading'))}</p></div>
       </div>
     </details>`;
  }

  function renderGenericResultHtml(
    roundValue: unknown,
    _resultMetadataValue: unknown,
    header: ToolResultHeaderHtml,
  ): string {
    const round = record(roundValue);

    const sentMessageHtml = renderSendAgentMessageHtml(
      round, header, translate, renderCompactionLabelHtml(round),
    );
    if (sentMessageHtml) return sentMessageHtml;
    if (!['done', 'completed', 'error', 'failed', 'aborted', 'interrupted', 'unanswerable']
      .includes(stringField(round, 'status'))) return '';
    const deferred = record(round._snapshotToolResult);
    const isDeferred = typeof deferred.preview === 'string' && typeof deferred.chars === 'number';
    const requestHtml = renderToolArtifactRequestHtml(round, translate);
    const failed = ['error', 'failed'].includes(stringField(round, 'status'));
    // Older failure snapshots retained only the first frontend result's content.
    // Canonical result property presence still wins, including explicit empties.
    const legacyResult = failed && Array.isArray(round.results) ? record(round.results[0]) : {};
    const legacyAuthority = Object.prototype.hasOwnProperty.call(legacyResult, 'content')
      ? authoritativeResultText({ result: legacyResult }) : null;
    let authoritative = (isDeferred
      ? { source: 'deferred', text: String(deferred.preview) }
      : authoritativeResultText(round) || legacyAuthority) || (requestHtml || failed ? { source: 'request', text: '' } : null);
    if (!authoritative || (!failed && !isDeferred && !authoritative.text.trim() && !requestHtml)) return '';

    if (stringField(round, 'toolName') === PAPER_PROPOSAL_TOOL_NAME) {
      const proposalId = extractPaperProposalId(authoritative.text);
      if (proposalId) {
        const firstBreak = authoritative.text.indexOf('\n');
        const summary = (firstBreak < 0 ? '' : authoritative.text.slice(firstBreak + 1))
          .trim()
          .slice(0, PAPER_PROPOSAL_SUMMARY_MAX_CHARS);
        return renderProposalSkeletonHtml(round, header, proposalId, summary);
      }
    }

    const awaitScopeBadgeHtml = renderAwaitScopeBadgeHtml(round, translate);
    const effectOutcome = toolEffectOutcome(round.executionEffect, stringField(round, 'status'));
    const { reviews, resultText, move } = isDeferred ? { reviews: [] } : toolResourceReviewPresentation(
      round.toolName, stringField(round, 'status'), round.executionEffect, round.toolContent,
    );
    if (resultText !== undefined) authoritative = { ...authoritative, text: resultText };
    const queryHtml = move
      ? escapeHtmlText(`${move.workspace} · ${move.source} → ${move.destination}`)
      : renderRepoMapHeaderHtml(round, translate) || header.queryHtml;
    const [review] = reviews;
    const grouped = reviews.length > 1;
    // An unknown effect is named by the header chip and explained by the
    // effect notice; a reason line here would only repeat the chip.
    // A returned effect means the tool ran and captured its result: when the
    // prose carries no extractable reason (multiline command output ending
    // in `[exit code: 1]`), inventing "the tool failed" would mislabel a
    // completed execution whose own program reported the error. The folded
    // body is the evidence; the header badge carries the outcome instead.
    const returned = toolEffectReturned(round.executionEffect);
    const failure = grouped ? translate('tool.resourcesRequireApproval') : review ? translate(review.label)
      : failed && effectOutcome === 'not_started'
      ? toolFailureText(authoritative.text, translate('tool.notStartedTip'))
      : failed && effectOutcome ? ''
      : failed && header.failureText ? header.failureText
      : failed && returned ? toolFailureText(authoritative.text,
        renderToolArtifactHeaderHtml(round, translate) ? translate('toolArtifact.failureDetails') : '')
      : failed ? toolFailureText(authoritative.text, translate(
      renderToolArtifactHeaderHtml(round, translate) ? 'toolArtifact.failureDetails' : 'tool.failedTip',
    )) : '';
    const failureHtml = failure
      ? `<span class="ptool-artifact-failure ptool-error-reason"${effectOutcome ? ` data-tool-effect-outcome="${effectOutcome}"` : ''}>${escapeHtmlText(failure)}</span>` : '';
    const hasChoices = reviews.some(item => 'choices' in item);
    const reviewPlan = reviews.map(item => 'request' in item ? item.request : null);
    const fixedReviews = reviewPlan.filter(item => item !== null);
    const reviewButton = (request: ToolResourceReviewRequest | null, accessibleLabel?: string,
      label = translate('devicesPage.change.review')) => {
      const attribute = request ? 'data-tool-resource-review' : 'data-tool-resource-offer-review';
      const continuation = move?.recheck && request?.operation !== 'move_workspace'
        ? ` data-tool-workspace-move-recheck="${escapeHtmlText(JSON.stringify(move.recheck))}"` : '';
      return `<button type="button" class="ui-btn ui-btn--secondary ui-btn--sm" ${attribute}="${escapeHtmlText(JSON.stringify(request ?? reviewPlan))}"${continuation}${accessibleLabel ? ` aria-label="${escapeHtmlText(accessibleLabel)}"` : ''}>${escapeHtmlText(label)}</button>`;
    };
    const groupedLabel = grouped ? translate('tool.resourcesRequireApproval') : undefined;
    const reviewHtml = hasChoices || !fixedReviews.length ? '' : grouped
      ? reviewButton({ operation: 'approve_command_access', changes: fixedReviews }, groupedLabel)
      : reviewButton(fixedReviews[0]);
    const offerControls = hasChoices ? ` data-tool-resource-offer-choices="" data-rn="${escapeHtmlText(round.roundNum)}"` : '';
    const reviewListHtml = grouped || hasChoices ? `<div class="ptool-artifact-request ui-stack ui-stack--bounded ui-stack--tight"${offerControls}>${reviews.map(item => {
      if ('choices' in item) {
        const options = item.choices.map(choice => {
          const label = 'endpoint' in choice ? choice.endpoint : translate(choice.label);
          return `<option value="${escapeHtmlText(JSON.stringify(choice.request))}">${escapeHtmlText(label)}</option>`;
        }).join('');
        const prompt = escapeHtmlText(translate(item.prompt));
        return `<template data-tool-resource-offer-field="${escapeHtmlText(item.address)}"><option value="">${prompt}</option>${options}</template>`;
      }
      const { request, label } = item;
      let address: string;
      switch (request.operation) {
        case 'enable_workspace_execution': address = request.workspace; break;
        case 'share_named_service':
        case 'extend_named_service_access': address = request.service_id; break;
        case 'share_public_page':
        case 'share_public_page_from_site':
        case 'set_public_web_audience': address = request.endpoint; break;
      }
      const reason = translate(label);
      return `<div>${escapeHtmlText(reason)} <code>${escapeHtmlText(address)}</code></div>`;
    }).join('')}${hasChoices ? `<div>${reviewButton(null, groupedLabel)}</div>` : ''}</div>` : '';
    const closingHtml = `</details>${reviewListHtml}`;
    const openingHtml = `<details class="ptool-result-block"${failed ? ' data-tool-failure-evidence="collapsed"' : ''}${isDeferred ? ' data-lazy-tool-result=""' : ''} data-tool-result-authority="${
      authoritative.source
    }" data-rn="${escapeHtmlText(round.roundNum)}">
       <summary class="ptool-line ptool-result-header">
         <span class="ptool-icon">${header.iconHtml}</span>
         ${renderCompactionLabelHtml(round)}
         ${header.rootPillHtml}
         <span class="ptool-text">${queryHtml}${failureHtml}</span>
         ${header.repairedBadgeHtml || ''}
         ${header.badgeHtml}
         ${awaitScopeBadgeHtml}
         ${reviewHtml}
         ${move?.request ? reviewButton(move.request, undefined, translate('devicesPage.change.moveWorkspace')) : ''}
         ${header.rightControlsHtml || ''}
       </summary>${requestHtml}`;
    // The mounted renderer requests a summary-only first paint. Avoid JSON
    // parsing/highlighting and large DOM bodies until the reader opens it.
    // Snapshot references retain their existing transport-owned preview path.
    if (round._deferToolResultBody === true && !isDeferred) {
      return `${openingHtml}<div class="ptool-result-body" data-deferred-tool-body=""></div>${closingHtml}`;
    }

    if (!authoritative.text.trim() && !isDeferred) {
      return `${openingHtml}${closingHtml}`;
    }

    const reportPolicy = toolResultSurfacePolicy(round.toolName);
    if (!isDeferred && reportPolicy.frontendFormat === 'report'
        && !authoritative.text.trimStart().startsWith('{')
        && !authoritative.text.trimStart().startsWith('[')
        && dependencies.renderMarkdown) {
      const truncated = authoritative.text.length > RESULT_VIEW_MAX_CHARS;
      const shown = authoritative.text.slice(0, RESULT_VIEW_MAX_CHARS);
      let html: string;
      try { html = dependencies.renderMarkdown(shown); }
      catch { html = escapeHtmlText(shown); }
      return `${openingHtml}<div class="ptool-result-body md-content">${html}${truncated
        ? `<div class="ptool-result-trunc">${escapeHtmlText(translate('tool.resultTruncated',
          { n: RESULT_VIEW_MAX_CHARS.toLocaleString() }))}</div>` : ''}</div>${closingHtml}`;
    }

    let shown = authoritative.text.replace(/\s+$/, '');
    let isJson = false;
    if (shown.length <= 200_000) {
      const firstCharacter = shown.charAt(0);
      if (firstCharacter === '{' || firstCharacter === '[') {
        try {
          shown = JSON.stringify(JSON.parse(shown), null, 2);
          isJson = true;
        } catch {
          // The prefix resembled JSON; verbatim display remains authoritative.
        }
      }
    }
    const totalChars = isDeferred ? Number(deferred.chars) : shown.length;
    const truncated = !isDeferred && totalChars > RESULT_VIEW_MAX_CHARS;
    if (truncated) shown = shown.slice(0, RESULT_VIEW_MAX_CHARS);
    const lineCount = shown ? shown.split('\n').length : 0;
    const languageLabel = isJson
      ? 'json'
      : (header.toolDisplayLabel || stringField(round, 'toolName') || 'tool')
        .toLowerCase();
    // Highlight only when the language is certain: exact JSON from the
    // pretty-print step above, or a confident detection on the (possibly
    // truncated) body. Verbatim escaped display stays authoritative for
    // everything else — a guessed grammar must never garble tool output.
    const highlightLanguage = isJson
      ? 'json'
      : detectCodeLanguage(shown, stringField(round, 'toolName'));
    const codeHtml = highlightLanguage
      ? highlightCodeToHtml(shown, highlightLanguage)
      : escapeHtmlText(shown);
    const stats = translate('tool.resultStats', {
      lines: lineCount.toLocaleString(),
      chars: totalChars.toLocaleString(),
    });
    const truncationNoteHtml = isDeferred
      ? `<div class="ptool-result-trunc">${escapeHtmlText(translate('tool.resultDeferred'))}</div>`
      : truncated
      ? `<div class="ptool-result-trunc">${escapeHtmlText(translate(
        'tool.resultTruncated',
        { n: RESULT_VIEW_MAX_CHARS.toLocaleString() },
      ))}</div>`
      : '';

    return `${openingHtml}
       <div class="ptool-result-body">
          <pre class="ptool-result-pre"><div class="code-header"><span>${
            escapeHtmlText(languageLabel)
          } · ${escapeHtmlText(stats)}</span><button class="copy-btn" data-tofu-action="copyCode(this)">Copy</button></div><code>${
            codeHtml
          }</code></pre>
         ${truncationNoteHtml}
       </div>
     ${closingHtml}`;
  }

  return Object.freeze({
    renderCompactionLabelHtml,
    renderWriteResultHtml,
    renderGenericResultHtml,
    renderRepairKindsHtml,
  });
}
