/*
 * Settings → 数据库 tab shared types, mutable state holder, DOM/format/API
 * helpers, and lifecycle predicates.
 */

import { featureRegistry } from '../../feature-registry';
import { createButton } from '../../ui';

export interface FsInfo {
  type?: string | null;
  class?: string | null;
  persistence?: string | null;
  freeBytes?: number | null;
  probeLatencyMs?: number | null;
}

export interface EngineInfo {
  backend: string;
  deploymentMode?: string;
  ready: boolean;
  state: string;
  lastError?: string;
  dataRoot?: string;
  authorityPath?: string;
  dataBytes?: number | null;
  filesystem?: FsInfo;
  engines?: {
    sqlite?: { available?: boolean | null; version?: string; hasData?: boolean };
    tofudb?: { available?: boolean | null; binaryPath?: string; hasData?: boolean };
  };
}

export interface FastpathInfo {
  supported: boolean;
  mode: string;
  enabled: boolean;
  directory: string; // Saved next-launch configuration, never an active witness.
  kind: 'native' | 'sqlite' | 'unavailable';
  active: boolean | null;
  activeDirectory: string;
  restartRequired: boolean;
  locked: boolean;
  lockReason: string;
  authorityPath: string;
  shadowPath: string;
}

export interface SearchProjectionInfo {
  required: true;
  directory: string;
  configuredDirectory: string;
  defaultDirectory: string;
  pendingDirectory: string;
  restartRequired: boolean;
}

export type PathSettings =
  | { fastPath: { enabled: boolean; directory?: string } }
  | { searchProjection: { directory: string } };

export interface BackendWitness {
  available?: boolean | null;
  hasData?: boolean;
  dataBytes?: number;
  authorityPath?: string;
}

export interface JobInfo {
  id?: string;
  trigger?: string;
  state?: string;
  phase?: string;
  startedAt?: number;
  finishedAt?: number;
  error?: string;
  truncated?: boolean;
  resumeSupported?: boolean;
  cancelRequested?: boolean;
  writesPaused?: boolean;
  restartRequired?: boolean;
  progress?: {
    phase?: string;
    percent?: number;
    message?: string;
    domain?: string;
    rows?: number;
    total?: number;
    updatedAt?: number;
  };
}

export interface Preferences {
  backup: { enabled: boolean; directory: string };
  lastBackup?: {
    ok?: boolean; at?: number; bytes?: number; directory?: string; error?: string;
  } | null;
}

export interface DbStatus {
  engine: EngineInfo;
  fastpath: FastpathInfo;
  searchProjection: SearchProjectionInfo | null;
  backends: {
    current?: string;
    sqlite?: BackendWitness;
    tofudb?: BackendWitness;
  };
  preferences: Preferences;
  migration: { job?: JobInfo | null };
}

export interface PathCandidate {
  path: string;
  writable: boolean;
  storageClass: string;
  filesystemType?: string;
  persistence: string;
  freeBytes?: number | null;
  latencyMs?: number | null;
  volatile: boolean;
  isCurrent: boolean;
  recommended: boolean;
  limitations?: string[];
}

export interface PathsReport {
  probedAt?: number;
  candidates?: PathCandidate[];
  recommendedPath?: string;
}

export interface DatabasePanelApi {
  status(): Promise<DbStatus | null>;
  paths(refresh?: boolean): Promise<PathsReport | null>;
  pathsApply(payload: PathSettings): Promise<{ restartRequired?: boolean } | null>;
  preferences(payload: {
    backup?: { enabled?: boolean; directory?: string };
  }): Promise<{ preferences?: Preferences } | null>;
  backendSwitch(payload: { backend: string; migrate?: boolean }): Promise<{
    ok?: boolean; restartRequired?: boolean; migration?: string; notices?: string[];
  } | null>;
  migration(): Promise<{ job?: JobInfo | null } | null>;
  migrationCancel(): Promise<{ cancelled?: boolean; state?: string } | null>;
  backupNow(payload: { directory?: string }): Promise<unknown>;
}

export interface DatabaseWindow {
  Api?: {
    databasePanel?: DatabasePanelApi;
  };
  t?: (key: string, values?: Record<string, unknown>) => string;
  showConfirm?: (message: string, options?: { danger?: boolean }) => Promise<boolean>;
  showToast?: (message: string, type?: 'info' | 'error') => void;
  restartServer?: () => void;
  _populateDatabaseTab?: () => void;
  _destroyDatabaseTab?: () => void;
  _dbSelectEngine?: (backend: string) => void;
  _dbConfirmSwitch?: () => Promise<void>;
  _dbRefreshPaths?: () => Promise<void>;
  _dbFastPathChanged?: () => void;
  _dbFastPathCustomApply?: () => void;
  _dbBackupChanged?: () => void;
  _dbBackupCustomApply?: () => void;
  _dbBackupNow?: () => Promise<void>;
}

export interface DatabaseState {
  status: DbStatus | null;
  selectedBackend: string | null;
  pathsReport: PathsReport | null;
  // A checked picker is an editable draft until a directory is selected. A status
  // refresh must not restore the saved checkbox while the user is choosing it.
  fastPathDraft: boolean | null;
  backupDraft: boolean | null;
  projectionDraft: string | null;
  fastDirectoryDraft: string | null;
  backupDirectoryDraft: string | null;
  controlsInitialized: boolean;
  statusRefreshing: { promise: Promise<void>; version: number; lifecycle: number } | null;
  pathsSaving: boolean;
  pathsRefreshing: Promise<void> | null;
  statusRequestVersion: number;
  pathError: string;
  migrationPoll: number | null;
  migrationActive: boolean;
  migrationCancelPending: boolean;
  restartPromptedFor: string | null;
  mounted: boolean;
  lifecycleVersion: number;
  statusValid: boolean;
  statusLoading: boolean;
  confirmingFastPath: boolean;
}

