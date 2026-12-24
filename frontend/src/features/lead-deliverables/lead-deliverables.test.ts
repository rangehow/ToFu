// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { LeadDeliverable } from './model';
import { createDeliverableOpener, type DeliverableOpenPorts } from './open';
import { deliverableRow, type DeliverableRowOptions } from './rows';
import {
  appendDeliverables, deliverableDayLabel, deliverableDays, deliverablePreview, deliverableProject, deliverableVisual, reportDeliverable,
} from './model';

const locale = vi.hoisted(() => ({ language: 'en' }));
vi.mock('../../i18n', () => ({ t: (key: string) => (locale.language === 'en' ? key : `${locale.language}:${key}`) }));

const NOW = Date.UTC(2026, 10, 16, 12);

function item(index: number, extra: Partial<LeadDeliverable> = {}): LeadDeliverable {
  return { id: `report:t${index}`, kind: 'report', title: `Delivery ${index}`, projectPath: '/work/tofu', createdAt: NOW - index * 60_000,
    source: { conversationId: 'lead', turnId: `t${index}`, ordinal: index }, summary: `Body ${index}`, ...extra };
}

function ports() {
  const calls = { artifact: [] as string[], turn: [] as Array<[string, unknown]> };
  const open: DeliverableOpenPorts = {
    openArtifact: id => { calls.artifact.push(id); },
    openTurn: (conversation, turn) => { calls.turn.push([conversation, turn]); },
    markdown: source => `<p>${source}</p>`,
  };
  return { calls, open };
}

beforeEach(() => {
  // jsdom has no modal dialog implementation.
  HTMLDialogElement.prototype.showModal = function showModal(this: HTMLDialogElement) { this.setAttribute('open', ''); };
  HTMLDialogElement.prototype.close = function close(this: HTMLDialogElement, value?: string) {
    this.returnValue = value ?? ''; this.removeAttribute('open'); this.dispatchEvent(new Event('close'));
  };
});
afterEach(() => { document.body.replaceChildren(); locale.language = 'en'; });

/* Rows of a board task (owner request 2026-11-17: each task expands to its reports and files). */
function rowsOf(items: LeadDeliverable[], options: Partial<DeliverableRowOptions> = {}) {
  const opened: string[] = [], sources: string[] = [];
  const opener = { open: (entry: LeadDeliverable) => { opened.push(entry.id); return true; },
    openSource: (entry: LeadDeliverable) => { sources.push(entry.id); return true; } };
  const list = document.createElement('ol');
  list.append(...items.map(entry => deliverableRow(entry, { opener: async () => opener, now: () => NOW, ...options })));
  document.body.append(list);
  return { rows: [...list.children] as HTMLElement[], opened, sources };
}
const flush = async () => { for (let index = 0; index < 5; index += 1) await Promise.resolve(); };

it('opens each deliverable itself: artifact panel, report card, Worker result Turn', async () => {
  const { calls, open } = ports();
  const opener = createDeliverableOpener(open);
  expect(opener.open(item(1, { id: 'artifact:a', kind: 'deck', artifactId: 'a', summary: undefined }))).toBe(true);
  expect(calls.artifact).toEqual(['a']);
  expect(opener.open(item(2, { id: 'merge:x:w', kind: 'merge', summary: undefined,
    result: { conversationId: 'worker', turnId: 'wt', ordinal: 4 } }))).toBe(true);
  expect(calls.turn).toEqual([['worker', { turnId: 'wt', ordinal: 4 }]]);

  expect(opener.open(item(3))).toBe(true);
  const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
  expect(dialog.hasAttribute('open')).toBe(true);
  // The conversation's own report_to_user card, opened, with the report message.
  await vi.dynamicImportSettled();
  const card = dialog.querySelector<HTMLDetailsElement>('details.ptool-coord-card[data-tool-card="report_to_user"]')!;
  expect(card).not.toBeNull();
  expect(card.open).toBe(true);
  expect(card.textContent).toContain('Body 3');
});

it('the report reader and the secondary action go to the exact source Turn', async () => {
  const { calls, open } = ports();
  const opener = createDeliverableOpener(open);
  expect(opener.openSource(item(5))).toBe(true);
  expect(calls.turn).toEqual([['lead', { turnId: 't5', ordinal: 5 }]]);
  expect(opener.openSource(item(6, { source: null }))).toBe(false);

  opener.open(item(7));
  const source = [...document.querySelectorAll<HTMLButtonElement>('dialog .ui-dialog__footer button')]
    .find(button => button.textContent === 'leadDeliverables.source')!;
  source.click();
  await Promise.resolve();
  expect(calls.turn.at(-1)).toEqual(['lead', { turnId: 't7', ordinal: 7 }]);
});

