// @vitest-environment jsdom
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { setLanguage, t } from '../../i18n';
import en from '../../i18n/generated/en.generated.json';
import { openConversationResourceReview } from './conversation-resource-review';
import type { ToolResourceReviewRequest } from '../../conversation/presentation/resource-review';
import type { WorkspaceMoveReviewRequest } from './model';

const { createResourceChange, confirmResourceChange, openResourceChange, recheckWorkspaceMove } = vi.hoisted(() => ({
  createResourceChange: vi.fn(),
  confirmResourceChange: vi.fn(),
  openResourceChange: vi.fn(),
  recheckWorkspaceMove: vi.fn(),
}));
vi.mock('./shell', () => ({
  getDevicesStore: () => ({ client: { createResourceChange, confirmResourceChange, recheckWorkspaceMove } }),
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

  beforeAll(async () => {
    HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    HTMLDialogElement.prototype.close = function () {
      if (!this.open) return;
      this.open = false;
      this.dispatchEvent(new Event('close'));
    };
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => en })));
    try {
      await setLanguage('en');
    } finally {
      vi.unstubAllGlobals();
    }
  });

  beforeEach(() => {
    vi.clearAllMocks();
    createResourceChange.mockResolvedValue(review);
  });

  afterEach(() => { document.querySelectorAll('dialog[open]').forEach(dialog => (dialog as HTMLDialogElement).close()); });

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
    const refresh = openResourceChange.mock.calls[0][5].replaceReview;
    await expect(refresh(review.id)).resolves.toEqual(replacement);
    expect(createResourceChange).toHaveBeenNthCalledWith(2, {
      ...workspaceRequest, review_origin: origin, replace_review: review.id,
    });
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });

  it.each(['', 'My existing draft'])('adds an applied receipt once to the ordinary draft %j', async (draft) => {
    const origin = { conversation_id: 'reports', turn_id: 'worker-turn', round: 4 };
    const receipt = { ...review, state: 'applied' };
    createResourceChange.mockResolvedValueOnce(receipt);
    const input = document.createElement('textarea');
    input.value = draft;
    const changed = vi.fn();
    input.addEventListener('input', changed);
    const focus = vi.spyOn(input, 'focus');
    let active = true;
    await openConversationResourceReview(workspaceRequest, () => active, origin, () => input);
    const prepare = openResourceChange.mock.calls[0][5].draftFollowup;
    expect(input.value).toBe(draft);
    const focusDraft = prepare(receipt);
    expect(focus).not.toHaveBeenCalled();
    focusDraft();
    expect(focus).toHaveBeenCalledOnce();
    const reference = t('devicesPage.change.followupReference', { id: review.id, turn: origin.turn_id, round: '4' });
    expect(input.value).toBe(`${draft || t('devicesPage.change.followupMessage')}\n\n${reference}`);
    expect(input.value).toContain(review.id);
    prepare(receipt);
    expect(changed).toHaveBeenCalledOnce();
    active = false;
    expect(() => prepare(receipt)).toThrow(t('devicesPage.change.followupUnavailable'));
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });

  it('leaves the new conversation alone when the draft arrives after navigation', async () => {
    let active = true;
    createResourceChange.mockImplementationOnce(async () => { active = false; return review; });
    await openConversationResourceReview(workspaceRequest, () => active);
    expect(openResourceChange).not.toHaveBeenCalled();
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });

  it.each([false, true])('rechecks from an applied receipt and waits for a separate move review (already applied: %s)', async alreadyApplied => {
    const origin = { conversation_id: 'reports', turn_id: 'worker-turn', round: 4 };
    const move: WorkspaceMoveReviewRequest = { operation: 'move_workspace', selection: {
      workspace, destination_node: 'backup', destination_directory: 'reports-backup',
      placement_digest: 'a'.repeat(64),
    } };
    const recheck = { workspace_move: move.selection, runtimes: [], services: { DOCS: pageRequest.endpoint } };
    recheckWorkspaceMove.mockResolvedValueOnce({
      evidence: 'proposed_workspace_move', workspace_move: {
        workspace_name: 'Reports', address: workspace,
        source: { node: 'primary', name: 'Primary', path: '/reports' },
        destination: { node: 'backup', name: 'Backup', path: '/backup/reports' },
        execution: { state: 'authorized' }, network: { state: 'authorized' }, review_request: move,
      },
    });
    if (alreadyApplied) createResourceChange.mockResolvedValueOnce({ ...review, state: 'applied' });
    const composer = vi.fn(() => document.createElement('textarea'));
    await openConversationResourceReview(pageRequest, () => true, origin, composer, recheck);
    if (!alreadyApplied) {
      const [, , closed, , , actions] = openResourceChange.mock.calls[0];
      expect(actions.returnToPreflight).toBe(true);
      expect(recheckWorkspaceMove).not.toHaveBeenCalled();
      closed(true);
    } else {
      expect(openResourceChange).not.toHaveBeenCalled();
    }
    expect(recheckWorkspaceMove).toHaveBeenCalledExactlyOnceWith(recheck, expect.any(AbortSignal));
    const button = () => [...document.querySelectorAll<HTMLButtonElement>('dialog[open] button')]
      .find(action => action.textContent === t('devicesPage.change.moveWorkspace'));
    await vi.waitFor(() => expect(button()).toBeDefined());
    expect(createResourceChange).toHaveBeenCalledExactlyOnceWith({ ...pageRequest, review_origin: origin });
    expect(composer).not.toHaveBeenCalled();
    button()!.click();
    await vi.waitFor(() => expect(createResourceChange).toHaveBeenNthCalledWith(2, { ...move, review_origin: origin }));
    expect(confirmResourceChange).not.toHaveBeenCalled();
  });

  it('closes the pending review when leaving its conversation', async () => {
    const origin = { conversation_id: 'reports', turn_id: 'worker-turn', round: 4 };
    const recheck = { workspace_move: {
      workspace, destination_node: 'backup', destination_directory: 'reports-backup', placement_digest: 'a'.repeat(64),
    } };
    let active = true;
    const close = vi.fn();
    openResourceChange.mockReturnValueOnce(close);
    await openConversationResourceReview(pageRequest, () => active, origin, undefined, recheck);
    active = false;
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    window.dispatchEvent(new PopStateEvent('popstate'));
    expect(close).toHaveBeenCalledOnce();
    expect(recheckWorkspaceMove).not.toHaveBeenCalled();
  });
});
