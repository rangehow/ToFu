/** User-centric Resource Detail Inspector Drawer for any Hub resource
 * (domestic & global cloud drives, mounted storage, knowledge bases, workspaces,
 * proxies, custom compute, channels, subscriptions).
 *
 * Shows what humans care about: real-time availability, capacity/latency metrics,
 * exact mount path / endpoint (1-click copy), read/write mode, how the LLM automatically
 * utilizes this resource in chat, and 1-click Browse / Probe / Pause / Edit / Remove controls.
 */
import { t } from '../../i18n';
import { createButton, createDrawer, toast } from '../../ui';
import { el } from '../../features/devices/dom';
import { CLOUD_DRIVE_SUBTYPES, type HubResourceItem } from '../../features/devices/hub-model';
import { categoryLabel, statusLabel } from './view';

export interface ResourceInspectorPorts {
  item: HubResourceItem;
  canManage: boolean;
  onBrowseDrive?(): void;
  onProbe?(): void;
  onToggleEnabled?(): void;
  onEdit?(): void;
  onDelete?(): void;
  onAskChat(): void;
  onPrimaryAction?(): void;
  onClosed?(): void;
}

function agentUsageSummary(item: HubResourceItem): { title: string; detail: string } {
  if (item.subtype === 'google_colab') {
    return {
      title: t('devicesPage.hub.inspector.agentReady'),
      detail: t('devicesPage.hub.inspector.agentColab'),
    };
  }
  if (item.source === 'google_drive' || item.id === 'gdrive:managed') {
    return {
      title: t('devicesPage.hub.inspector.agentReady'),
      detail: t('devicesPage.hub.inspector.agentGdrive'),
    };
  }
  if (item.source === 'remote_access' || item.subtype === 'remote_access') {
    return {
      title: t('devicesPage.hub.inspector.agentReady'),
      detail: t('devicesPage.hub.inspector.agentRemote'),
    };
  }
  if (typeof item.meta?.cloud_driver === 'string' && item.meta.cloud_driver) {
    const customId = typeof item.meta.custom_id === 'string'
      ? item.meta.custom_id
      : item.id.replace(/^custom:/, '');
    return {
      title: t('devicesPage.hub.inspector.agentReady'),
      detail: t('devicesPage.hub.inspector.agentNativeDrive', { name: item.name, id: customId }),
    };
  }
  if (item.mount_path) {
    return {
      title: t('devicesPage.hub.inspector.agentReady'),
      detail: t('devicesPage.hub.inspector.agentStorage', { id: item.id, path: item.mount_path }),
    };
  }
  if (CLOUD_DRIVE_SUBTYPES.has(item.subtype) || item.endpoint) {
    return {
      title: t('devicesPage.hub.inspector.agentReady'),
      detail: t('devicesPage.hub.inspector.agentEndpoint', { name: item.name }),
    };
  }
  return {
    title: t('devicesPage.hub.inspector.agentReady'),
    detail: t('devicesPage.hub.inspector.agentGeneric', { name: item.name }),
  };
}

