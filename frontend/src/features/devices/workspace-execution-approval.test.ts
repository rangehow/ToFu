import { beforeEach, describe, expect, it, vi } from 'vitest';
import { openWorkspaceExecutionReview } from './workspace-execution-approval';

const { createResourceChange, confirmResourceChange, openResourceChange } = vi.hoisted(() => ({
  createResourceChange: vi.fn(),
  confirmResourceChange: vi.fn(),
  openResourceChange: vi.fn(),
}));
vi.mock('./shell', () => ({
  getDevicesStore: () => ({ client: { createResourceChange, confirmResourceChange } }),
}));
vi.mock('./resource_change', () => ({ openResourceChange }));

describe('workspace execution approval action', () => {
  const workspace = 'tofu://workspace/reports/files/';
  const review = { id: 'rch-' + 'a'.repeat(32), state: 'awaiting_confirmation' };

  beforeEach(() => {
    vi.clearAllMocks();
    createResourceChange.mockResolvedValue(review);
  });

  it('creates a single draft and opens the existing review with that response', async () => {
    await openWorkspaceExecutionReview(workspace, () => true);
    expect(createResourceChange).toHaveBeenCalledExactlyOnceWith({
      operation: 'enable_workspace_execution', workspace,
    });
    expect(openResourceChange).toHaveBeenCalledExactlyOnceWith(
      expect.anything(), review.id, expect.any(Function), undefined, review,
    );
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });

  it('leaves the new conversation alone when the draft arrives after navigation', async () => {
    let active = true;
    createResourceChange.mockImplementationOnce(async () => { active = false; return review; });
    await openWorkspaceExecutionReview(workspace, () => active);
    expect(openResourceChange).not.toHaveBeenCalled();
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });
});
