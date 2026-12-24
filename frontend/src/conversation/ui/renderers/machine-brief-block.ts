/**
 * Machine brief & internal wake executive card: renders `virtual_user`
 * automatic instructions, worker settlements, watch events, and watchdog wakes
 * as one scannable collapsed row (semantic pill + clean executive preview +
 * technical details cue). Opening it lazily renders an executive summary card
 * with plain-language highlights & prose, folding raw protocol metadata
 * (assignment IDs, commit SHAs, XML tags, JSON payloads) into a nested
 * collapsible technical-details disclosure so raw plumbing never floods chat.
 * Entry points: isMachineBrief, renderMachineBriefBlock.
 * Dependencies: view-model types, ports, text-blocks, stable-dom,
 * localized-copy, icons, wake-envelope-presentation.
 */
import type { ConversationTurnViewModel } from '../../presentation/conversation-view-model';
import type { TextBlockViewModel } from '../../presentation/view-model/types';
import { classifyInternalWakeTurn } from '../../presentation/lead-signal-classification';
import {
  parseWakeEnvelopePresentation,
  type WakeEnvelopePresentation,
} from '../../presentation/wake-envelope-presentation';
import type { ClassicConversationRendererPorts } from './ports';
import { renderTextBlock } from './text-blocks';
import { directClassChild, setStableData, setStableText } from './stable-dom';
import { textFor } from './localized-copy';
import { disclosureChevron } from './icons';

export function isMachineBrief(turn: ConversationTurnViewModel | undefined): turn is ConversationTurnViewModel {
  return classifyInternalWakeTurn(turn) !== null;
}

interface BriefState {
  block: TextBlockViewModel;
  parsed: WakeEnvelopePresentation;
  rendered: TextBlockViewModel | null;
}
const briefStates = new WeakMap<HTMLElement, BriefState>();

function renderBriefBody(
  body: HTMLElement,
  state: BriefState,
  ports: ClassicConversationRendererPorts,
  turn: ConversationTurnViewModel,
): void {
  const { parsed, block } = state;
  if (!parsed.isStructuredEnvelope) {
    renderTextBlock(body, block, ports, turn);
    return;
  }

  const document = body.ownerDocument;
  body.replaceChildren();
  body.className = 'conversation-machine-brief__body conversation-machine-brief__body--structured';

  const executive = document.createElement('div');
  executive.className = 'conversation-machine-brief__executive';

  if (parsed.highlights.length > 0) {
    const facts = document.createElement('dl');
    facts.className = 'conversation-machine-brief__facts';
    for (const item of parsed.highlights) {
      const row = document.createElement('div');
      row.className = 'conversation-machine-brief__fact';
      if (item.tone && item.tone !== 'default') row.dataset.tone = item.tone;
      const dt = document.createElement('dt');
      dt.textContent = item.label;
      const dd = document.createElement('dd');
      dd.textContent = item.value;
      row.append(dt, dd);
      facts.append(row);
    }
    executive.append(facts);
  }

  if (parsed.summaryMarkdown) {
    const proseHost = document.createElement('div');
    proseHost.className = 'conversation-machine-brief__prose';
    const summaryBlock: TextBlockViewModel = {
      ...block,
      markdown: parsed.summaryMarkdown,
      displayMarkdown: parsed.summaryMarkdown,
      deliverable: false,
    };
    renderTextBlock(proseHost, summaryBlock, ports, turn);
    executive.append(proseHost);
  }

  if (executive.childElementCount > 0) {
    body.append(executive);
  }

  const tech = document.createElement('details');
  tech.className = 'conversation-machine-brief__tech';
  const techSummary = document.createElement('summary');
  techSummary.className = 'conversation-machine-brief__tech-summary';
  const techLabel = document.createElement('span');
  techLabel.textContent = textFor(
    ports,
    'conversation.wake.rawMetadata',
    'Technical metadata & raw payload',
  );
  techSummary.append(techLabel, disclosureChevron(document, 'conversation-machine-brief__tech-chevron'));
  tech.append(techSummary);

  const techBody = document.createElement('div');
  techBody.className = 'conversation-machine-brief__tech-body';
  if (parsed.technicalMetadata.length > 0) {
    const metaList = document.createElement('dl');
    metaList.className = 'conversation-machine-brief__meta-list';
    for (const entry of parsed.technicalMetadata) {
      const row = document.createElement('div');
      row.className = 'conversation-machine-brief__meta-row';
      const dt = document.createElement('dt');
      dt.textContent = entry.key;
      const dd = document.createElement('dd');
      const code = document.createElement('code');
      code.textContent = entry.value;
      dd.append(code);
      row.append(dt, dd);
      metaList.append(row);
    }
    techBody.append(metaList);
  }
  const rawPre = document.createElement('pre');
  rawPre.className = 'conversation-machine-brief__raw-payload';
  rawPre.textContent = parsed.rawPayload;
  techBody.append(rawPre);
  tech.append(techBody);
  body.append(tech);
}

