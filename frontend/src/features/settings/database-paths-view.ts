/*
 * Settings → 数据库 tab storage-location views: candidate cards,
 * fastpath/projection controls & renderers, and `renderPaths`.
 */

import { createButton, createChoice, createField } from '../../ui';
import {
  canEditPaths,
  dbCallbacks,
  dbState,
  el,
  fmtBytes,
  fmtTime,
  fsClassLabel,
  pathDetail,
  searchProjection,
  supportsBackup,
  supportsFastPath,
  t,
  type PathCandidate,
  type SearchProjectionInfo,
} from './database-state';

// Discovery starts only when an editor is opened or Scan is requested. A
// lifecycle-owned report is shared by the independent section drafts; selecting
// a candidate never writes configuration. Apply is the persistence boundary.

function candidateMeta(candidate: PathCandidate): string {
  const free = fmtBytes(candidate.freeBytes);
  const latency = candidate.latencyMs !== null && candidate.latencyMs !== undefined
    ? `${candidate.latencyMs.toFixed(1)} ms` : '—';
  const parts = [fsClassLabel(candidate.storageClass), latency, free];
  if (candidate.volatile) parts.push(t('settings.dbVolatileTag'));
  if (candidate.isCurrent) parts.push(t('settings.dbStateCurrent'));
  return parts.join(' · ');
}

export function renderCandidateCards(
  container: HTMLElement,
  { selectedPath, rebuildable = false, persistentLocal = false, onPick }: {
    selectedPath: string;
    rebuildable?: boolean;
    persistentLocal?: boolean;
    onPick: (path: string) => void;
  },
): void {
  container.replaceChildren();
  if (!dbState.pathsReport) return;
  const candidates = (dbState.pathsReport?.candidates || []).filter(
    (candidate) => candidate.writable && !candidate.isCurrent
      && (!persistentLocal || (candidate.storageClass === 'local-block'
        && candidate.persistence === 'persistent'))
      && (rebuildable || (!candidate.volatile
        && candidate.storageClass !== 'memory-filesystem'
        && candidate.persistence !== 'volatile'
        && candidate.persistence !== 'ephemeral')));
  if (candidates.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'db-candidates-empty';
    empty.textContent = t('settings.dbNoCandidates');
    container.appendChild(empty);
    return;
  }
  for (const candidate of candidates) {
    const selected = candidate.path === selectedPath;
    const card = createButton({
      label: '', disabled: !canEditPaths(),
      onClick: () => { if (canEditPaths()) onPick(candidate.path); },
    });
    card.classList.add('db-candidate');
    card.classList.toggle('db-candidate--selected', selected);
    card.setAttribute('aria-pressed', String(selected));
    const main = document.createElement('span');
    main.className = 'db-candidate-main';
    const pathEl = document.createElement('span');
    pathEl.className = 'db-candidate-path';
    pathEl.textContent = candidate.path;
    pathEl.title = candidate.path;
    const metaEl = document.createElement('span');
    metaEl.className = 'db-candidate-meta';
    metaEl.textContent = candidateMeta(candidate);
    main.append(pathEl, metaEl);
    card.appendChild(main);
    if (candidate.recommended) {
      const badge = document.createElement('span');
      badge.className = 'db-candidate-badge';
      badge.textContent = t('settings.dbRecommended');
      card.appendChild(badge);
    }
    container.appendChild(card);
  }
}

export function initializeFastPathControls(): void {
  const switchHost = el('dbFastPathSwitch');
  if (switchHost && !switchHost.childElementCount) {
    const toggle = createChoice({
      type: 'switch', label: '', disabled: true,
      onChange: () => dbCallbacks.fastPathChanged(),
    });
    toggle.input.id = 'dbFastPathToggle';
    toggle.input.setAttribute('aria-label', t('settings.dbFastPath'));
    toggle.input.dataset.i18nAriaLabel = 'settings.dbFastPath';
    switchHost.append(toggle.el);
  }
  const host = el('dbFastPathControls');
  if (!host || host.childElementCount) return;
  const field = createField({ label: t('settings.dbFastPathDirectory'), controlId: 'dbFastPathCustom' });
  field.el.querySelector('label')?.setAttribute('data-i18n', 'settings.dbFastPathDirectory');
  (field.control as HTMLInputElement).disabled = true;
  const apply = createButton({
    label: t('settings.dbApply'), size: 'sm', disabled: true,
    onClick: () => dbCallbacks.fastPathCustomApply(),
  });
  apply.id = 'dbFastPathApply';
  apply.dataset.i18n = 'settings.dbApply';
  host.append(field.el, apply);
}

