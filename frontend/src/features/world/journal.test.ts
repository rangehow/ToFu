// @vitest-environment jsdom
/** A failed journal read is a visible failure with its reason, not a render-driven retry loop: the panel's
 * Retry (or the project channel's own lead_deliverable hint) is the only thing that reads again. */
import { describe, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import { createJournals } from './journal';
import type { DeliverablesSource } from './live';

const page = { conversationId: 'lead', items: [], nextCursor: null, tasks: [], otherCount: 0 };
const flush = async () => { for (let index = 0; index < 8; index += 1) await Promise.resolve(); };

function source(read: DeliverablesSource['read']): DeliverablesSource {
  return { read, subscribe: () => () => {} };
}

describe('office journal reads', () => {
  it('reports one failed read with its reason and does not retry just because the panel rendered', async () => {
    const read = vi.fn(async () => { throw Object.assign(new Error('upstream exploded'), { status: 500 }); });
    const journals = createJournals(source(read), () => {});
    const first = journals.get('lead', '/project');
    expect(first.status).toBe('loading');
    await flush();
    expect(journals.get('lead', '/project')).toMatchObject({ status: 'error', error: 'HTTP 500' });
    journals.get('lead', '/project');
    await flush();
    expect(read).toHaveBeenCalledTimes(1);
    journals.dispose();
  });

  it('names a timeout and reads again only when the owner asks', async () => {
    const read = vi.fn()
      .mockRejectedValueOnce(Object.assign(new Error('timed out'), { code: 'timeout' }))
      .mockResolvedValueOnce(page);
    const journals = createJournals(source(read), () => {});
    journals.get('lead', '/project');
    await flush();
    expect(journals.get('lead', '/project')).toMatchObject({ status: 'error', error: t('err.k.timeout.chip') });
    journals.retry('lead', '/project');
    expect(journals.get('lead', '/project').status).toBe('loading');
    await flush();
    expect(journals.get('lead', '/project')).toMatchObject({ status: 'ok', error: '' });
    expect(read).toHaveBeenCalledTimes(2);
    journals.dispose();
  });
});


it('replaces one stranded read on reconnect and fences late results even when abort is ignored', async () => {
  let hint!: (id: string, reason?: 'reconnect') => void;
  let oldResolve!: (value: typeof page) => void, recoveryResolve!: (value: typeof page) => void;
  const old = new Promise<typeof page>(resolve => { oldResolve = resolve; });
  const recovery = new Promise<typeof page>(resolve => { recoveryResolve = resolve; });
  const read = vi.fn().mockImplementationOnce(() => old).mockImplementationOnce(() => recovery).mockResolvedValue(page);
  const changes = vi.fn();
  const journals = createJournals({ read, subscribe: callback => { hint = callback; return () => {}; } }, changes);
  try {
    journals.get('lead', '/project');
    const oldSignal = read.mock.calls[0][3] as AbortSignal;
    hint('', 'reconnect'); hint('', 'reconnect'); hint('', 'reconnect');
    expect(oldSignal.aborted).toBe(true);
    expect(read).toHaveBeenCalledTimes(2);
    oldResolve({ ...page, items: [{ id: 'stale' } as never] }); await flush();
    expect(journals.get('lead', '/project').status).toBe('loading');
    expect(read).toHaveBeenCalledTimes(2);
    recoveryResolve(page); await flush();
    expect(journals.get('lead', '/project')).toMatchObject({ status: 'ok', items: [] });
    expect(read).toHaveBeenCalledTimes(3); // duplicate reconnects share one follow-up
    console.info('synthetic-journal-reconnect', JSON.stringify({ initial: 1, recovery: 1, coalescedFollowup: 1, oldAborted: oldSignal.aborted }));
  } finally { journals.dispose(); oldResolve(page); recoveryResolve(page); }
});

it('isolates the same synthetic conversation address across projects and retires a closed panel', async () => {
  const pending = new Map<string, (value: typeof page) => void>();
  const read = vi.fn((_id: string, path: string, _cursor: string | null, _signal: AbortSignal) =>
    new Promise<typeof page>(resolve => pending.set(path, resolve)));
  const changes = vi.fn();
  const journals = createJournals(source(read), changes);
  try {
    journals.get('lead', '/a'); journals.close('lead', '/a');
    journals.get('lead', '/b');
    const signalA = read.mock.calls[0][3] as AbortSignal;
    expect(signalA.aborted).toBe(true);
    pending.get('/b')!({ ...page, items: [{ id: 'b' } as never] }); await flush();
    pending.get('/a')!({ ...page, items: [{ id: 'a' } as never] }); await flush();
    expect(journals.get('lead', '/b').items.map(item => item.id)).toEqual(['b']);
    journals.get('lead', '/a');
    expect(read).toHaveBeenCalledTimes(3);
    expect(journals.get('lead', '/a').status).toBe('loading');
  } finally { journals.dispose(); }
});

it('makes a cancelled hung read explicit and allows a fresh retry', async () => {
  const read = vi.fn().mockImplementationOnce(() => new Promise(() => {})).mockResolvedValue(page);
  const journals = createJournals(source(read), () => {});
  try {
    journals.get('lead', '/project');
    const signal = read.mock.calls[0][3] as AbortSignal;
    journals.cancel('lead', '/project');
    expect(signal.aborted).toBe(true);
    expect(journals.get('lead', '/project')).toMatchObject({ status: 'error', error: t('err.k.aborted.chip') });
    journals.retry('lead', '/project'); await flush();
    expect(journals.get('lead', '/project').status).toBe('ok');
  } finally { journals.dispose(); }
});
