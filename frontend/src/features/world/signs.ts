/** The office's painted wall signage. Anchors follow the floor, while the type and padding have CSS-pixel
 * minimums. A room sign spends its width on the name first and loses decorative detail before shrinking type. */
import { fitLabel } from './label-fit';
import { rr, type Ctx } from './paint';
import type { Team } from './model';
import { formatWageCny } from './payroll';

const PADDING = 8;
const GAP = 8;
const CHIP = 8;
const BAR = 24;
const BAR_GAP = 5;
const WAGE_PAD = 6;
const CREAM = '#fbf1da';
const MUTED = '#deccb1';
const GOLD = '#f5ca6f';
const NAME_RAIL = 2;
const roomTitleSize = (scale: number) => Math.max(13, Math.round(14 * scale));
export const roomSignHeight = (scale: number) => roomTitleSize(scale) + PADDING;

export function layoutRoomSign(name: string, tally: string, routine: string, maxWidth: number,
  measureName: (text: string) => number, measureMeta: (text: string) => number, wage = '') {
  const titleWidth = measureName(name);
  const hasChip = PADDING + CHIP + GAP + titleWidth + PADDING <= maxWidth;
  // Reclaim the chip's slot for glyphs in a tight room; the colour still marks the edge of the sign.
  const textStart = hasChip ? PADDING + CHIP + GAP : PADDING + NAME_RAIL;
  const endPad = hasChip ? PADDING : PADDING / 2;
  const title = fitLabel(name, maxWidth - textStart - endPad, measureName);
  if (!title || title === '…') return null;
  let width = textStart + measureName(title) + endPad;
  const wageWidth = wage ? GAP + measureMeta(wage) + WAGE_PAD : 0;
  const showWage = Boolean(wageWidth && width + wageWidth <= maxWidth);
  if (showWage) width += wageWidth;
  const tallyWidth = tally ? GAP + measureMeta(tally) : 0;
  const showTally = Boolean(tallyWidth && width + tallyWidth <= maxWidth);
  if (showTally) width += tallyWidth;
  const routineWidth = routine ? GAP + measureMeta(routine) : 0;
  const showRoutine = Boolean(routineWidth && (!tally || showTally) && width + routineWidth <= maxWidth);
  if (showRoutine) width += routineWidth;
  const showBar = showTally && width + BAR + BAR_GAP <= maxWidth;
  if (showBar) width += BAR + BAR_GAP;
  return { title, textStart, width, hasChip, showWage, showTally, showRoutine, showBar };
}

function plaque(ctx: Ctx, x: number, y: number, width: number, height: number) {
  ctx.fillStyle = 'rgba(40, 24, 12, 0.24)'; rr(ctx, x, y + 1, width, height, 5); ctx.fill();
  ctx.fillStyle = '#332419'; rr(ctx, x, y, width, height, 5); ctx.fill();
  ctx.strokeStyle = 'rgba(251, 241, 218, 0.20)'; ctx.lineWidth = 1;
  rr(ctx, x + 0.5, y + 0.5, width - 1, height - 1, 4.5); ctx.stroke();
  ctx.textAlign = 'left'; ctx.textBaseline = 'middle';
}

const placeSignCache = new Map<string, { key: string; layer: HTMLCanvasElement | null; width: number; height: number }>();

export function paintPlaceSign(
  ctx: Ctx,
  family: string,
  label: string,
  x: number,
  y: number,
  scale: number,
  maxWidth: number,
  density = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1,
) {
  const size = Math.max(11, Math.round(11 * scale)), height = size + PADDING;
  const space = Math.floor(maxWidth);
  const key = `${family}|${size}|${space}|${density}`;
  let entry = placeSignCache.get(label);
  if (entry?.key !== key) {
    const layer = typeof document !== 'undefined' ? document.createElement('canvas') : null;
    const g = layer?.getContext('2d') ?? null;
    if (!layer || !g) {
      ctx.font = `650 ${size}px ${family}`;
      const name = fitLabel(label, maxWidth - PADDING * 2, value => ctx.measureText(value).width);
      if (!name) return;
      plaque(ctx, x, y - height / 2, ctx.measureText(name).width + PADDING * 2, height);
      ctx.fillStyle = CREAM; ctx.fillText(name, x + PADDING, y + 0.5);
      return;
    }
    const font = `650 ${size}px ${family}`;
    g.font = font;
    const name = fitLabel(label, space - PADDING * 2, value => g.measureText(value).width);
    if (!name) {
      placeSignCache.set(label, { key, layer: null, width: 0, height });
      return;
    }
    const width = g.measureText(name).width + PADDING * 2;
    layer.width = Math.ceil((width + 2) * density);
    layer.height = Math.ceil((height + 2) * density);
    g.scale(density, density);
    plaque(g, 0, 0, width, height);
    g.font = font;
    g.fillStyle = CREAM;
    g.fillText(name, PADDING, height / 2 + 0.5);
    entry = { key, layer, width, height };
    placeSignCache.set(label, entry);
  }
  if (entry.layer) {
    ctx.drawImage(entry.layer, Math.round(x), Math.round(y - entry.height / 2), entry.layer.width / density, entry.layer.height / density);
  }
}

