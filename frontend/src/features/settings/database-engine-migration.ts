/*
 * Settings → 数据库 tab engine card, backend switch, restart prompt, and
 * migration progress view, polling, abandon, and resume flows.
 */

import { apiFailureMessage } from '../../api/errors';
import { createChoice, createDialog } from '../../ui';
import {
  api,
  currentLifecycle,
  dbCallbacks,
  dbState,
  el,
  engineName,
  fmtBytes,
  fsClassLabel,
  globals,
  pathDetail,
  t,
  toast,
  type BackendWitness,
  type JobInfo,
} from './database-state';
import { renderPaths } from './database-paths-view';
import { reportPathError } from './database-paths-actions';

// ── Engine card ──────────────────────────────────────────────────────────

function switchNote(target: string): string {
  if (!dbState.status) return '';
  const current = dbState.status.engine.backend;
  if (target === 'sqlite' && current === 'tofudb' && dbState.status.backends?.tofudb?.hasData) {
    return t('settings.dbSwitchRetainNote');
  }
  if (target === 'tofudb' && current === 'sqlite') {
    if (dbState.status.backends?.tofudb?.hasData) return t('settings.dbSwitchReuseNote');
    if (dbState.status.backends?.sqlite?.hasData) return t('settings.dbSwitchMigrateHint');
  }
  return t('settings.dbSwitchGenericNote');
}

export function renderEngineCard(): void {
  if (!dbState.status) return;
  const engine = dbState.status.engine;
  const current = engine.backend;

  const name = el('dbEngineName'); if (name) name.textContent = engineName(current);
  const statePill = el('dbEngineState');
  if (statePill) {
    statePill.textContent = engine.ready
      ? t('settings.dbStateReady')
      : (engine.state || t('settings.dbStateDown'));
    statePill.classList.toggle('db-state-pill--ok', engine.ready);
    statePill.classList.toggle('db-state-pill--bad', !engine.ready);
  }
  const options: Array<[string, string, BackendWitness | undefined, string]> = [
    ['tofudb', 'dbEngineTofudb', dbState.status.backends?.tofudb, 'dbTofudbState'],
    ['sqlite', 'dbEngineSqlite', dbState.status.backends?.sqlite, 'dbSqliteState'],
  ];
  for (const [backend, cardId, witness, stateId] of options) {
    const card = el(cardId);
    if (card) {
      card.classList.toggle('db-engine-option--current', backend === current);
      card.classList.toggle('db-engine-option--selected',
        dbState.selectedBackend !== null && dbState.selectedBackend === backend);
      card.classList.toggle('db-engine-option--unavailable',
        witness?.available === false);
    }
    const stateEl = el(stateId);
    if (stateEl) {
      const parts: string[] = [];
      if (backend === current) parts.push(t('settings.dbStateCurrent'));
      if (witness?.available === false) parts.push(t('settings.dbNotInstalled'));
      else if (witness?.available !== true) parts.push(t('settings.dbAvailabilityUnknown'));
      else if (backend !== current || !engine.ready) parts.push(t('settings.dbVerifiedAvailable'));
      if (backend !== current && witness?.hasData) {
        parts.push(t('settings.dbHasData'));
      }
      stateEl.textContent = parts.join(' · ');
    }
  }
  const meta = el('dbEngineMeta');
  if (meta) {
    const fs = engine.filesystem || {};
    const rows = [
      [t('settings.dbFsType'), fsClassLabel(fs.class)],
      [t('settings.dbSize'), fmtBytes(engine.dataBytes)],
      [t('settings.dbFreeSpace'), fmtBytes(fs.freeBytes)],
    ];
    meta.innerHTML = '';
    for (const [label, value] of rows) {
      const item = document.createElement('div');
      item.className = 'db-meta-item';
      const labelEl = document.createElement('span');
      labelEl.className = 'db-meta-label';
      labelEl.textContent = label;
      const valueEl = document.createElement('span');
      valueEl.className = 'db-meta-value';
      valueEl.textContent = String(value);
      valueEl.title = String(value);
      item.append(labelEl, valueEl);
      meta.appendChild(item);
    }
    meta.append(
      pathDetail('settings.dbDataRoot', engine.dataRoot || '—'),
      pathDetail('settings.dbFastPathAuthority', engine.authorityPath || engine.dataRoot || '—'),
    );
  }
  const switchRow = el('dbSwitchRow');
  const switchBtn = el<HTMLButtonElement>('dbSwitchBtn');
  const switchHint = el('dbSwitchHint');
  const pending = dbState.selectedBackend !== null && dbState.selectedBackend !== current;
  if (switchRow) switchRow.hidden = !pending;
  if (pending && switchBtn) {
    switchBtn.textContent = t('settings.dbSwitchTo', { name: engineName(dbState.selectedBackend) });
  }
  if (pending && switchHint) {
    switchHint.textContent = switchNote(dbState.selectedBackend as string);
  }
}

