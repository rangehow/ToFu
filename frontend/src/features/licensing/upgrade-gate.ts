/** Artisanal lazy commercial export & upgrade gate for ToFu Studio.
 *
 * Strictly lazy-loaded by deliverable surfaces (Paper Studio PDF relayout,
 * Slides Morph Editor, Motion Video, etc.) with zero bytes added to first-paint
 * `main.ts` or `static/styles.css`.
 *
 * Design principle: never trap a user's work. Community users always retain
 * their free preview export AND can paste an offline Ed25519 license right
 * inside the sheet to unlock immediate clean export without leaving the canvas.
 */

import '../../styles/application/41-commercial-gate.css';

import { apiTransport, ApiError } from '../../api/transport';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import {
  createLicensingEndpoints,
  type CommercialFeatureId,
  type DeliverableKind,
  type ExportGateEvaluation,
  type LicensingStatusResponse,
} from '../../api/endpoint-registry/licensing';
import { _i18nLang, t } from '../../i18n';
import { createButton, toast } from '../../ui';

const WORKSTATION_ID_STORAGE_KEY = 'tofu.studio.workstation_id';

export interface StudioExportGatePorts {
  exportGate(payload: {
    kind: DeliverableKind;
    feature?: CommercialFeatureId;
    title?: string;
    pages?: number;
  }): Promise<ExportGateEvaluation>;
  activate(token: string): Promise<LicensingStatusResponse>;
  openEditionSettings?: () => void;
}

export interface StudioExportGateOptions {
  kind: DeliverableKind;
  feature?: CommercialFeatureId;
  title?: string;
  pages?: number;
  doc?: Document;
  ports?: StudioExportGatePorts;
  onProceed: (mode: 'clean' | 'preview', evaluation: ExportGateEvaluation | null) => void | Promise<void>;
}

function defaultPorts(): StudioExportGatePorts {
  const endpoints = createLicensingEndpoints(
    createEndpointPorts(apiTransport, () => document.documentElement.lang || _i18nLang || 'zh'),
  );
  return {
    exportGate: payload => endpoints.exportGate(payload),
    activate: token => endpoints.activate(token),
    openEditionSettings: () => {
      void window.TofuModules?.invokeFeature('jumpToSetting', ['edition'], () => undefined);
    },
  };
}

/** Stable, privacy-preserving local workstation identity for commercial seat enrollment. */
export function resolveBrowserWorkstationIdentity(): {
  device_id: string;
  label: string;
  platform: string;
} {
  let id = '';
  try {
    id = window.localStorage.getItem(WORKSTATION_ID_STORAGE_KEY) || '';
    if (!id) {
      const rand = typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
        ? crypto.randomUUID().replace(/-/g, '').slice(0, 16)
        : Math.random().toString(36).slice(2, 14);
      id = `ws_${rand}`;
      window.localStorage.setItem(WORKSTATION_ID_STORAGE_KEY, id);
    }
  } catch {
    id = `ws_${Date.now().toString(36)}`;
  }

  const ua = typeof navigator !== 'undefined' ? navigator.userAgent || '' : '';
  const platform = /Mac OS X|Macintosh/i.test(ua)
    ? 'macOS'
    : /Windows/i.test(ua)
      ? 'Windows'
      : /Linux/i.test(ua)
        ? 'Linux'
        : 'Web';
  const browser = /Edg\//i.test(ua)
    ? 'Edge'
    : /Chrome\//i.test(ua)
      ? 'Chrome'
      : /Safari\//i.test(ua)
        ? 'Safari'
        : /Firefox\//i.test(ua)
          ? 'Firefox'
          : 'Studio';
  return {
    device_id: id,
    label: `${platform} · ${browser}`,
    platform,
  };
}