it('the item model matches the server projection identities', () => {
  expect(reportDeliverable({ conversationId: 'lead', turnId: 't', ordinal: 3, title: 'Done', content: 'Done\n\nAll merged.',
    createdAt: 9, projectPath: '/p' })).toEqual({ id: 'report:t', kind: 'report', title: 'Done', projectPath: '/p', createdAt: 9,
    source: { conversationId: 'lead', turnId: 't', ordinal: 3 }, summary: 'All merged.' });
  expect(appendDeliverables([item(1)], [item(1), item(2)]).map(entry => entry.id)).toEqual(['report:t1', 'report:t2']);
  expect(deliverableProject('/a/b/tofu/')).toBe('tofu');
});

it('gives each row a type glyph and kind badge, the whole title, and a hover preview of the report', async () => {
  const { rows } = rowsOf([
    item(1, { reportKind: 'progress', summary: '**Outcome**: merged.\n- one\n\nSecond paragraph' }),
    item(2, { id: 'artifact:p', kind: 'file', title: 'resume.pdf', artifactId: 'p', summary: undefined }),
    item(3, { id: 'artifact:d', kind: 'deck', title: 'Q4 review.pptx', artifactId: 'd', summary: undefined }),
  ]);
  const [progress, pdf, deck] = rows;
  expect([progress, pdf, deck].map(row => row.dataset.visual)).toEqual(['progress', 'pdf', 'deck']);
  expect([progress, pdf, deck].every(row => row.querySelector('.lead-deliverable__icon svg'))).toBe(true);
  expect(pdf.querySelector('.lead-deliverable__kind')!.textContent).toBe('leadDeliverables.kind.pdf');
  expect(deck.querySelector('.lead-deliverable__kind')!.textContent).toBe('leadDeliverables.kind.deck');
  const preview = progress.querySelector<HTMLButtonElement>('.lead-deliverable__open')!.title;
  expect(preview.split('\n')[0]).toBe('Delivery 1');
  expect(preview).toContain('Outcome: merged.');
  expect(preview).not.toContain('Second paragraph');
  expect(progress.querySelector<HTMLButtonElement>('.lead-deliverable__source')!.getAttribute('aria-label')).toBe('leadDeliverables.source');
});

it('the presentation model: visual types, days, labels and previews', () => {
  expect(deliverableVisual(item(1))).toBe('report');
  expect(deliverableVisual(item(1, { reportKind: 'blocked' }))).toBe('blocked');
  expect(deliverableVisual(item(1, { kind: 'file', title: 'x', format: 'PDF' }))).toBe('pdf');
  expect(deliverableVisual(item(1, { kind: 'file', title: 'table.csv' }))).toBe('sheet');
  expect(deliverableVisual(item(1, { kind: 'file', title: 'notes.md' }))).toBe('file');
  expect(deliverableVisual(item(1, { kind: 'document' }))).toBe('document');
  expect(deliverableVisual(item(1, { kind: 'merge' }))).toBe('merge');
  const days = deliverableDays([item(1), item(2), item(3, { createdAt: NOW - 2 * 86_400_000 })]);
  expect(days.map(entry => entry.items.length)).toEqual([2, 1]);
  expect(deliverableDayLabel(days[0].start, NOW, 'zh-CN')).toBe('今天');
  expect(deliverableDayLabel(days[1].start, NOW, 'en')).toMatch(/Nov/);
  expect(deliverablePreview(item(4, { summary: '# Head\n\nrest', files: [{ artifactId: 'a', filename: 'a.md', kind: 'document' }] }), 'en'))
    .toMatch(/^Delivery 4\n.+\n\nHead\n\n↗ a\.md$/);
});

it('the report dialog shows the report kind and opens attached files', () => {
  const { calls, open } = ports();
  createDeliverableOpener(open).open(item(4, { reportKind: 'progress',
    files: [{ artifactId: 'md', filename: 'notes.md', kind: 'document' }] }));
  const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
  const chip = dialog.querySelector<HTMLButtonElement>('ul[aria-label="leadDeliverables.files"] > li > button')!;
  expect(chip.textContent).toBe('notes.md');
  expect(chip.hasAttribute('role')).toBe(false);
  chip.click();
  expect(calls.artifact).toEqual(['md']);
  expect(dialog.hasAttribute('open')).toBe(false);
});

