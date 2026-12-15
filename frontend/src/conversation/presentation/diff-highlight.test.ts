// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import {
  buildStructuredDiffHunks,
  highlightDiffSyntax,
  renderEnhancedLineDiffHtml,
  renderWordDiffPair,
} from './diff-highlight';

describe('diff-highlight', () => {
  it('highlights intra-line word changes and preserves raw text verbatim', () => {
    const oldLine = 'const total = computeScore(alpha, 10);';
    const newLine = 'const total = computeScore(beta, 20);';
    const { oldHtml, newHtml } = renderWordDiffPair(oldLine, newLine);

    expect(oldHtml).toContain('<mark class="bdiff-word-del">alpha</mark>');
    expect(newHtml).toContain('<mark class="bdiff-word-add">beta</mark>');
    expect(oldHtml).toContain('<span class="bdiff-tok-keyword">const</span>');
    expect(newHtml).toContain('<span class="bdiff-tok-constant">20</span>');

    const el = document.createElement('code');
    el.innerHTML = oldHtml;
    expect(el.textContent).toBe(oldLine);
    el.innerHTML = newHtml;
    expect(el.textContent).toBe(newLine);
  });

  it('escapes HTML safely during syntax highlighting', () => {
    const raw = 'const html = "<script>alert(1)</script>"; // keep safe';
    const rendered = highlightDiffSyntax(raw);
    expect(rendered).not.toContain('<script>');
    expect(rendered).toContain('<span class="bdiff-tok-string">');
    expect(rendered).toContain('<span class="bdiff-tok-comment">');
    const el = document.createElement('code');
    el.innerHTML = rendered;
    expect(el.textContent).toBe(raw);
  });

  it('collapses long interior unchanged context hunks into native details folds', () => {
    const shared = Array.from({ length: 12 }, (_, i) => `const line${i} = ${i};`);
    const oldText = ['const head = 1;', ...shared, 'const tail = 1;'].join('\n');
    const newText = ['const head = 2;', ...shared, 'const tail = 2;'].join('\n');

    const { items, additions, deletions } = buildStructuredDiffHunks(oldText, newText);
    expect(additions).toBe(2);
    expect(deletions).toBe(2);
    const folds = items.filter((item) => item.kind === 'fold');
    expect(folds).toHaveLength(1);
    expect(folds[0].kind === 'fold' ? folds[0].rows.length : 0).toBe(6);

    const html = renderEnhancedLineDiffHtml(oldText, newText);
    expect(html).toContain('<details class="bdiff-hunk-fold">');
    expect(html).toContain('6 unchanged lines');
  });
});