function showExportGateDialog(
  initialEval: ExportGateEvaluation,
  options: StudioExportGateOptions,
  ports: StudioExportGatePorts,
): Promise<void> {
  const doc = options.doc || document;
  return new Promise<void>(resolve => {
    const backdrop = doc.createElement('div');
    backdrop.className = 'studio-gate-backdrop';

    const sheet = doc.createElement('div');
    sheet.className = 'studio-gate-sheet';
    sheet.setAttribute('role', 'dialog');
    sheet.setAttribute('aria-modal', 'true');
    sheet.setAttribute('aria-label', t('studioGate.title'));

    let closed = false;
    const cleanup = () => {
      if (closed) return;
      closed = true;
      doc.removeEventListener('keydown', onKeyDown);
      backdrop.remove();
      resolve();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') cleanup();
    };
    doc.addEventListener('keydown', onKeyDown);
    backdrop.addEventListener('click', event => {
      if (event.target === backdrop) cleanup();
    });

    // Header
    const head = doc.createElement('div');
    head.className = 'studio-gate-head';
    const headCopy = doc.createElement('div');
    const kickerRow = doc.createElement('div');
    kickerRow.className = 'studio-gate-kicker-row';
    const kicker = doc.createElement('span');
    kicker.className = 'studio-gate-kicker';
    kicker.textContent = t('studioGate.kicker');
    const receiptBadge = doc.createElement('span');
    receiptBadge.className = 'studio-gate-receipt';
    receiptBadge.textContent = `#${initialEval.receipt.receipt_sha256.slice(0, 10)}`;
    kickerRow.append(kicker, receiptBadge);

    const heading = doc.createElement('h3');
    heading.className = 'studio-gate-title';
    heading.textContent = t('studioGate.title');

    const subtitle = doc.createElement('p');
    subtitle.className = 'studio-gate-sub';
    subtitle.textContent = t('studioGate.subtitle');
    headCopy.append(kickerRow, heading, subtitle);

    const closeBtn = doc.createElement('button');
    closeBtn.type = 'button';
    closeBtn.className = 'studio-gate-close';
    closeBtn.textContent = '×';
    closeBtn.setAttribute('aria-label', t('common.close'));
    closeBtn.addEventListener('click', cleanup);
    head.append(headCopy, closeBtn);

    // Two sculpted columns: Free Community Preview vs Clean Studio Pro Export
    const columns = doc.createElement('div');
    columns.className = 'studio-gate-columns';

    // Left: Community Preview (honest, never blocks work)
    const previewCol = doc.createElement('section');
    previewCol.className = 'studio-gate-col';
    const previewTop = doc.createElement('div');
    const previewBadge = doc.createElement('span');
    previewBadge.className = 'studio-gate-col-badge';
    previewBadge.textContent = t('settings.editionTierCommunity');
    const previewTitle = doc.createElement('h4');
    previewTitle.className = 'studio-gate-col-title';
    previewTitle.textContent = t('studioGate.previewTitle');
    const previewDesc = doc.createElement('p');
    previewDesc.className = 'studio-gate-col-desc';
    previewDesc.textContent = initialEval.preview_limit || t('studioGate.previewDesc');
    const previewList = doc.createElement('ul');
    previewList.className = 'studio-gate-list';
    for (const key of ['studioGate.previewPoint1', 'studioGate.previewPoint2'] as const) {
      const li = doc.createElement('li');
      li.textContent = t(key);
      previewList.append(li);
    }
    previewTop.append(previewBadge, previewTitle, previewDesc, previewList);

    const previewActions = doc.createElement('div');
    previewActions.className = 'studio-gate-col-actions';
    const previewBtn = createButton({
      label: t('studioGate.continuePreview'),
      variant: 'secondary',
      onClick: () => {
        cleanup();
        void options.onProceed('preview', initialEval);
      },
    }, doc);
    previewBtn.dataset.studioGateAction = 'preview';
    previewActions.append(previewBtn);
    previewCol.append(previewTop, previewActions);

    // Right: Pro Studio Clean Export + inline unlock drawer toggle
    const proCol = doc.createElement('section');
    proCol.className = 'studio-gate-col studio-gate-col--pro';
    const proTop = doc.createElement('div');
    const proBadge = doc.createElement('span');
    proBadge.className = 'studio-gate-col-badge';
    proBadge.textContent = t('studioGate.proBadge');
    const proTitle = doc.createElement('h4');
    proTitle.className = 'studio-gate-col-title';
    proTitle.textContent = t('studioGate.proTitle');
    const proPrice = doc.createElement('p');
    proPrice.className = 'studio-gate-col-price';
    proPrice.textContent = t('studioGate.proPrice');
    const proList = doc.createElement('ul');
    proList.className = 'studio-gate-list';
    for (const key of ['studioGate.proPoint1', 'studioGate.proPoint2', 'studioGate.proPoint3'] as const) {
      const li = doc.createElement('li');
      li.textContent = t(key);
      proList.append(li);
    }
    proTop.append(proBadge, proTitle, proPrice, proList);

    // Inline Ed25519 activation vault
    const vault = doc.createElement('div');
    vault.className = 'studio-gate-vault';
    vault.hidden = true;
    const vaultLabel = doc.createElement('label');
    vaultLabel.className = 'studio-gate-vault-label';
    vaultLabel.textContent = t('studioGate.vaultLabel');
    const vaultInput = doc.createElement('textarea');
    vaultInput.className = 'studio-gate-vault-input';
    vaultInput.placeholder = 'tofu.license.v1.<payload>.<ed25519_sig>';
    const vaultRow = doc.createElement('div');
    vaultRow.className = 'studio-gate-vault-row';
    const vaultMsg = doc.createElement('span');
    vaultMsg.className = 'studio-gate-vault-msg';
    vaultMsg.setAttribute('role', 'status');
    const activateNowBtn = createButton({
      label: t('studioGate.unlockAndExport'),
      variant: 'primary',
      size: 'sm',
      onClick: async () => {
        const token = vaultInput.value.trim();
        if (!token) {
          vaultMsg.dataset.tone = 'error';
          vaultMsg.textContent = t('settings.editionTokenRequired');
          return;
        }
        activateNowBtn.disabled = true;
        vaultMsg.dataset.tone = '';
        vaultMsg.textContent = t('common.loading');
        try {
          await ports.activate(token);
          if (closed) return;
          const refreshed = await ports.exportGate({
            kind: options.kind,
            feature: options.feature,
            title: options.title,
            pages: options.pages,
          });
          if (closed) return;
          if (!refreshed.allowed) {
            vaultMsg.dataset.tone = 'error';
            vaultMsg.textContent = refreshed.reason || t('settings.editionActivateFailed');
            return;
          }
          vaultMsg.dataset.tone = 'ok';
          vaultMsg.textContent = t('studioGate.unlockedOk');
          cleanup();
          toast(
            t('studioGate.cleanExportToast', {
              receipt: refreshed.receipt.receipt_sha256.slice(0, 8),
            }),
            { variant: 'success' },
          );
          await options.onProceed('clean', refreshed);
        } catch (error: unknown) {
          vaultMsg.dataset.tone = 'error';
          vaultMsg.textContent = error instanceof ApiError
            ? error.message
            : error instanceof Error
              ? error.message
              : t('settings.editionActivateFailed');
        } finally {
          activateNowBtn.disabled = false;
        }
      },
    }, doc);
    activateNowBtn.dataset.studioGateAction = 'activate';
    vaultRow.append(vaultMsg, activateNowBtn);
    vault.append(vaultLabel, vaultInput, vaultRow);

    const proActions = doc.createElement('div');
    proActions.className = 'studio-gate-col-actions';
    const openVaultBtn = createButton({
      label: t('studioGate.haveKeyCta'),
      variant: 'primary',
      onClick: () => {
        vault.hidden = !vault.hidden;
        if (!vault.hidden) vaultInput.focus();
      },
    }, doc);
    openVaultBtn.dataset.studioGateAction = 'toggle-vault';
    proActions.append(openVaultBtn);
    proCol.append(proTop, proActions);

    columns.append(previewCol, proCol);

    // Footer with direct jump to Settings → Edition & Lab Quote
    const foot = doc.createElement('div');
    foot.className = 'studio-gate-foot';
    const offlineNote = doc.createElement('span');
    offlineNote.textContent = t('studioGate.offlineNote');
    const manageBtn = doc.createElement('button');
    manageBtn.type = 'button';
    manageBtn.className = 'studio-gate-link';
    manageBtn.textContent = t('studioGate.openEditionSettings');
    manageBtn.addEventListener('click', () => {
      cleanup();
      ports.openEditionSettings?.();
    });
    foot.append(offlineNote, manageBtn);

    sheet.append(head, columns, vault, foot);
    backdrop.append(sheet);
    doc.body.append(backdrop);
  });
}

/**
 * Evaluate the pure-Rust commercial export gate before delivering a Studio
 * artifact. Pro/Lab users export cleanly immediately with a provenance receipt;
 * Community users get a refined Preview vs Instant-Unlock sheet that never
 * traps their work.
 */
export async function runStudioExportGate(options: StudioExportGateOptions): Promise<void> {
  const ports = options.ports || defaultPorts();
  let evaluation: ExportGateEvaluation | null = null;
  try {
    evaluation = await ports.exportGate({
      kind: options.kind,
      feature: options.feature,
      title: options.title,
      pages: options.pages,
    });
  } catch {
    // Fail open for local preview delivery if running against an older backend
    await options.onProceed('preview', null);
    return;
  }

  if (evaluation.allowed) {
    toast(
      t('studioGate.cleanExportToast', {
        receipt: evaluation.receipt.receipt_sha256.slice(0, 8),
      }),
      { variant: 'success' },
    );
    await options.onProceed('clean', evaluation);
    return;
  }

  await showExportGateDialog(evaluation, options, ports);
}
