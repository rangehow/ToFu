/** Unified Native Cloud Drive & Mounted Storage File Browser Modal.
 *
 * Works across all connected domestic & global cloud drives (Baidu Netdisk,
 * Quark Drive, Aliyun Drive, 123Pan, Nutstore WebDAV, AList/OpenList,
 * S3/OSS/COS/R2/MinIO, OneDrive, Dropbox) as well as local mounted directories
 * and Obsidian/Zotero vaults—with live quota meter, breadcrumb navigation,
 * search, UTF-8 text preview, mkdir, quick text file save, and 1-click Chat handoff.
 */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, toast } from '../../ui';
import type { DevicesClient } from '../../features/devices/client';
import { appendDriveQuota, driveList, drivePreview, driveSearch } from '../../features/devices/drive-view';
import { el } from '../../features/devices/dom';
import type {
  CloudDriveEntry, CloudDriveReadResult, HubResourceItem,
} from '../../features/devices/hub-model';

export interface DriveBrowserPorts {
  client: DevicesClient;
  item: HubResourceItem;
  customId: string;
  onUseInChat(prompt: string): void;
  onProbe?(): void;
  onEdit?(): void;
  onClose?(): void;
}

function splitCrumbs(path: string): Array<{ label: string; path: string }> {
  const clean = path.trim().replace(/^\/+|\/+$/g, '');
  const crumbs: Array<{ label: string; path: string }> = [
    { label: t('devicesPage.hub.browser.root'), path: '/' },
  ];
  if (!clean) return crumbs;
  let acc = '';
  for (const seg of clean.split('/')) {
    if (!seg) continue;
    acc += `/${seg}`;
    crumbs.push({ label: seg, path: acc });
  }
  return crumbs;
}

