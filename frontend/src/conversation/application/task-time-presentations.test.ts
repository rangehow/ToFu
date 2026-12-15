import { expect, it } from 'vitest';
import { createTaskTimePresentations } from './task-time-presentations';
import type { AutomationManagementPresentationPage } from '../../api/automation.generated';

it('coalesces mount reads, preserves a pending wake and cancels a previous visit', async () => {
  const calls: Array<{ signal: AbortSignal; resolve(page: AutomationManagementPresentationPage): void }> = [];
  let paints = 0;
  const loader = createTaskTimePresentations({
    load: (_conversation, _attempt, signal) => new Promise((resolve) => calls.push({ signal, resolve })),
    changed: () => { paints += 1; },
  });
  loader.refresh('conv', ['attempt']);
  loader.refresh('conv', ['attempt']);
  expect(calls).toHaveLength(1);
  loader.refresh('conv', ['attempt'], true);
  calls[0].resolve({ items: [], nextCursor: '' });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(calls).toHaveLength(2);
  loader.refresh('next', ['next-attempt']);
  expect(calls[1].signal.aborted).toBe(true);
  calls[1].resolve({ items: [{ id:'a'.repeat(64),runId:'run',stepId:'show',conversationId:'conv',
    attemptId:'attempt',turnId:'turn',output:{text:'old',startedAt:1,timezone:'UTC'} }],nextCursor:'' });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(loader.values.size).toBe(0);
  expect(paints).toBe(0);
  loader.refresh('next', []);
  expect(calls[2].signal.aborted).toBe(true);
  loader.dispose();
});

it('reuses settled attempt presentations across warm conversation revisits without refetching', async () => {
  let loads = 0;
  const loader = createTaskTimePresentations({
    load: async (conversationId, attemptId) => {
      loads += 1;
      return {
        items: [{ id: 'b'.repeat(64), runId: 'run', stepId: 'show', conversationId, attemptId,
          turnId: 'turn', output: { text: 'settled', startedAt: 1, timezone: 'UTC' } }],
        nextCursor: '',
      };
    },
    changed: () => {},
  });
  loader.refresh('conv-a', ['att-1']);
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(loads).toBe(1);
  expect(loader.values.get('att-1')).toHaveLength(1);
  // Switch away and back without force: restores settled data with 0 extra reads.
  loader.refresh('conv-b', []);
  expect(loader.values.size).toBe(0);
  loader.refresh('conv-a', ['att-1']);
  expect(loads).toBe(1);
  expect(loader.values.get('att-1')).toHaveLength(1);
  // Explicit force refresh still fetches fresh data.
  loader.refresh('conv-a', ['att-1'], true);
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(loads).toBe(2);
  loader.dispose();
});

it('preserves settled attempt cache across viewport scroll-window shifts without refetching', async () => {
  let loads = 0;
  const loader = createTaskTimePresentations({
    load: async () => {
      loads += 1;
      return { items: [], nextCursor: '' };
    },
    changed: () => {},
  });
  loader.refresh('conv-scroll', ['att-1', 'att-2']);
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(loads).toBe(2);
  // Scroll away (att-1 leaves viewport, att-3 enters) and scroll back (att-1 re-enters).
  loader.refresh('conv-scroll', ['att-2', 'att-3']);
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(loads).toBe(3);
  loader.refresh('conv-scroll', ['att-1', 'att-2']);
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(loads).toBe(3);
  loader.dispose();
});
