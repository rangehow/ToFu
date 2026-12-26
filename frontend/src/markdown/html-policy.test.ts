// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import DOMPurify from 'dompurify';
import { marked } from 'marked';
import { projectMarkdownHtml } from './html-policy';
import { createMarkdownRenderer } from './index';
import { prepareMarkdownSource } from './prepare-source';
import { upgradeFenceIfNeeded } from './fences';
import type { MarkdownRenderEnvironment } from './ports';

const environment: MarkdownRenderEnvironment = {
  document, parser: null, sanitizer: null, highlighter: null,
  mathRenderer: null, basePath: '', projectActive: false,
};

describe('HTML admission dependency failure', () => {
  it('leaves unsafe HTML and UI navigation inert without a sanitizer', () => {
    const source = '<script>alert(1)</script><img src=x onerror=alert(1)>'
      + '<svg onload=alert(1)></svg><a href="setting:api">Settings</a>';
    const host = document.createElement('div');
    host.innerHTML = projectMarkdownHtml(source, environment);
    expect(host.querySelector('script,img,svg,button,a')).toBeNull();
    expect(host.textContent).toBe(source);
  });
  it('uses supplied sanitizer and preserves normal sanitized formatting', () => {
    const sanitize = vi.fn((source: string) => DOMPurify.sanitize(source));
    const host = document.createElement('div');
    host.innerHTML = projectMarkdownHtml('<h2>Title</h2><script>alert(1)</script>',
      { ...environment, sanitizer: { sanitize } });
    expect(sanitize).toHaveBeenCalledOnce();
    expect(host.querySelector('h2')?.textContent).toBe('Title');
    expect(host.querySelector('script')).toBeNull();
  });
});

describe('post-sanitizer image admission', () => {
  const project = (source: string) => {
    const host = document.createElement('div');
    host.innerHTML = projectMarkdownHtml(source, { ...environment, sanitizer: DOMPurify });
    return host;
  };
  it('keeps markup inside a sanitized attribute value inert', () => {
    const alt = "x><img src='https://unreachable.invalid/p.png' onerror='alert(1)'><svg onload='alert(2)'>";
    const host = project(`<p><img alt="${alt}" src="https://example.com/a.png"></p>`);
    expect(host.querySelector('svg')).toBeNull();
    expect([...host.querySelectorAll('*')].flatMap(element => element.getAttributeNames())
      .filter(name => name.startsWith('on'))).toEqual([]);
    expect(host.querySelectorAll('img')).toHaveLength(1);
    expect(host.querySelector('img')!.getAttribute('src')).toBe('https://example.com/a.png');
    expect(host.querySelector('img')!.alt).toBe(alt);
  });
  it('admits by the actual src attribute, not text inside another attribute', () => {
    const host = project(`<img alt="A &amp; B src='https://example.com/ok.png'" src="/workspace/secret.png">`);
    expect(host.querySelector('img')).toBeNull();
    expect(host.querySelector('.md-inaccessible-attachment')?.textContent)
      .toContain("Inaccessible attachment: A & B src='https://example.com/ok.png'.");
  });
});

describe('post-DOMPurify DOM-only rewrite XSS prevention & code integrity', () => {
  const renderWithFullPipeline = (source: string, escapeRawHtml = false) => {
    const renderer = createMarkdownRenderer({
      getEnvironment: () => ({
        document,
        parser: { parse: (s: string) => String(marked.parse(s)) },
        sanitizer: DOMPurify,
        highlighter: null,
        mathRenderer: { renderToString: (tex: string) => `<span class="katex">${tex}</span>` },
        basePath: '',
        projectActive: false,
      }),
      maximumCacheEntries: 8,
      ensureMath: () => {},
    });
    try {
      const host = document.createElement('div');
      host.innerHTML = renderer.render(source, { escapeRawHtml });
      return host;
    } finally {
      renderer.dispose();
    }
  };

  it.each([
    ['table breakout', '![<table><img src=x onerror=alert(1)>](https://example.com/a.png)'],
    ['code-block breakout', '![<pre><code><img src=x onerror=alert(1)>](https://example.com/a.png)'],
    ['math breakout', '![$x$<img src=x onerror=alert(1)>](https://example.com/a.png)'],
    ['ui-jump smuggling', '![<button type="button" class="md-ui-jump" value="setting:api">](https://example.com/a.png)'],
    ['control-char math spoof', '![\x02MATH0\x03](https://example.com/a.png)\n\n$x$'],
  ])('blocks %s attribute breakout in both raw and escapeRawHtml modes', (_label, payload) => {
    for (const escapeRawHtml of [false, true]) {
      const host = renderWithFullPipeline(payload, escapeRawHtml);
      const all = Array.from(host.querySelectorAll('*'));
      expect(all.flatMap(el => el.getAttributeNames()).filter(name => name.startsWith('on'))).toEqual([]);
      expect(host.querySelectorAll('[data-tofu-action]')).toHaveLength(0);
      expect(host.querySelectorAll('table')).toHaveLength(0);
      expect(host.querySelectorAll('pre')).toHaveLength(0);
      expect(host.querySelectorAll('img').length).toBeLessThanOrEqual(1);
    }
  });

  it('preserves C/Rust/Bash/CLI code and decimals inside fenced code blocks upon settlement', () => {
    const code = [
      '#include <stdio.h>',
      '#!/bin/bash',
      '#[derive(Debug)]',
      '*ptr = 1;',
      '-Wall -Wextra',
      '  0.5',
      '| a | b | c |',
      '| --- | --- |',
      '| 1 | 2 | 3 | 4 |',
    ].join('\n');
    const host = renderWithFullPipeline('```c\n' + code + '\n```');
    const renderedCode = host.querySelector('pre > code')?.textContent ?? '';
    expect(renderedCode).toContain('#include <stdio.h>');
    expect(renderedCode).toContain('#!/bin/bash');
    expect(renderedCode).toContain('#[derive(Debug)]');
    expect(renderedCode).toContain('*ptr = 1;');
    expect(renderedCode).toContain('-Wall -Wextra');
    expect(renderedCode).toContain('  0.5');
    expect(renderedCode).not.toContain('# include');
    expect(renderedCode).not.toContain('# !/bin/bash');
    expect(renderedCode).not.toContain('# [derive');
    expect(renderedCode).not.toContain('&#124;');
  });

  it('does not split prose decimals like 0.5 during ordered-list normalization', () => {
    const { source } = prepareMarkdownSource('0.5\n1.item', false);
    expect(source).toBe('0.5\n1. item');
  });

  it('never overwrites the last line of code in an unclosed nested fence', () => {
    const unclosed = '```md\n```js\nconst keepMe = 42;';
    const upgraded = upgradeFenceIfNeeded(unclosed);
    expect(upgraded).toBe('````md\n```js\nconst keepMe = 42;');
  });
});
