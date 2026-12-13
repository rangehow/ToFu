/** Zero-Config Local Environment Resource Auto-Discovery Modal.
 *
 * Scans loopback inference ports (Ollama, LM Studio, vLLM), local AList/OpenList
 * gateways, Docker daemon, `~/.config/rclone/rclone.conf` remote names, and
 * local Nutstore / Baidu / OneDrive / Dropbox / Obsidian / Zotero folders via
 * `GET /api/v4/resources/hub/discover`, offering 1-click opt-in registration.
 */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner, toast } from '../../ui';
import type { DevicesClient } from '../../features/devices/client';
import { el } from '../../features/devices/dom';
import type {
  CustomResourceCreatePayload, HubDiscoveryCandidate,
} from '../../features/devices/hub-model';
import { categoryLabel } from './view';

export interface DiscoverModalPorts {
  client: DevicesClient;
  canManage: boolean;
  onRegister(payload: CustomResourceCreatePayload): Promise<void>;
  onOpenConnect(): void;
  onClose?(): void;
}

export function openDiscoverResourcesModal(ports: DiscoverModalPorts): () => void {
  const body = el('div', 'rh-modal');
  const dialog = createDialog({
    title: t('devicesPage.hub.discover.title'),
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-modal-shell');
  const controller = new AbortController();

  let loading = true;
  let error = '';
  let candidates: HubDiscoveryCandidate[] = [];
  const addingIds = new Set<string>();

  async function scan(): Promise<void> {
    if (!ports.client.discoverHubResources) {
      error = t('devicesPage.resources.unavailable');
      loading = false;
      render();
      return;
    }
    loading = true;
    error = '';
    render();
    try {
      const res = await ports.client.discoverHubResources(controller.signal);
      if (controller.signal.aborted) return;
      candidates = res.candidates ?? [];
    } catch (err) {
      if (controller.signal.aborted) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      loading = false;
      if (!controller.signal.aborted) render();
    }
  }

  function render(): void {
    body.replaceChildren();
    body.append(el('p', 'rh-modal__lead', t('devicesPage.hub.discover.lead')));
    if (error) {
      body.append(createAlert({ variant: 'error', title: error }).el);
    }
    if (loading) {
      const spin = el('div', 'devices-loading ui-row');
      spin.append(
        createSpinner({ size: 'sm', label: t('devicesPage.hub.discover.scanning') }),
        el('span', '', t('devicesPage.hub.discover.scanning')),
      );
      body.append(spin);
      return;
    }

    if (!candidates.length) {
      body.append(el('p', 'devices-muted', t('devicesPage.hub.discover.empty')));
    } else {
      const list = el('div', 'rh-discover-list');
      for (const cand of candidates) {
        const row = el('div', 'rh-discover-row');
        const info = el('div', 'rh-discover-row__info');
        const top = el('div', 'rh-discover-row__top');
        top.append(
          el('span', 'ui-badge', categoryLabel(cand.category)),
          el('strong', '', cand.name),
        );
        info.append(
          top,
          el('span', 'devices-muted', cand.detail),
        );
        if (cand.endpoint || cand.mount_path) {
          info.append(el('code', 'rh-card__path', cand.mount_path || cand.endpoint || ''));
        }
        const act = el('div', 'rh-discover-row__act');
        if (cand.already_registered) {
          act.append(el('span', 'rh-tier-tag rh-tier-tag--free', t('devicesPage.hub.discover.alreadyAdded')));
        } else if (ports.canManage) {
          const adding = addingIds.has(cand.id);
          act.append(createButton({
            label: adding ? t('devicesPage.hub.probing') : t('devicesPage.hub.discover.addOneClick'),
            variant: 'primary',
            size: 'sm',
            disabled: adding,
            onClick: async () => {
              addingIds.add(cand.id);
              render();
              try {
                await ports.onRegister({
                  category: cand.category,
                  subtype: cand.subtype,
                  name: cand.name,
                  provider: cand.provider,
                  endpoint: cand.endpoint,
                  mount_path: cand.mount_path,
                  access_mode: cand.access_mode,
                  tags: cand.tags,
                });
                cand.already_registered = true;
                toast(t('devicesPage.hub.createdToast', { name: cand.name }), { variant: 'success' });
              } catch (err) {
                error = err instanceof Error ? err.message : String(err);
              } finally {
                addingIds.delete(cand.id);
                if (!controller.signal.aborted) render();
              }
            },
          }));
        }
        row.append(info, act);
        list.append(row);
      }
      body.append(list);
    }

    const footer = el('div', 'rh-form__actions');
    footer.append(
      createButton({
        label: t('devicesPage.hub.discover.rescan'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => { void scan(); },
      }),
      createButton({
        label: `+ ${t('devicesPage.hub.connectTitle')}`,
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          dialog.close();
          ports.onOpenConnect();
        },
      }),
    );
    body.append(footer);
  }

  void scan();
  void dialog.open().then(() => {
    controller.abort();
    ports.onClose?.();
  });
  return () => {
    controller.abort();
    dialog.close();
  };
}
