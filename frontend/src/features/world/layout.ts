/** Tofu office floor plan: two-level architectural geometry in scene units (CSS pixels at scale 1).
 *
 * Level 1 (`mode: 'map'`): Company Campus / Floor Map.
 * - Top HQ Executive Wing: Owner's glass office (left), Global Router studio (center-left when present),
 *   and ONE single Company Atrium terrace (right) hosting the three real interactive facilities
 *   (Collaboration Lounge, Print & Delivery Hub, Coffee Bar). Zero procedural furniture tiling.
 * - Main Executive Corridor: holds the Owner's waiting decision line and courier delivery routes.
 * - Project Studios Wing: uniform architectural room modules (MAP_ROOM_W × MAP_ROOM_H) arranged in a
 *   crisp grid (paginated by floor when a company exceeds MAP_ROOMS_PER_FLOOR projects so people never
 *   shrink into ants). Active rooms display up to MAP_PREVIEW_SEATS (6) active workers in one compact
 *   3-column preview pod; quiet rooms stay calm and uncluttered.
 * - Bottom Entrance Lobby: compact entrance mat and Watchdog security station.
 *
 * Level 2 (`mode: 'room'`): Independent Project Studio Interior.
 * - One full-scale dedicated studio for the chosen team: back-wall plaque, live Kanban board, Wall
 *   Incident Board (for unreviewed failed workers), wall clock, Lead head desk, ONE cozy team break
 *   corner, and full-size 8-seat workstation pods for every active worker (or one central huddle table
 *   when idle). Its doorway is the room's entrance/exit back to the Company Map.
 *
 * Entry points: fitOffice, layoutOffice, allocateSlots, waitingSpots, shelfSlots, corridorBelow, bottomLane. */
import { CELL } from './assets/manifest.generated';
import { stableHash } from './hash';

export interface Point { x: number; y: number }
export interface Rect { x: number; y: number; w: number; h: number }
export type Facing = 'down' | 'up';

/** A desk place. (x, y) is the chair centre; `cut` is the screen line where a seated body disappears
 * behind its desk (facing down) or chair back (facing up); `stand` is where its person steps out to walk. */
export interface Seat { x: number; y: number; facing: Facing; cut: number; stand: Point; desk: Rect; screen: Rect }
export interface Pod { x: number; y: number; w: number; h: number; columns: number }
export interface ZoneLayout {
  key: string; x: number; y: number; w: number; h: number; row: number;
  banner: Point; lead: Seat; pods: Pod[]; seats: Seat[]; routine: Point;
}

/** Furniture drawn from the art atlas at its anchor point (`x`, `y`), or drawn in code from its top-left corner
 * and size (`w`, `h`; diorama.ts drawPiece). */
export type DecorKind = 'plant' | 'tall-plant' | 'cooler' | 'printer' | 'meeting'
  | 'shelf' | 'cabinet' | 'sofa' | 'armchair' | 'table' | 'round-table' | 'bench' | 'lamp' | 'rug' | 'credenza';

export interface DecorItem { key: string; kind: DecorKind; x: number; y: number; w?: number; h?: number; variant: number }
export interface CommonsArea extends Rect { key: string }

export type OfficeViewMode =
  | { kind: 'map'; floor?: number }
  | { kind: 'room'; key: string };

export interface RoomExtras {
  exitDoor: Rect;
  incidentBoard: Rect;
  breakCorner: Rect;
  huddleArea: Rect | null;
}

export interface OfficeLayout {
  mode: 'map' | 'room';
  floor: number;
  floors: number;
  roomKey: string | null;
  width: number;
  height: number;
  wall: number;
  owner: { room: Rect; desk: Rect; chair: Point; door: Point; drop: Point; tray: Rect; whiteboard: Rect; shelf: Rect };
  atrium: Rect | null;
  zones: ZoneLayout[];
  watchdog: { station: Rect; seat: Seat } | null;
  entrance: Point;
  lounge: Rect;
  bar: Rect;
  roomExtras: RoomExtras | null;
  spine: number;
  corridors: number[];
  decor: DecorItem[];
  commons: CommonsArea[];
}

export interface TeamShape { key: string; seats: number; kind: 'router' | 'project' | 'watchdog' }

export const WALL = 84;
export const MARGIN = 36;
export const SEAT_PITCH = 70;
export const POD_COLUMNS = 4;
export const DESK_W = 56;
export const DESK_D = 28;
const POD_PAD = 10;
const AISLE = 18;
const CHAIR_ROW = 32;
const DIVIDER = 6;
const POD_GAP = 24;
export const POD_W = POD_COLUMNS * SEAT_PITCH + POD_PAD * 2;
export const SEATS_PER_POD = POD_COLUMNS * 2;
export const POD_H = AISLE + CHAIR_ROW + DESK_D + DIVIDER + DESK_D + CHAIR_ROW + AISLE;

