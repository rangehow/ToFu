import '../../styles/application/38-devices.css';
import { t } from '../../i18n';
import { toast } from '../../ui';
import type { ResourceChangeRequest, ResourceReviewOrigin, WorkspaceMoveRecheck } from './model';
import { openResourceChange, prepareResourceChange } from './resource_change';
import { openWorkspaceMoveRecheck } from './resource_workspace_move';
import { getDevicesStore } from './shell';

/** A user's click opens the existing review inside the conversation. */
export async function openConversationResourceReview(
  request: ResourceChangeRequest, isCurrent: () => boolean, origin?: ResourceReviewOrigin,
  composer?: () => HTMLTextAreaElement | null, recheck?: WorkspaceMoveRecheck,
): Promise<void> {
  if (!isCurrent()) return;
  try {
    const store = getDevicesStore();
    const draft = origin ? { ...request, review_origin: origin } : request;
    const review = await prepareResourceChange(store, draft);
    if (!isCurrent()) return;
    if (origin) {
      const loadPreflight = store.client.recheckWorkspaceMove;
      const showPreflight = recheck && loadPreflight && request.operation !== 'move_workspace'
        ? () => openWorkspaceMoveRecheck(loadPreflight, recheck, isCurrent, next => {
          void openConversationResourceReview(next, isCurrent, origin, composer,
            next.operation === 'move_workspace' ? undefined : recheck);
        }) : undefined;
      if (review.state === 'applied' && showPreflight) {
        showPreflight();
        return;
      }
      const navigation = showPreflight ? new AbortController() : undefined;
      const close = openResourceChange(store, review.id, applied => {
        navigation?.abort();
        if (applied) showPreflight?.();
      }, undefined, review, {
        ...(showPreflight && { returnToPreflight: true }),
        replaceReview: async (previousId) => {
          if (!isCurrent()) throw new Error(t('devicesPage.resources.unavailable'));
          const replacement = await prepareResourceChange(store, { ...draft, replace_review: previousId });
          if (!isCurrent()) throw new Error(t('devicesPage.resources.unavailable'));
          return replacement;
        },
        draftFollowup: composer ? receipt => {
          const input = isCurrent() ? composer() : null;
          if (!input || input.disabled || input.readOnly) {
            throw new Error(t('devicesPage.change.followupUnavailable'));
          }
          const reference = t('devicesPage.change.followupReference', {
            id: receipt.id, turn: origin.turn_id, round: String(origin.round),
          });
          if (!input.value.includes(receipt.id)) {
            const message = input.value.trim() ? input.value : t('devicesPage.change.followupMessage');
            input.value = `${message}\n\n${reference}`;
            input.dispatchEvent(new Event('input', { bubbles: true }));
          }
          return () => { if (isCurrent()) input.focus(); };
        } : undefined,
      });
      if (navigation) {
        const closeIfDetached = () => {
          if (isCurrent()) return;
          navigation.abort();
          close();
        };
        window.addEventListener('hashchange', closeIfDetached, { signal: navigation.signal });
        window.addEventListener('popstate', closeIfDetached, { signal: navigation.signal });
      }
    } else {
      openResourceChange(store, review.id, () => {}, undefined, review);
    }
  } catch (error) {
    if (isCurrent()) toast(error instanceof Error ? error.message : t('devicesPage.resources.unavailable'),
      { variant: 'error' });
  }
}
