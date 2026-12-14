// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { marked } from 'marked';
import DOMPurify from 'dompurify';
import { createMarkdownRenderer } from './index';
import type { MarkdownSanitizerConfig } from './ports';
import { findStreamingTightListSplit } from './streaming-prefix';
import { setCompletedMarkdownHtml, setStreamingMarkdownHtml } from '../conversation/ui/renderers/stable-dom';

function makeRenderer(opts?: { projectActive?: boolean }) {
  const parseSpy = vi.fn((src: string) => marked.parse(src) as string);
  const sanitizeSpy = vi.fn((html: string, config?: MarkdownSanitizerConfig) =>
    DOMPurify.sanitize(html, config) as string);
  let projectActive = Boolean(opts?.projectActive);
  const parser = { parse: parseSpy };
  const sanitizer = { sanitize: sanitizeSpy };
  const renderer = createMarkdownRenderer({
    maximumCacheEntries: 32,
    getEnvironment: () => ({
      document,
      basePath: '',
      projectActive,
      parser,
      sanitizer,
      highlighter: null,
      mathRenderer: null,
    }),
    ensureMath: () => Promise.resolve(),
  });
  return {
    renderer,
    parseSpy,
    sanitizeSpy,
    setProjectActive: (value: boolean) => { projectActive = value; },
  };
}

describe('streaming Markdown O(delta) fast paths', () => {
  it('renders growing open fenced code blocks in O(delta) with 0 parser/sanitizer calls until the closing fence', () => {
    const { renderer, parseSpy, sanitizeSpy } = makeRenderer({ projectActive: true });
    const host = document.createElement('div');
    document.body.appendChild(host);

    // Frame 1: intro paragraph + opening fence. Paragraph parses once; open fence enters fast path immediately.
    let src = 'Intro paragraph.\n\n```ts\nconst x = 1;';
    let html = renderer.render(src, { streaming: true });
    expect(parseSpy).toHaveBeenCalledTimes(1);
    expect(sanitizeSpy).toHaveBeenCalledTimes(1);
    expect(setStreamingMarkdownHtml(host, html)).toBe(true);

    const pre = host.querySelector('pre')!;
    const code = pre.querySelector('code')!;
    const textNode = code.firstChild as Text;
    code.scrollLeft = 120;
    expect(code.className).toBe('language-ts');
    expect(code.textContent).toBe('const x = 1;\n');

    parseSpy.mockClear();
    sanitizeSpy.mockClear();

    // Stream 20 lines including HTML-sensitive chars — ZERO parser or sanitizer invocations!
    const streamedTokens = [
      ' // <tag> & "quote"',
      ...Array.from({ length: 18 }, (_, i) => `\nconst line${i + 2} = ${i + 2};`),
    ];
    for (const token of streamedTokens) {
      src += token;
      html = renderer.render(src, { streaming: true });
      expect(setStreamingMarkdownHtml(host, html)).toBe(true);
    }
    expect(parseSpy).toHaveBeenCalledTimes(0);
    expect(sanitizeSpy).toHaveBeenCalledTimes(0);
    // Preserved DOM identity, single Text node, scrollLeft, Apply button (>3 lines), and code-long (>15 lines).
    expect(host.querySelector('pre')).toBe(pre);
    expect(pre.querySelector('code')).toBe(code);
    expect(code.firstChild).toBe(textNode);
    expect(code.scrollLeft).toBe(120);
    expect(pre.classList.contains('code-long')).toBe(true);
    expect(pre.dataset.collapsed).toBe('true');
    expect(pre.querySelector('.code-header span')?.textContent).toBe('ts · 19 lines');
    expect(pre.querySelector('.code-collapse-btn')?.textContent).toBe('Expand');
    expect(pre.querySelector('.apply-btn')?.textContent).toBe('Apply');
    expect(code.textContent).toContain('// <tag> & "quote"');

    // Closing fence hands back to canonical parser cleanly with byte-for-byte parity (zero DOM repaint).
    src += '\n```\n';
    const finalHtml = renderer.render(src, { streaming: false });
    expect(parseSpy).toHaveBeenCalledTimes(1);
    expect(sanitizeSpy).toHaveBeenCalledTimes(1);
    expect(finalHtml).toBe(html);
    expect(setCompletedMarkdownHtml(host, finalHtml)).toBe(false);
    expect(host.querySelector('pre')).toBe(pre);
    expect(host.querySelector('pre')?.classList.contains('code-long')).toBe(true);
    renderer.dispose();
    host.remove();
  });

  it('excludes shell languages from Apply button in the open-fence fast path', () => {
    const { renderer } = makeRenderer({ projectActive: true });
    const html = renderer.render('```bash\necho 1\necho 2\necho 3\necho 4\necho 5', { streaming: true });
    expect(html).not.toContain('apply-btn');
    expect(html).toContain('<span>bash</span>');
    renderer.dispose();
  });

  it('splits tight ordered lists (1., 2., custom start) incrementally in O(delta) and preserves leading <li> nodes', () => {
    expect(findStreamingTightListSplit('1. alpha\n2. beta\n3. gam')).toEqual({
      listTag: 'ol',
      marker: '1. ',
      start: 1,
      settledEnd: '1. alpha\n2. beta\n'.length,
    });
    expect(findStreamingTightListSplit('5) alpha\n6) beta')).toEqual({
      listTag: 'ol',
      marker: '1) ',
      start: 5,
      settledEnd: '5) alpha\n'.length,
    });
    // Mixed delimiters must not merge into one tight split.
    expect(findStreamingTightListSplit('1. alpha\n2) beta')).toBeNull();

    const { renderer, parseSpy } = makeRenderer();
    const host = document.createElement('div');
    document.body.appendChild(host);

    let src = '5. Item 5\n6. Item 6\n7. Item 7';
    let html = renderer.render(src, { streaming: true });
    setStreamingMarkdownHtml(host, html);
    const ol = host.querySelector('ol')!;
    expect(ol.getAttribute('start')).toBe('5');
    const firstLi = ol.children[0];
    const secondLi = ol.children[1];

    parseSpy.mockClear();
    let parsedChars = 0;
    parseSpy.mockImplementation((s: string) => {
      parsedChars += s.length;
      return marked.parse(s) as string;
    });

    for (let i = 8; i <= 40; i += 1) {
      src += `\n${i}. Step number ${i} with details`;
      html = renderer.render(src, { streaming: true });
      setStreamingMarkdownHtml(host, html);
    }
    // O(delta): total parsed chars is O(L), far smaller than quadratic O(L^2) full re-parsing.
    expect(parsedChars).toBeLessThan(src.length * 3);
    expect(host.querySelector('ol')).toBe(ol);
    expect(ol.getAttribute('start')).toBe('5');
    expect(ol.children[0]).toBe(firstLi);
    expect(ol.children[1]).toBe(secondLi);
    expect(ol.children).toHaveLength(36);

    // Matches non-streaming terminal render.
    const terminalHtml = renderer.render(src, { streaming: false });
    expect(html.trim()).toBe(terminalHtml.trim());
    renderer.dispose();
    host.remove();
  });
});
