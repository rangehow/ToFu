/** Restart health projection. Entry: projectRestartHealth; no I/O or timers.
 * Boot identity proves replacement; server phases, never elapsed time alone,
 * prove progress. The retained update bridge owns one observation for its
 * lifetime.
 */
export interface RestartBootPhase {
  index: number;
  key: string;
  label?: string;
}

/** Previous boot's measured shape, exposed by /api/health as `bootProfile`. */
export interface RestartBootProfilePhase {
  index: number;
  key?: string;
  duration_s: number;
}

export interface RestartBootProfile {
  phase_total?: number;
  boot_to_ready_s?: number;
  phases?: readonly RestartBootProfilePhase[];
}

export interface RestartBoot {
  status: string;
  phaseTotal?: number;
  currentPhase?: RestartBootPhase | null;
  failedPhase?: RestartBootPhase | null;
  error?: string | null;
  bootProfile?: RestartBootProfile | null;
}

export interface RestartManagerEvent {
  at?: number;
  stage?: string;
  label?: string;
  detail?: string;
}

export interface RestartManagerProgress {
  source?: string;
  requestedAt?: number;
  startedAt?: number;
  updatedAt?: number;
  settledAt?: number | null;
  elapsedSeconds?: number;
  outcome: string;
  stage: string;
  stageIndex?: number;
  stageTotal?: number;
  stageLabel?: string;
  detail?: string;
  message?: string;
  workerPid?: number | null;
  superseded?: boolean;
  recentEvents?: readonly RestartManagerEvent[];
}

export type RestartHealthVerdict =
  | { kind: 'unavailable' | 'old' }
  | { kind: 'ready'; info: Record<string, unknown> }
  | { kind: 'booting' | 'failed'; boot: RestartBoot };

const PHASE_FLOOR = 20;
const PHASE_CEILING = 96;
const MANAGER_STAGE_FLOOR = 12;
const MANAGER_STAGE_CEILING = 72;

const MANAGER_STAGE_ORDER: readonly string[] = Object.freeze([
  'quiescing',
  'building_server',
  'preparing_storage',
  'preparing_resident',
  'probing_storage',
  'building_frontend',
  'verifying',
  'stopping_worker',
  'starting_worker',
]);

/** Server labels are English; this build may predate a catalog entry. Never
 *  paint a raw i18n key while a human-readable label exists. */
const PHASE_FALLBACK_LABELS: Readonly<Record<string, string>> = Object.freeze({
  prepare: 'Preparing application resources…',
  quiescing: 'Waiting for active requests to drain…',
  building_server: 'Building server and execution engine…',
  preparing_storage: 'Preparing storage engine…',
  preparing_resident: 'Preparing resident services…',
  probing_storage: 'Validating new storage engine…',
  building_frontend: 'Building frontend assets…',
  verifying: 'Verifying runtime generation…',
  stopping_worker: 'Stopping previous server process…',
  starting_worker: 'Starting replacement server process…',
  shutdown: 'Shutting down the previous process…',
  bind: 'Binding the port, waiting for the server…',
  frontend_assets: 'Preparing frontend assets…',
  storage_boundary: 'Establishing the exclusive storage boundary…',
  storage_authority_sql: 'Starting the storage sidecar…',
  storage_sidecar: 'Starting the storage sidecar…',
  storage_recovery: 'Recovering storage state…',
  model_routing: 'Initializing model routing…',
  critical_imports: 'Validating critical imports…',
  background_workers: 'Starting background workers…',
  optional_services: 'Starting optional services…',
  readiness: 'Announcing readiness…',
  execution_service: 'Starting the execution service…',
  online: 'Back online',
});

function readBootProfile(value: unknown): RestartBootProfile | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  const profile = value as RestartBootProfile;
  if (profile.phases !== undefined && !Array.isArray(profile.phases)) return null;
  return profile;
}