/** Map-mode uniform project studio module geometry (3-column compact preview pod = 6 active preview seats). */
export const MAP_PREVIEW_COLS = 3;
export const MAP_PREVIEW_SEATS = MAP_PREVIEW_COLS * 2;
export const MAP_POD_W = MAP_PREVIEW_COLS * SEAT_PITCH + POD_PAD * 2;
export const MAP_POD_H = 148;
export const MAP_ROOM_W = 376;
export const MAP_ROOM_H = 342;
export const MAP_ROOMS_PER_FLOOR = 12;

const ZONE_PAD = 22;
const ROOM_GAP = 24;
const CORRIDOR = 42;
const HQ_CORRIDOR = 64;
const HEAD_H = 164;
const LEAD_DESK_Y = 92;
const LEAD_DESK_H = 32;
const MAP_LEAD_DESK_Y = 74;
const MAP_POD_TOP = 148;

/** Desk tags: room-interior plans reserve bands around stacked pods for tags at fit zoom. */
export const TAG_FONT = 8.5;
export const TAG_MIN_PX = 11;
export const TAG_PILL = 12;
export const TAG_LEAD_PILL = 14;
export const TAG_GAP = 4;
export const ROOM_CLOCK = { fromRight: 24, fromTop: 18, radius: 9 } as const;
export const tagUnit = (pixel: number) => Math.max(TAG_FONT, TAG_MIN_PX * pixel) / TAG_FONT;
export const tagStep = (pixel: number) => TAG_LEAD_PILL * tagUnit(pixel) + 1.5;

export function deskTagY(seat: Seat, line: number, pixel: number): number {
  const outward = line * tagStep(pixel);
  const half = ((seat.desk.w > DESK_W ? TAG_LEAD_PILL : TAG_PILL) * tagUnit(pixel)) / 2;
  if (seat.facing === 'down') return seat.cut - CELL.h * SEATED_SHOWN - half - 2 - (seat.desk.w > DESK_W ? 0 : outward);
  return seat.y + 16 + half + outward;
}

const UNIT_POD_SEATS = podSeats({ x: 0, y: 0, w: POD_W, h: POD_H, columns: 1 });
const UNIT_POD_FRONT = UNIT_POD_SEATS.find(seat => seat.facing === 'down')!;
const UNIT_POD_BACK = UNIT_POD_SEATS.find(seat => seat.facing === 'up')!;

interface TagBands { head: number; stack: number; foot: number }
function tagBands(scale: number): TagBands {
  const safeScale = Number.isFinite(scale) && scale > 0
    ? Math.max(scale, MIN_READABLE_SCALE)
    : 1;
  const pixel = 1 / safeScale;
  const half = (TAG_PILL * tagUnit(pixel)) / 2, clear = TAG_GAP * pixel;
  const over = half + clear - deskTagY(UNIT_POD_FRONT, 1, pixel);
  const under = deskTagY(UNIT_POD_BACK, 1, pixel) + half + clear - POD_H;
  return {
    head: Math.max(HEAD_H, LEAD_DESK_Y + LEAD_DESK_H + over),
    stack: Math.max(POD_GAP, over + under),
    foot: Math.max(ZONE_PAD + 8, under),
  };
}

export const OFFICE_W = 318;
export const OFFICE_H = 248;
const BOTTOM_H = 166;
const ROOM_BOTTOM_H = 104;
export const BOARD_GRID = { columns: 4, rows: 3 } as const;
export const SHELF_PLANKS = [24, 52] as const;
export const TROPHY_W = 10;
export const TROPHY_H = 14;
const TROPHY_PITCH = 14;
const WAIT_PITCH = 34;
const WAIT_GAP = 24;
export const SEATED_SHOWN = 0.58;
export const PERSON_H = 52;

/** Minimum canonical width for an office scene; narrower viewports scale down proportionally. */
export const MIN_WIDTH = 1280;
/** Readable scale floor derived from character height and minimum desk-tag font size. */
export const MIN_READABLE_SCALE = TAG_MIN_PX / PERSON_H;
const MAX_SCENE_EXTENT = 8_192;
const MAX_VIEWPORT_HEIGHT = 4_320;
const BISECT_MAX_STEPS = 53;

function sanitizeViewportWidth(viewportWidth: number): number {
  if (!Number.isFinite(viewportWidth) || viewportWidth <= 0) return MIN_WIDTH;
  return Math.min(viewportWidth, MAX_SCENE_EXTENT);
}