export function openResourceInspector(ports: ResourceInspectorPorts): () => void {
  const { item } = ports;
  const body = el('div', 'rh-inspector');
  const drawer = createDrawer({
    title: item.name,
    body,
    closeLabel: t('devicesPage.drawer.close'),
  });
  drawer.el.classList.add('rh-inspector-shell');

  // 1. Hero status & primary actions
  const hero = el('div', 'rh-inspector__hero');
  const subParts = [categoryLabel(item.category), item.provider, item.linked_subscription].filter(Boolean);
  const statusLine = el('div', 'rh-inspector__status-row');
  statusLine.append(
    el('span', `rh-status-dot rh-status-dot--${item.status}`),
    el('strong', '', statusLabel(item.status)),
  );
  if (item.enabled === false) {
    statusLine.append(el('span', 'rh-badge-paused', t('devicesPage.hub.badgePaused')));
  }
  if (subParts.length) statusLine.append(el('span', 'devices-muted', `· ${subParts.join(' · ')}`));
  hero.append(statusLine);
  if (item.summary) hero.append(el('p', 'rh-inspector__summary', item.summary));

  const actionRow = el('div', 'rh-inspector__actions');
  if (item.action?.kind === 'browse_drive' && ports.onBrowseDrive) {
    actionRow.append(createButton({
      label: t('devicesPage.hub.actionBrowseDrive'),
      variant: 'primary',
      size: 'sm',
      onClick: () => { drawer.close(); ports.onBrowseDrive?.(); },
    }));
  }
  actionRow.append(createButton({
    label: t('devicesPage.resources.openInChat'),
    variant: item.action?.kind === 'browse_drive' && ports.onBrowseDrive ? 'secondary' : 'primary',
    size: 'sm',
    onClick: () => { drawer.close(); ports.onAskChat(); },
  }));
  if (item.managed && ports.canManage && ports.onProbe) {
    actionRow.append(createButton({
      label: t('devicesPage.hub.actionProbe'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => ports.onProbe?.(),
    }));
  }
  if (item.managed && ports.canManage && ports.onToggleEnabled) {
    actionRow.append(createButton({
      label: item.enabled === false ? t('devicesPage.hub.actionEnable') : t('devicesPage.hub.actionPause'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => { drawer.close(); ports.onToggleEnabled?.(); },
    }));
  }
  if (item.managed && ports.canManage && ports.onEdit) {
    actionRow.append(createButton({
      label: t('devicesPage.hub.actionEdit'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => { drawer.close(); ports.onEdit?.(); },
    }));
  }
  if (!item.managed && ports.onPrimaryAction && (
    item.action?.kind === 'open_settings_tab'
    || item.action?.kind === 'open_gdrive'
    || item.action?.kind === 'open_remote_access'
  )) {
    const label = item.action.kind === 'open_gdrive'
      ? (item.status === 'online' ? t('devicesPage.hub.actionBrowseGdrive') : t('devicesPage.hub.actionConnectGdrive'))
      : item.action.kind === 'open_remote_access'
        ? (item.status === 'online' ? t('devicesPage.hub.actionManageRemote') : t('devicesPage.hub.actionSetupRemote'))
        : t('devicesPage.hub.actionConfigure');
    actionRow.append(createButton({
      label,
      variant: 'secondary',
      size: 'sm',
      onClick: () => { drawer.close(); ports.onPrimaryAction?.(); },
    }));
  }
  if (item.managed && ports.canManage && ports.onDelete) {
    actionRow.append(createButton({
      label: t('devicesPage.hub.actionDelete'),
      variant: 'danger',
      size: 'sm',
      onClick: () => { drawer.close(); ports.onDelete?.(); },
    }));
  }
  hero.append(actionRow);
  body.append(hero);

  // 2. Agent utilization callout
  const agentInfo = agentUsageSummary(item);
  const agentCard = el('section', 'rh-inspector__agent-card');
  agentCard.append(
    el('span', 'rh-inspector__agent-badge', agentInfo.title),
    el('p', 'rh-inspector__agent-desc', agentInfo.detail),
  );
  body.append(agentCard);

  // 3. Key specs & capacity metrics
  const metrics = item.metrics ?? [];
  if (metrics.length) {
    const metricsSec = el('section', 'rh-inspector__section');
    metricsSec.append(el('h3', '', t('devicesPage.drawer.overviewTitle')));
    const statMetrics = metrics.filter(m => typeof m.ratio !== 'number');
    const barMetrics = metrics.filter(m => typeof m.ratio === 'number');
    if (statMetrics.length) {
      const grid = el('div', 'devices-drawer__stats');
      for (const m of statMetrics) {
        const card = el('div', 'devices-drawer__stat');
        card.append(
          el('span', 'devices-drawer__stat-label', m.label),
          el('strong', 'devices-drawer__stat-value', m.value),
        );
        grid.append(card);
      }
      metricsSec.append(grid);
    }
    for (const m of barMetrics) {
      const pct = Math.round((m.ratio ?? 0) * 100);
      const block = el('div', 'rh-meter-block');
      const head = el('div', 'rh-meter-block__head');
      head.append(el('span', '', m.label), el('strong', '', m.value));
      const track = el('div', 'rh-meter');
      const fill = el('div', pct >= 85 ? 'rh-meter__fill rh-meter__fill--warn' : 'rh-meter__fill');
      fill.style.width = `${pct}%`;
      track.append(fill);
      block.append(head, track);
      metricsSec.append(block);
    }
    body.append(metricsSec);
  }

  // 4. Connection / Mount Details with 1-click Copy
  const facts: Array<{ label: string; value: string; copyable?: boolean }> = [];
  if (item.last_probe?.account_label) {
    facts.push({ label: t('devicesPage.hub.inspector.account'), value: item.last_probe.account_label });
  }
  if (item.mount_path) facts.push({ label: t('devicesPage.hub.fieldMountPath'), value: item.mount_path, copyable: true });
  if (item.endpoint) facts.push({ label: t('devicesPage.hub.fieldEndpoint'), value: item.endpoint, copyable: true });
  if (item.access_mode) {
    facts.push({
      label: t('devicesPage.hub.fieldAccessMode'),
      value: item.access_mode === 'read_write' ? t('devicesPage.hub.modeRw') : t('devicesPage.hub.modeRo'),
    });
  }
  if (item.location) facts.push({ label: t('devicesPage.hub.inspector.location'), value: item.location });
  if (item.tags?.length) {
    facts.push({ label: t('devicesPage.hub.inspector.tags'), value: item.tags.join(', ') });
  }
  if (item.last_probe?.detail) {
    const latency = item.last_probe.latency_ms !== undefined ? ` (${item.last_probe.latency_ms} ms)` : '';
    facts.push({ label: t('devicesPage.hub.inspector.lastProbe'), value: `${item.last_probe.detail}${latency}` });
  }
  if (item.notes) facts.push({ label: t('devicesPage.hub.fieldNotes'), value: item.notes });

  if (facts.length) {
    const detailSec = el('section', 'rh-inspector__section');
    detailSec.append(el('h3', '', t('devicesPage.hub.inspector.detailsTitle')));
    const list = el('div', 'rh-inspector__facts');
    for (const f of facts) {
      const row = el('div', 'rh-inspector__fact');
      const left = el('div', 'rh-inspector__fact-body');
      left.append(
        el('span', 'rh-inspector__fact-label', f.label),
        f.copyable ? el('code', 'rh-inspector__fact-code', f.value) : el('span', 'rh-inspector__fact-val', f.value),
      );
      row.append(left);
      if (f.copyable) {
        row.append(createButton({
          label: t('devicesPage.wizard.copy'),
          variant: 'ghost',
          size: 'sm',
          onClick: async () => {
            try {
              await navigator.clipboard.writeText(f.value);
              toast(t('devicesPage.wizard.copied'), { variant: 'success' });
            } catch {
              toast(f.value, { variant: 'info' });
            }
          },
        }));
      }
      list.append(row);
    }
    detailSec.append(list);
    body.append(detailSec);
  }

  document.body.append(drawer.el);
  void drawer.open().then(() => {
    drawer.el.remove();
    ports.onClosed?.();
  });
  return () => drawer.close();
}
