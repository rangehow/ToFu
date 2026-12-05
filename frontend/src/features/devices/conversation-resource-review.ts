import '../../styles/application/38-devices.css';
import { t } from '../../i18n';
import { toast } from '../../ui';
import type { ResourceChangeRequest, ResourceReviewOrigin } from './model';
import { openResourceChange, prepareResourceChange } from './resource_change';
import { getDevicesStore } from './shell';

/** A user's click opens the existing review inside the conversation. */
export async function openConversationResourceReview(
  request: ResourceChangeRequest, isCurrent: () => boolean, origin?: ResourceReviewOrigin,
  composer?: () => HTMLTextAreaElement | null,
): Promise<void> {
  if (!isCurrent()) return;
  try {
    const store = getDevicesStore();
    const draft = origin ? { ...request, review_origin: origin } : request;
    const review = await prepareResourceChange(store, draft);
    if (!isCurrent()) return;
    if (origin) {
      openResourceChange(store, review.id, () => {}, undefined, review, {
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
    } else {
      openResourceChange(store, review.id, () => {}, undefined, review);
    }
  } catch (error) {
    if (isCurrent()) toast(error instanceof Error ? error.message : t('devicesPage.resources.unavailable'),
      { variant: 'error' });
  }
}