function sanitizeViewportHeight(viewportHeight: number): number {
  if (!Number.isFinite(viewportHeight) || viewportHeight <= 0) return 0;
  return Math.min(viewportHeight, MAX_VIEWPORT_HEIGHT);
}

export function sceneScale(viewportWidth: number): number {
  const safeWidth = sanitizeViewportWidth(viewportWidth);
  return Math.min(1, safeWidth / MIN_WIDTH);
}

/** The low partition between a pod's two facing desk rows (works for both 162u studio pods and 148u map pods). */
export function podDivider(pod: Pod): number {
  return pod.y + (pod.h - DIVIDER) / 2;
}

function podSeats(pod: Pod): Seat[] {
  const seats: Seat[] = [];
  const divider = podDivider(pod);
  const topDesk = divider - DESK_D;
  const bottomDesk = divider + DIVIDER;
  const aisle = Math.max(8, (pod.h - DIVIDER - DESK_D * 2 - CHAIR_ROW * 2) / 2);
  for (let column = 0; column < pod.columns; column += 1) {
    const x = pod.x + POD_PAD + SEAT_PITCH * (column + 0.5);
    const desk = { x: x - DESK_W / 2, y: topDesk, w: DESK_W, h: DESK_D };
    seats.push({
      x, y: topDesk - CHAIR_ROW / 2, facing: 'down', cut: topDesk + 3,
      stand: { x, y: pod.y + aisle / 2 },
      desk, screen: { x: x + 8, y: topDesk + 2, w: 16, h: 9 },
    });
  }
  for (let column = 0; column < pod.columns; column += 1) {
    const x = pod.x + POD_PAD + SEAT_PITCH * (column + 0.5);
    const desk = { x: x - DESK_W / 2, y: bottomDesk, w: DESK_W, h: DESK_D };
    const chair = bottomDesk + DESK_D + CHAIR_ROW / 2;
    seats.push({
      x, y: chair, facing: 'up', cut: chair - 4,
      stand: { x, y: pod.y + pod.h - aisle / 2 },
      desk, screen: { x: x - 12, y: bottomDesk - 9, w: 24, h: 15 },
    });
  }
  return seats;
}

function fullPodCount(seats: number): number {
  const n = Number.isFinite(seats) && seats > 0 ? Math.floor(seats) : 0;
  return Math.ceil(n / SEATS_PER_POD);
}

/** How many project room columns a floor holds for a given project count on this floor. */
function mapColumns(projectCount: number): number {
  if (projectCount <= 0) return 4;
  if (projectCount <= 12) return 4;
  return 5;
}

/** How many floors a project list spans (<= 15 projects fit on 1F; > 15 paginate cleanly at MAP_ROOMS_PER_FLOOR). */
export function mapFloorCount(projectCount: number): number {
  if (projectCount <= 15) return 1;
  return Math.max(1, Math.ceil(projectCount / MAP_ROOMS_PER_FLOOR));
}

function projectSliceForFloor<T>(projects: ReadonlyArray<T>, requestedFloor: number): { floor: number; floors: number; items: T[] } {
  const floors = mapFloorCount(projects.length);
  const floor = Math.max(0, Math.min(floors - 1, Math.trunc(requestedFloor || 0)));
  if (floors === 1) return { floor: 0, floors: 1, items: [...projects] };
  const start = floor * MAP_ROOMS_PER_FLOOR;
  return { floor, floors, items: projects.slice(start, start + MAP_ROOMS_PER_FLOOR) };
}

/** Build one uniform Map-mode room module (either a Project Studio or the HQ Global Router room). */
function buildMapZone(key: string, x: number, y: number, w: number, h: number, row: number, activeSeats: number): ZoneLayout {
  const leadX = x + w / 2;
  const leadDeskY = y + MAP_LEAD_DESK_Y;
  const leadDesk = { x: leadX - 46, y: leadDeskY, w: 92, h: LEAD_DESK_H };
  const lead: Seat = {
    x: leadX, y: leadDeskY - 14, facing: 'down', cut: leadDesk.y + 3,
    stand: { x: leadX, y: leadDeskY + LEAD_DESK_H + 10 },
    desk: leadDesk, screen: { x: leadX + 14, y: leadDesk.y + 2, w: 20, h: 10 },
  };
  const pods: Pod[] = [];
  if (activeSeats > 0) {
    const podX = Math.round(x + Math.max(36, (w - MAP_POD_W) / 2 + 8));
    const podY = y + MAP_POD_TOP;
    pods.push({ x: podX, y: podY, w: MAP_POD_W, h: MAP_POD_H, columns: MAP_PREVIEW_COLS });
  }
  return {
    key, x, y, w, h, row,
    banner: { x: x + 14, y: y + ROOM_CLOCK.fromTop + 2 },
    lead,
    pods,
    seats: pods.flatMap(podSeats),
    routine: { x: x + w - 14, y: y + 16 },
  };
}

