/** A progress read may succeed while the paper itself is blocked. Never
 * infer a completed experiment or a delivered manuscript from the tool state.
 */
import type { ToolChip, ToolPresenter, ToolPresenterContext } from './contracts';
import {
  checkRowHtml, disclosureHtml, escape, fieldHtml, listHtml, proseHtml, sectionHtml,
} from './markup';
import { list, record, text, type ToolView, type UnknownRecord } from './values';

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

function resultIds(row: UnknownRecord): string[] {
  return [...new Set(list(row.fact_ids).map(text).filter(Boolean))];
}

function quotedResults(row: UnknownRecord, { t }: ToolPresenterContext): string {
  const quote = text(row.evidence);
  if (!quote) return '';
  // review_claims joins result spans with newlines. A span can itself be
  // multiline, so only the linked facts establish how many results it cites.
  const n = resultIds(row).length;
  const source = n ? t('toolCard.paper.sources', { n, s: n === 1 ? '' : 's' }) : t('toolCard.paper.source');
  const rating = row.strength === 'strong' ? t('toolCard.paper.strong')
    : row.strength === 'moderate' ? t('toolCard.paper.moderate') : '';
  const literal = escape(quote).replace(/\r?\n/g, '<br>\n');
  return disclosureHtml([source, rating].filter(Boolean).join(' · '),
    listHtml(['<li>' + literal + '</li>'], 'ptool-coord-quotes'), false, text(row.claim));
}

export const PAPER_PROGRESS: ToolPresenter = {
  applies: (view, context) => !!status(view, context),
  title: (_, { t }) => t('toolCard.paper.title'),
  summary(view, context) {
    const result = record(view.result);
    const requests = list(result.experiment_requests).length;
    const findings = list(result.claims).length;
    const state = status(view, context);
    return {
      text: findings && requests ? context.t('toolCard.paper.summary', { findings, requests })
        : requests ? context.t('toolCard.paper.requests', { n: requests })
        : findings ? context.t('toolCard.paper.findings', { n: findings }) : '',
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
      + quotedResults(row, context) + '</div>').join(''));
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
  debug(view, { t }) {
    return list(view.result?.claims).map((row, index) =>
      [t('toolCard.paper.resultIds', { n: index + 1 }), resultIds(record(row)).join(', ')] as const);
  },
};
