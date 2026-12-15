/** Shared one-click public deliverable sharing (`network/public_page`).
 *
 * Publishes any report, slide deck, video, or artifact deliverable via
 * `POST /api/v4/resources/public-pages`, copies the resulting read-only link,
 * and opens a crisp dialog with live tunnel status, preview, and immediate
 * revocation (`DELETE /api/v4/resources/public-pages/{token}`).
 */
import { request as transportRequest, type RequestOptions } from '../api/transport';
import { t } from '../i18n';
import { createAlert, createButton, createDialog, toast } from '../ui';

export interface PublicDeliverablePublishPayload {
  artifact_id?: string;
  media_asset_id?: string;
  title?: string;
  content?: string;
  format?: string;
  kind?: string;
  filename?: string;
  mime?: string;
  summary?: string;
}

export interface PublicDeliverableShare {
  token: string;
  title: string;
  kind: string;
  format: string;
  artifact_id?: string | null;
  media_asset_id?: string | null;
  filename?: string | null;
  mime?: string | null;
  path: string;
  raw_path: string;
  public_url?: string | null;
  has_public_tunnel: boolean;
  created_at: number;
  network_kind: string;
}

export type PublicShareRequest = <T = unknown>(path: string, options?: RequestOptions) => Promise<T>;

export interface PublishPublicShareOptions {
  request?: PublicShareRequest;
  origin?: string;
  onOpenRemoteAccess?: () => void;
  doc?: Document;
}

export function resolveShareUrl(share: PublicDeliverableShare, origin: string): string {
  if (share.public_url && share.public_url.trim()) return share.public_url.trim();
  const base = origin.replace(/\/+$/, '');
  return `${base}${share.path.startsWith('/') ? share.path : `/${share.path}`}`;
}

async function copyText(text: string): Promise<boolean> {
  try {
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall back silently; the URL input remains selectable.
  }
  return false;
}

export async function publishDeliverablePublicPage(
  payload: PublicDeliverablePublishPayload,
  options: PublishPublicShareOptions = {},
): Promise<PublicDeliverableShare | null> {
  const req = options.request ?? transportRequest;
  const doc = options.doc ?? document;
  const origin = options.origin ?? (typeof window !== 'undefined' ? window.location.origin : '');

  toast(t('publicShare.publishing'), { variant: 'info' });
  let share: PublicDeliverableShare;
  try {
    const res = await req<{ share: PublicDeliverableShare }>('/api/v4/resources/public-pages', {
      method: 'POST',
      json: payload,
      onError: 'throw',
    });
    if (!res?.share?.token) {
      throw new Error(t('publicShare.failed'));
    }
    share = res.share;
  } catch (error) {
    const detail = error instanceof Error && error.message ? error.message : t('publicShare.failed');
    toast(detail, { variant: 'error' });
    return null;
  }

  const shareUrl = resolveShareUrl(share, origin);
  const copiedInitial = await copyText(shareUrl);
  if (copiedInitial) {
    toast(t('publicShare.copied'), { variant: 'success' });
  }

  const body = doc.createElement('div');
  body.className = 'ui-stack public-share-dialog';

  const statusAlert = createAlert({
    variant: share.has_public_tunnel ? 'success' : 'info',
    title: share.has_public_tunnel
      ? t('publicShare.tunnelLiveNote')
      : t('publicShare.localOnlyNote'),
  });
  body.append(statusAlert.el);

  const meta = doc.createElement('div');
  meta.className = 'public-share-dialog__meta';
  const titleEl = doc.createElement('strong');
  titleEl.textContent = share.title;
  const badge = doc.createElement('span');
  badge.className = 'public-share-dialog__badge';
  badge.textContent = `${share.kind} · ${share.network_kind}`;
  meta.append(titleEl, badge);
  body.append(meta);

  const urlRow = doc.createElement('div');
  urlRow.className = 'public-share-dialog__url-row';
  const urlInput = doc.createElement('input');
  urlInput.type = 'text';
  urlInput.readOnly = true;
  urlInput.value = shareUrl;
  urlInput.className = 'public-share-dialog__url-input';
  urlInput.setAttribute('aria-label', t('publicShare.dialogTitle'));
  urlInput.addEventListener('focus', () => urlInput.select());

  const copyBtn = createButton({
    label: t('publicShare.copyLink'),
    variant: 'primary',
    size: 'sm',
    onClick: async () => {
      const ok = await copyText(shareUrl);
      toast(ok ? t('publicShare.copied') : shareUrl, { variant: ok ? 'success' : 'info' });
    },
  }, doc);
  urlRow.append(urlInput, copyBtn);
  body.append(urlRow);

  const actionsBar = doc.createElement('div');
  actionsBar.className = 'public-share-dialog__actions';
  const openBtn = createButton({
    label: t('publicShare.openLink'),
    variant: 'secondary',
    size: 'sm',
    onClick: () => {
      if (typeof window !== 'undefined') {
        window.open(shareUrl, '_blank', 'noopener,noreferrer');
      }
    },
  }, doc);
  actionsBar.append(openBtn);

  if (!share.has_public_tunnel) {
    const tunnelBtn = createButton({
      label: t('publicShare.setupTunnelBtn'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => {
        dialog.close();
        if (options.onOpenRemoteAccess) {
          options.onOpenRemoteAccess();
          return;
        }
        const openRemote = (window as unknown as {
          TofuModules?: { resolveAction?: (name: string) => (() => void) | undefined };
        }).TofuModules?.resolveAction?.('openRemoteAccess');
        openRemote?.();
      },
    }, doc);
    actionsBar.append(tunnelBtn);
  }

  let revoking = false;
  const revokeBtn = createButton({
    label: t('publicShare.revoke'),
    variant: 'danger',
    size: 'sm',
    onClick: async () => {
      if (revoking) return;
      revoking = true;
      revokeBtn.disabled = true;
      try {
        await req(`/api/v4/resources/public-pages/${encodeURIComponent(share.token)}`, {
          method: 'DELETE',
          onError: 'throw',
        });
        toast(t('publicShare.revokedToast'), { variant: 'info' });
        dialog.close();
      } catch (err) {
        revoking = false;
        revokeBtn.disabled = false;
        toast(err instanceof Error ? err.message : t('publicShare.failed'), { variant: 'error' });
      }
    },
  }, doc);
  actionsBar.append(revokeBtn);
  body.append(actionsBar);

  const dialog = createDialog({
    title: t('publicShare.dialogTitle'),
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('public-share-modal');
  doc.body.append(dialog.el);
  void dialog.open().then(() => dialog.el.remove());

  return share;
}