/** Build the dedicated Level-2 Project Studio Interior for a single team. */
function buildRoomInteriorLayout(
  team: TeamShape,
  safeViewportWidth: number,
  safeViewportHeight: number,
  effectiveScale: number,
): OfficeLayout {
  const floorTop = WALL + 18;
  const bands = tagBands(effectiveScale);
  const podsNeeded = fullPodCount(team.seats);
  const podCols = podsNeeded === 0 ? 0 : podsNeeded <= 3 ? podsNeeded : podsNeeded <= 12 ? 3 : 4;
  const podRows = podCols > 0 ? Math.ceil(podsNeeded / podCols) : 0;

  const podsSpanW = podCols > 0 ? podCols * POD_W + (podCols - 1) * POD_GAP : 0;
  const minRoomW = Math.max(1140, podsSpanW + ZONE_PAD * 2 + 64);
  const viewportRoomW = Math.max(MIN_WIDTH, Math.round(safeViewportWidth / effectiveScale)) - MARGIN * 2;
  const roomW = Math.min(MAX_SCENE_EXTENT - MARGIN * 2, Math.max(minRoomW, Math.min(viewportRoomW, 1380)));
  const width = roomW + MARGIN * 2;

  const contentH = podRows > 0
    ? bands.head + podRows * POD_H + (podRows - 1) * bands.stack + bands.foot + 26
    : 430;
  const targetHeight = safeViewportHeight > 0
    ? Math.min(MAX_VIEWPORT_HEIGHT, Math.floor(safeViewportHeight / effectiveScale))
    : 0;
  const naturalHeight = floorTop + contentH + ROOM_BOTTOM_H + 12;
  const extraH = targetHeight > naturalHeight ? Math.min(180, targetHeight - naturalHeight) : 0;
  const roomH = contentH + extraH;
  const height = floorTop + roomH + ROOM_BOTTOM_H + 12;

  const roomX = MARGIN;
  const roomY = floorTop;
  const pods: Pod[] = [];
  if (podCols > 0) {
    const startX = Math.round(roomX + Math.max(44, (roomW - podsSpanW) / 2 + 12));
    for (let index = 0; index < podsNeeded; index += 1) {
      const col = index % podCols;
      const line = Math.floor(index / podCols);
      pods.push({
        x: startX + col * (POD_W + POD_GAP),
        y: roomY + bands.head + line * (POD_H + bands.stack),
        w: POD_W,
        h: POD_H,
        columns: POD_COLUMNS,
      });
    }
  }

  const leadX = roomX + roomW / 2;
  const leadDesk = { x: leadX - 46, y: roomY + LEAD_DESK_Y, w: 92, h: LEAD_DESK_H };
  const lead: Seat = {
    x: leadX, y: roomY + 78, facing: 'down', cut: leadDesk.y + 3,
    stand: { x: leadX, y: roomY + HEAD_H - 12 },
    desk: leadDesk, screen: { x: leadX + 14, y: leadDesk.y + 2, w: 20, h: 10 },
  };
  const zone: ZoneLayout = {
    key: team.key, x: roomX, y: roomY, w: roomW, h: roomH, row: 0,
    banner: { x: roomX + 18, y: roomY + ROOM_CLOCK.fromTop + 2 },
    lead, pods, seats: pods.flatMap(podSeats),
    routine: { x: roomX + roomW - 18, y: roomY + 16 },
  };

  const exitDoor: Rect = { x: roomX + 6, y: roomY + roomH - 22, w: 124, h: 30 };
  const incidentBoard: Rect = { x: roomX + roomW - 156, y: roomY + 7, w: 108, h: 26 };
  const breakCorner: Rect = { x: roomX + roomW - 224, y: roomY + 48, w: 200, h: 104 };
  const huddleArea: Rect | null = podsNeeded === 0
    ? { x: Math.round(roomX + (roomW - 330) / 2), y: roomY + 216, w: 330, h: 132 }
    : null;

  const entrance: Point = { x: roomX + 20, y: Math.min(height - 54, roomY + roomH + 34) };
  const corridorY = roomY + roomH + HQ_CORRIDOR / 2;
  const decor: DecorItem[] = [
    { key: 'room-plant-left', kind: 'tall-plant', x: roomX - 18, y: roomY + roomH - 10, variant: 0 },
    { key: 'room-plant-right', kind: 'tall-plant', x: roomX + roomW + 18, y: roomY + roomH - 10, variant: 2 },
  ];

  // Off-stage owner placeholder keeps OfficeLayout fields non-null; paint/scene/routes gate on layout.mode === 'map'.
  const ownerRoom = { x: MARGIN, y: floorTop, w: OFFICE_W, h: OFFICE_H };
  const ownerDesk = { x: ownerRoom.x + ownerRoom.w / 2 - 70, y: ownerRoom.y + 92, w: 140, h: 44 };
  const owner = {
    room: ownerRoom, desk: ownerDesk,
    chair: { x: ownerDesk.x + ownerDesk.w / 2, y: ownerDesk.y - 14 },
    door: { x: ownerRoom.x + ownerRoom.w - 54, y: ownerRoom.y + ownerRoom.h },
    drop: { x: ownerDesk.x + ownerDesk.w / 2, y: ownerDesk.y + ownerDesk.h + 26 },
    tray: { x: ownerDesk.x + 10, y: ownerDesk.y + 6, w: ownerDesk.w - 20, h: ownerDesk.h - 12 },
    whiteboard: { x: ownerRoom.x + ownerRoom.w - 110, y: ownerRoom.y + 4, w: 96, h: 64 },
    shelf: { x: ownerRoom.x + 14, y: ownerRoom.y + 2, w: 120, h: 56 },
  };

  return {
    mode: 'room',
    floor: 0,
    floors: 1,
    roomKey: team.key,
    width,
    height,
    wall: WALL,
    owner,
    atrium: null,
    zones: [zone],
    watchdog: null,
    entrance,
    lounge: huddleArea ?? { x: 0, y: 0, w: 0, h: 0 },
    bar: breakCorner,
    roomExtras: { exitDoor, incidentBoard, breakCorner, huddleArea },
    spine: MARGIN / 2,
    corridors: [corridorY],
    decor,
    commons: [],
  };
}

