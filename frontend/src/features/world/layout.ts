/** Tofu office floor plan: pure geometry in scene units (CSS pixels at scale 1).
 * The owner's glass office sits top-left under the window wall; team zones fill rows to its right and below
 * (one zone per team: a banner, the lead's head desk, then pods of two facing desk rows), each as wide as its
 * desks need and as tall as its row; a row's spare width is a commons (commons.ts: furnished breakout areas)
 * unless it is too narrow for one, when the row's rooms share it, and so are the floor in front of the owner's
 * office and the bottom strip's free stretch. The bottom strip holds the entrance with the Watchdog's station and
 * the lounge. Walkways (routes.ts walks them): each zone's
 * left aisle, one corridor under every row, the spine along the left wall and the bottom lane to the entrance,
 * so every desk reaches the owner's door and the way out. Seats keep their slot while their person stays
 * (allocateSlots), so the office never reshuffles.
 * Entry points: fitOffice, layoutOffice, allocateSlots, waitingSpots, shelfSlots, corridorBelow, bottomLane. */
import { CELL } from './assets/manifest.generated';
import { COMMONS_MIN_H, COMMONS_MIN_W, furnishCommons } from './commons';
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
/** `key` names the item's place (the n-th gap of the window wall, the plant beside a team's room, the cooler, a
 * piece of a commons), so a floor-plan blend moves each item to its own new place; `variant` is stable per key. */
export interface DecorItem { key: string; kind: DecorKind; x: number; y: number; w?: number; h?: number; variant: number }
/** A row's breakout area (commons.ts); `key` names its row. */
export interface CommonsArea extends Rect { key: string }
export interface OfficeLayout {
  width: number; height: number; wall: number;
  owner: { room: Rect; desk: Rect; chair: Point; door: Point; drop: Point; tray: Rect; whiteboard: Rect; shelf: Rect };
  zones: ZoneLayout[]; watchdog: { station: Rect; seat: Seat } | null;
  entrance: Point; lounge: Rect; bar: Rect; spine: number; corridors: number[]; decor: DecorItem[]; commons: CommonsArea[];
}
export interface TeamShape { key: string; seats: number; kind: 'router' | 'project' | 'watchdog' }

export const WALL = 84;
export const MARGIN = 40;
export const SEAT_PITCH = 70;
export const POD_COLUMNS = 4;
export const DESK_W = 56;
export const DESK_D = 28;
const POD_PAD = 10;
const AISLE = 18;
const CHAIR_ROW = 32;
const DIVIDER = 6;
const POD_GAP = 22;
export const POD_W = POD_COLUMNS * SEAT_PITCH + POD_PAD * 2;
export const SEATS_PER_POD = POD_COLUMNS * 2;
export const POD_H = AISLE + CHAIR_ROW + DESK_D + DIVIDER + DESK_D + CHAIR_ROW + AISLE;
const ZONE_PAD = 18;
/** Banner row plus the head desk; the lead sits low enough that a mark above its head clears the banner. The
 * first pod sits at least this far down (tagBands). */
const HEAD_H = 156;
/** The head desk's top and depth below the room's top. */
const LEAD_DESK_Y = 92;
const LEAD_DESK_H = 32;

/** Desk tags: the floor plan keeps room for them (tagBands), life.ts draws them and scene.ts places them. A tag's
 * text is TAG_FONT units at zoom 1 and never below TAG_MIN_PX CSS pixels; a Worker's pill is TAG_PILL text units
 * tall and a lead's TAG_LEAD_PILL; lines of tags step by a lead's pill and a hair; neighbours on a line keep
 * TAG_GAP CSS pixels apart. */
export const TAG_FONT = 8.5;
export const TAG_MIN_PX = 11;
export const TAG_PILL = 12;
export const TAG_LEAD_PILL = 14;
export const TAG_GAP = 4;
/** Clearance from the right wall to the left edge of the clock and its shadow. */
export const ROOM_CLOCK = { fromRight: 26, fromTop: 18, radius: 9 } as const;
/** Scene units per tag text unit at `pixel` scene units per CSS pixel. */
export const tagUnit = (pixel: number) => Math.max(TAG_FONT, TAG_MIN_PX * pixel) / TAG_FONT;
/** The step between two lines of tags. */
export const tagStep = (pixel: number) => TAG_LEAD_PILL * tagUnit(pixel) + 1.5;

