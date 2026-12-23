/** Hitboxes, stage targets, actor seating/walk plans, and hover/focus/selection helpers for the world scene. */
import { cameraScale, clampCamera, screenToWorld } from '../office-game/engine/camera';
import type { StageTarget } from '../office-game/engine/stage';
import { actorPose, createActor, setHome, setRest, startErrand, type Actor, type Pose, type Rest, type Transition } from './actors';
import { spriteArt } from './art';
import {
  allocateSlots, deskTagY, MAP_PREVIEW_SEATS, shelfSlots, TAG_GAP, tagStep, TROPHY_H, TROPHY_W, waitingSpots,
  type OfficeLayout, type OfficeViewMode, type Rect, type TeamShape,
} from './layout';
import { firstLine, type DeskDocument, type Office, type Person, type Team } from './model';
import { packLines, tagBox } from './life';
import { formatWageCny } from './payroll';
import { roomSignHeight } from './signs';
import { LEAD_SLOT, seatAt, type Place } from './routes';
import {
  boxOf, DOUBLE_TAP_MS, payrollWallRect,
  type HitBox, type OfficeFacility, type SceneLayerStore, type TagAnchor, type WalkPlan, type WorldScenePorts,
} from './scene-layers';

export function teamShapes(
  office: Office | null,
  capacity: ReadonlyMap<string, number>,
  viewMode: OfficeViewMode = { kind: 'map', floor: 0 },
): TeamShape[] {
  return (office?.teams || []).map(team => {
    const raw = capacity.get(team.key) ?? 0;
    const seats = viewMode.kind === 'map' ? Math.min(raw, MAP_PREVIEW_SEATS) : raw;
    return { key: team.key, kind: team.kind, seats };
  });
}

export function homeOf(team: Team, person: Person, slots: ReadonlyMap<string, Map<string, number>>): Place | null {
  if (person.role === 'watchdog') return { kind: 'watchdog' };
  if (person === team.lead) return { kind: 'seat', zone: team.key, slot: LEAD_SLOT };
  const slot = slots.get(team.key)?.get(person.id);
  return slot === undefined ? null : { kind: 'seat', zone: team.key, slot };
}

/** Desk slots and the grow-only capacity of every team: a person keeps their desk while they are on the floor,
 * leaving ones included, and a team keeps the most desks it has needed. In Map mode, preview slots 0..5 prioritize
 * already-seated preview workers and currently running workers so busy people always show in the studio preview. */
export function allocateTeamSlots(
  office: Office | null,
  actors: ReadonlyMap<string, Actor>,
  slots: Map<string, Map<string, number>>,
  capacity: Map<string, number>,
  viewMode: OfficeViewMode = { kind: 'map', floor: 0 },
) {
  if (!office) return;
  for (const team of office.teams) {
    const workerById = new Map(team.workers.map(worker => [worker.id, worker]));
    const ids = team.workers.map(worker => worker.id);
    for (const actor of actors.values()) {
      if (actor.person.team === team.key && actor.person.role === 'worker' && !actor.gone && !ids.includes(actor.id)) ids.push(actor.id);
    }
    const prev = slots.get(team.key) || new Map<string, number>();
    let next: Map<string, number>;
    if (viewMode.kind === 'map') {
      // Preserve preview slots (< MAP_PREVIEW_SEATS), then fill free preview slots with working workers first.
      const prioritized = [...ids].sort((a, b) => {
        const pa = prev.get(a);
        const pb = prev.get(b);
        const aPreview = pa !== undefined && pa < MAP_PREVIEW_SEATS ? 0 : 1;
        const bPreview = pb !== undefined && pb < MAP_PREVIEW_SEATS ? 0 : 1;
        if (aPreview !== bPreview) return aPreview - bPreview;
        const aWork = workerById.get(a)?.state === 'working' ? 0 : 1;
        const bWork = workerById.get(b)?.state === 'working' ? 0 : 1;
        return aWork - bWork;
      });
      const previewOnlyPrev = new Map<string, number>();
      for (const [id, slot] of prev) {
        if (slot < MAP_PREVIEW_SEATS) previewOnlyPrev.set(id, slot);
      }
      next = allocateSlots(previewOnlyPrev, prioritized);
    } else {
      next = allocateSlots(prev, ids);
    }
    slots.set(team.key, next);
    const needed = next.size ? Math.max(...next.values()) + 1 : 0;
    capacity.set(team.key, Math.max(capacity.get(team.key) ?? 0, needed));
  }
}