/** Compute the exact architectural map dimensions (before fitting viewport spare height) for scale selection. */
function mapNaturalDimensions(teams: ReadonlyArray<TeamShape>, requestedFloor: number): {
  width: number; height: number; cols: number; rows: number; floor: number; floors: number;
  hasRouter: boolean; routerHasSeats: boolean;
} {
  const router = teams.find(team => team.kind === 'router') ?? null;
  const projects = teams.filter(team => team.kind === 'project');
  const slice = projectSliceForFloor(projects, requestedFloor);
  const cols = mapColumns(slice.items.length);
  const rows = Math.ceil(slice.items.length / cols);
  const gridWidth = MARGIN * 2 + cols * MAP_ROOM_W + (cols - 1) * ROOM_GAP;
  const width = Math.min(MAX_SCENE_EXTENT, Math.max(MIN_WIDTH, gridWidth));
  const floorTop = WALL + 18;
  const routerHasSeats = Boolean(router && router.seats > 0);
  const hqBottom = floorTop + Math.max(OFFICE_H, routerHasSeats ? MAP_ROOM_H : OFFICE_H);
  const projectsStart = hqBottom + HQ_CORRIDOR;
  const projectsBottom = rows > 0
    ? projectsStart + rows * MAP_ROOM_H + (rows - 1) * CORRIDOR
    : hqBottom;
  const height = projectsBottom + CORRIDOR + BOTTOM_H + 14;
  return {
    width, height, cols, rows, floor: slice.floor, floors: slice.floors,
    hasRouter: Boolean(router), routerHasSeats,
  };
}

/** Fit either the Company Campus Map (`map`) or a single Project Studio Interior (`room`) to the viewport.
 * Enforces MIN_READABLE_SCALE so characters and room plaques never shrink into unreadable dots. */
