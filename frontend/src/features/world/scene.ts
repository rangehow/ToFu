/** Tofu office scene on the shared game stage (features/office-game/engine): the open-plan floor, the people on
 * it and the documents on the owner's desk, drawn as one canvas frame, so the floor and everyone on it always
 * agree. The stage owns the loop, camera, gestures, hidden-tab sleep and the accessible button layer; this scene
 * owns who is where and how they get there.
 *
 * Calm by construction (the owner's 11-16 audit of the DOM office measured whole-floor reflows every few
 * seconds, people popping in and out on every attempt flip and typists moving in unison):
 * - Rooms never shrink while the office is open: a team keeps the most desks it has needed (`capacity`), so a
 *   Worker whose attempt ends leaves an empty desk instead of reflowing the floor. A floor plan that does change
 *   (a team grows a pod, a team appears, the window resizes) blends into the next one (tween.ts) instead of
 *   jumping, and walkers' routes bend with it (routes.ts).
 * - People never pop: they walk in through the entrance to their desk, stand and walk out, turn round when
 *   their work restarts mid-walk, walk to the owner's door with a question and back (actors.ts). While the
 *   office's first reads settle (and under reduced motion) they fade in and out where they rest instead.
 * - Looping cells run on each person's own beat offset and tempo; a lit screen fades on and off; a document
 *   that arrives drops onto the desk with a small overshoot.
 * - The floor art fades in as it decodes (procedural floor first, then furniture, then each sheet's people).
 * Rooms are furnished dioramas lit by the local hour (diorama.ts); over the grade every person shows what they are
 * doing (life.ts: name tag and status light, screen glow, bubbles, raised hand, confetti). While anyone is on the
 * floor the office draws every frame; reduced motion settles every transition at once, draws every loop at time
 * zero and wakes once a minute for the wall clocks.
 * Entry point: createWorldScene. */
import { clampCamera, resetCamera } from '../office-game/engine/camera';
import type { Scene } from '../office-game/engine/stage';
import type { WorldTheme } from './assets/manifest.generated';
import { actorPose, BEAT_MS, isMoving, settleActor, stepActor, type Actor } from './actors';
import { fitOffice, SEATS_PER_POD, type OfficeLayout, type OfficeViewMode } from './layout';
import type { Office, Person, Team } from './model';
import { createParticles, tagLabels } from './life';
import { formatWageCny } from './payroll';
import { sheetFor } from './sprites';
import { advanceChange, settledBlend, showChange, type Blend, type FloorChange } from './tween';
import {
  ART_FADE_MS, boxOf, createSceneLayerStore, DROP_MS, HOUR_MS, MINUTE_MS, TIP_MS, TWEEN_MS,
  type OfficeFacility, type OpenTarget, type WalkPlan, type WorldScenePorts, type WorldSceneText,
} from './scene-layers';
import {
  allocateTeamSlots, createSceneTargets, deskDocuments, placeOfficePeople, startDocumentWalk, syncOfficeDocuments,
  teamShapes,
} from './scene-targets';
import { createSceneRenderer } from './scene-renderer';

export type { OfficeFacility, OpenTarget, WalkPlan, WorldSceneText, WorldScenePorts };
export type { OfficeViewMode };