export interface PlacePeopleParams {
  office: Office | null;
  target: OfficeLayout | null;
  shownLayout: OfficeLayout | null;
  previousTeams: ReadonlySet<string>;
  quiet: boolean;
  still: boolean;
  placed: boolean;
  slots: ReadonlyMap<string, Map<string, number>>;
  waiting: Map<string, number>;
  actors: Map<string, Actor>;
  drawnSheet: Map<string, string>;
}

/** `quiet`: what changes is knowledge, not the office (first reads still settling, or the update that ends
 * them), so people fade in and out where they rest instead of walking. */
export function placeOfficePeople(params: PlacePeopleParams): { placed: boolean; waiting: Map<string, number>; updated: boolean } {
  const { office, target, shownLayout, previousTeams, quiet, still, slots, actors, drawnSheet } = params;
  if (!office || !target) return { placed: params.placed, waiting: params.waiting, updated: false };
  const layout = target;
  const firstSight = !params.placed;
  const spots = waitingSpots(layout);
  const askers = [...office.attention.decisions].sort((a, b) => a.since - b.since)
    .map(item => item.source.conversationId).filter((id): id is string => Boolean(id) && office.people.has(id!));
  // The order of questions asked together varies between reads; a spot never changes hands while its person
  // waits (no two people walking round each other to swap places), and a newcomer takes the free spot nearest
  // the door.
  const waiting = allocateSlots(params.waiting, [...new Set(askers)]);
  const present = new Set<string>();
  for (const team of office.teams) {
    const freshTeam = firstSight || !previousTeams.has(team.key);
    for (const person of [team.lead, ...team.workers]) {
      const home = homeOf(team, person, slots);
      if (!home || !seatAt(layout, home)) continue;
      present.add(person.id);
      const index = person.emphasis === 'decision' ? waiting.get(person.id) ?? -1 : -1;
      const rest: Rest = index >= 0 && index < spots.length ? { kind: 'spot', index } : { kind: 'seat' };
      // Workers walk in and out; a lead, the Router and the Watchdog arrive with their team.
      const transition: Transition = still ? 'instant' : quiet || freshTeam || person.role !== 'worker' ? 'fade' : 'walk';
      const actor = actors.get(person.id);
      if (!actor) { actors.set(person.id, createActor(person, home, rest, shownLayout ?? layout, transition)); continue; }
      actor.person = person;
      setHome(actor, home, shownLayout ?? layout, still ? 'instant' : 'walk');
      setRest(actor, rest, shownLayout ?? layout, still ? 'instant' : quiet && actor.rest.kind === 'gone' ? 'fade' : 'walk');
    }
  }
  for (const actor of actors.values()) {
    if (present.has(actor.id)) continue;
    setRest(actor, { kind: 'gone' }, shownLayout ?? layout, still ? 'instant' : quiet ? 'fade' : 'walk');
  }
  for (const [id, actor] of actors) if (actor.gone) { actors.delete(id); drawnSheet.delete(id); }
  return { placed: true, waiting, updated: true };
}

export function syncOfficeDocuments(
  office: Office | null,
  seenDocuments: Set<string>,
  pending: ReadonlySet<string>,
  landed: Map<string, number>,
  animate: boolean,
) {
  for (const document of office?.documents || []) {
    if (seenDocuments.has(document.id)) continue;
    seenDocuments.add(document.id);
    if (animate && !pending.has(document.id)) landed.set(document.id, 0);
  }
}

