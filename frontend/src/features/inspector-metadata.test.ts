// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest';
import { renderInspectorMetadata } from './inspector-metadata';
import { createInspectorPayloads } from './inspector-payloads';
import { createInspectorInline } from './inspector-inline';

const labels: Record<string, string> = {
  'ri.metadataNote': 'Native receipt note',
  'ri.metadataStarted': 'Started',
  'ri.metadataModel': 'Model',
  'ri.metadataTokensIn': 'Input tokens',
  'ri.metadataTokensOut': 'Output tokens',
};
const translate = (key: string) => labels[key] || key;

afterEach(() => { document.body.replaceChildren(); });

describe('native metadata-only inspector receipt', () => {
  it('shows the retained model, timing and token facts without inventing messages', () => {
    const host = document.createElement('div');
    document.body.append(host);
    renderInspectorMetadata(host, {
      messages: [], metadataOnly: true, roundNum: 2, ts: 1700000000000,
      model: 'gpt-4.1', tokensIn: 120, tokensOut: 8,
    }, translate, () => '2026-12-20 12:00:00');
    expect(host.querySelector('.ri-metadata-note')!.textContent).toBe('Native receipt note');
    const facts = Array.from(host.querySelectorAll('.ri-metadata-facts dt'))
      .map(node => node.textContent);
    expect(facts).toEqual(['Started', 'Model', 'Input tokens', 'Output tokens']);
    expect(Array.from(host.querySelectorAll('.ri-metadata-facts dd'))
      .map(node => node.textContent)).toEqual(['2026-12-20 12:00:00', 'gpt-4.1', '120', '8']);
    expect(host.querySelector('.debug-msg-block')).toBeNull();
  });

  it('omits facts the receipt did not record and keeps the note visible', () => {
    const host = document.createElement('div');
    document.body.append(host);
    renderInspectorMetadata(host, { messages: [], metadataOnly: true, roundNum: 1 }, translate);
    expect(host.querySelector('.ri-metadata-note')!.textContent).toBe('Native receipt note');
    expect(host.querySelector('.ri-metadata-facts')).toBeNull();
  });

  it('resolves metadata-only server receipts without caching them as historical evidence', async () => {
    let reads = 0;
    const owner = createInspectorPayloads({
      snapshots: () => undefined,
      live: () => false,
      log: () => {},
      read: async (_task, round, _turn, kind) => {
        reads++;
        return kind !== 'state' ? { roundNum: round, metadataOnly: true, ts: 1700000000000, messages: [] } : null;
      },
    });
    const first = await owner.round('conversation-attempt:a1', 1, '');
    expect(first?.kind).toBe('request');
    expect(first?.payload.metadataOnly).toBe(true);
    expect(first?.payload.ts).toBe(1700000000000);
    await owner.round('conversation-attempt:a1', 1, '');
    expect(reads).toBe(4);
  });

  it('renders metadata-only inline receipts instead of the expired/unavailable notice', async () => {
    document.body.innerHTML = '<div data-prn="1"><span data-ri-state="conversation-attempt:a1:1" data-ri-turn=""></span></div>';
    const anchor = document.querySelector<HTMLElement>('[data-ri-state]')!;
    const inline = createInspectorInline({
      round: async () => ({
        kind: 'request',
        payload: { messages: [], metadataOnly: true, roundNum: 1, model: 'gpt-4.1',
          tokensIn: 120, tokensOut: 8, ts: 1700000000000 },
      }),
      increment: async () => null,
      detached: async () => {},
      translate,
      absoluteTime: () => '2026-12-20 12:00:00',
      render: () => {},
      characters: () => 0,
      expand: () => {},
      failed: () => {},
    });
    await inline.open('conversation-attempt:a1', 1, anchor);
    await new Promise(resolve => setTimeout(resolve, 0));
    const panel = document.querySelector('.ri-state-panel')!;
    expect(panel.querySelector('.ri-metadata')).not.toBeNull();
    expect(panel.textContent).toContain('Native receipt note');
    expect(panel.textContent).toContain('gpt-4.1');
    expect(panel.textContent).not.toContain('ri.stateEmpty');
  });
});
