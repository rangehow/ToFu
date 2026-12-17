/** User-centric device & node detail drawer:
 *
 * Leads with what owners actually care about—live hardware & compute specs
 * (CPU, RAM, GPU, Disk free bar, installed toolchains), active workload &
 * shared folders, and 1-click "Max Out All Permissions" full-trust control—
 * while keeping granular per-capability switches, conflict reconciliation,
 * default routing, and low-level technical diagnostics cleanly organized.
 */
import { t } from '../../i18n';
import { createAlert, createButton, createChoice, createDialog, createDisclosureSummary, createDrawer, createField, toast } from '../../ui';
import { el, fullTime, usageMeter } from './dom';
import { ageLabel, defaultKindLabel, routeLabel, tierLongLabel } from './labels';
import type { DevicesSnapshot, DevicesStore } from './live';
import {
  DEFAULT_KINDS, PRESETS, TIERS, type DefaultKind, type DeviceRow, type FabricNodeSummary,
  type WireBrowserClient,
} from './model';
import { statusCell } from './page';

export interface DrawerPorts {
  ensureRelay(): void;
  openBrowserAccess?(): Promise<void> | void;
  openPairing?(confirmNodeId?: string): void;
  now?(): number;
}

function currentBrowser(snapshot: DevicesSnapshot, clientId: string | null): WireBrowserClient | undefined {
  if (!clientId || snapshot.disconnected || snapshot.staleSources.includes('browsers')
    || snapshot.sources?.browsers.state !== 'ok') return undefined;
  const matches = snapshot.sources.browsers.value.filter(client => client.client_id === clientId);
  return matches.length === 1 ? matches[0] : undefined;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function definition(list: HTMLElement, term: string, value: Node | string): void {
  const row = el('div', 'devices-drawer__fact');
  const dt = el('dt', '', term);
  const dd = el('dd');
  dd.append(value);
  row.append(dt, dd);
  list.append(row);
}

function formatGib(gib: number): string {
  if (gib >= 1024) return `${(gib / 1024).toFixed(1)} TiB`;
  return gib >= 10 ? `${Math.round(gib)} GiB` : `${gib.toFixed(1)} GiB`;
}

function fabricNodeFor(row: DeviceRow, snapshot: DevicesSnapshot): FabricNodeSummary | null {
  if (snapshot.sources?.fabric?.state !== 'ok' || !snapshot.sources.fabric.value.available) return null;
  const targetId = row.kind === 'self' ? 'home' : row.nodeId;
  if (!targetId) return null;
  return snapshot.sources.fabric.value.resource_center?.nodes.find(n => n.id === targetId) ?? null;
}

export function openDeviceDrawer(
  store: DevicesStore,
  key: string,
  ports: DrawerPorts,
  onClosed?: () => void,
): () => void {
  const now = ports.now || (() => Date.now());
  const body = el('div', 'devices-drawer');
  const pending = new Set<string>();
  let renaming = false;
  let removalError: string | null = null;
  let lastRow: DeviceRow | null = null;
  let removalConfirmation: ReturnType<typeof createDialog> | undefined;
  const drawer = createDrawer({ title: '', body, closeLabel: t('devicesPage.drawer.close') });
  drawer.el.classList.add('devices-drawer-shell');
  const titleNode = drawer.el.querySelector('.ui-dialog__title');
  const closeButton = drawer.el.querySelector<HTMLButtonElement>('.ui-dialog__header button');
  titleNode?.classList.add('devices-drawer__title');

  const write = async (id: string, action: () => Promise<unknown>, done?: string) => {
    pending.add(id);
    render(store.snapshot());
    try {
      await action();
      if (done && drawer.el.open) toast(done, { variant: 'success' });
      return true;
    } catch (error) {
      if (drawer.el.open) {
        const message = t('devicesPage.error.save', { message: errorText(error) });
        if (id === 'remove') removalError = message;
        else toast(message, { variant: 'error' });
      }
      return false;
    } finally {
      if (!id.startsWith('ceiling:')) {
        const refreshed = store.refresh();
        if (id === 'default' || id === 'rename') await refreshed;
      }
      pending.delete(id);
      if (drawer.el.open) render(store.snapshot());
    }
  };

  const header = (row: DeviceRow, stale: boolean) => {
    const wrap = el('div', 'devices-drawer__head ui-row ui-row--between ui-row--wrap');
    if (renaming && row.nodeId) {
      const nodeId = row.nodeId;
      const field = createField({ label: t('devicesPage.drawer.renameLabel'), value: row.name, size: 'sm' });
      const input = field.control as HTMLInputElement;
      const save = createButton({
        label: t('devicesPage.drawer.renameSave'), variant: 'primary', size: 'sm',
        onClick: () => {
          const name = input.value.trim();
          renaming = false;
          if (name && name !== row.name) void write('rename', () => store.client.rename(nodeId, name));
          else render(store.snapshot());
        },
      });
      const cancel = createButton({
        label: t('devicesPage.cancel'), variant: 'ghost', size: 'sm',
        onClick: () => { renaming = false; render(store.snapshot()); },
      });
      wrap.append(field.el, el('div', 'ui-row'));
      wrap.lastElementChild?.append(save, cancel);
      queueMicrotask(() => input.focus());
      return wrap;
    }
    wrap.append(statusCell(row, now(), stale));
    const actions = el('div', 'ui-row devices-drawer__actions');
    if (row.nodeId && (row.kind === 'computer' || row.kind === 'server')) {
      actions.append(createButton({
        label: t('devicesPage.drawer.rename'), variant: 'secondary', size: 'sm',
        disabled: pending.has('rename'), onClick: () => { renaming = true; render(store.snapshot()); },
      }));
      const remove = removeButton(row);
      if (remove) actions.append(remove);
    }
    wrap.append(actions);
    return wrap;
  };

  /** Hardware, compute, disk & live activity overview—what users actually care about first. */
  const overviewCards = (row: DeviceRow, snapshot: DevicesSnapshot) => {
    const node = fabricNodeFor(row, snapshot);
    const tiles: Array<{ label: string; value: string; sub?: string }> = [];

    if (node?.compute?.cpu_cores !== undefined) {
      tiles.push({ label: t('devicesPage.fabric.cpu'), value: `${node.compute.cpu_cores} Cores` });
    }
    if (node?.compute?.memory_gib !== undefined) {
      tiles.push({ label: t('devicesPage.fabric.ram'), value: formatGib(node.compute.memory_gib) });
    }
    if (node?.compute?.accelerators?.length) {
      const gpuText = node.compute.accelerators
        .map(a => `${a.count}× ${a.model || a.kind}`)
        .join(', ');
      const vram = node.compute.accelerators
        .map(a => (a.memory_gib_per_device ? `${formatGib(a.memory_gib_per_device)}` : ''))
        .filter(Boolean)
        .join(' / ');
      tiles.push({ label: t('devicesPage.fabric.gpu'), value: gpuText, sub: vram || undefined });
    }
    if (row.kind === 'computer' || row.kind === 'server') {
      tiles.push({
        label: t('devicesPage.drawer.running'),
        value: `${row.running}`,
        sub: row.waiting > 0 ? `${t('devicesPage.drawer.waiting')}: ${row.waiting}` : undefined,
      });
      if (row.rttMs !== null) {
        tiles.push({
          label: t('devicesPage.drawer.rtt'),
          value: t('devicesPage.status.rtt', { ms: String(row.rttMs) }),
        });
      }
    }
    if (row.kind === 'self') {
      const home = snapshot.sources?.home;
      if (home?.state === 'ok') {
        if (home.value.storage) {
          tiles.push({ label: t('devicesPage.drawer.storage'), value: home.value.storage });
        }
        if (home.value.bootedAt) {
          tiles.push({
            label: t('devicesPage.drawer.uptime'),
            value: t('devicesPage.drawer.ago', { age: ageLabel(home.value.bootedAt, now()) }),
          });
        }
      }
    }

    const hasStorage = !!(node?.storage && node.storage.disk_total_gib > 0);
    const hasRuntimes = !!(node?.runtimes?.length);
    if (!tiles.length && !hasStorage && !hasRuntimes) return null;

    const section = el('section', 'devices-drawer__section devices-drawer__overview');
    section.append(el('h3', '', t('devicesPage.drawer.overviewTitle')));

    if (tiles.length) {
      const grid = el('div', 'devices-drawer__stats');
      for (const tile of tiles) {
        const card = el('div', 'devices-drawer__stat');
        card.append(
          el('span', 'devices-drawer__stat-label', tile.label),
          el('strong', 'devices-drawer__stat-value', tile.value),
        );
        if (tile.sub) card.append(el('span', 'devices-drawer__stat-sub', tile.sub));
        grid.append(card);
      }
      section.append(grid);
    }

    if (hasStorage && node?.storage) {
      const total = node.storage.disk_total_gib;
      const free = node.storage.disk_free_gib;
      const usedPct = Math.round(Math.max(0, Math.min(100, ((total - free) / total) * 100)));
      section.append(usageMeter(
        t('devicesPage.drawer.diskCapacity'), `${formatGib(free)} / ${formatGib(total)}`, usedPct,
      ));
    }

    if (hasRuntimes && node?.runtimes) {
      const rtWrap = el('div', 'devices-drawer__runtimes');
      rtWrap.append(el('span', 'devices-drawer__stat-label', t('devicesPage.fabric.runtimes')));
      const pills = el('div', 'devices-drawer__pills');
      for (const rt of node.runtimes) pills.append(el('span', 'devices-drawer__pill', rt));
      rtWrap.append(pills);
      section.append(rtWrap);
    }

    return section;
  };

  const homeHelp = (row: DeviceRow) => {
    if (row.kind !== 'self') return null;
    const section = el('section', 'devices-drawer__section');
    section.append(el('h3', '', t('devicesPage.drawer.elsewhereTitle')));
    const home = store.snapshot().sources?.home;
    const host = home?.state === 'ok' ? home.value.host : window.location.host;
    section.append(el('p', '', t('devicesPage.drawer.elsewhere', { host })));
    section.append(el('p', 'devices-note', t('devicesPage.drawer.remoteGap')));
    section.append(createButton({
      label: t('devicesPage.drawer.copyAddress'), variant: 'secondary', size: 'sm',
      onClick: async () => {
        try {
          await navigator.clipboard.writeText(`${window.location.protocol}//${host}`);
          toast(t('devicesPage.drawer.addressCopied'), { variant: 'success' });
        } catch (error) {
          toast(t('devicesPage.error.copy', { message: errorText(error) }), { variant: 'error' });
        }
      },
    }));
    return section;
  };

  const capabilities = (row: DeviceRow, snapshot: DevicesSnapshot) => {
    const section = el('section', 'devices-drawer__section');
    const titleRow = el('div', 'devices-drawer__section-head');
    titleRow.append(el('h3', '', t(row.kind === 'browser'
      ? 'devicesPage.drawer.colCapability' : 'devicesPage.drawer.caps')));
    section.append(titleRow);

    if (row.kind === 'self') {
      section.append(el('p', 'devices-muted', t('devicesPage.drawer.selfBody')));
      return section;
    }
    if (row.kind === 'browser') {
      section.append(el('p', '', t('devicesPage.drawer.browserBody')));
      section.append(el('p', 'devices-muted', row.capabilities.join(' · ')));
      const browser = currentBrowser(snapshot, row.nodeId);
      const label = browser ? `${row.name} · ${browser.client_id} · ${browser.profile || '—'}` : row.name;
      section.append(el('p', 'devices-note', `${t('welcome.browser')}: ${label}`));
      section.append(createButton({
        label: t('settings.browserConnection'), variant: 'secondary', size: 'sm',
        disabled: !browser || !ports.openBrowserAccess,
        onClick: async () => {
          const selected = currentBrowser(store.snapshot(), row.nodeId);
          if (!drawer.el.open || !browser || !selected || selected.profile !== browser.profile) {
            if (drawer.el.open) toast(t('settings.browserStatusUnavailable'), { variant: 'error' });
            return;
          }
          if (!ports.openBrowserAccess) return;
          drawer.close();
          try {
            await ports.openBrowserAccess();
            const current = currentBrowser(store.snapshot(), row.nodeId);
            toast(`${t('welcome.browser')}: ${label}\n${current && current.profile === browser.profile
              ? t('devicesPage.drawer.browserBody') : t('settings.browserStatusUnavailable')}`, { variant: 'info' });
          } catch {
            toast(t('uiNav.jumpUnavailable'), { variant: 'error' });
          }
        },
      }));
      return section;
    }

    const permissions = row.permissions;
    const nodeId = row.nodeId;
    const review = nodeId ? snapshot.ceilingReviews.get(nodeId) : undefined;
    const stale = snapshot.staleSources.includes('permissions');

    // 1-click "Max Out All Permissions" full-trust control
    if (permissions && nodeId) {
      const allHomeOn = TIERS.every(tier => tier === 'read' || !!permissions.home[tier]);
      if (allHomeOn) {
        titleRow.append(el('span', 'ui-badge ui-badge--success', t('devicesPage.drawer.fullTrustActive')));
      } else {
        titleRow.append(createButton({
          label: t('devicesPage.drawer.enableAllPerms'),
          variant: 'primary',
          size: 'sm',
          disabled: pending.has('ceiling:all') || row.state === 'pending' || stale || !!review || !Number.isSafeInteger(permissions.rev),
          onClick: () => void write(
            'ceiling:all',
            () => store.setCeiling(nodeId, PRESETS.full, permissions.rev),
            t('devicesPage.drawer.fullTrustSaved'),
          ),
        }));
      }
    }

    if (nodeId && review) {
      const alert = createAlert({ variant: 'error', title: t('devicesPage.error.save', { message: review.message }) }).el;
      section.append(alert);
      const actions = el('div', 'ui-row ui-row--wrap');
      const changes = TIERS.flatMap(tier => {
        if (tier === 'read' || review.unsent[tier] === undefined || review.unsent[tier] === permissions?.home[tier]) return [];
        const state = t(review.unsent[tier] ? 'devicesPage.drawer.effOn' : 'devicesPage.drawer.effHomeOff');
        return [el('li', '', `${tierLongLabel(tier)}: ${state}`)];
      });
      if (changes.length && permissions) {
        const list = el('ul');
        list.append(...changes);
        section.append(list);
        actions.append(createButton({
          label: t('devicesPage.wizard.confirm'), variant: 'primary', size: 'sm',
          disabled: stale || !!review.reading || pending.has('ceiling:review'),
          onClick: () => void write('ceiling:review', () => store.confirmCeilingReview(nodeId, review, permissions.rev)),
        }));
      }
      if (stale) actions.append(createButton({
        label: t('boot.retry'), variant: 'secondary', size: 'sm',
        onClick: () => void store.refresh(),
      }));
      actions.append(createButton({
        label: t('devicesPage.cancel'), variant: 'ghost', size: 'sm',
        disabled: !!review.reading, onClick: () => store.discardCeilingReview(nodeId, review),
      }));
      section.append(actions);
    }

    const table = el('table', 'ui-table devices-caps');
    const head = el('tr');
    for (const label of [t('devicesPage.drawer.colCapability'), t('devicesPage.drawer.colHome'),
      t('devicesPage.drawer.colDevice'), t('devicesPage.drawer.colEffective')]) {
      const th = el('th', '', label);
      th.scope = 'col';
      head.append(th);
    }
    const thead = el('thead');
    thead.append(head);
    const tbody = el('tbody');
    for (const tier of TIERS) {
      const tr = el('tr');
      const name = el('th', '', tierLongLabel(tier));
      name.scope = 'row';
      const homeCell = el('td');
      const homeOn = tier === 'read' || !!permissions?.home[tier];
      const device = permissions?.device ?? null;
      const deviceOn = device ? device[tier] : row.declared[tier] === true;
      if (tier === 'read' && permissions) {
        const floor = el('span', 'ui-badge ui-badge--info devices-chip', t('devicesPage.drawer.always'));
        floor.title = t('devicesPage.drawer.readFloor');
        homeCell.append(floor);
      } else if (tier !== 'read' && permissions && nodeId) {
        const id = `ceiling:${tier}`;
        const choice = createChoice({
          type: 'switch',
          label: t('devicesPage.drawer.homeSwitch', { capability: tierLongLabel(tier) }),
          checked: homeOn,
          disabled: pending.has(id) || pending.has('ceiling:all') || row.state === 'pending' || stale || !!review || !Number.isSafeInteger(permissions.rev),
          onChange: checked => void write(id, () => store.setCeilingTier(nodeId, tier, checked, permissions.rev)),
        });
        choice.el.classList.add('devices-switch');
        homeCell.append(choice.el);
      } else {
        homeCell.append(el('span', 'devices-muted', '—'));
      }
      const deviceCell = el('td');
      const deviceState = el('span', `ui-badge devices-chip ${deviceOn ? 'ui-badge--success' : 'devices-chip--off'}`,
        deviceOn ? t('devicesPage.drawer.effOn') : t('devicesPage.drawer.deviceOffShort'));
      deviceState.setAttribute('aria-label', t('devicesPage.drawer.deviceSwitch', { capability: tierLongLabel(tier) }));
      deviceCell.append(deviceState);
      const effective = el('td');
      const effectiveOn = permissions ? permissions.effective[tier] : null;
      if (effectiveOn === true) effective.append(el('span', 'devices-on', t('devicesPage.drawer.effOn')));
      else if (effectiveOn === false) {
        effective.append(homeOn
          ? el('span', 'devices-warn', t('devicesPage.drawer.effDeviceOff'))
          : el('span', 'devices-muted', t('devicesPage.drawer.effHomeOff')));
      } else effective.append(el('span', 'devices-muted', '—'));
      tr.append(name, homeCell, deviceCell, effective);
      tbody.append(tr);
    }
    table.append(thead, tbody);
    const scroller = el('div', 'devices-caps__scroll');
    scroller.append(table);
    section.append(scroller);
    section.append(el('p', 'devices-note', permissions ? t('devicesPage.drawer.deviceNote') : t('devicesPage.drawer.homeUnavailable')));
    return section;
  };

  const folders = (row: DeviceRow) => {
    if (row.kind === 'browser') return null;
    const section = el('section', 'devices-drawer__section');
    section.append(el('h3', '', t('devicesPage.drawer.shared')));
    if (!row.shareRoots.length) section.append(el('p', 'devices-muted', t('devicesPage.drawer.sharedNone')));
    else {
      const list = el('ul', 'devices-drawer__roots');
      for (const root of row.shareRoots) list.append(el('li', '', root));
      section.append(list, el('p', 'devices-muted', t('devicesPage.drawer.sharedNote')));
    }
    return section;
  };

  const routing = (row: DeviceRow, snapshot: DevicesSnapshot) => {
    const kind = row.kind as DefaultKind;
    if (!row.nodeId || !(DEFAULT_KINDS as readonly string[]).includes(kind)) return null;
    if (snapshot.sources?.defaults.state !== 'ok') return null;
    const nodeId = row.nodeId;
    const section = el('section', 'devices-drawer__section');
    section.append(el('h3', '', t('devicesPage.drawer.routing')));
    const choice = createChoice({
      type: 'switch',
      label: t('devicesPage.drawer.default', { kind: defaultKindLabel(kind) }),
      checked: row.isDefault,
      disabled: pending.has('default') || row.state === 'pending',
      onChange: checked => void write('default', () => store.client.setDefault(kind, checked ? nodeId : null)),
    });
    section.append(choice.el, el('p', 'devices-muted', t('devicesPage.drawer.defaultHint')));
    return section;
  };

  /** Low-level connection & diagnostic details neatly tucked into a collapsible disclosure. */
  const technicalDiagnostics = (row: DeviceRow, snapshot: DevicesSnapshot) => {
    const node = fabricNodeFor(row, snapshot);
    const list = el('dl', 'devices-drawer__facts');
    if (row.lastSeenMs !== null && row.kind !== 'browser') {
      const seen = el('span', '', t('devicesPage.drawer.ago', { age: ageLabel(row.lastSeenMs, now()) }));
      seen.title = fullTime(row.lastSeenMs);
      definition(list, t('devicesPage.drawer.lastSeen'), seen);
    }
    const route = el('span', '', routeLabel(row.route));
    if (row.route === 'browser_relay') {
      route.append(el('span', 'devices-muted', ` — ${t('devicesPage.route.browserRelayHint')}`));
    }
    definition(list, t('devicesPage.drawer.route'), route);
    if (row.version) {
      definition(list, t('devicesPage.drawer.version'), `${row.version} · ${row.outdated
        ? t('devicesPage.updateAvailable') : t('devicesPage.drawer.versionCurrent')}`);
    }
    if (row.system) definition(list, t('devicesPage.drawer.system'), row.system);
    if (row.fingerprint) definition(list, t('devicesPage.drawer.fingerprint'), row.fingerprint);
    if (node?.reachability?.length) {
      definition(list, t('devicesPage.fabric.directReachability'), node.reachability
        .map(r => `${r.target}: ${r.state}`).join(' · '));
    }

    const details = document.createElement('details');
    details.className = 'devices-drawer__tech';
    const summary = createDisclosureSummary(document, t('devicesPage.drawer.techDetails'));
    summary.classList.add('devices-drawer__tech-summary');
    details.append(summary, list);
    return details;
  };

  const removeButton = (row: DeviceRow) => {
    if (!row.nodeId || row.inProcess || (row.kind !== 'computer' && row.kind !== 'server')) return null;
    const nodeId = row.nodeId;
    return createButton({
      label: t('devicesPage.drawer.remove'), variant: 'danger', size: 'sm', disabled: pending.has('remove'),
      onClick: async () => {
        if (removalConfirmation) return;
        const confirmation = createDialog({
          title: t('devicesPage.drawer.removeTitle', { name: row.name }),
          body: t('devicesPage.drawer.removeBody'),
          actions: [
            { id: 'cancel', label: t('devicesPage.cancel') },
            { id: 'remove', label: t('devicesPage.drawer.remove'), variant: 'danger' },
          ],
        });
        removalConfirmation = confirmation;
        const answer = await confirmation.open();
        removalConfirmation = undefined;
        if (answer !== 'remove' || !drawer.el.open || pending.has('remove')) return;
        removalError = null;
        const removed = await write('remove', () => store.client.remove(nodeId),
          t('devicesPage.drawer.removed', { name: row.name }));
        if (removed && drawer.el.open) drawer.close();
      },
    });
  };

  const removal = (row: DeviceRow) => {
    if (!row.inProcess) return null;
    return el('p', 'devices-muted', t('devicesPage.drawer.removeInProcess'));
  };

  const recovery = (row: DeviceRow | null, registryCurrent: boolean) => {
    const paired = row ?? lastRow;
    if (!paired || paired.inProcess || (paired.kind !== 'computer' && paired.kind !== 'server')) return null;

    const notice = el('section', 'ui-stack');
    notice.dataset.deviceRecovery = '';
    const control = (label: string, onClick: () => void) => createButton({ label, onClick, variant: 'secondary', size: 'sm' });
    let message: string;
    let action: HTMLButtonElement | undefined;
    if (!registryCurrent) {
      message = t('devicesPage.recovery.stale');
      action = control(t('devicesPage.retry'), () => { void store.refresh(); });
    } else if (!row) {
      message = t('devicesPage.recovery.removed');
      if (ports.openPairing) action = control(t('devicesPage.recovery.pairAgain'), () => ports.openPairing?.());
    } else if (row.state === 'offline' || row.state === 'never') {
      message = t('devicesPage.recovery.offline');
      if (row.route === 'browser_relay') action = control(t('devicesPage.relay.start'), () => ports.ensureRelay());
    } else if (row.state === 'pending' && row.nodeId && ports.openPairing) {
      const nodeId = row.nodeId;
      message = t('devicesPage.abilities.pending');
      action = control(t('devicesPage.action.review'), () => ports.openPairing?.(nodeId));
    } else if (row.state === 'conflict' && ports.openPairing) {
      message = t('devicesPage.abilities.conflict');
      action = control(t('devicesPage.recovery.pairAgain'), () => ports.openPairing?.());
    } else {
      return null;
    }
    notice.append(createAlert({ title: message, variant: 'warning' }).el);
    if (action) {
      action.dataset.deviceRecoveryAction = '';
      const actions = el('div', 'ui-row');
      actions.append(action);
      notice.append(actions);
    }
    return notice;
  };

  const render = (snapshot: DevicesSnapshot) => {
    const row = snapshot.fleet?.rows.find(candidate => candidate.key === key) || null;
    const active = document.activeElement;
    const focusLabel = active?.closest('label')?.textContent || '';
    const recoveryFocus = body.contains(active) && active?.hasAttribute('data-device-recovery-action');
    const registryCurrent = !snapshot.disconnected && snapshot.sources?.nodes.state === 'ok'
      && !snapshot.staleSources.includes('nodes');
    const recoveryNotice = recovery(row, registryCurrent);
    const removalAlert = removalError ? createAlert({ variant: 'error', title: removalError }).el : null;
    const title = row?.name ?? lastRow?.name ?? t('devicesPage.title');
    if (titleNode) titleNode.textContent = title;
    drawer.el.setAttribute('aria-label', title);
    if (!row) {
      body.replaceChildren(recoveryNotice
        ?? el('p', 'devices-muted', snapshot.fleet ? t('devicesPage.drawer.gone') : t('devicesPage.loading')));
      if (removalAlert) body.prepend(removalAlert);
    } else {
      lastRow = row;
      body.replaceChildren(...[
        header(row, snapshot.disconnected || (row.kind !== 'self' && row.kind !== 'browser' && !registryCurrent)),
        recoveryNotice,
        removalAlert,
        overviewCards(row, snapshot),
        folders(row),
        capabilities(row, snapshot),
        routing(row, snapshot),
        homeHelp(row),
        technicalDiagnostics(row, snapshot),
        removal(row),
      ].filter((node): node is HTMLElement => !!node));
    }
    if (recoveryFocus) {
      (body.querySelector<HTMLButtonElement>('[data-device-recovery-action]') ?? closeButton)?.focus();
    } else if (focusLabel) {
      const match = [...body.querySelectorAll('label')].find(label => label.textContent === focusLabel);
      match?.querySelector('input')?.focus();
    }
  };

  const unsubscribe = store.subscribe(render);
  const onLanguage = () => render(store.snapshot());
  window.addEventListener('tofu:language-change', onLanguage);
  document.body.append(drawer.el);
  const closed = drawer.open();
  void closed.then(() => {
    unsubscribe();
    window.removeEventListener('tofu:language-change', onLanguage);
    drawer.el.remove();
    onClosed?.();
  });
  return () => {
    removalConfirmation?.close();
    drawer.close();
  };
}
