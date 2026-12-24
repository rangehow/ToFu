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
});
