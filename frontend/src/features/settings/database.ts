/*
 * Settings → 数据库 tab owner.
 *
 * Renders the storage authority surface: engine status + backend switch
 * (persisted server-side, applied by the shared approval-gated restart
 * flow) and storage location controls (accelerated write front, dual-path
 * verified backup). All heavy work runs server-side as polled jobs; this
 * module orchestrates lifecycle, status refreshes, control wiring, and the
 * window bridge.
 */

import { createButton, createChoice, createField } from '../../ui';
import {
  api,
  canEditPaths,
  currentLifecycle,
  dbCallbacks,
  dbState,
  el,
  engineName,
  globals,
  t,
  type DbStatus,
} from './database-state';
import {
  abandonMigration,
  confirmSwitch,
  promptRestart,
  renderEngineCard,
  renderMigration,
  resumeMigration,
  selectEngine,
  startMigrationPoll,
  stopMigrationPoll,
} from './database-engine-migration';
import {
  initializeFastPathControls,
  initializeProjectionControls,
  renderPaths,
} from './database-paths-view';
import {
  applySearchProjection,
  backupChanged,
  backupCustomApply,
  backupNow,
  fastPathChanged,
  fastPathCustomApply,
  refreshPaths,
  reportPathError,
} from './database-paths-actions';

function cancelDraft(section: 'fastpath' | 'backup' | 'projection'): void {
  if (!canEditPaths()) return;
  if (section === 'fastpath') { dbState.fastPathDraft = null; dbState.fastDirectoryDraft = null; }
  if (section === 'backup') { dbState.backupDraft = null; dbState.backupDirectoryDraft = null; }
  if (section === 'projection') dbState.projectionDraft = null;
  renderPaths();
}

function initializePanelControls(): void {
  if (dbState.controlsInitialized) return;
  dbState.controlsInitialized = true;
  const button = (host: string, id: string, key: string, onClick: () => void) => {
    const control = createButton({ label: t(key), size: 'sm', onClick });
    control.id = id; control.dataset.i18n = key; el(host)?.append(control);
  };
  button('dbRefreshControls', 'dbPathRefresh', 'settings.dbRefreshStatus', () => { void reloadDatabase(false); });
  button('dbScanControls', 'dbPathScan', 'settings.dbScanPaths', () => { void refreshPaths(true); });
  button('dbSwitchControls', 'dbSwitchBtn', 'settings.dbSwitchConfirm', () => { void confirmSwitch(); });
  button('dbMigrationActions', 'dbMigrationResume', 'settings.dbMigrationResume',
    () => { void resumeMigration(); });
  button('dbMigrationActions', 'dbMigrationRestart', 'settings.dbMigrationRestart',
    () => { void promptRestart(); });
  button('dbMigrationActions', 'dbMigrationCancel', 'settings.dbMigrationAbandon',
    () => { void abandonMigration(); });
  for (const backend of ['tofudb', 'sqlite']) {
    const option = createButton({ label: engineName(backend), onClick: () => selectEngine(backend) });
    option.id = backend === 'tofudb' ? 'dbEngineTofudb' : 'dbEngineSqlite';
    option.classList.add('db-engine-option');
    const state = document.createElement('span');
    state.id = backend === 'tofudb' ? 'dbTofudbState' : 'dbSqliteState';
    option.append(state); el('dbEngineOptions')?.append(option);
  }
  const toggle = createChoice({ type: 'switch', label: '', disabled: true, onChange: backupChanged });
  toggle.input.id = 'dbBackupToggle'; el('dbBackupSwitch')?.append(toggle.el);
  const field = createField({ label: t('settings.dbDualBackup'), controlId: 'dbBackupCustom' });
  el('dbBackupControls')?.append(field.el);
  button('dbBackupControls', 'dbBackupApply', 'settings.dbApply', backupCustomApply);
  button('dbBackupNowControls', 'dbBackupNowBtn', 'settings.dbBackupNow', () => { void backupNow(); });
  for (const [section, prefix] of [['fastpath', 'dbFastPath'], ['backup', 'dbBackup'], ['projection', 'dbSearchProjection']] as const) {
    button(prefix + 'Controls', prefix + 'Cancel', 'common.cancel', () => cancelDraft(section));
    const input = el<HTMLInputElement>(prefix + 'Custom');
    input?.addEventListener('input', () => {
      if (!canEditPaths()) return;
      if (section === 'fastpath') dbState.fastDirectoryDraft = input.value;
      if (section === 'backup') dbState.backupDirectoryDraft = input.value;
      if (section === 'projection') dbState.projectionDraft = input.value;
    });
    el<HTMLDetailsElement>(prefix + 'Disclosure')?.addEventListener('toggle', () => {
      if (el<HTMLDetailsElement>(prefix + 'Disclosure')?.open && dbState.statusValid && !dbState.pathsReport) {
        void refreshPaths(false);
      }
      renderPaths();
    });
  }
}

