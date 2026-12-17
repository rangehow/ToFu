import { t } from '../../i18n';
import { createButton, createSpinner } from '../../ui';
import { el, usageMeter } from './dom';
import type { CloudDriveEntry, CloudDriveReadResult } from './hub-model';

function formatBytes(bytes: number): string {
  const gib = 1024 ** 3;
  const mib = 1024 ** 2;
  if (bytes >= 1024 * gib) return `${(bytes / (1024 * gib)).toFixed(2)} TiB`;
  if (bytes >= gib) return `${(bytes / gib).toFixed(1)} GiB`;
  if (bytes >= mib) return `${(bytes / mib).toFixed(1)} MiB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${bytes} B`;
}

export function appendDriveQuota(
  host: HTMLElement, label: string, used?: number | null, total?: number | null,
): void {
  if (typeof used !== 'number' || typeof total !== 'number' || total <= 0) return;
  const pct = Math.round(Math.min(1, Math.max(0, used / total)) * 100);
  host.append(usageMeter(label, `${formatBytes(used)} / ${formatBytes(total)} (${pct}%)`, pct));
}

export function driveSearch(
  placeholder: string, query: string, loading: boolean,
  onInput: (value: string) => void, search: () => Promise<void>,
): HTMLElement {
  const toolbar = el('div', 'rh-gdrive__toolbar');
  const input = el('input', 'rh-colab__input rh-gdrive__search');
  input.type = 'search';
  input.placeholder = placeholder;
  input.value = query;
  input.addEventListener('input', () => onInput(input.value));
  input.addEventListener('keydown', event => {
    if (event.key === 'Enter') {
      event.preventDefault();
      onInput(input.value);
      void search();
    }
  });
  toolbar.append(input, createButton({
    label: t('devicesPage.gdrive.searchBtn'), variant: 'secondary', size: 'sm',
    disabled: loading, onClick: () => { void search(); },
  }));
  return toolbar;
}

type DriveFile = Pick<CloudDriveEntry, 'name' | 'is_folder' | 'size_bytes'>;

export function driveList<T extends DriveFile>(
  files: readonly T[], loading: boolean, detail: (entry: T) => string | undefined,
  addActions: (entry: T, buttons: HTMLElement) => void,
): HTMLElement {
  if (loading) {
    const spin = el('div', 'devices-loading ui-row');
    const label = t('devicesPage.loading');
    spin.append(createSpinner({ size: 'sm', label }), el('span', '', label));
    return spin;
  }
  if (!files.length) return el('p', 'devices-muted', t('devicesPage.gdrive.noFiles'));
  const list = el('div', 'rh-gdrive__list');
  for (const file of files) {
    const row = el('div', 'rh-gdrive__row');
    const info = el('div', 'rh-gdrive__info');
    const size = typeof file.size_bytes === 'number' ? formatBytes(file.size_bytes) : '';
    const subtitle = file.is_folder ? t('devicesPage.gdrive.folderLabel')
      : [size, detail(file)].filter(Boolean).join(' · ');
    info.append(
      el('strong', 'rh-gdrive__name', `${file.is_folder ? '📁' : '📄'} ${file.name}`),
      el('span', 'devices-muted', subtitle),
    );
    const buttons = el('div', 'rh-colab__actions');
    addActions(file, buttons);
    row.append(info, buttons);
    list.append(row);
  }
  return list;
}

type Preview = Pick<CloudDriveReadResult, 'binary' | 'content' | 'size_bytes'> & { file: { name: string } };

export function drivePreview(preview: Preview, close: () => void): HTMLElement {
  const card = el('div', 'rh-gdrive__preview');
  const header = el('div', 'rh-gdrive__preview-head');
  header.append(
    el('strong', '', preview.file.name),
    createButton({ label: t('common.close'), variant: 'ghost', size: 'sm', onClick: close }),
  );
  card.append(header, preview.binary
    ? el('p', 'devices-muted', `${t('devicesPage.gdrive.binaryPreview')} (${formatBytes(preview.size_bytes)})`)
    : el('pre', 'rh-gdrive__preview-code', preview.content || ''));
  return card;
}
