// @vitest-environment jsdom
import DOMPurify from 'dompurify';
import { marked } from 'marked';
import { afterEach, expect, it, vi } from 'vitest';
import type { ConversationTurnViewModel } from '../../presentation/conversation-view-model';
import type { TextBlockViewModel } from '../../presentation/view-model/types';
import { updateAnswerNavigation } from './answer-navigation';
import { disposeRichMarkdown, renderTextBlock } from './text-blocks';

afterEach(() => document.body.replaceChildren());

it('keeps focused navigation stable through replay and jumps to the current heading', () => {
  const toolbar = document.createElement('div'), body = document.createElement('div');
  document.body.append(toolbar, body);
  body.innerHTML = '<h1>Report</h1><h2>Evidence</h2><h2>Next steps</h2>';
  const ports = { renderSafeMarkdownHtml: (text: string) => text };
  updateAnswerNavigation(toolbar, body, ports);
  const outline = toolbar.querySelector('details')!;
  outline.open = true;
  const control = toolbar.querySelectorAll('button')[1]; control.focus();
  // Markdown may reconcile/replace a heading while the reader is in the menu.
  body.innerHTML = '<h1>Report</h1><h2>Updated evidence</h2><h2>Next steps</h2>';
  updateAnswerNavigation(toolbar, body, ports);
  expect(document.activeElement).toBe(control);
  expect(control.textContent).toBe('Updated evidence');
  const target = body.children[1] as HTMLElement;
  target.scrollIntoView = vi.fn();
  control.click();
  expect(outline.open).toBe(false);
  expect(document.activeElement).toBe(target);
  expect(target.scrollIntoView).toHaveBeenCalledWith({ block: 'start', behavior: 'auto' });
});

it('keeps prose jumps working across lazy rich card mounting and replay', async () => {
  const node = document.createElement('section');
  document.body.append(node);
  const card = {
    version: 1,
    title: 'Statistics',
    blocks: [{ type: 'table', id: 'data', title: 'Samples', columns: ['Count'], rows: [['3']] }],
  };
  const markdown = [
    '# Report',
    '> ## Quoted heading',
    `~~~tofu-ui\n${JSON.stringify(card)}\n~~~`,
    '## Findings',
    '### Next steps',
  ].join('\n\n');
  const block: TextBlockViewModel = {
    kind: 'text', blockId: 'answer', source: {}, identitySource: 'contract',
    markdown, displayMarkdown: markdown, displayMode: 'original',
    terminal: true, deliverable: true, resumable: false,
  };
  const turn = { actor: 'assistant', role: 'assistant', source: { projection: {} } } as ConversationTurnViewModel;
  const ports = {
    renderSafeMarkdownHtml: (source: string) => DOMPurify.sanitize(marked.parse(source, { async: false }) as string),
  };
  renderTextBlock(node, block, ports, turn);
  const body = node.querySelector<HTMLElement>('.md-content')!;
  try {
    const outline = node.querySelector<HTMLDetailsElement>('.conversation-answer-outline')!;
    const control = outline.querySelectorAll('button')[2];
    outline.open = true;
    control.focus();
    await vi.dynamicImportSettled();
    expect(body.querySelector('.rich-response h2')?.textContent).toBe('Statistics');
    expect(document.activeElement).toBe(control);

    const target = body.querySelector('h3')!;
    target.scrollIntoView = vi.fn();
    control.click();
    expect(outline.open).toBe(false);
    expect(document.activeElement).toBe(target);
    expect(target.scrollIntoView).toHaveBeenCalledOnce();

    renderTextBlock(node, block, ports, turn);
    expect(Array.from(node.querySelectorAll('.conversation-answer-outline button'), button => button.textContent))
      .toEqual(['Report', 'Findings', 'Next steps']);
  } finally {
    disposeRichMarkdown(body);
  }
});

it('supports Escape, bounds long outlines and omits navigation for a short answer', () => {
  const toolbar = document.createElement('div'), body = document.createElement('div');
  document.body.append(toolbar, body);
  body.innerHTML = Array.from({ length: 80 }, (_, i) => `<h2>Section ${i}</h2>`).join('');
  const ports = { renderSafeMarkdownHtml: (text: string) => text };
  updateAnswerNavigation(toolbar, body, ports);
  expect(toolbar.querySelectorAll('button')).toHaveLength(32);
  const outline = toolbar.querySelector('details')!; outline.open = true;
  toolbar.querySelector('button')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
  expect(outline.open).toBe(false);
  expect(document.activeElement).toBe(outline.querySelector('summary'));
  body.innerHTML = '<p>A short answer.</p>';
  updateAnswerNavigation(toolbar, body, ports);
  expect(toolbar.querySelector('details')).toBeNull();
});
