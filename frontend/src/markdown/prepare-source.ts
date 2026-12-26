/** Prepare prose while fenced/inline code stays verbatim and math stays typed.
 * Entry points: prepareMarkdownSource. Dependencies: fences, table-repair. No ambient application state.
 */
import { extractFencedBlocks, upgradeFenceIfNeeded } from './fences';
import { repairTablePipes } from './table-repair';
export interface MarkdownMathFragment { readonly tex: string; readonly display: boolean }

const _CJK_PUNCT_CLASS =
  '[\u3000-\u303F\uFE30-\uFE4F\uFE50-\uFE6B\uFF01-\uFF0F\uFF1A-\uFF20\uFF3B-\uFF40\uFF5B-\uFF65]';
/* A homogeneous delimiter run (spec terminology). We keep runs homogeneous
 * (*+ | _+ | ~+) — do NOT mix, per CommonMark. */
const _EMPH_RUN_CLASS = '(?:\\*+|_+|~+)';
/* "Letter or number" using Unicode property classes — covers Latin, CJK,
 * Greek, digits, etc. but NOT punctuation/whitespace. */
const _LETTER_OR_NUM = '[\\p{L}\\p{N}]';
/* CJK_PUNCT before EMPH_RUN, with a letter immediately AFTER the run.
 * Matches `」**开` but NOT `)**：`. */
const _CJK_FRIENDLY_BEFORE_RE = new RegExp(
  '(' + _CJK_PUNCT_CLASS + ')(' + _EMPH_RUN_CLASS + ')(?=' + _LETTER_OR_NUM + ')', 'gu');
/* Letter before EMPH_RUN, then CJK_PUNCT.  Avoids JS lookbehind (Safari
 * <16.4) by capturing the letter and re-emitting it.  Matches `点**：` but
 * NOT `)**：`. */
const _CJK_FRIENDLY_AFTER_RE = new RegExp(
  '(' + _LETTER_OR_NUM + ')(' + _EMPH_RUN_CLASS + ')(' + _CJK_PUNCT_CLASS + ')', 'gu');

function preprocessCjkEmphasis(text: string): string {
  /* Fast reject: skip unless text contains both a CJK-range char AND a delimiter. */
  if (!/[\u3000-\uFFEF]/.test(text)) return text;
  if (!/[*_~]/.test(text)) return text;
  return text
    .replace(_CJK_FRIENDLY_BEFORE_RE, '$1\u200B$2')
    .replace(_CJK_FRIENDLY_AFTER_RE, '$1$2\u200B$3');
}


function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function choosePlaceholderDelimiters(text: string): { start: string; end: string } {
  if (!text.includes('\x02') && !text.includes('\x03')) {
    return { start: '\x02', end: '\x03' };
  }
  let suffix = 0;
  for (;;) {
    const start = `\uE000TFM${suffix}S`;
    const end = `E${suffix}\uE001`;
    if (!text.includes(start) && !text.includes(end)) {
      return { start, end };
    }
    suffix += 1;
  }
}

