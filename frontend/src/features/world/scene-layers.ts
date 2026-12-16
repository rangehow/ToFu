/** Shared world-scene types, constants, cached canvas layers, and static floor/room/pod builders. */
import type { Camera } from '../office-game/engine/camera';
import { CELL, PROPS, type WorldTheme } from './assets/manifest.generated';
import type { Actor, Pose } from './actors';
import { ART_SCALE, spriteArt, type SpriteName, type WorldArt } from './art';
import { SEATED_SHOWN, SEATS_PER_POD, type OfficeLayout, type Rect, type Seat, type ZoneLayout } from './layout';
import { stableHash } from './hash';
import type { DeskDocument, Person, Team } from './model';
import {
  CLUTTER_CHOICES, drawFloor, drawFurniture, drawInside, drawWall, FLOOR_TILE, PALETTE, paintFloorTile,
  paintPod, paintWindow, POD_BLEED, rr, seeded, windowSlots, type Atlas,
} from './paint';
import { drawCommons, drawRoom, drawRoomDecor, paintRoomTile, roomLights, roomMaterial, type Light } from './diorama';
import type { Status } from './life';
import { FEET } from './sprites';
import type { Blend } from './tween';

export type OfficeFacility = 'owner-desk' | 'payroll' | 'coffee-bar' | 'printer' | 'lounge';
export type OpenTarget =
  | { kind: 'person'; id: string; mode?: 'brief' | 'chat' | 'board' }
  | { kind: 'document'; id: string }
  | { kind: 'facility'; facility: OfficeFacility };
export interface WalkPlan { person: string; document: DeskDocument; leaves: boolean }

export interface WorldSceneText {
  ownerPlate: string;
  watchdogPlate: string;
  /** A person's accessible name and their state in words. */
  person(person: Person, waiting: boolean): { label: string; state: string };
  document(kind: DeskDocument['kind']): string;
  pile(count: number): string;
  board(done: number, total: number): string;
  trophy(title: string): string;
  trophyDetail: string;
  trophyMore(count: number): string;
  routine(count: number, more: boolean): string;
  payrollBoardTitle?: string;
  payrollBoardDetail?: (wage: string, saved: string) => string;
  ownerDeskLabel?: string;
  ownerDeskDetail?: string;
  coffeeBarLabel?: string;
  coffeeBarDetail?: (idle: number) => string;
  printerLabel?: string;
  printerDetail?: string;
  loungeLabel?: string;
  loungeDetail?: (swarms: number, commands: number) => string;
  personWageDetail?: (wage: string, saved: string) => string;
  personHarnessDetail?: (swarms: number, commands: number) => string;
  roomBoardLabel?: (team: string, done: number, total: number) => string;
}

export interface WorldScenePorts {
  open(target: OpenTarget): void;
  /** Ask the stage for a frame (new art decoded, a walk planned outside the loop). */
  wake(): void;
  camera: Camera;
  fontFamily: string;
  text: WorldSceneText;
  art: WorldArt;
  onViewChange?(zoom: number): void;
  onMarqueeChange?(ids: string[], commit: boolean): void;
  shortcut?(key: string): boolean;
}

/** A floor-plan transition, the art fading in, a tooltip appearing and a document landing (presentation). */
export const TWEEN_MS = 650;
/** One minute: the wall clocks' resolution under reduced motion (they show the local time). */
export const MINUTE_MS = 60_000;
export const ART_FADE_MS = 400;
export const TIP_MS = 140;
export const DROP_MS = 450;
export const HOUR_MS = 3_600_000;
export const IDLE_TICK_MS = 250;
export const DOUBLE_TAP_MS = 360;

export interface HitBox {
  id: string;
  kind: 'person' | 'document' | 'extra' | 'facility';
  x: number;
  y: number;
  w: number;
  h: number;
  label: string;
  detail: string;
  data: Record<string, string>;
}

/** `room`: the opacity of the room or pod the person sits in while it arrives or leaves in a floor-plan blend,
 * and the room's box to clip to while their pod fades (null: no clip). */
export interface Drawn {
  actor: Actor;
  pose: Pose;
  sheet: CanvasImageSource | null;
  fade: number;
  room: { alpha: number; clip: Rect | null };
  /** Sideways jolt of someone with an exception (units). */
  shake: number;
}

export const SETTLED_ROOM = { alpha: 1, clip: null };

/** Where a tag goes (its centre); `above`: over the head, so marks go above it. */
export interface TagAnchor { x: number; y: number; above: boolean }