it("shows a report in its display translation, as the conversation does, keeping the original in the tooltip", async () => {
  const translated = item(1, { title: 'Shipped', summary: 'All merged.', translation: { title: '已交付', summary: '全部已合并。' } });
  const [first, second] = rowsOf([translated, item(2)]).rows;
  expect(first.querySelector('.lead-deliverable__title')!.textContent).toBe('已交付');
  expect(first.querySelector<HTMLButtonElement>('.lead-deliverable__open')!.title.split('\n').slice(0, 2)).toEqual(['已交付', 'Shipped']);
  expect(second.querySelector('.lead-deliverable__title')!.textContent).toBe('Delivery 2');
  const { open } = ports();
  expect(createDeliverableOpener(open).open(translated)).toBe(true);
  const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
  await vi.dynamicImportSettled();
  expect(dialog.textContent).toContain('全部已合并。');
  expect(dialog.textContent).toContain('已交付');
  expect(dialog.textContent).not.toContain('All merged.');
});


it('a row opens the deliverable, each attached file and its source message', async () => {
  const files = [{ artifactId: 'pdf', filename: 'resume.pdf', kind: 'file' as const, path: 'out/resume.pdf' },
    { artifactId: 'deck', filename: 'talk.pptx', kind: 'deck' as const }];
  const { rows, opened, sources } = rowsOf([item(1, { reportKind: 'delivery', files }), item(2, { reportKind: 'decision' })]);
  const [delivered, decision] = rows;
  expect(delivered.querySelector('.lead-deliverable__kind')!.textContent).toBe('leadDeliverables.reportKind.delivery');
  expect(decision.dataset.reportKind).toBe('decision');
  expect(decision.querySelector('.lead-deliverable__files')).toBeNull();
  const chips = [...delivered.querySelectorAll<HTMLButtonElement>('.lead-deliverable__file')];
  expect(chips.map(chip => [chip.textContent, chip.title])).toEqual([['resume.pdf', 'out/resume.pdf'], ['talk.pptx', 'talk.pptx']]);
  delivered.querySelector<HTMLButtonElement>('.lead-deliverable__open')!.click();
  chips[1].click();
  delivered.querySelector<HTMLButtonElement>('.lead-deliverable__source')!.click();
  await flush();
  expect(opened).toEqual(['report:t1', 'artifact:deck']);
  expect(sources).toEqual(['report:t1']);
});

it("names a row's project only when asked (another project than the lead's)", () => {
  const plain = rowsOf([item(1, { projectPath: '/work/tofu' })]).rows[0];
  expect(plain.querySelector<HTMLElement>('.lead-deliverable__project')!.hidden).toBe(true);
  const other = rowsOf([item(2, { projectPath: '/work/parallel' })], { showProject: true }).rows[0];
  expect(other.querySelector<HTMLElement>('.lead-deliverable__project')!.hidden).toBe(false);
  expect(other.querySelector('.lead-deliverable__project')!.textContent).toBe('parallel');
});

it('a row reads in the document language when it is built', () => {
  locale.language = 'zh';
  document.documentElement.lang = 'zh-CN';
  const row = rowsOf([item(1, { reportKind: 'delivery', files: [{ artifactId: 'a', filename: 'notes.md', kind: 'document' }] })]).rows[0];
  expect(row.querySelector('.lead-deliverable__kind')!.textContent).toBe('zh:leadDeliverables.reportKind.delivery');
  expect(row.querySelector('.lead-deliverable__source')!.getAttribute('aria-label')).toBe('zh:leadDeliverables.source');
  expect(row.querySelector('.lead-deliverable__file')!.getAttribute('aria-label')).toBe('zh:leadDeliverables.openFile');
  expect(row.querySelector('.lead-deliverable__age')!.textContent).toMatch(/分钟前$/);
  document.documentElement.lang = 'en';
});

/* Owner request 2026-11-17: a task completed without a delivery report shows its final note as its work report. */
it('a completed task\'s automatic work report reads as a row and opens its final note', () => {
  const completion = item(9, { id: 'completion:k', kind: 'completion', title: 'Polish the resume', source: null,
    summary: 'Final in out/resume.pdf.' });
  const row = rowsOf([completion]).rows[0];
  expect(row.dataset.visual).toBe('completion');
  expect(row.querySelector('.lead-deliverable__kind')!.textContent).toBe('leadDeliverables.kind.completion');
  expect(row.querySelector('.lead-deliverable__source')).toBeNull();
  const { open } = ports();
  expect(createDeliverableOpener(open).open(completion)).toBe(true);
  const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
  expect(dialog.querySelector('.lead-deliverable-report--completion')!.textContent)
    .toBe('leadDeliverables.completionNote<p>Final in out/resume.pdf.</p>'.replace(/<\/?p>/g, ''));
  expect(dialog.querySelector('[data-tool-card]')).toBeNull();
  expect([...dialog.querySelectorAll('.ui-dialog__footer button')].map(button => button.textContent))
    .toEqual(['leadDeliverables.close']);
});