export function deskDocuments(office: Office | null, pending: ReadonlySet<string>): { results: DeskDocument[]; fan: DeskDocument[] } {
  const onDesk = (office?.documents || []).filter(document => !pending.has(document.id));
  const results = onDesk.filter(document => document.ref.source === 'worker-result');
  const fan = onDesk.filter(document => document.ref.source !== 'worker-result');
  return { results, fan: [...fan.filter(document => document.kind === 'report'), ...fan.filter(document => document.kind === 'deliverable')] };
}

export interface WalkExecutionContext {
  isStill(): boolean;
  layoutNow(): OfficeLayout | null;
  actor: Actor | undefined;
  pending: Set<string>;
  seenDocuments: Set<string>;
  landed: Map<string, number>;
  markTargetsDirty(): void;
  burst(x: number, y: number): void;
  wake(): void;
}

/** Plays one real report: its author carries the document to the owner's desk and walks back (or out). */
export function startDocumentWalk(
  plan: WalkPlan,
  ctx: WalkExecutionContext,
  done: () => void,
  dropped?: () => void,
) {
  ctx.pending.add(plan.document.id);
  ctx.seenDocuments.add(plan.document.id);
  const land = () => {
    ctx.pending.delete(plan.document.id);
    if (!ctx.isStill()) ctx.landed.set(plan.document.id, 0);
    ctx.markTargetsDirty();
    dropped?.();
    const currentLayout = ctx.layoutNow();
    if (!ctx.isStill() && currentLayout && currentLayout.mode === 'map') {
      ctx.burst(currentLayout.owner.desk.x + currentLayout.owner.desk.w / 2, currentLayout.owner.desk.y + 8);
    }
  };
  const layout = ctx.layoutNow();
  const started = !ctx.isStill() && ctx.actor && layout
    && startErrand(ctx.actor, { document: plan.document, leaves: plan.leaves, onDrop: land, onDone: done }, layout);
  if (!started) { land(); done(); }
  ctx.wake();
}

export interface RebuildTargetsContext {
  layout: OfficeLayout | null;
  office: Office | null;
  shapeKey: string;
  actorsVersion: number;
  actors: ReadonlyMap<string, Actor>;
  teamsByKey: ReadonlyMap<string, Team>;
  pending: ReadonlySet<string>;
  selected: string;
  labelOf(person: Person): string;
}

function hitRank(kind: HitBox['kind']): number {
  return kind === 'document' || kind === 'extra' ? 3 : kind === 'person' ? 2 : kind === 'facility' ? 1 : 0;
}

