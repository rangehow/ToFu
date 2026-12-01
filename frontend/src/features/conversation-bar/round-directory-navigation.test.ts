// @vitest-environment jsdom
import { expect, it } from 'vitest';
import type { ConversationRoundDirectory } from '../../api/conversation-sync.generated';
import { createTurnState } from '../../conversation/domain/turn-store';
import { createExactTurnNavigation } from './round-directory-navigation';

it('repaints an unchanged bar on every streamed commit without a DOM write', async () => {
  const host = document.createElement('nav');
  host.id = 'turnNav';
  document.body.replaceChildren(host);
  const state = createTurnState('conv');
  state.turnsById.human = { turnId: 'human', actor: 'human', projection: { content: 'question' } } as never;
  state.laneOrder.main = ['human'];
  const page = { totalRounds: 1, activeRound: 1,
    entries: [{ turnId: 'human', roundNumber: 1, actor: 'human' }] } as unknown as ConversationRoundDirectory;
  const nav = createExactTurnNavigation({
    host, translate: key => key, scrollToTurn: () => undefined,
    directoryKey: () => 'head-1', directory: async () => page,
  });
  nav.update('conv', state);
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(host.querySelector('.turn-nav-readout')?.textContent).toBe('1 / 1');
  const observer = new MutationObserver(() => undefined);
  observer.observe(host, { subtree: true, childList: true, attributes: true, characterData: true });
  for (let commit = 0; commit < 3; commit += 1) nav.update('conv', state);
  expect(observer.takeRecords().map(record => `${(record.target as Element).className}@${record.attributeName}`)).toEqual([]);
  observer.disconnect();
  nav.destroy();
});

it('reuses revision-matched directory snapshots on warm revisits and defers unhydrated reads', async () => {
  const host = document.createElement('nav');
  document.body.replaceChildren(host);
  const stateA = createTurnState('conv-a');
  stateA.turnsById.h1 = { turnId: 'h1', actor: 'human', projection: { content: 'a1' } } as never;
  stateA.laneOrder.main = ['h1'];
  const stateB = createTurnState('conv-b');
  stateB.turnsById.b1 = { turnId: 'b1', actor: 'human', projection: { content: 'b1' } } as never;
  stateB.laneOrder.main = ['b1'];
  const keys: Record<string, string> = { 'conv-a': 'rev-a1', 'conv-b': 'rev-b1', 'conv-cold': '' };
  const calls: string[] = [];
  const nav = createExactTurnNavigation({
    host, translate: key => key, scrollToTurn: () => undefined,
    directoryKey: id => keys[id] ?? '',
    directory: async id => {
      calls.push(id);
      if (id === 'conv-a') {
        return { totalRounds: 1, activeRound: 1, entries: [{ turnId: 'h1', roundNumber: 1, actor: 'human' }] } as unknown as ConversationRoundDirectory;
      }
      return { totalRounds: 1, activeRound: 1, entries: [{ turnId: 'b1', roundNumber: 1, actor: 'human' }] } as unknown as ConversationRoundDirectory;
    },
  });
  // Unhydrated cold conversation (empty directoryKey, no turns) does not fire a premature read.
  nav.update('conv-cold', createTurnState('conv-cold'));
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(calls).toEqual([]);
  // Load A, switch to B, then revisit A with unchanged revision -> 0 extra reads for A.
  nav.update('conv-a', stateA);
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(calls).toEqual(['conv-a']);
  nav.update('conv-b', stateB);
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(calls).toEqual(['conv-a', 'conv-b']);
  nav.update('conv-a', stateA);
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(calls).toEqual(['conv-a', 'conv-b']);
  expect(host.querySelector('.turn-nav-readout')?.textContent).toBe('1 / 1');
  // Advancing conv-a's revision invalidates the cached snapshot and re-reads.
  keys['conv-a'] = 'rev-a2';
  nav.update('conv-a', stateA);
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(calls).toEqual(['conv-a', 'conv-b', 'conv-a']);
  nav.destroy();
});
