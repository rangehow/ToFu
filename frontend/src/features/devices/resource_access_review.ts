/** Use the same owner review requests for route and workspace move checks. */
import {
  parseNetworkResourceReview, resolveToolResourceOfferReview, type ToolResourceReviewRequest,
} from '../../conversation/presentation/resource-review';
import { t } from '../../i18n';
import { createButton, createField } from '../../ui';
import { el } from './dom';

export function renderResourceAccessReview(
  reviews: NonNullable<ReturnType<typeof parseNetworkResourceReview>>[],
  open: (request: ToolResourceReviewRequest) => void,
): HTMLElement {
  const controls = el('div', 'ui-stack');
  const plan = JSON.stringify(reviews.map(review => 'request' in review ? review.request : null));
  const selectors: Array<() => string> = [];
  const action = createButton({
    label: t('devicesPage.change.review'), variant: 'primary',
    onClick: () => {
      const request = resolveToolResourceOfferReview(plan, selectors.map(select => select()));
      if (request) open(request);
    },
  });
  const update = () => { action.disabled = selectors.some(select => !select()); };
  for (const review of reviews) {
    if ('request' in review) continue;
    const field = createField({
      label: review.prompt === 'tool.chooseNamedServiceEndpoint'
        ? t('devicesPage.change.serviceUrl') : t(review.label),
      choices: [
        { value: '', label: t(review.prompt) },
        ...review.choices.map((choice, index) => ({
          value: String(index + 1), label: 'endpoint' in choice ? choice.endpoint : t(choice.label),
        })),
      ],
    });
    const choice = field.control as HTMLSelectElement;
    selectors.push(() => {
      const selected = review.choices[choice.selectedIndex - 1];
      return selected ? JSON.stringify(selected.request) : '';
    });
    choice.addEventListener('change', update);
    controls.append(field.el);
  }
  update();
  controls.append(action);
  return controls;
}
