/** Tofu office: the open-plan floor on the shared game stage (features/office-game/engine). Mounts the stage with
 * camera gestures (drag to pan, wheel or pinch to zoom, +/-/0 keys), spatial arrow-key focus over people and
 * documents, and a camera that fits the whole view, so a docked panel is an inset that crops the floor and the
 * camera pans to the chosen person instead of the floor shrinking. Hosts the world scene (scene.ts) with its art
 * (art.ts), follows the art theme, and gives the workspace (app.ts) its office: a new projection, report walks,
 * selection and focus, the dock inset, and what lies on the owner's desk.
 * Entry point: createOffice. */
import { t } from '../../i18n';
import { zoomAt, type Insets } from '../office-game/engine/camera';
import { mountStage } from '../office-game/engine/stage';
import { createWorldArt, type WorldArt } from './art';
import type { Office, Person } from './model';
import { createWorldScene, type OpenTarget, type WalkPlan } from './scene';
import { withRetainedSceneLayerStore, type SceneLayerStore } from './scene-layers';
import { watchTheme, worldTheme } from './skin';

export interface OfficePorts {
  open(target: OpenTarget): void;
  onViewChange?(zoom: number): void;
  onMarqueeChange?(ids: string[], commit: boolean): void;
  shortcut?(key: string): boolean;
  fontFamily?: string;
}

export interface OfficeMountLease {
  readonly fontFamily?: string;
  readonly art?: WorldArt;
  readonly layers?: SceneLayerStore;
  setArtOnLoad?(listener: (() => void) | null): void;
  onDestroy?(): void;
}

let pendingMountLease: OfficeMountLease | null = null;

/** Passes pre-read style inputs and/or a retained warm-asset lease to the next
 *  synchronous `createOffice` call (used by the `#/world` workspace adapter). */
export function withOfficeMountLease<T>(lease: OfficeMountLease, fn: () => T): T {
  const previous = pendingMountLease;
  pendingMountLease = lease;
  try {
    return fn();
  } finally {
    pendingMountLease = previous;
  }
}

function stateLabel(person: Person, waiting: boolean): string {
  if (person.emphasis === 'decision') return t(waiting ? 'world.state.atDoor' : 'world.state.asking');
  if (person.assignment?.status === 'failed' && person.state !== 'working') return t('world.state.failed');
  if (person.emphasis === 'exception') return t('world.state.exception');
  if (person.state === 'waiting' && person.assignment?.status === 'blocked') return t('world.state.blocked');
  return t(person.state === 'working' ? 'world.state.working' : person.state === 'waiting' ? 'world.state.waiting' : 'world.state.idle');
}