export function initializeProjectionControls(): void {
  const host = el('dbSearchProjectionControls');
  if (!host || host.childElementCount) return;
  const field = createField({
    label: t('settings.dbIndexBase'), controlId: 'dbSearchProjectionCustom',
    hint: t('settings.dbIndexPickHint'),
  });
  const input = field.control as HTMLInputElement;
  input.placeholder = t('settings.dbIndexBasePlaceholder');
  input.dataset.i18nPlaceholder = 'settings.dbIndexBasePlaceholder';
  field.el.querySelector('label')?.setAttribute('data-i18n', 'settings.dbIndexBase');
  field.el.querySelector('.ui-field__hint')?.setAttribute('data-i18n', 'settings.dbIndexPickHint');
  const apply = createButton({
    label: t('settings.dbApply'), size: 'sm',
    onClick: () => {
      const directory = input.value.trim();
      void dbCallbacks.applySearchProjection(directory);
    },
  });
  apply.id = 'dbSearchProjectionApply';
  apply.dataset.i18n = 'settings.dbApply';
  host.append(field.el, apply);
}

export function renderProjection(projection: SearchProjectionInfo | null): void {
  const header = el('dbSearchProjection');
  if (header) header.hidden = !projection;

  initializeProjectionControls();
  const input = el<HTMLInputElement>('dbSearchProjectionCustom');
  if (input) {
    input.disabled = !projection || !canEditPaths();
    input.value = dbState.projectionDraft ?? projection?.configuredDirectory ?? '';
  }
  const summary = el('dbSearchProjectionSummary');
  if (summary) {
    summary.textContent = projection
      ? t(projection.directory ? 'settings.dbIndexPlaced' : 'settings.dbFastPathUnknown')
        + (projection.restartRequired ? ' · ' + t('settings.dbRestartPending') : '')
      : '';
    summary.title = projection?.directory || '';
  }
  const apply = el<HTMLButtonElement>('dbSearchProjectionApply');
  if (apply) apply.disabled = !projection || !canEditPaths();
  const candidates = el('dbSearchProjectionCandidates');
  if (candidates && projection) renderCandidateCards(candidates, {
    selectedPath: dbState.projectionDraft ?? projection.configuredDirectory, rebuildable: true,
    onPick: path => { dbState.projectionDraft = path; renderPaths(); },
  });
  const detail = el('dbSearchProjectionStatus');
  if (detail) {
    detail.replaceChildren();
    if (projection) {
      detail.append(
        pathDetail('settings.dbIndexActive', projection.directory),
        pathDetail('settings.dbIndexBase', projection.configuredDirectory
          || t('settings.dbIndexAutomatic')),
        pathDetail('settings.dbIndexDefault', projection.defaultDirectory),
      );
      if (projection.restartRequired && projection.pendingDirectory !== projection.directory) {
        const pending = pathDetail('settings.dbIndexPending', projection.pendingDirectory);
        pending.classList.add('db-index-detail--pending');
        detail.appendChild(pending);
      }
    }
  }
  const actions = el('dbSearchProjectionActions');
  if (actions) {
    actions.replaceChildren();
    actions.hidden = !projection;
    if (projection) {
      const reset = createButton({
        label: t('settings.dbIndexReset'), size: 'sm',
        disabled: !canEditPaths() || !projection.configuredDirectory,
        onClick: () => { if (canEditPaths()) { dbState.projectionDraft = ''; renderPaths(); } },
      });
      reset.id = 'dbSearchProjectionReset';
      reset.dataset.i18n = 'settings.dbIndexReset';
      actions.appendChild(reset);
    }
  }
}

