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
  | { kind: 'person'; id: string; mode?: 'brief' | 'chat' }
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
}

export interface WorldScenePorts {
  open(target: OpenTarget): void;
  /** Ask the stage for a frame (new art decoded, a walk planned outside the loop). */
  wake(): void;
  camera: Camera;
  fontFamily: string;
  text: WorldSceneText;
  art: WorldArt;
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

/** A full-view layer in device pixels: `key` names what it holds, `pending` the key the previous frame wanted;
 * the counts say how often frames blitted it, rebuilt it or drew the content directly. */
export interface CachedLayer {
  canvas: HTMLCanvasElement | null;
  key: string;
  pending: string;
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

/** Owns the scene's cached canvas layers, repeating floor/room patterns, mipmapped sprite sheets, and layout caches. */
export function createSceneLayerStore() {
  const podLayers = new Map<string, HTMLCanvasElement>();
  const windowLayers = new Map<string, HTMLCanvasElement>();
  const sheetLayers = new Map<string, HTMLCanvasElement>();
  const roomPatterns = new Map<string, CanvasPattern | null>();
  let patterns: { key: string; planks: CanvasPattern | null } | null = null;
  let zoneCacheLayout: OfficeLayout | null = null;
  let zoneByKey = new Map<string, ZoneLayout>();
  let lightsCache: { key: string; lights: Light[] } = { key: '', lights: [] };
  const floorLayer: CachedLayer = { canvas: null, key: '', pending: '', hits: 0, builds: 0, direct: 0 };
  const lightLayer: CachedLayer = { canvas: null, key: '', pending: '', hits: 0, builds: 0, direct: 0 };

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
    patterns = { key, planks };
    return patterns;
  }

  /** A room's floor material as a pattern in scene units, anchored to the room so it rides with it in a blend. */
  function roomPattern(ctx: CanvasRenderingContext2D, zone: ZoneLayout, color: string, look: WorldTheme, level: number): CanvasPattern | null {
    const material = roomMaterial(zone);
    const key = `${material}|${color}|${look}|${level}`;
    let pattern = roomPatterns.get(key);
    if (pattern === undefined) {
      pattern = ctx.createPattern(paintRoomTile(material, color, PALETTE[look], level), 'repeat');
      roomPatterns.set(key, pattern);
    }
    pattern?.setTransform(new DOMMatrix([1 / level, 0, 0, 1 / level, zone.x, zone.y]));
    return pattern;
  }

  /** Draws a full-view layer from its cache when `key` (camera transform and content) is unchanged; rebuilds the
   * cache once a key has held for a frame, so a moving camera or a floor that is still fading or blending draws
   * directly instead of rebuilding every frame. An empty key always draws directly. */
  function drawCached(ctx: CanvasRenderingContext2D, slot: CachedLayer, key: string, paint: (target: CanvasRenderingContext2D) => void) {
    if (key && slot.key !== key && slot.pending === key) {
      const canvas = slot.canvas ?? document.createElement('canvas');
      slot.canvas = canvas;
      if (canvas.width !== ctx.canvas.width || canvas.height !== ctx.canvas.height) {
        canvas.width = ctx.canvas.width;
        canvas.height = ctx.canvas.height;
      }
      const target = canvas.getContext('2d');
      if (target) {
        target.setTransform(1, 0, 0, 1, 0, 0);
        target.clearRect(0, 0, canvas.width, canvas.height);
        target.setTransform(ctx.getTransform());
        target.imageSmoothingEnabled = true;
        target.imageSmoothingQuality = 'high';
        paint(target);
        slot.key = key;
        slot.builds += 1;
      }
    }
    slot.pending = key;
    if (!key || slot.key !== key || !slot.canvas) { slot.direct += 1; paint(ctx); return; }
    slot.hits += 1;
    const transform = ctx.getTransform();
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.globalAlpha = 1;
    ctx.drawImage(slot.canvas, 0, 0);
    ctx.setTransform(transform);
  }

