/**
 * Prefix reuse for the streaming Markdown hot path.
 *
 * A streaming frame appends to the accumulated source. Reusable leading blocks
 * end at a blank-line boundary outside open code fences, open display math
 * blocks, raw block-level HTML containers, and loose-list / indented-code
 * continuations, and before any reference-capable bracket (uses or definitions
 * whose parsing depends on other blocks).
 *
 * Inline code spans (e.g. `items[0]`), complete inline links/images
 * (`[label](url)`, `[![alt](img)](url)`), and GFM task-list checkboxes
 * (`- [x] `) cannot be retroactively altered by a later reference definition,
 * so they preserve O(tail) prefix reuse on realistic coding-agent answers.
 *
 * Reuse is strictly verified, never assumed: a snapshot seeds a frame only
 * when the raw/escaped variant matches and the new raw source still starts
 * with the exact raw stable prefix. Terminal renders always re-render in full
 * and never read a streaming snapshot, so an approximate streaming frame can
 * never be terminal-frozen.
 * Dependencies: none. No ambient application state.
 */

const FENCE_RE = /^( {0,3})(`{3,}|~{3,})/;
const THEMATIC_BREAK_RE = /^[ \t]*(?:(?:\*[ \t]*){3,}|(?:-[ \t]*){3,}|(?:_[ \t]*){3,})$/;
const LIST_ITEM_RE = /^[ \t]*(?:[-*+]|\d{1,9}[.)])/;
// Treat bare `-`/`*`/`+` or digits at EOF as potential list continuations while streaming char-by-char.
const INDENTED_OR_LIST_CONTINUATION_RE = /^(?:[ \t]+|[-*+]|\d{1,9}(?:[.)]|$))/;
const TASK_CHECKBOX_PREFIX_RE = /^[ \t]*(?:[-*+]|\d{1,9}[.)])[ \t]+\[[ xX]\](?=[ \t]|$)/;
const RAW_BLOCK_HTML_RE =
  /<(?:address|applet|article|aside|blockquote|button|caption|center|d[dlt]|details|dialog|dir|div|fieldset|fig(?:caption|ure)|footer|form|h[1-6]|header|hgroup|hr|li|listing|main|marquee|menu|nav|object|ol|p|plaintext|pre|script|search|section|style|summary|t[dh]|table|template|textarea|ul|xmp)(?![\w:-])/i;

/** Strip CommonMark inline code spans on one line without breaking escaped backticks. */
function stripInlineCodeSpans(line: string): string {
  if (!line.includes('`')) return line;
  const runs: Array<{ index: number; length: number }> = [];
  for (let i = 0; i < line.length;) {
    if (line[i] !== '`') {
      i += 1;
      continue;
    }
    const start = i;
    while (i < line.length && line[i] === '`') i += 1;
    runs.push({ index: start, length: i - start });
  }
  if (runs.length < 2) return line;
  let result = '';
  let cursor = 0;
  for (let r = 0; r < runs.length; r += 1) {
    const open = runs[r];
    if (open.index < cursor) continue;
    let slashes = 0;
    while (open.index - slashes - 1 >= 0 && line[open.index - slashes - 1] === '\\') slashes += 1;
    const effectiveStart = open.index + (slashes % 2);
    const effectiveLen = open.length - (slashes % 2);
    if (effectiveLen === 0) continue;
    let closeIndex = -1;
    for (let c = r + 1; c < runs.length; c += 1) {
      if (runs[c].length === effectiveLen) {
        closeIndex = c;
        break;
      }
    }
    if (closeIndex >= 0) {
      result += line.slice(cursor, effectiveStart);
      cursor = runs[closeIndex].index + runs[closeIndex].length;
      r = closeIndex;
    }
  }
  return cursor === 0 ? line : result + line.slice(cursor);
}

/**
 * Scan one line (already stripped of inline code spans) and return true when it
 * contains any bracket that could participate in a reference link/image use,
 * reference definition, or footnote. Complete single-line inline links
 * `[label](dest)`, inline images `![alt](dest)`, nested image-in-links
 * `[![alt](img)](dest)`, and leading GFM task checkboxes `- [x] ` are proven
 * self-contained and return false.
 */