export function createRoomSigns(family: string) {
  // Same as the painted floor: retain only the current form of each room's sign. Pan does not change its key.
  const signs = new Map<string, { key: string; layer: HTMLCanvasElement | null }>();
  return {
    draw(ctx: Ctx, team: Team, routine: string, x: number, y: number, scale: number, maxWidth: number, density: number) {
      const name = team.kind === 'router' ? team.lead.name : team.name;
      const board = team.board?.total ? team.board : null;
      const tally = board ? `${board.done}/${board.total}` : '';
      const wage = team.wageCny ? formatWageCny(team.wageCny, true) : '';
      const opsParts: string[] = [];
      if ((team.failedWorkers ?? 0) > 0) opsParts.push(`!${team.failedWorkers}`);
      if ((team.queueDepth ?? 0) > 0) opsParts.push(`Q:${team.queueDepth}`);
      const routineDisplay = [...opsParts, routine].filter(Boolean).join(' · ');
      const titleSize = roomTitleSize(scale);
      const metaSize = Math.max(11, Math.round(11 * scale));
      const height = roomSignHeight(scale);
      const space = Math.floor(maxWidth);
      const key = `${name}|${team.color}|${wage}|${tally}|${routineDisplay}|${team.failed}|${titleSize}|${metaSize}|${space}|${density}`;
      let sign = signs.get(team.key);
      if (sign?.key !== key) {
        const layer = document.createElement('canvas');
        const g = layer.getContext('2d');
        if (!g) return;
        const titleFont = `750 ${titleSize}px ${family}`, metaFont = `600 ${metaSize}px ${family}`;
        const measure = (font: string, value: string) => { g.font = font; return g.measureText(value).width; };
        const layout = layoutRoomSign(name, tally, routineDisplay, space, text => measure(titleFont, text), text => measure(metaFont, text), wage);
        sign = { key, layer: layout ? layer : null };
        signs.set(team.key, sign);
        if (layout) {
          layer.width = Math.ceil(layout.width * density); layer.height = Math.ceil((height + 2) * density);
          g.scale(density, density);
          plaque(g, 0, 0, layout.width, height);
          const mid = height / 2;
          if (layout.hasChip) rr(g, PADDING, mid - CHIP / 2, CHIP, CHIP, 2);
          else rr(g, 3, 4, NAME_RAIL, height - 8, 1);
          if (team.failed) {
            g.strokeStyle = team.color; g.setLineDash([2, 2]); g.stroke(); g.setLineDash([]);
          } else { g.fillStyle = team.color; g.fill(); }
          g.font = titleFont; g.fillStyle = CREAM; g.fillText(layout.title, layout.textStart, mid + 0.5);
          let left = layout.textStart + g.measureText(layout.title).width + GAP;
          g.font = metaFont;
          if (wage && layout.showWage) {
            const wWidth = g.measureText(wage).width + WAGE_PAD;
            const pillH = Math.max(13, metaSize + 3);
            rr(g, left, mid - pillH / 2, wWidth, pillH, pillH / 2);
            g.fillStyle = 'rgba(232, 176, 74, 0.18)'; g.fill();
            g.strokeStyle = 'rgba(245, 202, 111, 0.45)'; g.lineWidth = 0.8; g.stroke();
            g.fillStyle = GOLD; g.fillText(wage, left + WAGE_PAD / 2, mid + 0.5);
            left += wWidth + GAP;
          }
          if (board && layout.showTally) {
            if (layout.showBar) {
              rr(g, left, mid - 1.5, BAR, 3, 1.5); g.fillStyle = 'rgba(251, 241, 218, 0.23)'; g.fill();
              if (board.done) { rr(g, left, mid - 1.5, BAR * board.done / board.total, 3, 1.5); g.fillStyle = '#95ce8c'; g.fill(); }
              left += BAR + BAR_GAP;
            }
            g.fillStyle = CREAM; g.fillText(tally, left, mid + 0.5);
            left += g.measureText(tally).width + GAP;
          }
          if (layout.showRoutine) {
            g.fillStyle = (team.failedWorkers ?? 0) > 0 ? '#e5534b' : MUTED;
            g.fillText(routineDisplay, left, mid + 0.5);
          }
        }
      }
      if (sign.layer) {
        ctx.drawImage(sign.layer, Math.round(x), Math.round(y - height / 2), sign.layer.width / density, sign.layer.height / density);
      }
    },
    clear() { signs.clear(); },
  };
}