/** The centre of a seated person's desk tag, `line` lines outward from its desk row: over the head of someone
 * facing the viewer (a seated body shows SEATED_SHOWN of its cell above the desk's cut line), under the chair of
 * someone with their back to the viewer. A head desk's tag keeps its first line. */
export function deskTagY(seat: Seat, line: number, pixel: number): number {
  const outward = line * tagStep(pixel);
  const half = ((seat.desk.w > DESK_W ? TAG_LEAD_PILL : TAG_PILL) * tagUnit(pixel)) / 2;
  if (seat.facing === 'down') return seat.cut - CELL.h * SEATED_SHOWN - half - 2 - (seat.desk.w > DESK_W ? 0 : outward);
  return seat.y + 16 + half + outward;
}

/** The floor a plan laid out at `scale` keeps round its pods for desk tags at the fit zoom, the farthest the camera
 * zooms out (tags never shrink below TAG_MIN_PX, so a smaller scale keeps more floor): `head` from a room's top to
 * its first pod (the head desk, then two lines of tags over the front row), `stack` between stacked pods (two lines
 * under the back row, two over the next front row), `foot` under the last pod (two lines under its back row). Two
 * lines, because a Worker's tag may span two desks (life.ts tagBox), so neighbours alternate. */
const UNIT_POD_SEATS = podSeats({ x: 0, y: 0, w: POD_W, h: POD_H, columns: 1 });
const UNIT_POD_FRONT = UNIT_POD_SEATS.find(seat => seat.facing === 'down')!;
const UNIT_POD_BACK = UNIT_POD_SEATS.find(seat => seat.facing === 'up')!;

function tagBands(scale: number): TagBands {
  const safeScale = Number.isFinite(scale) && scale > 0
    ? Math.max(scale, MIN_READABLE_SCALE)
    : 1;
  const pixel = 1 / safeScale;
  const half = (TAG_PILL * tagUnit(pixel)) / 2, clear = TAG_GAP * pixel;
  const over = half + clear - deskTagY(UNIT_POD_FRONT, 1, pixel);
  const under = deskTagY(UNIT_POD_BACK, 1, pixel) + half + clear - POD_H;
  return { head: Math.max(HEAD_H, LEAD_DESK_Y + LEAD_DESK_H + over), stack: Math.max(POD_GAP, over + under), foot: Math.max(ZONE_PAD, under) };
}
interface TagBands { head: number; stack: number; foot: number }
const IDLE_ZONE_W = 250;
const ZONE_GAP = 28;
const CORRIDOR = 44;
export const OFFICE_W = 318;
export const OFFICE_H = 248;
const BOTTOM_H = 168;
/** The whiteboard holds a grid of notes, one per task on the owner's board. */
export const BOARD_GRID = { columns: 4, rows: 3 } as const;
/** The trophy shelf: its planks (offsets from the shelf top) and trophies standing on them. */
export const SHELF_PLANKS = [24, 52] as const;
export const TROPHY_W = 10;
export const TROPHY_H = 14;
const TROPHY_PITCH = 14;
/** A waiting person's spacing along the glass wall and how far in front of it their feet stand. */
const WAIT_PITCH = 34;
const WAIT_GAP = 26;
/** Below the feet of the line at the owner's door: its first two lines of tags (scene.ts tagAnchor). */
const LOBBY_CLEAR = 44;
/** Half a walker's width and a step: what furniture keeps clear of a walkway's centre line. */
const WALKER_CLEAR = 24;
/** Half the printer's width (assets PROPS printer). */
const PRINTER_HALF = 23;
/** Seated bodies show this share of their full height above the cut line. */
export const SEATED_SHOWN = 0.58;
/** Full standing character height in scene units. */
export const PERSON_H = 52;

/** The office is never laid out narrower than this many scene units; a narrower window scales it down. */
export const MIN_WIDTH = 1280;
/** Readable scale floor derived from character height and minimum desk-tag font size:
 * below this scale a standing character is shorter than one line of tag text (`TAG_MIN_PX`),
 * and `tagBands(scale)` grows as `1 / scale` so screen height hits a positive asymptote. */