  /** The grade is always drawn into its own layer, rebuilt when `key` changes and every frame while it is empty
   * (floor moving), so a settled frame blits it. */
  function drawGradeLayer(ctx: CanvasRenderingContext2D, key: string, paint: (target: CanvasRenderingContext2D) => void) {
    const slot = lightLayer;
    if (!key || slot.key !== key || !slot.canvas) {
      const canvas = slot.canvas ?? document.createElement('canvas');
      slot.canvas = canvas;
      if (canvas.width !== ctx.canvas.width || canvas.height !== ctx.canvas.height) {
        canvas.width = ctx.canvas.width;
        canvas.height = ctx.canvas.height;
      }
      const target = canvas.getContext('2d');
      if (!target) return;
      target.setTransform(1, 0, 0, 1, 0, 0);
      target.clearRect(0, 0, canvas.width, canvas.height);
      target.setTransform(ctx.getTransform());
      paint(target);
      slot.key = key;
      if (key) slot.builds += 1; else slot.direct += 1;
    } else slot.hits += 1;
    const transform = ctx.getTransform();
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.drawImage(slot.canvas, 0, 0);
    ctx.setTransform(transform);
  }

  function podLayer(atlas: Atlas, atlasTheme: string, zoneKey: string, index: number, level: number, layout: OfficeLayout): HTMLCanvasElement | null {
    const zone = layout.zones.find(each => each.key === zoneKey);
    const pod = zone?.pods[index];
    if (!zone || !pod) return null;
    const key = `${atlasTheme}|${level}|${zoneKey}|${index}`;
    let layer = podLayers.get(key);
    if (layer) return layer;
    layer = document.createElement('canvas');
    layer.width = Math.round((pod.w + POD_BLEED * 2) * level);
    layer.height = Math.round((pod.h + POD_BLEED * 2) * level);
    const ctx = layer.getContext('2d');
    if (!ctx) return null;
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
    const key = `${atlasTheme}|${level}|${index}|${hour}`;
    let layer = windowLayers.get(key);
    if (layer) return layer;
    const prop = atlas.props.window;
    if (!prop) return null;
    layer = document.createElement('canvas');
    layer.width = Math.round(prop.size[0] * level);
    layer.height = Math.round(prop.size[1] * level);
    const ctx = layer.getContext('2d');
    if (!ctx) return null;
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
    const own = sheet.width / (CELL.w * CELL.columns);
    const scale = Math.min(level, own);
    const key = `${url}|${scale}`;
    let layer = sheetLayers.get(key);
    if (layer) return layer;
    const width = Math.max(1, Math.round(CELL.w * CELL.columns * scale));
    const height = Math.max(1, Math.round(sheet.height * scale / own));
    const plain = document.createElement('canvas');
    plain.width = width; plain.height = height;
    const plainCtx = plain.getContext('2d');
    layer = document.createElement('canvas');
    layer.width = width; layer.height = height;
    const ctx = layer.getContext('2d');
    if (!ctx || !plainCtx) return sheet;
    plainCtx.imageSmoothingQuality = 'high';
    plainCtx.drawImage(sheet, 0, 0, width, height);
    const edge = 1.15 * scale;
    for (let k = 0; k < 8; k += 1) ctx.drawImage(plain, Math.cos((k * Math.PI) / 4) * edge, Math.sin((k * Math.PI) / 4) * edge);
    ctx.globalCompositeOperation = 'source-in';
    ctx.fillStyle = url.includes('.dark.') ? '#f1e2c6' : '#fffaf0';
    ctx.fillRect(0, 0, width, height);
    ctx.globalCompositeOperation = 'source-over';
    ctx.drawImage(plain, 0, 0);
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
    drawFloorLayer(ctx: CanvasRenderingContext2D, key: string, paint: (target: CanvasRenderingContext2D) => void) {
      drawCached(ctx, floorLayer, key, paint);
    },
    drawGradeLayer,
    sheetLayer,
    paintFloor,
    layerCounts() {
      const counts = (slot: CachedLayer) => ({ hits: slot.hits, builds: slot.builds, direct: slot.direct });
      return { floor: counts(floorLayer), light: counts(lightLayer) };
    },
    clear() {
      podLayers.clear();
      windowLayers.clear();
      sheetLayers.clear();
      roomPatterns.clear();
      patterns = null;
      zoneByKey.clear();
      zoneCacheLayout = null;
      lightsCache = { key: '', lights: [] };
      floorLayer.canvas = lightLayer.canvas = null;
    },
  };
}

export type SceneLayerStore = ReturnType<typeof createSceneLayerStore>;