export function projectRestartHealth(payload: unknown, previousBootId: string | null): RestartHealthVerdict {
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return { kind: 'unavailable' };
  const info = payload as Record<string, unknown>;
  if (!info.ok) return { kind: 'unavailable' };
  if (previousBootId && (typeof info.bootId !== 'string' || !info.bootId)) return { kind: 'unavailable' };
  if (previousBootId && info.bootId === previousBootId) return { kind: 'old' };
  const boot = info.boot as RestartBoot | undefined;
  const hasBoot = !!boot && typeof boot === 'object' && !Array.isArray(boot);
  if (hasBoot) {
    if (typeof boot.status === 'string' && boot.status !== 'ready') {
      const profile = readBootProfile(info.bootProfile) ?? readBootProfile(boot.bootProfile);
      const projected = profile ? { ...boot, bootProfile: profile } : boot;
      return { kind: boot.status === 'failed' ? 'failed' : 'booting', boot: projected };
    }
    // Native `boot: { ready: boolean, phase: string }` shape: `ready !== true`
    // is still booting, never a completed restart.
    const bootReady = boot.status === 'ready'
      || (boot as { ready?: unknown }).ready === true;
    if (!bootReady) {
      const phase = (boot as { phase?: unknown }).phase;
      return {
        kind: 'booting',
        boot: { ...boot, status: typeof phase === 'string' && phase ? phase : 'starting' },
      };
    }
  }
  // When the server reports storage/readiness fields, a non-affirmative
  // verdict (ready:false, storage.ready missing/false) is not a completed
  // restart — the new process answering is not the same as it being ready.
  const storage = info.storage as { ready?: unknown } | undefined;
  const hasStorage = !!storage && typeof storage === 'object' && !Array.isArray(storage);
  if (hasStorage && storage.ready !== true) return { kind: 'unavailable' };
  if (info.ready !== undefined && info.ready !== true) return { kind: 'unavailable' };
  // With a known previous boot, a payload carrying no boot shape at all
  // cannot prove the new process finished booting (legacy {ok} only).
  // The no-previous-boot legacy fallback stays for older endpoints.
  if (!hasBoot && previousBootId) return { kind: 'unavailable' };
  return { kind: 'ready', info };
}

export type RestartWaitNotice = 'unreachable' | 'slow' | null;

/** Elapsed time only warns; it never settles a restart. Unreachability counts
 * from the last answer of any process, so a long preparation while the old
 * server keeps answering is not reported as an outage. Nothing can relay a
 * failure once no process answers, so that notice names the host check. */
export function restartWaitNotice(waitingForS: number, unreachableForS: number, slowAfterS: number): RestartWaitNotice {
  if (unreachableForS > slowAfterS) return 'unreachable';
  if (waitingForS > slowAfterS) return 'slow';
  return null;
}

/** Phase copy. The server owns the phase key and its label; a key this build
 *  has no catalog entry for falls back to that label, then to built-in copy for
 *  client-owned stages, and never to the raw i18n key. */
export function restartPhaseLabel(
  key: string,
  serverLabel: string | null | undefined,
  translate: (key: string) => string,
): string {
  if (!key) return serverLabel || '';
  const i18nKey = `update.phase.${key}`;
  let translated = '';
  try {
    translated = translate(i18nKey);
  } catch {
    // i18n may not be ready yet; the server label or built-in copy still says
    // what is running.
  }
  if (translated && translated !== i18nKey) return translated;
  if (serverLabel) return serverLabel;
  const fallback = PHASE_FALLBACK_LABELS[key];
  if (fallback) return fallback;
  // A phase key added by a newer server: show readable words, not a key.
  return key.replace(/[_-]+/g, ' ').trim().replace(/^./, first => first.toUpperCase());
}

/** Per-phase budgets from the host's previous boot. Missing phases (a newer
 *  phase total) borrow the mean measured duration; no profile means equal
 *  shares, the old behavior. */
function phaseWeights(
  profile: RestartBootProfile | null | undefined,
  total: number,
): number[] | null {
  if (!profile || !Array.isArray(profile.phases) || !profile.phases.length) return null;
  if (!Number.isInteger(total) || total < 1) return null;
  const measured = new Map<number, number>();
  for (const entry of profile.phases) {
    if (!entry || !Number.isInteger(entry.index)) continue;
    if (entry.index < 1 || entry.index > total) continue;
    const duration = Number(entry.duration_s);
    if (Number.isFinite(duration) && duration >= 0) measured.set(entry.index, duration);
  }
  if (!measured.size) return null;
  const positive = [...measured.values()].filter(value => value > 0);
  const measuredTotal = positive.reduce((sum, value) => sum + value, 0);
  const mean = positive.length ? measuredTotal / positive.length : 1;
  // A phase the profile predates is a second boot phase of this same host
  // (the execution service). Split the measured boot's own total across the
  // unmeasured tail instead of treating it as an instant phase.
  const missing = Math.max(0, total - measured.size);
  const fallback = missing > 0 ? Math.max(mean, measuredTotal / missing) : mean;
  return Array.from({ length: total }, (_, offset) => measured.get(offset + 1) ?? fallback);
}

