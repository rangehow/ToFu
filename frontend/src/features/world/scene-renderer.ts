/** Canvas draw passes for the world scene: room overlays, actors, documents, lighting, signals, tags, and tooltips. */
import { PALETTE as UI } from '../office-game/engine/paint';
import type { SceneFrame } from '../office-game/engine/stage';
import { CELL, PROPS, STATES, type WorldTheme } from './assets/manifest.generated';
import { actorPose, BEAT_MS, type Actor, type Pose } from './actors';
import { spriteArt, type SpriteName } from './art';
import { BOARD_GRID, ROOM_CLOCK, SEATS_PER_POD, shelfSlots, TAG_GAP, TROPHY_H, TROPHY_W, type OfficeLayout, type Rect } from './layout';
import type { Office, Person, Team, Trophy } from './model';
import { drawInside, PALETTE, rr, type Atlas } from './paint';
import { BACK_WALL, drawGrade, gradeAt, wallClock } from './diorama';
import {
  alarmRing, blockedBubble, drawIncidentBoard, drawPayrollWallBoard, drawRoomActivityWash, drawRoomBoard,
  drawScreenPill, drawSwarmOrbs, drawTerminalBadge, drawWageStack, drawWatchdogMonitor, flicker, glow, nameTag,
  steam, tagBox, thinking, type createParticles, type Status,
} from './life';
import { formatWageCny, wageTier } from './payroll';
import { fitLabel } from './label-fit';
import { createRoomSigns, paintPlaceSign } from './signs';
import { LEAD_SLOT, samePlace, seatAt } from './routes';
import { sheetFor } from './sprites';
import { easeOutBack, type Blend } from './tween';
import {
  boxOf, DROP_MS, layerLevel, payrollWallRect, screenBox, SETTLED_ROOM, statusOf,
  type Drawn, type HitBox, type SceneLayerStore, type SheetCell, type TagAnchor, type WorldScenePorts,
} from './scene-layers';
import { deskDocuments, type SceneTargets } from './scene-targets';

export interface SceneRenderState {
  layout: OfficeLayout;
  office: Office;
  blend: Blend;
  moving: boolean;
  still: boolean;
  theme: WorldTheme;
  shapeKey: string;
  teamColorsKey: string;
  actorsVersion: number;
  reveal: number;
  furniture: number;
  selected: string;
  marqueeSelected: ReadonlySet<string>;
  tip: { id: string; alpha: number };
  actors: ReadonlyMap<string, Actor>;
  teamsByKey: ReadonlyMap<string, Team>;
  pending: ReadonlySet<string>;
  landed: ReadonlyMap<string, number>;
  drawnSheet: Map<string, string>;
  sheetFade: Map<string, number>;
  labelOf(person: Person): string;
  onFocusObserved(focusId: string, focused: HitBox | undefined): void;
}

