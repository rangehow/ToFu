/**
 * Pure HTML renderers for settled write, single-diff, edit-failure, and
 * batch-edit tool results.
 */

import { escapeHtmlText } from '../../html-safety';
import {
  EDIT_ERROR_KINDS,
  EDIT_FAILURE_LIMITS,
  EDIT_FAILURE_TOOL_NAMES,
  knownEditErrorKind,
  parseEditOutcomeBody,
  parseEditOutcomeEntries,
  unwrapEditResultProjection,
  type EditOutcomeEntry,
} from './tool-edit-outcome-parsing';
import {
  EMPTY_RECORD,
  RESULT_VIEW_MAX_CHARS,
  authoritativeResultText,
  parseToolArguments,
  record,
  renderLineDiffHtml,
  renderOperationPillHtml,
  renderWriteCardHtml,
  stringField,
  stripDuplicatePathPrefix,
  type ToolResultHeaderHtml,
  type ToolResultPresentationDependencies,
  type UnknownRecord,
} from './tool-result-primitives';

export type WriteResultRendererDependencies = Readonly<{
  translate: ToolResultPresentationDependencies['translate'];
  writeGateRefusal: ToolResultPresentationDependencies['writeGateRefusal'];
  renderCompactionLabelHtml: (roundValue: unknown) => string;
}>;

export type WriteResultRenderers = Readonly<{
  renderWriteResultHtml(
    roundValue: unknown,
    resultMetadataValue: unknown,
    header: ToolResultHeaderHtml,
  ): string;
}>;

const INLINE_FAILURE_REASON_LIMIT = 110;

