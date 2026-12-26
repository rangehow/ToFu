// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';
import { installViewportHeightGuard } from './viewport';

it('coalesces mobile keyboard geometry, preserves reader intent and retires every delivery', () => {
  const visual = new EventTarget() as VisualViewport;
  let height = 800;
  Object.defineProperty(visual, 'height', { get: () => height });
  vi.stubGlobal('visualViewport', visual);
  const frames: FrameRequestCallback[] = [];
  vi.spyOn(window, 'requestAnimationFrame').mockImplementation(callback => { frames.push(callback); return frames.length; });
  vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => {});
  const follow = vi.fn();
  const input = document.createElement('textarea'); input.id = 'userInput';
  input.scrollIntoView = vi.fn(); document.body.append(input); input.focus();
  const previous = document.body.style.height;
  const dispose = installViewportHeightGuard(window, document, {
    isMobileViewport: () => true, maintainConversationFollow: follow,
  });
  const flush = () => frames.splice(0).forEach(callback => callback(0));
  try {
    flush(); follow.mockClear();
    height = 400;
    for (let i = 0; i < 30; i += 1) visual.dispatchEvent(new Event('resize'));
    expect(frames).toHaveLength(1);
    flush();
    expect(document.body.style.height).toBe('400px');
    expect(input.scrollIntoView).not.toHaveBeenCalled();
    expect(follow).toHaveBeenCalledTimes(1);
    height = 800; visual.dispatchEvent(new Event('resize')); flush();
    expect(document.body.style.height).toBe('800px');
    expect(follow).toHaveBeenCalledTimes(2);
    // Disposal must fence callbacks even if native cancellation fails.
    height = 300; visual.dispatchEvent(new Event('resize')); dispose(); flush();
    visual.dispatchEvent(new Event('resize')); flush();
    expect(document.body.style.height).toBe(previous);
    expect(follow).toHaveBeenCalledTimes(2);
  } finally { dispose(); input.remove(); vi.restoreAllMocks(); vi.unstubAllGlobals(); }
});

it('ignores visualViewport height shrink caused by pinch-zoom (scale > 1.01)', () => {
  const visual = new EventTarget() as VisualViewport;
  let height = 800;
  let scale = 1;
  let offsetTop = 0;
  Object.defineProperty(visual, 'height', { get: () => height });
  Object.defineProperty(visual, 'scale', { get: () => scale });
  Object.defineProperty(visual, 'offsetTop', { get: () => offsetTop });
  vi.stubGlobal('visualViewport', visual);
  const prevInnerHeight = Object.getOwnPropertyDescriptor(window, 'innerHeight');
  Object.defineProperty(window, 'innerHeight', { value: 844, configurable: true, writable: true });
  const frames: FrameRequestCallback[] = [];
  vi.spyOn(window, 'requestAnimationFrame').mockImplementation(cb => { frames.push(cb); return frames.length; });
  vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => {});
  const dispose = installViewportHeightGuard(window, document, { isMobileViewport: () => true });
  const flush = () => frames.splice(0).forEach(cb => cb(0));
  try {
    expect(document.documentElement.style.getPropertyValue('--vh100')).toBe('800px');
    // Pinch zoom to 2x shrinks visualViewport.height to 400; layout must NOT collapse.
    scale = 2;
    height = 400;
    offsetTop = 120;
    visual.dispatchEvent(new Event('resize'));
    flush();
    expect(document.documentElement.style.getPropertyValue('--vh100')).toBe('844px');
    expect(document.documentElement.style.getPropertyValue('--vv-offset-top')).toBe('0px');
    // Returning to scale 1 with virtual keyboard active applies visualViewport height & offset.
    scale = 1;
    height = 520;
    offsetTop = 24;
    visual.dispatchEvent(new Event('resize'));
    flush();
    expect(document.documentElement.style.getPropertyValue('--vh100')).toBe('520px');
    expect(document.documentElement.style.getPropertyValue('--vv-offset-top')).toBe('24px');
  } finally {
    dispose();
    if (prevInnerHeight) Object.defineProperty(window, 'innerHeight', prevInnerHeight);
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  }
});

it('applies initial viewport height once without scheduling a redundant post-boot frame, and still schedules on resize', () => {
  const frames: FrameRequestCallback[] = [];
  const rafSpy = vi.spyOn(window, 'requestAnimationFrame').mockImplementation(callback => {
    frames.push(callback);
    return frames.length;
  });
  vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => {});
  const prevInnerHeight = Object.getOwnPropertyDescriptor(window, 'innerHeight');
  Object.defineProperty(window, 'innerHeight', { value: 900, configurable: true, writable: true });
  const isMobileViewport = vi.fn(() => false);
  const maintainConversationFollow = vi.fn();
  const dispose = installViewportHeightGuard(window, document, {
    isMobileViewport,
    maintainConversationFollow,
  });
  try {
    expect(isMobileViewport).toHaveBeenCalledTimes(1);
    expect(maintainConversationFollow).toHaveBeenCalledTimes(1);
    expect(document.documentElement.style.getPropertyValue('height')).toBe('900px');
    expect(document.documentElement.style.getPropertyPriority('height')).toBe('important');
    expect(document.body.style.getPropertyValue('height')).toBe('900px');
    expect(document.documentElement.style.getPropertyValue('--vh100')).toBe('900px');
    expect(rafSpy).not.toHaveBeenCalled();
    expect(frames).toHaveLength(0);

    Object.defineProperty(window, 'innerHeight', { value: 760, configurable: true, writable: true });
    window.dispatchEvent(new Event('resize'));
    expect(frames).toHaveLength(1);
    frames.splice(0).forEach(callback => callback(0));
    expect(isMobileViewport).toHaveBeenCalledTimes(2);
    expect(maintainConversationFollow).toHaveBeenCalledTimes(2);
    expect(document.documentElement.style.getPropertyValue('height')).toBe('760px');
    expect(document.body.style.getPropertyValue('height')).toBe('760px');
    expect(document.documentElement.style.getPropertyValue('--vh100')).toBe('760px');
  } finally {
    dispose();
    if (prevInnerHeight) Object.defineProperty(window, 'innerHeight', prevInnerHeight);
    vi.restoreAllMocks();
  }
});
