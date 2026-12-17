/** A progress read may succeed while the paper itself is blocked. Never
 * infer a completed experiment or a delivered manuscript from the tool state.
 */
import type { ToolChip, ToolPresenter, ToolPresenterContext } from './contracts';
import {
  checkRowHtml, disclosureHtml, escape, fieldHtml, leadHtml, listHtml, proseHtml, sectionHtml,
} from './markup';
import { list, record, text, type ToolView, type UnknownRecord } from './values';

function issueLabel(result: UnknownRecord, { t }: ToolPresenterContext): string {
  return result.status === 'stage_failed' && result.error === 'research_document_provider_region_unavailable'
    ? t('toolCard.paper.modelUnavailable') : t('toolCard.paper.blocked');
}

function status(view: ToolView, context: ToolPresenterContext): ToolChip | null {
  const { t } = context;
  const result = view.result;
  if (view.partial || !result || result.ok !== true || !text(view.args.task_id)
      || view.args.task_id !== result.task_id) return null;
  if (result.status === 'stage_failed') return { tone: 'err', label: issueLabel(result, context) };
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

function claimRows(result: UnknownRecord) {
  const quoted: UnknownRecord[] = [];
  const unquoted: string[] = [];
  for (const value of list(result.claims)) {
    const row = record(value);
    const claim = text(row.claim);
    if (!claim) continue;
    if (text(row.evidence)) quoted.push(row);
    else unquoted.push(claim);
  }
  return { quoted, unquoted };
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

function criterion(context: ToolPresenterContext, label: string, value: unknown): string {
  const description = text(value);
  const detail = description ? proseHtml(context, description, true) : escape(context.t('toolCard.paper.notProvided'));
  return '<dt>' + escape(label) + '</dt><dd>' + detail + '</dd>';
}

// The outline contains the writer's proposals. Only the evidence audit
// supplies findings, even when a proposed title asserts a stronger result.
function draftChoices(result: UnknownRecord, context: ToolPresenterContext): string {
  const { t } = context;
  const opening = text(result.opening_rationale);
  const options = list(result.title_options).map(record).filter(row => text(row.title));
  if (!opening && !options.length) return '';
  const suggestions = listHtml(options.map(row =>
    '<li class="ptool-coord-prose ptool-coord-nested"><div>' + proseHtml(context, text(row.title), true) + '</div>'
    + '<dl class="ptool-paper-plan">'
    + criterion(context, t('toolCard.paper.support'), row.support)
    + criterion(context, t('toolCard.paper.difference'), row.difference)
    + criterion(context, t('toolCard.paper.boundary'), row.boundary)
    + '</dl></li>'));
  return disclosureHtml(t('toolCard.paper.draftChoices'),
    '<div class="ptool-coord-prose ptool-coord-section">' + leadHtml(t('toolCard.paper.verifyDraft'))
    + (opening ? sectionHtml(t('toolCard.paper.opening'), proseHtml(context, opening, true)) : '')
    + suggestions + '</div>');
}

export const PAPER_PROGRESS: ToolPresenter = {
  applies: (view, context) => !!status(view, context),
  title: (_, { t }) => t('toolCard.paper.title'),
  summary(view, context) {
    const result = record(view.result);
    const requests = list(result.experiment_requests).length;
    const findings = claimRows(result).quoted.length;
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
    const errors = new Set(list(result.errors).map(text).filter(Boolean));
    if (result.status === 'stage_failed') {
      const reason = text(result.provider_hint) || (errors.size ? '' : text(result.error));
      if (reason) errors.add(reason);
    }
    const { quoted: findings, unquoted } = claimRows(result);
    const requests = list(result.experiment_requests).map(record);
    const issues = sectionHtml(t('toolCard.paper.problems'), listHtml([...errors].map(message =>
      checkRowHtml('unmet', issueLabel(result, context), prose(message)))));
    const measured = sectionHtml(t('toolCard.paper.findings', { n: findings.length }), findings.map((row) =>
      '<div class="ptool-coord-prose"><div>' + prose(row.claim) + '</div>'
      + quotedResults(row, context) + '</div>').join(''));
    const unsupported = sectionHtml(t('toolCard.paper.unquoted'), listHtml(unquoted.map(claim =>
      checkRowHtml('unknown', t('toolCard.check.unknown'), prose(claim)))));
    const proposed = sectionHtml(t('toolCard.paper.requests', { n: requests.length }), requests.map((row) =>
      '<div class="ptool-coord-prose ptool-coord-nested"><div>' + prose(row.claim) + '</div>'
      + '<dl class="ptool-paper-plan">'
      + criterion(context, t('toolCard.paper.comparison'), row.comparison)
      + criterion(context, t('toolCard.paper.metric'), row.metric)
      + criterion(context, t('toolCard.paper.falsifier'), row.falsifier)
      + '</dl></div>').join(''));
    const review = typeof result.self_review === 'boolean'
      ? fieldHtml(t('toolCard.paper.reviewSetup'), escape(result.self_review
        ? t('toolCard.paper.sameModel') : t('toolCard.paper.otherModel'))) : '';
    const delivery = result.status === 'delivered'
      ? fieldHtml(t('toolCard.field.published'), escape(text(result.delivery))) : '';
    return issues + measured + unsupported + proposed + draftChoices(result, context) + review + delivery
      || fieldHtml(t('toolCard.field.status'), escape(status(view, context)?.label ?? ''));
  },
  debug(view, { t }) {
    return claimRows(record(view.result)).quoted.map((row, index) =>
      [t('toolCard.paper.resultIds', { n: index + 1 }), resultIds(row).join(', ')] as const);
  },
};
