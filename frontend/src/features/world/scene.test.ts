// @vitest-environment jsdom
/** The office scene against the projection it is fed, through the pattern measured on production (2026-11-16):
 * Workers' attempts end and restart every few seconds. The floor plan must not change, nobody may pop in or out,
 * and a floor plan that does change (a new pod) blends instead of jumping. Canvas painting is not exercised here
 * (frontend/src drives the real canvas). */
import { describe, expect, it, vi } from 'vitest';
import { createCamera } from '../office-game/engine/camera';
import type { WorldArt } from './art';
import { projectOffice, type DeskDocument, type Office, type TeamInput } from './model';
import { createWorldScene, type WorldScene } from './scene';
import { statusOf } from './scene-layers';
import { createActor } from './actors';

const LABELS = { router: 'Router', watchdog: 'Watchdog', lead: (team: string) => `Lead of ${team}` };
const STEP = 1000 / 60;
const ART = { setTheme() {}, theme: () => 'light', atlas: () => null, sprite: () => null, sheet: () => null, dispose() {} } as unknown as WorldArt;
const TEXT = {
  ownerPlate: 'Your office', watchdogPlate: 'Watchdog', person: (person: { name: string }) => ({ label: person.name, state: '' }),
  document: () => 'Report', pile: (count: number) => `${count} reports`, board: () => 'Board', trophy: (title: string) => title,
  trophyDetail: '', trophyMore: () => '', routine: () => '',
};

function input(key: string, kind: TeamInput['kind'], lead: string, workers: string[], busy: string[]): TeamInput {
  return {
    key, kind, name: key.slice(1), color: '#58b7a8', leadId: lead,
    team: { conversations: workers.map(id => ({ conversationId: id, title: `[${id}] task`, turnCount: 3, coordinatorId: lead, folderId: null })),
      nextCursor: null, coverage: 'complete' } as TeamInput['team'],
    assignments: [], progress: null, reports: null, questions: null, failed: false, busy: new Set(busy),
  };
}
const workers = (count: number) => Array.from({ length: count }, (_, index) => `worker-${index + 1}`);
function officeWith(busy: number, extra: Partial<Office> = {}): Office {
  const staff = workers(20);
  const office = projectOffice(0, [
    input('/router', 'router', 'router', [], []),
    input('/tofu', 'project', 'lead-tofu', staff, staff.slice(0, busy)),
    input('/knowledge', 'project', 'lead-knowledge', ['k-1', 'k-2'], ['k-1', 'k-2']),
  ], LABELS);
  return { ...office, ...extra };
}
function mount(): WorldScene {
  const scene = createWorldScene({ open() {}, wake() {}, camera: createCamera(1280, 720), fontFamily: 'sans-serif', text: TEXT, art: ART });
  scene.setViewport(1920, 1000);
  return scene;
}
const rooms = (scene: WorldScene) => scene.layout()!.zones.map(zone => [zone.key, zone.x, zone.y, zone.w, zone.h, zone.pods.length]);
function run(scene: WorldScene, ms: number) { for (let elapsed = 0; elapsed < ms; elapsed += STEP) scene.scene.step(STEP, { axis: { x: 0, y: 0 } }); }
const actor = (scene: WorldScene, id: string) => scene.inspect().actors.find(each => each.id === id);

