/**
 * Pure syntax & intra-line word-level diff highlighter for rendered edit blocks
 * and the Files Changed Review Drawer.
 *
 * Uses recursive prefix/suffix trimming + Patience unique-anchor LIS (O(N log N)
 * worst case, zero arbitrary size/cutoff thresholds) for both line and word
 * alignment, plus single-pass lexical syntax coloring that preserves raw line
 * text verbatim (`code.textContent === rawLine`).
 */

export type DiffSyntaxKind =
  | 'plain'
  | 'comment'
  | 'string'
  | 'keyword'
  | 'constant'
  | 'entity';

export interface DiffTextSpan {
  readonly text: string;
  readonly syntax: DiffSyntaxKind;
  readonly changed: boolean;
}

export interface DiffRowModel {
  readonly type: 'ctx' | 'del' | 'add';
  readonly oldLineNumber: number | null;
  readonly newLineNumber: number | null;
  readonly rawText: string;
  readonly spans: readonly DiffTextSpan[];
}

export type DiffHunkItem =
  | { readonly kind: 'line'; readonly row: DiffRowModel }
  | { readonly kind: 'fold'; readonly rows: readonly DiffRowModel[] };

/** Standard unified-diff context lines kept around edits (`git diff -U3`). */
const UNIFIED_DIFF_CONTEXT_LINES = 3;

const KEYWORDS = new Set([
  'as', 'async', 'await', 'break', 'case', 'catch', 'class', 'const', 'continue',
  'crate', 'def', 'default', 'delete', 'do', 'elif', 'else', 'enum', 'except',
  'export', 'extends', 'extern', 'finally', 'fn', 'for', 'from', 'function',
  'if', 'impl', 'import', 'in', 'instanceof', 'interface', 'is', 'lambda', 'let',
  'loop', 'match', 'mod', 'move', 'mut', 'new', 'not', 'of', 'or', 'pass',
  'private', 'protected', 'pub', 'public', 'raise', 'readonly', 'ref', 'return',
  'self', 'Self', 'static', 'struct', 'super', 'switch', 'this', 'throw', 'trait',
  'try', 'type', 'typeof', 'unsafe', 'use', 'var', 'void', 'where', 'while',
  'with', 'yield',
]);

const CONSTANTS = new Set([
  'true', 'false', 'null', 'undefined', 'NaN', 'Infinity',
  'True', 'False', 'None', 'Some', 'Ok', 'Err',
]);