export function fitOffice(
  viewportWidth: number,
  viewportHeight: number,
  teams: ReadonlyArray<TeamShape>,
  viewMode: OfficeViewMode = { kind: 'map', floor: 0 },
): { scale: number; layout: OfficeLayout } {
  const safeWidth = sanitizeViewportWidth(viewportWidth);
  const safeHeight = sanitizeViewportHeight(viewportHeight);
  const low = sceneScale(safeWidth);
  const high = safeWidth / MIN_WIDTH;
  const minScale = Math.min(low, MIN_READABLE_SCALE);

  if (viewMode.kind === 'room') {
    const targetTeam = teams.find(team => team.key === viewMode.key);
    if (targetTeam && targetTeam.kind !== 'watchdog') {
      const screenHeightAt = (scale: number): number => {
        const eff = Math.max(scale, MIN_READABLE_SCALE);
        const probes = buildRoomInteriorLayout(targetTeam, safeWidth, 0, eff);
        return probes.height * scale;
      };
      const fits = (scale: number) => safeHeight <= 0 || (screenHeightAt(scale) <= safeHeight
        && buildRoomInteriorLayout(targetTeam, safeWidth, 0, Math.max(scale, MIN_READABLE_SCALE)).width * scale <= safeWidth + 0.5);
      let best = low;
      if (safeHeight > 0) {
        if (fits(low)) {
          if (high > low) {
            if (fits(high)) best = high;
            else {
              let lo = low, hi = high;
              for (let step = 0; step < BISECT_MAX_STEPS && (hi - lo) * safeWidth > 1; step += 1) {
                const mid = (lo + hi) / 2;
                if (mid <= lo || mid >= hi) break;
                if (fits(mid)) lo = mid; else hi = mid;
              }
              best = lo;
            }
          }
        } else if (minScale < low) {
          let lo = minScale, hi = low;
          if (fits(minScale)) {
            for (let step = 0; step < BISECT_MAX_STEPS && (hi - lo) * safeWidth > 1; step += 1) {
              const mid = (lo + hi) / 2;
              if (mid <= lo || mid >= hi) break;
              if (fits(mid)) lo = mid; else hi = mid;
            }
            best = lo;
          } else {
            best = Math.max(minScale, Math.min(low, safeWidth / 1280));
          }
        }
      }
      const layout = layoutOffice(safeWidth, teams, safeHeight, best, viewMode);
      return { scale: best, layout };
    }
  }

  // Level 1: Company Campus Map — deterministic O(1) architectural fit bounded by MIN_READABLE_SCALE.
  const natural = mapNaturalDimensions(teams, viewMode.kind === 'map' ? (viewMode.floor ?? 0) : 0);
  let best = Math.min(1, safeWidth / natural.width);
  if (safeHeight > 0) {
    const byWidth = safeWidth / natural.width;
    const byHeight = safeHeight / natural.height;
    best = Math.min(high, byWidth, byHeight);
  }
  best = Math.max(minScale, best);
  const layout = layoutOffice(safeWidth, teams, safeHeight, best, { kind: 'map', floor: natural.floor });
  return { scale: best, layout };
}

/** Desks keep their slot while their person stays; a newcomer takes the lowest free slot. */
export function allocateSlots(previous: ReadonlyMap<string, number>, ids: ReadonlyArray<string>): Map<string, number> {
  const next = new Map<string, number>();
  const taken = new Set<number>();
  for (const id of ids) {
    const slot = previous.get(id);
    if (slot !== undefined) { next.set(id, slot); taken.add(slot); }
  }
  let free = 0;
  for (const id of ids) {
    if (next.has(id)) continue;
    while (taken.has(free)) free += 1;
    next.set(id, free); taken.add(free);
  }
  return next;
}

