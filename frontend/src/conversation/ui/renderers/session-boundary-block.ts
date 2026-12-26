/**
 * Session boundary divider block renderer (`kind: 'session_boundary'`).
 *
 * Renders a calm, editorial full-width divider marking a non-destructive
 * session epoch boundary. Displays live continuity handoff counts (collapsible
 * details in `handoff` mode) and an explicit on-demand button to load earlier
 * archived turns above the boundary via `data-conversation-window-action="earlier"`.
 */
import type {
  ConversationBlockViewModel,
  ConversationLaneViewModel,
} from '../../presentation/conversation-view-model';
import type { ClassicConversationRendererPorts } from './ports';
import { preserveDetailsOpen } from './stable-dom';
import { lineSvgIcon } from './icons';
import { textFor } from './localized-copy';
import '../../../styles/application/43-session-clear.css';

function sparkDividerIcon(document: Document): SVGSVGElement {
  return lineSvgIcon(document, [
    'M8 2.25v11.5',
    'M3.5 6.75L8 2.25l4.5 4.5',
    'M3.5 13.75h9',
  ]);
}

function appendItemSection(
  document: Document,
  parent: HTMLElement,
  heading: string,
  items: ReadonlyArray<{ id?: string; title: string; status?: string; detail?: string }> | undefined,
): void {
  if (!items || items.length === 0) return;
  const section = document.createElement('div');
  section.className = 'session-boundary-section';
  const label = document.createElement('div');
  label.className = 'session-boundary-section-title';
  label.textContent = heading;
  const list = document.createElement('ul');
  list.className = 'session-boundary-list';
  for (const item of items) {
    const li = document.createElement('li');
    li.className = 'session-boundary-list-item';
    if (item.status) {
      const badge = document.createElement('span');
      badge.className = 'session-boundary-status-pill';
      badge.textContent = item.status;
      li.appendChild(badge);
    }
    const titleSpan = document.createElement('span');
    titleSpan.className = 'session-boundary-item-title';
    titleSpan.textContent = item.title;
    li.appendChild(titleSpan);
    if (item.detail) {
      const detailSpan = document.createElement('span');
      detailSpan.className = 'session-boundary-item-detail';
      detailSpan.textContent = ` · ${item.detail}`;
      li.appendChild(detailSpan);
    }
    list.appendChild(li);
  }
  section.append(label, list);
  parent.appendChild(section);
}

