import { describe, expect, it } from 'vitest';
import {
  parseRestartManagerProgress,
  projectRestartHealth,
  restartBindProgress,
  restartDrainProgress,
  restartManagerStageProgress,
  restartPhaseLabel,
  restartPhaseProgress,
  restartPreparationProgress,
  restartWaitNotice,
} from './restart-observation';

const profile = {
  phase_total: 9,
  boot_to_ready_s: 3.8,
  phases: [
    { index: 1, key: 'frontend_assets', duration_s: 0.2 },
    { index: 2, key: 'storage_boundary', duration_s: 0.2 },
    { index: 3, key: 'storage_authority_sql', duration_s: 2.4 },
    { index: 4, key: 'model_routing', duration_s: 0.1 },
    { index: 5, key: 'storage_recovery', duration_s: 0.1 },
    { index: 6, key: 'critical_imports', duration_s: 0.1 },
    { index: 7, key: 'background_workers', duration_s: 0.1 },
    { index: 8, key: 'optional_services', duration_s: 0.1 },
    { index: 9, key: 'readiness', duration_s: 0.5 },
  ],
};

describe('restart health authority', () => {
  it('does not mistake the accepting process or an early listener for completion', () => {
    expect(projectRestartHealth({ok:true, bootId:'old', boot:{status:'ready'}}, 'old')).toEqual({kind:'old'});
    expect(projectRestartHealth({ok:true, bootId:'new', boot:{status:'running'}}, 'old')).toMatchObject({kind:'booting'});
    expect(projectRestartHealth({ok:true, bootId:'new', boot:{status:'ready'}}, 'old')).toMatchObject({kind:'ready'});
  });
  it('surfaces a new boot failure and adopts a boot already running on click', () => {
    const boot = {status:'failed', error:'storage corrupt'};
    expect(projectRestartHealth({ok:true, bootId:'new', boot}, 'old')).toEqual({kind:'failed',boot});
    expect(projectRestartHealth({ok:true, bootId:'new', boot:{status:'running'}}, null)).toMatchObject({kind:'booting'});
    expect(projectRestartHealth(null, 'old')).toEqual({kind:'unavailable'});
  });
  it('carries the measured boot profile into the running projection', () => {
    const boot = {status:'running', currentPhase:{index:3,key:'storage_authority_sql'}};
    const verdict = projectRestartHealth({ok:true, bootId:'new', boot, bootProfile:profile}, 'old');
    expect(verdict.kind).toBe('booting');
    if (verdict.kind === 'booting') expect(verdict.boot.bootProfile).toBe(profile);
  });
  it('keeps older health endpoints usable', () => {
    expect(projectRestartHealth({ok:true}, null)).toMatchObject({kind:'ready'});
    expect(projectRestartHealth({ok:true}, 'old')).toEqual({kind:'unavailable'});
    const native = {ok: true, bootId: 'old', boot: {ready: true, phase: 'ready'}};
    expect(projectRestartHealth(native, null)).toEqual({kind: 'ready', info: native});
    expect(projectRestartHealth(native, 'old')).toEqual({kind: 'old'});
  });
  it('reports an outage only after nothing has answered for the slow window', () => {
    expect(restartWaitNotice(60, 60, 180)).toBeNull();
    expect(restartWaitNotice(400, 0, 180)).toBe('slow');
    expect(restartWaitNotice(400, 179, 180)).toBe('slow');
    expect(restartWaitNotice(400, 181, 180)).toBe('unreachable');
  });
  it('projects the running phase without extrapolating to a later phase', () => {
    expect(restartPhaseProgress({status:'running',phaseTotal:9,currentPhase:{index:3,key:'storage_sidecar'}})).toEqual({key:'storage_sidecar',pct:20+76*2/9});
    expect(restartPhaseProgress({status:'running',phaseTotal:9,currentPhase:{index:10,key:'readiness'}})).toBeNull();
    expect(restartPhaseProgress({status:'running',phaseTotal:10,currentPhase:{index:10,key:'execution_service'}}))
      .toEqual({key:'execution_service',pct:20+76*9/10});
  });
  it('budgets phase bands from the host-measured boot profile', () => {
    // storage_authority_sql carries 2.4s of the 3.8s measured profile, so its
    // band is wide even though it is only phase 3 of 9.
    const boot = {status:'running',phaseTotal:9,currentPhase:{index:3,key:'storage_authority_sql'}};
    const start = restartPhaseProgress(boot, {profile});
    const half = restartPhaseProgress(boot, {profile, phaseElapsedS: 1.2});
    const done = restartPhaseProgress(boot, {profile, phaseElapsedS: 2.4});
    expect(start?.pct).toBeCloseTo(20 + 76 * 0.4 / 3.8, 6);
    expect(half!.pct).toBeGreaterThan(start!.pct);
    expect(half!.pct).toBeLessThan(done!.pct);
    // Time alone never reaches the phase's end: only the next server phase
    // proves that this one completed.
    expect(done!.pct).toBeLessThan(restartPhaseProgress(
      {status:'running',phaseTotal:9,currentPhase:{index:4,key:'model_routing'}}, {profile})!.pct);
  });
  it('gives an unmeasured execution-service phase a measured prior', () => {
    const boot = {status:'running',phaseTotal:10,currentPhase:{index:10,key:'execution_service'}};
    const start = restartPhaseProgress(boot, {profile});
    const later = restartPhaseProgress(boot, {profile, phaseElapsedS: 2});
    // Equal shares would already be at 88.4%; the missing phase instead shares
    // the measured boot's total as its prior and eases inside its own band.
    expect(start!.pct).toBeLessThan(88.4);
    expect(later!.pct).toBeGreaterThan(start!.pct);
    expect(later!.pct).toBeLessThan(96);
  });
  it('falls back to equal shares without a usable profile', () => {
    const boot = {status:'running',phaseTotal:9,currentPhase:{index:3,key:'storage_sidecar'}};
    expect(restartPhaseProgress(boot)).toEqual({key:'storage_sidecar',pct:20+76*2/9});
    expect(restartPhaseProgress(boot, {profile:{phases:[]}}))
      .toEqual({key:'storage_sidecar',pct:20+76*2/9});
  });
  it('eases the bind band only inside the first measured phase', () => {
    const early = restartBindProgress(profile, 0);
    const later = restartBindProgress(profile, 30);
    expect(early).toBe(20);
    expect(later).toBeGreaterThan(early);
    expect(later).toBeLessThan(restartPhaseProgress(
      {status:'running',phaseTotal:9,currentPhase:{index:2,key:'storage_boundary'}}, {profile})!.pct);
  });
  it('moves preparation and drain progress instead of parking at the floor', () => {
    const prepareStart = restartPreparationProgress(0);
    const prepareLater = restartPreparationProgress(30);
    expect(prepareStart).toBe(3);
    expect(prepareLater).toBeGreaterThan(prepareStart);
    expect(prepareLater).toBeLessThan(12);
    expect(restartPreparationProgress(1_000_000)).toBeLessThanOrEqual(12);

    const drainStart = restartDrainProgress(profile, 0);
    const drainLater = restartDrainProgress(profile, 35);
    expect(drainStart).toBe(12);
    expect(drainLater).toBeGreaterThan(20);
    expect(drainLater).toBeLessThan(restartPhaseProgress(
      {status:'running',phaseTotal:9,currentPhase:{index:2,key:'storage_boundary'}}, {profile})!.pct);
  });
  it('never paints a phase key the catalog does not know', () => {
    const catalog: Record<string, string> = {'update.phase.storage_sidecar': '正在启动存储 sidecar…'};
    const translate = (key: string) => catalog[key] ?? key;
    expect(restartPhaseLabel('storage_sidecar', 'Storage sidecar', translate))
      .toBe('正在启动存储 sidecar…');
    // A phase added on the server before the browser catalog: the server's
    // label is degraded copy, the raw i18n key is a broken UI.
    expect(restartPhaseLabel('execution_service', 'Execution service', translate))
      .toBe('Execution service');
    // Client-owned stages have no server label; built-in copy must be shown.
    expect(restartPhaseLabel('execution_service', '', translate))
      .toBe('Starting the execution service…');
    expect(restartPhaseLabel('bind', '', translate))
      .toBe('Binding the port, waiting for the server…');
    expect(restartPhaseLabel('new_phase', '', translate)).toBe('New phase');
    expect(restartPhaseLabel('', 'Execution service', translate)).toBe('Execution service');
    expect(restartPhaseLabel('bind', '', translate)).not.toContain('update.phase.');
  });

  it('parses and projects live manager restart stages monotonically', () => {
    expect(parseRestartManagerProgress(null)).toBeNull();
    expect(parseRestartManagerProgress({})).toBeNull();
    expect(parseRestartManagerProgress({ restartProgress: {} })).toBeNull();
    const parsed = parseRestartManagerProgress({
      restartProgress: {
        outcome: 'started',
        stage: 'building_server',
        stageIndex: 2,
        stageTotal: 9,
        stageLabel: 'Building server and execution engine',
        detail: 'Compiling tofu-server',
        updatedAt: 100,
      },
    });
    expect(parsed?.stage).toBe('building_server');
    const early = restartManagerStageProgress(parsed);
    const later = restartManagerStageProgress({
      outcome: 'started',
      stage: 'starting_worker',
      stageIndex: 9,
      stageTotal: 9,
      stageLabel: 'Starting replacement server process',
    });
    expect(early!.pct).toBeGreaterThanOrEqual(12);
    expect(later!.pct).toBeGreaterThan(early!.pct);
    expect(later!.pct).toBeLessThanOrEqual(72);
    expect(restartManagerStageProgress(null)).toBeNull();
  });
});