function escapeHtml(text: string): string {
  return String(text ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

/** Split a line into semantic tokens (identifiers/numbers, whitespace, or punctuation). */
export function tokenizeDiffLine(line: string): string[] {
  if (!line) return [];
  return line.match(/[A-Za-z0-9_$]+|\s+|[^\sA-Za-z0-9_$]/g) ?? [line];
}

interface SequenceOp<T> {
  readonly type: 'ctx' | 'del' | 'add';
  readonly value: T;
}

/** Longest Increasing Subsequence over matched (oldIdx, newIdx) anchor pairs in O(K log K). */
function longestIncreasingAnchors(
  anchors: readonly [number, number][],
): [number, number][] {
  const n = anchors.length;
  if (n <= 1) return anchors.slice();
  const tails: number[] = [];
  const prev = new Int32Array(n).fill(-1);

  for (let i = 0; i < n; i += 1) {
    const newPos = anchors[i][1];
    let lo = 0;
    let hi = tails.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (anchors[tails[mid]][1] < newPos) lo = mid + 1;
      else hi = mid;
    }
    if (lo > 0) prev[i] = tails[lo - 1];
    tails[lo] = i;
  }

  const out: [number, number][] = [];
  let cursor = tails[tails.length - 1];
  while (cursor !== -1) {
    out.push(anchors[cursor]);
    cursor = prev[cursor];
  }
  out.reverse();
  return out;
}

/**
 * Patience diff with recursive prefix/suffix trimming.
 * Produces deterministic, human-aligned edit scripts in O(N log N) worst case.
 */
function diffSequences(
  oldSeq: readonly string[],
  oldStart: number,
  oldEnd: number,
  newSeq: readonly string[],
  newStart: number,
  newEnd: number,
  out: SequenceOp<string>[],
): void {
  let oStart = oldStart;
  let oEnd = oldEnd;
  let nStart = newStart;
  let nEnd = newEnd;

  // Trim shared prefix
  const prefixStart = oStart;
  while (oStart < oEnd && nStart < nEnd && oldSeq[oStart] === newSeq[nStart]) {
    oStart += 1;
    nStart += 1;
  }
  for (let i = prefixStart; i < oStart; i += 1) {
    out.push({ type: 'ctx', value: oldSeq[i] });
  }

  // Trim shared suffix
  const suffix: string[] = [];
  while (oStart < oEnd && nStart < nEnd && oldSeq[oEnd - 1] === newSeq[nEnd - 1]) {
    oEnd -= 1;
    nEnd -= 1;
    suffix.push(oldSeq[oEnd]);
  }

  if (oStart === oEnd) {
    for (let j = nStart; j < nEnd; j += 1) {
      out.push({ type: 'add', value: newSeq[j] });
    }
  } else if (nStart === nEnd) {
    for (let i = oStart; i < oEnd; i += 1) {
      out.push({ type: 'del', value: oldSeq[i] });
    }
  } else {
    // Locate tokens appearing exactly once in each remaining slice.
    const oldUnique = new Map<string, number>();
    for (let i = oStart; i < oEnd; i += 1) {
      const val = oldSeq[i];
      oldUnique.set(val, oldUnique.has(val) ? -1 : i);
    }
    const newUnique = new Map<string, number>();
    for (let j = nStart; j < nEnd; j += 1) {
      const val = newSeq[j];
      if (!oldUnique.has(val) || oldUnique.get(val) === -1) continue;
      newUnique.set(val, newUnique.has(val) ? -1 : j);
    }

    const rawAnchors: [number, number][] = [];
    for (let i = oStart; i < oEnd; i += 1) {
      const val = oldSeq[i];
      const oIdx = oldUnique.get(val);
      if (oIdx === undefined || oIdx === -1) continue;
      const nIdx = newUnique.get(val);
      if (nIdx === undefined || nIdx === -1) continue;
      rawAnchors.push([oIdx, nIdx]);
    }

    const anchors = longestIncreasingAnchors(rawAnchors);
    if (anchors.length === 0) {
      for (let i = oStart; i < oEnd; i += 1) {
        out.push({ type: 'del', value: oldSeq[i] });
      }
      for (let j = nStart; j < nEnd; j += 1) {
        out.push({ type: 'add', value: newSeq[j] });
      }
    } else {
      let prevO = oStart;
      let prevN = nStart;
      for (const [anchorO, anchorN] of anchors) {
        diffSequences(oldSeq, prevO, anchorO, newSeq, prevN, anchorN, out);
        out.push({ type: 'ctx', value: oldSeq[anchorO] });
        prevO = anchorO + 1;
        prevN = anchorN + 1;
      }
      diffSequences(oldSeq, prevO, oEnd, newSeq, prevN, nEnd, out);
    }
  }

  for (let k = suffix.length - 1; k >= 0; k -= 1) {
    out.push({ type: 'ctx', value: suffix[k] });
  }
}

interface SyntaxSegment {
  readonly start: number;
  readonly end: number;
  readonly syntax: DiffSyntaxKind;
}

/** Single-pass lexical syntax tokenizer that covers every code point of `line`. */
function tokenizeSyntaxSegments(line: string): SyntaxSegment[] {
  const segments: SyntaxSegment[] = [];
  const len = line.length;
  let pos = 0;

  const push = (start: number, end: number, syntax: DiffSyntaxKind): void => {
    if (end <= start) return;
    const prev = segments[segments.length - 1];
    if (prev && prev.syntax === syntax && prev.end === start) {
      segments[segments.length - 1] = { start: prev.start, end, syntax };
      return;
    }
    segments.push({ start, end, syntax });
  };

  while (pos < len) {
    const ch = line[pos];
    const next = pos + 1 < len ? line[pos + 1] : '';

    // Line comments: `// ...` or `# ...` (when at line start or after whitespace)
    if (
      (ch === '/' && next === '/')
      || (ch === '#' && (pos === 0 || /\s/.test(line[pos - 1])))
    ) {
      push(pos, len, 'comment');
      break;
    }

    // Block comment fragment on one line: `/* ... */`
    if (ch === '/' && next === '*') {
      const close = line.indexOf('*/', pos + 2);
      const end = close === -1 ? len : close + 2;
      push(pos, end, 'comment');
      pos = end;
      continue;
    }

    // Quoted strings: "...", '...', `...`
    if (ch === '"' || ch === '\'' || ch === '`') {
      let end = pos + 1;
      while (end < len) {
        if (line[end] === '\\') {
          end += 2;
          continue;
        }
        if (line[end] === ch) {
          end += 1;
          break;
        }
        end += 1;
      }
      push(pos, Math.min(end, len), 'string');
      pos = Math.min(end, len);
      continue;
    }

    // Numeric literals (hex or decimal)
    if (
      (ch >= '0' && ch <= '9')
      && (pos === 0 || !/[A-Za-z0-9_$]/.test(line[pos - 1]))
    ) {
      let end = pos + 1;
      if (ch === '0' && (line[end] === 'x' || line[end] === 'X')) {
        end += 1;
        while (end < len && /[0-9a-fA-F_]/.test(line[end])) end += 1;
      } else {
        while (end < len && /[0-9_.]/.test(line[end])) end += 1;
      }
      push(pos, end, 'constant');
      pos = end;
      continue;
    }

    // Identifiers, keywords, constants, PascalCase types
    if (/[A-Za-z_$]/.test(ch)) {
      let end = pos + 1;
      while (end < len && /[A-Za-z0-9_$]/.test(line[end])) end += 1;
      const word = line.slice(pos, end);
      let kind: DiffSyntaxKind = 'plain';
      if (KEYWORDS.has(word)) kind = 'keyword';
      else if (CONSTANTS.has(word)) kind = 'constant';
      else if (/^[A-Z][A-Za-z0-9_]*$/.test(word) && word.length > 1) kind = 'entity';
      push(pos, end, kind);
      pos = end;
      continue;
    }

    // Plain punctuation / whitespace
    push(pos, pos + 1, 'plain');
    pos += 1;
  }

  return segments;
}

interface ChangeMaskSegment {
  readonly start: number;
  readonly end: number;
  readonly changed: boolean;
}

function buildChangeMask(
  tokens: readonly { text: string; changed: boolean }[],
): ChangeMaskSegment[] {
  const mask: ChangeMaskSegment[] = [];
  let offset = 0;
  for (const token of tokens) {
    const end = offset + token.text.length;
    const prev = mask[mask.length - 1];
    if (prev && prev.changed === token.changed && prev.end === offset) {
      mask[mask.length - 1] = { start: prev.start, end, changed: token.changed };
    } else if (end > offset) {
      mask.push({ start: offset, end, changed: token.changed });
    }
    offset = end;
  }
  return mask;
}

function mergeSyntaxAndMask(
  line: string,
  syntaxSegments: readonly SyntaxSegment[],
  maskSegments: readonly ChangeMaskSegment[] | null,
): DiffTextSpan[] {
  if (!line) return [];
  if (!maskSegments || maskSegments.length === 0) {
    return syntaxSegments.map((seg) => ({
      text: line.slice(seg.start, seg.end),
      syntax: seg.syntax,
      changed: false,
    }));
  }

  const out: DiffTextSpan[] = [];
  let si = 0;
  let mi = 0;
  let cursor = 0;
  while (si < syntaxSegments.length && mi < maskSegments.length) {
    const s = syntaxSegments[si];
    const m = maskSegments[mi];
    const start = Math.max(cursor, s.start, m.start);
    const end = Math.min(s.end, m.end);
    if (end > start) {
      out.push({
        text: line.slice(start, end),
        syntax: s.syntax,
        changed: m.changed,
      });
      cursor = end;
    }
    if (s.end <= m.end) si += 1;
    if (m.end <= s.end) mi += 1;
  }
  return out;
}

function spansToHtml(
  spans: readonly DiffTextSpan[],
  wordClass: 'bdiff-word-del' | 'bdiff-word-add' | null,
): string {
  if (!spans.length) return '';
  let html = '';
  let inMark = false;
  const closeMark = (): void => {
    if (inMark) {
      html += '</mark>';
      inMark = false;
    }
  };
  for (const span of spans) {
    const shouldMark = Boolean(wordClass && span.changed);
    if (shouldMark && !inMark) {
      html += `<mark class="${wordClass}">`;
      inMark = true;
    } else if (!shouldMark && inMark) {
      closeMark();
    }
    const escaped = escapeHtml(span.text);
    html += span.syntax === 'plain'
      ? escaped
      : `<span class="bdiff-tok-${span.syntax}">${escaped}</span>`;
  }
  closeMark();
  return html;
}

/** Syntax-highlight a single line safely (raw text preserved verbatim). */
export function highlightDiffSyntax(rawText: string): string {
  const spans = mergeSyntaxAndMask(rawText, tokenizeSyntaxSegments(rawText), null);
  return spansToHtml(spans, null);
}

/** Build intra-line word-level + syntax-highlighted spans for a deleted/added line pair. */
export function buildWordDiffSpansPair(
  oldLine: string,
  newLine: string,
): { oldSpans: DiffTextSpan[]; newSpans: DiffTextSpan[] } {
  const oldTokens = tokenizeDiffLine(oldLine);
  const newTokens = tokenizeDiffLine(newLine);
  const ops: SequenceOp<string>[] = [];
  diffSequences(oldTokens, 0, oldTokens.length, newTokens, 0, newTokens.length, ops);

  const oldMarked: { text: string; changed: boolean }[] = [];
  const newMarked: { text: string; changed: boolean }[] = [];
  let hasChanged = false;
  let hasShared = false;

  for (const op of ops) {
    if (op.type === 'ctx') {
      oldMarked.push({ text: op.value, changed: false });
      newMarked.push({ text: op.value, changed: false });
      if (op.value.trim()) hasShared = true;
    } else if (op.type === 'del') {
      oldMarked.push({ text: op.value, changed: true });
      hasChanged = true;
    } else {
      newMarked.push({ text: op.value, changed: true });
      hasChanged = true;
    }
  }

  // Only emit intra-line word marks when lines actually share non-whitespace tokens
  // and differ somewhere; completely unrelated lines keep full-line highlight.
  const useWordMask = hasChanged && hasShared;
  const oldMask = useWordMask ? buildChangeMask(oldMarked) : null;
  const newMask = useWordMask ? buildChangeMask(newMarked) : null;

  return {
    oldSpans: mergeSyntaxAndMask(oldLine, tokenizeSyntaxSegments(oldLine), oldMask),
    newSpans: mergeSyntaxAndMask(newLine, tokenizeSyntaxSegments(newLine), newMask),
  };
}

/** Render HTML for an intra-line word-diffed del/add pair. */
export function renderWordDiffPair(
  oldLine: string,
  newLine: string,
): { oldHtml: string; newHtml: string } {
  const { oldSpans, newSpans } = buildWordDiffSpansPair(oldLine, newLine);
  return {
    oldHtml: spansToHtml(oldSpans, 'bdiff-word-del'),
    newHtml: spansToHtml(newSpans, 'bdiff-word-add'),
  };
}

/**
 * Compute structured diff hunks (with word-level spans, syntax classes, line
 * numbers, and collapsible unchanged context folds).
 */
export function buildStructuredDiffHunks(
  oldText: string,
  newText: string,
): { items: DiffHunkItem[]; additions: number; deletions: number } {
  const oldLines = oldText ? oldText.split('\n') : [];
  const newLines = newText ? newText.split('\n') : [];
  if (!oldLines.length && !newLines.length) {
    return { items: [], additions: 0, deletions: 0 };
  }

  const allDeleted = !newLines.length || (newLines.length === 1 && newLines[0] === '');
  const allAdded = !oldLines.length || (oldLines.length === 1 && oldLines[0] === '');

  const rawOps: SequenceOp<string>[] = [];
  if (allDeleted) {
    for (const line of oldLines) rawOps.push({ type: 'del', value: line });
  } else if (allAdded) {
    for (const line of newLines) rawOps.push({ type: 'add', value: line });
  } else {
    diffSequences(oldLines, 0, oldLines.length, newLines, 0, newLines.length, rawOps);
  }

  // Convert line ops into DiffRowModels, pairing adjacent del/add blocks for word-level diff.
  const rows: DiffRowModel[] = [];
  let oldNum = 1;
  let newNum = 1;
  let additions = 0;
  let deletions = 0;

  let i = 0;
  while (i < rawOps.length) {
    if (rawOps[i].type === 'ctx') {
      const text = rawOps[i].value;
      rows.push({
        type: 'ctx',
        oldLineNumber: oldNum,
        newLineNumber: newNum,
        rawText: text,
        spans: mergeSyntaxAndMask(text, tokenizeSyntaxSegments(text), null),
      });
      oldNum += 1;
      newNum += 1;
      i += 1;
      continue;
    }

    const delStart = i;
    while (i < rawOps.length && rawOps[i].type === 'del') i += 1;
    const delEnd = i;
    const addStart = i;
    while (i < rawOps.length && rawOps[i].type === 'add') i += 1;
    const addEnd = i;

    const delCount = delEnd - delStart;
    const addCount = addEnd - addStart;
    const pairCount = Math.min(delCount, addCount);

    const pairedDelSpans: DiffTextSpan[][] = [];
    const pairedAddSpans: DiffTextSpan[][] = [];
    for (let p = 0; p < pairCount; p += 1) {
      const pair = buildWordDiffSpansPair(
        rawOps[delStart + p].value,
        rawOps[addStart + p].value,
      );
      pairedDelSpans.push(pair.oldSpans);
      pairedAddSpans.push(pair.newSpans);
    }

    for (let d = 0; d < delCount; d += 1) {
      const text = rawOps[delStart + d].value;
      rows.push({
        type: 'del',
        oldLineNumber: oldNum,
        newLineNumber: null,
        rawText: text,
        spans: d < pairCount
          ? pairedDelSpans[d]
          : mergeSyntaxAndMask(text, tokenizeSyntaxSegments(text), null),
      });
      oldNum += 1;
      deletions += 1;
    }

    for (let a = 0; a < addCount; a += 1) {
      const text = rawOps[addStart + a].value;
      rows.push({
        type: 'add',
        oldLineNumber: null,
        newLineNumber: newNum,
        rawText: text,
        spans: a < pairCount
          ? pairedAddSpans[a]
          : mergeSyntaxAndMask(text, tokenizeSyntaxSegments(text), null),
      });
      newNum += 1;
      additions += 1;
    }
  }

  // Collapse unchanged context runs while keeping standard 3-line unified-diff context.
  const hasEdits = additions > 0 || deletions > 0;
  const items: DiffHunkItem[] = [];
  let cursor = 0;
  while (cursor < rows.length) {
    if (rows[cursor].type !== 'ctx' || !hasEdits) {
      items.push({ kind: 'line', row: rows[cursor] });
      cursor += 1;
      continue;
    }
    const runStart = cursor;
    while (cursor < rows.length && rows[cursor].type === 'ctx') cursor += 1;
    const run = rows.slice(runStart, cursor);
    const isLeading = runStart === 0;
    const isTrailing = cursor === rows.length;
    const keepHead = isLeading ? 0 : UNIFIED_DIFF_CONTEXT_LINES;
    const keepTail = isTrailing ? 0 : UNIFIED_DIFF_CONTEXT_LINES;
    const hiddenCount = run.length - keepHead - keepTail;

    if (hiddenCount < 2) {
      for (const row of run) items.push({ kind: 'line', row });
      continue;
    }

    for (let k = 0; k < keepHead; k += 1) {
      items.push({ kind: 'line', row: run[k] });
    }
    items.push({
      kind: 'fold',
      rows: run.slice(keepHead, run.length - keepTail),
    });
    for (let k = run.length - keepTail; k < run.length; k += 1) {
      items.push({ kind: 'line', row: run[k] });
    }
  }

  return { items, additions, deletions };
}

function renderDiffRowHtml(row: DiffRowModel): string {
  const sign = row.type === 'del' ? '-' : row.type === 'add' ? '+' : ' ';
  const wordClass = row.type === 'del'
    ? 'bdiff-word-del'
    : row.type === 'add' ? 'bdiff-word-add' : null;
  return `<div class="bdiff-line bdiff-${row.type}">`
    + `<span class="bdiff-sign">${sign}</span>`
    + `<code>${spansToHtml(row.spans, wordClass)}</code></div>`;
}

/**
 * Render an enhanced unified diff HTML block with syntax coloring,
 * intra-line word-level highlights, and collapsible unchanged context hunks.
 */
export function renderEnhancedLineDiffHtml(oldText: string, newText: string): string {
  const { items } = buildStructuredDiffHunks(oldText, newText);
  if (!items.length) return '';
  const body = items.map((item) => {
    if (item.kind === 'line') return renderDiffRowHtml(item.row);
    const count = item.rows.length;
    const folded = item.rows.map(renderDiffRowHtml).join('');
    return '<details class="bdiff-hunk-fold">'
      + `<summary class="bdiff-hunk-toggle">⋯ ${count} unchanged line${count === 1 ? '' : 's'}</summary>`
      + folded
      + '</details>';
  }).join('');
  return `<div class="bdiff-block">${body}</div>`;
}
