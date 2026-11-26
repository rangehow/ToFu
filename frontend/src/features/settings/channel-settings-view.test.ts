// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import type { OutboxItemView } from '../../api/channels.generated';
import zh from '../../i18n/locales/zh.json';

const { RECOVERY } = vi.hoisted(() => ({
  RECOVERY: 'Send ClawBot any message in WeChat, then ask Tofu to send again — no QR re-scan is needed.',
}));
vi.mock('../../i18n', () => ({
  t: (key: string) => key === 'settings.channels.outbox.contextExpired' ? RECOVERY : key,
}));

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
  it('ships recovery copy that tells the owner how to restore the chat without a re-scan', () => {
    const copy = zh['settings.channels.outbox.contextExpired'];
    expect(copy).toContain('给 ClawBot 发任意一条消息');
    expect(copy).toContain('重新发送');
    expect(copy).toContain('不需要重新扫码');
  });

  it('translates a stale 微信 reply context into the recovery action and keeps the provider reason', () => {
    const card = outboxCard([item()], copy, view, decide);
    expect(card.querySelector('.channel-outbox-error')?.textContent)
      .toBe(`${RECOVERY} — iLink sendmessage returned -2: prepare failed`);
  });

  it('uses the recovery action alone when the provider gave no reason', () => {
    const card = outboxCard([item({ errorDetail: null })], copy, view, decide);
    expect(card.querySelector('.channel-outbox-error')?.textContent).toBe(RECOVERY);
  });

  it('leaves another channel failure as its typed code and provider reason', () => {
    const card = outboxCard([item({ error: 'auth_failed', errorDetail: 'provider refused' })], copy, view, decide);
    expect(card.querySelector('.channel-outbox-error')?.textContent).toBe('auth_failed — provider refused');
  });
});
