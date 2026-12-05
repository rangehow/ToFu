import '../../styles/application/38-devices.css';
import { t } from '../../i18n';
import { toast } from '../../ui';
import type { ResourceChangeRequest } from './model';
import { openResourceChange, prepareResourceChange } from './resource_change';
import { getDevicesStore } from './shell';

/** A user's click opens the existing review inside the conversation. */
export async function openConversationResourceReview(
  request: ResourceChangeRequest, isCurrent: () => boolean,
): Promise<void> {
  if (!isCurrent()) return;
  try {
    const store = getDevicesStore();
    const review = await prepareResourceChange(store, request);
    if (isCurrent()) openResourceChange(store, review.id, () => {}, undefined, review);
  } catch (error) {
    if (isCurrent()) toast(error instanceof Error ? error.message : t('devicesPage.resources.unavailable'),
      { variant: 'error' });
  }
}