export const MIN_READABLE_SCALE = TAG_MIN_PX / PERSON_H;
/** IEEE-754 binary64 significand bits: hard upper bound on bisection steps so floating-point
 * rounding can never stall a search loop. */
const BISECT_MAX_STEPS = 53;
/** Standard 8K display / GPU 2D-canvas safe coordinate ceiling; clamps pathological direct inputs
 * (never restricts real desktop viewports up to 8K UHD 7680×4320). */
const MAX_SCENE_EXTENT = 8_192;
const MAX_VIEWPORT_HEIGHT = 4_320;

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

/** Exact scene width at which every room team sits side-by-side on Row 0 with its natural pod columns;
 * widening the floor beyond this width can never reduce row count and only adds empty commons floor. */
function singleRowWidth(roomTeams: ReadonlyArray<TeamShape>): number {
  let total = MARGIN + OFFICE_W + ZONE_GAP;
  for (const team of roomTeams) {
    const safeSeats = Number.isFinite(team.seats) && team.seats > 0 ? Math.floor(team.seats) : 0;
    const pods = Math.ceil(safeSeats / SEATS_PER_POD);
    if (!pods) {
      total += IDLE_ZONE_W + ZONE_GAP;
      continue;
    }
    const cols = pods <= 2 ? pods : Math.ceil(Math.sqrt(pods));
    total += ZONE_PAD * 2 + cols * POD_W + (cols - 1) * POD_GAP + ZONE_GAP;
  }
  return Math.max(MIN_WIDTH, total - ZONE_GAP + MARGIN);
}

/** The largest scale at which the whole office fits the window, so the camera's zoom 1 shows all of it with no
 * letterbox. A short office is drawn bigger (up to the scale that lays it out exactly MIN_WIDTH units wide)
 * instead of leaving empty floor; a tall one is laid out wider (more rooms per row) at a smaller scale. Each
 * search stops when one more step would move the right edge by less than a pixel. When the window is shorter
 * than the readable floor plan's positive tag-band height floor, stops at the readable scale bound so the
 * camera frames/pans cleanly without diverging or exhausting memory. */