describe('office scene', () => {
  it('seats up to 6 preview workers per studio on the Map and all active workers inside a Project Studio', () => {
    const scene = mount();
    scene.update(officeWith(9), false);
    const mapPeople = scene.inspect().actors;
    expect(mapPeople.filter(each => each.id.startsWith('worker-'))).toHaveLength(6);
    expect(mapPeople.some(each => each.walking)).toBe(false);
    // Entering /tofu studio reveals all 9 active workers at full-size desks.
    scene.enterRoom('/tofu');
    const roomPeople = scene.inspect().actors;
    expect(scene.viewMode()).toEqual({ kind: 'room', key: '/tofu' });
    expect(roomPeople.filter(each => each.id.startsWith('worker-'))).toHaveLength(9);
    expect(roomPeople.some(each => each.id === 'lead-knowledge')).toBe(false);
    scene.exitRoom();
    expect(scene.viewMode()).toEqual({ kind: 'map', floor: 0 });
  });

  it('keeps the floor plan while attempts end and restart, walking people out and back instead of popping them', () => {
    const scene = mount();
    scene.update(officeWith(6), false);
    const before = rooms(scene);
    scene.update(officeWith(3), false);
    expect(rooms(scene)).toEqual(before);
    expect(scene.inspect().tweening).toBe(false);
    const leaving = actor(scene, 'worker-5')!;
    expect([leaving.rest, leaving.walking]).toEqual(['gone', true]);
    run(scene, 600);
    const midway = actor(scene, 'worker-5')!.pose!;
    // Their attempt restarts before they reach the door: they turn round where they are.
    scene.update(officeWith(6), false);
    scene.scene.step(0, { axis: { x: 0, y: 0 } });
    const turned = actor(scene, 'worker-5')!.pose!;
    expect(Math.hypot(turned.x - midway.x, turned.y - midway.y)).toBeLessThan(0.01);
    run(scene, 20_000);
    expect(scene.inspect().actors.filter(each => each.id.startsWith('worker-') && each.at === 'seat')).toHaveLength(6);
    expect(rooms(scene)).toEqual(before);
    // Those whose work really ended leave the floor; their empty desks stay.
    scene.update(officeWith(2), false);
    run(scene, 30_000);
    expect(scene.inspect().actors.filter(each => each.id.startsWith('worker-'))).toHaveLength(2);
    expect(rooms(scene)).toEqual(before);
  });

  it('keeps Map rooms uniform when a team grows, and blends smoothly inside Room Interior when a new pod opens', () => {
    const scene = mount();
    scene.update(officeWith(8), false);
    const mapBefore = scene.inspect().shown!.zones.find(zone => zone.key === '/knowledge')!;
    // Growing /tofu from 8 to 17 never distorts neighbouring rooms on the Company Map.
    scene.update(officeWith(17), false);
    const mapAfter = scene.layout()!.zones.find(zone => zone.key === '/knowledge')!;
    expect([mapAfter.x, mapAfter.y, mapAfter.w, mapAfter.h]).toEqual([mapBefore.x, mapBefore.y, mapBefore.w, mapBefore.h]);

    // Inside /tofu Room Interior, growing past pod capacity blends smoothly and walks newcomers in through the room door.
    scene.update(officeWith(8), false);
    const roomScene = mount();
    roomScene.update(officeWith(8), false);
    roomScene.enterRoom('/tofu');
    const podsBefore = roomScene.layout()!.zones[0].pods.length;
    expect(podsBefore).toBe(1);
    roomScene.update(officeWith(17), false);
    expect(roomScene.inspect().tweening).toBe(true);
    expect(roomScene.layout()!.zones[0].pods.length).toBe(3);
    for (let elapsed = 0; elapsed < 800; elapsed += STEP) run(roomScene, STEP);
    expect(roomScene.inspect().tweening).toBe(false);
    const newcomer = actor(roomScene, 'worker-17')!;
    expect(newcomer.rest).toBe('seat');
    expect(newcomer.walking || newcomer.at === 'seat').toBe(true);
  });

  it('fades the room of a team that appears later in once its space has opened, never at once', () => {
    const scene = mount();
    const withTeams = (keys: string[]) => {
      const office = officeWith(3);
      const extra = keys.map(key => input(key, 'project', `lead-${key.slice(1)}`, [`${key.slice(1)}-1`], [`${key.slice(1)}-1`]));
      const more = projectOffice(0, extra, LABELS);
      return { ...office, teams: [...office.teams, ...more.teams], people: new Map([...office.people, ...more.people]) };
    };
    scene.update(withTeams([]), false);
    run(scene, 2000);
    scene.update(withTeams(['/late']), false);
    // Until the blend starts the shown floor is the old one, without the new room; then it starts invisible.
    expect(scene.inspect().shown!.zones.some(zone => zone.key === '/late')).toBe(false);
    run(scene, STEP);
    let previous = scene.inspect().fading.zones['/late'];
    expect(previous).toBe(0);
    let elapsed = 0;
    while (scene.inspect().tweening) {
      run(scene, STEP);
      elapsed += STEP;
      const now = scene.inspect().fading.zones['/late'] ?? 1;
      expect(now).toBeGreaterThanOrEqual(previous);
      expect(now - previous).toBeLessThan(0.2);
      previous = now;
    }
    expect(elapsed).toBeGreaterThan(400);
    expect(scene.layout()!.zones.some(zone => zone.key === '/late')).toBe(true);
  });

  it('fades people in and out where they sit while the first reads settle, moving nobody', () => {
    const scene = mount();
    scene.update(officeWith(3), true);
    scene.update(officeWith(6), true);
    const arrived = actor(scene, 'worker-5')!;
    expect(arrived.walking).toBe(false);
    expect(arrived.alpha).toBeLessThan(1);
    scene.update(officeWith(2), true);
    expect(scene.inspect().actors.some(each => each.walking)).toBe(false);
  });

  it('keeps people waiting at the owner\'s door on their spots when reads list their questions in another order', () => {
    const scene = mount();
    const asking = (order: string[]) => {
      const office = officeWith(3);
      for (const team of office.teams) if (order.includes(team.lead.id)) team.lead.emphasis = 'decision';
      const decisions = order.map(id => ({ since: 5, source: { conversationId: id } }));
      return { ...office, attention: { ...office.attention, decisions } as unknown as Office['attention'] };
    };
    const line = () => Object.fromEntries(scene.inspect().actors.filter(each => each.id.startsWith('lead-'))
      .map(each => [each.id, [each.at, each.pose?.x, each.pose?.y]]));
    scene.update(asking(['lead-tofu', 'lead-knowledge']), false);
    run(scene, 30_000);
    const before = line();
    expect(before['lead-tofu'][0]).toBe('spot');
    expect(before['lead-knowledge'][0]).toBe('spot');
    scene.update(asking(['lead-knowledge', 'lead-tofu']), false);
    expect(scene.inspect().actors.some(each => each.walking)).toBe(false);
    expect(line()).toEqual(before);
  });

  it('lays a carried report on the owner\'s desk only when its author has walked it there', () => {
    const scene = mount();
    const document = {
      id: 'result:a:1', kind: 'report', author: 'worker-1', team: '/tofu', title: 'Done', at: 0,
      ref: { source: 'worker-result', conversationId: 'worker-1', assignmentId: 'a', resultRevision: 1, turnId: 't' },
    } as DeskDocument;
    scene.update(officeWith(3), false);
    run(scene, 1000);
    scene.update(officeWith(3, { documents: [document] }), false);
    let dropped = 0, done = 0;
    scene.walk({ person: 'worker-1', document, leaves: false }, () => { done += 1; }, () => { dropped += 1; });
    expect(scene.documentCounts().reports).toBe(0);
    expect(actor(scene, 'worker-1')!.errand).toBe('carry');
    run(scene, 30_000);
    expect([dropped, done]).toEqual([1, 1]);
    expect(scene.documentCounts().reports).toBe(1);
    expect(actor(scene, 'worker-1')!.at).toBe('seat');
  });

  it('uses beat-locked wake intervals once settled and drops to 0 during active motion', () => {
    const scene = mount();
    scene.update(officeWith(3), false);
    // Let initial art reveal / screen fade settle.
    run(scene, 2000);
    // Active workers seated -> beat-locked wake (<= 125ms, > 0), not 60fps spinning.
    const activeWake = scene.scene.nextWake(10_000, false);
    expect(activeWake).toBeGreaterThan(0);
    expect(activeWake).toBeLessThanOrEqual(125);
    // Truly all-idle office (no working/waiting people on any team) sleeps until the next wall-clock minute (0% idle CPU).
    const originSpy = vi.spyOn(performance, 'timeOrigin', 'get').mockReturnValue(Date.UTC(2026, 0, 1, 10, 0, 0));
    try {
      const idleOffice = projectOffice(0, [
        input('/router', 'router', 'router', [], []),
        input('/tofu', 'project', 'lead-tofu', [], []),
      ], LABELS);
      scene.update(idleOffice, false);
      run(scene, 25_000);
      const idleWake = scene.scene.nextWake(40_000, false);
      expect(idleWake).toBe(20_000);
      // Popping a real "+¥" wage particle requests smooth frames (0) until finished.
      scene.popWage('lead-tofu', 3.5);
      expect(scene.scene.nextWake(40_000, false)).toBe(0);
      run(scene, 2500);
      expect(scene.scene.nextWake(43_000, false)).toBe(17_000);
      // Static exception/decision emphasis stays on beat-locked cadence (> 0, <= 125ms) rather than 60-144Hz spinning.
      const alarmed = officeWith(0);
      for (const person of alarmed.people.values()) person.emphasis = 'exception';
      scene.update(alarmed, false);
      run(scene, 2000);
      const alarmWake = scene.scene.nextWake(46_000, false);
      expect(alarmWake).toBeGreaterThan(0);
      expect(alarmWake).toBeLessThanOrEqual(125);
    } finally {
      originSpy.mockRestore();
    }
  });

  it('exposes interactive office facilities and promotes double-tap on a person to live chat mode', () => {
    const opened: unknown[] = [];
    const scene = createWorldScene({
      open: target => opened.push(target),
      wake() {},
      camera: createCamera(1280, 720),
      fontFamily: 'sans-serif',
      text: TEXT,
      art: ART,
    });
    scene.setViewport(1920, 1000);
    scene.update(officeWith(3), false);
    run(scene, 1000);
    const ids = new Set(scene.scene.targets().map(t => t.id));
    expect(ids.has('facility:payroll')).toBe(true);
    expect(ids.has('facility:owner-desk')).toBe(true);
    expect(ids.has('facility:coffee-bar')).toBe(true);
    expect(ids.has('facility:printer')).toBe(true);
    expect(ids.has('facility:lounge')).toBe(true);

    scene.scene.activate('facility:payroll', 'pointer');
    expect(opened[0]).toEqual({ kind: 'facility', facility: 'payroll' });

    // Single tap opens brief (default); immediate second tap opens docked live chat.
    scene.scene.activate('lead-tofu', 'pointer');
    scene.scene.activate('lead-tofu', 'pointer');
    expect(opened[1]).toEqual({ kind: 'person', id: 'lead-tofu' });
    expect(opened[2]).toEqual({ kind: 'person', id: 'lead-tofu', mode: 'chat' });
  });

  it('keeps accessible DOM targets stable during walking animations while live pointer hit-testing tracks walkers', () => {
    const scene = mount();
    scene.update(officeWith(5), false);
    run(scene, 1000);
    // Delegate a new worker so they walk IN from the entrance to their desk.
    scene.update(officeWith(6), false);
    const before = scene.scene.targets();
    expect(before.some(t => t.id === 'worker-6')).toBe(true);
    // Advance mid-walk: targets array reference stays unchanged (0 DOM target mutations per frame).
    run(scene, 1200);
    expect(scene.scene.targets()).toBe(before);
    const walker = actor(scene, 'worker-6')!;
    expect(walker.walking).toBe(true);
    // Live pointer hit-testing still finds the walking worker at their real-time pose.
    expect(scene.scene.hit({ x: walker.pose!.x, y: walker.pose!.y - 10 })).toBe('worker-6');
    // Once the walk settles at the desk, targets refresh cleanly.
    run(scene, 25_000);
    expect(scene.scene.targets()).not.toBe(before);
    expect(scene.scene.targets().some(t => t.id === 'worker-6')).toBe(true);
  });

  it('supports marquee box selection, clickable room mini-Kanban targets, and distinct blocked status', () => {
    const opened: unknown[] = [];
    const marqueeLog: Array<{ ids: string[]; commit: boolean }> = [];
    const scene = createWorldScene({
      open: target => opened.push(target),
      wake() {},
      camera: createCamera(1280, 720),
      fontFamily: 'sans-serif',
      text: TEXT,
      art: ART,
      onMarqueeChange: (ids, commit) => marqueeLog.push({ ids, commit }),
    });
    scene.setViewport(1920, 1000);
    const base = officeWith(4);
    const tofuTeam = base.teams.find(team => team.key === '/tofu')!;
    tofuTeam.board = { done: 1, active: 1, total: 2, summary: 'Ship engine', tasks: [{ title: 'Perf', status: 'in_progress' }, { title: 'Audit', status: 'completed' }] };
    scene.update(base, false);
    run(scene, 1000);

    // Room mini-Kanban board is an interactive target that opens the Lead's board expanded.
    const boardTarget = scene.scene.targets().find(t => t.id === 'room-board:/tofu');
    expect(boardTarget).toBeDefined();
    scene.scene.activate('room-board:/tofu', 'pointer');
    expect(opened[0]).toEqual({ kind: 'person', id: 'lead-tofu', mode: 'board' });

    // Marquee selection over the whole floor captures every seated person; tapFloor clears it.
    scene.scene.selectRect!({ x: 0, y: 0, width: 3000, height: 3000 }, true);
    expect(scene.marqueeIds().length).toBeGreaterThanOrEqual(4);
    expect(marqueeLog[marqueeLog.length - 1].commit).toBe(true);
    scene.scene.tapFloor!({ x: 10, y: 10 });
    expect(scene.marqueeIds()).toEqual([]);

    // Blocked assignments project to distinct 'blocked' status vs queued 'waiting'.
    const layout = scene.layout()!;
    const blockedPerson = { ...tofuTeam.workers[0], state: 'waiting' as const, assignment: { assignmentId: 'a1', status: 'blocked' as const, resultRevision: null, turnId: null } };
    const queuedPerson = { ...tofuTeam.workers[1], state: 'waiting' as const, assignment: { assignmentId: 'a2', status: 'queued' as const, resultRevision: null, turnId: null } };
    const home = { kind: 'seat' as const, zone: '/tofu', slot: 0 };
    expect(statusOf(createActor(blockedPerson, home, { kind: 'seat' }, layout, 'instant'))).toBe('blocked');
    expect(statusOf(createActor(queuedPerson, home, { kind: 'seat' }, layout, 'instant'))).toBe('waiting');
  });

  it('keeps layout identity unchanged across viewport resizes that resolve to identical fitOffice geometry', () => {
    const scene = createWorldScene({ open() {}, wake() {}, camera: createCamera(1280, 200), fontFamily: 'sans-serif', text: TEXT, art: ART });
    const office = officeWith(4);
    scene.setViewport(1280, 200);
    scene.update(office, false);
    const before = scene.layout()!;
    // In short-viewport compact fallback, trimming height from 200 to 180 yields the exact same floor plan.
    scene.setViewport(1280, 180);
    expect(scene.layout()).toBe(before);
    // Changing to a meaningfully wider/taller viewport updates the layout object.
    scene.setViewport(1920, 1200);
    expect(scene.layout()).not.toBe(before);
  });
});