export function createWorldScene(ports: WorldScenePorts) {
  const { camera, art } = ports;
  let office: Office | null = null;
  let settling = true;
  let still = false;
  let theme: WorldTheme = 'dark';
  let viewMode: OfficeViewMode = { kind: 'map', floor: 0 };
  let viewport = { width: 0, height: 0 };
  let target: OfficeLayout | null = null;
  /** The floor-plan change in flight; null while the floor is at rest. */
  let moving: FloorChange | null = null;
  let shown: Blend | null = null;
  let shapeKey = '';
  let layoutInputKey = '';
  const capacity = new Map<string, number>();
  const slots = new Map<string, Map<string, number>>();
  /** Spots in the line at the owner's door, kept like desks: a person waiting keeps their spot. */
  let waiting = new Map<string, number>();
  const actors = new Map<string, Actor>();
  /** What each Worker's tag says (life.ts tagLabels, per team); a lead's tag says its name. */
  const labels = new Map<string, string>();
  const labelOf = (person: Person) => labels.get(person.id) ?? person.name;
  /** Sheets drawn per actor, so a theme change keeps the old sheet until the new one is decoded. */
  const drawnSheet = new Map<string, string>();
  const sheetFade = new Map<string, number>();
  const pending = new Set<string>();
  const seenDocuments = new Set<string>();
  const landed = new Map<string, number>();
  let selected = '';
  let marqueeSelected = new Set<string>();
  let teamColorsKey = '';
  let followId = '';
  let lastFocus = '';
  let lastHover = '';
  /** The first placement is first sight: everyone already there appears where they rest. */
  let placed = false;
  let reveal = 0;
  let furniture = 0;
  let tip = { id: '', alpha: 0 };
  let targetsDirty = true;
  let disposed = false;
  let actorsVersion = 0;
  let teamsByKey = new Map<string, Team>();

  const layers = createSceneLayerStore();
  const targets = createSceneTargets(ports, layers);
  const particles = createParticles();
  const renderer = createSceneRenderer(ports, layers, targets, particles);

  const layoutNow = () => shown?.layout ?? null;

  /* ------------------------------------------------------------------ floor plan */

  function applyWorld(first: boolean) {
    const layout = layoutNow();
    if (!layout) return;
    camera.worldWidth = layout.width;
    camera.worldHeight = layout.height;
    if (first) resetCamera(camera); else clampCamera(camera);
  }

  /** A new floor plan when the shapes, view mode, or the window changed; data changes blend, window/mode changes snap. */
  function relayout(snap: boolean, resetView = false): boolean {
    if (!office || !viewport.width || !viewport.height) return false;
    if (viewMode.kind === 'room') {
      const roomKey = viewMode.key;
      if (!office.teams.some(team => team.key === roomKey && team.kind !== 'watchdog')) {
        viewMode = { kind: 'map', floor: 0 };
        resetView = true;
      }
    }
    const shapes = teamShapes(office, capacity, viewMode);
    const modeTag = viewMode.kind === 'room' ? `room:${viewMode.key}` : `map:${viewMode.floor ?? 0}`;
    const shapesKey = shapes.map(shape => `${shape.key}:${shape.kind}:${shape.seats > 0 ? Math.ceil(shape.seats / SEATS_PER_POD) : 0}`).join(',');
    const inputKey = `${modeTag}|${viewport.width}x${viewport.height}|${shapesKey}`;
    if (inputKey === layoutInputKey) return false;
    layoutInputKey = inputKey;
    const next = fitOffice(viewport.width, viewport.height, shapes, viewMode).layout;
    const zonesKey = next.zones
      .map(zone => `${zone.key}:${zone.x},${zone.y},${zone.w},${zone.h}:${zone.pods.map(pod => `${pod.x},${pod.y},${pod.w},${pod.h}`).join(';')}`)
      .join(',');
    const key = `${next.mode}|${next.floor}|${next.roomKey ?? ''}|${next.width}x${next.height}|${shapesKey}|${zonesKey}`;
    if (key === shapeKey) return false;
    shapeKey = key;
    const first = !shown || resetView;
    if (first || snap || still) {
      target = next; moving = null; shown = settledBlend(next);
    } else {
      moving = { from: moving ?? shown!, to: next, age: 0 }; target = next;
    }
    applyWorld(first);
    targetsDirty = true;
    return true;
  }

  function applyViewMode(next: OfficeViewMode) {
    const same = viewMode.kind === next.kind
      && (next.kind === 'room'
        ? viewMode.kind === 'room' && viewMode.key === next.key
        : viewMode.kind === 'map' && (viewMode.floor ?? 0) === (next.floor ?? 0));
    if (same) return;
    viewMode = next;
    marqueeSelected = new Set();
    ports.onMarqueeChange?.([], true);
    if (office) {
      particles.clear();
      allocateTeamSlots(office, actors, slots, capacity, viewMode);
      relayout(true, true);
      // Clear actors cleanly when changing view level so each view starts calm and settled.
      actors.clear();
      drawnSheet.clear();
      placed = false;
      placePeople(new Set(office.teams.map(team => team.key)), true);
      if (!still) reveal = 0.25;
      targetsDirty = true;
    }
    ports.wake();
  }

  function placePeople(previousTeams: ReadonlySet<string>, quiet: boolean) {
    const result = placeOfficePeople({
      office, target, shownLayout: shown?.layout ?? null, previousTeams, quiet, still, placed, slots, waiting, actors, drawnSheet,
    });
    placed = result.placed;
    waiting = result.waiting;
    if (result.updated) actorsVersion += 1;
  }

  function rebuildTargets() {
    targetsDirty = false;
    targets.rebuildTargets({
      layout: layoutNow(), office, shapeKey, actorsVersion, actors, teamsByKey, pending, selected, labelOf,
    });
  }

  /* ------------------------------------------------------------------ the stage's scene */

  const scene: Scene = {
    get width() { return layoutNow()?.width ?? 1280; },
    get height() { return layoutNow()?.height ?? 720; },
    // The floor plan is fitted to the view, so the office covers every pixel at every camera position.
    opaque: true,
    backdrop() { return undefined; },
    step(dt) {
      if (disposed) return;
      const ready = art.theme() !== null;
      if (layoutNow() && reveal < 1) reveal = Math.min(1, reveal + dt / ART_FADE_MS);
      if (ready && furniture < 1) furniture = Math.min(1, furniture + dt / ART_FADE_MS);
      for (const [url, value] of sheetFade) if (value < 1) sheetFade.set(url, Math.min(1, value + dt / ART_FADE_MS));
      if (moving) {
        moving = advanceChange(moving, dt, TWEEN_MS);
        shown = moving ? showChange(moving, TWEEN_MS) : settledBlend(target!);
        applyWorld(false);
        targetsDirty = true;
      }
      const layout = layoutNow();
      if (layout) {
        for (const [id, actor] of actors) {
          const actorMoving = isMoving(actor);
          if (actorMoving) {
            stepActor(actor, dt, layout);
            // Pointer hit-testing queries live poses directly; only sync accessible DOM targets when a walk settles or leaves.
            if (!isMoving(actor) || actor.gone) targetsDirty = true;
          }
          if (actor.gone) {
            actors.delete(id);
            drawnSheet.delete(id);
            marqueeSelected.delete(id);
            targetsDirty = true;
          }
        }
      }
      for (const [id, age] of landed) { if (age >= DROP_MS) landed.delete(id); else landed.set(id, age + dt); }
      particles.step(dt);
      const tipId = lastHover || lastFocus;
      if (tip.id !== tipId) tip = { id: tipId, alpha: 0 };
      if (tip.id && tip.alpha < 1) tip.alpha = Math.min(1, tip.alpha + dt / TIP_MS);
    },
    draw(frame) {
      lastHover = frame.hover;
      if (targetsDirty) rebuildTargets();
      const layout = layoutNow();
      if (!layout || !office || !shown || reveal <= 0) return;
      renderer.draw(frame, {
        layout, office, blend: shown, moving: Boolean(moving), still, theme, shapeKey, teamColorsKey, actorsVersion,
        reveal, furniture, selected, marqueeSelected, tip, actors, teamsByKey, pending, landed, drawnSheet, sheetFade, labelOf,
        onFocusObserved(focusId, focused) {
          if (focusId !== lastFocus) {
            lastFocus = focusId;
            if (focused && !targets.visible(focused)) followId = focused.id;
          }
        },
      });
    },
    nextWake(now, motionless) {
      const epoch = performance.timeOrigin + now;
      const hour = HOUR_MS - (epoch % HOUR_MS);
      if (!layoutNow()) return Infinity;
      if (reveal < 1 || (art.theme() !== null && furniture < 1)) return 0;
      for (const value of sheetFade.values()) if (value < 1) return 0;
      if (moving || landed.size || (tip.id && tip.alpha < 1) || (lastHover || lastFocus) !== tip.id) return 0;
      if (particles.busy) return 0;
      let anyActive = false;
      for (const actor of actors.values()) {
        if (isMoving(actor)) return 0;
        if (actor.person.state === 'working' || actor.person.state === 'waiting'
            || actor.person.harness
            || actor.person.emphasis === 'exception' || actor.person.emphasis === 'decision') {
          anyActive = true;
        }
      }
      const nextMinute = Math.min(hour, MINUTE_MS - (epoch % MINUTE_MS));
      // Under reduced motion or when every person on the floor is idle, sleep cleanly until the next minute (0% idle CPU).
      if (motionless || still || !anyActive) return nextMinute;
      // Beat-locked cadence: sprite typing cells and static exception/decision emphasis advance cleanly
      // on exact BEAT_MS (125 ms) boundaries without spinning 60–144 Hz repaints when nothing is in motion.
      const toBeat = BEAT_MS - (epoch % BEAT_MS) || BEAT_MS;
      return Math.min(hour, toBeat);
    },
    hit(point) { return targets.hitAt(point, actors, layoutNow())?.id ?? ''; },
    targets() {
      if (targetsDirty) rebuildTargets();
      return targets.targetList();
    },
    activate(id, source) { targets.activate(id, source, office); },
    tapFloor() {
      if (marqueeSelected.size) {
        marqueeSelected = new Set();
        ports.onMarqueeChange?.([], true);
        ports.wake();
      }
    },
    selectRect(worldRect, commit) {
      const ids = targets.hitsInRect(worldRect, actors, layoutNow());
      marqueeSelected = new Set(ids);
      ports.onMarqueeChange?.(ids, commit);
      ports.wake();
    },
    shortcut(key) { return ports.shortcut?.(key) ?? false; },
    onViewChange(zoom) { ports.onViewChange?.(zoom); },
    follow() { return targets.follow(followId, () => { followId = ''; }); },
    setStill(next) {
      still = next;
      if (!still) return;
      if (moving && target) { moving = null; shown = settledBlend(target); applyWorld(false); }
      reveal = layoutNow() ? 1 : reveal;
      furniture = art.theme() ? 1 : furniture;
      for (const url of sheetFade.keys()) sheetFade.set(url, 1);
      landed.clear();
      for (const actor of actors.values()) {
        settleActor(actor);
        if (actor.gone) { actors.delete(actor.id); drawnSheet.delete(actor.id); }
      }
      targetsDirty = true;
    },
  };

  return {
    scene,
    /** A new projection of the office; `settling` while its first reads have not all answered. */
    update(next: Office, isSettling: boolean) {
      const previousTeams = new Set((office?.teams || []).map(team => team.key));
      const firstSight = !office;
      const quiet = settling || isSettling;
      office = next;
      teamsByKey = new Map(next.teams.map(team => [team.key, team]));
      teamColorsKey = next.teams.map(team => team.color).join();
      settling = isSettling;
      for (const team of next.teams) {
        tagLabels(team.workers.map(worker => worker.name)).forEach((label, index) => labels.set(team.workers[index].id, label));
      }
      allocateTeamSlots(office, actors, slots, capacity, viewMode);
      relayout(false);
      placePeople(firstSight ? new Set(next.teams.map(team => team.key)) : previousTeams, quiet);
      for (const id of [...labels.keys()]) if (!actors.has(id)) labels.delete(id);
      syncOfficeDocuments(office, seenDocuments, pending, landed, !firstSight && !quiet && !still);
      targetsDirty = true;
      ports.wake();
    },
    setViewport(width: number, height: number) {
      if (!width || !height || (width === viewport.width && height === viewport.height)) return;
      viewport = { width, height };
      if (relayout(true) && office) placePeople(new Set(office.teams.map(team => team.key)), true);
      ports.wake();
    },
    setTheme(next: WorldTheme) {
      theme = next;
      // Everyone on the floor is redressed in the same frame as the furniture.
      art.setTheme(next, [...actors.values()].map(actor => sheetFor(actor.person, next)));
      ports.wake();
    },
    /** Plays one real report: its author carries the document to the owner's desk and walks back (or out). */
    walk(plan: WalkPlan, done: () => void, dropped?: () => void) {
      startDocumentWalk(plan, {
        isStill: () => still, layoutNow, actor: actors.get(plan.person), pending, seenDocuments, landed,
        markTargetsDirty: () => { targetsDirty = true; },
        burst: (x, y) => particles.burst(x, y),
        wake: () => ports.wake(),
      }, done, dropped);
    },
    select(id: string | null) {
      selected = id || '';
      followId = selected;
      targetsDirty = true;
      ports.wake();
    },
    clearMarquee() {
      if (!marqueeSelected.size) return;
      marqueeSelected = new Set();
      ports.onMarqueeChange?.([], true);
      ports.wake();
    },
    marqueeIds: () => [...marqueeSelected],
    /** Spawns a floating "+¥" receipt over the person's desk when real daily spend rises. */
    popWage(personId: string, deltaCny: number) {
      if (still || deltaCny < 0.01) return;
      const layout = layoutNow();
      const actor = actors.get(personId);
      if (!layout || !actor) return;
      const pose = actorPose(actor, layout, 0, true);
      if (!pose) return;
      const box = boxOf(pose);
      particles.popWage(box.x + box.w / 2, box.y - 6, `+${formatWageCny(deltaCny, true)}`);
      ports.wake();
    },
    documentCounts() {
      const { results, fan } = deskDocuments(office, pending);
      return {
        reports: results.length + fan.filter(document => document.kind === 'report').length,
        deliverables: fan.filter(document => document.kind === 'deliverable').length,
      };
    },
    isWalking: (id: string) => Boolean(actors.get(id)?.walk),
    layout: () => target,
    viewMode: (): OfficeViewMode => viewMode,
    enterRoom(key: string) { applyViewMode({ kind: 'room', key }); },
    exitRoom() { applyViewMode({ kind: 'map', floor: viewMode.kind === 'map' ? (viewMode.floor ?? 0) : 0 }); },
    setFloor(floor: number) { applyViewMode({ kind: 'map', floor }); },
    /** Read-only state for specifications and audits. */
    inspect() {
      const layout = layoutNow();
      return {
        viewMode,
        tweening: Boolean(moving), layout: target, shown: layout,
        fading: {
          zones: Object.fromEntries(shown?.zoneAlpha ?? []), pods: Object.fromEntries(shown?.podAlpha ?? []),
          decor: Object.fromEntries(shown?.decorAlpha ?? []), watchdog: shown?.watchdogAlpha ?? 1,
        },
        layers: layers.layerCounts(),
        capacity: Object.fromEntries(capacity),
        actors: [...actors.values()].map(actor => ({
          id: actor.id, team: actor.person.team, rest: actor.rest.kind, at: actor.at?.kind ?? null, walking: Boolean(actor.walk),
          alpha: actor.alpha, errand: actor.errand?.phase ?? null,
          pose: layout ? actorPose(actor, layout, 0, true) : null,
        })),
      };
    },
    dispose() {
      disposed = true;
      actors.clear();
      marqueeSelected.clear();
      layers.clear();
      targets.clear();
      renderer.clear();
      particles.clear();
      teamsByKey.clear();
    },
  };
}
export type WorldScene = ReturnType<typeof createWorldScene>;
