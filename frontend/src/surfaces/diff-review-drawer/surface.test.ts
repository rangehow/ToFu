// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  closeDiffReviewDrawer,
  collectChangedFilesFromDocument,
  openDiffReviewDrawer,
} from './index';

describe('diff-review-drawer surface', () => {
  afterEach(() => {
    closeDiffReviewDrawer();
    document.body.innerHTML = '';
  });

  it('collects changed files + inline diffs, filters paths, copies path, and expands context', () => {
    document.body.innerHTML = `
      <div data-turn-id="turn-42">
        <div class="conversation-block conversation-block--file-changes">
          <div class="fc-file">
            <span class="fc-path">src/alpha.ts</span>
            <span class="fc-action">modified</span>
          </div>
          <div class="fc-file">
            <span class="fc-path">src/beta.rs</span>
            <span class="fc-action">created</span>
          </div>
        </div>
        <div class="ptool-batch-done-edit">
          <span class="ptool-batch-path">src/alpha.ts</span>
          <div class="bdiff-block">
            <div class="bdiff-line bdiff-del"><span class="bdiff-sign">-</span><code>const mode = "old";</code></div>
            <div class="bdiff-line bdiff-add"><span class="bdiff-sign">+</span><code>const mode = "new";</code></div>
          </div>
        </div>
      </div>
    `;

    const files = collectChangedFilesFromDocument(document);
    expect(files).toHaveLength(2);
    expect(files[0].path).toBe('src/alpha.ts');
    expect(files[0].additions).toBe(1);
    expect(files[0].deletions).toBe(1);

    const copied: string[] = [];
    const onClose = vi.fn();
    openDiffReviewDrawer({
      document,
      lang: () => 'en',
      copyText: (text) => { copied.push(text); },
      onClose,
    });

    const dialog = document.querySelector('dialog.drd-dialog');
    expect(dialog).not.toBeNull();
    expect(dialog?.querySelectorAll('.drd-file-item')).toHaveLength(2);
    expect(dialog?.querySelector('.bdiff-word-add')?.textContent).toContain('new');

    const copyBtn = dialog?.querySelector<HTMLButtonElement>('[data-drd-action="copy-path"]');
    copyBtn?.click();
    expect(copied).toEqual(['src/alpha.ts']);
    expect(copyBtn?.textContent?.trim()).toBe('Copied');

    const filter = dialog?.querySelector<HTMLInputElement>('.drd-filter-input')!;
    filter.value = 'beta';
    filter.dispatchEvent(new Event('input', { bubbles: true }));
    expect(dialog?.querySelectorAll('.drd-file-item')).toHaveLength(1);
    expect(dialog?.querySelector('.drd-stage-path')?.textContent).toBe('src/beta.rs');

    closeDiffReviewDrawer();
    expect(document.querySelector('dialog.drd-dialog')).toBeNull();
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
