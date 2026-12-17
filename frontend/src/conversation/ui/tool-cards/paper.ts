/** A progress read may succeed while the paper itself is blocked. Never
 * infer a completed experiment or a delivered manuscript from the tool state.
 */
import type { ToolChip, ToolPresenter, ToolPresenterContext } from './contracts';
import {
  checkRowHtml, disclosureHtml, escape, fieldHtml, listHtml, proseHtml, sectionHtml,
} from './markup';
import { list, record, text, type ToolView } from './values';

function status(view: ToolView, { t }: ToolPresenterContext): ToolChip | null {
  const result = view.result;
  if (view.partial || !result || result.ok !== true || !text(view.args.task_id)
      || view.args.task_id !== result.task_id) return null;
  if (result.status === 'stage_failed') return { tone: 'err', label: t('toolCard.paper.blocked') };
  if (result.status === 'running') return { tone: 'info', label: t('toolCard.status.running') };
  if (result.status === 'delivered' && result.stage === 'done' && text(result.delivery)
      && !result.error && !list(result.errors).length) {
    return { tone: 'ok', label: t('toolCard.paper.delivered') };
  }
  return null;
}

export const PAPER_PROGRESS: ToolPresenter = {
  applies: (view, context) => !!status(view, context),
  title: (_, { t }) => t('toolCard.paper.title'),
  summary(view, context) {
    const result = record(view.result);
    const n = list(result.experiment_requests).length;
    const count = list(result.claims).length;
    const state = status(view, context);
    return {
      text: n ? context.t('toolCard.paper.requests', { n })
        : count ? context.t('toolCard.paper.findings', { n: count }) : '',
      chips: state ? [state] : [],
    };
  },
  body(view, context) {
    const result = record(view.result);
    const { t } = context;
    const prose = (value: unknown) => proseHtml(context, text(value), true);
    const errors = list(result.errors).map(text).filter(Boolean);
    const findings = list(result.claims).map(record);
    const requests = list(result.experiment_requests).map(record);
    const issues = sectionHtml(t('toolCard.paper.problems'), listHtml(errors.map((message) =>
      checkRowHtml('unmet', t('toolCard.paper.blocked'), prose(message)))));
    const measured = sectionHtml(t('toolCard.paper.findings', { n: findings.length }), findings.map((row) =>
      '<div class="ptool-coord-prose"><div>' + prose(row.claim) + '</div>'
      + disclosureHtml(t('toolCard.paper.source'), listHtml(
        text(row.evidence).split('\n').filter(Boolean).map(line => '<li>' + escape(line) + '</li>'),
        'ptool-coord-quotes',
      )) + '</div>').join(''));
    const criterion = (label: string, value: unknown) =>
      '<dt>' + escape(label) + '</dt><dd>' + prose(value) + '</dd>';
    const proposed = sectionHtml(t('toolCard.paper.requests', { n: requests.length }), requests.map((row) =>
      '<div class="ptool-coord-prose ptool-coord-nested"><div>' + prose(row.claim) + '</div>'
      + '<dl class="ptool-paper-plan">'
      + criterion(t('toolCard.paper.comparison'), row.comparison)
      + criterion(t('toolCard.paper.metric'), row.metric)
      + criterion(t('toolCard.paper.falsifier'), row.falsifier)
      + '</dl></div>').join(''));
    const delivery = result.status === 'delivered'
      ? fieldHtml(t('toolCard.field.published'), escape(text(result.delivery))) : '';
    return issues + measured + proposed + delivery
      || fieldHtml(t('toolCard.field.status'), escape(status(view, context)?.label ?? ''));
  },
};