export function selectEngine(backend: string): void {
  if (!dbState.statusValid || !dbState.status) return;
  dbState.selectedBackend = backend === dbState.status.engine.backend ? null : backend;
  renderEngineCard();
}

export async function promptRestart(): Promise<void> {
  const lifecycle = dbState.lifecycleVersion;
  const bridge = globals();
  const confirmed = bridge.showConfirm
    ? await bridge.showConfirm(t('settings.dbRestartBody'), {})
    : false;
  if (confirmed && currentLifecycle(lifecycle)) bridge.restartServer?.();
}

export async function confirmSwitch(): Promise<void> {
  const target = dbState.selectedBackend;
  const client = api();
  if (!target || !dbState.status || !dbState.statusValid || !client) return;
  const lifecycle = dbState.lifecycleVersion;
  const current = dbState.status.engine.backend;

  let migrate = false;
  // Migration is mandatory when SQLite holds data and no native authority
  // exists: a bare switch would persist tofudb and refuse boot on restart.
  const canMigrate = target === 'tofudb' && current === 'sqlite'
    && !!dbState.status.backends?.sqlite?.hasData && !dbState.status.backends?.tofudb?.hasData;
  {
    const body = document.createElement('div');
    const note = document.createElement('p');
    note.textContent = switchNote(target);
    body.appendChild(note);
    if (canMigrate) {
      migrate = true;
      const required = createChoice({
        label: t('settings.dbSwitchMigrate'), checked: true, disabled: true,
      });
      body.appendChild(required.el);
      const caution = document.createElement('p');
      caution.textContent = t('settings.dbSwitchMigrateCaution');
      body.appendChild(caution);
    }
    const dialog = createDialog({
      title: t('settings.dbSwitchTo', { name: engineName(target) }),
      body,
      actions: [
        { id: 'cancel', label: t('common.cancel'), variant: 'secondary' },
        { id: 'switch', label: t('settings.dbSwitchConfirm'), variant: 'primary' },
      ],
    });
    const choice = await dialog.open();
    if (choice !== 'switch' || !currentLifecycle(lifecycle)) return;
  }

  try {
    const result = await client.backendSwitch({ backend: target, migrate });
    if (!currentLifecycle(lifecycle)) return;
    if (result?.migration === 'running') {
      dbState.selectedBackend = null;
      renderEngineCard();
      showMigration(true);
      startMigrationPoll();
      return;
    }
    if (result?.restartRequired) {
      await promptRestart();
      await dbCallbacks.refreshStatus();
    }
  } catch (error) {
    toast(apiFailureMessage(error), 'error');
  }
}

// ── Migration ────────────────────────────────────────────────────────────

function showMigration(show: boolean): void {
  const box = el('dbMigration');
  if (box) box.hidden = !show;
}

function applyMigrationLock(): void {
  const panel = el('settingsTab_database');
  panel?.classList.toggle('db-migration-locked', dbState.migrationActive);
  panel?.setAttribute('aria-busy', String(dbState.migrationActive));
  renderPaths();
}

function migrationPhaseLabel(phase: string): string {
  switch (phase) {
    case 'pause': return t('settings.dbPhasePause');
    case 'snapshot': return t('settings.dbPhaseSnapshot');
    case 'init': return t('settings.dbPhaseInit');
    case 'import': return t('settings.dbPhaseImport');
    case 'verify': return t('settings.dbPhaseVerify');
    case 'switch': return t('settings.dbPhaseSwitch');
    default: return t('settings.dbPhasePrepare');
  }
}

