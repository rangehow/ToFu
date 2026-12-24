import { describe, expect, it } from 'vitest';
import {
  allocateSlots, deskTagY, fitOffice, layoutOffice, MAP_PREVIEW_SEATS, MAP_ROOM_H, MAP_ROOM_W, MAP_ROOMS_PER_FLOOR,
  mapFloorCount, MIN_READABLE_SCALE, MIN_WIDTH, sceneScale, SEATS_PER_POD, shelfSlots, TAG_GAP, TAG_PILL, tagUnit,
  waitingSpots, type Rect, type TeamShape,
} from './layout';

const TEAMS: TeamShape[] = [
  { key: '/router', kind: 'router', seats: 3 },
  { key: '/harness', kind: 'project', seats: 0 },
  { key: '/tofu', kind: 'project', seats: 18 },
  { key: '/parallel', kind: 'project', seats: 3 },
  { key: '/knowledge', kind: 'project', seats: 7 },
  { key: '/watchdog', kind: 'watchdog', seats: 0 },
];
const overlap = (a: Rect, b: Rect) => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
const inside = (point: { x: number; y: number }, rect: Rect) =>
  point.x >= rect.x && point.x <= rect.x + rect.w && point.y >= rect.y && point.y <= rect.y + rect.h;

describe('two-level office map & studio room layouts', () => {
  for (const width of [1920, 1440, 1280, 1024, 768]) {
    it(`gives every team a uniform non-overlapping studio room on the Map with one Company Atrium at ${width}px`, () => {
      const layout = layoutOffice(width, TEAMS);
      expect(layout.mode).toBe('map');
      expect(layout.zones.map(zone => zone.key)).toEqual(['/router', '/harness', '/tofu', '/parallel', '/knowledge']);
      expect(layout.watchdog).not.toBeNull();
      expect(layout.atrium).not.toBeNull();
      // Zero procedural filler commons tiling.
      expect(layout.commons).toEqual([]);

      const rects = [layout.owner.room, layout.atrium!, ...layout.zones];
      rects.forEach((a, i) => rects.slice(i + 1).forEach(b => expect(overlap(a, b)).toBe(false)));

      // Single Company Atrium holds the ONE lounge and ONE coffee bar inside its bounds without overlapping.
      expect(overlap(layout.lounge, layout.bar)).toBe(false);
      for (const facility of [layout.lounge, layout.bar]) {
        expect(facility.x).toBeGreaterThanOrEqual(layout.atrium!.x);
        expect(facility.y).toBeGreaterThanOrEqual(layout.atrium!.y);
        expect(facility.x + facility.w).toBeLessThanOrEqual(layout.atrium!.x + layout.atrium!.w);
        expect(facility.y + facility.h).toBeLessThanOrEqual(layout.atrium!.y + layout.atrium!.h);
      }

      for (const zone of layout.zones) {
        expect(zone.x + zone.w).toBeLessThanOrEqual(layout.width);
        for (const seat of zone.seats) expect(inside(seat, zone)).toBe(true);
      }
      // Project studios on the Map are uniform modules capped to MAP_PREVIEW_SEATS (6) preview seats.
      const projects = layout.zones.filter(zone => zone.key !== '/router');
      for (const zone of projects) {
        expect(zone.w).toBe(MAP_ROOM_W);
        expect(zone.h).toBe(MAP_ROOM_H);
      }
      expect(layout.zones.find(zone => zone.key === '/tofu')!.seats).toHaveLength(MAP_PREVIEW_SEATS);
      expect(layout.zones.find(zone => zone.key === '/harness')!.seats).toHaveLength(0);
    });
  }

  it('lines people with an open owner question up in front of the owner office, clear of every room', () => {
    for (const width of [1920, 1280, 768]) {
      const layout = layoutOffice(width, TEAMS);
      const { room, door } = layout.owner;
      const spots = waitingSpots(layout);
      expect(spots.length).toBeGreaterThanOrEqual(6);
      expect(spots[0].x).toBeLessThan(door.x);
      for (const spot of spots) {
        expect(spot.y).toBeGreaterThan(room.y + room.h);
        expect(spot.x).toBeGreaterThanOrEqual(room.x);
        for (const zone of layout.zones) expect(inside(spot, zone)).toBe(false);
      }
    }
  });

  it('fits the whiteboard and the trophy shelf inside the owner office, clear of the desk and of each other', () => {
    for (const width of [1920, 768]) {
      const { room, desk, whiteboard, shelf } = layoutOffice(width, TEAMS).owner;
      for (const rect of [whiteboard, shelf]) {
        expect(rect.x).toBeGreaterThanOrEqual(room.x);
        expect(rect.x + rect.w).toBeLessThanOrEqual(room.x + room.w);
        expect(rect.y).toBeGreaterThanOrEqual(room.y);
        expect(overlap(rect, desk)).toBe(false);
      }
      expect(overlap(whiteboard, shelf)).toBe(false);
      const slots = shelfSlots(shelf);
      expect(slots.length).toBe(16);
      for (const slot of slots) expect(inside(slot, shelf)).toBe(true);
    }
  });

  it('keeps the Company Map readable and paginates large companies (>15 projects) across floors without ant-shrinking', () => {
    expect(mapFloorCount(8)).toBe(1);
    expect(mapFloorCount(15)).toBe(1);
    expect(mapFloorCount(16)).toBe(2);
    expect(mapFloorCount(30)).toBe(3);

    const many = Array.from({ length: 28 }, (_, i) => ({ key: `/p${i}`, kind: 'project' as const, seats: 24 }));
    const floor0 = fitOffice(1920, 1036, many, { kind: 'map', floor: 0 });
    const floor1 = fitOffice(1920, 1036, many, { kind: 'map', floor: 1 });
    const floor2 = fitOffice(1920, 1036, many, { kind: 'map', floor: 2 });
    expect(floor0.layout.floors).toBe(3);
    expect(floor0.layout.zones).toHaveLength(MAP_ROOMS_PER_FLOOR);
    expect(floor1.layout.zones).toHaveLength(MAP_ROOMS_PER_FLOOR);
    expect(floor2.layout.zones).toHaveLength(4);
    // Readable scale stays high even for a 28-project company.
    expect(floor0.scale).toBeGreaterThan(0.55);
    expect(floor0.layout.height * floor0.scale).toBeLessThanOrEqual(1036 + 1);
  });

  it('builds a full-scale Level-2 Project Studio Interior with all active worker pods, Incident Board, Break Corner, and Exit Door', () => {
    const busy = fitOffice(1920, 1032, TEAMS, { kind: 'room', key: '/tofu' });
    expect(busy.layout.mode).toBe('room');
    expect(busy.layout.roomKey).toBe('/tofu');
    expect(busy.layout.zones).toHaveLength(1);
    const zone = busy.layout.zones[0];
    expect(zone.key).toBe('/tofu');
    expect(zone.seats.length).toBeGreaterThanOrEqual(18);
    expect(zone.pods).toHaveLength(3);
    expect(busy.layout.roomExtras).not.toBeNull();
    expect(busy.layout.roomExtras!.huddleArea).toBeNull();
    expect(waitingSpots(busy.layout)).toEqual([]);
    for (const seat of zone.seats) expect(inside(seat, zone)).toBe(true);
    // All stacked pod tag bands stay clear inside the studio room.
    const pixel = 1 / busy.scale, half = (TAG_PILL * tagUnit(pixel)) / 2, clear = TAG_GAP * pixel - 1e-6;
    for (let i = 0; i < zone.pods.length; i += 1) {
      const seats = zone.seats.slice(i * SEATS_PER_POD, (i + 1) * SEATS_PER_POD);
      const front = seats.find(s => s.facing === 'down')!;
      const back = seats.find(s => s.facing === 'up')!;
      expect(deskTagY(front, 1, pixel) - half - clear).toBeGreaterThanOrEqual(zone.lead.desk.y + zone.lead.desk.h);
      expect(deskTagY(back, 1, pixel) + half + clear).toBeLessThanOrEqual(zone.y + zone.h);
    }

    // Idle studio gets a single central Huddle Table instead of empty pods or repeated couches.
    const idle = fitOffice(1920, 1032, TEAMS, { kind: 'room', key: '/harness' });
    expect(idle.layout.mode).toBe('room');
    expect(idle.layout.zones[0].pods).toHaveLength(0);
    expect(idle.layout.roomExtras!.huddleArea).not.toBeNull();
    expect(idle.scale).toBeGreaterThanOrEqual(1);
  });

  it('uses the same geometry for scale selection and the rendered floor', () => {
    const teams: TeamShape[] = Array.from({ length: 12 }, (_, i) => ({
      key: String(i), kind: i === 0 ? 'watchdog' : 'project', seats: (i % 5) * SEATS_PER_POD,
    }));
    for (const [width, height] of [[1280, 1], [1440, 840], [1920, 1200], [4800, 3000]]) {
      const { scale, layout } = fitOffice(width, height, teams);
      expect(layout).toEqual(layoutOffice(width, teams, height, scale));
      expect(layout.zones.map(zone => zone.key)).toEqual(teams.slice(1).map(team => team.key));
    }
  });

  it('keeps every seat while its person stays and fills the lowest vacancy', () => {
    const first = allocateSlots(new Map(), ['a', 'b', 'c']);
    const second = allocateSlots(first, ['c', 'd']);
    expect(second.get('c')).toBe(2);
    expect(second.get('d')).toBe(0);
  });

  it('converges deterministically with finite geometry and bounded decor across extreme short viewports (0..400px) and 1..50 teams in both Map and Room modes', () => {
    const heights = [0, 1, 10, 50, 100, 150, 200, 300, 400];
    const teamCounts = [1, 4, 12, 25, 50];

    for (const count of teamCounts) {
      const teams: TeamShape[] = Array.from({ length: count }, (_, i) => ({
        key: `/team-${i}`,
        kind: i === 0 ? 'router' : 'project',
        seats: ((i % 4) + 1) * SEATS_PER_POD,
      }));
      for (const h of heights) {
        const { scale, layout } = fitOffice(1280, h, teams);
        expect(Number.isFinite(scale)).toBe(true);
        expect(scale).toBeGreaterThanOrEqual(MIN_READABLE_SCALE);
        expect(scale).toBeLessThanOrEqual(1280 / MIN_WIDTH);
        expect(Number.isFinite(layout.width) && layout.width >= MIN_WIDTH && layout.width <= 8_192).toBe(true);
        expect(Number.isFinite(layout.height) && layout.height > 0).toBe(true);
        expect(layout.decor.length).toBeLessThan(100);
        for (const zone of layout.zones) {
          expect(Number.isFinite(zone.x) && zone.x >= 0 && zone.x + zone.w <= layout.width).toBe(true);
          expect(Number.isFinite(zone.y) && zone.y >= 0 && zone.y + zone.h <= layout.height).toBe(true);
        }
        // Also stress Room Interior mode for a heavily loaded team.
        if (count >= 4) {
          const roomFit = fitOffice(1280, h, teams, { kind: 'room', key: '/team-3' });
          expect(Number.isFinite(roomFit.scale)).toBe(true);
          expect(roomFit.scale).toBeGreaterThanOrEqual(MIN_READABLE_SCALE);
          expect(roomFit.layout.mode).toBe('room');
          expect(roomFit.layout.decor.length).toBeLessThan(20);
        }
      }
    }
    expect(sceneScale(768)).toBeCloseTo(0.6, 5);
  });
});