export function createOffice(ports: OfficePorts) {
  const lease = pendingMountLease;
  pendingMountLease = null;
  const viewport = document.createElement('div');
  viewport.className = 'w-office';
  const fontFamily = ports.fontFamily
    || lease?.fontFamily
    || getComputedStyle(document.documentElement).getPropertyValue('--font-ui').trim()
    || 'sans-serif';
  const stage = mountStage(viewport, { label: t('world.stage'), fontFamily, gestures: 'camera', navigation: 'targets', opaque: true });
  viewport.setAttribute('role', 'region');
  stage.camera.fit = 'contain';
  stage.camera.fitTo = 'view';
  // data-art="ready": the theme's atlas and sprites have decoded and the furniture is drawn.
  const retainedArt = Boolean(lease?.art);
  let art!: WorldArt;
  const onArtLoad = () => {
    if (art.theme()) viewport.dataset.art = 'ready';
    stage.wake();
  };
  if (lease?.art) {
    art = lease.art;
    lease.setArtOnLoad?.(onArtLoad);
  } else {
    art = createWorldArt(onArtLoad);
  }
  const makeScene = () => createWorldScene({
    open: target => ports.open(target),
    wake: () => stage.wake(),
    camera: stage.camera,
    fontFamily,
    art,
    onViewChange: zoom => ports.onViewChange?.(zoom),
    onMarqueeChange: (ids, commit) => ports.onMarqueeChange?.(ids, commit),
    shortcut: key => ports.shortcut?.(key) ?? false,
    text: {
      get ownerPlate() { return t('world.office.owner'); },
      get watchdogPlate() { return t('world.role.watchdog'); },
      person(person, waiting) {
        const state = stateLabel(person, waiting);
        return { label: `${person.name}${person.detail ? ` · ${person.detail}` : ''} · ${state}`, state };
      },
      document: kind => t(kind === 'deliverable' ? 'world.doc.deliverable' : 'world.doc.report'),
      pile: count => t('world.doc.pile', { count }),
      board: (done, total) => t('world.board.title', { done, total }),
      roomBoardLabel: (team, done, total) => t('world.board.roomTitle', { team, done, total }),
      trophy: title => t('world.trophy.label', { title }),
      get trophyDetail() { return t('world.trophy.detail'); },
      trophyMore: count => t('world.trophy.more', { count }),
      routine: (count, more) => t(more ? 'world.team.routineMore' : 'world.team.routine', { count }),
      get payrollBoardTitle() { return t('world.facility.payroll'); },
      payrollBoardDetail: (wage, saved) => saved
        ? t('world.facility.payrollDetailSaved', { wage, saved })
        : t('world.facility.payrollDetail', { wage }),
      get ownerDeskLabel() { return t('world.facility.ownerDesk'); },
      get ownerDeskDetail() { return t('world.facility.ownerDeskDetail'); },
      get coffeeBarLabel() { return t('world.facility.coffeeBar'); },
      coffeeBarDetail: count => t('world.facility.coffeeBarDetail', { count }),
      get printerLabel() { return t('world.facility.printer'); },
      get printerDetail() { return t('world.facility.printerDetail'); },
      get loungeLabel() { return t('world.facility.lounge'); },
      loungeDetail: (swarms, commands) => t('world.facility.loungeDetail', { swarms, commands }),
      personWageDetail: (wage, saved) => saved
        ? t('world.person.wageSaved', { wage, saved })
        : t('world.person.wage', { wage }),
      personHarnessDetail: (swarms, commands) => t('world.person.harness', { swarms, commands }),
      enterRoom: team => t('world.room.enter', { team }),
      get enterRoomShort() { return t('world.room.enterShort'); },
      get exitRoom() { return t('world.room.exit'); },
      incidentBoard: count => t('world.room.incidents', { count }),
      get incidentBoardClean() { return t('world.room.incidentsClean'); },
      incidentBadge: count => t('world.room.incidentBadge', { count }),
      moreWorking: count => t('world.room.moreWorking', { count }),
      restingStudio: count => t('world.room.resting', { count }),
      get restingEmpty() { return t('world.room.restingEmpty'); },
      roomBreakLabel: team => t('world.room.breakLabel', { team }),
      roomBreakDetail: count => t('world.facility.coffeeBarDetail', { count }),
      roomBreakPlate: count => t('world.room.breakPlate', { count }),
      get roomIdlePrompt() { return t('world.room.idlePrompt'); },
      get atriumLoungePlate() { return t('world.atrium.lounge'); },
      get atriumPrinterPlate() { return t('world.atrium.printer'); },
      get atriumCoffeePlate() { return t('world.atrium.coffee'); },
    },
  });
  const scene = lease?.layers ? withRetainedSceneLayerStore(lease.layers, makeScene) : makeScene();
  scene.setTheme(worldTheme());
  stage.setScene(scene.scene);
  if (art.theme()) {
    viewport.dataset.art = 'ready';
    // Warm art is already decoded; settle furniture opacity to 1 before any layout exists
    // so frame 1 blits the cached floorLayer instead of repainting floorBase + furnitureLayer.
    if (!stage.still()) {
      scene.scene.setStill?.(true);
      scene.scene.setStill?.(false);
    }
  }
  const stopTheme = watchTheme(next => scene.setTheme(next));
  // Focus returns to whoever had it when a panel closes; a pointer opens a panel without focusing anyone.
  let lastFocused = '';
  let lastSelected = '';
  viewport.addEventListener('focusin', event => {
    const id = (event.target as HTMLElement | null)?.dataset?.target;
    if (id) lastFocused = id;
  });
  const viewCenter = () => ({
    x: stage.camera.insets.left + (stage.camera.viewWidth - stage.camera.insets.left - stage.camera.insets.right) / 2,
    y: stage.camera.insets.top + (stage.camera.viewHeight - stage.camera.insets.top - stage.camera.insets.bottom) / 2,
  });

  return {
    element: viewport,
    /** A new projection; `settling` while the office's first reads have not all answered. */
    update(office: Office, settling: boolean) { scene.update(office, settling); },
    resize(width: number, height: number) { scene.setViewport(width, height); },
    walk(plan: WalkPlan, done: () => void, dropped?: () => void) { scene.walk(plan, done, dropped); },
    /** Pop a floating "+¥" receipt over a desk when real daily spend increases. */
    popWage(id: string, deltaCny: number) { scene.popWage(id, deltaCny); },
    /** Documents actually on the owner's desk (one still being carried is not there yet). */
    documentCounts: () => scene.documentCounts(),
    isWalking: (id: string) => scene.isWalking(id),
    focus(id: string) { stage.resumeFollow(); stage.focusTarget(id); },
    /** The person whose panel is open: ringed, and the camera brings them into the frame. */
    select(id: string | null) {
      if (id) { lastSelected = id; stage.resumeFollow(); }
      scene.select(id);
    },
    restoreFocus() { const id = lastFocused || lastSelected; if (id) stage.focusTarget(id); },
    /** Screen space a docked panel covers: the camera keeps the scale and pans within what stays visible. */
    setInsets(insets: Insets) { stage.setInsets(insets); },
    zoomIn() { zoomAt(stage.camera, 1.25, viewCenter()); ports.onViewChange?.(stage.camera.zoom); stage.wake(); },
    zoomOut() { zoomAt(stage.camera, 0.8, viewCenter()); ports.onViewChange?.(stage.camera.zoom); stage.wake(); },
    resetView() { stage.resetView(); },
    setMarqueeMode(active: boolean) { stage.setMarqueeMode(active); },
    isMarqueeMode: () => stage.isMarqueeMode(),
    clearMarquee() { scene.clearMarquee(); },
    marqueeIds: () => scene.marqueeIds(),
    setMotionPaused(paused: boolean) { stage.setMotionPaused(paused); },
    isMotionPaused: () => stage.still(),
    layout: () => scene.layout(),
    viewMode: () => scene.viewMode(),
    enterRoom(key: string) { scene.enterRoom(key); },
    exitRoom() { scene.exitRoom(); },
    setFloor(floor: number) { scene.setFloor(floor); },
    inspect: () => ({ ...scene.inspect(), camera: { ...stage.camera, insets: { ...stage.camera.insets } }, metrics: stage.metrics() }),
    destroy() {
      stopTheme();
      stage.dispose();
      scene.dispose();
      if (retainedArt) lease?.setArtOnLoad?.(null);
      else art.dispose();
      lease?.onDestroy?.();
      viewport.remove();
    },
  };
}
export type OfficeScene = ReturnType<typeof createOffice>;
