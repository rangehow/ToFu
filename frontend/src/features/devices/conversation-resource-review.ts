import '../../styles/application/38-devices.css';
import { t } from '../../i18n';
import { toast } from '../../ui';
import type { ResourceChangeIntent } from './model';
import { openResourceChange } from './resource_change';
import { getDevicesStore } from './shell';

/** A user's click opens the existing review inside the conversation. */
export async function openConversationResourceReview(
  request: ResourceChangeIntent, isCurrent: () => boolean,
): Promise<void> {
  if (!isCurrent()) return;
  try {
    const store = getDevicesStore();
    const create = store.client.createResourceChange;
    if (!create) throw new Error(t('devicesPage.resources.unavailable'));
    const review = await create(request);
    if (!/^rch-[a-f0-9]{32}$/.test(review.id)) throw new Error(t('devicesPage.resources.unavailable'));
    if (isCurrent()) openResourceChange(store, review.id, () => {}, undefined, review);
  } catch (error) {
    if (isCurrent()) toast(error instanceof Error ? error.message : t('devicesPage.resources.unavailable'),
      { variant: 'error' });
  }
}
