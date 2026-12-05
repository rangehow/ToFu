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

  it('leaves the new conversation alone when the draft arrives after navigation', async () => {
    let active = true;
    createResourceChange.mockImplementationOnce(async () => { active = false; return review; });
    await openConversationResourceReview(workspaceRequest, () => active);
    expect(openResourceChange).not.toHaveBeenCalled();
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });
});