export function prepareMarkdownSource(text: string, escapeRawHtml: boolean) {
  const { start: phStart, end: phEnd } = choosePlaceholderDelimiters(text);
  const codeStore: string[] = [];
  let p = extractFencedBlocks(text, codeStore, phStart, phEnd);
  const mathStore: MarkdownMathFragment[] = [];
  /* NOTE: Backtick spans are intentionally NOT inspected for "LaTeX-looking"
   * content.  In Markdown a backtick span is always code — full stop.  Code
   * is extracted to placeholders HERE, before any $…$ / \(…\) /
   * $$…$$ / \[…\] math detection runs below, so a `$` (or `\d`, `_foo`, `^{`)
   * inside backticks can never be mis-parsed as math. */
  p = p.replace(/(`[^`\n]+`)/g, (m) => {
    codeStore.push(m);
    return phStart + "CODE" + (codeStore.length - 1) + phEnd;
  });
  p = p.replace(/\$\$([\s\S]*?)\$\$/g, (_, t) => {
    mathStore.push({ tex: t.trim(), display: true });
    return phStart + "MATH" + (mathStore.length - 1) + phEnd;
  });
  p = p.replace(/\\\[([\s\S]*?)\\\]/g, (_, t) => {
    mathStore.push({ tex: t.trim(), display: true });
    return phStart + "MATH" + (mathStore.length - 1) + phEnd;
  });
  // No lookbehind (Safari <16.4 compat) — safe because $$ blocks
  //   are already extracted above, so no $$ sequences remain.
  // FIX: [^$\\\n|] excludes newlines AND pipes — prevents $ in table cells
  //   (e.g. $2.28) from matching across rows/paragraphs/columns and
  //   destroying table structure.  For | in math, use \vert or \mid.
  p = p.replace(/\$(?!\$)((?:[^$\\\n|]|\\.)+?)\$(?!\$)/g, (_, t) => {
    mathStore.push({ tex: t.trim(), display: false });
    return phStart + "MATH" + (mathStore.length - 1) + phEnd;
  });
  p = p.replace(/\\\((.*?)\\\)/g, (_, t) => {
    mathStore.push({ tex: t.trim(), display: false });
    return phStart + "MATH" + (mathStore.length - 1) + phEnd;
  });
  /* Human-authored input is plain text, not HTML: escape every '<' so marked
   * can no longer treat '<tag>' sequences as raw inline HTML (they would be
   * swallowed — DOMPurify strips unknown tags — or worse, render as markup).
   * Runs while code spans/fences and math are still placeholders, so
   * code content keeps its literal '<' (marked escapes it once inside <code>).
   * Only '<' is escaped: a bare '>' is harmless text in HTML, and escaping it
   * would kill the '> quote' blockquote syntax. Pre-typed '&lt;' entities
   * stay untouched and still render as '<'. */
  if (escapeRawHtml) {
    p = p.replace(/</g, '&lt;');
  }
  /* FIX: CJK-friendly emphasis — insert U+200B between emphasis delimiters and
   * adjacent CJK punctuation so marked's stock flanking rules detect emphasis.
   * Runs while code/math are still placeholders → code blocks are untouched. */
  p = preprocessCjkEmphasis(p);

  /* FIX: Normalize missing spaces in Markdown structural markers.
   * CommonMark requires a space after #/##/### and after list markers (- * +).
   * Runs BEFORE code blocks are restored so C/Rust/Bash/CLI code (`#include`,
   * `#!/bin/bash`, `#[derive]`, `*ptr`, `-Wall`, `0.5`) is never mutated.
   * Ordered-list regex excludes following digits so prose decimals like `0.5`
   * stay intact. */
  p = p.replace(/^(\s{0,3}#{1,6})([^\s#])/gm, '$1 $2');
  p = p.replace(/^(\s*[-*+])([^\s\-*+\d])/gm, '$1 $2');
  p = p.replace(/^(\s*\d+\.)([^\s\d])/gm, '$1 $2');

  /* FIX: Repair Markdown table rows with extra unescaped pipes while fenced
   * and inline code remain protected as placeholders so pipes inside code
   * blocks never have `&#124;` injected. */
  p = repairTablePipes(p);

  if (codeStore.length > 0) {
    const codePlaceholderRe = new RegExp(`${escapeRegExp(phStart)}CODE(\\d+)${escapeRegExp(phEnd)}`, 'g');
    p = p.replace(codePlaceholderRe, (match, index: string) => {
      const idx = Number(index);
      return idx >= 0 && idx < codeStore.length ? upgradeFenceIfNeeded(codeStore[idx]) : match;
    });
  }
  return { source: p, math: mathStore, mathTokenStart: phStart, mathTokenEnd: phEnd };
}