// ── Lifecycle ────────────────────────────────────────────────────────────

function refreshStatus(): Promise<void> {
  if (
    dbState.statusRefreshing?.version === dbState.statusRequestVersion
    && dbState.statusRefreshing.lifecycle === dbState.lifecycleVersion
  ) {
    return dbState.statusRefreshing.promise;
  }
  const promise = readStatus();
  const flight = {
    promise,
    version: dbState.statusRequestVersion,
    lifecycle: dbState.lifecycleVersion,
  };
  dbState.statusRefreshing = flight;
  void promise.finally(() => {
    if (dbState.statusRefreshing === flight) dbState.statusRefreshing = null;
  }).catch(() => {});
  return promise;
}

async function readStatus(): Promise<void> {
  const client = api();
  if (!dbState.mounted) return;
  const lifecycle = dbState.lifecycleVersion;
  const version = ++dbState.statusRequestVersion;
  dbState.statusValid = false;
  dbState.statusLoading = true;
  renderPaths();
  let status: DbStatus | null;
  try {
    if (!client) throw new Error(t('settings.dbStatusUnavailable'));
    status = await client.status();
    if (!status) throw new Error(t('settings.dbStatusUnavailable'));
  } catch (error) {
    if (!currentLifecycle(lifecycle) || version !== dbState.statusRequestVersion) return;
    dbState.statusLoading = false;
    dbState.status = null;
    renderPaths();
    throw error;
  }
  if (!currentLifecycle(lifecycle) || version !== dbState.statusRequestVersion) return;
  dbState.statusLoading = false;
  dbState.statusValid = true;
  if (dbState.status?.engine.backend !== status.engine.backend) {
    dbState.fastPathDraft = null;
    dbState.backupDraft = null;
    dbState.projectionDraft = null;
    dbState.fastDirectoryDraft = null;
    dbState.backupDirectoryDraft = null;
    dbState.pathsReport = null;
  }
  dbState.status = status;
  renderEngineCard();
  renderMigration(status.migration?.job ?? null);
  renderPaths();
  const migrationState = status.migration?.job?.state;
  if (migrationState === 'running' || migrationState === 'cancelling') {
    startMigrationPoll();
  }
}

async function reloadDatabase(_refresh: boolean): Promise<void> {
  const lifecycle = dbState.lifecycleVersion;
  dbState.pathError = '';
  try {
    await refreshStatus();
    // Entry and status refresh never discover candidates; only explicit editors/scan do.
  } catch (error) {
    if (currentLifecycle(lifecycle)) reportPathError(error);
  }
}

function populateDatabaseTab(): void {
  dbState.mounted = true;
  initializeFastPathControls();
  initializeProjectionControls();
  initializePanelControls();
  void reloadDatabase(false);
}

function destroyDatabaseTab(): void {
  dbState.mounted = false;

  for (const id of ['dbEngineCard', 'dbPathContent']) {
    const node = el(id);
    if (node) node.hidden = true;
  }
  const message = el('dbStatusMessage');
  if (message) {
    message.hidden = false;
    message.textContent = t('settings.dbStatusLoading');
  }
  ++dbState.lifecycleVersion;
  ++dbState.statusRequestVersion;
  stopMigrationPoll();
  dbState.status = null;
  dbState.statusValid = false;
  dbState.statusLoading = false;
  dbState.selectedBackend = null;
  dbState.pathsReport = null;
  dbState.pathsRefreshing = null;
  dbState.pathsSaving = false;
  dbState.statusRefreshing = null;
  dbState.confirmingFastPath = false;
  dbState.migrationActive = false;
  dbState.migrationCancelPending = false;
  dbState.restartPromptedFor = null;
  el('settingsTab_database')?.classList.remove('db-migration-locked');
  dbState.fastPathDraft = null;
  dbState.backupDraft = null;
  dbState.projectionDraft = null;
  dbState.fastDirectoryDraft = null;
  dbState.backupDirectoryDraft = null;
  dbState.pathError = '';
}

dbCallbacks.refreshStatus = refreshStatus;
dbCallbacks.promptRestart = promptRestart;
dbCallbacks.fastPathChanged = fastPathChanged;
dbCallbacks.fastPathCustomApply = fastPathCustomApply;
dbCallbacks.applySearchProjection = applySearchProjection;

const bridge = globals();
bridge._populateDatabaseTab = populateDatabaseTab;
bridge._destroyDatabaseTab = destroyDatabaseTab;
bridge._dbSelectEngine = selectEngine;
bridge._dbConfirmSwitch = confirmSwitch;
bridge._dbRefreshPaths = () => reloadDatabase(false);
bridge._dbFastPathChanged = fastPathChanged;
bridge._dbFastPathCustomApply = fastPathCustomApply;
bridge._dbBackupChanged = backupChanged;
bridge._dbBackupCustomApply = backupCustomApply;
bridge._dbBackupNow = backupNow;