export function renderMigration(job: JobInfo | null | undefined): void {
  const box = el('dbMigration');
  if (!box) return;
  if (!job) {
    if (dbState.migrationActive) { dbState.migrationActive = false; applyMigrationLock(); }
    showMigration(false);
    return;
  }
  const running = job.state === 'running' || job.state === 'cancelling';
  const done = job.state === 'done';
  const failed = job.state === 'failed';
  const cancelled = job.state === 'cancelled';
  const resumable = job.state === 'resumable';
  dbState.migrationActive = running || done || resumable || job.writesPaused === true;
  showMigration(true);

  const progress = job.progress || {};
  const rawPercent = typeof progress.percent === 'number' && Number.isFinite(progress.percent)
    ? progress.percent : undefined;
  const percent = rawPercent === undefined ? (done ? 100 : undefined) : rawPercent;
  const fill = el<HTMLElement>('dbMigrationFill');
  if (fill) {
    fill.style.width = percent === undefined ? '0%' : `${Math.max(0, Math.min(100, percent))}%`;
    fill.classList.toggle('db-progress-fill--indeterminate', percent === undefined && running);
  }
  const label = el('dbMigrationLabel');
  if (label) {
    let text: string;
    if (failed) {
      text = t('settings.dbMigrationFailed', { error: job.error || '' });
    } else if (cancelled) {
      text = t('settings.dbMigrationCancelled');
    } else if (resumable) {
      const rows = typeof progress.rows === 'number' ? progress.rows : 0;
      const total = typeof progress.total === 'number' ? progress.total : 0;
      text = total
        ? t('settings.dbMigrationResumeAvailable', { rows, total })
        : t('settings.dbMigrationResumeAvailableNoRows');
      if (percent !== undefined) text += ` · ${Math.round(percent)}%`;
    } else if (done) {
      text = t('settings.dbMigrationDone');
    } else if (job.state === 'cancelling' || job.cancelRequested) {
      text = t('settings.dbMigrationCancelling');
    } else {
      text = progress.message || migrationPhaseLabel(progress.phase || job.phase || 'prepare');
      if (percent !== undefined) text += ` · ${Math.round(percent)}%`;
    }
    label.textContent = text;
  }
  const paused = el('dbMigrationPaused');
  if (paused) {
    paused.hidden = !(job.writesPaused === true || done);
    paused.textContent = t('settings.dbMigrationWritesPaused');
  }

  const resume = el<HTMLButtonElement>('dbMigrationResume');
  if (resume) { resume.hidden = !resumable; resume.disabled = !resumable; }
  const restart = el<HTMLButtonElement>('dbMigrationRestart');
  if (restart) { restart.hidden = !done; restart.disabled = !done; }
  const cancel = el<HTMLButtonElement>('dbMigrationCancel');
  if (cancel) {
    cancel.hidden = failed || cancelled;
    cancel.disabled = dbState.migrationCancelPending || !(running || done || resumable);
  }
  applyMigrationLock();
}

export async function abandonMigration(): Promise<void> {
  const client = api();
  if (!client || dbState.migrationCancelPending) return;
  const confirm = globals().showConfirm;
  const confirmed = confirm
    ? await confirm(t('settings.dbMigrationAbandonConfirm'), { danger: true })
    : false;
  if (!confirmed) return;
  const lifecycle = dbState.lifecycleVersion;
  dbState.migrationCancelPending = true;
  renderMigration(dbState.status?.migration?.job ?? null);
  try {
    await client.migrationCancel();
    if (!currentLifecycle(lifecycle)) return;
    toast(t('settings.dbMigrationAbandoned'));
    await dbCallbacks.refreshStatus();
  } catch (error) {
    if (currentLifecycle(lifecycle)) toast(apiFailureMessage(error), 'error');
  } finally {
    if (currentLifecycle(lifecycle)) {
      dbState.migrationCancelPending = false;
      renderMigration(dbState.status?.migration?.job ?? null);
    }
  }
}

export async function resumeMigration(): Promise<void> {
  const client = api();
  if (!client) return;
  const bridge = globals();
  const confirmed = bridge.showConfirm
    ? await bridge.showConfirm(t('settings.dbMigrationResumeConfirm'), {})
    : false;
  if (!confirmed) return;
  const lifecycle = dbState.lifecycleVersion;
  try {
    const result = await client.backendSwitch({ backend: 'tofudb', migrate: true });
    if (!currentLifecycle(lifecycle)) return;
    if (result?.migration === 'running') {
      dbState.migrationActive = true;
      applyMigrationLock();
      showMigration(true);
      startMigrationPoll();
      await dbCallbacks.refreshStatus();
      return;
    }
    if (result?.restartRequired) {
      await promptRestart();
      await dbCallbacks.refreshStatus();
    }
  } catch (error) {
    if (currentLifecycle(lifecycle)) toast(apiFailureMessage(error), 'error');
  }
}

export function startMigrationPoll(): void {
  if (dbState.migrationPoll !== null) return;

  const lifecycle = dbState.lifecycleVersion;
  dbState.migrationPoll = window.setInterval(() => {
    void (async () => {
      const client = api();
      if (!client) return;
      let state: { job?: JobInfo | null } | null;
      try { state = await client.migration(); }
      catch (error) {
        if (currentLifecycle(lifecycle)) reportPathError(error);
        return;
      }
      if (!currentLifecycle(lifecycle)) return;
      const job = state?.job ?? null;
      if (dbState.status) dbState.status.migration = { job };
      renderMigration(job);
      const active = job?.state === 'running' || job?.state === 'cancelling';
      if (!active) {
        stopMigrationPoll();
        if (job?.state === 'done' && job.id !== dbState.restartPromptedFor) {
          dbState.restartPromptedFor = job.id || null;
          toast(t('settings.dbMigrationDone'));
          await promptRestart();
        }
        await dbCallbacks.refreshStatus();
      }
    })();
  }, 1000);
}

export function stopMigrationPoll(): void {
  if (dbState.migrationPoll !== null) {
    window.clearInterval(dbState.migrationPoll);
    dbState.migrationPoll = null;
  }
}