export function renderMachineBriefBlock(
  node: HTMLElement,
  block: TextBlockViewModel,
  ports: ClassicConversationRendererPorts,
  turn: ConversationTurnViewModel,
): void {
  const document = node.ownerDocument;
  node.className = 'conversation-block conversation-machine-brief';
  const markdown = block.displayMarkdown ?? block.markdown;
  const wake = classifyInternalWakeTurn(turn, markdown);
  const localize = (key: string, fallback: string, args?: Readonly<Record<string, string | number>>) =>
    textFor(ports, key, fallback, args);
  const parsed = parseWakeEnvelopePresentation(markdown, wake, localize);
  setStableData(node, 'wakeKind', wake?.kind ?? 'machine_brief');
  setStableData(node, 'wakeTone', wake?.tone ?? 'muted');
  setStableData(node, 'structuredEnvelope', parsed.isStructuredEnvelope ? 'true' : undefined);
  let fold = directClassChild<HTMLDetailsElement>(node, 'conversation-machine-brief__fold');
  if (!fold) {
    node.replaceChildren();
    fold = document.createElement('details');
    fold.className = 'conversation-machine-brief__fold';
    const head = document.createElement('summary');
    head.className = 'conversation-machine-brief__head';
    const label = document.createElement('span');
    label.className = 'conversation-machine-brief__label';
    const preview = document.createElement('span');
    preview.className = 'conversation-machine-brief__preview';
    const detailsHint = document.createElement('span');
    detailsHint.className = 'conversation-machine-brief__details-hint';
    head.append(label, preview, detailsHint, disclosureChevron(document, 'conversation-machine-brief__chevron'));
    const body = document.createElement('div');
    body.className = 'conversation-machine-brief__body';
    fold.append(head, body);
    node.append(fold);
    const target = fold;
    fold.addEventListener('toggle', () => {
      const state = briefStates.get(node);
      if (target.open && state && state.rendered !== state.block) {
        renderBriefBody(target.lastElementChild as HTMLElement, state, ports, turn);
        state.rendered = state.block;
      }
    });
  }
  const head = fold.firstElementChild as HTMLElement;
  const label = directClassChild<HTMLElement>(head, 'conversation-machine-brief__label')!;
  const preview = directClassChild<HTMLElement>(head, 'conversation-machine-brief__preview')!;
  const detailsHint = directClassChild<HTMLElement>(head, 'conversation-machine-brief__details-hint');
  setStableText(
    label,
    textFor(
      ports,
      wake?.labelKey ?? 'conversation.machineBrief.label',
      wake?.labelFallback ?? 'Automatic instruction',
    ),
  );
  setStableText(preview, parsed.executivePreview);
  if (detailsHint) {
    setStableText(
      detailsHint,
      textFor(ports, 'conversation.wake.techDetails', 'Technical details'),
    );
  }
  const state = briefStates.get(node);
  const next: BriefState = { block, parsed, rendered: state?.rendered ?? null };
  briefStates.set(node, next);
  if (fold.open && next.rendered !== block) {
    renderBriefBody(fold.lastElementChild as HTMLElement, next, ports, turn);
    next.rendered = block;
  }
}
