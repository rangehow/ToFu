/** Composer Resource Fabric Quick-Mount Picker.
 *
 * Lets users mount `@drive://<id>/<path>` cloud-drive files, specify Colab GPU /
 * SSH / paired desktop compute nodes, or attach cross-node `tofu://` workspaces
 * straight from the conversation composer without leaving chat.
 */
import { t } from '../i18n';
import { iconHtml } from '../icons';
import { createButton, createSpinner, toast } from '../ui';
import type { DevicesClient } from './devices/client';
import {
  CLOUD_DRIVE_SUBTYPES, projectHubFromDevicesSnapshot, type CloudDriveEntry, type HubResourceItem,
} from './devices/hub-model';
import type { DevicesStore } from './devices/live';
import { getDevicesStore } from './devices/shell';
import { goToWorkspace } from '../application-shell/page-host';

export type MountTab = 'drives' | 'compute' | 'workspaces';

export interface ResourceMountPickerPorts {
  store?: DevicesStore;
  input?: () => HTMLTextAreaElement | null;
  openHub?: () => void;
  doc?: Document;
}

/** Inserts a canonical `@drive://` or `tofu://` reference at the composer cursor
 * (preserving surrounding text) and fires an `input` event so autosize updates. */
export function insertComposerResourceToken(input: HTMLTextAreaElement, token: string): void {
  const clean = token.trim();
  if (!clean) return;
  const start = typeof input.selectionStart === 'number' ? input.selectionStart : input.value.length;
  const end = typeof input.selectionEnd === 'number' ? input.selectionEnd : input.value.length;
  const before = input.value.slice(0, start);
  const after = input.value.slice(end);
  const lead = before.length > 0 && !/\s$/.test(before) ? ' ' : '';
  const trail = after.length > 0 && !/^\s/.test(after) ? ' ' : ' ';
  const inserted = `${lead}${clean}${trail}`;
  input.value = `${before}${inserted}${after}`;
  const cursor = before.length + inserted.length;
  input.focus();
  try {
    input.setSelectionRange(cursor, cursor);
  } catch {
    // Non-selectable element in synthetic DOM environments.
  }
  input.dispatchEvent(new Event('input', { bubbles: true }));
}

function customIdOf(item: HubResourceItem): string {
  return typeof item.meta?.custom_id === 'string' && item.meta.custom_id
    ? item.meta.custom_id
    : item.id.replace(/^custom:/, '');
}

function isDriveItem(item: HubResourceItem): boolean {
  return item.category === 'storage'
    || item.action?.kind === 'browse_drive'
    || item.action?.kind === 'open_gdrive'
    || CLOUD_DRIVE_SUBTYPES.has(item.subtype)
    || Boolean(item.mount_path);
}

function isComputeItem(item: HubResourceItem): boolean {
  return item.category === 'compute'
    || item.category === 'nodes'
    || item.subtype === 'google_colab'
    || item.subtype === 'ssh_host'
    || item.action?.kind === 'open_colab';
}

function formatDriveToken(item: HubResourceItem, filePath = '/'): string {
  const id = item.id === 'gdrive:managed' ? 'gdrive' : customIdOf(item);
  const clean = filePath.trim().replace(/^\/+/, '');
  return clean ? `@drive://${id}/${clean}` : `@drive://${id}/`;
}

function formatComputeToken(item: HubResourceItem): string {
  if (item.subtype === 'google_colab' || item.action?.kind === 'open_colab') {
    return `@compute://colab (${item.name})`;
  }
  const cleanId = item.id.replace(/^(node:|custom:)/, '');
  return `tofu://node/${cleanId}`;
}

function workspaceEntries(store: DevicesStore): Array<{ name: string; uri: string; location: string }> {
  const snap = store.snapshot();
  const fabric = snap.sources?.fabric?.state === 'ok' ? snap.sources.fabric.value : null;
  const center = fabric?.resource_center;
  const out: Array<{ name: string; uri: string; location: string }> = [];
  if (center?.workspaces?.length) {
    const nodeNames = new Map(center.nodes.map(n => [n.id, n.name]));
    for (const ws of center.workspaces) {
      const primary = ws.bindings.find(b => b.primary) ?? ws.bindings[0];
      const uri = primary?.uri || `tofu://workspace/${ws.id}`;
      const loc = [...new Set(ws.bindings.map(b => nodeNames.get(b.node_id) ?? b.node_id))].join(', ');
      out.push({ name: ws.name, uri, location: loc });
    }
  }
  const hub = projectHubFromDevicesSnapshot(snap);
  for (const item of hub.items) {
    if (item.subtype === 'workspace' && item.mount_path && !out.some(w => w.uri === item.mount_path)) {
      out.push({
        name: item.name,
        uri: item.mount_path.startsWith('tofu://') ? item.mount_path : `tofu://workspace/${customIdOf(item)}`,
        location: item.location || item.provider || '',
      });
    }
  }
  return out;
}

