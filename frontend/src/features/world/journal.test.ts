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
    journals.retry('lead');
    expect(journals.get('lead', '/project').status).toBe('loading');
    await flush();
    expect(journals.get('lead', '/project')).toMatchObject({ status: 'ok', error: '' });
    expect(read).toHaveBeenCalledTimes(2);
    journals.dispose();
  });
});
