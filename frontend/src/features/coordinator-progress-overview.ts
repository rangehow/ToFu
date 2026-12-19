/** The "全部负责人" (all coordinators) overview surface.
 *
 * Opened from the task progress card header. Renders the pure model built in
 * coordinator-progress-overview-model.ts: pinned owner-blocker groups first
 * (需要你拍板, 等外部资源), then remaining open tasks grouped by coordinator.
 * Every item names its owner; an available coordinator can be opened directly.
 * Uses the shared drawer (native dialog) for focus trap / Escape semantics.
 */
import { createDrawer } from '../ui';
import { t } from '../i18n';
import type { CoordinatorOverviewItem, CoordinatorOverviewModel } from './coordinator-progress-overview-model';
import '../styles/application/33-project-coordination.css';

export interface CoordinatorOverviewPorts {
  model: CoordinatorOverviewModel;
  openConversation?(conversationId: string): void;
}

function node<K extends keyof HTMLElementTagNameMap>(tag: K, className: string, text?: string): HTMLElementTagNameMap[K] {
  const element = document.createElement(tag);
  element.className = className;
  if (text !== undefined) element.textContent = text;
  return element;
}

function itemNode(item: CoordinatorOverviewItem, openConversation?: (conversationId: string) => void): HTMLElement {
  const clickable = item.available && !!item.conversationId && !!openConversation;
  const root: HTMLElement = clickable ? document.createElement('button') : document.createElement('div');
  root.className = 'coordinator-overview-item';
  if (clickable) {
    (root as HTMLButtonElement).type = 'button';
    root.dataset.conversationId = item.conversationId;
    root.addEventListener('click', () => openConversation!(item.conversationId));
  } else {
    root.dataset.unavailable = 'true';
  }
  root.dataset.ownerKind = item.ownerKind;
  if (item.taskKey) root.dataset.taskKey = item.taskKey;
  if (item.waitKind) root.dataset.waitKind = item.waitKind;
  const owner = node('span', 'coordinator-overview-item-owner', item.ownerLabel);
  const title = node('span', 'coordinator-overview-item-title', item.title);
  const head = node('span', 'coordinator-overview-item-head');
  head.append(owner, title);
  root.append(head);
  if (item.detail) root.append(node('span', 'coordinator-overview-item-detail', item.detail));
  if (clickable) root.setAttribute('aria-label', [item.ownerLabel, item.title, t('projectCoordination.openCoordinator')].join(' · '));
  return root;
}

function groupSection(
  key: string, label: string, items: CoordinatorOverviewItem[],
  openConversation?: (conversationId: string) => void,
): HTMLElement {
  const section = node('section', 'coordinator-overview-group');
  section.dataset.overviewGroup = key;
  const heading = node('h3', 'coordinator-overview-group-title');
  heading.textContent = `${label} · ${items.length}`;
  const list = node('div', 'coordinator-overview-items');
  list.setAttribute('role', 'list');
  for (const item of items) {
    const entry = itemNode(item, openConversation);
    entry.setAttribute('role', 'listitem');
    list.append(entry);
  }
  section.append(heading, list);
  return section;
}

/** DOM content of the overview; exported for tests that need no modal. */
export function createCoordinatorOverviewPanel(ports: CoordinatorOverviewPorts): HTMLElement {
  const root = node('div', 'coordinator-progress-overview');
  root.dataset.state = ports.model.state;
  if (ports.model.state === 'unavailable') {
    const status = node('p', 'coordinator-overview-status', t('coordinatorProgress.overviewUnavailable'));
    status.setAttribute('role', 'status');
    root.append(status);
    return root;
  }
  if (ports.model.state === 'empty') {
    const status = node('p', 'coordinator-overview-status', t('coordinatorProgress.overviewEmpty'));
    status.setAttribute('role', 'status');
    root.append(status);
    return root;
  }
  for (const group of ports.model.pinned) {
    if (!group.items.length) continue;
    const section = groupSection(`pin:${group.key}`, group.label, group.items, ports.openConversation);
    section.dataset.pinned = 'true';
    root.append(section);
  }
  for (const group of ports.model.owners) {
    root.append(groupSection(`owner:${group.key}`, group.label, group.items, ports.openConversation));
  }
  return root;
}

let openOverviewDrawer: ReturnType<typeof createDrawer> | null = null;

/** Opens the overview in the shared drawer; resolves after it closes. */
export async function openCoordinatorOverview(ports: CoordinatorOverviewPorts): Promise<void> {
  openOverviewDrawer?.close();
  const panel = createCoordinatorOverviewPanel(ports);
  const drawer = createDrawer({ title: t('coordinatorProgress.overviewTitle'), body: panel });
  drawer.el.classList.add('coordinator-overview-drawer');
  openOverviewDrawer = drawer;
  document.body.append(drawer.el);
  const closed = drawer.open();
  await closed;
  drawer.el.remove();
  if (openOverviewDrawer === drawer) openOverviewDrawer = null;
}
