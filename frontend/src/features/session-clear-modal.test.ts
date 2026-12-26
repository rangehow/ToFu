// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';

vi.mock('../i18n', () => ({
  t: (key: string, vars?: Record<string, string | number>) => (
    vars ? `${key}:${JSON.stringify(vars)}` : key
  ),
}));

import { openClearSessionModal, type ClearSessionPreview } from './session-clear-modal';

function makePreview(overrides: Partial<ClearSessionPreview> = {}): ClearSessionPreview {
  return {
    conversationId: 'conv-coord-1',
    dryRun: true,
    mode: 'handoff',
    epoch: 0,
    floorOrdinal: 0,
    archivedTurnCount: 36,
    busy: false,
    alreadyClear: false,
    preserved: {
      openTasks: 3,
      activeWorkers: 2,
      openQuestions: 1,
      deliverables: 4,
      pendingQueue: 1,
    },
    ...overrides,
  };
}

afterEach(() => {
  document.body.innerHTML = '';
});

describe('openClearSessionModal', () => {
  it('loads dryRun preview, shows preserved continuity counts, and commits selected mode', async () => {
    const clearSession = vi.fn(async (_convId: string, payload: { mode: 'handoff' | 'blank'; prunePendingQueue?: boolean; dryRun?: boolean }) => {
      if (payload.dryRun) return makePreview();
      return makePreview({ dryRun: false, mode: payload.mode, epoch: 1, floorOrdinal: 36, boundaryTurnId: 'sb_1' });
    });
    const onCleared = vi.fn();

    await openClearSessionModal({
      conversationId: 'conv-coord-1',
      title: 'ACL Lead',
      clearSession,
      onCleared,
    });

    expect(clearSession).toHaveBeenCalledWith('conv-coord-1', { mode: 'handoff', dryRun: true });
    const dialog = document.querySelector<HTMLElement>('.session-clear-dialog');
    expect(dialog).not.toBeNull();
    expect(dialog?.textContent).toContain('36');
    expect(dialog?.textContent).toContain('2');

    // Switch to blank mode and check prunePendingQueue.
    const blankRadio = dialog!.querySelector<HTMLInputElement>('input[value="blank"]')!;
    blankRadio.checked = true;
    blankRadio.dispatchEvent(new Event('change'));

    const queueCheck = dialog!.querySelector<HTMLInputElement>('.session-clear-queue-opt input[type="checkbox"]')!;
    queueCheck.checked = true;
    queueCheck.dispatchEvent(new Event('change'));

    const confirmBtn = dialog!.querySelector<HTMLButtonElement>('.session-clear-btn--primary')!;
    expect(confirmBtn.disabled).toBe(false);
    confirmBtn.click();

    await vi.waitFor(() => {
      expect(onCleared).toHaveBeenCalledTimes(1);
    });
    expect(clearSession).toHaveBeenLastCalledWith('conv-coord-1', {
      mode: 'blank',
      prunePendingQueue: true,
      dryRun: false,
    });
    expect(document.querySelector('.session-clear-dialog')).toBeNull();
  });

  it('disables confirmation with warning when conversation is actively replying', async () => {
    const clearSession = vi.fn(async () => makePreview({ busy: true }));

    await openClearSessionModal({
      conversationId: 'conv-coord-1',
      clearSession,
    });

    const confirmBtn = document.querySelector<HTMLButtonElement>('.session-clear-btn--primary')!;
    const status = document.querySelector<HTMLElement>('.session-clear-status')!;
    expect(confirmBtn.disabled).toBe(true);
    expect(status.hidden).toBe(false);
    expect(status.classList.contains('session-clear-status--warn')).toBe(true);
  });
});
