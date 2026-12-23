import { describe, expect, it } from 'vitest';
import {
  DEFAULT_KEYBINDINGS,
  captureKeybindingFromEvent,
  findKeybindingConflict,
  keybindingMatchesEvent,
  keybindingToTokens,
  loadKeybindingOverrides,
  resetAllKeybindings,
  resolveAllKeybindings,
  saveKeybindingOverride,
} from './keybindings';

function createMemoryStorage(): Storage {
  const map = new Map<string, string>();
  return {
    get length() { return map.size; },
    clear() { map.clear(); },
    getItem(k: string) { return map.get(k) ?? null; },
    key(i: number) { return Array.from(map.keys())[i] ?? null; },
    removeItem(k: string) { map.delete(k); },
    setItem(k: string, v: string) { map.set(k, v); },
  };
}

describe('keybindings authority', () => {
  it('resolves defaults and persists custom overrides cleanly', () => {
    const storage = createMemoryStorage();
    expect(resolveAllKeybindings(storage).filePicker).toEqual(DEFAULT_KEYBINDINGS.filePicker);
    expect(resolveAllKeybindings(storage).terminal).toEqual({ mod: true, key: 'j' });

    saveKeybindingOverride('terminal', { mod: true, shift: true, key: 't' }, storage);
    const loaded = loadKeybindingOverrides(storage);
    expect(loaded.terminal).toEqual({ mod: true, shift: true, alt: false, key: 't' });
    expect(resolveAllKeybindings(storage).terminal).toEqual({ mod: true, shift: true, alt: false, key: 't' });

    resetAllKeybindings(storage);
    expect(resolveAllKeybindings(storage).terminal).toEqual({ mod: true, key: 'j' });
  });

  it('matches keyboard events including backslash Backslash code', () => {
    expect(keybindingMatchesEvent({ mod: true, key: '\\' }, {
      ctrlKey: false, metaKey: true, shiftKey: false, altKey: false, key: '\\', code: 'Backslash',
    })).toBe(true);
    expect(keybindingMatchesEvent({ mod: true, shift: true, key: 'j' }, {
      ctrlKey: true, metaKey: false, shiftKey: true, altKey: false, key: 'J', code: 'KeyJ',
    })).toBe(true);
    expect(keybindingMatchesEvent({ mod: true, key: 'j' }, {
      ctrlKey: true, metaKey: false, shiftKey: true, altKey: false, key: 'J', code: 'KeyJ',
    })).toBe(false);
  });

  it('captures valid modifier combos and detects conflicts', () => {
    const captured = captureKeybindingFromEvent({
      ctrlKey: false, metaKey: true, shiftKey: false, altKey: false, key: 'p', code: 'KeyP',
    });
    expect(captured).toEqual({ mod: true, shift: false, alt: false, key: 'p' });
    expect(keybindingToTokens(captured!)).toEqual(['Mod', 'P']);

    const all = resolveAllKeybindings(createMemoryStorage());
    expect(findKeybindingConflict('terminal', captured!, all)).toBe('filePicker');
    expect(findKeybindingConflict('filePicker', captured!, all)).toBeNull();
  });
});