function hasReferenceCapableBracket(strippedLine: string): boolean {
  const line = strippedLine.replace(TASK_CHECKBOX_PREFIX_RE, '');
  if (!line.includes('[')) return false;

  const parseInlineDestination = (openParen: number): number => {
    if (line[openParen] !== '(') return -1;
    let depth = 1;
    let i = openParen + 1;
    while (i < line.length && depth > 0) {
      const ch = line[i];
      if (ch === '\\' && i + 1 < line.length) {
        i += 2;
        continue;
      }
      if (ch === '(') depth += 1;
      else if (ch === ')') depth -= 1;
      i += 1;
    }
    return depth === 0 ? i : -1;
  };

  // Match a complete `[label](dest)` starting at `openBracket`, allowing at
  // most self-contained `![alt](img)` spans inside `label` so `[![a](b)](c)`
  // stays reusable without misclassifying `[a][b]` or `[[ref]](c)`.
  const parseInlineLink = (openBracket: number, allowNestedImage: boolean): number => {
    let i = openBracket + 1;
    while (i < line.length) {
      const ch = line[i];
      if (ch === '\\' && i + 1 < line.length) {
        i += 2;
        continue;
      }
      if (ch === '!' && allowNestedImage && line[i + 1] === '[') {
        const nestedEnd = parseInlineLink(i + 1, false);
        if (nestedEnd < 0) return -1;
        i = nestedEnd;
        continue;
      }
      if (ch === '[') return -1;
      if (ch === ']') {
        return parseInlineDestination(i + 1);
      }
      i += 1;
    }
    return -1;
  };

  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (ch === '\\' && i + 1 < line.length) {
      // `\[` is handled as LaTeX display math by prepareMarkdownSource; other
      // escaped characters are literal text.
      if (line[i + 1] === '[') return true;
      i += 1;
      continue;
    }
    if (ch === '[') {
      const end = parseInlineLink(i, true);
      if (end < 0) return true;
      i = end - 1;
    }
  }
  return false;
}

/** Update display-math delimiter nesting (`$$` and `\[`...`\]`) on a non-fence line. */
function updateDisplayMathState(
  strippedLine: string,
  state: '' | '$$' | '\\[',
): '' | '$$' | '\\[' {
  let current = state;
  for (let i = 0; i < strippedLine.length;) {
    if (current === '') {
      if (strippedLine[i] === '\\' && strippedLine[i + 1] === '[') {
        current = '\\[';
        i += 2;
        continue;
      }
      if (strippedLine[i] === '\\' && i + 1 < strippedLine.length) {
        i += 2;
        continue;
      }
      if (strippedLine[i] === '$' && strippedLine[i + 1] === '$') {
        current = '$$';
        i += 2;
        continue;
      }
      i += 1;
    } else if (current === '$$') {
      if (strippedLine[i] === '$' && strippedLine[i + 1] === '$') {
        current = '';
        i += 2;
        continue;
      }
      i += 1;
    } else {
      if (strippedLine[i] === '\\' && strippedLine[i + 1] === ']') {
        current = '';
        i += 2;
        continue;
      }
      i += 1;
    }
  }
  return current;
}

function isListOrIndentedLine(line: string): boolean {
  if (THEMATIC_BREAK_RE.test(line)) return false;
  return INDENTED_OR_LIST_CONTINUATION_RE.test(line);
}

function isListOrIndentedBlockStart(line: string): boolean {
  if (THEMATIC_BREAK_RE.test(line)) return false;
  return line.startsWith('    ') || line.startsWith('\t') || LIST_ITEM_RE.test(line);
}

export interface StreamingPrefixOptions {
  readonly escapeRawHtml?: boolean;
}

/**
 * Character length of the stable leading run of ``text``: every line ending at
 * or before the last closed blank-line boundary outside any fenced code block
 * or display math block. Stops before the first reference-capable bracket or
 * raw block-level HTML tag outside fenced code; a blank line alone does not
 * isolate document-scoped link definitions or loose-list continuations.
 * Returns 0 when no safe boundary exists.
 */