export function renderPaths(): void {
  if (!dbState.mounted) return;
  const ready = dbState.statusValid && !!dbState.status;

  const engineCard = el('dbEngineCard');
  if (engineCard) engineCard.hidden = false;
  const pathContent = el('dbPathContent');
  if (pathContent) pathContent.hidden = false;

  el('dbPathCard')?.setAttribute(
    'aria-busy',
    String(dbState.statusLoading || dbState.pathsSaving || dbState.confirmingFastPath),
  );
  const panel = el('settingsTab_database');
  const state = el('dbStatusMessage');
  if (state) {
    state.hidden = ready;
    state.textContent = t(dbState.statusLoading ? 'settings.dbStatusLoading' : 'settings.dbStatusUnavailable');
  }
  panel?.setAttribute('aria-busy', String(dbState.statusLoading || dbState.migrationActive));
  for (const id of ['dbEngineTofudb', 'dbEngineSqlite', 'dbSwitchBtn']) {
    const button = el<HTMLButtonElement>(id);
    if (button) button.disabled = !ready || dbState.pathsSaving || dbState.migrationActive;
  }
  if (!ready || !dbState.status) {
    const name = el('dbEngineName'); if (name) name.textContent = '—';
    panel?.querySelectorAll<HTMLInputElement | HTMLButtonElement>(
      'button:not(#dbMigrationCancel):not(#dbMigrationRestart), input',
    ).forEach(control => {
      control.disabled = true;
    });
    for (const id of ['dbFastPathToggle', 'dbBackupToggle']) {
      const input = el<HTMLInputElement>(id);
      if (input) input.checked = false;
    }
    for (const id of ['dbFastPathField', 'dbBackupField', 'dbSearchProjection', 'dbSwitchRow']) {
      const node = el(id);
      if (node) node.hidden = true;
    }
    for (const id of [
      'dbEngineMeta', 'dbPathCurrent', 'dbFastPathStatus', 'dbEngineState',
      'dbFastPathDetail', 'dbFastPathLockSummary', 'dbSearchProjectionSummary', 'dbBackupSummary',
    ]) {
      el(id)?.replaceChildren();
    }
    const retry = el<HTMLButtonElement>('dbPathRefresh');
    if (retry) retry.disabled = dbState.statusLoading;
    const error = el('dbPathError');
    if (error) { error.hidden = !dbState.pathError; error.textContent = dbState.pathError; }
    return;
  }
  const current = el('dbPathCurrent');
  if (current) {
    const fs = dbState.status.engine.filesystem || {};
    current.replaceChildren();
    for (const [key, value] of [
      ['settings.dbFsType', fsClassLabel(fs.class)],
      ['settings.dbFreeSpace', fmtBytes(fs.freeBytes)],
    ]) {
      const item = document.createElement('div');
      item.className = 'db-overview-item';
      const label = document.createElement('span');
      label.className = 'db-meta-label';
      label.dataset.i18n = key;
      label.textContent = t(key);
      const detail = document.createElement('span');
      detail.className = 'db-overview-value';
      detail.textContent = value;
      item.append(label, detail);
      current.append(item);
    }
  }

  const projection = searchProjection();
  const fastpath = dbState.status.fastpath;

  for (const id of ['dbFastPathCancel', 'dbBackupCancel', 'dbSearchProjectionCancel', 'dbPathScan']) {
    const control = el<HTMLButtonElement>(id);
    if (control) control.disabled = !canEditPaths() || (id === 'dbPathScan' && !!dbState.pathsRefreshing);
  }
  const fastSupported = supportsFastPath();
  const fastEnabled = fastSupported && (dbState.fastPathDraft ?? fastpath.enabled);
  const fastLocked = !!fastpath.locked;
  const showPicker = fastEnabled && !fastLocked;
  renderProjection(projection);
  const fastRow = el('dbFastPathRow');
  const fastToggle = el<HTMLInputElement>('dbFastPathToggle');
  const fastField = el('dbFastPathField');
  const fastHint = el('dbFastPathHint');
  if (fastRow) {
    fastRow.hidden = false;
    const desc = fastRow.querySelector('.settings-toggle-desc');
    if (desc instanceof HTMLElement) {
      desc.dataset.i18n = !fastSupported ? 'settings.dbPathUnsupported'
        : (dbState.status.engine.backend === 'tofudb' ? 'settings.dbFastPathNativeDesc' : 'settings.dbFastPathDesc');
      desc.textContent = t(desc.dataset.i18n);
    }
  }
  if (fastToggle) {
    fastToggle.checked = fastEnabled;
    fastToggle.disabled = !fastSupported || fastLocked || !canEditPaths();
    fastToggle.dataset.i18nAriaLabel = 'settings.dbFastPath';
    fastToggle.setAttribute('aria-label', t('settings.dbFastPath'));
  }
  if (fastField) fastField.hidden = !fastSupported || fastLocked;
  const fastCandidates = el('dbFastPathCandidates');
  if (fastCandidates) {
    fastCandidates.replaceChildren();
    if (showPicker) renderCandidateCards(fastCandidates, {
      selectedPath: dbState.fastDirectoryDraft ?? fastpath.directory,
      persistentLocal: dbState.status.engine.backend === 'tofudb',
      onPick: path => { dbState.fastDirectoryDraft = path; renderPaths(); },
    });
  }
  const fastInput = el<HTMLInputElement>('dbFastPathCustom');
  if (fastInput) {
    fastInput.value = dbState.fastDirectoryDraft ?? fastpath.directory;
    fastInput.disabled = !showPicker || !canEditPaths();
    fastInput.dataset.i18nPlaceholder = 'settings.dbCustomPathPlaceholder';
    fastInput.placeholder = t(fastInput.dataset.i18nPlaceholder);
    fastInput.dataset.i18nAriaLabel = 'settings.dbFastPath';
    fastInput.setAttribute('aria-label', t(fastInput.dataset.i18nAriaLabel));
  }
  const fastApply = el<HTMLButtonElement>('dbFastPathApply');
  if (fastApply) fastApply.disabled = !fastSupported || fastLocked || !canEditPaths();
  if (fastHint) fastHint.textContent = fastEnabled ? t('settings.dbFastPathPickHint') : '';
  const fastStatus = el('dbFastPathDetail');
  const fastSummary = el('dbFastPathStatus');
  if (fastSummary) fastSummary.textContent = fastpath.active === true
    ? t('settings.dbFastPathOn')
    : fastpath.active === false ? t('settings.dbFastPathOff') : t('settings.dbFastPathUnknown');
  if (fastSummary && fastpath.restartRequired) fastSummary.textContent += ' · ' + t('settings.dbRestartPending');
  if (fastSummary && fastLocked) fastSummary.textContent += ' · ' + t('settings.dbFastPathLocked');
  if (fastSummary) fastSummary.title = fastSummary.textContent || '';
  const lockSummary = el('dbFastPathLockSummary');
  if (lockSummary) {
    lockSummary.hidden = !fastLocked;
    lockSummary.textContent = fastLocked
      ? (fastpath.lockReason || t('settings.dbFastPathLockedDefault')) + ' ' + t('settings.dbFastPathOffline')
      : '';
  }
  if (fastStatus) {
    fastStatus.replaceChildren();
    fastStatus.append(
      pathDetail('settings.dbFastPathSaved', fastpath.enabled
        ? fastpath.directory || t('settings.dbIndexAutomatic') : t('settings.dbFastPathOff')),
      pathDetail('settings.dbFastPathActive', fastpath.active === true
        ? fastpath.activeDirectory || t('settings.dbFastPathUnknown')
        : t(fastpath.active === false ? 'settings.dbFastPathOff' : 'settings.dbFastPathUnknown')),
    );
    if (fastpath.authorityPath) fastStatus.append(pathDetail('settings.dbFastPathAuthority', fastpath.authorityPath));
    if (fastpath.shadowPath) fastStatus.append(pathDetail('settings.dbFastPathShadow', fastpath.shadowPath));
    if (fastpath.restartRequired) fastStatus.append(pathDetail('settings.dbFastPathPending', t('settings.dbRestartPending')));
    if (fastLocked) fastStatus.append(
      pathDetail('settings.dbFastPathLocked', fastpath.lockReason || t('settings.dbFastPathLockedDefault')),
      pathDetail('settings.dbFastPathOfflineTitle', t('settings.dbFastPathOffline')),
    );
  }

  const backup = dbState.status.preferences?.backup || { enabled: false, directory: '' };
  const backupSupported = supportsBackup();
  const backupEnabled = backupSupported && (dbState.backupDraft ?? backup.enabled);
  const backupToggle = el<HTMLInputElement>('dbBackupToggle');
  const backupField = el('dbBackupField');
  if (backupToggle) {
    backupToggle.checked = backupEnabled;
    backupToggle.disabled = !backupSupported || !canEditPaths();
    backupToggle.dataset.i18nAriaLabel = 'settings.dbDualBackup';
    backupToggle.setAttribute('aria-label', t('settings.dbDualBackup'));
  }
  const backupDesc = el('dbBackupDesc');
  if (backupDesc) {
    backupDesc.dataset.i18n = backupSupported ? 'settings.dbDualBackupDesc' : 'settings.dbPathUnsupported';
    backupDesc.textContent = t(backupDesc.dataset.i18n);
  }
  if (backupField) backupField.hidden = !backupSupported;
  const backupCandidates = el('dbBackupCandidates');
  if (backupCandidates) {
    backupCandidates.replaceChildren();
    if (backupEnabled) renderCandidateCards(backupCandidates, {
      selectedPath: dbState.backupDirectoryDraft ?? backup.directory,
      onPick: path => { dbState.backupDirectoryDraft = path; renderPaths(); },
    });
  }
  const backupInput = el<HTMLInputElement>('dbBackupCustom');
  if (backupInput) {
    backupInput.value = dbState.backupDirectoryDraft ?? backup.directory;
    backupInput.disabled = !backupEnabled || !canEditPaths();
    backupInput.dataset.i18nAriaLabel = 'settings.dbDualBackup';
    backupInput.setAttribute('aria-label', t('settings.dbDualBackup'));
  }
  const backupApply = el<HTMLButtonElement>('dbBackupApply');
  if (backupApply) backupApply.disabled = !backupSupported || !canEditPaths();
  const backupSummary = el('dbBackupSummary');
  if (backupSummary) backupSummary.textContent = backup.enabled ? backup.directory : t('settings.dbFastPathOff');
  if (backupSummary) backupSummary.title = backupSummary.textContent || '';
  const backupButton = el<HTMLButtonElement>('dbBackupNowBtn');
  if (backupButton) backupButton.disabled = !backupSupported || dbState.pathsSaving
    || dbState.migrationActive || !backup.enabled || !backup.directory;
  const refreshButton = el<HTMLButtonElement>('dbPathRefresh');
  if (refreshButton) refreshButton.disabled = dbState.pathsSaving || !!dbState.pathsRefreshing
    || dbState.migrationActive;
  el('dbPathCard')?.setAttribute('aria-busy', String(dbState.pathsSaving || dbState.confirmingFastPath));
  const error = el('dbPathError');
  if (error) {
    error.hidden = !dbState.pathError;
    error.textContent = dbState.pathError;
  }
  const backupMeta = el('dbBackupMeta');
  if (backupMeta) {
    const last = dbState.status.preferences?.lastBackup;
    backupMeta.textContent = last?.ok
      ? t('settings.dbBackupMetaLast', {
          time: fmtTime(last.at), size: fmtBytes(last.bytes) })
      : (last?.error
          ? t('settings.dbBackupFailed', { error: last.error })
          : t('settings.dbBackupNever'));
  }
}
