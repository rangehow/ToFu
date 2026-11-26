// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import type { OutboxItemView } from '../../api/channels.generated';
import { outboxCard, type CommandView, type OutboxCopy, type OutboxDecisions } from './channel-settings-view';

const copy: OutboxCopy = {
  title: 'Outbox', empty: 'Empty', approve: 'Approve', discard: 'Discard',
  state: (state) => state,
};
const view: CommandView = {
  isCurrent: () => true,
  reload: async () => {},
  pendingLabel: 'Working',
  failure: (error) => String(error),
};
const decide: OutboxDecisions = { approve: async () => {}, discard: async () => {} };

function item(overrides: Partial<OutboxItemView> = {}): OutboxItemView {
  return {
    id: 'ob1', thread: 'wechat:uid:fixture', threadTitle: 'fixture', text: 'hello', replyTo: null,
    state: 'failed', origin: { kind: 'tool', conversationId: 'c', turnId: 't' },
    createdAtMs: 1, updatedAtMs: 2, externalId: null, error: 'context_expired',
    errorDetail: 'iLink sendmessage returned -2: prepare failed',
    attachments: [], approvalCode: '0A1B2C', authority: 'nonhuman', decision: null, ...overrides,
  };
}

describe('channel outbox failure text', () => {
  it('shows the typed code together with the provider reason', () => {
    const card = outboxCard([item()], copy, view, decide);
    expect(card.querySelector('.channel-outbox-error')?.textContent)
      .toBe('context_expired — iLink sendmessage returned -2: prepare failed');
  });

  it('keeps the typed code alone when the provider gave no reason', () => {
    const card = outboxCard([item({ errorDetail: null })], copy, view, decide);
    expect(card.querySelector('.channel-outbox-error')?.textContent).toBe('context_expired');
  });
});