export function openCloudDriveBrowser(ports: DriveBrowserPorts): () => void {
  const { client, item, customId } = ports;
  const body = el('div', 'rh-colab rh-drive-browser');
  const dialog = createDialog({
    title: item.name,
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-colab-dialog', 'rh-drive-dialog');
  const controller = new AbortController();

  let currentPath = '/';
  let searchQuery = '';
  let driverName = typeof item.meta?.cloud_driver === 'string' ? item.meta.cloud_driver : item.subtype;
  let writable = item.access_mode !== 'read_only';
  let files: CloudDriveEntry[] = [];
  let loading = false;
  let busy = false;
  let importingKnowledge = false;
  let error = '';

  const formatDriveUri = (filePath: string): string => {
    const clean = filePath.trim().replace(/^\/+/, '');
    return clean ? `@drive://${customId}/${clean}` : `@drive://${customId}/`;
  };

  async function runKnowledgeImport(payload: {
    path?: string;
    file_id?: string;
    mode?: 'auto' | 'file' | 'folder';
    name?: string;
  }): Promise<void> {
    if (!client.importHubItemToKnowledge || importingKnowledge) return;
    importingKnowledge = true;
    error = '';
    render();
    try {
      const res = await client.importHubItemToKnowledge(customId, payload);
      if (controller.signal.aborted) return;
      const total = res.imported_count + res.duplicate_count + res.error_count;
      if (total === 0) {
        toast(t('devicesPage.hub.browser.importedKnowledgeEmpty'), { variant: 'info' });
      } else {
        toast(t('devicesPage.hub.browser.importedKnowledgeToast', {
          imported: String(res.imported_count),
          duplicates: String(res.duplicate_count),
          errors: String(res.error_count),
        }), { variant: res.error_count > 0 && res.imported_count === 0 ? 'warning' : 'success' });
      }
    } catch (err) {
      if (controller.signal.aborted) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      importingKnowledge = false;
      if (!controller.signal.aborted) render();
    }
  }
  let preview: CloudDriveReadResult | null = null;
  let composerMode: 'none' | 'mkdir' | 'write' = 'none';
  let newFolderName = '';
  let newFileName = '';
  let newFileContent = '';

  const joinChildPath = (name: string): string => {
    const clean = name.trim().replace(/^\/+/, '');
    return currentPath === '/' ? `/${clean}` : `${currentPath.replace(/\/+$/, '')}/${clean}`;
  };

  async function loadFiles(): Promise<void> {
    if (!client.listHubItemFiles) {
      error = t('devicesPage.resources.unavailable');
      render();
      return;
    }
    loading = true;
    error = '';
    render();
    try {
      const res = await client.listHubItemFiles(
        customId,
        searchQuery.trim()
          ? { q: searchQuery.trim(), limit: 100 }
          : { path: currentPath, limit: 100 },
        controller.signal,
      );
      if (controller.signal.aborted) return;
      files = res.files ?? [];
      if (res.driver) driverName = res.driver;
      writable = res.writable;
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
    if (error) {
      body.append(createAlert({ variant: 'error', title: error }).el);
    }

    // Header status & storage quota meter
    const banner = el('div', 'rh-colab__connected-banner');
    const dot = el('span', 'rh-colab__dot');
    const copy = el('div', 'rh-colab__connected-copy');
    const acct = item.last_probe?.account_label;
    const subline = [
      item.provider || driverName,
      acct,
      writable ? t('devicesPage.hub.modeRw') : t('devicesPage.hub.modeRo'),
    ].filter(Boolean).join(' · ');
    copy.append(
      el('strong', '', subline),
      el('span', 'devices-muted', t('devicesPage.hub.inspector.agentNativeDrive', { name: item.name, id: customId })),
    );
    banner.append(dot, copy);
    body.append(banner);

    appendDriveQuota(body, t('devicesPage.drawer.diskCapacity'),
      item.last_probe?.storage_used_bytes, item.last_probe?.storage_total_bytes);

    const toolbar = driveSearch(
      t('devicesPage.hub.browser.searchPlaceholder'), searchQuery, loading,
      value => { searchQuery = value; }, loadFiles,
    );
    toolbar.append(
      createButton({
        label: t('devicesPage.colab.refresh'),
        variant: 'ghost',
        size: 'sm',
        disabled: loading,
        onClick: () => { void loadFiles(); },
      }),
    );
    if (client.importHubItemToKnowledge) {
      const syncBtn = createButton({
        label: importingKnowledge
          ? t('devicesPage.hub.browser.syncingKnowledge')
          : t('devicesPage.hub.browser.syncKnowledgeBtn'),
        variant: 'secondary',
        size: 'sm',
        disabled: loading || importingKnowledge,
        onClick: () => {
          void runKnowledgeImport({ path: currentPath, mode: 'folder' });
        },
      });
      syncBtn.dataset.driveAction = 'sync-knowledge';
      toolbar.append(syncBtn);
    }
    if (writable && client.writeHubItemFile) {
      toolbar.append(
        createButton({
          label: `+ ${t('devicesPage.hub.browser.newFolder')}`,
          variant: composerMode === 'mkdir' ? 'primary' : 'secondary',
          size: 'sm',
          onClick: () => {
            composerMode = composerMode === 'mkdir' ? 'none' : 'mkdir';
            render();
          },
        }),
        createButton({
          label: `+ ${t('devicesPage.hub.browser.newFile')}`,
          variant: composerMode === 'write' ? 'primary' : 'secondary',
          size: 'sm',
          onClick: () => {
            composerMode = composerMode === 'write' ? 'none' : 'write';
            render();
          },
        }),
      );
    }
    body.append(toolbar);

    // Inline mkdir or write composer
    if (composerMode === 'mkdir' && client.writeHubItemFile) {
      const box = el('div', 'rh-drive-composer');
      const input = document.createElement('input');
      input.type = 'text';
      input.className = 'rh-colab__input';
      input.placeholder = t('devicesPage.hub.browser.folderPrompt');
      input.value = newFolderName;
      input.addEventListener('input', () => { newFolderName = input.value; });
      const row = el('div', 'rh-colab__actions');
      row.append(
        createButton({
          label: t('devicesPage.hub.browser.createBtn'),
          variant: 'primary',
          size: 'sm',
          disabled: busy,
          onClick: async () => {
            const name = newFolderName.trim();
            if (!name) return;
            busy = true;
            error = '';
            render();
            try {
              const targetPath = joinChildPath(name);
              await client.writeHubItemFile!(customId, { action: 'mkdir', path: targetPath });
              toast(t('devicesPage.hub.browser.createdToast', { path: targetPath }), { variant: 'success' });
              newFolderName = '';
              composerMode = 'none';
              await loadFiles();
            } catch (err) {
              error = err instanceof Error ? err.message : String(err);
            } finally {
              busy = false;
              if (!controller.signal.aborted) render();
            }
          },
        }),
        createButton({
          label: t('common.cancel'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => { composerMode = 'none'; render(); },
        }),
      );
      box.append(input, row);
      body.append(box);
    } else if (composerMode === 'write' && client.writeHubItemFile) {
      const box = el('div', 'rh-drive-composer');
      const nameIn = document.createElement('input');
      nameIn.type = 'text';
      nameIn.className = 'rh-colab__input';
      nameIn.placeholder = t('devicesPage.hub.browser.fileNamePlaceholder');
      nameIn.value = newFileName;
      nameIn.addEventListener('input', () => { newFileName = nameIn.value; });
      const area = document.createElement('textarea');
      area.className = 'rh-colab__textarea';
      area.rows = 4;
      area.placeholder = t('devicesPage.hub.browser.fileContentPlaceholder');
      area.value = newFileContent;
      area.addEventListener('input', () => { newFileContent = area.value; });
      const row = el('div', 'rh-colab__actions');
      row.append(
        createButton({
          label: t('devicesPage.hub.browser.saveFileBtn'),
          variant: 'primary',
          size: 'sm',
          disabled: busy,
          onClick: async () => {
            const name = newFileName.trim();
            if (!name) return;
            busy = true;
            error = '';
            render();
            try {
              const targetPath = joinChildPath(name);
              await client.writeHubItemFile!(customId, {
                action: 'write',
                path: targetPath,
                content: newFileContent,
              });
              toast(t('devicesPage.hub.browser.savedToast', { path: targetPath }), { variant: 'success' });
              newFileName = '';
              newFileContent = '';
              composerMode = 'none';
              await loadFiles();
            } catch (err) {
              error = err instanceof Error ? err.message : String(err);
            } finally {
              busy = false;
              if (!controller.signal.aborted) render();
            }
          },
        }),
        createButton({
          label: t('common.cancel'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => { composerMode = 'none'; render(); },
        }),
      );
      box.append(nameIn, area, row);
      body.append(box);
    }

    // Breadcrumbs
    if (!searchQuery.trim()) {
      const crumbsEl = el('div', 'rh-gdrive__crumbs');
      splitCrumbs(currentPath).forEach((crumb, idx) => {
        crumbsEl.append(createButton({
          label: idx === 0 ? crumb.label : `› ${crumb.label}`,
          variant: 'ghost',
          size: 'sm',
          onClick: () => {
            currentPath = crumb.path;
            preview = null;
            void loadFiles();
          },
        }));
      });
      body.append(crumbsEl);
    }

    body.append(driveList(
      files, loading, entry => entry.modified_time?.slice(0, 16).replace('T', ' '),
      (entry, rowBtns) => {
        if (entry.is_folder) {
          rowBtns.append(createButton({
            label: t('devicesPage.gdrive.openFolder'),
            variant: 'secondary',
            size: 'sm',
            onClick: () => {
              searchQuery = '';
              currentPath = entry.path || joinChildPath(entry.name);
              preview = null;
              void loadFiles();
            },
          }));
        } else {
          if (client.readHubItemFile) {
            rowBtns.append(createButton({
              label: t('devicesPage.gdrive.previewFile'),
              variant: 'secondary',
              size: 'sm',
              disabled: busy,
              onClick: async () => {
                busy = true;
                error = '';
                render();
                try {
                  preview = await client.readHubItemFile!(customId, {
                    path: entry.path,
                    file_id: entry.id,
                    max_bytes: 32768,
                  });
                } catch (err) {
                  error = err instanceof Error ? err.message : String(err);
                } finally {
                  busy = false;
                  if (!controller.signal.aborted) render();
                }
              },
            }));
          }
          if (client.importHubItemToKnowledge) {
            const kbBtn = createButton({
              label: t('devicesPage.hub.browser.importFileKnowledgeBtn'),
              variant: 'secondary',
              size: 'sm',
              disabled: busy || importingKnowledge,
              onClick: () => {
                void runKnowledgeImport({
                  path: entry.path,
                  file_id: entry.id,
                  mode: 'file',
                  name: entry.name,
                });
              },
            });
            kbBtn.dataset.driveAction = 'import-file-knowledge';
            rowBtns.append(kbBtn);
          }
          rowBtns.append(createButton({
            label: t('devicesPage.hub.browser.useFileInChat'),
            variant: 'ghost',
            size: 'sm',
            onClick: () => {
              dialog.close();
              const uri = formatDriveUri(entry.path || joinChildPath(entry.name));
              ports.onUseInChat(`${uri} — ${t('devicesPage.hub.browser.fileChatPrompt', {
                name: item.name,
                id: customId,
                path: entry.path,
              })}`);
            },
          }));
        }
      },
    ));
    if (preview) {
      body.append(drivePreview(preview, () => { preview = null; render(); }));
    }

    // Footer actions
    const footer = el('div', 'rh-colab__actions');
    footer.append(createButton({
      label: t('devicesPage.resources.openInChat'),
      variant: 'primary',
      size: 'sm',
      onClick: () => {
        dialog.close();
        ports.onUseInChat(t('devicesPage.hub.browser.driveChatPrompt', {
          name: item.name,
          id: customId,
        }));
      },
    }));
    if (ports.onProbe) {
      footer.append(createButton({
        label: t('devicesPage.hub.actionProbe'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => { ports.onProbe?.(); },
      }));
    }
    if (ports.onEdit) {
      footer.append(createButton({
        label: t('devicesPage.hub.actionEdit'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          dialog.close();
          ports.onEdit?.();
        },
      }));
    }
    body.append(footer);
  }

  void loadFiles();
  void dialog.open().then(() => {
    controller.abort();
    ports.onClose?.();
  });
  return () => {
    controller.abort();
    dialog.close();
  };
}