/** Manages world-space hitboxes, accessible stage targets, tag line packing, pointer activation, and camera follow. */
export function createSceneTargets(ports: WorldScenePorts, layers: SceneLayerStore) {
  const { camera, text } = ports;
  let hits: HitBox[] = [];
  let hitsById = new Map<string, HitBox>();
  let targetList: StageTarget[] = [];
  let tagLinesCache: { key: string; lines: Map<string, number> } = { key: '', lines: new Map() };
  let lastActivateId = '';
  let lastActivateAt = 0;

  /** The line each Worker's tag takes, outward from its desk row: cached by layout, zoom pixel & actor revision. */
  function tagLines(
    layout: OfficeLayout,
    pixel: number,
    shapeKey: string,
    actorsVersion: number,
    actors: ReadonlyMap<string, Actor>,
    labelOf: (person: Person) => string,
  ): Map<string, number> {
    const key = `${shapeKey}|${pixel.toFixed(4)}|${actorsVersion}`;
    if (tagLinesCache.key === key) return tagLinesCache.lines;
    const rows = new Map<string, { id: string; left: number; right: number }[]>();
    for (const actor of actors.values()) {
      const home = actor.home;
      if (home.kind !== 'seat' || home.slot < 0 || actor.rest.kind === 'gone') continue;
      const seat = seatAt(layout, home);
      if (!seat) continue;
      const w = tagBox(ports.fontFamily, labelOf(actor.person), actor.person.role !== 'worker', 0, 0, pixel).w;
      const rowKey = `${home.zone}|${seat.facing}|${seat.y}`;
      const row = rows.get(rowKey) ?? [];
      row.push({ id: actor.id, left: seat.x - w / 2, right: seat.x + w / 2 });
      rows.set(rowKey, row);
    }
    const lines = new Map<string, number>();
    for (const row of rows.values()) packLines(row, TAG_GAP * pixel).forEach((line, index) => lines.set(row[index].id, line));
    tagLinesCache = { key, lines };
    return lines;
  }

  /** Where a person's name tag goes: over the head of someone facing the viewer (pod top rows and head desks), under
   * the chair of someone with their back to the viewer, under the feet of someone standing. The
   * Watchdog's station has its own plate. `above`: the tag sits over the head, so marks go above the tag. */
  function tagAnchor(actor: Actor, pose: Pose, layout: OfficeLayout, lines: ReadonlyMap<string, number>): TagAnchor | null {
    if (actor.person.role === 'watchdog') return null;
    const pixel = 1 / cameraScale(camera);
    // The line at the owner's door is tighter than any tag, so each person there gets a line of their own.
    if (pose.kind === 'standing') return { x: pose.x, y: pose.y + 8 + (actor.at?.kind === 'spot' ? actor.at.index * tagStep(pixel) : 0), above: false };
    const seat = seatAt(layout, actor.home);
    if (!seat) return null;
    // A tag stays centred over its person on whichever line it takes, so it needs no leader; the floor plan keeps
    // room for two lines (layout.ts tagBands).
    const y = deskTagY(seat, lines.get(actor.id) ?? 0, pixel);
    if (actor.home.kind === 'seat' && actor.home.slot === LEAD_SLOT) {
      const zone = layers.zonesMap(layout).get(actor.person.team);
      // In the far overview, prefer one room name to two overlapping labels for the room and its lead.
      const tagTop = y - tagBox(ports.fontFamily, '', true, 0, 0, pixel).h / 2;
      if (zone && (tagTop - zone.banner.y) / pixel < roomSignHeight(1 / pixel) / 2 + TAG_GAP) return null;
    }
    return { x: seat.x, y, above: seat.facing === 'down' };
  }

  function rebuildTargets(ctx: RebuildTargetsContext) {
    const { layout, office, shapeKey, actorsVersion, actors, teamsByKey, pending, selected, labelOf } = ctx;
    const next: HitBox[] = [];
    if (layout && office) {
      const beat = 0;
      const lines = tagLines(layout, 1 / cameraScale(camera), shapeKey, actorsVersion, actors, labelOf);
      for (const actor of actors.values()) {
        if (actor.rest.kind === 'gone' || actor.alpha <= 0.05) continue;
        const pose = actorPose(actor, layout, beat, true);
        if (!pose) continue;
        const words = text.person(actor.person, actor.at?.kind === 'spot');
        const body = boxOf(pose);
        const anchor = tagAnchor(actor, pose, layout, lines);
        const tag = anchor ? tagBox(ports.fontFamily, labelOf(actor.person), actor.person.role !== 'worker', anchor.x, anchor.y, 1 / cameraScale(camera)) : null;
        const box = tag ? {
          x: Math.min(body.x, tag.x), y: Math.min(body.y, tag.y),
          w: Math.max(body.x + body.w, tag.x + tag.w) - Math.min(body.x, tag.x), h: Math.max(body.y + body.h, tag.y + tag.h) - Math.min(body.y, tag.y),
        } : body;
        const detailParts: string[] = [];
        if (actor.person.detail) detailParts.push(actor.person.detail);
        detailParts.push(words.state);
        const teamWage = actor.person.role === 'lead' || actor.person.role === 'router'
          ? teamsByKey.get(actor.person.team)?.wageCny : undefined;
        const wageVal = teamWage ?? actor.person.wageCny;
        if (wageVal && wageVal > 0) {
          const wStr = formatWageCny(wageVal, true);
          const sVal = (actor.person.role === 'lead' ? teamsByKey.get(actor.person.team)?.cacheSavingsCny : actor.person.cacheSavingsCny) ?? 0;
          const sStr = sVal >= 0.01 ? formatWageCny(sVal, true) : '';
          detailParts.push(text.personWageDetail ? text.personWageDetail(wStr, sStr) : sStr ? `${wStr} (-${sStr})` : wStr);
        }
        const h = actor.person.harness;
        if (h && (h.swarmsRunning + h.swarmsQueued + h.commandsRunning > 0)) {
          const swarms = h.swarmsRunning + h.swarmsQueued;
          detailParts.push(text.personHarnessDetail ? text.personHarnessDetail(swarms, h.commandsRunning)
            : [swarms ? `⚡${swarms}` : '', h.commandsRunning ? `>_${h.commandsRunning}` : ''].filter(Boolean).join(' '));
        }
        next.push({ id: actor.id, kind: 'person', ...box, label: words.label,
          detail: detailParts.join(' · '),
          data: { person: actor.id, role: actor.person.role, ...(actor.person.emphasis ? { emphasis: actor.person.emphasis } : {}) } });
      }
      if (layout.mode === 'map') {
        const { results, fan } = deskDocuments(office, pending);
        const tray = layout.owner.tray;
        const top = results[results.length - 1];
        if (top) {
          const art = spriteArt('doc-pile');
          next.push({ id: 'pile', kind: 'extra', x: tray.x + 4, y: tray.y + 6, w: art.size[0], h: art.size[1],
            label: `${text.pile(results.length)} · ${top.title}`, detail: top.title, data: { extra: 'pile', document: top.id } });
        }
        fan.forEach((document, index) => {
          next.push({ id: document.id, kind: 'document', x: tray.x + 24 + index * 15, y: tray.y + 4 + (index % 2) * 3, w: 19, h: 23,
            label: `${text.document(document.kind)} · ${document.title}`, detail: document.title, data: { document: document.id, kind: document.kind } });
        });
        const board = office.whiteboard;
        if (board) {
          const rect = layout.owner.whiteboard;
          next.push({ id: 'board', kind: 'extra', ...rect, label: text.board(board.board.done, board.board.total),
            detail: firstLine(board.board.summary), data: { extra: 'board' } });
        }
        const shelf = shelfSlots(layout.owner.shelf);
        const trophies = office.trophies.length > shelf.length ? office.trophies.slice(0, shelf.length - 1) : office.trophies;
        const more = office.trophies.length - trophies.length;
        trophies.forEach((trophy, index) => {
          const detail = more && index === trophies.length - 1 ? `${text.trophyDetail} · ${text.trophyMore(more)}` : text.trophyDetail;
          next.push({ id: trophy.id, kind: 'extra', x: shelf[index].x, y: shelf[index].y, w: TROPHY_W, h: TROPHY_H,
            label: `${text.trophy(trophy.title)} · ${detail}`, detail, data: { extra: trophy.id } });
        });
        // Per-room Map targets: mini-Kanban, crimson incident badge, and room-entry click zone.
        for (const zone of layout.zones) {
          const team = teamsByKey.get(zone.key);
          if (!team) continue;
          if (team.board?.tasks.length && zone.w >= 230) {
            const boardLabel = text.roomBoardLabel
              ? text.roomBoardLabel(team.name, team.board.done, team.board.total)
              : `${team.name} · ${text.board(team.board.done, team.board.total)}`;
            next.push({
              id: `room-board:${zone.key}`,
              kind: 'extra',
              x: zone.x + zone.w - 86,
              y: zone.y + 7,
              w: 42,
              h: 22,
              label: boardLabel,
              detail: firstLine(team.board.summary) || `${team.board.done}/${team.board.total}`,
              data: { extra: 'room-board', team: zone.key, lead: team.lead.id },
            });
          }
          const failedCount = team.failedWorkers ?? 0;
          if (failedCount > 0) {
            next.push({
              id: `room-incidents:${zone.key}`,
              kind: 'extra',
              x: zone.x + zone.w - 88,
              y: zone.y + zone.h - 28,
              w: 78,
              h: 22,
              label: text.incidentBoard ? text.incidentBoard(failedCount) : `!${failedCount}`,
              detail: team.name,
              data: { extra: 'room-incidents', team: zone.key },
            });
          }
          const roomName = team.kind === 'router' ? team.lead.name : team.name;
          const activeCount = team.workers.filter(w => w.state === 'working').length;
          const enterLabel = text.enterRoom ? text.enterRoom(roomName) : roomName;
          const roomDetails = [
            activeCount > 0 ? `${activeCount} working` : (text.restingEmpty || ''),
            team.routine > 0 ? text.routine(team.routine, team.history) : '',
            failedCount > 0 ? `!${failedCount}` : '',
          ].filter(Boolean).join(' · ');
          next.push({
            id: `room:${zone.key}`,
            kind: 'room',
            x: zone.x,
            y: zone.y,
            w: zone.w,
            h: zone.h,
            label: enterLabel,
            detail: roomDetails,
            data: { room: zone.key },
          });
        }
        // Interactive office facilities in the HQ Wing & single Company Atrium.
        const payRect = payrollWallRect(layout);
        const companyWage = formatWageCny(office.companyWageCny ?? 0);
        const companySaved = (office.companyCacheSavingsCny ?? 0) >= 0.01 ? formatWageCny(office.companyCacheSavingsCny ?? 0) : '';
        const payTitle = text.payrollBoardTitle || 'Payroll';
        const payDetail = text.payrollBoardDetail ? text.payrollBoardDetail(companyWage, companySaved) : companyWage;
        next.push({ id: 'facility:payroll', kind: 'facility', ...payRect, label: `${payTitle} · ${companyWage}`, detail: payDetail, data: { facility: 'payroll' } });

        const ownerDesk = { x: layout.owner.desk.x, y: layout.owner.desk.y - 20, w: layout.owner.desk.w, h: layout.owner.desk.h + 20 };
        const ownerDeskLabel = text.ownerDeskLabel || text.ownerPlate;
        next.push({ id: 'facility:owner-desk', kind: 'facility', ...ownerDesk, label: ownerDeskLabel, detail: text.ownerDeskDetail || '', data: { facility: 'owner-desk' } });

        const totalRoutine = office.teams.reduce((sum, team) => sum + team.routine, 0);
        const coffeeLabel = text.coffeeBarLabel || 'Coffee bar';
        next.push({ id: 'facility:coffee-bar', kind: 'facility', ...layout.bar, label: coffeeLabel,
          detail: text.coffeeBarDetail ? text.coffeeBarDetail(totalRoutine) : '', data: { facility: 'coffee-bar' } });

        const printerDecor = layout.decor.find(item => item.kind === 'printer');
        if (printerDecor) {
          next.push({ id: 'facility:printer', kind: 'facility', x: printerDecor.x - 24, y: printerDecor.y - 36, w: 48, h: 42,
            label: text.printerLabel || 'Deliverables', detail: text.printerDetail || '', data: { facility: 'printer' } });
        }
        const loungeLabel = text.loungeLabel || 'Meeting lounge';
        next.push({ id: 'facility:lounge', kind: 'facility', ...layout.lounge, label: loungeLabel,
          detail: text.loungeDetail ? text.loungeDetail(office.totalSwarms ?? 0, office.totalCommands ?? 0) : '', data: { facility: 'lounge' } });
      } else {
        // Level 2: Room Interior interactive targets (large Kanban, Wall Incident Board, Break Corner, Huddle Table, Exit Door).
        const zone = layout.zones[0];
        const team = zone ? teamsByKey.get(zone.key) : undefined;
        const extras = layout.roomExtras;
        if (zone && team && extras) {
          if (team.board?.tasks.length) {
            const boardLabel = text.roomBoardLabel
              ? text.roomBoardLabel(team.name, team.board.done, team.board.total)
              : `${team.name} · ${text.board(team.board.done, team.board.total)}`;
            next.push({
              id: `room-board:${zone.key}`,
              kind: 'extra',
              x: zone.x + zone.w - 220,
              y: zone.y + 7,
              w: 54,
              h: 26,
              label: boardLabel,
              detail: firstLine(team.board.summary) || `${team.board.done}/${team.board.total}`,
              data: { extra: 'room-board', team: zone.key, lead: team.lead.id },
            });
          }
          const failedCount = team.failedWorkers ?? 0;
          next.push({
            id: `room-incidents:${zone.key}`,
            kind: 'extra',
            ...extras.incidentBoard,
            label: failedCount > 0
              ? (text.incidentBoard ? text.incidentBoard(failedCount) : `!${failedCount}`)
              : (text.incidentBoardClean || '0 incidents'),
            detail: team.name,
            data: { extra: 'room-incidents', team: zone.key },
          });
          next.push({
            id: `room-break:${zone.key}`,
            kind: 'facility',
            ...extras.breakCorner,
            label: text.roomBreakLabel ? text.roomBreakLabel(team.name) : (text.coffeeBarLabel || 'Break corner'),
            detail: text.roomBreakDetail ? text.roomBreakDetail(team.routine) : text.routine(team.routine, team.history),
            data: { facility: 'room-break', team: zone.key },
          });
          if (extras.huddleArea) {
            next.push({
              id: `room-huddle:${zone.key}`,
              kind: 'facility',
              ...extras.huddleArea,
              label: text.loungeLabel || 'Team huddle',
              detail: text.roomIdlePrompt || '',
              data: { facility: 'room-break', team: zone.key },
            });
          }
          next.push({
            id: 'room-exit',
            kind: 'extra',
            ...extras.exitDoor,
            label: text.exitRoom || 'Back to office map',
            detail: '',
            data: { extra: 'room-exit' },
          });
        }
      }
    }
    hits = next;
    hitsById = new Map(next.map(hit => [hit.id, hit]));
    targetList = hits.map(hit => ({ id: hit.id, label: hit.label, x: hit.x, y: hit.y, width: hit.w, height: hit.h,
      current: hit.id === selected, data: hit.data }));
  }

  function liveBoxOf(hit: HitBox, actors?: ReadonlyMap<string, Actor>, layout?: OfficeLayout | null): HitBox {
    if (hit.kind !== 'person' || !actors || !layout) return hit;
    const actor = actors.get(hit.id);
    if (!actor?.walk) return hit;
    const pose = actorPose(actor, layout, 0, true);
    if (!pose) return hit;
    const body = boxOf(pose);
    return { ...hit, x: body.x, y: body.y, w: body.w, h: body.h };
  }

  function hitAt(point: { x: number; y: number }, actors?: ReadonlyMap<string, Actor>, layout?: OfficeLayout | null): HitBox | null {
    let best: HitBox | null = null;
    for (const raw of hits) {
      const hit = liveBoxOf(raw, actors, layout);
      if (point.x < hit.x || point.x > hit.x + hit.w || point.y < hit.y || point.y > hit.y + hit.h) continue;
      // Documents/trophies win over people, people win over background facilities; among ties nearer viewer wins.
      if (!best || hitRank(hit.kind) > hitRank(best.kind) || (hitRank(hit.kind) === hitRank(best.kind) && hit.y + hit.h > best.y + best.h)) best = hit;
    }
    return best;
  }

  function hitsInRect(
    worldRect: { x: number; y: number; width: number; height: number },
    actors?: ReadonlyMap<string, Actor>,
    layout?: OfficeLayout | null,
  ): string[] {
    if (worldRect.width <= 1 && worldRect.height <= 1) return [];
    const rx1 = worldRect.x, ry1 = worldRect.y, rx2 = rx1 + worldRect.width, ry2 = ry1 + worldRect.height;
    const picked: string[] = [];
    for (const raw of hits) {
      if (raw.kind !== 'person') continue;
      const hit = liveBoxOf(raw, actors, layout);
      if (hit.x < rx2 && hit.x + hit.w > rx1 && hit.y < ry2 && hit.y + hit.h > ry1) picked.push(hit.id);
    }
    return picked;
  }

  /** True when a box lies inside the frame the camera shows (insets excluded). */
  function visible(box: Rect): boolean {
    const topLeft = screenToWorld(camera, { x: camera.insets.left, y: camera.insets.top });
    const bottomRight = screenToWorld(camera, { x: camera.viewWidth - camera.insets.right, y: camera.viewHeight - camera.insets.bottom });
    return box.x >= topLeft.x && box.y >= topLeft.y && box.x + box.w <= bottomRight.x && box.y + box.h <= bottomRight.y;
  }

  function activate(id: string, source: 'pointer' | 'keyboard', office: Office | null) {
    const hit = hitsById.get(id);
    if (!hit || !office) return;
    if (hit.kind === 'person') {
      const nowTs = performance.now();
      const isDouble = source === 'pointer' && lastActivateId === id && (nowTs - lastActivateAt) <= DOUBLE_TAP_MS;
      lastActivateId = id;
      lastActivateAt = nowTs;
      ports.open({ kind: 'person', id, ...(isDouble ? { mode: 'chat' } : {}) });
    } else if (hit.kind === 'room' && hit.data.room) {
      ports.open({ kind: 'room', key: hit.data.room });
    } else if (id === 'room-exit') {
      ports.open({ kind: 'room-exit' });
    } else if (id.startsWith('room-incidents:') && hit.data.team) {
      ports.open({ kind: 'room-incidents', key: hit.data.team });
    } else if ((id.startsWith('room-break:') || id.startsWith('room-huddle:')) && hit.data.team) {
      ports.open({ kind: 'room-break', key: hit.data.team });
    } else if (hit.kind === 'facility') {
      ports.open({ kind: 'facility', facility: hit.data.facility as OfficeFacility });
    } else if (hit.kind === 'document') ports.open({ kind: 'document', id });
    else if (id === 'pile') ports.open({ kind: 'document', id: hit.data.document });
    else if (id === 'board' && office.whiteboard) ports.open({ kind: 'person', id: office.whiteboard.owner, mode: 'board' });
    else if (id.startsWith('room-board:') && hit.data.lead) ports.open({ kind: 'person', id: hit.data.lead, mode: 'board' });
    else ports.open({ kind: 'document', id });
  }

  function follow(followId: string, clearFollow: () => void): { x: number; y: number } | undefined {
    if (!followId) return undefined;
    const hit = hitsById.get(followId);
    if (!hit) { clearFollow(); return undefined; }
    const goal = { x: hit.x + hit.w / 2, y: hit.y + hit.h / 2 };
    const probe = clampCamera({ ...camera, insets: { ...camera.insets }, x: goal.x, y: goal.y });
    if (Math.abs(probe.x - camera.x) + Math.abs(probe.y - camera.y) < 1) { clearFollow(); return undefined; }
    return goal;
  }

  return {
    tagLines,
    tagAnchor,
    rebuildTargets,
    hitAt,
    hitsInRect,
    hitById: (id: string, actors?: ReadonlyMap<string, Actor>, layout?: OfficeLayout | null) => {
      const hit = hitsById.get(id);
      return hit ? liveBoxOf(hit, actors, layout) : undefined;
    },
    targetList: () => targetList,
    visible,
    activate,
    follow,
    clear() {
      hits = [];
      hitsById.clear();
      targetList = [];
      tagLinesCache = { key: '', lines: new Map() };
    },
  };
}

export type SceneTargets = ReturnType<typeof createSceneTargets>;
