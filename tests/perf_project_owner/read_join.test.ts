import { expect, it } from 'vitest';
import { createSameTaskReadJoin } from '../../frontend/src/features/project-coordination-read-join';

it('shares synchronous callers only until its retirement microtask', async () => {
  const join = createSameTaskReadJoin();
  let starts = 0;
  const read = async () => { starts++; return 'synthetic'; };
  const first = join(['binding', '/synthetic'], undefined, read);
  const second = join(['binding', '/synthetic'], undefined, read);
  expect(starts).toBe(1);
  await Promise.resolve(); // join's queued retirement microtask runs first
  const later = join(['binding', '/synthetic'], undefined, read);
  expect(starts).toBe(2);
  expect(await Promise.all([first, second, later])).toEqual(['synthetic', 'synthetic', 'synthetic']);
});

it('does not start a read for a caller already cancelled', async () => {
  const join = createSameTaskReadJoin();
  const controller = new AbortController();
  controller.abort();
  let starts = 0;
  const result = join(['binding', '/synthetic'], controller.signal,
    async () => { starts++; return 'synthetic'; });
  await expect(result).rejects.toBe(controller.signal.reason);
  // Correctness expectation, not a statement of current behavior: a
  // pre-cancelled demand should have no underlying read side effect.
  expect(starts).toBe(0);
});
