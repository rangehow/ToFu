/*
 * Settings → 数据库 tab storage-location mutations: error reporting, path
 * scanning, serialized path saves, fastpath, search projection, and backup actions.
 */

import { apiFailureMessage } from '../../api/errors';
import {
  api,
  canEditPaths,
  currentLifecycle,
  dbCallbacks,
  dbState,
  el,
  globals,
  searchProjection,
  supportsBackup,
  supportsFastPath,
  t,
  toast,
} from './database-state';
import { renderPaths } from './database-paths-view';

export function reportPathError(error: unknown, saved = false): void {
  const detail = apiFailureMessage(error);
  dbState.pathError = t(saved ? 'settings.dbPathSavedRefreshFailed' : 'settings.dbPathFailed', {
    error: detail,
  });
  toast(dbState.pathError, 'error');
  renderPaths();
}

export async function refreshPaths(refresh: boolean): Promise<void> {
  const client = api();
  if (!client || !dbState.mounted || dbState.pathsSaving) return;
  const lifecycle = dbState.lifecycleVersion;
  if (dbState.pathsRefreshing) return dbState.pathsRefreshing;
  dbState.pathsRefreshing = (async () => {
    // Publish the single-flight guard before invoking even a synchronous stub.
    await Promise.resolve();
    try {
      const report = await client.paths(refresh);
      if (!currentLifecycle(lifecycle)) return;
      if (!report) throw new Error(t('settings.dbStatusUnavailable'));
      dbState.pathsReport = report;
    } catch (error) {
      if (currentLifecycle(lifecycle)) reportPathError(error);
    } finally {
      if (currentLifecycle(lifecycle)) {
        dbState.pathsRefreshing = null;
        renderPaths();
      }
    }
  })();
  renderPaths();
  return dbState.pathsRefreshing;
}

export async function savePathSettings(
  draft: 'fastpath' | 'backup' | 'projection',
  save: () => Promise<boolean>,
): Promise<void> {
  if (!canEditPaths()) return;
  const lifecycle = dbState.lifecycleVersion;
  dbState.pathsSaving = true;
  dbState.pathError = '';
  // An earlier status read must not overwrite the acknowledged mutation.
  ++dbState.statusRequestVersion;
  renderPaths();
  let saved = false;
  try {
    const restartRequired = await save();
    if (!currentLifecycle(lifecycle)) return;
    saved = true;
    if (draft === 'fastpath') { dbState.fastPathDraft = null; dbState.fastDirectoryDraft = null; }
    else if (draft === 'backup') { dbState.backupDraft = null; dbState.backupDirectoryDraft = null; }
    else dbState.projectionDraft = null;
    await dbCallbacks.refreshStatus();
    if (currentLifecycle(lifecycle) && restartRequired) await dbCallbacks.promptRestart();
  } catch (error) {
    // A failed refresh after a successful write is not a failed save. Keep the
    // active/pending paths server-owned and ask the user to refresh explicitly.
    if (currentLifecycle(lifecycle)) reportPathError(error, saved);
  } finally {
    if (!currentLifecycle(lifecycle)) return;
    dbState.pathsSaving = false;
    renderPaths();
  }
}

export function fastPathChanged(): void {
  const toggle = el<HTMLInputElement>('dbFastPathToggle');
  if (!toggle) return;
  if (!canEditPaths() || !supportsFastPath() || dbState.status?.fastpath.locked) { renderPaths(); return; }
  dbState.fastPathDraft = toggle.checked;
  dbState.pathError = '';
  renderPaths();
}

export function fastPathCustomApply(): void {
  if ((dbState.fastPathDraft ?? dbState.status?.fastpath.enabled) === false) {
    void applyFastPath(false, '');
    return;
  }
  if (!canEditPaths() || !supportsFastPath() || dbState.status?.fastpath.locked) return;
  const input = el<HTMLInputElement>('dbFastPathCustom');
  const directory = (input?.value || '').trim();
  if (!directory) {
    toast(t('settings.dbCustomPathRequired'));
    return;
  }
  void applyFastPath(true, directory);
}