export const dbState: DatabaseState = {
  status: null,
  selectedBackend: null,
  pathsReport: null,
  fastPathDraft: null,
  backupDraft: null,
  projectionDraft: null,
  fastDirectoryDraft: null,
  backupDirectoryDraft: null,
  controlsInitialized: false,
  statusRefreshing: null,
  pathsSaving: false,
  pathsRefreshing: null,
  statusRequestVersion: 0,
  pathError: '',
  migrationPoll: null,
  migrationActive: false,
  migrationCancelPending: false,
  restartPromptedFor: null,
  mounted: false,
  lifecycleVersion: 0,
  statusValid: false,
  statusLoading: false,
  confirmingFastPath: false,
};

export interface DatabaseCallbacks {
  refreshStatus: () => Promise<void>;
  promptRestart: () => Promise<void>;
  fastPathChanged: () => void;
  fastPathCustomApply: () => void;
  applySearchProjection: (directory: string) => Promise<void>;
}

export const dbCallbacks: DatabaseCallbacks = {
  refreshStatus: async () => {},
  promptRestart: async () => {},
  fastPathChanged: () => {},
  fastPathCustomApply: () => {},
  applySearchProjection: async () => {},
};

export function globals(): DatabaseWindow {
  return featureRegistry as unknown as DatabaseWindow;
}

export function t(key: string, values?: Record<string, unknown>): string {
  const translate = globals().t;
  return translate ? translate(key, values) : key;
}

export function toast(message: string, type: 'info' | 'error' = 'info'): void {
  globals().showToast?.(message, type);
}

export function el<T extends HTMLElement = HTMLElement>(id: string): T | null {
  return document.getElementById(id) as T | null;
}

export function fmtBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes)) return '—';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value >= 100 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

export function fmtTime(epochSeconds: number | null | undefined): string {
  if (!epochSeconds) return '—';
  try {
    return new Date(epochSeconds * 1000).toLocaleString();
  } catch {
    return '—';
  }
}

export function fsClassLabel(storageClass: string | null | undefined): string {
  switch (storageClass) {
    case 'local-block': return t('settings.dbFsLocal');
    case 'network-filesystem': return t('settings.dbFsNetwork');
    case 'memory-filesystem': return t('settings.dbFsMemory');
    case 'container-overlay': return t('settings.dbFsOverlay');
    case 'userspace-filesystem': return t('settings.dbFsNetwork');
    default: return t('settings.dbFsUnknown');
  }
}

export function engineName(backend: string | null): string {
  return backend === 'tofudb' ? 'TofuDB' : 'SQLite';
}

export function currentLifecycle(version: number): boolean {
  return dbState.mounted && version === dbState.lifecycleVersion;
}

export function canEditPaths(): boolean {
  return dbState.mounted && dbState.statusValid && !dbState.pathsSaving
    && !dbState.confirmingFastPath && !dbState.migrationActive;
}

export function api(): DatabasePanelApi | null {
  return globals().Api?.databasePanel ?? null;
}

export function searchProjection(): SearchProjectionInfo | null {
  return dbState.status?.engine.backend === 'tofudb' && dbState.status.searchProjection?.required
    ? dbState.status.searchProjection : null;
}

export function supportsFastPath(): boolean {
  return dbState.statusValid && !!dbState.status?.fastpath.supported
    && (dbState.status.engine.backend === 'sqlite' || dbState.status.engine.backend === 'tofudb');
}

export function supportsBackup(): boolean {
  return dbState.statusValid
    && (dbState.status?.engine.backend === 'sqlite' || dbState.status?.engine.backend === 'tofudb');
}

export function pathDetail(labelKey: string, value: string): HTMLElement {
  const row = document.createElement('div');
  row.className = 'db-index-detail';
  const name = document.createElement('span');
  name.className = 'settings-field-hint';
  name.dataset.i18n = labelKey;
  name.textContent = t(labelKey);
  const path = document.createElement('div');
  path.className = 'db-path-value';
  path.textContent = value || '—';
  path.title = value;
  row.append(name, path);
  if (value.startsWith('/') || /^[A-Za-z]:[\\/]/.test(value)) {
    const copy = createButton({ label: t('settings.dbCopyPath'), size: 'sm', onClick: () => {
      const clipboard = row.ownerDocument.defaultView?.navigator.clipboard;
      if (!clipboard?.writeText) { toast(t('settings.dbCopyFailed')); return; }
      const lifecycle = dbState.lifecycleVersion;
      const fail = () => { if (currentLifecycle(lifecycle)) toast(t('settings.dbCopyFailed')); };
      try {
        void clipboard.writeText(value).then(() => {
          if (currentLifecycle(lifecycle)) toast(t('settings.dbCopied'));
        }).catch(fail);
      } catch {
        fail();
      }
    }});
    copy.dataset.i18n = 'settings.dbCopyPath';
    row.append(copy);
  }
  return row;
}