interface PhaseBand {
  start: number;
  end: number;
  expectedS: number | null;
}

function phaseBand(
  index: number,
  total: number,
  profile: RestartBootProfile | null | undefined,
): PhaseBand {
  const weights = phaseWeights(profile, total);
  const own = weights ? weights[index - 1] : 1;
  const weightedTotal = weights
    ? weights.reduce((sum, value) => sum + value, 0)
    : total;
  const before = weights
    ? weights.slice(0, index - 1).reduce((sum, value) => sum + value, 0)
    : index - 1;
  const span = PHASE_CEILING - PHASE_FLOOR;
  return {
    start: PHASE_FLOOR + span * before / weightedTotal,
    end: index === total
      ? PHASE_CEILING
      : PHASE_FLOOR + span * (before + own) / weightedTotal,
    expectedS: weights && own > 0 ? own : null,
  };
}

export interface RestartProgressOptions {
  profile?: RestartBootProfile | null;
  /** Seconds this phase has been the observed running phase. */
  phaseElapsedS?: number | null;
}

/** A running phase advances only through completed predecessors. With a
 *  measured profile, the bar also eases through that phase's expected duration
 *  instead of jumping only when the phase changes. */
export function restartPhaseProgress(
  boot: RestartBoot,
  options: RestartProgressOptions = {},
): { pct: number; key: string } | null {
  const phase = boot.currentPhase;
  const total = boot.phaseTotal;
  if (!phase || !Number.isInteger(phase.index) || !total || !Number.isInteger(total)
      || phase.index < 1 || phase.index > total || !phase.key) return null;
  const band = phaseBand(phase.index, total, options.profile);
  let pct = band.start;
  const elapsed = Number(options.phaseElapsedS);
  if (band.expectedS && Number.isFinite(elapsed) && elapsed > 0) {
    // Leave headroom inside the phase: the next phase's start is what proves
    // completion, so the bar never reaches this phase's end on time alone.
    const fraction = Math.min(0.92, elapsed / band.expectedS);
    pct = band.start + (band.end - band.start) * fraction;
  }
  return { pct: Math.min(PHASE_CEILING, pct), key: phase.key };
}

/** The old process is gone and no new boot snapshot has answered yet. Ease
 *  inside the first phase's band (labelled as binding), never into a later
 *  phase the server has not reported. */
export function restartBindProgress(
  profile: RestartBootProfile | null | undefined,
  elapsedS: number,
): number {
  const total = Number(profile?.phase_total)
    || (Array.isArray(profile?.phases) ? profile!.phases!.length : 0)
    || 9;
  const band = phaseBand(1, Math.max(1, total), profile);
  const cap = Math.max(PHASE_FLOOR, band.end - 0.5);
  const expected = Number(profile?.boot_to_ready_s);
  const tau = Number.isFinite(expected) && expected > 0 ? Math.max(1, expected) : 6;
  const fraction = 1 - Math.exp(-Math.max(0, elapsedS) / tau);
  return PHASE_FLOOR + (cap - PHASE_FLOOR) * fraction;
}

const PREPARE_FLOOR = 3;
const PREPARE_CAP = 12;
const PREPARE_SOFT_S = 20;
const DRAIN_BLEND_S = 6;

/** Preparation has no measured phase profile; creep through its reserved
 *  band instead of parking at the floor for the whole frontend/build wait. */
export function restartPreparationProgress(elapsedS: number): number {
  const elapsed = Math.max(0, Number(elapsedS) || 0);
  return PREPARE_FLOOR
    + (PREPARE_CAP - PREPARE_FLOOR) * (1 - Math.exp(-elapsed / PREPARE_SOFT_S));
}

