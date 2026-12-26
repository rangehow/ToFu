// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest';
import { closeLivePreview, normalizePreviewUrl, openLivePreview } from './index';

describe('live-preview surface', () => {
  afterEach(() => {
    closeLivePreview();
    document.body.innerHTML = '';
    localStorage.clear();
  });

  it('validates preview URLs safely and rejects javascript: schemes', () => {
    expect(normalizePreviewUrl('127.0.0.1:5173')).toEqual({ ok: true, url: 'http://127.0.0.1:5173' });
    expect(normalizePreviewUrl('javascript:alert(1)').ok).toBe(false);
  });

  it('rejects unvalidated initialUrl and localStorage URL schemes on mount', () => {
    localStorage.setItem('tofu_live_preview_last_url', 'javascript:alert(1)');
    openLivePreview({
      document,
      lang: () => 'en',
      initialUrl: 'data:text/html,<script>alert(1)</script>',
    });
    const dialog = document.querySelector<HTMLDialogElement>('dialog.lp-dialog')!;
    const frame = dialog.querySelector<HTMLIFrameElement>('iframe.lp-frame');
    expect(frame).toBeNull();
    expect(dialog.innerHTML).not.toContain('javascript:');
    expect(dialog.innerHTML).not.toContain('data:text/html');
  });

  it('navigates presets, switches viewport presets, reloads, and sends URL to composer', () => {
    const sent: string[] = [];
    openLivePreview({
      document,
      lang: () => 'en',
      onSendToAgent: (text) => { sent.push(text); },
    });

    const dialog = document.querySelector<HTMLDialogElement>('dialog.lp-dialog')!;
    dialog.querySelector<HTMLButtonElement>('[data-lp-preset="http://127.0.0.1:5173"]')!.click();
    const frame = dialog.querySelector<HTMLIFrameElement>('iframe.lp-frame')!;
    expect(frame.src).toContain('http://127.0.0.1:5173');

    dialog.querySelector<HTMLButtonElement>('[data-lp-vp="mobile"]')!.click();
    expect(dialog.querySelector<HTMLElement>('.lp-stage')?.dataset.viewport).toBe('mobile');

    dialog.querySelector<HTMLButtonElement>('[data-lp-action="reload"]')!.click();
    expect(dialog.querySelector<HTMLIFrameElement>('iframe.lp-frame')?.src).toContain('_tofu_r=1');

    dialog.querySelector<HTMLButtonElement>('[data-lp-action="send-to-agent"]')!.click();
    expect(sent).toHaveLength(1);
    expect(sent[0]).toContain('http://127.0.0.1:5173');
    expect(sent[0]).toContain('mobile');
  });

  it('blocks same-origin preview URLs, preserves #hash fragments on reload, and navigates instead of closing when already open with initialUrl', () => {
    expect(normalizePreviewUrl('http://localhost:15000/app', 'http://localhost:15000').ok).toBe(false);
    expect(normalizePreviewUrl('http://127.0.0.1:5173/#/dashboard', 'http://localhost:15000').ok).toBe(true);

    openLivePreview({ document, lang: () => 'en', initialUrl: 'http://127.0.0.1:5173/#/dashboard' });
    const dialog = document.querySelector<HTMLDialogElement>('dialog.lp-dialog')!;
    dialog.querySelector<HTMLButtonElement>('[data-lp-action="reload"]')!.click();
    const reloadedSrc = dialog.querySelector<HTMLIFrameElement>('iframe.lp-frame')!.src;
    expect(reloadedSrc).toBe('http://127.0.0.1:5173/?_tofu_r=1#/dashboard');

    // Calling openLivePreview with a new initialUrl navigates in place instead of closing
    openLivePreview({ document, lang: () => 'en', initialUrl: 'http://127.0.0.1:3000/docs' });
    expect(document.querySelector('dialog.lp-dialog')).toBe(dialog);
    expect(dialog.querySelector<HTMLIFrameElement>('iframe.lp-frame')?.src).toContain('http://127.0.0.1:3000/docs');
  });
});