export async function applySearchProjection(directory: string): Promise<void> {
  const client = api();
  if (!client || !searchProjection() || !canEditPaths()) return;
  await savePathSettings('projection', async () => {
    // Empty means the default, never an empty custom directory. The server
    // resolves and namespaces a base by database; the UI never guesses paths.
    const result = await client.pathsApply({ searchProjection: { directory } });
    if (!result) throw new Error(t('settings.dbStatusUnavailable'));
    return result?.restartRequired === true;
  });
}

export async function applyFastPath(enabled: boolean, directory: string): Promise<void> {
  const client = api();
  if (!client || !supportsFastPath() || !canEditPaths() || dbState.status?.fastpath.locked) return;
  const lifecycle = dbState.lifecycleVersion;
  if (enabled && dbState.status?.engine.backend === 'tofudb') {
    // Custom paths are also validated by the server's authoritative filesystem probe.
    const known = dbState.pathsReport?.candidates?.find(candidate => candidate.path === directory);
    if (known && (known.volatile || known.persistence !== 'persistent'
      || known.storageClass !== 'local-block' || !known.writable)) {
      reportPathError(new Error(t('settings.dbFastPathPersistentRequired')));
      return;
    }
    dbState.confirmingFastPath = true;
    renderPaths();
    let confirmed = false;
    try {
      confirmed = !!(await globals().showConfirm?.(t('settings.dbFastPathNativeConfirm'), { danger: true }));
    } catch (error) {
      if (currentLifecycle(lifecycle)) reportPathError(error);
    } finally {
      if (currentLifecycle(lifecycle)) { dbState.confirmingFastPath = false; renderPaths(); }
    }
    if (!currentLifecycle(lifecycle) || !confirmed || dbState.status?.fastpath.locked) return;
  }
  await savePathSettings('fastpath', async () => {
    const result = await client.pathsApply({ fastPath: { enabled, directory } });
    if (!result) throw new Error(t('settings.dbStatusUnavailable'));
    return result?.restartRequired === true;
  });
}

export function backupChanged(): void {
  const toggle = el<HTMLInputElement>('dbBackupToggle');
  if (!toggle) return;
  if (!canEditPaths() || !supportsBackup()) { renderPaths(); return; }
  dbState.backupDraft = toggle.checked;
  dbState.pathError = '';
  renderPaths();
}

export function backupCustomApply(): void {
  if ((dbState.backupDraft ?? dbState.status?.preferences.backup.enabled) === false) {
    void saveBackupPreference(false, undefined);
    return;
  }
  if (!canEditPaths() || !supportsBackup()) return;
  const input = el<HTMLInputElement>('dbBackupCustom');
  const directory = (input?.value || '').trim();
  if (!directory) {
    toast(t('settings.dbCustomPathRequired'));
    return;
  }
  void saveBackupPreference(true, directory);
}

export async function saveBackupPreference(
  enabled: boolean,
  directory: string | undefined,
): Promise<void> {
  const client = api();
  if (!client || !supportsBackup() || dbState.pathsSaving) return;
  await savePathSettings('backup', async () => {
    const result = await client.preferences({
      backup: { enabled, ...(directory !== undefined ? { directory } : {}) },
    });
    // The subsequent fenced status read owns all preference updates.
    if (!result) throw new Error(t('settings.dbStatusUnavailable'));
    return false;
  });
}

export async function backupNow(): Promise<void> {
  const client = api();
  const backup = dbState.status?.preferences?.backup;
  if (!client || !supportsBackup() || !backup?.enabled || !backup.directory || dbState.pathsSaving) return;
  const lifecycle = dbState.lifecycleVersion;
  await savePathSettings('backup', async () => {
    await client.backupNow({});
    if (currentLifecycle(lifecycle)) toast(t('settings.dbBackupDone'));
    return false;
  });
}
