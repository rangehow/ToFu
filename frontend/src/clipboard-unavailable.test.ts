// @vitest-environment jsdom
/** Unit specs ensuring missing/partial navigator.clipboard uses explicit localized branches. */
import { afterEach, describe, expect, it, vi } from 'vitest';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: string): string;
}>('node:fs');
const { resolve } = await vi.importActual<{
  resolve(...paths: string[]): string;
}>('node:path');
const { cwd } = await vi.importActual<{ cwd(): string }>('node:process');

const { toastSpy, catalog } = vi.hoisted(() => ({
  toastSpy: vi.fn(),
  catalog: {
    'sidebar.copyConvId': 'ID をコピー',
    'projectCoordination.referenceCopied': 'コピーしました',
    'projectCoordination.referenceCopyFailed': '参照 ID のコピーに失敗しました',
  } as Record<string, string>,
}));
vi.mock('./ui', () => ({
  createButton: (opts: { label: string; title?: string; onClick?: (ev: MouseEvent) => void }) => {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.textContent = opts.label;
    if (opts.title) btn.title = opts.title;
    if (opts.onClick) btn.addEventListener('click', opts.onClick);
    return btn;
  },
  toast: toastSpy,
}));

vi.mock('./i18n', () => ({
  t: (key: string) => catalog[key] ?? key,
}));

import { renderBackgroundActivityAgent } from './background-activity-presentation';
import { createCoordinatorConversationId } from './features/coordinator-conversation-id';

const originalClipboardDescriptor = Object.getOwnPropertyDescriptor(navigator, 'clipboard');

afterEach(() => {
  toastSpy.mockReset();
  document.body.innerHTML = '';
  if (originalClipboardDescriptor) {
    Object.defineProperty(navigator, 'clipboard', originalClipboardDescriptor);
  } else {
    delete (navigator as unknown as Record<string, unknown>).clipboard;
  }
  vi.restoreAllMocks();
});

describe('clipboard unavailable handling without raw English throws', () => {
  it('contains no hardcoded "Clipboard unavailable" throw in either TS module', () => {
    const bgSrc = readFileSync(resolve(cwd(), 'frontend/src/background-activity-presentation.ts'), 'utf8');
    const coordSrc = readFileSync(resolve(cwd(), 'frontend/src/features/coordinator-conversation-id.ts'), 'utf8');
    expect(bgSrc).not.toContain('Clipboard unavailable');
    expect(coordSrc).not.toContain('Clipboard unavailable');
  });

  it.each([
    ['undefined clipboard', undefined],
    ['clipboard without writeText', {}],
  ])('renderBackgroundActivityAgent sets localized copyFailed tooltip on %s', async (_label, clipboardValue) => {
    Object.defineProperty(navigator, 'clipboard', { value: clipboardValue, configurable: true });
    const row = renderBackgroundActivityAgent(
      document,
      { id: 'agent-123', role: 'worker', status: 'running' },
      (key, fallback) => (key === 'convLifecycle.copyFailed' ? 'コピー失敗' : fallback),
    );
    document.body.appendChild(row);
    const btn = row.querySelector<HTMLButtonElement>('.bg-act-agent-id')!;
    btn.click();
    await Promise.resolve();
    expect(btn.title).toBe('コピー失敗');
    expect(btn.getAttribute('aria-label')).toBe('コピー失敗');
  });

  it.each([
    ['undefined clipboard', undefined],
    ['clipboard without writeText', {}],
  ])('createCoordinatorConversationId emits localized warning toast on %s and re-enables button', async (_label, clipboardValue) => {
    Object.defineProperty(navigator, 'clipboard', { value: clipboardValue, configurable: true });
    const btn = createCoordinatorConversationId(() => 'conv-abc-999');
    document.body.appendChild(btn);
    btn.click();
    await Promise.resolve();
    expect(toastSpy).toHaveBeenCalledTimes(1);
    expect(toastSpy).toHaveBeenCalledWith('conv-abc-999', {
      title: '参照 ID のコピーに失敗しました',
      variant: 'warning',
      duration: 0,
    });
    expect(btn.disabled).toBe(false);
  });
});