let activeClose: (() => void) | null = null;

export function closeResourceMountPicker(): void {
  activeClose?.();
  activeClose = null;
}

export function toggleResourceMountPicker(
  trigger: HTMLElement | null,
  ports: ResourceMountPickerPorts = {},
): () => void {
  if (activeClose) {
    closeResourceMountPicker();
    return () => {};
  }
  const doc = ports.doc ?? document;
  const store = ports.store ?? getDevicesStore();
  const resolveInput = ports.input ?? (() => doc.getElementById('userInput') as HTMLTextAreaElement | null);
  const client: DevicesClient = store.client;

  const popover = doc.createElement('div');
  popover.id = 'resourceMountPopover';
  popover.className = 'resource-mount-popover';
  popover.setAttribute('role', 'dialog');
  popover.setAttribute('aria-label', t('resourceMount.title'));

  let tab: MountTab = 'drives';
  let browsingItem: HubResourceItem | null = null;
  let browsePath = '/';
  let browseFiles: CloudDriveEntry[] = [];
  let browseLoading = false;
  let browseError = '';
  let closed = false;
  const controller = new AbortController();

  const insertAndClose = (token: string) => {
    const input = resolveInput();
    if (input) {
      insertComposerResourceToken(input, token);
      toast(t('resourceMount.insertedToast', { ref: token }), { variant: 'success' });
    }
    dispose();
  };

  async function loadBrowse(item: HubResourceItem, path: string): Promise<void> {
    browsingItem = item;
    browsePath = path;
    browseLoading = true;
    browseError = '';
    render();
    try {
      const id = customIdOf(item);
      if (!client.listHubItemFiles) {
        browseError = t('devicesPage.resources.unavailable');
      } else {
        const res = await client.listHubItemFiles(id, { path, limit: 100 }, controller.signal);
        if (controller.signal.aborted) return;
        browseFiles = res.files ?? [];
      }
    } catch (err) {
      if (controller.signal.aborted) return;
      browseError = err instanceof Error ? err.message : String(err);
    } finally {
      browseLoading = false;
      if (!closed && !controller.signal.aborted) render();
    }
  }

  function render(): void {
    if (closed) return;
    popover.replaceChildren();

    const head = doc.createElement('div');
    head.className = 'resource-mount-popover__head';
    const title = doc.createElement('strong');
    title.textContent = t('resourceMount.title');
    const closeBtn = doc.createElement('button');
    closeBtn.type = 'button';
    closeBtn.className = 'resource-mount-popover__close';
    closeBtn.setAttribute('aria-label', t('common.close'));
    closeBtn.textContent = '×';
    closeBtn.addEventListener('click', dispose);
    head.append(title, closeBtn);
    popover.append(head);

    if (!browsingItem) {
      const tabs = doc.createElement('div');
      tabs.className = 'resource-mount-popover__tabs';
      tabs.setAttribute('role', 'tablist');
      const defs: Array<{ id: MountTab; label: string }> = [
        { id: 'drives', label: t('resourceMount.tabDrives') },
        { id: 'compute', label: t('resourceMount.tabCompute') },
        { id: 'workspaces', label: t('resourceMount.tabWorkspaces') },
      ];
      for (const def of defs) {
        const btn = doc.createElement('button');
        btn.type = 'button';
        btn.role = 'tab';
        btn.className = tab === def.id
          ? 'resource-mount-popover__tab is-active'
          : 'resource-mount-popover__tab';
        btn.setAttribute('aria-selected', tab === def.id ? 'true' : 'false');
        btn.dataset.mountTab = def.id;
        btn.textContent = def.label;
        btn.addEventListener('click', () => {
          tab = def.id;
          render();
        });
        tabs.append(btn);
      }
      popover.append(tabs);
    }

    const body = doc.createElement('div');
    body.className = 'resource-mount-popover__body';

    if (browsingItem) {
      const item = browsingItem;
      const navRow = doc.createElement('div');
      navRow.className = 'resource-mount-popover__subhead';
      navRow.append(
        createButton({
          label: t('resourceMount.backToDrives'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => {
            browsingItem = null;
            browseFiles = [];
            browseError = '';
            render();
          },
        }, doc),
      );
      const pathBadge = doc.createElement('code');
      pathBadge.className = 'resource-mount-popover__path';
      pathBadge.textContent = formatDriveToken(item, browsePath);
      navRow.append(pathBadge);
      body.append(navRow);

      if (browseLoading) {
        const spin = doc.createElement('div');
        spin.className = 'resource-mount-popover__loading';
        spin.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }));
        body.append(spin);
      } else if (browseError) {
        const errP = doc.createElement('p');
        errP.className = 'resource-mount-popover__empty';
        errP.textContent = browseError;
        body.append(errP);
      } else if (!browseFiles.length) {
        const emptyP = doc.createElement('p');
        emptyP.className = 'resource-mount-popover__empty';
        emptyP.textContent = t('devicesPage.gdrive.noFiles');
        body.append(emptyP);
      } else {
        for (const entry of browseFiles) {
          const row = doc.createElement('div');
          row.className = 'resource-mount-popover__row';
          const info = doc.createElement('div');
          info.className = 'resource-mount-popover__info';
          const nameEl = doc.createElement('span');
          nameEl.className = 'resource-mount-popover__name';
          const iconEl = doc.createElement('span');
          iconEl.setAttribute('aria-hidden', 'true');
          iconEl.innerHTML = iconHtml(entry.is_folder ? 'folder' : 'file', 14);
          nameEl.append(iconEl, ` ${entry.name}`);
          const subEl = doc.createElement('span');
          subEl.className = 'resource-mount-popover__sub';
          subEl.textContent = entry.path;
          info.append(nameEl, subEl);
          row.append(info);
          if (entry.is_folder) {
            row.append(createButton({
              label: t('devicesPage.gdrive.openFolder'),
              variant: 'ghost',
              size: 'sm',
              onClick: () => { void loadBrowse(item, entry.path); },
            }, doc));
          } else {
            const pickBtn = createButton({
              label: t('resourceMount.insertDrive'),
              variant: 'secondary',
              size: 'sm',
              onClick: () => insertAndClose(formatDriveToken(item, entry.path)),
            }, doc);
            pickBtn.dataset.mountInsert = formatDriveToken(item, entry.path);
            row.append(pickBtn);
          }
          body.append(row);
        }
      }
    } else {
      const hub = projectHubFromDevicesSnapshot(store.snapshot());
      if (tab === 'drives') {
        const drives = hub.items.filter(isDriveItem);
        if (!drives.length) {
          const empty = doc.createElement('p');
          empty.className = 'resource-mount-popover__empty';
          empty.textContent = t('resourceMount.emptyDrives');
          body.append(empty);
        } else {
          for (const item of drives) {
            const row = doc.createElement('div');
            row.className = 'resource-mount-popover__row';
            const info = doc.createElement('div');
            info.className = 'resource-mount-popover__info';
            const nameEl = doc.createElement('span');
            nameEl.className = 'resource-mount-popover__name';
            nameEl.textContent = item.name;
            const subEl = doc.createElement('span');
            subEl.className = 'resource-mount-popover__sub';
            subEl.textContent = formatDriveToken(item);
            info.append(nameEl, subEl);
            const actions = doc.createElement('div');
            actions.className = 'resource-mount-popover__row-actions';
            if (item.action?.kind === 'browse_drive' && client.listHubItemFiles) {
              const browseBtn = createButton({
                label: t('resourceMount.browseFiles'),
                variant: 'ghost',
                size: 'sm',
                onClick: () => { void loadBrowse(item, '/'); },
              }, doc);
              browseBtn.dataset.mountBrowse = customIdOf(item);
              actions.append(browseBtn);
            }
            const mountBtn = createButton({
              label: t('resourceMount.insertDrive'),
              variant: 'secondary',
              size: 'sm',
              onClick: () => insertAndClose(formatDriveToken(item)),
            }, doc);
            mountBtn.dataset.mountInsert = formatDriveToken(item);
            actions.append(mountBtn);
            row.append(info, actions);
            body.append(row);
          }
        }
      } else if (tab === 'compute') {
        const nodes = hub.items.filter(isComputeItem);
        if (!nodes.length) {
          const empty = doc.createElement('p');
          empty.className = 'resource-mount-popover__empty';
          empty.textContent = t('resourceMount.emptyCompute');
          body.append(empty);
        } else {
          for (const item of nodes) {
            const row = doc.createElement('div');
            row.className = 'resource-mount-popover__row';
            const info = doc.createElement('div');
            info.className = 'resource-mount-popover__info';
            const nameEl = doc.createElement('span');
            nameEl.className = 'resource-mount-popover__name';
            nameEl.textContent = item.name;
            const subEl = doc.createElement('span');
            subEl.className = 'resource-mount-popover__sub';
            subEl.textContent = [item.status, item.provider, item.summary].filter(Boolean).join(' · ');
            info.append(nameEl, subEl);
            const token = formatComputeToken(item);
            const useBtn = createButton({
              label: t('resourceMount.insertCompute'),
              variant: 'secondary',
              size: 'sm',
              onClick: () => insertAndClose(token),
            }, doc);
            useBtn.dataset.mountInsert = token;
            row.append(info, useBtn);
            body.append(row);
          }
        }
      } else {
        const workspaces = workspaceEntries(store);
        if (!workspaces.length) {
          const empty = doc.createElement('p');
          empty.className = 'resource-mount-popover__empty';
          empty.textContent = t('resourceMount.emptyWorkspaces');
          body.append(empty);
        } else {
          for (const ws of workspaces) {
            const row = doc.createElement('div');
            row.className = 'resource-mount-popover__row';
            const info = doc.createElement('div');
            info.className = 'resource-mount-popover__info';
            const nameEl = doc.createElement('span');
            nameEl.className = 'resource-mount-popover__name';
            nameEl.textContent = ws.name;
            const subEl = doc.createElement('span');
            subEl.className = 'resource-mount-popover__sub';
            subEl.textContent = [ws.uri, ws.location].filter(Boolean).join(' · ');
            info.append(nameEl, subEl);
            const useBtn = createButton({
              label: t('resourceMount.insertWorkspace'),
              variant: 'secondary',
              size: 'sm',
              onClick: () => insertAndClose(ws.uri),
            }, doc);
            useBtn.dataset.mountInsert = ws.uri;
            row.append(info, useBtn);
            body.append(row);
          }
        }
      }
    }

    popover.append(body);

    const footer = doc.createElement('div');
    footer.className = 'resource-mount-popover__footer';
    footer.append(createButton({
      label: t('resourceMount.openHub'),
      variant: 'ghost',
      size: 'sm',
      onClick: () => {
        dispose();
        if (ports.openHub) ports.openHub();
        else goToWorkspace('resources');
      },
    }, doc));
    popover.append(footer);
  }

  const anchorHost = trigger?.closest('.input-box, .composer-box, .input-actions') ?? doc.body;
  anchorHost.append(popover);
  trigger?.setAttribute('aria-expanded', 'true');

  const unsub = store.subscribe(() => {
    if (!browsingItem) render();
  });
  void store.refresh();

  const onDocClick = (ev: MouseEvent) => {
    const target = ev.target as Node | null;
    if (!target) return;
    if (popover.contains(target) || (trigger && trigger.contains(target))) return;
    dispose();
  };
  const onKeyDown = (ev: KeyboardEvent) => {
    if (ev.key === 'Escape') {
      ev.stopPropagation();
      dispose();
    }
  };
  setTimeout(() => {
    if (!closed) {
      doc.addEventListener('click', onDocClick);
      doc.addEventListener('keydown', onKeyDown);
    }
  }, 0);

  function dispose(): void {
    if (closed) return;
    closed = true;
    controller.abort();
    unsub();
    doc.removeEventListener('click', onDocClick);
    doc.removeEventListener('keydown', onKeyDown);
    popover.remove();
    trigger?.setAttribute('aria-expanded', 'false');
    if (activeClose === dispose) activeClose = null;
  }

  activeClose = dispose;
  render();
  return dispose;
}