/** The old process is still answering. Move through the first boot phase's
 *  reserved band (never into a later phase) so a long graceful drain is
 *  visibly alive instead of frozen at the drain cap. */
export function restartDrainProgress(
  profile: RestartBootProfile | null | undefined,
  elapsedS: number,
): number {
  const elapsed = Math.max(0, Number(elapsedS) || 0);
  const target = restartBindProgress(profile, elapsed);
  const blend = 1 - Math.exp(-elapsed / DRAIN_BLEND_S);
  return PREPARE_CAP + (target - PREPARE_CAP) * blend;
}

/** Extract the live manager restart progress projection attached to a
 *  lifecycle approval record (`GET /api/v4/update/lifecycle-approvals/{id}`). */
export function parseRestartManagerProgress(record: unknown): RestartManagerProgress | null {
  if (!record || typeof record !== 'object' || Array.isArray(record)) return null;
  const raw = (record as { restartProgress?: unknown }).restartProgress;
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  const stage = typeof obj.stage === 'string' ? obj.stage.trim() : '';
  const outcome = typeof obj.outcome === 'string' ? obj.outcome.trim() : '';
  if (!stage && !outcome) return null;
  const recentEvents = Array.isArray(obj.recentEvents)
    ? (obj.recentEvents as RestartManagerEvent[]).filter(
      item => !!item && typeof item === 'object' && !Array.isArray(item),
    )
    : undefined;
  return {
    source: typeof obj.source === 'string' ? obj.source : undefined,
    requestedAt: typeof obj.requestedAt === 'number' ? obj.requestedAt : undefined,
    startedAt: typeof obj.startedAt === 'number' ? obj.startedAt : undefined,
    updatedAt: typeof obj.updatedAt === 'number' ? obj.updatedAt : undefined,
    settledAt: typeof obj.settledAt === 'number' || obj.settledAt === null ? obj.settledAt : undefined,
    elapsedSeconds: typeof obj.elapsedSeconds === 'number' ? obj.elapsedSeconds : undefined,
    outcome: outcome || 'started',
    stage: stage || 'building_server',
    stageIndex: typeof obj.stageIndex === 'number' && Number.isInteger(obj.stageIndex) ? obj.stageIndex : undefined,
    stageTotal: typeof obj.stageTotal === 'number' && Number.isInteger(obj.stageTotal) ? obj.stageTotal : undefined,
    stageLabel: typeof obj.stageLabel === 'string' ? obj.stageLabel : undefined,
    detail: typeof obj.detail === 'string' ? obj.detail : undefined,
    message: typeof obj.message === 'string' ? obj.message : undefined,
    workerPid: typeof obj.workerPid === 'number' || obj.workerPid === null ? obj.workerPid : undefined,
    superseded: obj.superseded === true,
    recentEvents,
  };
}

/** Project a live `tofu-manager` restart stage onto the pre-boot progress band
 *  (`[12%, 72%]`) so real backend build/preflight/cutover transitions visibly
 *  advance instead of parking on a generic shutdown placeholder. */
export function restartManagerStageProgress(
  progress: RestartManagerProgress | null | undefined,
): { pct: number; key: string; label: string; detail: string } | null {
  if (!progress || !progress.stage) return null;
  const total = progress.stageTotal && progress.stageTotal >= 1
    ? progress.stageTotal
    : MANAGER_STAGE_ORDER.length;
  const knownOrderIndex = MANAGER_STAGE_ORDER.indexOf(progress.stage);
  const index = progress.stageIndex && progress.stageIndex >= 1
    ? Math.min(total, progress.stageIndex)
    : (knownOrderIndex >= 0 ? knownOrderIndex + 1 : 1);
  const span = MANAGER_STAGE_CEILING - MANAGER_STAGE_FLOOR;
  const pct = progress.outcome === 'spawned'
    ? MANAGER_STAGE_CEILING
    : MANAGER_STAGE_FLOOR + span * ((index - 1) / Math.max(1, total));
  return {
    pct: Math.min(MANAGER_STAGE_CEILING, Math.max(MANAGER_STAGE_FLOOR, pct)),
    key: progress.stage,
    label: progress.stageLabel || '',
    detail: progress.detail || progress.message || '',
  };
}
