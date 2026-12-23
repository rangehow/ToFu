/** Office life drawn over the floor every frame: what each person is doing, at a glance and in motion.
 * - A name tag per person (a status light and a short name; leads edged in their team colour), so the floor reads
 *   as a status board without hovering. A Worker's tag never outgrows its desk: it shows the lead clause of the
 *   name (`tagLabels`), cut at a word, and the whole name is in the tooltip and the panel.
 * - Status in the scene: a faint screen glow once the evening dims the room (red for an exception), a thought
 *   bubble with travelling dots while assigned work waits, a red pulse and a shake for an exception, steam over an
 *   idle desk, confetti when a delivery lands. Raised hands and the cheer are the sheets' own cells.
 * Every motion is a pure function of time and a per-person phase, so reduced motion simply draws time zero.
 * Pure drawing plus a small particle list; entry points: STATUS_COLOR, glow, nameTag, tagBox, tagLabels, packLines,
 * thinking, alarmRing, steam, createParticles. */
import { POD_COLUMNS, SEAT_PITCH, TAG_FONT, TAG_GAP, TAG_LEAD_PILL, TAG_MIN_PX, TAG_PILL, type Rect } from './layout';
import { rr, type Ctx } from './paint';
import { fitLabel } from './label-fit';
import type { WageTier } from './payroll';

export type Status = 'working' | 'waiting' | 'blocked' | 'idle' | 'decision' | 'exception' | 'delivering';
/** Status lights. Decision amber, exception red and deliverable gold are the art's reserved signal hues. */
export const STATUS_COLOR: Readonly<Record<Status, string>> = {
  working: '#5fd37a', waiting: '#9aa7ff', blocked: '#d98a4e', idle: '#a89c8a', decision: '#F4B740', exception: '#e5534b', delivering: '#E8B04A',
};
const INK = '#2a1d14';
const CREAM = '#fbf1da';

const glows = new Map<string, HTMLCanvasElement>();
/** A soft round light of `color` laid over what is under it, `r` units in radius. Never additive: an added light
 * blooms to white over a lit floor and reads as glare. */
export function glow(ctx: Ctx, color: string, x: number, y: number, r: number, alpha: number) {
  let sprite = glows.get(color);
  if (!sprite) {
    sprite = document.createElement('canvas');
    sprite.width = sprite.height = 64;
    const g = sprite.getContext('2d');
    if (g) {
      const gradient = g.createRadialGradient(32, 32, 0, 32, 32, 32);
      gradient.addColorStop(0, color); gradient.addColorStop(0.35, `${color}88`); gradient.addColorStop(1, `${color}00`);
      g.fillStyle = gradient; g.fillRect(0, 0, 64, 64);
    }
    glows.set(color, sprite);
  }
  const base = ctx.globalAlpha;
  ctx.globalAlpha = base * alpha;
  ctx.drawImage(sprite, x - r, y - r, r * 2, r * 2);
  ctx.globalAlpha = base;
}

/** Smooth noise in 0..1 for flicker: a sum of incommensurate sines (no state, so reduced motion is time zero). */
export function flicker(t: number, phase: number): number {
  return 0.5 + 0.22 * Math.sin(t * 0.0071 + phase) + 0.16 * Math.sin(t * 0.0193 + phase * 2.3) + 0.12 * Math.sin(t * 0.0517 + phase * 0.7);
}

const MAX_FONT_CACHE_ENTRIES = 500;
function setBounded<K, V>(map: Map<K, V>, key: K, value: V, max = MAX_FONT_CACHE_ENTRIES): void {
  if (map.has(key)) {
    map.delete(key);
  } else if (map.size >= max) {
    const oldest = map.keys().next().value;
    if (oldest !== undefined) map.delete(oldest);
  }
  map.set(key, value);
}

let measureCtx: CanvasRenderingContext2D | null = null;
/** Text widths and fitted names per font; only the two fonts in use (Worker and lead tags at the current zoom) are
 * kept, so zooming never grows the cache. */
const byFont = new Map<string, { widths: Map<string, number>; fitted: Map<string, { max: number; text: string }> }>();
function cache(font: string) {
  let entry = byFont.get(font);
  if (!entry) {
    if (byFont.size >= 2) byFont.delete(byFont.keys().next().value!);
    entry = { widths: new Map(), fitted: new Map() };
    byFont.set(font, entry);
  }
  return entry;
}
function measured(font: string, text: string): number {
  const { widths } = cache(font);
  let width = widths.get(text);
  if (width === undefined) {
    measureCtx ??= document.createElement('canvas').getContext('2d');
    if (!measureCtx) return text.length * 5;
    measureCtx.font = font;
    width = measureCtx.measureText(text).width;
    setBounded(widths, text, width);
  }
  return width;
}
/** `text` cut to `max` pixels: at the last whole word that fits, or by character when not even the first word
 * does. */
