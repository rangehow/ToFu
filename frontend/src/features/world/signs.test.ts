import { describe, expect, it } from 'vitest';
import { fitLabel } from './label-fit';
import { layoutRoomSign } from './signs';

const measure = (text: string) => Array.from(text).length * 6;
const sign = (width: number, name = 'Tofu') => layoutRoomSign(name, '44/47', '25+ 人空闲', width, measure, measure);

describe('office wall signs', () => {
  it('keeps the completed count and idle text before spending space on a decorative bar', () => {
    expect(sign(180)).toMatchObject({ title: 'Tofu', showTally: true, showRoutine: true, showBar: true });
    expect(sign(152)).toMatchObject({ title: 'Tofu', showTally: true, showRoutine: true, showBar: false });
    expect(sign(110)).toMatchObject({ title: 'Tofu', showTally: true, showRoutine: false, showBar: false });
    expect(sign(65)).toMatchObject({ title: 'Tofu', showTally: false, showRoutine: false, showBar: false });
  });

  it('keeps translated project names within the wall rather than shrinking the type or pushing into the clock', () => {
    const width = 76;
    const name = '多设备工具路由和会话体验开发组';
    const layout = sign(width, name)!;
    expect(layout.title).toBe('多设备工具路由和会…');
    expect(layout.hasChip).toBe(false);
    expect(layout.width).toBeLessThanOrEqual(width);
    expect(sign(180, name)?.title).toBe(name);
    expect(sign(20)).toBeNull();
    expect(sign(44, '总负责人')?.title).toBe('总负责人');
  });
});

describe('canvas label fit', () => {
  it('preserves words where they fit and does not split surrogate pairs', () => {
    expect(fitLabel('Data project', 48, measure)).toBe('Data…');
    expect(fitLabel('🐢测试组', 18, measure)).toBe('🐢测…');
    expect(fitLabel('🐢测试组', 4, measure)).toBe('');
  });
});
