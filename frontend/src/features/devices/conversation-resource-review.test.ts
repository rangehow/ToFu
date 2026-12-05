import { beforeEach, describe, expect, it, vi } from 'vitest';
import { openConversationResourceReview } from './conversation-resource-review';
import type { ToolResourceReviewRequest } from '../../conversation/presentation/resource-review';

const { createResourceChange, confirmResourceChange, openResourceChange } = vi.hoisted(() => ({
  createResourceChange: vi.fn(),
  confirmResourceChange: vi.fn(),
  openResourceChange: vi.fn(),
}));
vi.mock('./shell', () => ({
  getDevicesStore: () => ({ client: { createResourceChange, confirmResourceChange } }),
}));
vi.mock('./resource_change', async importOriginal => ({
  ...await importOriginal<typeof import('./resource_change')>(),
  openResourceChange,
}));

describe('conversation resource review', () => {
  const workspace = 'tofu://workspace/reports/files/';
  const workspaceRequest: ToolResourceReviewRequest = { operation: 'enable_workspace_execution', workspace };
  const pageRequest: ToolResourceReviewRequest = { operation: 'share_public_page',
    endpoint: 'https://example.com/file', paired_nodes: true, follow_delegated_providers: true };
  const review = { id: 'rch-' + 'a'.repeat(32), state: 'awaiting_confirmation' };

  beforeEach(() => {
    vi.clearAllMocks();
    createResourceChange.mockResolvedValue(review);
  });

  it.each([workspaceRequest, pageRequest])('creates a single draft for $operation and opens the review', async (request) => {
    await openConversationResourceReview(request, () => true);
    expect(createResourceChange).toHaveBeenCalledExactlyOnceWith(request);
    expect(openResourceChange).toHaveBeenCalledExactlyOnceWith(
      expect.anything(), review.id, expect.any(Function), undefined, review,
    );
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });

  it('reopens a tool-round review and refreshes only the exact outdated draft', async () => {
    const origin = { conversation_id: 'reports', turn_id: 'worker-turn', round: 4 };
    const replacement = { ...review, id: 'rch-' + 'b'.repeat(32) };
    createResourceChange.mockResolvedValueOnce({ ...review, state: 'revision_changed' })
      .mockResolvedValueOnce(replacement);
    await openConversationResourceReview(workspaceRequest, () => true, origin);
    expect(createResourceChange).toHaveBeenNthCalledWith(1, { ...workspaceRequest, review_origin: origin });
    const refresh = openResourceChange.mock.calls[0][5];
    await expect(refresh(review.id)).resolves.toEqual(replacement);
    expect(createResourceChange).toHaveBeenNthCalledWith(2, {
      ...workspaceRequest, review_origin: origin, replace_review: review.id,
    });
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });

  it('leaves the new conversation alone when the draft arrives after navigation', async () => {
    let active = true;
    createResourceChange.mockImplementationOnce(async () => { active = false; return review; });
    await openConversationResourceReview(workspaceRequest, () => active);
    expect(openResourceChange).not.toHaveBeenCalled();
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });
});