describe('lazy tool-card loading for report dialogs', () => {
  afterEach(() => {
    vi.doUnmock('../../conversation/ui/tool-cards');
    vi.resetModules();
  });

  function setupDeferredToolCards() {
    let factoryCalls = 0;
    let markStarted!: () => void;
    const started = new Promise<void>(resolve => { markStarted = resolve; });
    let mode: 'passthrough' | 'defer' = 'passthrough';
    let resolveLoad!: (mod: unknown) => void;
    let rejectLoad!: (err: unknown) => void;
    const deferred = new Promise<unknown>((resolve, reject) => {
      resolveLoad = resolve;
      rejectLoad = reject;
    });
    vi.resetModules();
    vi.doMock('../../conversation/ui/tool-cards', async (importOriginal) => {
      factoryCalls += 1;
      markStarted();
      if (mode === 'passthrough') return importOriginal();
      return deferred;
    });
    const fakeModule = () => ({
      createToolCardPresentation: (cardPorts: { markdown: (src: string) => string }) => ({
        renderCardHtml: (round: { toolArgs?: { title?: string; message?: string } }) =>
          `<details class="ptool-coord-card" data-tool-card="report_to_user">${cardPorts.markdown(round.toolArgs?.message || '')}</details>`,
      }),
    });
    return {
      started,
      get factoryCalls() { return factoryCalls; },
      defer() { mode = 'defer'; },
      resolveWithFake() { resolveLoad(fakeModule()); },
      rejectWith(err: unknown) { rejectLoad(err); },
    };
  }

  it('does not import tool-cards on module load or for completion notes, and ignores resolution after dialog closes', async () => {
    const loader = setupDeferredToolCards();
    const { createDeliverableOpener: createLazyOpener } = await import('./open');
    expect(loader.factoryCalls).toBe(0);

    const rendered: string[] = [];
    const { open } = ports();
    open.markdown = (source) => { rendered.push(source); return `<p>${source}</p>`; };
    const opener = createLazyOpener(open);

    loader.defer();
    expect(opener.open(item(1, { kind: 'completion', id: 'completion:1', summary: 'Done' }))).toBe(true);
    expect(loader.factoryCalls).toBe(0);
    document.querySelector<HTMLDialogElement>('dialog')!.close();
    rendered.length = 0;

    expect(opener.open(item(2, { summary: 'Stale body' }))).toBe(true);
    const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
    expect(dialog.textContent).toContain('common.loading');
    expect(dialog.querySelector('[data-tool-card]')).toBeNull();
    dialog.close();
    expect(dialog.isConnected).toBe(false);

    loader.resolveWithFake();
    await vi.dynamicImportSettled();
    expect(dialog.querySelector('[data-tool-card]')).toBeNull();
    expect(rendered).toEqual([]);
  });

  it('supersedes an earlier pending report open when another report opens before resolution', async () => {
    const loader = setupDeferredToolCards();
    const { createDeliverableOpener: createLazyOpener } = await import('./open');
    const rendered: string[] = [];
    const { open } = ports();
    open.markdown = (source) => { rendered.push(source); return `<p>${source}</p>`; };
    const opener = createLazyOpener(open);

    loader.defer();
    expect(opener.open(item(10, { summary: 'First pending' }))).toBe(true);
    const firstDialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
    expect(opener.open(item(11, { summary: 'Second pending' }))).toBe(true);

    const openDialogs = document.querySelectorAll<HTMLDialogElement>('dialog.lead-deliverable-dialog');
    expect(openDialogs).toHaveLength(1);
    const secondDialog = openDialogs[0];
    expect(firstDialog.isConnected).toBe(false);
    expect(secondDialog.textContent).toContain('Delivery 11');

    loader.resolveWithFake();
    await vi.dynamicImportSettled();
    const card = secondDialog.querySelector<HTMLDetailsElement>('details[data-tool-card="report_to_user"]');
    expect(card).not.toBeNull();
    expect(card!.open).toBe(true);
    expect(firstDialog.querySelector('[data-tool-card]')).toBeNull();
    expect(secondDialog.textContent).toContain('Second pending');
    expect(secondDialog.textContent).not.toContain('First pending');
    expect(rendered).toEqual(['Second pending']);
  });

  it('renders a localized fallback summary when loading tool-cards fails, and ignores stale rejection after close', async () => {
    const loader = setupDeferredToolCards();
    const { createDeliverableOpener: createLazyOpener } = await import('./open');
    const { open } = ports();
    const opener = createLazyOpener(open);

    loader.defer();
    expect(opener.open(item(20, { summary: 'Fallback **body**' }))).toBe(true);
    const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
    await loader.started;
    expect(loader.factoryCalls).toBe(1);
    loader.rejectWith(new Error('network error'));

    await vi.dynamicImportSettled();
    expect(dialog.querySelector('[role="alert"]')?.textContent).toBe('leadDeliverables.error');
    expect(dialog.textContent).toContain('Fallback **body**');
    dialog.close();

    const emptyLoader = setupDeferredToolCards();
    const { createDeliverableOpener: createEmptyOpener } = await import('./open');
    emptyLoader.defer();
    createEmptyOpener(open).open(item(22, { summary: '' }));
    const emptyDialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
    await emptyLoader.started;
    expect(emptyLoader.factoryCalls).toBe(1);
    emptyLoader.rejectWith(new Error('offline'));
    await vi.dynamicImportSettled();
    expect(emptyDialog.querySelector('[role="alert"]')?.textContent).toBe('leadDeliverables.error');
    emptyDialog.close();

    const staleLoader = setupDeferredToolCards();
    const { createDeliverableOpener: createStaleOpener } = await import('./open');
    staleLoader.defer();
    createStaleOpener(open).open(item(21, { summary: 'Never shown' }));
    const staleDialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
    await staleLoader.started;
    expect(staleLoader.factoryCalls).toBe(1);
    staleDialog.close();
    staleLoader.rejectWith(new Error('late network error'));
    await vi.dynamicImportSettled();
    expect(staleDialog.querySelector('[role="alert"]')).toBeNull();
  });

  describe('markdown vendor pre-warming', () => {
    const runtimeWindow = window as unknown as Record<string, unknown>;

    afterEach(() => {
      delete runtimeWindow.ensureMarkdownVendors;
      delete runtimeWindow.renderMarkdown;
    });

    it('pre-warms ensureMarkdownVendors in parallel with async report loading and on completion cards, skipping non-reports', async () => {
      const nonReportEnsure = vi.fn(() => Promise.resolve());
      runtimeWindow.ensureMarkdownVendors = nonReportEnsure;
      const { createDeliverableOpener: createLazyOpener } = await import('./open');
      const { open } = ports();
      const nonReportOpener = createLazyOpener(open);
      expect(nonReportOpener.open(item(30, { id: 'artifact:x', kind: 'file', artifactId: 'x', summary: undefined }))).toBe(true);
      expect(nonReportOpener.open(item(31, { id: 'merge:x:w', kind: 'merge', summary: undefined,
        result: { conversationId: 'worker', turnId: 'wt', ordinal: 1 } }))).toBe(true);
      expect(nonReportEnsure).not.toHaveBeenCalled();

      let resolveEnsure!: () => void;
      const reportEnsure = vi.fn(() => new Promise<void>(resolve => { resolveEnsure = resolve; }));
      runtimeWindow.ensureMarkdownVendors = reportEnsure;
      runtimeWindow.renderMarkdown = vi.fn((source: string) => `<p>${source}</p>`);

      const loader = setupDeferredToolCards();
      const { createDeliverableOpener: createReportOpener, runtimeOpenPorts: createReportPorts } = await import('./open');
      const opener = createReportOpener(createReportPorts());

      loader.defer();
      expect(opener.open(item(32, { summary: 'Parallel **report**' }))).toBe(true);
      // Starts warming immediately before the lazy tool-cards chunk settles.
      expect(reportEnsure).toHaveBeenCalledTimes(1);

      loader.resolveWithFake();
      const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
      await vi.dynamicImportSettled();
      expect(dialog.querySelector('details[data-tool-card="report_to_user"]')).not.toBeNull();
      expect(dialog.textContent).toContain('Parallel **report**');
      expect(reportEnsure).toHaveBeenCalledTimes(1);

      resolveEnsure();
      await flush();
      dialog.close();

      expect(opener.open(item(33, { kind: 'completion', id: 'completion:33', summary: 'All done' }))).toBe(true);
      expect(reportEnsure).toHaveBeenCalledTimes(1);
      document.querySelector<HTMLDialogElement>('dialog')?.close();

      const completionEnsure = vi.fn(() => Promise.resolve());
      runtimeWindow.ensureMarkdownVendors = completionEnsure;
      const { open: stubPorts } = ports();
      expect(createLazyOpener(stubPorts).open(item(34, { kind: 'completion', id: 'completion:34', summary: 'Fresh completion' }))).toBe(true);
      expect(completionEnsure).toHaveBeenCalledTimes(1);
    });

    it('pre-warms ensureMarkdownVendors once when runtimeOpenPorts().markdown is invoked before warming', async () => {
      const { runtimeOpenPorts } = await import('./open');
      const ensure = vi.fn(() => Promise.resolve());
      const render = vi.fn((source: string) => `<em>${source}</em>`);
      runtimeWindow.ensureMarkdownVendors = ensure;
      runtimeWindow.renderMarkdown = render;

      const runtimePorts = runtimeOpenPorts();
      expect(runtimePorts.markdown('first')).toBe('<em>first</em>');
      expect(runtimePorts.markdown('second')).toBe('<em>second</em>');
      expect(ensure).toHaveBeenCalledTimes(1);
      expect(render).toHaveBeenCalledTimes(2);

      const fallbackEnsure = vi.fn(() => Promise.resolve());
      runtimeWindow.ensureMarkdownVendors = fallbackEnsure;
      delete runtimeWindow.renderMarkdown;
      expect(runtimePorts.markdown('plain')).toBe('<p>plain</p>');
      expect(fallbackEnsure).toHaveBeenCalledTimes(1);
    });

    it('swallows ensureMarkdownVendors rejections and synchronous throws cleanly and retries after failure', async () => {
      const unhandled: unknown[] = [];
      const onUnhandled = (event: PromiseRejectionEvent) => { unhandled.push(event.reason); };
      window.addEventListener('unhandledrejection', onUnhandled);
      try {
        const { createDeliverableOpener: createLazyOpener, runtimeOpenPorts } = await import('./open');
        const flakyEnsure = vi.fn()
          .mockRejectedValueOnce(new Error('offline'))
          .mockResolvedValueOnce(undefined);
        runtimeWindow.ensureMarkdownVendors = flakyEnsure;
        runtimeWindow.renderMarkdown = (source: string) => `<p>${source}</p>`;

        const runtimePorts = runtimeOpenPorts();
        expect(runtimePorts.markdown('first')).toBe('<p>first</p>');
        await flush();
        expect(flakyEnsure).toHaveBeenCalledTimes(1);
        expect(unhandled).toEqual([]);

        expect(runtimePorts.markdown('retry')).toBe('<p>retry</p>');
        await flush();
        expect(flakyEnsure).toHaveBeenCalledTimes(2);
        expect(unhandled).toEqual([]);

        const throwingEnsure = vi.fn(() => { throw new Error('sync boom'); });
        runtimeWindow.ensureMarkdownVendors = throwingEnsure;
        expect(() => createLazyOpener(runtimePorts).open(
          item(35, { kind: 'completion', id: 'completion:35', summary: 'Still opens' }),
        )).not.toThrow();
        expect(document.querySelector('dialog')?.textContent).toContain('Still opens');
        expect(throwingEnsure).toHaveBeenCalled();
        document.querySelector<HTMLDialogElement>('dialog')?.close();

        const loader = setupDeferredToolCards();
        const reportRejectEnsure = vi.fn(() => Promise.reject(new Error('chunk failed')));
        runtimeWindow.ensureMarkdownVendors = reportRejectEnsure;
        const { createDeliverableOpener: createReportOpener } = await import('./open');
        const { open } = ports();
        loader.defer();
        expect(createReportOpener(open).open(item(36, { summary: 'Renders despite preload error' }))).toBe(true);
        await flush();
        loader.resolveWithFake();
        const dialog = document.querySelector<HTMLDialogElement>('dialog.lead-deliverable-dialog')!;
        await vi.dynamicImportSettled();
        expect(dialog.querySelector('details[data-tool-card="report_to_user"]')).not.toBeNull();
        expect(reportRejectEnsure).toHaveBeenCalledTimes(1);
        expect(unhandled).toEqual([]);
      } finally {
        window.removeEventListener('unhandledrejection', onUnhandled);
      }
    });
  });
});