/** Build the complete OfficeLayout for either Map mode or Room Interior mode. */
export function layoutOffice(
  viewportWidth: number,
  teams: ReadonlyArray<TeamShape>,
  viewportHeight = 0,
  scale = sceneScale(viewportWidth),
  viewMode: OfficeViewMode = { kind: 'map', floor: 0 },
): OfficeLayout {
  const safeViewportWidth = sanitizeViewportWidth(viewportWidth);
  const safeViewportHeight = sanitizeViewportHeight(viewportHeight);
  const effectiveScale = Number.isFinite(scale) && scale > 0
    ? Math.max(scale, MIN_READABLE_SCALE)
    : Math.max(sceneScale(safeViewportWidth), MIN_READABLE_SCALE);

  if (viewMode.kind === 'room') {
    const targetTeam = teams.find(team => team.key === viewMode.key);
    if (targetTeam && targetTeam.kind !== 'watchdog') {
      return buildRoomInteriorLayout(targetTeam, safeViewportWidth, safeViewportHeight, effectiveScale);
    }
  }

  // Level 1: Company Campus / Floor Map
  const requestedFloor = viewMode.kind === 'map' ? (viewMode.floor ?? 0) : 0;
  const router = teams.find(team => team.kind === 'router') ?? null;
  const projects = teams.filter(team => team.kind === 'project');
  const slice = projectSliceForFloor(projects, requestedFloor);
  const cols = mapColumns(slice.items.length);
  const rows = Math.ceil(slice.items.length / cols);

  const natural = mapNaturalDimensions(teams, slice.floor);
  const width = natural.width;
  const floorTop = WALL + 18;

  // Top HQ Executive Wing: Owner's Office + Global Router Studio + Single Company Atrium Terrace.
  const room = { x: MARGIN, y: floorTop, w: OFFICE_W, h: OFFICE_H };
  const desk = { x: room.x + room.w / 2 - 70, y: room.y + 92, w: 140, h: 44 };
  const door = { x: room.x + room.w - 54, y: room.y + room.h };
  const owner = {
    room, desk,
    chair: { x: desk.x + desk.w / 2, y: desk.y - 14 },
    door,
    drop: { x: desk.x + desk.w / 2, y: desk.y + desk.h + 26 },
    tray: { x: desk.x + 10, y: desk.y + 6, w: desk.w - 20, h: desk.h - 12 },
    whiteboard: { x: room.x + room.w - 110, y: room.y + 4, w: 96, h: 64 },
    shelf: { x: room.x + 14, y: room.y + 2, w: 120, h: 56 },
  };

  const zones: ZoneLayout[] = [];
  let hqRight = room.x + room.w;
  let hqBottom = room.y + room.h;
  if (router) {
    const routerW = MAP_ROOM_W;
    const routerH = router.seats > 0 ? MAP_ROOM_H : OFFICE_H;
    const routerX = hqRight + ROOM_GAP;
    zones.push(buildMapZone(router.key, routerX, floorTop, routerW, routerH, 0, router.seats));
    hqRight = routerX + routerW;
    hqBottom = Math.max(hqBottom, floorTop + routerH);
  }

  // Single Company Atrium Terrace right of Owner / Router: holds the ONE Lounge, ONE Print Hub, ONE Coffee Bar.
  const atriumX = hqRight + ROOM_GAP;
  const atriumW = Math.max(360, width - MARGIN - atriumX);
  const atrium: Rect = { x: atriumX, y: floorTop, w: atriumW, h: OFFICE_H };
  const decor: DecorItem[] = [];

  let lounge: Rect;
  let bar: Rect;
  let printerPos: Point;
  let coolerPos: Point;
  if (atrium.w >= 680) {
    lounge = { x: atrium.x + 18, y: atrium.y + 66, w: 330, h: 132 };
    bar = { x: atrium.x + atrium.w - 284, y: atrium.y + 72, w: 260, h: 70 };
    const midLeft = lounge.x + lounge.w;
    const midRight = bar.x;
    printerPos = { x: Math.round((midLeft + midRight) / 2), y: atrium.y + 150 };
    coolerPos = { x: atrium.x + atrium.w - 22, y: atrium.y + 196 };
    decor.push({ key: 'atrium:lamp', kind: 'lamp', x: bar.x + 10, y: atrium.y + 184, w: 14, h: 14, variant: 0 });
  } else {
    bar = { x: atrium.x + 16, y: atrium.y + 18, w: 260, h: 70 };
    printerPos = { x: atrium.x + atrium.w - 72, y: atrium.y + 74 };
    coolerPos = { x: atrium.x + atrium.w - 24, y: atrium.y + 80 };
    lounge = { x: atrium.x + Math.max(12, Math.round((atrium.w - 330) / 2)), y: atrium.y + 104, w: 330, h: 132 };
    decor.push({ key: 'atrium:lamp', kind: 'lamp', x: atrium.x + 16, y: atrium.y + 198, w: 14, h: 14, variant: 0 });
  }
  decor.push({ key: 'printer', kind: 'printer', x: printerPos.x, y: printerPos.y, variant: 0 });
  decor.push({ key: 'cooler', kind: 'cooler', x: coolerPos.x, y: coolerPos.y, variant: 0 });
  decor.push({ key: 'atrium:plant-left', kind: 'tall-plant', x: atrium.x + 16, y: atrium.y + 46, variant: 0 });
  decor.push({ key: 'atrium:plant-right', kind: 'plant', x: atrium.x + atrium.w - 18, y: atrium.y + 42, variant: 2 });

  // Executive corridor directly below HQ Wing (clear of Owner's door waiting queue).
  const corridors: number[] = [hqBottom + HQ_CORRIDOR / 2];
  const projectsStartY = hqBottom + HQ_CORRIDOR;

  // Project Studios Wing: crisp grid of uniform MAP_ROOM_W × MAP_ROOM_H studio rooms.
  const gridSpanW = cols * MAP_ROOM_W + (cols - 1) * ROOM_GAP;
  const gridLeft = Math.round((width - gridSpanW) / 2);
  let lastRowBottom = hqBottom;
  for (let rowIdx = 0; rowIdx < rows; rowIdx += 1) {
    const rowY = projectsStartY + rowIdx * (MAP_ROOM_H + CORRIDOR);
    const rowTeams = slice.items.slice(rowIdx * cols, (rowIdx + 1) * cols);
    rowTeams.forEach((team, colIdx) => {
      const rx = gridLeft + colIdx * (MAP_ROOM_W + ROOM_GAP);
      zones.push(buildMapZone(team.key, rx, rowY, MAP_ROOM_W, MAP_ROOM_H, rowIdx + 1, team.seats));
    });
    lastRowBottom = rowY + MAP_ROOM_H;
    corridors.push(lastRowBottom + CORRIDOR / 2);
  }

  // Bottom Entrance Lobby: compact entrance + Watchdog security post (NO repeated lounges/coffee bars).
  const targetHeight = safeViewportHeight > 0
    ? Math.min(MAX_VIEWPORT_HEIGHT, Math.floor(safeViewportHeight / effectiveScale))
    : 0;
  const minHeight = lastRowBottom + CORRIDOR + BOTTOM_H + 14;
  // Cap spare height absorption so tall monitors never create giant empty corridors.
  const height = Math.max(minHeight, Math.min(targetHeight, minHeight + 120));
  const bottomTop = height - BOTTOM_H - 14;

  const hasWatchdog = teams.some(team => team.kind === 'watchdog');
  // Keep Entrance & Watchdog clear above the bottom-center floating Room Switcher dock (~48u reserve).
  const entrance = { x: MARGIN + 106, y: bottomTop + 114 };
  const stationRect = { x: MARGIN + 196, y: bottomTop + 4, w: 150, h: 110 };
  const stationX = stationRect.x + stationRect.w / 2;
  const stationDesk = { x: stationX - 52, y: stationRect.y + 50, w: 104, h: 32 };
  const watchdog = hasWatchdog ? {
    station: stationRect,
    seat: {
      x: stationX, y: stationRect.y + 36, facing: 'down' as const, cut: stationDesk.y + 3,
      stand: { x: stationX, y: stationRect.y + stationRect.h + 10 },
      desk: stationDesk,
      screen: { x: stationX + 18, y: stationDesk.y + 2, w: 20, h: 10 },
    },
  } : null;

  // Subtle architectural greenery only — zero procedural filler furniture.
  const windows = Math.max(3, Math.floor((width - MARGIN * 2) / 300));
  for (let index = 0; index <= windows; index += 1) {
    const at = MARGIN + (index * (width - MARGIN * 2)) / windows;
    if (at > MARGIN + OFFICE_W + 20 && at < width - MARGIN - 20) {
      decor.push({ key: `wall:${index}`, kind: 'tall-plant', x: at, y: floorTop - 6, variant: index % 3 });
    }
  }
  decor.push({ key: 'lobby:left', kind: 'tall-plant', x: MARGIN + 18, y: bottomTop + BOTTOM_H - 14, variant: 1 });
  decor.push({ key: 'lobby:right', kind: 'tall-plant', x: width - MARGIN - 18, y: bottomTop + BOTTOM_H - 14, variant: 0 });
  for (const zone of zones) {
    if (zone.row > 0 && zone.x + zone.w + ROOM_GAP / 2 < width - MARGIN) {
      decor.push({
        key: `beside:${zone.key}`, kind: 'plant',
        x: zone.x + zone.w + ROOM_GAP / 2, y: zone.y + zone.h - 10,
        variant: stableHash(zone.key) % 3,
      });
    }
  }

  return {
    mode: 'map',
    floor: slice.floor,
    floors: slice.floors,
    roomKey: null,
    width,
    height,
    wall: WALL,
    owner,
    atrium,
    zones,
    watchdog,
    entrance,
    lounge,
    bar,
    roomExtras: null,
    spine: MARGIN / 2,
    corridors,
    decor,
    commons: [],
  };
}