export function findStreamingPrefixEnd(
  text: string,
  options?: StreamingPrefixOptions,
): number {
  if (!text) return 0;
  const escapeRawHtml = Boolean(options?.escapeRawHtml);
  let inFence = false;
  let fenceMarker = '';
  let fenceLength = 0;
  let displayMath: '' | '$$' | '\\[' = '';
  let lastMathLineEnd = -1;
  let boundary = 0;
  let pendingBlankEnd = 0;
  let blockMayContinueAcrossBlank = false;
  let offset = 0;
  while (offset < text.length) {
    const newline = text.indexOf('\n', offset);
    const end = newline < 0 ? text.length : newline;
    let rawLine = text.slice(offset, end);
    if (rawLine.includes('\r')) {
      // Allow standard CRLF line endings while staying conservative on bare CR.
      if (newline >= 0 && rawLine.endsWith('\r') && rawLine.indexOf('\r') === rawLine.length - 1) {
        rawLine = rawLine.slice(0, -1);
      } else {
        return 0;
      }
    }
    const line = rawLine;
    const fence = displayMath === '' ? line.match(FENCE_RE) : null;
    if (fence) {
      const marker = fence[2][0];
      const length = fence[2].length;
      if (!inFence) {
        if (pendingBlankEnd > 0) {
          boundary = pendingBlankEnd;
          pendingBlankEnd = 0;
        }
        inFence = true;
        fenceMarker = marker;
        fenceLength = length;
        blockMayContinueAcrossBlank = false;
      } else if (marker === fenceMarker && length >= fenceLength
          && line.slice(fence[0].length).trim() === '') {
        inFence = false;
      }
    } else if (!inFence) {
      const blank = !line.trim();
      if (blank) {
        // Only an actual newline-terminated blank line closes a block; trailing
        // whitespace at EOF is still open while streaming.
        if (displayMath === '' && newline >= 0) {
          if (blockMayContinueAcrossBlank) {
            pendingBlankEnd = end;
          } else {
            boundary = end;
            pendingBlankEnd = 0;
          }
        }
      } else {
        if (pendingBlankEnd > 0) {
          if (!isListOrIndentedLine(line)) {
            boundary = pendingBlankEnd;
            blockMayContinueAcrossBlank = false;
          }
          pendingBlankEnd = 0;
        }
        const stripped = stripInlineCodeSpans(line);
        const mathBefore = displayMath;
        displayMath = updateDisplayMathState(stripped, displayMath);
        if (mathBefore !== '' || displayMath !== '') {
          // Inside or transitioning display math: never split until closed.
          blockMayContinueAcrossBlank = false;
        } else {
          if (!escapeRawHtml && RAW_BLOCK_HTML_RE.test(stripped)) return boundary;
          if (hasReferenceCapableBracket(stripped)) return boundary;
          // Preserve compatibility with callers passing prepared `\x02MATH` markers.
          if (line.includes('\u0002MATH')) lastMathLineEnd = end;
          if (isListOrIndentedBlockStart(line)) blockMayContinueAcrossBlank = true;
        }
      }
    }
    if (newline < 0) break;
    offset = newline + 1;
  }
  return lastMathLineEnd >= 0 && lastMathLineEnd > boundary ? 0 : boundary;
}

/**
 * Incremental prefix boundary for a tight single-level unordered or ordered list
 * (`- `, `* `, `+ `, or `1. ` / `1) ` at column 0 with no blank lines, nested
 * blocks, raw block HTML, display math, or reference-capable brackets).
 * Returns the list tag, canonical continuation marker, optional `<ol start>`,
 * and byte offset of the last sealed list item (an item immediately followed by
 * another item with the same delimiter that cannot become a thematic break), or
 * null when `text` is not a tight single-level list with a sealed prefix.
 */
export interface StreamingTightListSplit {
  readonly listTag: 'ul' | 'ol';
  readonly marker: string;
  readonly start?: number;
  readonly settledEnd: number;
}

