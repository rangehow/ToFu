// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { setUiTranslator } from './i18n-port';
import { dismissAllToasts, toast } from './toast';

describe('toast timer hygiene and accessibility', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    document.body.innerHTML = '';
    setUiTranslator((key) => (key === 'common.close' ? '关闭' : key));
  });

  afterEach(() => {
    dismissAllToasts();
    setUiTranslator(null);
    vi.useRealTimers();
  });

  it('clears pending auto-dismiss timers on dismissAllToasts()', () => {
    toast('First notice', { duration: 4000 });
    toast('Second notice', { duration: 4000 });
    expect(vi.getTimerCount()).toBe(2);
    dismissAllToasts();
    expect(vi.getTimerCount()).toBe(0);
    expect(document.querySelector('.ui-toast-region')).toBeNull();
  });

  it('clears evicted toast timers when exceeding MAX_VISIBLE and schedules no timer for duration=0', () => {
    toast('Persistent', { duration: 0 });
    expect(vi.getTimerCount()).toBe(0);
    for (let i = 0; i < 6; i += 1) {
      toast(`Notice ${i}`, { duration: 3000 });
    }
    expect(document.querySelectorAll('.ui-toast')).toHaveLength(4);
    expect(vi.getTimerCount()).toBe(4);
    vi.advanceTimersByTime(3000);
    expect(document.querySelectorAll('.ui-toast')).toHaveLength(0);
    expect(vi.getTimerCount()).toBe(0);
  });

  it('renders localized close label, conversation source badge, click/keyboard jump, and hover pause', () => {
    const onJump = vi.fn();
    const handle = toast('', {
      variant: 'success',
      title: 'Task complete',
      detail: 'Finished indexing',
      hint: 'Click to open',
      source: { label: 'from', title: 'Research Thread' },
      duration: 4000,
      onClick: onJump,
    });
    const closeBtn = handle.el.querySelector<HTMLButtonElement>('.ui-toast__close');
    expect(closeBtn?.getAttribute('aria-label')).toBe('关闭');
    expect(handle.el.querySelector('.ui-toast__source-title')?.textContent).toBe('Research Thread');
    expect(handle.el.querySelector('.ui-toast__hint')?.textContent).toBe('Click to open');

    // Hover pauses timer
    handle.el.dispatchEvent(new MouseEvent('mouseenter'));
    vi.advanceTimersByTime(5000);
    expect(handle.el.isConnected).toBe(true);

    // Keyboard Enter triggers onClick and dismisses
    const body = handle.el.querySelector<HTMLElement>('.ui-toast__body')!;
    expect(body.getAttribute('role')).toBe('button');
    body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(onJump).toHaveBeenCalledTimes(1);
    expect(handle.el.isConnected).toBe(false);
  });

  it('keeps icon, message and close vertically centered (no top-aligned drift)', () => {
    const handle = toast('已插入当前回复,将在下一个工具调用边界注入', { variant: 'success', duration: 0 });
    expect(handle.el.classList.contains('ui-toast--success')).toBe(true);
    expect(handle.el.querySelector('.ui-toast__message')?.textContent).toContain('已插入当前回复');
    expect(handle.el.querySelector('.ui-toast__icon')).not.toBeNull();
    expect(handle.el.querySelector('.ui-toast__close')).not.toBeNull();
    expect(handle.el.querySelector('.ui-toast__body')?.parentElement).toBe(handle.el);
  });

  it('uses popover="manual" on toast region, pauses on focusin, and keeps action button outside role="button"', () => {
    const onJump = vi.fn();
    const onUndo = vi.fn();
    const handle = toast('Saved', {
      duration: 3000,
      onClick: onJump,
      action: { label: 'Undo', onClick: onUndo },
    });
    const region = document.querySelector<HTMLElement>('.ui-toast-region')!;
    expect(region.getAttribute('popover')).toBe('manual');
    const body = handle.el.querySelector<HTMLElement>('.ui-toast__body')!;
    const actionBtn = handle.el.querySelector<HTMLButtonElement>('.ui-toast__action')!;
    expect(body.contains(actionBtn)).toBe(false);

    // focusin pauses timer; focusout resumes
    handle.el.dispatchEvent(new FocusEvent('focusin', { bubbles: true }));
    vi.advanceTimersByTime(5000);
    expect(handle.el.isConnected).toBe(true);
    handle.el.dispatchEvent(new FocusEvent('focusout', { bubbles: true, relatedTarget: null }));
    vi.advanceTimersByTime(3100);
    expect(handle.el.isConnected).toBe(false);
  });
});