function fitted(font: string, text: string, max: number): string {
  const known = cache(font).fitted.get(text);
  if (known?.max === max) return known.text;
  const value = fitLabel(text, max, candidate => measured(font, candidate));
  setBounded(cache(font).fitted, text, { max, text: value });
  return value;
}

/** The lead clause of a name: the words before its first colon, dash, bracket or sentence break (an all-capitals
 * marker such as "URGENT:" is skipped), so a tag that must be short still says something whole. */
function leadClause(name: string): { head: string; rest: string } {
  const match = /^(.+?)(?:\s*:\s+|\s*：\s*|\s+[—–-]\s+|\s+\(|[;；。]\s*|\.\s+)(.+)$/su.exec(name.trim());
  if (!match) return { head: name.trim(), rest: '' };
  if (/^[A-Z]+$/.test(match[1])) return leadClause(match[2]);
  return { head: match[1], rest: match[2] };
}

/** What each tag of a team says, index-aligned with `names`: the lead clause of each name, or the clause after it
 * where two or more names share their lead ("Multi-device: tool routing" and "Multi-device: node program" read
 * "tool routing" and "node program"). */
export function tagLabels(names: ReadonlyArray<string>): string[] {
  const clauses = names.map(leadClause);
  const count = new Map<string, number>();
  for (const clause of clauses) count.set(clause.head, (count.get(clause.head) ?? 0) + 1);
  return clauses.map(clause => ((count.get(clause.head) ?? 0) > 1 && clause.rest ? leadClause(clause.rest).head : clause.head));
}
/** The tag's text size in CSS pixels: the art's TAG_FONT units at the camera's scale, never below the UI's
 * smallest legible size, so a zoomed-out floor keeps readable names (layout.ts keeps the floor for them). */
export const tagPixels = (pixel: number) => Math.max(TAG_MIN_PX, TAG_FONT / pixel);
const tagFont = (family: string, lead: boolean, size: number) => `${lead ? 750 : 600} ${(lead ? size * 1.1 : size).toFixed(1)}px ${family}`;
const tagInset = (lead: boolean) => lead ? 13 : 10;
const TAG_END_PAD = 5;

/** The tag of `name` centred on (x, y) in scene units at `pixel` units per CSS pixel: its box in scene units
 * (what the scene adds to the person's hit box) and its text. A Worker's tag is at most two desks wide, so the tags
 * of a desk row take at most two lines, neighbours alternating where they would touch; a lead's head desk has the
 * pod row's width. */
export function tagBox(family: string, name: string, lead: boolean, x: number, y: number, pixel: number) {
  const size = tagPixels(pixel), k = size / TAG_FONT;
  const font = tagFont(family, lead, size);
  // Two tags two desks apart on one line keep TAG_GAP between them; one pixel more absorbs rounding.
  const room = lead ? (SEAT_PITCH * POD_COLUMNS) / pixel : (SEAT_PITCH * 2) / pixel - TAG_GAP - 1;
  const padding = (tagInset(lead) + TAG_END_PAD) * k;
  const fittedName = fitted(font, name, room - padding);
  // An ellipsis on its own conveys nothing on a distant desk; keep just its status light.
  const text = fittedName === '…' ? '' : fittedName;
  const w = (text ? measured(font, text) + padding : Math.min(room, tagInset(lead) * k)) * pixel;
  const h = (lead ? TAG_LEAD_PILL : TAG_PILL) * k * pixel;
  return { x: x - w / 2, y: y - h / 2, w, h, text, font };
}

/** Lines for spans along one row (index-aligned with `spans`): taken left to right, each span goes on the innermost
 * line where it starts at least `gap` after the last span there, so only spans that would touch move outward. */
export function packLines(spans: ReadonlyArray<{ left: number; right: number }>, gap: number): number[] {
  const lines = new Array<number>(spans.length);
  const ends: number[] = [];
  for (const index of spans.map((_, at) => at).sort((a, b) => spans[a].left - spans[b].left)) {
    const span = spans[index];
    let line = ends.findIndex(end => end + gap <= span.left);
    if (line < 0) line = ends.push(span.right) - 1;
    else ends[line] = span.right;
    lines[index] = line;
  }
  return lines;
}

let tagSpriteBucket = '';
const tagSprites = new Map<string, { canvas: HTMLCanvasElement; w: number; h: number }>();

/** A name tag in screen pixels (call under the screen transform; (x, y) is the projected centre): a pill with a
 * status light and the name; a lead has a team-colour rail. In the light theme the tag is cream with ink
 * text, so a busy floor is not peppered with dark labels; in the dark theme it is walnut with cream text. `pulse`
 * (0..1) breathes the light of someone asking the owner, the one state that waits on them.
 * Static pill + text glyphs are rasterized once per (zoom, dpr) bucket and blitted 1:1 on subsequent frames. */
export function nameTag(ctx: Ctx, family: string, name: string, status: Status, lead: boolean, team: string,
  x: number, y: number, pulse: number, pixel: number, light: boolean) {
  const k = tagPixels(pixel) / TAG_FONT;
  const world = tagBox(family, name, lead, 0, 0, pixel);
  const w = world.w / pixel, h = world.h / pixel;
  const drawX = Math.round(x - w / 2), drawY = Math.round(y - h / 2);
  const density = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1;
  const bucket = `${family}|${pixel.toFixed(4)}|${density}`;
  if (bucket !== tagSpriteBucket) {
    tagSpriteBucket = bucket;
    tagSprites.clear();
  }
  const color = STATUS_COLOR[status];
  const dotOffsetX = world.text ? (lead ? 8.5 : 5.5) * k : w / 2;
  const spriteKey = `${world.text}\0${status}\0${lead ? 1 : 0}\0${lead ? team : ''}\0${light ? 1 : 0}`;
  let cached = tagSprites.get(spriteKey);
  if (!cached && typeof document !== 'undefined') {
    const pad = 2;
    const cw = Math.ceil((w + pad * 2) * density);
    const ch = Math.ceil((h + pad * 2) * density);
    const off = document.createElement('canvas');
    off.width = cw;
    off.height = ch;
    const g = off.getContext('2d');
    if (g) {
      g.scale(density, density);
      const radius = (lead ? 4 : 3) * k;
      if (lead) {
        g.fillStyle = light ? 'rgba(74, 46, 24, 0.16)' : 'rgba(8, 5, 3, 0.3)';
        rr(g, pad, pad + 1, w, h, radius); g.fill();
      }
      g.fillStyle = light ? (lead ? '#fffbf1' : '#f5efe2') : (lead ? '#302219' : '#261b15');
      rr(g, pad, pad, w, h, radius); g.fill();
      g.strokeStyle = light ? 'rgba(90, 62, 40, 0.25)' : 'rgba(255, 236, 206, 0.22)'; g.lineWidth = 1; g.stroke();
      if (lead && world.text) {
        g.fillStyle = team;
        rr(g, pad + 2 * k, pad + 3 * k, 1.7 * k, h - 6 * k, k); g.fill();
      }
      g.fillStyle = color; g.beginPath(); g.arc(pad + dotOffsetX, pad + h / 2, 2.2 * k, 0, Math.PI * 2); g.fill();
      if (light) { g.strokeStyle = 'rgba(42, 29, 20, 0.28)'; g.lineWidth = 0.8; g.stroke(); }
      g.fillStyle = light ? INK : CREAM; g.font = world.font; g.textAlign = 'left'; g.textBaseline = 'middle';
      if (world.text) g.fillText(world.text, pad + tagInset(lead) * k, pad + h / 2 + 0.5);
      cached = { canvas: off, w: cw / density, h: ch / density };
      setBounded(tagSprites, spriteKey, cached);
    }
  }
  if (cached) {
    ctx.drawImage(cached.canvas, drawX - 2, drawY - 2, cached.w, cached.h);
    if (pulse > 0) {
      const base = ctx.globalAlpha;
      ctx.fillStyle = color;
      ctx.globalAlpha = base * 0.35 * pulse;
      ctx.beginPath(); ctx.arc(drawX + dotOffsetX, drawY + h / 2, 3.8 * k, 0, Math.PI * 2); ctx.fill();
      ctx.globalAlpha = base;
    }
    return;
  }
  const box = { x: drawX, y: drawY, w, h };
  const radius = (lead ? 4 : 3) * k;
  if (lead) {
    ctx.fillStyle = light ? 'rgba(74, 46, 24, 0.16)' : 'rgba(8, 5, 3, 0.3)';
    rr(ctx, box.x, box.y + 1, box.w, box.h, radius); ctx.fill();
  }
  ctx.fillStyle = light ? (lead ? '#fffbf1' : '#f5efe2') : (lead ? '#302219' : '#261b15');
  rr(ctx, box.x, box.y, box.w, box.h, radius); ctx.fill();
  ctx.strokeStyle = light ? 'rgba(90, 62, 40, 0.25)' : 'rgba(255, 236, 206, 0.22)'; ctx.lineWidth = 1; ctx.stroke();
  if (lead && world.text) {
    ctx.fillStyle = team;
    rr(ctx, box.x + 2 * k, box.y + 3 * k, 1.7 * k, box.h - 6 * k, k); ctx.fill();
  }
  const dot = { x: box.x + dotOffsetX, y: box.y + box.h / 2 };
  if (pulse > 0) { ctx.fillStyle = color; ctx.globalAlpha *= 0.35 * pulse; ctx.beginPath(); ctx.arc(dot.x, dot.y, 3.8 * k, 0, Math.PI * 2); ctx.fill(); ctx.globalAlpha /= 0.35 * pulse; }
  ctx.fillStyle = color; ctx.beginPath(); ctx.arc(dot.x, dot.y, 2.2 * k, 0, Math.PI * 2); ctx.fill();
  if (light) { ctx.strokeStyle = 'rgba(42, 29, 20, 0.28)'; ctx.lineWidth = 0.8; ctx.stroke(); }
  ctx.fillStyle = light ? INK : CREAM; ctx.font = world.font; ctx.textAlign = 'left'; ctx.textBaseline = 'middle';
  if (world.text) ctx.fillText(world.text, box.x + tagInset(lead) * k, box.y + box.h / 2 + 0.5);
}

/** A thought bubble with three dots that light up in turn (assigned work waiting), its tail at (x, y). */
export function thinking(ctx: Ctx, x: number, y: number, t: number) {
  const w = 20, h = 11, left = x - w / 2 + 4, top = y - h - 5;
  ctx.fillStyle = 'rgba(12, 8, 5, 0.25)'; rr(ctx, left + 0.6, top + 1, w, h, 5.5); ctx.fill();
  ctx.fillStyle = '#fbf7ff'; rr(ctx, left, top, w, h, 5.5); ctx.fill();
  ctx.strokeStyle = '#5a5f8a'; ctx.lineWidth = 0.9; ctx.stroke();
  ctx.beginPath(); ctx.arc(x + 1, y - 3, 1.8, 0, Math.PI * 2); ctx.fillStyle = '#fbf7ff'; ctx.fill(); ctx.stroke();
  const lit = Math.floor(t / 360) % 4;
  for (let k = 0; k < 3; k += 1) {
    ctx.fillStyle = k === lit ? '#5a63c8' : '#b9bde6';
    ctx.beginPath(); ctx.arc(left + 5 + k * 5, top + h / 2 - (k === lit ? 0.8 : 0), 1.5, 0, Math.PI * 2); ctx.fill();
  }
}

/** A warm-amber pause badge over a blocked or quota-suspended worker, visually distinct from queued dots. */
export function blockedBubble(ctx: Ctx, x: number, y: number, t: number) {
  const w = 18, h = 11, left = x - w / 2 + 4, top = y - h - 5;
  const base = ctx.globalAlpha;
  const pulse = t ? 0.82 + 0.18 * Math.sin(t / 460) : 1;
  ctx.fillStyle = 'rgba(12, 8, 5, 0.25)'; rr(ctx, left + 0.6, top + 1, w, h, 5.5); ctx.fill();
  ctx.fillStyle = '#fff4e6'; rr(ctx, left, top, w, h, 5.5); ctx.fill();
  ctx.strokeStyle = '#c46c2b'; ctx.lineWidth = 0.95; ctx.stroke();
  ctx.beginPath(); ctx.arc(x + 1, y - 3, 1.8, 0, Math.PI * 2); ctx.fillStyle = '#fff4e6'; ctx.fill(); ctx.stroke();
  ctx.globalAlpha = base * pulse;
  ctx.fillStyle = '#c46c2b';
  rr(ctx, left + 5.8, top + 2.8, 2.2, 5.4, 0.8); ctx.fill();
  rr(ctx, left + 10, top + 2.8, 2.2, 5.4, 0.8); ctx.fill();
  ctx.globalAlpha = base;
}

/** A red ring pulsing out on the floor under someone with an exception. */
export function alarmRing(ctx: Ctx, x: number, y: number, t: number) {
  const k = (t % 1400) / 1400;
  const base = ctx.globalAlpha;
  ctx.strokeStyle = STATUS_COLOR.exception; ctx.lineWidth = 1.6;
  ctx.globalAlpha = base * (1 - k) * 0.9;
  ctx.beginPath(); ctx.ellipse(x, y, 10 + 12 * k, 3.5 + 4 * k, 0, 0, Math.PI * 2); ctx.stroke();
  ctx.globalAlpha = base * 0.35;
  ctx.fillStyle = STATUS_COLOR.exception; ctx.beginPath(); ctx.ellipse(x, y, 11, 3.8, 0, 0, Math.PI * 2); ctx.fill();
  ctx.globalAlpha = base;
}

/** Two wisps of steam rising from a cup at (x, y). */
export function steam(ctx: Ctx, x: number, y: number, t: number) {
  const base = ctx.globalAlpha;
  ctx.strokeStyle = '#ffffff'; ctx.lineWidth = 1.1; ctx.lineCap = 'round';
  for (let k = 0; k < 2; k += 1) {
    const age = ((t / 1600) + k * 0.5) % 1;
    ctx.globalAlpha = base * 0.55 * Math.sin(age * Math.PI);
    const sx = x - 1.5 + k * 3, sy = y - age * 9;
    ctx.beginPath(); ctx.moveTo(sx, sy);
    ctx.quadraticCurveTo(sx + 2 * Math.sin(age * 6 + k), sy - 3, sx, sy - 6); ctx.stroke();
  }
  ctx.globalAlpha = base; ctx.lineCap = 'butt';
}

interface Particle { x: number; y: number; vx: number; vy: number; spin: number; turn: number; color: string; age: number; life: number }
interface FloatPop { x: number; y: number; text: string; age: number; life: number }
const CONFETTI = ['#E8B04A', '#5fd37a', '#7cc4ff', '#ff8fb1', '#fbf1da', '#b48cff'];

/** Real daily salary envelope / gold coin stack placed on a Lead's desk corner. */
export function drawWageStack(ctx: Ctx, x: number, y: number, tier: WageTier, light: boolean) {
  if (tier <= 0) return;
  const base = ctx.globalAlpha;
  ctx.fillStyle = light ? 'rgba(58, 34, 14, 0.22)' : 'rgba(0, 0, 0, 0.35)';
  ctx.beginPath(); ctx.ellipse(x + 6, y + 6.5, 7.5, 2.4, 0, 0, Math.PI * 2); ctx.fill();
  // Tier 1: crisp cream salary envelope with brass wax seal.
  if (tier === 1) {
    rr(ctx, x, y, 12, 8, 1.5);
    ctx.fillStyle = '#f8efd8'; ctx.fill();
    ctx.strokeStyle = INK; ctx.lineWidth = 0.8; ctx.stroke();
    ctx.beginPath(); ctx.moveTo(x + 0.8, y + 0.8); ctx.lineTo(x + 6, y + 4.4); ctx.lineTo(x + 11.2, y + 0.8);
    ctx.strokeStyle = '#b9935a'; ctx.lineWidth = 0.7; ctx.stroke();
    ctx.fillStyle = '#e8b04a'; ctx.beginPath(); ctx.arc(x + 6, y + 4.4, 1.6, 0, Math.PI * 2); ctx.fill();
    ctx.globalAlpha = base;
    return;
  }
  const drawCoinColumn = (cx: number, cy: number, coins: number) => {
    for (let i = 0; i < coins; i += 1) {
      const oy = cy - i * 2.1;
      ctx.fillStyle = '#c88c28';
      ctx.beginPath(); ctx.ellipse(cx, oy + 1, 4.2, 1.9, 0, 0, Math.PI * 2); ctx.fill();
      ctx.fillStyle = i === coins - 1 ? '#f8d675' : '#e8b04a';
      ctx.beginPath(); ctx.ellipse(cx, oy, 4.2, 1.8, 0, 0, Math.PI * 2); ctx.fill();
      ctx.strokeStyle = INK; ctx.lineWidth = 0.55; ctx.stroke();
    }
  };
  if (tier === 2) {
    drawCoinColumn(x + 5, y + 4.5, 3);
  } else if (tier === 3) {
    drawCoinColumn(x + 3.5, y + 5, 4);
    drawCoinColumn(x + 9.5, y + 5.5, 3);
  } else {
    // Tier 4 (>= ¥50): brass coin tray + gold bars.
    rr(ctx, x - 2, y + 1, 16, 7.5, 2);
    ctx.fillStyle = '#5a3a22'; ctx.fill();
    ctx.strokeStyle = INK; ctx.lineWidth = 0.75; ctx.stroke();
    drawCoinColumn(x + 2.5, y + 4.5, 5);
    drawCoinColumn(x + 9.5, y + 5, 4);
    rr(ctx, x + 5.5, y - 4, 8, 4.2, 1);
    ctx.fillStyle = '#f8d675'; ctx.fill();
    ctx.strokeStyle = '#9a6816'; ctx.lineWidth = 0.6; ctx.stroke();
  }
  ctx.globalAlpha = base;
}

const badgeTextWidths = new Map<string, number>();

function measureBadgeWidth(ctx: Ctx, font: string, label: string): number {
  const key = `${font}\0${label}`;
  let width = badgeTextWidths.get(key);
  if (width === undefined) {
    width = ctx.measureText(label).width;
    badgeTextWidths.set(key, width);
  }
  return width;
}

/** Orbiting micro-agent orbs + compact badge for a conversation running active swarm sub-agents. */
export function drawSwarmOrbs(ctx: Ctx, x: number, y: number, running: number, queued: number, t: number, family: string) {
  const total = running + queued;
  if (total <= 0) return;
  const base = ctx.globalAlpha;
  const shown = Math.min(total, 4);
  for (let i = 0; i < shown; i += 1) {
    const angle = (t * 0.0024) + (i * Math.PI * 2) / shown;
    const ox = x + Math.cos(angle) * 14;
    const oy = y + Math.sin(angle) * 5.2;
    ctx.fillStyle = i < running ? '#5fd37a' : '#9aa7ff';
    ctx.globalAlpha = base * (0.65 + 0.35 * Math.sin(angle));
    ctx.beginPath(); ctx.arc(ox, oy, 2.2, 0, Math.PI * 2); ctx.fill();
    ctx.strokeStyle = INK; ctx.lineWidth = 0.55; ctx.stroke();
  }
  ctx.globalAlpha = base;
  const label = `⚡${total}`;
  const font = `700 8px ${family}`;
  ctx.font = font;
  const w = Math.max(16, measureBadgeWidth(ctx, font, label) + 6);
  rr(ctx, x - w / 2, y - 11, w, 10.5, 5.2);
  ctx.fillStyle = '#251c16'; ctx.fill();
  ctx.strokeStyle = running > 0 ? '#5fd37a' : '#9aa7ff'; ctx.lineWidth = 0.85; ctx.stroke();
  ctx.fillStyle = CREAM; ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
  ctx.fillText(label, x, y - 5.5);
  ctx.globalAlpha = base;
}

/** Miniature terminal ">_" badge when a conversation has live background shell commands. */
export function drawTerminalBadge(ctx: Ctx, x: number, y: number, count: number, t: number, family: string) {
  if (count <= 0) return;
  const base = ctx.globalAlpha;
  const label = count > 1 ? `>_${count}` : '>_';
  const font = `700 7.5px ${family}`;
  ctx.font = font;
  const w = Math.max(15, measureBadgeWidth(ctx, font, label) + 6);
  rr(ctx, x - w / 2, y - 5, w, 10, 2.5);
  ctx.fillStyle = '#181c22'; ctx.fill();
  ctx.strokeStyle = '#68d391'; ctx.lineWidth = 0.8; ctx.stroke();
  const blink = !t || Math.floor(t / 450) % 2 === 0;
  ctx.fillStyle = blink ? '#7ee787' : '#4fa36b';
  ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
  ctx.fillText(label, x, y + 0.2);
  ctx.globalAlpha = base;
}

/** Compact live mini-Kanban panel drawn on a project room's back wall when real tasks exist. */
export function drawRoomBoard(ctx: Ctx, zone: Rect, tasks: ReadonlyArray<{ status: string }>, daylight: boolean, hovered = false, roomInterior = false) {
  if (!tasks.length || zone.w < 230) return;
  const bw = roomInterior ? 54 : 42, bh = roomInterior ? 26 : 22;
  const x = roomInterior ? zone.x + zone.w - 220 : zone.x + zone.w - 86;
  const y = zone.y + 7;
  ctx.fillStyle = daylight ? 'rgba(58, 34, 14, 0.16)' : 'rgba(0, 0, 0, 0.28)';
  rr(ctx, x + 1, y + 1.5, bw, bh, 2.5); ctx.fill();
  ctx.fillStyle = daylight ? '#fcf7ec' : '#e7dfd0';
  rr(ctx, x, y, bw, bh, 2.5); ctx.fill();
  ctx.strokeStyle = hovered ? '#f5ca6f' : '#5a402e'; ctx.lineWidth = hovered ? 1.5 : 1; ctx.stroke();
  const cols = roomInterior ? 8 : 6, rows = 3;
  const shown = tasks.slice(0, cols * rows);
  const padX = 3.5, padY = 3.5, cell = roomInterior ? 4.8 : 4.6, gap = 1.4;
  shown.forEach((task, index) => {
    const cx = x + padX + (index % cols) * (cell + gap);
    const cy = y + padY + Math.floor(index / cols) * (cell + gap);
    ctx.fillStyle = task.status === 'completed' ? '#5fd37a'
      : task.status === 'in_progress' ? '#6aa6e8'
      : task.status === 'blocked' ? '#e5534b' : '#e0c78d';
    ctx.fillRect(cx, cy, cell, cell);
  });
}

/** Room Interior back-wall Incident Board: summarizes unreviewed failed workers without zombie desks. */
export function drawIncidentBoard(
  ctx: Ctx,
  rect: Rect,
  failedCount: number,
  label: string,
  family: string,
  daylight: boolean,
  hovered: boolean,
) {
  const { x, y, w, h } = rect;
  const hasFailures = failedCount > 0;
  ctx.fillStyle = daylight ? 'rgba(58, 34, 14, 0.18)' : 'rgba(0, 0, 0, 0.34)';
  rr(ctx, x + 1, y + 1.5, w, h, 4); ctx.fill();
  ctx.fillStyle = hasFailures ? '#321c1a' : '#242b24';
  rr(ctx, x, y, w, h, 4); ctx.fill();
  ctx.strokeStyle = hovered ? '#f5ca6f' : hasFailures ? '#e5534b' : 'rgba(149, 206, 140, 0.55)';
  ctx.lineWidth = hovered ? 1.5 : 1;
  ctx.stroke();
  // Accent left rail
  ctx.fillStyle = hasFailures ? '#e5534b' : '#5fd37a';
  rr(ctx, x + 3, y + 3.5, 2.5, h - 7, 1.2); ctx.fill();
  // Mini ticket dots along bottom or icon + fitted text
  const font = `700 8.5px ${family}`;
  ctx.font = font;
  const maxW = Math.max(20, w - 16);
  const text = fitLabel(label, maxW, candidate => measureBadgeWidth(ctx, font, candidate));
  ctx.fillStyle = hasFailures ? '#ffd8d4' : '#d8f3d4';
  ctx.textAlign = 'left'; ctx.textBaseline = 'middle';
  ctx.fillText(text, x + 9, y + h / 2 + 0.5);
}

/** Visual activity lighting for Map-mode project studios: active rooms glow subtly warm;
 * sleeping/idle studios take a calm soft dim veil; hovered rooms highlight with a crisp brass frame. */
export function drawRoomActivityWash(
  ctx: Ctx,
  zone: Rect,
  active: boolean,
  hovered: boolean,
  daylight: boolean,
) {
  const { x, y, w, h } = zone;
  if (!active) {
    ctx.fillStyle = daylight ? 'rgba(34, 28, 42, 0.11)' : 'rgba(10, 12, 24, 0.24)';
    ctx.fillRect(x, y + 40, w, h - 40);
  } else {
    ctx.strokeStyle = daylight ? 'rgba(244, 183, 64, 0.42)' : 'rgba(245, 202, 111, 0.36)';
    ctx.lineWidth = 1.6;
    ctx.strokeRect(x + 1.5, y + 41.5, w - 3, h - 43);
  }
  if (hovered) {
    ctx.strokeStyle = '#f5ca6f';
    ctx.lineWidth = 2.4;
    rr(ctx, x - 3, y - 3, w + 6, h + 6, 6);
    ctx.stroke();
  }
}

/** Compact screen-space pill drawn in screen pixels (used for map room status/overflow/enter pills and room exit/corner tags). */
export function drawScreenPill(
  ctx: Ctx,
  family: string,
  text: string,
  cx: number,
  cy: number,
  tone: 'good' | 'bad' | 'brass' | 'muted',
  align: 'center' | 'left' | 'right' = 'center',
  fontSize = 11,
) {
  if (!text) return;
  const font = `700 ${fontSize}px ${family}`;
  ctx.font = font;
  const padX = 8, h = Math.max(19, fontSize + 8);
  const w = measureBadgeWidth(ctx, font, text) + padX * 2;
  const x = align === 'left' ? cx : align === 'right' ? cx - w : cx - w / 2;
  const y = cy - h / 2;
  ctx.fillStyle = 'rgba(16, 10, 6, 0.28)';
  rr(ctx, x, y + 1, w, h, h / 2); ctx.fill();
  ctx.fillStyle = tone === 'good' ? '#1f3a26'
    : tone === 'bad' ? '#461c1b'
    : tone === 'brass' ? '#3a2a16'
    : 'rgba(38, 28, 20, 0.84)';
  rr(ctx, x, y, w, h, h / 2); ctx.fill();
  ctx.strokeStyle = tone === 'good' ? 'rgba(95, 211, 122, 0.72)'
    : tone === 'bad' ? 'rgba(229, 83, 75, 0.78)'
    : tone === 'brass' ? 'rgba(245, 202, 111, 0.82)'
    : 'rgba(251, 241, 218, 0.22)';
  ctx.lineWidth = 1;
  ctx.stroke();
  ctx.fillStyle = tone === 'good' ? '#bdf2c8'
    : tone === 'bad' ? '#ffd5d2'
    : tone === 'brass' ? '#fbe4a8'
    : '#e7dac2';
  ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
  ctx.fillText(text, x + w / 2, y + h / 2 + 0.5);
}

/** Walnut-and-brass Company Payroll Wall Board inside the Owner's Office (strictly fitted & clipped to frame). */
export function drawPayrollWallBoard(
  ctx: Ctx,
  rect: Rect,
  title: string,
  amount: string,
  sub: string,
  family: string,
  daylight: boolean,
  hovered: boolean,
) {
  const { x, y, w, h } = rect;
  const maxTextW = Math.max(16, w - 14);
  const titleFont = `600 7.5px ${family}`;
  const amountFont = `750 11px ${family}`;
  const subFont = `500 7px ${family}`;
  const fit = (font: string, value: string) => {
    ctx.font = font;
    return fitLabel(value, maxTextW, candidate => measureBadgeWidth(ctx, font, candidate));
  };
  ctx.fillStyle = daylight ? 'rgba(58, 34, 14, 0.20)' : 'rgba(0, 0, 0, 0.36)';
  rr(ctx, x + 1, y + 2, w, h, 4.5); ctx.fill();
  ctx.fillStyle = '#2c2017';
  rr(ctx, x, y, w, h, 4.5); ctx.fill();
  ctx.strokeStyle = hovered ? '#f5ca6f' : 'rgba(232, 176, 74, 0.55)';
  ctx.lineWidth = hovered ? 1.5 : 1;
  ctx.stroke();
  ctx.save();
  rr(ctx, x + 0.5, y + 0.5, w - 1, h - 1, 4);
  ctx.clip();
  ctx.fillStyle = '#e8b04a';
  rr(ctx, x + 4, y + 4, 2.5, h - 8, 1.2); ctx.fill();
  ctx.textAlign = 'left'; ctx.textBaseline = 'middle';
  const titleFit = fit(titleFont, title);
  ctx.font = titleFont;
  ctx.fillStyle = '#deccb1';
  ctx.fillText(titleFit, x + 10, y + 10);
  const amountFit = fit(amountFont, amount);
  ctx.font = amountFont;
  ctx.fillStyle = '#f8d675';
  ctx.fillText(amountFit, x + 10, y + 23);
  if (sub) {
    const subFit = fit(subFont, sub);
    ctx.font = subFont;
    ctx.fillStyle = '#95ce8c';
    ctx.fillText(subFit, x + 10, y + 34);
  }
  ctx.restore();
}

/** Calm security radar / live signal counter on the Watchdog station desk. */
export function drawWatchdogMonitor(ctx: Ctx, station: Rect, signals: number, t: number, family: string) {
  const cx = station.x + 22, cy = station.y + 62;
  ctx.fillStyle = '#18212b';
  ctx.beginPath(); ctx.arc(cx, cy, 8.5, 0, Math.PI * 2); ctx.fill();
  ctx.strokeStyle = signals > 0 ? '#f4b740' : '#5fd37a';
  ctx.lineWidth = 1.1; ctx.stroke();
  if (signals <= 0) {
    const angle = (t * 0.0022) % (Math.PI * 2);
    ctx.strokeStyle = 'rgba(95, 211, 122, 0.8)';
    ctx.lineWidth = 1;
    ctx.beginPath(); ctx.moveTo(cx, cy); ctx.lineTo(cx + Math.cos(angle) * 6.5, cy + Math.sin(angle) * 6.5); ctx.stroke();
    ctx.fillStyle = '#5fd37a';
    ctx.beginPath(); ctx.arc(cx, cy, 1.4, 0, Math.PI * 2); ctx.fill();
  } else {
    ctx.font = `700 8px ${family}`;
    ctx.fillStyle = '#f4b740';
    ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
    ctx.fillText(signals > 99 ? '99+' : String(signals), cx, cy + 0.5);
  }
}

/** Confetti bursts when a delivery lands + rising "+¥" coin receipts when payroll advances; stepped with the scene. */
export function createParticles() {
  let list: Particle[] = [];
  let pops: FloatPop[] = [];
  let seed = 1;
  const random = () => { seed = (seed * 16807) % 2147483647; return (seed - 1) / 2147483646; };
  return {
    burst(x: number, y: number) {
      for (let i = 0; i < 64; i += 1) {
        const angle = -Math.PI / 2 + (random() - 0.5) * 2.6, speed = 110 + random() * 170;
        list.push({ x, y, vx: Math.cos(angle) * speed, vy: Math.sin(angle) * speed, spin: random() * 6, turn: (random() - 0.5) * 14,
          color: CONFETTI[i % CONFETTI.length], age: 0, life: 1300 + random() * 700 });
      }
    },
    popWage(x: number, y: number, text: string) {
      pops.push({ x, y, text, age: 0, life: 1600 });
    },
    step(dt: number) {
      const s = dt / 1000;
      for (const p of list) {
        p.age += dt;
        p.vy += 260 * s; p.vx *= Math.pow(0.35, s); p.vy *= Math.pow(0.6, s); p.spin += p.turn * s;
        p.x += p.vx * s; p.y += p.vy * s;
      }
      if (list.length) list = list.filter(p => p.age < p.life);
      for (const pop of pops) {
        pop.age += dt;
        pop.y -= 18 * s;
      }
      if (pops.length) pops = pops.filter(pop => pop.age < pop.life);
    },
    get busy() { return list.length > 0 || pops.length > 0; },
    draw(ctx: Ctx, family = 'sans-serif') {
      const base = ctx.globalAlpha;
      for (const p of list) {
        ctx.globalAlpha = base * Math.min(1, (p.life - p.age) / 400);
        ctx.fillStyle = p.color;
        const w = 4.6 * Math.abs(Math.cos(p.spin)) + 0.8;
        ctx.fillRect(p.x - w / 2, p.y - 1.6, w, 3.2);
      }
      if (pops.length) {
        ctx.font = `750 10px ${family}`;
        ctx.textAlign = 'center';
        ctx.textBaseline = 'middle';
        for (const pop of pops) {
          const alpha = Math.min(1, pop.age / 160) * Math.min(1, (pop.life - pop.age) / 450);
          ctx.globalAlpha = base * alpha;
          const tw = ctx.measureText(pop.text).width + 10;
          rr(ctx, pop.x - tw / 2, pop.y - 7, tw, 14, 7);
          ctx.fillStyle = '#281d15'; ctx.fill();
          ctx.strokeStyle = '#f5ca6f'; ctx.lineWidth = 0.9; ctx.stroke();
          ctx.fillStyle = '#f8d675';
          ctx.fillText(pop.text, pop.x, pop.y + 0.5);
        }
      }
      ctx.globalAlpha = base;
    },
    clear() { list = []; pops = []; },
  };
}