export function createWriteResultRenderers(
  dependencies: WriteResultRendererDependencies,
): WriteResultRenderers {
  const { translate, writeGateRefusal, renderCompactionLabelHtml } = dependencies;

  function writeGateNoticeHtml(
    round: UnknownRecord,
    resultMetadata: UnknownRecord,
  ): string {
    return writeGateRefusal.renderNoticeHtml(
      writeGateRefusal.resolveRefusal(round, resultMetadata),
    );
  }

  function renderSingleWriteResultHtml(
    round: UnknownRecord,
    resultMetadata: UnknownRecord,
    header: ToolResultHeaderHtml,
    compactionLabelHtml: string,
  ): string {
    if (stringField(round, 'toolName') !== 'write_file') return '';
    const result = authoritativeResultText(round);
    const failed = resultMetadata.writeOk === false
      || ['error', 'rejected', 'aborted', 'unanswerable'].includes(
        stringField(round, 'status'))
      || Boolean(result?.text.startsWith('Write failed:'));
    if (failed) {
      const reason = (result?.text || translate('tool.failed'))
        .slice(0, RESULT_VIEW_MAX_CHARS);
      return renderWriteCardHtml(
        round, header,
        `<div class="ptool-batch-fail-detail"><code>${escapeHtmlText(reason)}</code></div>`,
        writeGateNoticeHtml(round, resultMetadata), compactionLabelHtml,
        inlineFailureReasonHtml(reason),
      );
    }
    const toolArguments = parseToolArguments(round.toolArgs);
    const content = stringField(toolArguments, 'content');
    if (!content) return '';
    const diffHtml = renderLineDiffHtml('', content);
    if (!diffHtml) return '';
    return renderWriteCardHtml(
      round,
      header,
      diffHtml,
      writeGateNoticeHtml(round, resultMetadata),
      compactionLabelHtml,
    );
  }

  function renderSingleDiffResultHtml(
    round: UnknownRecord,
    resultMetadata: UnknownRecord,
    header: ToolResultHeaderHtml,
    compactionLabelHtml: string,
  ): string {
    if (Array.isArray(resultMetadata.editSummaries)) return '';
    const toolName = stringField(round, 'toolName');
    if (toolName !== 'apply_diff' && toolName !== 'insert_content') return '';
    const toolArguments = parseToolArguments(round.toolArgs);
    if (!toolArguments) return '';
    const search = stringField(toolArguments, 'search');
    const anchor = stringField(toolArguments, 'anchor');
    if (!search && !anchor) return '';
    const isInsert = !search && Boolean(anchor);
    const content = stringField(toolArguments, 'content');
    const position = stringField(toolArguments, 'position');
    const oldText = search || anchor;
    const newText = isInsert
      ? `${position === 'before' ? `${content}\n` : ''}${anchor}${
        position !== 'before' ? `\n${content}` : ''
      }`
      : stringField(toolArguments, 'replace');
    const diffHtml = renderLineDiffHtml(oldText, newText);
    if (!diffHtml) return '';
    return renderWriteCardHtml(
      round,
      header,
      diffHtml,
      writeGateNoticeHtml(round, resultMetadata),
      compactionLabelHtml,
    );
  }

  /* A gate/executor refusal used to hide inside the collapsed <details> of
     the failed edit, so a rejected edit_file looked identical to a running
     one until expanded. Render a one-line truncation directly on the failed
     row's summary line — the batch header shows counts only. The full text
     stays in the title tooltip and the expanded detail block. */
  function inlineFailureReasonHtml(reason: string): string {
    const oneLine = reason.replace(/\s+/g, ' ').trim();
    if (!oneLine) return '';
    const shown = oneLine.length > INLINE_FAILURE_REASON_LIMIT
      ? `${oneLine.slice(0, INLINE_FAILURE_REASON_LIMIT)}…`
      : oneLine;
    return `<span class="ptool-batch-fail-reason" title="${
      escapeHtmlText(oneLine)
    }">${escapeHtmlText(shown)}</span>`;
  }

  function renderEditErrorKindChipHtml(kind: string): string {
    if (!kind) return '';
    const descriptor = EDIT_ERROR_KINDS[kind];
    const title = `${kind}\n${descriptor.explanation}`;
    return `<span class="ptool-edit-kind ${descriptor.className}" title="${
      escapeHtmlText(title)
    }">${escapeHtmlText(kind)}</span>`;
  }

  /* Compact failure disclosure for a SETTLED-failed batch-edit round
     (status error/rejected/…). The generic error row dumps the whole
     model-facing log inline; this card renders one row per edit — status
     icon, operation pill, target, per-kind chip, and a one-line truncated
     reason — with the full reason on the row tooltip and in the expanded
     detail block. Done-status partial failures keep the batch-diff card. */
  function renderEditFailureCardHtml(
    round: UnknownRecord,
    resultMetadata: UnknownRecord,
    header: ToolResultHeaderHtml,
    compactionLabelHtml: string,
  ): string {
    const toolName = stringField(round, 'toolName');
    if (!EDIT_FAILURE_TOOL_NAMES.has(toolName)) return '';
    if (
      !['error', 'rejected', 'aborted', 'unanswerable'].includes(
        stringField(round, 'status'))
    ) {
      return '';
    }

    const authoritative = authoritativeResultText(round);
    const deferred = record(round._snapshotToolResult);
    const isDeferred = typeof deferred.preview === 'string' && typeof deferred.chars === 'number';
    const unwrapped = unwrapEditResultProjection(authoritative?.text
      ?? (isDeferred ? String(deferred.preview) : ''));
    const parseSource = unwrapped.trim();
    const entries = parseEditOutcomeEntries(parseSource);
    // A gate/whole-call failure has no [N] outcome lines. Empty metadata
    // rows must not suppress that retained error or produce empty folds.
    let wholeCallKind = '';
    let wholeCallReason = entries.length ? '' : parseSource;
    const singleMatch = wholeCallReason.match(
      /^(?:Diff|Insert|Write) failed(?:\s+\[([a-z][a-z0-9-]*)\])?:\s*([\s\S]*)$/,
    );
    if (singleMatch) {
      wholeCallKind = knownEditErrorKind(singleMatch[1] || '');
      wholeCallReason = singleMatch[2].trim();
    }
    const unavailableReason = translate(isDeferred
      ? 'tool.resultDeferred' : 'tool.editFailureUnavailable');
    // A rendered gate notice already explains the failed call above;
    // repeating "details were not retained" in every row adds no evidence.
    const gateNoticeHtml = writeGateNoticeHtml(round, resultMetadata);

    const editSummaries = Array.isArray(resultMetadata.editSummaries)
      ? resultMetadata.editSummaries.map(record)
      : [];

    // A compacted round loses its raw outcome text; the handler-stamped
    // per-edit metadata still carries target/status/detail for every edit.
    // The metadata detail line reuses the same ``path [op] [kind]: message``
    // shape, so it parses through the same body splitter.
    const fallbackEntries: EditOutcomeEntry[] = editSummaries.map(
      (summary, index) => {
        const parsed = parseEditOutcomeBody(stringField(summary, 'detail'));
        return Object.freeze({
          index: index + 1,
          ok: stringField(summary, 'status') !== 'fail',
          path: parsed.path || stringField(summary, 'path'),
          operation: parsed.operation || stringField(summary, 'operation'),
          kind: parsed.kind || (stringField(summary, 'status') === 'fail' ? wholeCallKind : ''),
          message: (parsed.message || (stringField(summary, 'status') === 'fail'
            ? wholeCallReason || (gateNoticeHtml ? '' : unavailableReason) : ''))
            .slice(0, EDIT_FAILURE_LIMITS.tooltipChars),
        });
      },
    );
    const rows = entries.length
      ? entries
      : fallbackEntries.slice(0, EDIT_FAILURE_LIMITS.rows);

    // Fail closed: a failed verdict with no parseable outcome and no metadata
    // still renders one honest row — never the fake applied-diff of the
    // settled lanes below. Single-edit tools report one unprefixed
    // ``Diff/Insert failed [kind]: message`` line; surface its kind chip and
    // target path too.
    if (!rows.length) {
      rows.push(Object.freeze({
        index: 1,
        ok: false,
        path: stringField(parseToolArguments(round.toolArgs), 'path'),
        operation: '',
        kind: wholeCallKind,
        message: (wholeCallReason || (gateNoticeHtml ? '' : unavailableReason))
          .slice(0, EDIT_FAILURE_LIMITS.tooltipChars),
      }));
    }

    const isMultiFile = rows.some(
      (row) => row.path && row.path !== rows[0].path,
    );

    const rowsHtml = rows.map((row) => {
      const summary = editSummaries[row.index - 1] || EMPTY_RECORD;
      const fullPath = row.path || stringField(summary, 'path');
      const basename = fullPath
        ? fullPath.split('/').filter(Boolean).pop() || fullPath
        : '';
      const rawDescription = stripDuplicatePathPrefix(
        stringField(summary, 'description'),
        fullPath,
      );
      const description = rawDescription || basename || `Edit ${row.index}`;
      const pathHtml = isMultiFile && basename
        ? `<span class="ptool-batch-path" title="${
          escapeHtmlText(fullPath)
        }">${escapeHtmlText(basename)}</span>`
        : '';
      const operationPillHtml = renderOperationPillHtml(
        row.operation || stringField(summary, 'operation'),
      );

      if (row.ok) {
        const okIconHtml = '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>';
        const okDetailHtml = row.message
          ? `<span class="ptool-edit-ok-detail" title="${
            escapeHtmlText(row.message)
          }">${escapeHtmlText(row.message.split('\n')[0])}</span>`
          : '';
        return `<div class="ptool-batch-done-edit ptool-batch-ok">
          <div class="ptool-batch-done-summary">
            <span class="ptool-batch-status">${okIconHtml}</span>
            <span class="ptool-batch-idx">${row.index}</span>
            ${operationPillHtml}
            <span class="ptool-batch-desc">${escapeHtmlText(description)}</span>
            ${pathHtml}
            ${okDetailHtml}
          </div>
        </div>`;
      }

      const failIconHtml = '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>';
      const outsideWorkspace = summary.outsideWorkspace === true;
      const reason = outsideWorkspace
        ? translate('tool.outsideWorkspaceItem')
        : row.message;
      const shown = reason.length > EDIT_FAILURE_LIMITS.detailChars
        ? `${reason.slice(0, EDIT_FAILURE_LIMITS.detailChars)}…`
        : reason;
      const detailHtml = shown
        ? `<div class="ptool-batch-fail-detail"><code>${
          escapeHtmlText(shown)
        }</code></div>`
        : '';
      return `<details class="ptool-batch-done-edit ptool-batch-fail">
        <summary class="ptool-batch-done-summary">
          <span class="ptool-batch-status">${failIconHtml}</span>
          <span class="ptool-batch-idx">${row.index}</span>
          ${operationPillHtml}
          <span class="ptool-batch-desc">${escapeHtmlText(description)}</span>
          ${pathHtml}
          ${outsideWorkspace ? '' : renderEditErrorKindChipHtml(row.kind)}
          ${outsideWorkspace ? '' : inlineFailureReasonHtml(reason)}
        </summary>
        ${detailHtml}
      </details>`;
    }).join('');

    return `<details class="ptool-batch-done-block"${isDeferred ? ' data-lazy-tool-result=""' : ''} data-rn="${
      escapeHtmlText(round.roundNum)
    }">
         <summary class="ptool-line ptool-batch-done-header">
           <span class="ptool-icon">${header.iconHtml}</span>
           ${compactionLabelHtml}
           ${header.rootPillHtml}
           <span class="ptool-text">${header.queryHtml}</span>
           ${header.badgeHtml}
         </summary>${gateNoticeHtml}
         <div class="ptool-result-body">
           ${isDeferred ? `<p class="ptool-result-trunc">${escapeHtmlText(translate('tool.resultDeferred'))}</p>` : ''}
           <div class="ptool-batch-done-list">${rowsHtml}</div>
         </div>
       </details>`;
  }

  function renderBatchEditResultHtml(
    round: UnknownRecord,
    resultMetadata: UnknownRecord,
    header: ToolResultHeaderHtml,
    compactionLabelHtml: string,
  ): string {
    const toolName = stringField(round, 'toolName');
    const isUnifiedEditTool = toolName === 'edit_file';
    const isBatchEditTool = isUnifiedEditTool
      || toolName === 'apply_diffs'
      || toolName === 'insert_contents';
    const rawSummaries = resultMetadata.editSummaries;
    if (
      !isBatchEditTool
      || !Array.isArray(rawSummaries)
      || rawSummaries.length <= (isUnifiedEditTool ? 0 : 1)
    ) {
      return '';
    }
    const editSummaries = rawSummaries.map(record);
    const toolArguments = parseToolArguments(round.toolArgs);
    const rawParsedEdits = toolArguments?.edits;
    const parsedEdits = Array.isArray(rawParsedEdits)
      ? rawParsedEdits.map(record)
      : null;
    const firstPath = stringField(editSummaries[0], 'path');
    const isMultiFile = editSummaries.some(
      (summary) => stringField(summary, 'path') !== firstPath,
    );

    const deferred = record(round._snapshotToolResult);
    const isDeferred = typeof deferred.preview === 'string' && typeof deferred.chars === 'number';
    // The gate notice above carries the cause; a synthesized "details were not
    // retained" row line would only repeat its absence.
    const gateNoticeHtml = writeGateNoticeHtml(round, resultMetadata);

    // Failed edits carry no diff, but the tool still returned a per-edit
    // `[N] FAIL ...` line to the model. Recover those lines from the
    // authoritative result text so a failed row stays expandable; compacted
    // rounds lose the raw text and fall back to the metadata detail.
    const failureLineByIndex = new Map<number, string>();
    const authoritative = authoritativeResultText(round);
    if (authoritative) {
      for (const entry of parseEditOutcomeEntries(unwrapEditResultProjection(authoritative.text))) {
        if (!entry.ok && !failureLineByIndex.has(entry.index)) {
          failureLineByIndex.set(entry.index, entry.body || entry.message);
        }
      }
    }

    const itemsHtml = editSummaries.map((summary, index) => {
      const failed = stringField(summary, 'status') === 'fail';
      const statusIconHtml = failed
        ? '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>'
        : '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>';
      const statusClassName = failed ? 'ptool-batch-fail' : 'ptool-batch-ok';
      const fullPath = stringField(summary, 'path');
      const rawDescription = stripDuplicatePathPrefix(
        stringField(summary, 'description'),
        fullPath,
      );
      const description = rawDescription || `Edit ${index + 1}`;
      const basename = fullPath
        ? fullPath.split('/').filter(Boolean).pop() || fullPath
        : '';
      const pathHtml = isMultiFile && basename
        ? `<span class="ptool-batch-path" title="${
          escapeHtmlText(fullPath)
        }">${escapeHtmlText(basename)}</span>`
        : '';

      const parsedEdit = parsedEdits?.[index] || EMPTY_RECORD;
      let operationName = stringField(summary, 'operation');
      if (!operationName || operationName === '?') {
        if (toolName === 'apply_diffs') {
          operationName = 'replace';
        } else if (toolName === 'insert_contents') {
          operationName = stringField(parsedEdit, 'position') === 'before'
            ? 'insert_before'
            : 'insert_after';
        }
      }
      const operationPillHtml = renderOperationPillHtml(operationName);

      let diffHtml = '';
      if (!failed && parsedEdits?.[index]) {
        const operation = stringField(parsedEdit, 'operation');
        const search = stringField(parsedEdit, 'search');
        const anchor = stringField(parsedEdit, 'anchor');
        const content = stringField(parsedEdit, 'content');
        const position = stringField(parsedEdit, 'position');
        const isInsert = operation.startsWith('insert_')
          || (!search && Boolean(anchor) && !operation);
        const oldText = search || anchor;
        const insertBefore = operation === 'insert_before'
          || position === 'before';
        const newText = isInsert
          ? `${insertBefore ? `${content}\n` : ''}${anchor}${
            !insertBefore ? `\n${content}` : ''
          }`
          : operation === 'replace'
            ? content
            : stringField(parsedEdit, 'replace');
        if (oldText || newText) {
          diffHtml = renderLineDiffHtml(oldText, newText);
        }
      }

      const returned = failed
        ? failureLineByIndex.get(index + 1) || stringField(summary, 'detail')
          || (gateNoticeHtml
            ? ''
            : translate(isDeferred ? 'tool.resultDeferred' : 'tool.editFailureUnavailable'))
        : '';
      const outsideWorkspace = summary.outsideWorkspace === true;
      let failureHtml = '';
      if (failed) {
        if (outsideWorkspace) {
          failureHtml = `<div class="ptool-batch-fail-detail"><code>${
            escapeHtmlText(translate('tool.outsideWorkspaceItem'))
          }</code></div>`;
        } else if (returned) {
          const shown = returned.length > 2000
            ? `${returned.slice(0, 2000)}…`
            : returned;
          failureHtml = `<div class="ptool-batch-fail-detail"><code>${
            escapeHtmlText(shown)
          }</code></div>`;
        }
      }

      return `<details class="ptool-batch-done-edit ${statusClassName}">
        <summary class="ptool-batch-done-summary">
          <span class="ptool-batch-status">${statusIconHtml}</span>
          <span class="ptool-batch-idx">${index + 1}</span>
          ${operationPillHtml}
          <span class="ptool-batch-desc">${escapeHtmlText(description)}</span>
          ${pathHtml}
          ${outsideWorkspace ? '' : inlineFailureReasonHtml(returned)}
        </summary>
        ${diffHtml}${failureHtml}
      </details>`;
    }).join('');

    return `<details class="ptool-batch-done-block"${isDeferred ? ' data-lazy-tool-result=""' : ''} data-rn="${
      escapeHtmlText(round.roundNum)
    }">
         <summary class="ptool-line ptool-batch-done-header">
           <span class="ptool-icon">${header.iconHtml}</span>
           ${compactionLabelHtml}
           ${header.rootPillHtml}
           <span class="ptool-text">${header.queryHtml}</span>
           ${header.badgeHtml}
         </summary>${gateNoticeHtml}
         <div class="ptool-result-body">
           ${isDeferred ? `<p class="ptool-result-trunc">${escapeHtmlText(translate('tool.resultDeferred'))}</p>` : ''}
           <div class="ptool-batch-done-list">${itemsHtml}</div>
         </div>
       </details>`;
  }

  function renderWriteResultHtml(
    roundValue: unknown,
    resultMetadataValue: unknown,
    header: ToolResultHeaderHtml,
  ): string {
    const round = record(roundValue);
    const resultMetadata = record(resultMetadataValue);
    const compactionLabelHtml = renderCompactionLabelHtml(round);
    return renderEditFailureCardHtml(
      round,
      resultMetadata,
      header,
      compactionLabelHtml,
    ) || renderSingleWriteResultHtml(
      round,
      resultMetadata,
      header,
      compactionLabelHtml,
    ) || renderSingleDiffResultHtml(
      round,
      resultMetadata,
      header,
      compactionLabelHtml,
    ) || renderBatchEditResultHtml(
      round,
      resultMetadata,
      header,
      compactionLabelHtml,
    );
  }

  return Object.freeze({
    renderWriteResultHtml,
  });
}
