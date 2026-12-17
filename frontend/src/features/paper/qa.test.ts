// @vitest-environment jsdom
/** Paper Q&A folds batch receipts into the same tool rows it renders. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { applyQAEvent, handlePaperTextSelection } from './qa';

function assistant() {
  return {
    role: 'assistant' as const,
    content: '',
    status: 'running' as const,
    toolRounds: [] as Array<Record<string, unknown>>,
    _seqSeen: -1,
  };
}

describe('Q&A batch progress', () => {
  it('advances per completed occurrence, counts a failure and settles the row', () => {
    const message = assistant();
    applyQAEvent(message, {
      type: 'tool_start', roundNum: 1, toolCallId: 'qa-1', toolName: 'web_search',
    });
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 2, batchDone: 1, batchOk: true,
      batchItem: 'item 1', detail: '1/2 · item 1 · ok',
    });
    expect(message.toolRounds[0]).toMatchObject({
      _batchTotal: 2, _batchDone: 1, _batchFailureLowerBound: true,
    });
    expect(message.toolRounds[0]).not.toHaveProperty('detail');
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 2, batchDone: 2, batchOk: false,
    });
    expect(message.toolRounds[0]).toMatchObject({ _batchDone: 2, _batchFailed: 1 });
    applyQAEvent(message, { type: 'tool_done', roundNum: 1, toolCallId: 'qa-1' });
    expect(message.toolRounds[0]).toMatchObject({ status: 'done', _batchDone: 2 });
    expect(applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 2, batchDone: 2, batchOk: false,
    })).toBe(false);
  });

  it('keeps the current count when reconnect replays an older ordinal', () => {
    const message = assistant();
    applyQAEvent(message, {
      type: 'tool_start', roundNum: 1, toolCallId: 'qa-1', toolName: 'web_search',
    });
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 8, batchDone: 5, batchOk: true,
    });
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 8, batchDone: 2, batchOk: true,
    });
    expect(message.toolRounds[0]).toMatchObject({ _batchDone: 5, _batchTotal: 8 });
  });
});

function domRect(left: number, top: number, width: number, height: number): DOMRect {
  return {
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
    x: left,
    y: top,
    toJSON() { return {}; },
  } as DOMRect;
}

function trackStyleProp(
  bar: HTMLElement,
  prop: 'display' | 'top' | 'left',
  label: string,
  ops: string[],
  initial?: string,
): (value: string) => void {
  let current = initial ?? bar.style.getPropertyValue(prop);
  Object.defineProperty(bar.style, prop, {
    configurable: true,
    get: () => current,
    set: (value: string) => {
      ops.push(`write:${label}=${value}`);
      current = value;
    },
  });
  return (value: string) => { current = value; };
}

function stubSelection(text: string, node: Node | null, getRect?: () => DOMRect): void {
  const selection = {
    toString: () => text,
    rangeCount: node && getRect ? 1 : 0,
    anchorNode: node,
    focusNode: node,
    getRangeAt: () => ({ getBoundingClientRect: getRect ?? (() => domRect(0, 0, 0, 0)) }),
  };
  vi.spyOn(window, 'getSelection').mockReturnValue(selection as unknown as Selection);
}

describe('handlePaperTextSelection layout ordering', () => {
  beforeEach(() => {
    document.body.innerHTML = `
      <div id="outside">Outside text</div>
      <div class="paper-left">
        <div id="paperPdfViewer"><p id="pdfText">Selected PDF passage</p></div>
        <div id="paperQuoteBtn" style="display:none"></div>
      </div>
      <div class="paper-right">
        <div id="paperReportQuoteBtn" style="display:none"></div>
        <article class="paper-report-article"><p id="reportText">Selected report passage</p></article>
      </div>
    `;
  });

  afterEach(() => {
    vi.restoreAllMocks();
    document.body.replaceChildren();
  });

  it('skips redundant style.display writes when bars are already hidden', () => {
    const ops: string[] = [];
    const pdfBar = document.getElementById('paperQuoteBtn') as HTMLElement;
    const reportBar = document.getElementById('paperReportQuoteBtn') as HTMLElement;
    const setPdfDisplay = trackStyleProp(pdfBar, 'display', 'pdfBar.display', ops, 'none');
    trackStyleProp(reportBar, 'display', 'reportBar.display', ops, 'none');

    stubSelection('', null);
    handlePaperTextSelection();
    stubSelection('ab', document.getElementById('pdfText'));
    handlePaperTextSelection();
    stubSelection('Outside text', document.getElementById('outside')!.firstChild, () => domRect(10, 10, 40, 12));
    handlePaperTextSelection();
    expect(ops).toEqual([]);

    setPdfDisplay('flex');
    stubSelection('', null);
    handlePaperTextSelection();
    expect(ops).toEqual(['write:pdfBar.display=none']);
    expect(pdfBar.style.display).toBe('none');
  });

  it('reads selection and container rects before writing style.display for PDF selection', () => {
    const ops: string[] = [];
    const pdfBar = document.getElementById('paperQuoteBtn') as HTMLElement;
    const reportBar = document.getElementById('paperReportQuoteBtn') as HTMLElement;
    const left = document.querySelector<HTMLElement>('.paper-left')!;
    trackStyleProp(pdfBar, 'display', 'pdfBar.display', ops, 'none');
    trackStyleProp(reportBar, 'display', 'reportBar.display', ops, 'flex');

    vi.spyOn(left, 'getBoundingClientRect').mockImplementation(() => {
      ops.push('read:left.rect');
      return domRect(10, 20, 600, 800);
    });
    const node = document.getElementById('pdfText')!.firstChild!;
    stubSelection('Selected PDF passage', node, () => {
      ops.push('read:range.rect');
      return domRect(150, 120, 88, 16);
    });

    handlePaperTextSelection();

    const firstWrite = ops.findIndex(op => op.startsWith('write:'));
    expect(firstWrite).toBeGreaterThan(0);
    expect(ops.indexOf('read:range.rect')).toBeLessThan(firstWrite);
    expect(ops.indexOf('read:left.rect')).toBeLessThan(firstWrite);
    expect(reportBar.style.display).toBe('none');
    expect(pdfBar.style.display).toBe('flex');
    expect(pdfBar.style.top).toBe('60px');
    expect(pdfBar.style.left).toBe('104px');
  });

  it('reads right.clientWidth before unhiding reportBar and measures offsetWidth once before top/left', () => {
    const ops: string[] = [];
    const pdfBar = document.getElementById('paperQuoteBtn') as HTMLElement;
    const reportBar = document.getElementById('paperReportQuoteBtn') as HTMLElement;
    const right = document.querySelector<HTMLElement>('.paper-right')!;
    trackStyleProp(pdfBar, 'display', 'pdfBar.display', ops, 'flex');
    trackStyleProp(reportBar, 'display', 'reportBar.display', ops, 'none');
    trackStyleProp(reportBar, 'top', 'reportBar.top', ops);
    trackStyleProp(reportBar, 'left', 'reportBar.left', ops);

    vi.spyOn(right, 'getBoundingClientRect').mockImplementation(() => {
      ops.push('read:right.rect');
      return domRect(10, 20, 400, 800);
    });
    Object.defineProperty(right, 'clientWidth', {
      configurable: true,
      get: () => {
        ops.push('read:right.clientWidth');
        return 400;
      },
    });
    Object.defineProperty(reportBar, 'offsetWidth', {
      configurable: true,
      get: () => {
        ops.push('read:reportBar.offsetWidth');
        return 120;
      },
    });

    const node = document.getElementById('reportText')!.firstChild!;
    stubSelection('Selected report passage', node, () => {
      ops.push('read:range.rect');
      return domRect(380, 120, 40, 16);
    });

    handlePaperTextSelection();

    const firstWrite = ops.findIndex(op => op.startsWith('write:'));
    expect(ops.indexOf('read:range.rect')).toBeLessThan(firstWrite);
    expect(ops.indexOf('read:right.rect')).toBeLessThan(firstWrite);
    expect(ops.indexOf('read:right.clientWidth')).toBeLessThan(firstWrite);

    const offsetWidthReads = ops.filter(op => op === 'read:reportBar.offsetWidth');
    expect(offsetWidthReads).toHaveLength(1);
    const unhideIdx = ops.indexOf('write:reportBar.display=flex');
    const offsetIdx = ops.indexOf('read:reportBar.offsetWidth');
    expect(offsetIdx).toBeGreaterThan(unhideIdx);
    expect(offsetIdx).toBeLessThan(ops.indexOf('write:reportBar.top=60px'));
    expect(offsetIdx).toBeLessThan(ops.indexOf('write:reportBar.left=276px'));
    expect(pdfBar.style.display).toBe('none');
    expect(reportBar.style.display).toBe('flex');
    expect(reportBar.style.top).toBe('60px');
    expect(reportBar.style.left).toBe('276px');
  });
});