/** Owns all per-frame canvas drawing passes for the world scene. */
export function createSceneRenderer(
  ports: WorldScenePorts,
  layers: SceneLayerStore,
  targets: SceneTargets,
  particles: ReturnType<typeof createParticles>,
) {
  const { art, text } = ports;
  const font = (size: number, weight = 600) => `${weight} ${size}px ${ports.fontFamily}`;
  const signs = createRoomSigns(ports.fontFamily);
  let cachedMinute = -1;
  let cachedDate = new Date();
  let tipCache: { key: string; name: string; detail: string; width: number; height: number } | null = null;
  const overlapsRect = (a: Rect, b: Rect) => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;

  /** A sprite at (x, y, w, h), only its part inside `room` when given. */
  function sprite(ctx: CanvasRenderingContext2D, name: SpriteName, x: number, y: number, w: number, h: number, room: Rect | null = null) {
    const source = art.sprite(name);
    if (source) drawInside(ctx, source, 0, 0, source.width, source.height, x, y, w, h, room);
  }

  /** The actor's visible sprite cell for the shown theme at the frame's resolution, or the one it was drawn with until
   * that decodes; each sheet's people fade in together the first time it can be drawn. */
  function sheetOf(
    actor: Actor,
    pose: Pose,
    level: number,
    theme: WorldTheme,
    look: WorldTheme,
    still: boolean,
    drawnSheet: Map<string, string>,
    sheetFade: Map<string, number>,
  ): { sheet: SheetCell | null; fade: number } {
    const url = sheetFor(actor.person, art.theme() ?? theme);
    const current = art.sheet(url);
    if (current) drawnSheet.set(actor.id, url);
    const used = drawnSheet.get(actor.id);
    const sheet = !used ? null : used === url ? current : art.sheet(used);
    if (!used || !sheet) return { sheet: null, fade: 0 };
    if (!sheetFade.has(used)) sheetFade.set(used, still ? 1 : 0);
    return {
      sheet: layers.sheetCell(used, sheet, level, pose.column, STATES[pose.state].row, look),
      fade: sheetFade.get(used)!,
    };
  }

  function drawPerson(ctx: CanvasRenderingContext2D, item: Drawn) {
    const { pose, sheet } = item;
    if (!sheet) return;
    const { source, sx, sy, scale } = sheet;
    const box = boxOf(pose);
    box.x += item.shake;
    const alpha = ctx.globalAlpha;
    const room = item.room.clip;
    ctx.globalAlpha = alpha * pose.alpha * item.fade * item.room.alpha;
    if (pose.lift > 0) {
      // A hop leaves the shadow on the floor, smaller the higher the hop.
      ctx.fillStyle = 'rgba(40, 24, 12, 0.22)';
      ctx.beginPath(); ctx.ellipse(pose.x, pose.y - 0.6, 9 - pose.lift * 0.5, 2.4, 0, 0, Math.PI * 2); ctx.fill();
      box.y -= pose.lift;
    }
    const carry = pose.carry && pose.hand ? `carry-${pose.carry}` as SpriteName : null;
    const carryArt = carry ? spriteArt(carry) : null;
    if (carry && carryArt && !pose.front) sprite(ctx, carry, box.x + pose.hand!.x, box.y + pose.hand!.y, carryArt.size[0], carryArt.size[1], room);
    drawInside(ctx, source, sx, sy, CELL.w * scale, box.h * scale, box.x, box.y, box.w, box.h, room);
    if (carry && carryArt && pose.front) sprite(ctx, carry, box.x + pose.hand!.x, box.y + pose.hand!.y, carryArt.size[0], carryArt.size[1], room);
    ctx.globalAlpha = alpha;
  }

  /** Text remains in screen pixels, while the plaques move with their rooms. Keep the back-wall clocks clear.
   * Caller must already be in screen-space transform (`frame.screen()`). */
  function drawSigns(
    frame: SceneFrame,
    layout: OfficeLayout,
    teams: ReadonlyMap<string, Team>,
    blend: Blend,
    office: Office,
    reveal: number,
    hoverId: string,
    focusId: string,
  ) {
    const { ctx, pixel } = frame;
    const scale = 1 / pixel;
    const density = window.devicePixelRatio || 1;
    const place = (label: string, room: Rect, inset: number, fromBottom: number) => {
      const at = frame.project({ x: room.x + inset, y: room.y + room.h - fromBottom });
      paintPlaceSign(ctx, ports.fontFamily, label, at.x, at.y, scale, (room.w - inset * 2) * scale, density);
    };
    ctx.globalAlpha = reveal;
    if (layout.mode === 'map') {
      place(text.ownerPlate, layout.owner.room, 14, 20);
      if (layout.watchdog && office.teams.some(team => team.kind === 'watchdog')) {
        ctx.globalAlpha = reveal * blend.watchdogAlpha;
        place(text.watchdogPlate, layout.watchdog.station, 8, 12);
      }
      ctx.globalAlpha = reveal;
      // Single Company Atrium crisp facility labels so each real facility is self-explanatory.
      if (layout.atrium) {
        const loungeLabel = text.atriumLoungePlate || text.loungeLabel || 'Lounge';
        const loungeAt = frame.project({ x: layout.lounge.x + layout.lounge.w / 2, y: layout.lounge.y + layout.lounge.h + 12 });
        drawScreenPill(ctx, ports.fontFamily, loungeLabel, loungeAt.x, loungeAt.y, (office.totalSwarms ?? 0) + (office.totalCommands ?? 0) > 0 ? 'good' : 'muted', 'center', 10.5);

        const barLabel = text.atriumCoffeePlate || text.coffeeBarLabel || 'Coffee bar';
        const barAt = frame.project({ x: layout.bar.x + layout.bar.w / 2, y: layout.bar.y - 12 });
        drawScreenPill(ctx, ports.fontFamily, barLabel, barAt.x, barAt.y, 'muted', 'center', 10.5);

        const printerDecor = layout.decor.find(item => item.kind === 'printer');
        if (printerDecor) {
          const printerLabel = text.atriumPrinterPlate || text.printerLabel || 'Print hub';
          const printerAt = frame.project({ x: printerDecor.x, y: printerDecor.y + 18 });
          drawScreenPill(ctx, ports.fontFamily, printerLabel, printerAt.x, printerAt.y, office.documents.length > 0 ? 'brass' : 'muted', 'center', 10.5);
        }
      }
      for (const zone of layout.zones) {
        const team = teams.get(zone.key);
        if (!team) continue;
        ctx.globalAlpha = reveal * (blend.zoneAlpha.get(zone.key) ?? 1);
        const at = frame.project(zone.banner);
        const rightReserve = team.board?.tasks.length ? 92 : (ROOM_CLOCK.fromRight + ROOM_CLOCK.radius + 6);
        const edge = zone.x + zone.w - rightReserve;
        const routine = team.routine ? text.routine(team.routine, team.history) : '';
        signs.draw(ctx, team, routine, at.x, at.y, scale, (edge - zone.banner.x) * scale - TAG_GAP, density);

        // Map room operational pills: overflow working badge, resting status, incident alert, and hover enter cue.
        const activeWorkers = team.workers.length;
        const overflow = Math.max(0, activeWorkers - zone.seats.length);
        const failed = team.failedWorkers ?? 0;
        const isActive = team.lead.state === 'working' || activeWorkers > 0 || team.lead.emphasis === 'decision';
        const roomHovered = hoverId === `room:${zone.key}` || focusId === `room:${zone.key}`;

        if (overflow > 0) {
          const pos = frame.project({ x: zone.x + 14, y: zone.y + zone.h - 17 });
          const label = text.moreWorking ? text.moreWorking(overflow) : `+${overflow}`;
          drawScreenPill(ctx, ports.fontFamily, label, pos.x, pos.y, 'good', 'left', 11);
        } else if (!isActive && zone.pods.length === 0 && zone.h >= 250) {
          const pos = frame.project({ x: zone.x + zone.w / 2 + 6, y: Math.round(zone.y + zone.h * 0.56) + 37 });
          const label = team.routine > 0
            ? (text.restingStudio ? text.restingStudio(team.routine) : `${team.routine} standby`)
            : (text.restingEmpty || 'Standby');
          drawScreenPill(ctx, ports.fontFamily, label, pos.x, pos.y, 'muted', 'center', 10.5);
        }
        if (failed > 0) {
          const pos = frame.project({ x: zone.x + zone.w - 12, y: zone.y + zone.h - 17 });
          const label = text.incidentBadge ? text.incidentBadge(failed) : `!${failed}`;
          drawScreenPill(ctx, ports.fontFamily, label, pos.x, pos.y, 'bad', 'right', 11);
        } else if (roomHovered) {
          const pos = frame.project({ x: zone.x + zone.w - 12, y: zone.y + zone.h - 17 });
          drawScreenPill(ctx, ports.fontFamily, text.enterRoomShort || 'Enter →', pos.x, pos.y, 'brass', 'right', 11);
        }
        if (roomHovered && failed > 0) {
          const pos = frame.project({ x: zone.x + 42, y: zone.y + zone.h - 17 });
          drawScreenPill(ctx, ports.fontFamily, text.enterRoomShort || 'Enter →', pos.x, pos.y, 'brass', 'left', 11);
        }
      }
    } else {
      // Room Interior signs: full studio header, exit doorway plaque, break corner plate, and idle prompt.
      const zone = layout.zones[0];
      const team = zone ? teams.get(zone.key) : undefined;
      const extras = layout.roomExtras;
      if (zone && team) {
        const at = frame.project(zone.banner);
        const edge = zone.x + zone.w - 230;
        const routine = team.routine ? text.routine(team.routine, team.history) : '';
        signs.draw(ctx, team, routine, at.x, at.y, scale, (edge - zone.banner.x) * scale - TAG_GAP, density);
        if (extras) {
          const exitPos = frame.project({ x: extras.exitDoor.x + 4, y: extras.exitDoor.y + extras.exitDoor.h / 2 });
          const exitHovered = hoverId === 'room-exit' || focusId === 'room-exit';
          drawScreenPill(ctx, ports.fontFamily, text.exitRoom || '← Office Map', exitPos.x, exitPos.y, exitHovered ? 'brass' : 'muted', 'left', 11.5);

          const breakPos = frame.project({ x: extras.breakCorner.x + extras.breakCorner.w / 2, y: extras.breakCorner.y + extras.breakCorner.h + 10 });
          const breakHovered = hoverId === `room-break:${zone.key}` || focusId === `room-break:${zone.key}`;
          const breakText = team.routine > 0
            ? (text.roomBreakPlate ? text.roomBreakPlate(team.routine) : `${team.routine} standby`)
            : (text.atriumCoffeePlate || 'Break corner');
          drawScreenPill(ctx, ports.fontFamily, breakText, breakPos.x, breakPos.y, breakHovered ? 'brass' : 'muted', 'center', 10.5);

          if (extras.huddleArea && text.roomIdlePrompt) {
            const idlePos = frame.project({ x: extras.huddleArea.x + extras.huddleArea.w / 2, y: extras.huddleArea.y + extras.huddleArea.h + 22 });
            drawScreenPill(ctx, ports.fontFamily, text.roomIdlePrompt, idlePos.x, idlePos.y, 'muted', 'center', 11);
          }
        }
      }
    }
  }

  function drawDocuments(ctx: CanvasRenderingContext2D, layout: OfficeLayout, office: Office, pending: ReadonlySet<string>, landed: ReadonlyMap<string, number>) {
    const { results, fan } = deskDocuments(office, pending);
    const tray = layout.owner.tray;
    const lay = (id: string, name: SpriteName, x: number, y: number, w: number, h: number, angle: number) => {
      const age = landed.get(id);
      const k = age === undefined ? 1 : Math.min(1, age / DROP_MS);
      const eased = easeOutBack(k);
      ctx.save();
      ctx.globalAlpha *= Math.min(1, k * 2);
      ctx.translate(x + w / 2, y + h / 2 - 14 * (1 - eased));
      ctx.rotate(((angle - 12 * (1 - eased)) * Math.PI) / 180);
      sprite(ctx, name, -w / 2, -h / 2, w, h);
      ctx.restore();
    };
    const top = results[results.length - 1];
    if (top) {
      const docArt = spriteArt('doc-pile');
      lay(top.id, 'doc-pile', tray.x + 4, tray.y + 6, docArt.size[0], docArt.size[1], -2);
      if (results.length > 1) {
        const label = String(results.length);
        ctx.font = font(9, 700);
        const width = Math.max(11, ctx.measureText(label).width + 6);
        const x = tray.x + 4 + docArt.size[0] - width / 2 + 3;
        const y = tray.y + 2;
        rr(ctx, x, y, width, 11, 5.5); ctx.fillStyle = '#22170f'; ctx.fill();
        ctx.fillStyle = UI.cream; ctx.textAlign = 'center'; ctx.textBaseline = 'middle'; ctx.fillText(label, x + width / 2, y + 6);
      }
    }
    fan.forEach((document, index) => lay(document.id, document.kind === 'deliverable' ? 'doc-deliverable' : 'doc-report',
      tray.x + 24 + index * 15, tray.y + 4 + (index % 2) * 3, 19, 23, document.kind === 'deliverable' ? 3 : -4));
  }

  function drawBoard(ctx: CanvasRenderingContext2D, layout: OfficeLayout, office: Office) {
    const value = office.whiteboard;
    if (!value) return;
    const rect = layout.owner.whiteboard;
    const tasks = value.board.tasks;
    const capacityNotes = BOARD_GRID.columns * BOARD_GRID.rows;
    const notes = tasks.length > capacityNotes ? tasks.slice(0, capacityNotes - 1) : tasks;
    const padX = 6.75, padY = 7.5, gap = 3, rowHeight = 12;
    const cell = (rect.w - padX * 2 - gap * (BOARD_GRID.columns - 1)) / BOARD_GRID.columns;
    const slotAt = (index: number) => ({
      x: rect.x + padX + (index % BOARD_GRID.columns) * (cell + gap),
      y: rect.y + padY + Math.floor(index / BOARD_GRID.columns) * (rowHeight + gap),
    });
    notes.forEach((task, index) => {
      const name = (['in_progress', 'completed', 'blocked'].includes(task.status) ? `note-${task.status}` : 'note-pending') as SpriteName;
      const at = slotAt(index), size = Math.min(cell, rowHeight);
      sprite(ctx, name, at.x + (cell - size) / 2, at.y, size, size);
    });
    if (tasks.length > notes.length) {
      const at = slotAt(notes.length);
      ctx.font = font(8, 700); ctx.fillStyle = '#3a2a1c'; ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
      ctx.fillText(`+${tasks.length - notes.length}`, at.x + cell / 2, at.y + rowHeight / 2);
    }
  }

  function drawTrophies(ctx: CanvasRenderingContext2D, layout: OfficeLayout, trophies: ReadonlyArray<Trophy>) {
    const shelf = shelfSlots(layout.owner.shelf);
    const onShelf = trophies.length > shelf.length ? trophies.slice(0, shelf.length - 1) : trophies;
    const cup = spriteArt('trophy');
    const scale = Math.min(TROPHY_W / cup.size[0], TROPHY_H / cup.size[1]);
    onShelf.forEach((_, index) => {
      const slot = shelf[index], w = cup.size[0] * scale, h = cup.size[1] * scale;
      sprite(ctx, 'trophy', slot.x + (TROPHY_W - w) / 2, slot.y + TROPHY_H - h, w, h);
    });
    const more = trophies.length - onShelf.length;
    if (more > 0) {
      const slot = shelf[shelf.length - 1];
      ctx.font = font(8, 700); ctx.fillStyle = UI.cream; ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
      ctx.fillText(`+${more}`, slot.x + TROPHY_W / 2, slot.y + TROPHY_H / 2);
    }
  }

  function tooltip(ctx: CanvasRenderingContext2D, frame: SceneFrame, hit: HitBox, alpha: number) {
    const { insets, viewWidth } = frame.camera;
    const edge = 4, pad = 10;
    const maxWidth = Math.min(300, viewWidth - insets.left - insets.right - 2 * (edge + pad));
    if (maxWidth <= 0) return;
    const cacheKey = `${hit.id}|${hit.label}|${hit.detail}|${Math.round(maxWidth)}`;
    let layout = tipCache?.key === cacheKey ? tipCache : null;
    if (!layout) {
      ctx.font = font(12, 500);
      const detail = fitLabel(hit.detail, maxWidth, value => ctx.measureText(value).width);
      const detailWidth = ctx.measureText(detail).width;
      ctx.font = font(13, 700);
      const name = fitLabel(hit.label.split(' · ', 1)[0], maxWidth, value => ctx.measureText(value).width);
      const width = Math.max(ctx.measureText(name).width, detailWidth) + 2 * pad;
      const height = detail ? 43 : 26;
      layout = { key: cacheKey, name, detail, width, height };
      tipCache = layout;
    }
    const { name, detail, width, height } = layout;
    const anchor = frame.project({ x: hit.x + hit.w / 2, y: hit.y });
    ctx.save();
    ctx.globalAlpha = alpha;
    const left = Math.min(Math.max(anchor.x - width / 2, insets.left + edge), viewWidth - insets.right - width - edge);
    const top = Math.max(insets.top + edge, anchor.y - height - 8);
    rr(ctx, left + 1, top + 2, width, height, 7); ctx.fillStyle = 'rgba(10, 6, 3, 0.35)'; ctx.fill();
    rr(ctx, left, top, width, height, 7); ctx.fillStyle = '#281d15'; ctx.fill();
    ctx.strokeStyle = 'rgba(251, 241, 218, 0.24)'; ctx.lineWidth = 1; ctx.stroke();
    ctx.textAlign = 'left'; ctx.textBaseline = 'middle';
    ctx.font = font(13, 700);
    ctx.fillStyle = UI.cream; ctx.fillText(name, left + pad, top + 13.5);
    if (detail) { ctx.font = font(12, 500); ctx.fillStyle = '#deccb1'; ctx.fillText(detail, left + pad, top + 31); }
    ctx.restore();
  }

  function drawRoomOverlays(
    ctx: CanvasRenderingContext2D,
    state: SceneRenderState,
    palette: (typeof PALETTE)[WorldTheme],
    hoverId: string,
    focusId: string,
  ) {
    const { layout, office, blend, teamsByKey, reveal, furniture, selected } = state;
    const zoneAlpha = (key: string) => blend.zoneAlpha.get(key) ?? 1;
    const zones = layers.zonesMap(layout);
    ctx.globalAlpha = reveal * furniture;
    const isRoom = layout.mode === 'room';
    if (!isRoom) {
      drawBoard(ctx, layout, office);
      drawTrophies(ctx, layout, office.trophies);
    }
    // In-room live back-wall mini Kanban boards, activity lighting wash, Wall Incident Board, & real Lead salary stacks.
    for (const zone of layout.zones) {
      const team = teamsByKey.get(zone.key);
      if (!team) continue;
      ctx.globalAlpha = reveal * furniture * zoneAlpha(zone.key);
      if (!isRoom) {
        const active = team.lead.state === 'working' || team.workers.length > 0 || team.lead.emphasis === 'decision';
        const roomHovered = hoverId === `room:${zone.key}` || focusId === `room:${zone.key}`;
        drawRoomActivityWash(ctx, zone, active, roomHovered, palette.daylight);
      }
      if (team.board?.tasks.length) {
        const boardId = `room-board:${zone.key}`;
        drawRoomBoard(ctx, zone, team.board.tasks, palette.daylight, hoverId === boardId || focusId === boardId, isRoom);
      }
      if (isRoom && layout.roomExtras) {
        const failed = team.failedWorkers ?? 0;
        const incId = `room-incidents:${zone.key}`;
        const incLabel = failed > 0
          ? (text.incidentBadge ? text.incidentBadge(failed) : `!${failed}`)
          : (text.incidentBoardClean || '✓ 0');
        drawIncidentBoard(ctx, layout.roomExtras.incidentBoard, failed, incLabel, ports.fontFamily, palette.daylight, hoverId === incId || focusId === incId);
      }
      const tier = wageTier(team.wageCny ?? 0);
      if (tier > 0) drawWageStack(ctx, zone.lead.desk.x + 8, zone.lead.desk.y + 8, tier, palette.daylight);
    }
    ctx.globalAlpha = reveal * furniture;
    if (!isRoom) {
      // Owner's Office live Company Payroll Wall Board (clickable -> Payroll Ledger).
      const payTitle = text.payrollBoardTitle || 'PAYROLL';
      const payAmt = formatWageCny(office.companyWageCny ?? 0);
      const paySaved = (office.companyCacheSavingsCny ?? 0) >= 0.01 ? `-${formatWageCny(office.companyCacheSavingsCny ?? 0, true)}` : '';
      drawPayrollWallBoard(
        ctx, payrollWallRect(layout), payTitle, payAmt, paySaved, ports.fontFamily,
        palette.daylight, hoverId === 'facility:payroll' || focusId === 'facility:payroll',
      );
      // Brass orchestration links from Global Router to active project rooms (subtle ambient glow, stronger on hover/select).
      const routerTeam = office.teams.find(team => team.kind === 'router');
      const routerZone = routerTeam ? zones.get(routerTeam.key) : undefined;
      if (routerTeam && routerZone) {
        const emphasized = selected === routerTeam.lead.id || hoverId === routerTeam.lead.id || hoverId === `room:${routerTeam.key}`;
        ctx.save();
        ctx.strokeStyle = emphasized ? 'rgba(232, 176, 74, 0.55)' : 'rgba(232, 176, 74, 0.24)';
        ctx.lineWidth = emphasized ? 1.8 : 1.2;
        ctx.setLineDash([4, 4]);
        for (const team of office.teams) {
          if (team.kind !== 'project' || (team.lead.state !== 'working' && !team.workers.some(w => w.state === 'working'))) continue;
          const z = zones.get(team.key);
          if (!z) continue;
          ctx.beginPath();
          ctx.moveTo(routerZone.lead.x, routerZone.lead.y);
          ctx.quadraticCurveTo((routerZone.lead.x + z.lead.x) / 2, Math.min(routerZone.lead.y, z.lead.y) - 24, z.lead.x, z.lead.y);
          ctx.stroke();
        }
        ctx.restore();
      }
    }
  }

  function draw(frame: SceneFrame, state: SceneRenderState) {
    const { ctx } = frame;
    const { layout, office, blend, moving, still, theme, shapeKey, teamColorsKey, actorsVersion, reveal, furniture, selected, marqueeSelected, tip,
      actors, teamsByKey, pending, landed, drawnSheet, sheetFade, labelOf } = state;
    if (reveal <= 0) return;
    const devicePerUnit = (window.devicePixelRatio || 1) / frame.pixel;
    const level = layerLevel(devicePerUnit);
    const atlasSource = art.atlas();
    // The look follows the art actually shown, so a theme change reskins floor, furniture and people at once.
    const look = art.theme() ?? theme;
    const palette = PALETTE[look];
    const epochMs = performance.timeOrigin + frame.now;
    const minuteBucket = Math.floor(epochMs / 60_000);
    if (minuteBucket !== cachedMinute) {
      cachedMinute = minuteBucket;
      cachedDate = new Date(epochMs);
    }
    const date = cachedDate;
    const hour = date.getHours();
    const grade = gradeAt(hour);
    const atlas: Atlas | null = atlasSource && art.theme() ? { image: atlasSource, props: PROPS } : null;
    const zoneAlpha = (key: string) => blend.zoneAlpha.get(key) ?? 1;
    const beat = Math.floor(frame.now / BEAT_MS);
    const zones = layers.zonesMap(layout);

    frame.world();
    ctx.imageSmoothingEnabled = true;
    // Pre-baked offscreen caches (floorLayer, podLayer, sheetLayer) already filter at 'high' quality once;
    // keep per-frame live draws on fast bilinear ('low') to avoid 16-tap software bicubic stalls on every frame.
    ctx.imageSmoothingQuality = 'low';
    const wm = ctx.getTransform();
    const viewMinX = wm.a ? -wm.e / wm.a : 0;
    const viewMinY = wm.d ? -wm.f / wm.d : 0;
    const viewMaxX = wm.a ? (ctx.canvas.width - wm.e) / wm.a : layout.width;
    const viewMaxY = wm.d ? (ctx.canvas.height - wm.f) / wm.d : layout.height;
    const inView = (x: number, y: number, w: number, h: number, margin = 0) =>
      x + w + margin >= viewMinX && x - margin <= viewMaxX && y + h + margin >= viewMinY && y - margin <= viewMaxY;
    const settled = !moving && reveal >= 1 && (!atlas || furniture >= 1);
    if (moving) {
      layers.releaseFurnitureLayer();
      if (reveal < 1) {
        ctx.save();
        ctx.setTransform(1, 0, 0, 1, 0, 0);
        ctx.clearRect(0, 0, ctx.canvas.width, ctx.canvas.height);
        ctx.restore();
      }
      layers.drawFloorLayer(ctx, layout, '', devicePerUnit,
        target => layers.paintFloor(target, layout, blend, atlas, look, level, hour, teamsByKey, reveal, furniture));
    } else if (!atlas || furniture >= 1) {
      const floorContentKey = `${shapeKey}|${look}|${Boolean(atlas)}|${hour}|${teamColorsKey}`;
      if (atlas) {
        const floorBaseKey = `${shapeKey}|${look}|base:true|${teamColorsKey}`;
        const furnitureKey = `${shapeKey}|${look}|${hour}`;
        layers.promoteFurnitureIntoFloor(floorBaseKey, furnitureKey, floorContentKey);
      }
      layers.releaseFurnitureLayer();
      layers.drawFloorLayer(ctx, layout, floorContentKey, devicePerUnit,
        target => layers.paintFloor(target, layout, blend, atlas, look, level, hour, teamsByKey, 1, 1), reveal);
    } else {
      const floorBaseKey = `${shapeKey}|${look}|base:true|${teamColorsKey}`;
      layers.drawFloorLayer(ctx, layout, floorBaseKey, devicePerUnit,
        target => layers.paintFloor(target, layout, blend, atlas, look, level, hour, teamsByKey, 1, 0), reveal);
      if (furniture > 0) {
        const furnitureKey = `${shapeKey}|${look}|${hour}`;
        layers.drawFurnitureLayer(ctx, layout, furnitureKey, devicePerUnit,
          target => layers.paintFloorFurniture(target, layout, blend, atlas, look, level, hour, teamsByKey, 1),
          reveal * furniture);
      }
    }
    const hoverId = frame.hover, focusId = frame.focus;
    if (atlas) drawRoomOverlays(ctx, state, palette, hoverId, focusId);

    /** A person sitting at a desk that arrives or leaves with its room or pod shows with that desk. */
    const roomOf = (actor: Actor): Drawn['room'] => {
      if (actor.walk || !actor.at || !samePlace(actor.at, actor.home)) return SETTLED_ROOM;
      const home = actor.home;
      if (home.kind === 'watchdog') return blend.watchdogAlpha < 1 ? { alpha: blend.watchdogAlpha, clip: null } : SETTLED_ROOM;
      if (home.kind !== 'seat') return SETTLED_ROOM;
      const zone = zones.get(home.zone);
      const perPod = zone?.pods[0] ? zone.pods[0].columns * 2 : SEATS_PER_POD;
      const pod = home.slot < 0 ? undefined : blend.podAlpha.get(`${home.zone}:${Math.floor(home.slot / perPod)}`);
      const alpha = zoneAlpha(home.zone) * (pod ?? 1);
      if (alpha >= 1 && pod === undefined) return SETTLED_ROOM;
      return { alpha, clip: pod === undefined ? null : zone ?? null };
    };
    // People, back to front, with their lit screens beneath them.
    const drawn: Drawn[] = [];
    const sceneStill = still || frame.still;
    const t = sceneStill ? 0 : frame.now;
    for (const actor of actors.values()) {
      const pose = actorPose(actor, layout, beat, sceneStill);
      if (!pose) continue;
      // Frustum-cull actors completely outside the visible viewport (with room for tags, bubbles & emblems).
      const pbox = boxOf(pose);
      if (!inView(pbox.x, pbox.y, pbox.w, pbox.h, CELL.h + 24)) continue;
      // Someone with an exception jolts for a moment every two seconds.
      const jolt = (t + actor.phase * 250) % 2000;
      const shake = actor.person.emphasis === 'exception' && t && jolt < 360 ? Math.sin(jolt * 0.11) * 1.3 : 0;
      drawn.push({ actor, pose, ...sheetOf(actor, pose, level, theme, look, still, drawnSheet, sheetFade), room: roomOf(actor), shake });
    }
    drawn.sort((a, b) => a.pose.y - b.pose.y);
    if (atlas) {
      for (const item of drawn) {
        const seat = seatAt(layout, item.actor.home);
        if (!seat || item.actor.screen <= 0) continue;
        const box = screenBox(seat, item.actor.home.kind === 'watchdog' ? layout.watchdog?.station ?? null : null);
        ctx.globalAlpha = reveal * furniture * item.actor.screen * item.room.alpha;
        sprite(ctx, box.name, box.x, box.y, box.w, box.h, item.room.clip);
      }
    }
    for (const item of drawn) {
      const status = statusOf(item.actor);
      if (status === 'exception' && item.sheet) {
        ctx.globalAlpha = reveal * item.pose.alpha * item.room.alpha;
        const seat = item.pose.kind === 'seated' ? seatAt(layout, item.actor.home) : null;
        alarmRing(ctx, item.pose.x, seat ? seat.y + 9 : item.pose.y - 1, t);
      }
      const isSelected = item.actor.id === selected;
      const isMarquee = marqueeSelected.has(item.actor.id);
      if (isSelected || isMarquee || item.actor.id === hoverId) {
        const ring = boxOf(item.pose);
        ctx.globalAlpha = reveal * item.pose.alpha * item.room.alpha * (isSelected || isMarquee ? 1 : 0.55);
        ctx.beginPath(); ctx.ellipse(ring.x + ring.w / 2, ring.y + ring.h + 1, ring.w * 0.7, 4.5, 0, 0, Math.PI * 2);
        ctx.strokeStyle = isSelected ? '#f3d488' : isMarquee ? '#f0cf7a' : 'rgba(251, 241, 218, 0.9)';
        ctx.lineWidth = isSelected ? 2.2 : isMarquee ? 1.8 : 2;
        ctx.stroke();
        if (isMarquee && !isSelected) {
          ctx.fillStyle = 'rgba(240, 207, 122, 0.16)';
          ctx.fill();
        }
      }
      ctx.globalAlpha = reveal * (atlas ? furniture : 0);
      drawPerson(ctx, item);
    }
    ctx.globalAlpha = reveal * furniture;
    if (atlas && layout.mode === 'map') drawDocuments(ctx, layout, office, pending, landed);
    if (atlas && layout.mode === 'map' && layout.watchdog) {
      ctx.globalAlpha = reveal * furniture * blend.watchdogAlpha;
      drawWatchdogMonitor(ctx, layout.watchdog.station, office.watchdogSignals ?? 0, t, ports.fontFamily);
    }
    if (atlas) for (const zone of layout.zones) {
      if (!inView(zone.x, zone.y, zone.w, zone.h, 16)) continue;
      ctx.globalAlpha = reveal * furniture * zoneAlpha(zone.key);
      wallClock(ctx, zone, date, palette.daylight);
    }
    ctx.globalAlpha = 1;
    layers.drawGradeLayer(ctx, layout, settled ? `${shapeKey}|${look}|${hour}` : '', target => {
      target.globalAlpha = reveal;
      drawGrade(target, layout, palette, grade, layers.cachedLights(layout, shapeKey));
      target.globalAlpha = 1;
    });
    // Once the evening dims the room, a working screen casts a faint glow on its desk; by day a lit screen is
    // simply lit. The glow barely moves, so a full floor never shimmers.
    if (atlas && grade.dark > 0) {
      for (const item of drawn) {
        const seat = seatAt(layout, item.actor.home);
        if (!seat || item.actor.screen <= 0) continue;
        const box = screenBox(seat, item.actor.home.kind === 'watchdog' ? layout.watchdog?.station ?? null : null);
        const red = item.actor.person.emphasis === 'exception';
        const strength = 0.32 * grade.dark * (t ? 0.9 + 0.1 * flicker(t, item.actor.phase * 1.7) : 1);
        ctx.globalAlpha = reveal * furniture * item.room.alpha;
        glow(ctx, red ? '#ff7a6a' : '#9fd8ff', box.x + box.w / 2, box.y + box.h / 2, 15, item.actor.screen * strength);
      }
    }
    ctx.globalAlpha = 1;
    // Signals over the light: Watchdog beacon, world-space steam/harness badges, thought bubbles, emblems, particles.
    const watchdog = office.teams.find(team => team.kind === 'watchdog')?.lead;
    if (layout.watchdog && watchdog?.emphasis === 'exception') {
      const [sx, sy] = PROPS['watchdog-station'].slots!.alarm;
      const beacon = spriteArt('alarm');
      ctx.globalAlpha = t ? 0.6 + 0.4 * Math.abs(Math.sin(t / 300)) : 1;
      sprite(ctx, 'alarm', layout.watchdog.station.x + sx - beacon.anchor[0], layout.watchdog.station.y + sy - beacon.anchor[1], beacon.size[0], beacon.size[1]);
    }
    const tagsShown = new Map<string, { y: number; above: boolean; rect: Rect }>();
    const placedTagRects: Array<{ id: string; rect: Rect }> = [];
    const tagQueue: Array<{ item: Drawn; status: Status; anchor: TagAnchor }> = [];
    const lines = targets.tagLines(layout, frame.pixel, shapeKey, actorsVersion, actors, labelOf);
    for (const item of drawn) {
      if (!item.sheet) continue;
      const status = statusOf(item.actor);
      ctx.globalAlpha = reveal * item.pose.alpha * item.fade * item.room.alpha;
      const seat = item.pose.kind === 'seated' ? seatAt(layout, item.actor.home) : null;
      if (status === 'idle' && seat) {
        steam(ctx, seat.desk.x + seat.desk.w - 9, seat.desk.y + (seat.facing === 'up' ? 2 : 8), t + item.actor.phase * 300);
      }
      // Real live harness activity: orbiting Swarm orbs & running background terminal ">_" badge.
      const harness = item.actor.person.harness;
      if (harness && seat) {
        if (harness.swarmsRunning + harness.swarmsQueued > 0) {
          drawSwarmOrbs(ctx, seat.x, seat.desk.y - 2, harness.swarmsRunning, harness.swarmsQueued, t + item.actor.phase * 210, ports.fontFamily);
        }
        if (harness.commandsRunning > 0) {
          drawTerminalBadge(ctx, seat.desk.x + seat.desk.w - 8, seat.desk.y + 4, harness.commandsRunning, t + item.actor.phase * 130, ports.fontFamily);
        }
      }
      const anchor = targets.tagAnchor(item.actor, item.pose, layout, lines);
      if (!anchor) continue;
      tagQueue.push({ item, status, anchor });
      const tb = tagBox(ports.fontFamily, labelOf(item.actor.person), item.actor.person.role !== 'worker', anchor.x, anchor.y, frame.pixel);
      const rect: Rect = { x: tb.x, y: tb.y, w: tb.w, h: tb.h };
      tagsShown.set(item.actor.id, { y: tb.y, above: anchor.above, rect });
      placedTagRects.push({ id: item.actor.id, rect });
    }
    const collidesOtherTag = (actorId: string, candidate: Rect) =>
      placedTagRects.some(entry => entry.id !== actorId && overlapsRect(candidate, entry.rect));
    for (const item of drawn) {
      if (!item.sheet) continue;
      const status = statusOf(item.actor);
      const box = boxOf(item.pose);
      const tag = tagsShown.get(item.actor.id);
      const top = tag?.above ? tag.y - 1 : box.y - item.pose.lift;
      ctx.globalAlpha = reveal * item.pose.alpha * item.fade * item.room.alpha;
      if ((status === 'waiting' || status === 'blocked') && item.pose.kind === 'seated') {
        let bx = box.x + box.w / 2 + 6;
        const by = top + 2;
        const bubbleRect: Rect = { x: bx - 6, y: by - 16, w: 20, h: 12 };
        if (collidesOtherTag(item.actor.id, bubbleRect)) {
          const leftAlt = box.x + box.w / 2 - 14;
          if (!collidesOtherTag(item.actor.id, { x: leftAlt - 6, y: by - 16, w: 20, h: 12 })) bx = leftAlt;
        }
        if (status === 'blocked') blockedBubble(ctx, bx, by, t + item.actor.phase * 120);
        else thinking(ctx, bx, by, t + item.actor.phase * 120);
        continue;
      }
      const emphasis = item.actor.person.emphasis;
      if (!emphasis) continue;
      const name: SpriteName = emphasis === 'exception' ? 'emblem-exception' : sceneStill ? 'emblem-decision-still' : 'emblem-decision';
      const mark = spriteArt(name);
      const bob = emphasis === 'decision' && t ? Math.sin(t / 380 + item.actor.phase) * 1.8 : 0;
      let ex = box.x + box.w / 2 - mark.anchor[0] + item.shake;
      let ey = top - mark.size[1] + bob;
      // Keep lead emblems clear of the back-wall room plaque so '!' / '?' never clips behind room signs.
      const home = item.actor.home;
      if (item.pose.kind === 'seated' && home.kind === 'seat' && home.slot === LEAD_SLOT) {
        const zone = zones.get(home.zone);
        const wallClear = zone ? zone.y + BACK_WALL + 2 : -Infinity;
        if (ey < wallClear) {
          ex = box.x + box.w + 2 + item.shake;
          ey = Math.max(wallClear, box.y + 4) + bob;
        }
      }
      sprite(ctx, name, ex, ey, mark.size[0], mark.size[1]);
    }
    ctx.globalAlpha = 1;
    particles.draw(ctx, ports.fontFamily);
    // Subtle focus bracket on hovered facility/room-action or keyboard-focused target (world space).
    const hoveredFacility = (hoverId.startsWith('facility:') || hoverId.startsWith('room-break:') || hoverId.startsWith('room-huddle:'))
      ? targets.hitById(hoverId, actors, layout) : undefined;
    if (hoveredFacility && hoveredFacility.id !== 'facility:payroll') {
      frame.painter.hotspot(ctx, [hoveredFacility.x - 2, hoveredFacility.y - 2, hoveredFacility.w + 4, hoveredFacility.h + 4], frame.pixel, frame.now, 'hover');
    }
    const focused = focusId ? targets.hitById(focusId, actors, layout) : undefined;
    if (focused && focused.kind !== 'room') frame.painter.hotspot(ctx, [focused.x - 3, focused.y - 3, focused.w + 6, focused.h + 6], frame.pixel, frame.now, 'focus');
    state.onFocusObserved(focusId, focused);
    // Single batched screen-space pass for ALL name tags, room signs, badges, and tooltip.
    frame.screen();
    for (const { item, status, anchor } of tagQueue) {
      ctx.globalAlpha = reveal * item.pose.alpha * item.fade * item.room.alpha;
      const pulse = status === 'decision' ? (t ? 0.5 + 0.5 * Math.sin(t / 420 + item.actor.phase) : 1) : 0;
      const at = frame.project({ x: anchor.x + item.shake, y: anchor.y - item.pose.lift });
      nameTag(ctx, ports.fontFamily, labelOf(item.actor.person), status, item.actor.person.role !== 'worker', teamsByKey.get(item.actor.person.team)?.color ?? UI.gold,
        at.x, at.y, pulse, frame.pixel, palette.daylight);
    }
    drawSigns(frame, layout, teamsByKey, blend, office, reveal, hoverId, focusId);
    ctx.globalAlpha = 1;
    const tipHit = targets.hitById(hoverId || focusId, actors, layout);
    if (tipHit && tipHit.kind !== 'room' && tip.id === tipHit.id && tip.alpha > 0) tooltip(ctx, frame, tipHit, tip.alpha);
  }

  return {
    draw,
    clear() { signs.clear(); tipCache = null; },
  };
}