export function renderSessionBoundaryBlock(
  node: HTMLElement,
  block: Extract<ConversationBlockViewModel, { kind: 'session-boundary' }>,
  ports: ClassicConversationRendererPorts,
  lane?: ConversationLaneViewModel,
): void {
  const value = block.value;
  const document = node.ownerDocument;
  const wasOpen = preserveDetailsOpen(node, false);

  node.className = 'conversation-block conversation-block--session-boundary';

  const card = document.createElement('div');
  card.className = 'session-boundary-card';
  card.dataset.mode = value.mode;
  card.dataset.epoch = String(value.epoch);

  const headerRow = document.createElement('div');
  headerRow.className = 'session-boundary-header';

  const ruleLeft = document.createElement('span');
  ruleLeft.className = 'session-boundary-rule';
  ruleLeft.setAttribute('aria-hidden', 'true');

  const pill = document.createElement('div');
  pill.className = 'session-boundary-pill';

  const icon = document.createElement('span');
  icon.className = 'session-boundary-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.appendChild(sparkDividerIcon(document));

  const title = document.createElement('span');
  title.className = 'session-boundary-title';
  title.textContent = value.mode === 'blank'
    ? textFor(ports, 'sessionClear.boundaryTitleBlank', 'Fresh blank session · Epoch {epoch}', {
      epoch: value.epoch,
    })
    : textFor(ports, 'sessionClear.boundaryTitleHandoff', 'Fresh session started · Epoch {epoch}', {
      epoch: value.epoch,
    });
  pill.append(icon, title);

  const ruleRight = document.createElement('span');
  ruleRight.className = 'session-boundary-rule';
  ruleRight.setAttribute('aria-hidden', 'true');

  headerRow.append(ruleLeft, pill, ruleRight);
  card.appendChild(headerRow);

  const metaRow = document.createElement('div');
  metaRow.className = 'session-boundary-meta';

  const handoff = value.handoff;
  const openTasks = handoff?.openTasks ?? [];
  const activeWorkers = handoff?.activeWorkers ?? [];
  const openQuestions = handoff?.openQuestions ?? [];
  const deliverablesCount = handoff?.deliverablesCount ?? 0;
  const recentIntent = handoff?.recentIntent ?? [];
  const stateBrief = (handoff?.stateBrief ?? '').trim();

  const chips: string[] = [];
  if (openTasks.length > 0) {
    chips.push(textFor(ports, 'sessionClear.chipOpenTasks', '{n} open tasks', { n: openTasks.length }));
  }
  if (activeWorkers.length > 0) {
    chips.push(textFor(ports, 'sessionClear.chipActiveWorkers', '{n} active workers', { n: activeWorkers.length }));
  }
  if (openQuestions.length > 0) {
    chips.push(textFor(ports, 'sessionClear.chipOpenQuestions', '{n} open questions', { n: openQuestions.length }));
  }
  if (deliverablesCount > 0) {
    chips.push(textFor(ports, 'sessionClear.chipDeliverables', '{n} deliverables', { n: deliverablesCount }));
  }

  if (chips.length > 0) {
    const chipWrap = document.createElement('div');
    chipWrap.className = 'session-boundary-chips';
    for (const text of chips) {
      const chip = document.createElement('span');
      chip.className = 'session-boundary-chip';
      chip.textContent = text;
      chipWrap.appendChild(chip);
    }
    metaRow.appendChild(chipWrap);
  } else {
    const note = document.createElement('span');
    note.className = 'session-boundary-note';
    note.textContent = value.mode === 'blank'
      ? textFor(ports, 'sessionClear.boundaryBlankNote', 'Earlier chat context omitted; background work and deliverables remain intact.')
      : textFor(ports, 'sessionClear.boundaryContinuityNote', 'Background tasks, task board, and deliverables remain intact.');
    metaRow.appendChild(note);
  }

  const archivedCount = Math.max(0, Number(value.archivedTurnCount ?? value.floorOrdinal ?? 0));
  const floorOrdinal = Math.max(0, Number(value.floorOrdinal ?? block.ordinal ?? 0));
  const hasEarlierBeforeThisBoundary = Boolean(
    archivedCount > 0
    && floorOrdinal > 0
    && lane?.history?.hasMore
    && lane.turns.length > 0
    && lane.turns[0]?.turnId === block.turnId,
  );

  if (hasEarlierBeforeThisBoundary) {
    const loadBtn = document.createElement('button');
    loadBtn.type = 'button';
    loadBtn.className = 'session-boundary-history-btn';
    loadBtn.dataset.conversationWindowAction = 'earlier';
    loadBtn.dataset.laneId = lane?.laneId || 'main';
    loadBtn.textContent = textFor(
      ports,
      'sessionClear.viewEarlierHistory',
      'View earlier history ({n} turns)',
      { n: archivedCount },
    );
    metaRow.appendChild(loadBtn);
  }

  card.appendChild(metaRow);

  const hasHandoffDetails = Boolean(
    value.mode === 'handoff'
    && (openTasks.length || activeWorkers.length || openQuestions.length || stateBrief || recentIntent.length),
  );
  if (hasHandoffDetails) {
    const details = document.createElement('details');
    details.className = 'session-boundary-details';
    details.open = wasOpen;

    const summary = document.createElement('summary');
    summary.className = 'session-boundary-details-summary';
    summary.textContent = textFor(
      ports,
      'sessionClear.inspectHandoff',
      'Carried-over continuity snapshot',
    );
    details.appendChild(summary);

    const body = document.createElement('div');
    body.className = 'session-boundary-details-body';

    appendItemSection(
      document,
      body,
      textFor(ports, 'sessionClear.sectionOpenTasks', 'Open Task Board'),
      openTasks,
    );
    appendItemSection(
      document,
      body,
      textFor(ports, 'sessionClear.sectionActiveWorkers', 'Running / Awaiting-Review Workers'),
      activeWorkers,
    );
    appendItemSection(
      document,
      body,
      textFor(ports, 'sessionClear.sectionOpenQuestions', 'Open Questions'),
      openQuestions,
    );
    if (stateBrief) {
      const section = document.createElement('div');
      section.className = 'session-boundary-section';
      const label = document.createElement('div');
      label.className = 'session-boundary-section-title';
      label.textContent = textFor(ports, 'sessionClear.sectionStateBrief', 'Project State (STATE.md)');
      const pre = document.createElement('pre');
      pre.className = 'session-boundary-state-brief';
      pre.textContent = stateBrief;
      section.append(label, pre);
      body.appendChild(section);
    }
    if (recentIntent.length > 0) {
      const section = document.createElement('div');
      section.className = 'session-boundary-section';
      const label = document.createElement('div');
      label.className = 'session-boundary-section-title';
      label.textContent = textFor(ports, 'sessionClear.sectionRecentIntent', 'Recent Pre-Clear Intent');
      const list = document.createElement('ul');
      list.className = 'session-boundary-list';
      for (const line of recentIntent) {
        const li = document.createElement('li');
        li.className = 'session-boundary-list-item';
        li.textContent = line;
        list.appendChild(li);
      }
      section.append(label, list);
      body.appendChild(section);
    }

    details.appendChild(body);
    card.appendChild(details);
  }

  node.replaceChildren(card);
}