const UNORDERED_ITEM_MARKER_RE = /^([-*+]) /;
const ORDERED_ITEM_MARKER_RE = /^(\d{1,9})([.)]) /;
const NESTED_BLOCK_START_RE = /^(?:[ \t]|#{1,6}(?:[ \t]|$)|>|[-*+](?:[ \t]|$)|\d{1,9}[.)](?:[ \t]|$)|`{3,}|~{3,})/;

export function findStreamingTightListSplit(
  text: string,
  options?: StreamingPrefixOptions & { readonly allowLeadingBlankLines?: boolean },
): StreamingTightListSplit | null {
  if (!text) return null;
  // `findStreamingPrefixEnd` stops at the blank line's `\n`, so `rawTail`
  // commonly begins with leading newline(s) before the list starts. Leading
  // blank lines before item 0 never affect list tightness; inside a continuing
  // list (`allowLeadingBlankLines: false`), any blank line makes the list loose.
  let offset = 0;
  if (options?.allowLeadingBlankLines !== false) {
    while (offset < text.length) {
      if (text[offset] === '\n') { offset += 1; continue; }
      if (text[offset] === '\r' && text[offset + 1] === '\n') { offset += 2; continue; }
      break;
    }
  }
  const firstSlice = text.slice(offset, offset + 12);
  const unorderedMatch = UNORDERED_ITEM_MARKER_RE.exec(firstSlice);
  const orderedMatch = unorderedMatch ? null : ORDERED_ITEM_MARKER_RE.exec(firstSlice);
  if (!unorderedMatch && !orderedMatch) return null;

  const listTag: 'ul' | 'ol' = unorderedMatch ? 'ul' : 'ol';
  const orderedDelimiter = orderedMatch ? orderedMatch[2] : '';
  const marker = unorderedMatch ? `${unorderedMatch[1]} ` : `1${orderedDelimiter} `;
  const start = orderedMatch ? Number(orderedMatch[1]) : undefined;
  const escapeRawHtml = Boolean(options?.escapeRawHtml);
  let itemCount = 0;
  let prevLineEnd = offset;
  let settledEnd = 0;
  while (offset < text.length) {
    const newline = text.indexOf('\n', offset);
    const end = newline < 0 ? text.length : newline;
    let line = text.slice(offset, end);
    if (line.includes('\r')) {
      if (newline >= 0 && line.endsWith('\r') && line.indexOf('\r') === line.length - 1) {
        line = line.slice(0, -1);
      } else {
        return null;
      }
    }
    if (!line.trim()) return null;
    let body: string;
    if (listTag === 'ul') {
      if (!line.startsWith(marker) || THEMATIC_BREAK_RE.test(line)) return null;
      body = line.slice(2);
    } else {
      const m = ORDERED_ITEM_MARKER_RE.exec(line);
      if (!m || m[2] !== orderedDelimiter) return null;
      body = line.slice(m[0].length);
    }
    if (NESTED_BLOCK_START_RE.test(body)) return null;
    const stripped = stripInlineCodeSpans(body);
    if (updateDisplayMathState(stripped, '') !== '') return null;
    if (line.includes('\u0002MATH')) return null;
    if (!escapeRawHtml && RAW_BLOCK_HTML_RE.test(stripped)) return null;
    if (hasReferenceCapableBracket(stripped)) return null;
    // Once item `k` has a non-empty body that cannot turn into a thematic break,
    // item `k - 1` (ending at `prevLineEnd`) is sealed as a standalone tight <li>.
    if (itemCount > 0 && body.length > 0) {
      settledEnd = prevLineEnd;
    }
    itemCount += 1;
    if (newline < 0) break;
    prevLineEnd = newline + 1;
    offset = prevLineEnd;
  }
  return settledEnd > 0 ? { listTag, marker, start, settledEnd } : null;
}

/**
 * Incremental detector for a trailing open fenced code block (column-0 fence of
 * 3+ backticks or tildes followed by an optional clean language info token, `\n`,
 * and unclosed body with no `\r` or NUL bytes). Lets streaming Markdown append
 * escaped code tokens in O(delta) without re-running parser + sanitizer + scratch DOM.
 */
export interface StreamingOpenFence {
  readonly fenceHeaderRaw: string;
  readonly fenceChar: '`' | '~';
  readonly fenceLen: number;
  readonly lang: string;
  readonly body: string;
}

const OPEN_FENCE_LINE_RE = /^(`{3,}|~{3,})[ \t]*([\w+-]*)[ \t]*$/;

export function findStreamingOpenFence(text: string): StreamingOpenFence | null {
  if (!text || text.includes('\r') || text.includes('\u0000')) return null;
  let offset = 0;
  while (offset < text.length && text.charCodeAt(offset) === 10) offset += 1;
  if (offset >= text.length) return null;
  const firstChar = text.charCodeAt(offset);
  if (firstChar !== 96 && firstChar !== 126) return null;
  const headerNl = text.indexOf('\n', offset);
  if (headerNl < 0) return null;
  const headerLine = text.slice(offset, headerNl);
  const match = OPEN_FENCE_LINE_RE.exec(headerLine);
  if (!match) return null;
  const fenceRun = match[1];
  const fenceChar = fenceRun[0] as '`' | '~';
  const fenceLen = fenceRun.length;
  const lang = match[2] || '';
  const bodyStart = headerNl + 1;
  return {
    fenceHeaderRaw: text.slice(0, bodyStart),
    fenceChar,
    fenceLen,
    lang,
    body: text.slice(bodyStart),
  };
}

export interface StreamingPrefixSnapshot {
  readonly escaped: boolean;
  readonly sourcePrefix: string;
  readonly htmlPrefix: string;
}

/** True when ``snapshot`` may seed a frame rendering ``text``: same variant and
 * the new source still extends the exact stable prefix. */
export function streamingPrefixApplies(
  snapshot: StreamingPrefixSnapshot, text: string, escaped: boolean,
): boolean {
  return snapshot.escaped === escaped
    && snapshot.sourcePrefix.length > 0
    && text.startsWith(snapshot.sourcePrefix);
}