/** The walkway along a zone's left edge, inside its glass wall. */
export function aisleOf(zone: ZoneLayout): number {
  return zone.x + 12;
}

/** The corridor under a zone's row. */
export function corridorBelow(zone: ZoneLayout): number {
  return zone.row === 0 ? zone.y + zone.h + HQ_CORRIDOR / 2 : zone.y + zone.h + CORRIDOR / 2;
}

/** The lane just above the bottom lobby strip. */
export function bottomLane(layout: OfficeLayout): number {
  if (layout.mode === 'room') return layout.corridors[0] ?? (layout.height - ROOM_BOTTOM_H);
  return layout.height - BOTTOM_H - 20;
}

/** Where people with an open owner question wait: in front of the owner's glass wall (Map mode only). */
export function waitingSpots(layout: OfficeLayout): Point[] {
  if (layout.mode !== 'map') return [];
  const { room, door } = layout.owner;
  const spots: Point[] = [];
  for (let x = door.x - WAIT_PITCH; x >= room.x + WAIT_PITCH / 2; x -= WAIT_PITCH) {
    spots.push({ x, y: door.y + WAIT_GAP });
  }
  return spots;
}

/** Top-left corner of every trophy slot, plank by plank, left to right. */
export function shelfSlots(shelf: Rect): Point[] {
  const columns = Math.floor((shelf.w - 8) / TROPHY_PITCH);
  return SHELF_PLANKS.flatMap(plank => Array.from({ length: columns }, (_, column) => ({
    x: shelf.x + 4 + column * TROPHY_PITCH + (TROPHY_PITCH - TROPHY_W) / 2,
    y: shelf.y + plank - TROPHY_H,
  })));
}