/** A world-space cached layer: `key` names its full resolution/content key, `contentKey` its resolution-independent
 * content key (for instant mip-fallback blits while zooming), `pending` the key the previous frame wanted;
 * the counts say how often frames blitted it, rebuilt it or drew the content directly. */
export interface CachedLayer {
  canvas: HTMLCanvasElement | null;
  key: string;
  contentKey: string;
  pending: string;
  scale: number;
  hits: number;
  builds: number;
  direct: number;
}

export const payrollWallRect = (layout: OfficeLayout): Rect => ({
  x: layout.owner.room.x + 14, y: layout.owner.room.y + 62, w: 92, h: 42,
});

export function boxOf(pose: Pose): Rect {
  return pose.kind === 'seated'
    ? { x: pose.x - CELL.w / 2, y: pose.y - CELL.h * SEATED_SHOWN, w: CELL.w, h: CELL.h * SEATED_SHOWN }
    : { x: pose.x - FEET.x, y: pose.y - FEET.y, w: CELL.w, h: CELL.h };
}

/** What a person is doing, as their tag's light and the scene's signals show it. */
export function statusOf(actor: Actor): Status {
  if (actor.person.emphasis) return actor.person.emphasis;
  if (actor.errand && actor.errand.phase !== 'return') return 'delivering';
  if (actor.person.state === 'waiting' && actor.person.assignment?.status === 'blocked') return 'blocked';
  return actor.person.state;
}

/** Where a seat's lit screen goes: over a desk-up monitor's face, or as a glow round the back of a desk-down,
 * head-desk or Watchdog monitor (the prop's "screen" slot, relative to its anchor). */
export function screenBox(seat: Seat, station: Rect | null): { name: SpriteName; x: number; y: number; w: number; h: number } {
  if (seat.facing === 'up') {
    const [sx, sy] = PROPS['desk-up'].slots!.screen;
    const art = spriteArt('screen-front');
    return { name: 'screen-front', x: seat.desk.x + sx - art.anchor[0], y: seat.desk.y + sy - art.anchor[1], w: art.size[0], h: art.size[1] };
  }
  const [sx, sy, sw, sh] = station ? PROPS['watchdog-station'].slots!.screen
    : seat.desk.w > 60 ? PROPS['lead-desk'].slots!.screen : PROPS['desk-down'].slots!.screen;
  const origin = station ? { x: station.x, y: station.y } : seat.desk;
  const art = spriteArt('screen-glow');
  return { name: 'screen-glow', x: origin.x + sx + sw / 2 - art.anchor[0], y: origin.y + sy + sh / 2 - art.anchor[1], w: art.size[0], h: art.size[1] };
}

/** The pod layer resolution for a device scale: the next power of two up to the art's own resolution. */
export function layerLevel(devicePerUnit: number): number {
  return Math.min(ART_SCALE, Math.pow(2, Math.ceil(Math.log2(Math.max(devicePerUnit, 1 / 64)))));
}

/** Safe WebGL / Skia GPU backing-store ceiling (8K texture edge) so zooming
 * or wide layouts never allocate pathological offscreen GPU buffers. */
const MAX_LAYER_DIMENSION = 8_192;

function releaseCanvas(canvas: HTMLCanvasElement | null | undefined): void {
  if (!canvas) return;
  canvas.width = 0;
  canvas.height = 0;
}

function releaseCanvasMap(map: Map<string, HTMLCanvasElement>): void {
  for (const canvas of map.values()) releaseCanvas(canvas);
  map.clear();
}