export function fitOffice(viewportWidth: number, viewportHeight: number, teams: ReadonlyArray<TeamShape>): { scale: number; layout: OfficeLayout } {
  const safeWidth = sanitizeViewportWidth(viewportWidth);
  const safeHeight = sanitizeViewportHeight(viewportHeight);
  const low = sceneScale(safeWidth);
  const high = safeWidth / MIN_WIDTH;
  const minScale = Math.min(low, MIN_READABLE_SCALE);
  const roomTeams = teams.filter(each => each.kind !== 'watchdog');
  const floorTop = WALL + 22;
  const screenHeightAt = (scale: number): number => {
    const effectiveScale = Math.max(scale, MIN_READABLE_SCALE);
    const width = Math.min(MAX_SCENE_EXTENT, Math.max(MIN_WIDTH, Math.round(safeWidth / effectiveScale)));
    const bands = tagBands(effectiveScale);
    const bottom = compactRowsBottom(roomTeams, width, floorTop, bands);
    const height = (bottom + CORRIDOR + BOTTOM_H + MARGIN) * scale;
    return Number.isFinite(height) ? height : Number.POSITIVE_INFINITY;
  };
  const fits = (scale: number) => screenHeightAt(scale) <= safeHeight;
  const search = (fitting: number, tooBig: number) => {
    for (let step = 0; step < BISECT_MAX_STEPS && (tooBig - fitting) * safeWidth > 1; step += 1) {
      const middle = (fitting + tooBig) / 2;
      if (middle <= fitting || middle >= tooBig) break;
      if (fits(middle)) fitting = middle; else tooBig = middle;
    }
    return fitting;
  };
  let best = low;
  const lowHeight = safeHeight > 0 ? screenHeightAt(low) : Number.POSITIVE_INFINITY;
  if (lowHeight <= safeHeight) {
    if (high > low) best = fits(high) ? high : search(low, high);
  } else if (safeHeight > 0 && minScale < low) {
    // Bounded halving with strict lower scale floor and monotonicity guard:
    // because tagBands(scale) enforces a positive screen-space height floor,
    // an arbitrarily small viewportHeight can never be satisfied by shrinking scale.
    let tooBig = low;
    let bestHeight = lowHeight;
    let candidate = low;
    let fitted = false;
    for (let step = 0; step < BISECT_MAX_STEPS && candidate > minScale; step += 1) {
      const next = Math.max(minScale, candidate / 2);
      if (next >= candidate) break;
      const nextHeight = screenHeightAt(next);
      if (nextHeight <= safeHeight) {
        best = search(next, tooBig);
        fitted = true;
        break;
      }
      if (nextHeight >= bestHeight) {
        // Screen height hit its tag-band asymptote and stopped shrinking; keep
        // the more readable scale instead of expanding empty commons floor.
        break;
      }
      tooBig = next;
      best = next;
      bestHeight = nextHeight;
      candidate = next;
    }
    if (!fitted) {
      // Best-effort readable fallback: never stretch the floor wider than the
      // single-row width needed to lay out every room side by side. The camera's
      // `contain` + pan/zoom frames the compact floor cleanly in short viewports.
      const compactScale = Math.min(low, safeWidth / singleRowWidth(roomTeams));
      best = Math.max(minScale, compactScale);
    }
  }
  return { scale: best, layout: layoutOffice(safeWidth, teams, safeHeight, best) };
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

/** The low partition between a pod's two facing desk rows. */
export function podDivider(pod: Pod): number {
  return pod.y + AISLE + CHAIR_ROW + DESK_D;
}

function podSeats(pod: Pod): Seat[] {
  const seats: Seat[] = [];
  const topDesk = pod.y + AISLE + CHAIR_ROW;
  const bottomDesk = topDesk + DESK_D + DIVIDER;
  for (let column = 0; column < pod.columns; column += 1) {
    const x = pod.x + POD_PAD + SEAT_PITCH * (column + 0.5);
    const desk = { x: x - DESK_W / 2, y: topDesk, w: DESK_W, h: DESK_D };
    seats.push({ x, y: pod.y + AISLE + CHAIR_ROW / 2, facing: 'down', cut: topDesk + 3, stand: { x, y: pod.y + AISLE / 2 },
      desk, screen: { x: x + 8, y: topDesk + 2, w: 16, h: 9 } });
  }
  for (let column = 0; column < pod.columns; column += 1) {
    const x = pod.x + POD_PAD + SEAT_PITCH * (column + 0.5);
    const desk = { x: x - DESK_W / 2, y: bottomDesk, w: DESK_W, h: DESK_D };
    const chair = bottomDesk + DESK_D + CHAIR_ROW / 2;
    seats.push({ x, y: chair, facing: 'up', cut: chair - 4, stand: { x, y: pod.y + pod.h - AISLE / 2 },
      desk, screen: { x: x - 12, y: bottomDesk - 9, w: 24, h: 15 } });
  }
  return seats;
}

/** A team without unfinished work keeps only its head desk; desks appear in pods of two facing rows. */
type ZoneShape = ReturnType<typeof zoneShape>;
/** `columns` asks for at most that many pods side by side; by default the pods form a near-square block. */
function zoneShape(shape: TeamShape, width: number, bands: TagBands, wanted?: number) {
  const safeSeats = Number.isFinite(shape.seats) && shape.seats > 0 ? Math.floor(shape.seats) : 0;
  const pods = Math.ceil(safeSeats / SEATS_PER_POD);
  if (!pods) return { pods, columns: 1, w: IDLE_ZONE_W, h: HEAD_H + ZONE_PAD };
  const safeWidth = Number.isFinite(width) && width > 0 ? width : MIN_WIDTH;
  const fit = Math.max(1, Math.floor((safeWidth - ZONE_PAD * 2 + POD_GAP) / (POD_W + POD_GAP)));
  const columns = Math.max(1, Math.min(fit, wanted ?? (pods <= 2 ? pods : Math.ceil(Math.sqrt(pods)))));
  const rows = Math.ceil(pods / columns);
  return {
    pods, columns,
    w: ZONE_PAD * 2 + columns * POD_W + (columns - 1) * POD_GAP,
    h: bands.head + rows * POD_H + (rows - 1) * bands.stack + bands.foot,
  };
}

interface ZoneRow { start: number; y: number; height: number; items: Array<{ key: string; shape: ZoneShape }> }

/** Rows fill greedily left to right, the first one beside the owner's office. */
function arrangeRows(teams: ReadonlyArray<TeamShape>, width: number, floorTop: number, bands: TagBands,
  columns: ReadonlyMap<string, number>): ZoneRow[] {
  let x = MARGIN + OFFICE_W + ZONE_GAP;
  let current: ZoneRow = { start: x, y: floorTop, height: OFFICE_H, items: [] };
  const rows = [current];
  for (const team of teams) {
    const shape = zoneShape(team, width - MARGIN * 2, bands, columns.get(team.key));
    if (x > MARGIN && x + shape.w > width - MARGIN) {
      x = MARGIN;
      current = { start: x, y: current.y + current.height + CORRIDOR, height: 0, items: [] };
      rows.push(current);
    }
    current.items.push({ key: team.key, shape });
    x += shape.w + ZONE_GAP;
    current.height = Math.max(current.height, shape.h);
  }
  return rows;
}

const rowsBottom = (rows: ReadonlyArray<ZoneRow>) => rows[rows.length - 1].y + rows[rows.length - 1].height;

/** Allocation-free bottom coordinate for `arrangeRows`, operating on precomputed per-team
 * pod counts and column choices so `compactColumns` does pure arithmetic with zero Map lookups. */
function arrangeRowsBottomIndexed(
  podsByTeam: ReadonlyArray<number>,
  colsByTeam: ReadonlyArray<number>,
  width: number,
  floorTop: number,
  bands: TagBands,
  movable?: boolean[],
): number {
  const rightLimit = width - MARGIN;
  let x = MARGIN + OFFICE_W + ZONE_GAP;
  let y = floorTop;
  let rowH = OFFICE_H;
  const idleH = HEAD_H + ZONE_PAD;
  let rowStart = 0;
  for (let i = 0; i < podsByTeam.length; i += 1) {
    const pods = podsByTeam[i];
    let w: number;
    let h: number;
    if (!pods) {
      w = IDLE_ZONE_W;
      h = idleH;
    } else {
      const cols = colsByTeam[i];
      const rowsCount = Math.ceil(pods / cols);
      w = ZONE_PAD * 2 + cols * POD_W + (cols - 1) * POD_GAP;
      h = bands.head + rowsCount * POD_H + (rowsCount - 1) * bands.stack + bands.foot;
    }
    if (x > MARGIN && x + w > rightLimit) {
      // Losing one column saves exactly one pod pitch. Unless this would
      // remove the break, narrowing within this row can only increase its
      // height. The first team of the next row can also move across the break.
      if (movable && x + w - (POD_W + POD_GAP) <= rightLimit) {
        movable.fill(true, rowStart, i + 1);
      }
      rowStart = i;
      x = MARGIN;
      y += rowH + CORRIDOR;
      rowH = 0;
    }
    x += w + ZONE_GAP;
    if (h > rowH) rowH = h;
  }
  return y + rowH;
}

function compactColumns(
  teams: ReadonlyArray<TeamShape>,
  width: number,
  floorTop: number,
  bands: TagBands,
): { bottom: number; colsByTeam: number[] } {
  const maxZoneW = width - MARGIN * 2;
  const fit = Math.max(1, Math.floor((maxZoneW - ZONE_PAD * 2 + POD_GAP) / (POD_W + POD_GAP)));
  const n = teams.length;
  const podsByTeam: number[] = new Array(n);
  const colsByTeam: number[] = new Array(n);
  let maxSteps = 0;
  for (let i = 0; i < n; i += 1) {
    const safeSeats = Number.isFinite(teams[i].seats) && teams[i].seats > 0 ? Math.floor(teams[i].seats) : 0;
    const pods = Math.ceil(safeSeats / SEATS_PER_POD);
    const cols = pods ? Math.max(1, Math.min(fit, pods <= 2 ? pods : Math.ceil(Math.sqrt(pods)))) : 1;
    podsByTeam[i] = pods;
    colsByTeam[i] = cols;
    maxSteps += Math.max(0, cols - 1);
  }
  const movable = new Array<boolean>(n).fill(false);
  let currentBottom = arrangeRowsBottomIndexed(podsByTeam, colsByTeam, width, floorTop, bands, movable);
  for (let step = 0; step < maxSteps; step += 1) {
    let bestIndex = -1;
    let bestBottom = currentBottom;
    for (let i = 0; i < n; i += 1) {
      const cols = colsByTeam[i];
      if (!movable[i] || cols <= 1) continue;
      colsByTeam[i] = cols - 1;
      const candidateBottom = arrangeRowsBottomIndexed(podsByTeam, colsByTeam, width, floorTop, bands);
      colsByTeam[i] = cols;
      if (Number.isFinite(candidateBottom) && candidateBottom < bestBottom) {
        bestBottom = candidateBottom;
        bestIndex = i;
      }
    }
    if (bestIndex < 0) break;
    colsByTeam[bestIndex] -= 1;
    movable.fill(false);
    currentBottom = arrangeRowsBottomIndexed(podsByTeam, colsByTeam, width, floorTop, bands, movable);
  }
  return { bottom: currentBottom, colsByTeam };
}

function compactRowsBottom(teams: ReadonlyArray<TeamShape>, width: number, floorTop: number, bands: TagBands): number {
  return compactColumns(teams, width, floorTop, bands).bottom;
}

/** The shortest floor plan found by narrowing pod blocks one column at a time: a team whose pods stack
 * instead of spreading can let the next team share its row, which shortens the whole office. Each step
 * takes the single narrowing that shortens the plan most and stops when none does. */
function compactRows(teams: ReadonlyArray<TeamShape>, width: number, floorTop: number, bands: TagBands): ZoneRow[] {
  const { colsByTeam } = compactColumns(teams, width, floorTop, bands);
  const columns = new Map<string, number>();
  for (let i = 0; i < teams.length; i += 1) {
    columns.set(teams[i].key, colsByTeam[i]);
  }
  return arrangeRows(teams, width, floorTop, bands, columns);
}

/** `w` and `h` may exceed the shape's own size (a row's height, a row whose spare width is too narrow for a
 * commons); its pods stay centred under the head desk. */
function buildZone(key: string, x: number, y: number, row: number, shape: ZoneShape, w: number, h: number, bands: TagBands): ZoneLayout {
  const pods: Pod[] = [];
  const left = x + (w - shape.w) / 2;
  // The head desk and its pods stay under the team sign; a taller room's spare floor below them is furnished.
  const top = y;
  for (let index = 0; index < shape.pods; index += 1) {
    const column = index % shape.columns;
    const line = Math.floor(index / shape.columns);
    pods.push({ x: left + ZONE_PAD + column * (POD_W + POD_GAP), y: top + bands.head + line * (POD_H + bands.stack),
      w: POD_W, h: POD_H, columns: POD_COLUMNS });
  }
  const leadX = x + w / 2;
  const leadDesk = { x: leadX - 46, y: top + LEAD_DESK_Y, w: 92, h: LEAD_DESK_H };
  const lead: Seat = {
    x: leadX, y: top + 78, facing: 'down', cut: leadDesk.y + 3, stand: { x: leadX, y: top + HEAD_H - 4 },
    desk: leadDesk, screen: { x: leadX + 14, y: leadDesk.y + 2, w: 20, h: 10 },
  };
  return {
    key, x, y, w, h, row, banner: { x: x + ZONE_PAD, y: y + ROOM_CLOCK.fromTop + 2 }, lead, pods,
    seats: pods.flatMap(podSeats), routine: { x: x + w - ZONE_PAD, y: y + 16 },
  };
}

/** `viewportHeight` (CSS px) makes the floor reach the bottom of the window; the lounge, bar, entrance and
 * Watchdog station sit along that bottom edge. */
export function layoutOffice(viewportWidth: number, teams: ReadonlyArray<TeamShape>, viewportHeight = 0,
  scale = sceneScale(viewportWidth)): OfficeLayout {
  const safeViewportWidth = sanitizeViewportWidth(viewportWidth);
  const safeViewportHeight = sanitizeViewportHeight(viewportHeight);
  const effectiveScale = Number.isFinite(scale) && scale > 0
    ? Math.max(scale, MIN_READABLE_SCALE)
    : Math.max(sceneScale(safeViewportWidth), MIN_READABLE_SCALE);
  const width = Math.min(MAX_SCENE_EXTENT, Math.max(MIN_WIDTH, Math.round(safeViewportWidth / effectiveScale)));
  const floorTop = WALL + 22;
  // Each row reaches the right wall and its rooms take the row's height, so the teams read as one even block of
  // rooms: a row's spare width is its commons when one fits there, else its rooms share it.
  const bands = tagBands(effectiveScale);
  const rows = compactRows(teams.filter(each => each.kind !== 'watchdog'), width, floorTop, bands);
  // A window taller than the plan gives the rows its spare height (furnished rooms, not bare corridor floor).
  const targetHeight = safeViewportHeight > 0 ? Math.min(MAX_VIEWPORT_HEIGHT, Math.floor(safeViewportHeight / effectiveScale)) : 0;
  const spare = Math.max(0, targetHeight - (rowsBottom(rows) + CORRIDOR + BOTTOM_H + MARGIN));
  rows.forEach((line, index) => { line.y += (spare / rows.length) * index; line.height += spare / rows.length; });
  const zones: ZoneLayout[] = [];
  const commons: CommonsArea[] = [];
  const rowBottoms: number[] = [];
  rows.forEach((line, row) => {
    const used = line.items.reduce((sum, item) => sum + item.shape.w + ZONE_GAP, -ZONE_GAP);
    const spare = line.items.length ? Math.max(0, width - MARGIN - line.start - used) : 0;
    const breakout = spare - ZONE_GAP >= COMMONS_MIN_W;
    const extra = breakout || !line.items.length ? 0 : spare / line.items.length;
    let left = line.start;
    for (const item of line.items) {
      const w = item.shape.w + extra;
      zones.push(buildZone(item.key, left, line.y, row, item.shape, w, line.height, bands));
      left += w + ZONE_GAP;
    }
    if (breakout) commons.push({ key: `commons:${row}`, x: left, y: line.y, w: width - MARGIN - left, h: line.height });
    rowBottoms.push(line.y + line.height);
  });
  const corridors = rowBottoms.map(bottom => bottom + CORRIDOR / 2);
  const height = Math.max(rowBottoms[rowBottoms.length - 1] + CORRIDOR + BOTTOM_H + MARGIN, targetHeight);
  const bottomTop = height - BOTTOM_H - MARGIN;

  const room = { x: MARGIN, y: floorTop, w: OFFICE_W, h: OFFICE_H };
  const desk = { x: room.x + room.w / 2 - 70, y: room.y + 92, w: 140, h: 44 };
  const door = { x: room.x + room.w - 54, y: room.y + room.h };
  const owner = {
    room, desk, chair: { x: desk.x + desk.w / 2, y: desk.y - 14 }, door,
    drop: { x: desk.x + desk.w / 2, y: desk.y + desk.h + 26 },
    tray: { x: desk.x + 10, y: desk.y + 6, w: desk.w - 20, h: desk.h - 12 },
    whiteboard: { x: room.x + room.w - 110, y: room.y + 4, w: 96, h: 64 },
    shelf: { x: room.x + 14, y: room.y + 2, w: 120, h: 56 },
  };
  // The floor in front of the owner's office, below the line at its door (and that line's first tags) and left of
  // the walk from the door down to the corridor, is a commons when a group fits there.
  const lobbyTop = door.y + WAIT_GAP + LOBBY_CLEAR;
  const lobby = { key: 'commons:owner', x: MARGIN, y: lobbyTop, w: door.x - WALKER_CLEAR - MARGIN, h: rowBottoms[0] - lobbyTop };
  if (lobby.w >= COMMONS_MIN_W && lobby.h >= COMMONS_MIN_H) commons.unshift(lobby);
  const hasWatchdog = teams.some(team => team.kind === 'watchdog');
  const entrance = { x: MARGIN + 150, y: height - 6 };
  const stationRect = { x: MARGIN + 210, y: bottomTop + 26, w: 150, h: 110 };
  const stationX = stationRect.x + stationRect.w / 2;
  const stationDesk = { x: stationX - 52, y: stationRect.y + 50, w: 104, h: 32 };
  const watchdog = hasWatchdog ? {
    station: stationRect,
    seat: { x: stationX, y: stationRect.y + 36, facing: 'down' as const, cut: stationDesk.y + 3,
      stand: { x: stationX, y: stationRect.y + stationRect.h + 10 }, desk: stationDesk,
      screen: { x: stationX + 18, y: stationDesk.y + 2, w: 20, h: 10 } },
  } : null;
  const lounge = { x: MARGIN + 420, y: bottomTop + 18, w: 330, h: BOTTOM_H - 36 };
  const bar = { x: width - MARGIN - 300, y: bottomTop + 18, w: 260, h: 70 };
  const decor: DecorItem[] = [];
  const windows = Math.max(3, Math.floor((width - MARGIN * 2) / 300));
  for (let index = 0; index <= windows; index += 1) {
    const at = MARGIN + (index * (width - MARGIN * 2)) / windows;
    if (at > MARGIN + OFFICE_W + 20 && at < width - MARGIN - 20) decor.push({ key: `wall:${index}`, kind: 'tall-plant', x: at, y: floorTop - 6, variant: index % 3 });
  }
  decor.push({ key: 'cooler', kind: 'cooler', x: width - MARGIN - 24, y: bottomTop + 120, variant: 0 });
  const printerX = lounge.x + lounge.w + 70;
  decor.push({ key: 'printer', kind: 'printer', x: printerX, y: bottomTop + 106, variant: 0 });
  // The bottom strip between the printer and the bar, where nobody walks, is a commons when a group fits there.
  const strip = { key: 'commons:bottom', x: printerX + PRINTER_HALF + 8, y: bottomTop + 8, w: bar.x - 8 - (printerX + PRINTER_HALF + 8), h: BOTTOM_H - 16 };
  if (strip.w >= COMMONS_MIN_W && strip.h >= COMMONS_MIN_H) commons.push(strip);
  decor.push({ key: 'lounge-corner', kind: 'tall-plant', x: MARGIN + 18, y: bottomTop + BOTTOM_H - 20, variant: 1 });
  decor.push({ key: 'lounge', kind: 'plant', x: lounge.x + lounge.w - 12, y: lounge.y + 26, variant: 2 });
  for (const zone of zones) {
    if (zone.x + zone.w + ZONE_GAP / 2 < width - MARGIN) {
      decor.push({ key: `beside:${zone.key}`, kind: 'plant', x: zone.x + zone.w + ZONE_GAP / 2, y: zone.y + zone.h - 8, variant: stableHash(zone.key) % 3 });
    }
  }
  for (const area of commons) decor.push(...furnishCommons(area.key, area, stableHash(area.key)));
  return { width, height, wall: WALL, owner, zones, watchdog, entrance, lounge, bar, spine: MARGIN / 2, corridors, decor, commons };
}

/** The walkway along a zone's left edge, inside its rug. */
export function aisleOf(zone: ZoneLayout): number {
  return zone.x + 8;
}

/** The corridor under a zone's row (every zone in a row has the row's height). */
export function corridorBelow(zone: ZoneLayout): number {
  return zone.y + zone.h + CORRIDOR / 2;
}

/** The lane just above the bottom strip (lounge, bar, entrance, Watchdog station). */
export function bottomLane(layout: OfficeLayout): number {
  return layout.height - BOTTOM_H - MARGIN - 6;
}

/** Where people with an open owner question wait: feet on one line in the corridor in front of the owner's
 * glass wall, the first beside the door (the doorway stays clear for walkers), then leftwards as far as the
 * room reaches. Anyone beyond these spots keeps the "?" at their desk. */
export function waitingSpots(layout: OfficeLayout): Point[] {
  const { room, door } = layout.owner;
  const spots: Point[] = [];
  for (let x = door.x - WAIT_PITCH; x >= room.x + WAIT_PITCH / 2; x -= WAIT_PITCH) spots.push({ x, y: door.y + WAIT_GAP });
  return spots;
}

/** Top-left corner of every trophy slot, plank by plank, left to right. */
export function shelfSlots(shelf: Rect): Point[] {
  const columns = Math.floor((shelf.w - 8) / TROPHY_PITCH);
  return SHELF_PLANKS.flatMap(plank => Array.from({ length: columns }, (_, column) => ({
    x: shelf.x + 4 + column * TROPHY_PITCH + (TROPHY_PITCH - TROPHY_W) / 2, y: shelf.y + plank - TROPHY_H,
  })));
}

