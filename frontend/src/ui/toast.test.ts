// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { dismissAllToasts, toast } from './toast';

describe('toast timer hygiene', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    document.body.innerHTML = '';
  });

  afterEach(() => {
    dismissAllToasts();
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
});