/** Owns the scene's cached canvas layers, repeating floor/room patterns, mipmapped sprite sheets, and layout caches. */
export function createSceneLayerStore() {
  const podLayers = new Map<string, HTMLCanvasElement>();
  const windowLayers = new Map<string, HTMLCanvasElement>();
  const sheetLayers = new Map<string, HTMLCanvasElement>();
  const roomPatterns = new Map<string, CanvasPattern | null>();
  let podGeneration = '';
  let windowGeneration = '';
  let sheetGeneration = '';
  let roomPatternGeneration = '';
  let patterns: { key: string; planks: CanvasPattern | null } | null = null;
  let zoneCacheLayout: OfficeLayout | null = null;
  let zoneByKey = new Map<string, ZoneLayout>();
  let lightsCache: { key: string; lights: Light[] } = { key: '', lights: [] };
  const floorLayer: CachedLayer = { canvas: null, key: '', contentKey: '', pending: '', scale: 0, hits: 0, builds: 0, direct: 0 };
  const lightLayer: CachedLayer = { canvas: null, key: '', contentKey: '', pending: '', scale: 0, hits: 0, builds: 0, direct: 0 };

  function zonesMap(layout: OfficeLayout): ReadonlyMap<string, ZoneLayout> {
    if (zoneCacheLayout !== layout) {
      zoneCacheLayout = layout;
      zoneByKey = new Map(layout.zones.map(zone => [zone.key, zone]));
    }
    return zoneByKey;
  }

  function cachedLights(layout: OfficeLayout, shapeKey: string): ReadonlyArray<Light> {
    if (lightsCache.key !== shapeKey || (!lightsCache.lights.length && layout.zones.length)) {
      lightsCache = { key: shapeKey, lights: roomLights(layout) };
    }
    return lightsCache.lights;
  }

  /** The plank pattern for a look and resolution (patterns are not bound to a context). */
  function prepare(ctx: CanvasRenderingContext2D, level: number, look: WorldTheme) {
    const key = `${look}|${level}`;
    if (patterns?.key === key) return patterns;
    const palette = PALETTE[look];
    const tile = document.createElement('canvas');
    tile.width = Math.round(FLOOR_TILE.w * level);
    tile.height = Math.round(FLOOR_TILE.h * level);
    const tileCtx = tile.getContext('2d');
    let planks: CanvasPattern | null = null;
    if (tileCtx) {
      tileCtx.scale(level, level);
      paintFloorTile(tileCtx, palette);
      planks = ctx.createPattern(tile, 'repeat');
      planks?.setTransform(new DOMMatrix([1 / level, 0, 0, 1 / level, 0, 0]));
    }
    releaseCanvas(tile);
    patterns = { key, planks };
    return patterns;
  }

  /** A room's floor material as a pattern in scene units, anchored to the room so it rides with it in a blend. */
  function roomPattern(ctx: CanvasRenderingContext2D, zone: ZoneLayout, color: string, look: WorldTheme, level: number): CanvasPattern | null {
    const gen = `${look}|${level}`;
    if (roomPatternGeneration !== gen) {
      roomPatterns.clear();
      roomPatternGeneration = gen;
    }
    const material = roomMaterial(zone);
    const key = `${material}|${color}|${gen}`;
    let pattern = roomPatterns.get(key);
    if (pattern === undefined) {
      const tile = paintRoomTile(material, color, PALETTE[look], level);
      pattern = ctx.createPattern(tile, 'repeat');
      releaseCanvas(tile);
      roomPatterns.set(key, pattern);
    }
    pattern?.setTransform(new DOMMatrix([1 / level, 0, 0, 1 / level, zone.x, zone.y]));
    return pattern;
  }

  /** Blits a world-space offscreen canvas onto `ctx`. When `layerScale` matches the current transform scale
   * (1:1 device pixels, true throughout steady state and panning up to ART_SCALE), copies only the visible
   * viewport sub-rectangle under identity transform at integer pixel offsets — zero resampling and zero
   * bicubic overhead. When zoomed past ART_SCALE or mid-zoom, blits with fast bilinear smoothing. */
  function blitWorldLayer(ctx: CanvasRenderingContext2D, canvas: HTMLCanvasElement, layout: OfficeLayout, layerScale: number) {
    const m = ctx.getTransform();
    ctx.globalAlpha = 1;
    if (Math.abs(m.a - layerScale) < 1e-3 && Math.abs(m.d - layerScale) < 1e-3 && m.b === 0 && m.c === 0) {
      const dx = Math.max(0, Math.round(m.e));
      const dy = Math.max(0, Math.round(m.f));
      const sx = Math.max(0, Math.round(-m.e));
      const sy = Math.max(0, Math.round(-m.f));
      const cw = Math.min(canvas.width - sx, ctx.canvas.width - dx);
      const ch = Math.min(canvas.height - sy, ctx.canvas.height - dy);
      if (cw > 0 && ch > 0) {
        ctx.setTransform(1, 0, 0, 1, 0, 0);
        if (dx > 0 || dy > 0 || dx + cw < ctx.canvas.width || dy + ch < ctx.canvas.height) {
          ctx.fillStyle = '#1c140e';
          ctx.fillRect(0, 0, ctx.canvas.width, ctx.canvas.height);
        }
        ctx.drawImage(canvas, sx, sy, cw, ch, dx, dy, cw, ch);
        ctx.setTransform(m);
      }
      return;
    }
    const prevQuality = ctx.imageSmoothingQuality;
    ctx.imageSmoothingQuality = 'low';
    ctx.drawImage(canvas, 0, 0, layout.width, layout.height);
    ctx.imageSmoothingQuality = prevQuality;
  }

  /** Draws the static floor into a world-space offscreen layer rasterized at exact viewport density
   * (`Math.min(devicePerUnit, ART_SCALE)`), making it BOTH 100% pan-invariant AND a 1:1 zero-resample pixel copy
   * on steady and panned frames. While zooming across scales, immediately blits the cached mip with fast bilinear
   * filtering and upgrades once the zoom settles for one frame. Empty `contentKey` draws directly. */
  function drawFloorCached(
    ctx: CanvasRenderingContext2D,
    layout: OfficeLayout,
    contentKey: string,
    devicePerUnit: number,
    paint: (target: CanvasRenderingContext2D) => void,
  ) {
    const slot = floorLayer;
    if (!contentKey) {
      slot.pending = '';
      slot.direct += 1;
      paint(ctx);
      return;
    }
    const maxScaleForExtent = Math.min(
      MAX_LAYER_DIMENSION / Math.max(1, layout.width),
      MAX_LAYER_DIMENSION / Math.max(1, layout.height),
    );
    const rasterScale = Math.min(devicePerUnit, ART_SCALE, maxScaleForExtent);
    if (!Number.isFinite(rasterScale) || rasterScale <= 0) {
      slot.direct += 1;
      paint(ctx);
      return;
    }
    const scaleTag = rasterScale.toFixed(4);
    const fullKey = `${contentKey}|${scaleTag}`;
    if (slot.canvas && slot.key === fullKey) {
      slot.pending = fullKey;
      slot.hits += 1;
      blitWorldLayer(ctx, slot.canvas, layout, slot.scale);
      return;
    }
    // Same floor content while actively zooming: reuse existing cached layer for one frame (zero zoom stutter).
    if (slot.canvas && slot.contentKey === contentKey && slot.pending !== fullKey) {
      slot.pending = fullKey;
      slot.hits += 1;
      blitWorldLayer(ctx, slot.canvas, layout, slot.scale);
      return;
    }
    const width = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.ceil(layout.width * rasterScale)));
    const height = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.ceil(layout.height * rasterScale)));
    const canvas = slot.canvas ?? document.createElement('canvas');
    slot.canvas = canvas;
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
    }
    const target = canvas.getContext('2d');
    if (!target) {
      slot.direct += 1;
      paint(ctx);
      return;
    }
    target.setTransform(1, 0, 0, 1, 0, 0);
    target.clearRect(0, 0, width, height);
    target.setTransform(rasterScale, 0, 0, rasterScale, 0, 0);
    target.imageSmoothingEnabled = true;
    target.imageSmoothingQuality = 'high';
    paint(target);
    slot.key = fullKey;
    slot.contentKey = contentKey;
    slot.pending = fullKey;
    slot.scale = rasterScale;
    slot.builds += 1;
    blitWorldLayer(ctx, canvas, layout, rasterScale);
  }

  /** Draws the time-of-day atmospheric grade directly using cached gradients & pre-baked lamp glow sprites
   * (zero 23 MB full-canvas offscreen buffer and zero transparent-pixel overdraw), tracking gradient cache reuse
   * in `lightLayer` metrics. */
  function drawGradeLayer(
    ctx: CanvasRenderingContext2D,
    _layout: OfficeLayout,
    key: string,
    paint: (target: CanvasRenderingContext2D) => void,
  ) {
    const slot = lightLayer;
    if (!key) {
      slot.direct += 1;
    } else if (slot.key !== key) {
      slot.key = key;
      slot.contentKey = key;
      slot.builds += 1;
    } else {
      slot.hits += 1;
    }
    paint(ctx);
  }

  function podLayer(atlas: Atlas, atlasTheme: string, zoneKey: string, index: number, level: number, layout: OfficeLayout): HTMLCanvasElement | null {
    const gen = `${atlasTheme}|${level}`;
    if (podGeneration !== gen) {
      releaseCanvasMap(podLayers);
      podGeneration = gen;
    }
    const zone = layout.zones.find(each => each.key === zoneKey);
    const pod = zone?.pods[index];
    if (!zone || !pod) return null;
    const key = `${gen}|${zoneKey}|${index}`;
    let layer = podLayers.get(key);
    if (layer) return layer;
    layer = document.createElement('canvas');
    layer.width = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.round((pod.w + POD_BLEED * 2) * level)));
    layer.height = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.round((pod.h + POD_BLEED * 2) * level)));
    const ctx = layer.getContext('2d');
    if (!ctx) { releaseCanvas(layer); return null; }
    ctx.scale(level, level);
    ctx.imageSmoothingQuality = 'high';
    const perPod = SEATS_PER_POD;
    const seats = zone.seats.slice(index * perPod, (index + 1) * perPod);
    const seed = stableHash(zoneKey);
    paintPod(ctx, atlas, pod, seats, seat => Math.floor(seeded(seed + index * perPod + seat)() * CLUTTER_CHOICES));
    podLayers.set(key, layer);
    return layer;
  }

  function windowLayer(atlas: Atlas, atlasTheme: string, index: number, hour: number, level: number): HTMLCanvasElement | null {
    const gen = `${atlasTheme}|${level}|${hour}`;
    if (windowGeneration !== gen) {
      releaseCanvasMap(windowLayers);
      windowGeneration = gen;
    }
    const key = `${gen}|${index}`;
    let layer = windowLayers.get(key);
    if (layer) return layer;
    const prop = atlas.props.window;
    if (!prop) return null;
    layer = document.createElement('canvas');
    layer.width = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.round(prop.size[0] * level)));
    layer.height = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.round(prop.size[1] * level)));
    const ctx = layer.getContext('2d');
    if (!ctx) { releaseCanvas(layer); return null; }
    ctx.scale(level, level);
    paintWindow(ctx, atlas, hour, index);
    windowLayers.set(key, layer);
    return layer;
  }

  /** A sheet at the pod layers' resolution (`level`, at most the art's own), painted once per sheet and level like a
   * mip level, so each person is drawn from it at about one to one: resampling the full-resolution sheet for every
   * person on every frame costs more than the rest of the frame together (a software-rasterized canvas stalls for
   * whole frames). The layer also gives every figure its die-cut sticker edge, a cream outline that separates people
   * from any floor in either theme. */
  function sheetLayer(url: string, sheet: CanvasImageSource & { width: number; height: number }, level: number): CanvasImageSource {
    const themeTag = url.includes('.dark.') ? 'dark' : 'light';
    const gen = `${themeTag}|${level}`;
    if (sheetGeneration !== gen) {
      releaseCanvasMap(sheetLayers);
      sheetGeneration = gen;
    }
    const own = sheet.width / (CELL.w * CELL.columns);
    const scale = Math.min(level, own);
    const key = `${url}|${scale}`;
    let layer = sheetLayers.get(key);
    if (layer) return layer;
    const width = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.round(CELL.w * CELL.columns * scale)));
    const height = Math.min(MAX_LAYER_DIMENSION, Math.max(1, Math.round(sheet.height * scale / own)));
    const plain = document.createElement('canvas');
    plain.width = width; plain.height = height;
    const plainCtx = plain.getContext('2d');
    layer = document.createElement('canvas');
    layer.width = width; layer.height = height;
    const ctx = layer.getContext('2d');
    if (!ctx || !plainCtx) { releaseCanvas(plain); releaseCanvas(layer); return sheet; }
    plainCtx.imageSmoothingQuality = 'high';
    plainCtx.drawImage(sheet, 0, 0, width, height);
    const edge = 1.15 * scale;
    for (let k = 0; k < 8; k += 1) ctx.drawImage(plain, Math.cos((k * Math.PI) / 4) * edge, Math.sin((k * Math.PI) / 4) * edge);
    ctx.globalCompositeOperation = 'source-in';
    ctx.fillStyle = url.includes('.dark.') ? '#f1e2c6' : '#fffaf0';
    ctx.fillRect(0, 0, width, height);
    ctx.globalCompositeOperation = 'source-over';
    ctx.drawImage(plain, 0, 0);
    releaseCanvas(plain);
    sheetLayers.set(key, layer);
    return layer;
  }

  /** Everything under the people that only a new floor plan, look, hour or zoom level changes. */
  function paintFloor(
    ctx: CanvasRenderingContext2D,
    layout: OfficeLayout,
    blend: Blend,
    atlas: Atlas | null,
    look: WorldTheme,
    level: number,
    hour: number,
    teams: ReadonlyMap<string, Team>,
    reveal: number,
    furniture: number,
  ) {
    const palette = PALETTE[look];
    const zoneAlpha = (key: string) => blend.zoneAlpha.get(key) ?? 1;
    const { planks } = prepare(ctx, level, look);
    const glass = PROPS.window.slots?.glass ?? [0, 0, 196, 44];
    const windows = windowSlots(layout.width, glass);
    ctx.globalAlpha = reveal;
    drawFloor(ctx, layout, planks, palette);
    drawWall(ctx, layout, palette);
    if (atlas) {
      ctx.globalAlpha = reveal * furniture;
      windows.forEach((pane, index) => {
        const layer = windowLayer(atlas, look, index, hour, level);
        const prop = PROPS.window;
        if (layer) ctx.drawImage(layer, pane.x - prop.anchor[0] - glass[0], pane.y - prop.anchor[1] - glass[1], prop.size[0], prop.size[1]);
      });
    }
    for (const zone of layout.zones) {
      ctx.globalAlpha = reveal * zoneAlpha(zone.key);
      const color = teams.get(zone.key)?.color || '#8f7ae6';
      drawRoom(ctx, zone, color, palette, roomPattern(ctx, zone, color, look, level));
      drawRoomDecor(ctx, atlas, zone, color, palette);
    }
    ctx.globalAlpha = reveal;
    drawCommons(ctx, atlas, layout, palette, key => blend.decorAlpha.get(key) ?? 1);

    if (atlas) {
      ctx.globalAlpha = reveal * furniture;
      const routers = new Set([...teams.values()].filter(team => team.kind === 'router').map(team => team.key));
      drawFurniture(ctx, atlas, layout, routers, zoneAlpha, key => blend.decorAlpha.get(key) ?? 1, blend.watchdogAlpha);
      for (const zone of layout.zones) {
        zone.pods.forEach((pod, index) => {
          const layer = podLayer(atlas, look, zone.key, index, level, layout);
          // A soft shadow the pod casts away from the window wall, so the desks stand on the floor.
          ctx.globalAlpha = reveal * furniture * zoneAlpha(zone.key) * (blend.podAlpha.get(`${zone.key}:${index}`) ?? 1);
          ctx.fillStyle = `rgba(${palette.shade}, ${palette.daylight ? 0.045 : 0.1})`;
          for (const grow of [10, 6, 2]) { rr(ctx, pod.x + 6 - grow, pod.y + 26 - grow / 2, pod.w - 12 + grow * 2, pod.h - 40 + grow * 1.5, 14); ctx.fill(); }
          if (!layer) return;
          const fading = blend.podAlpha.get(`${zone.key}:${index}`);
          ctx.globalAlpha = reveal * furniture * zoneAlpha(zone.key) * (fading ?? 1);
          // A pod arriving or leaving in a room that is still growing or shrinking stays inside the room.
          drawInside(ctx, layer, 0, 0, layer.width, layer.height, pod.x - POD_BLEED, pod.y - POD_BLEED, pod.w + POD_BLEED * 2,
            pod.h + POD_BLEED * 2, fading === undefined ? null : zone);
        });
      }
    }
    ctx.globalAlpha = 1;
  }

  return {
    zonesMap,
    cachedLights,
    drawFloorLayer(
      ctx: CanvasRenderingContext2D,
      layout: OfficeLayout,
      contentKey: string,
      devicePerUnit: number,
      paint: (target: CanvasRenderingContext2D) => void,
    ) {
      drawFloorCached(ctx, layout, contentKey, devicePerUnit, paint);
    },
    drawGradeLayer,
    sheetLayer,
    paintFloor,
    layerCounts() {
      const counts = (slot: CachedLayer) => ({ hits: slot.hits, builds: slot.builds, direct: slot.direct });
      return { floor: counts(floorLayer), light: counts(lightLayer) };
    },
    clear() {
      releaseCanvasMap(podLayers);
      releaseCanvasMap(windowLayers);
      releaseCanvasMap(sheetLayers);
      roomPatterns.clear();
      podGeneration = windowGeneration = sheetGeneration = roomPatternGeneration = '';
      patterns = null;
      zoneByKey.clear();
      zoneCacheLayout = null;
      lightsCache = { key: '', lights: [] };
      releaseCanvas(floorLayer.canvas);
      releaseCanvas(lightLayer.canvas);
      floorLayer.canvas = lightLayer.canvas = null;
      floorLayer.key = floorLayer.contentKey = floorLayer.pending = '';
      floorLayer.scale = 0;
      lightLayer.key = lightLayer.contentKey = lightLayer.pending = '';
      lightLayer.scale = 0;
    },
  };
}

export type SceneLayerStore = ReturnType<typeof createSceneLayerStore>;
