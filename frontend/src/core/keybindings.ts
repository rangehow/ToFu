/**
 * Customizable Keyboard Shortcuts Authority (`keybindings.ts`).
 *
 * Single source of truth for global workbench shortcuts and user-customized
 * bindings (persisted in `localStorage` under `tofu_keybindings_v1`).
 * Consumed by `application-shell/interactions/shortcuts.ts`, `command-palette`,
 * and `shortcuts-help`. Zero external dependencies, zero timers.
 */

export type KeybindingActionId =
  | 'commandPalette'
  | 'filePicker'
  | 'workspaceSearch'
  | 'sidebarSearch'
  | 'diffReview'
  | 'terminal'
  | 'livePreview'
  | 'attentionCenter'
  | 'contextDock'
  | 'sidebar'
  | 'settings'
  | 'shortcutsHelp';

export interface KeybindingSpec {
  readonly mod?: boolean;
  readonly shift?: boolean;
  readonly alt?: boolean;
  readonly key: string;
}

export const KEYBINDINGS_STORAGE_KEY = 'tofu_keybindings_v1';

export const DEFAULT_KEYBINDINGS: Readonly<Record<KeybindingActionId, KeybindingSpec>> = Object.freeze({
  commandPalette: Object.freeze({ mod: true, key: 'k' }),
  filePicker: Object.freeze({ mod: true, key: 'p' }),
  workspaceSearch: Object.freeze({ mod: true, shift: true, key: 'p' }),
  sidebarSearch: Object.freeze({ mod: true, shift: true, key: 'f' }),
  diffReview: Object.freeze({ mod: true, shift: true, key: 'd' }),
  terminal: Object.freeze({ mod: true, key: 'j' }),
  livePreview: Object.freeze({ mod: true, shift: true, key: 'j' }),
  attentionCenter: Object.freeze({ mod: true, key: 'i' }),
  contextDock: Object.freeze({ mod: true, key: '\\' }),
  sidebar: Object.freeze({ mod: true, key: 'b' }),
  settings: Object.freeze({ mod: true, key: ',' }),
  shortcutsHelp: Object.freeze({ mod: true, key: '/' }),
});

export const ALL_KEYBINDING_IDS: readonly KeybindingActionId[] = Object.freeze([
  'commandPalette',
  'filePicker',
  'workspaceSearch',
  'sidebarSearch',
  'diffReview',
  'terminal',
  'livePreview',
  'attentionCenter',
  'contextDock',
  'sidebar',
  'settings',
  'shortcutsHelp',
]);

function normalizeKey(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.length === 1) return trimmed.toLowerCase();
  return trimmed.toLowerCase();
}

function isValidSpec(value: unknown): value is KeybindingSpec {
  if (!value || typeof value !== 'object') return false;
  const obj = value as Record<string, unknown>;
  if (typeof obj.key !== 'string' || !obj.key.trim()) return false;
  return Boolean(obj.mod || obj.alt);
}

export function loadKeybindingOverrides(
  storage: Pick<Storage, 'getItem'> | null | undefined = typeof localStorage !== 'undefined' ? localStorage : null,
): Partial<Record<KeybindingActionId, KeybindingSpec>> {
  if (!storage) return {};
  try {
    const raw = storage.getItem(KEYBINDINGS_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (!parsed || typeof parsed !== 'object') return {};
    const out: Partial<Record<KeybindingActionId, KeybindingSpec>> = {};
    for (const id of ALL_KEYBINDING_IDS) {
      const candidate = parsed[id];
      if (isValidSpec(candidate)) {
        out[id] = {
          mod: Boolean(candidate.mod),
          shift: Boolean(candidate.shift),
          alt: Boolean(candidate.alt),
          key: normalizeKey(candidate.key),
        };
      }
    }
    return out;
  } catch {
    return {};
  }
}

export function saveKeybindingOverride(
  action: KeybindingActionId,
  spec: KeybindingSpec | null,
  storage: Pick<Storage, 'getItem' | 'setItem' | 'removeItem'> | null | undefined = typeof localStorage !== 'undefined' ? localStorage : null,
): Partial<Record<KeybindingActionId, KeybindingSpec>> {
  const current = loadKeybindingOverrides(storage);
  if (spec === null) {
    delete current[action];
  } else {
    current[action] = {
      mod: Boolean(spec.mod),
      shift: Boolean(spec.shift),
      alt: Boolean(spec.alt),
      key: normalizeKey(spec.key),
    };
  }
  if (storage) {
    try {
      if (Object.keys(current).length === 0) {
        storage.removeItem(KEYBINDINGS_STORAGE_KEY);
      } else {
        storage.setItem(KEYBINDINGS_STORAGE_KEY, JSON.stringify(current));
      }
    } catch { /* ignore storage restrictions */ }
  }
  return current;
}

export function resetAllKeybindings(
  storage: Pick<Storage, 'removeItem'> | null | undefined = typeof localStorage !== 'undefined' ? localStorage : null,
): void {
  try {
    storage?.removeItem(KEYBINDINGS_STORAGE_KEY);
  } catch { /* ignore */ }
}

export function resolveKeybinding(
  action: KeybindingActionId,
  overrides?: Partial<Record<KeybindingActionId, KeybindingSpec>>,
): KeybindingSpec {
  return overrides?.[action] ?? DEFAULT_KEYBINDINGS[action];
}

export function resolveAllKeybindings(
  storage?: Pick<Storage, 'getItem'> | null,
): Record<KeybindingActionId, KeybindingSpec> {
  const overrides = loadKeybindingOverrides(storage);
  const out = {} as Record<KeybindingActionId, KeybindingSpec>;
  for (const id of ALL_KEYBINDING_IDS) {
    out[id] = resolveKeybinding(id, overrides);
  }
  return out;
}

export function keybindingMatchesEvent(
  spec: KeybindingSpec,
  e: Pick<KeyboardEvent, 'ctrlKey' | 'metaKey' | 'shiftKey' | 'altKey' | 'key' | 'code'>,
): boolean {
  const mod = Boolean(e.ctrlKey || e.metaKey);
  if (Boolean(spec.mod) !== mod) return false;
  if (Boolean(spec.shift) !== Boolean(e.shiftKey)) return false;
  if (Boolean(spec.alt) !== Boolean(e.altKey)) return false;
  const target = normalizeKey(spec.key);
  if (target === '\\') {
    return e.key === '\\' || e.code === 'Backslash';
  }
  return normalizeKey(e.key) === target;
}

export function keybindingToTokens(spec: KeybindingSpec): string[] {
  const tokens: string[] = [];
  if (spec.mod) tokens.push('Mod');
  if (spec.alt) tokens.push('Alt');
  if (spec.shift) tokens.push('Shift');
  const display = spec.key.length === 1 ? spec.key.toUpperCase() : spec.key;
  tokens.push(display);
  return tokens;
}

export function captureKeybindingFromEvent(
  e: Pick<KeyboardEvent, 'ctrlKey' | 'metaKey' | 'shiftKey' | 'altKey' | 'key' | 'code'>,
): KeybindingSpec | null {
  const ignored = new Set(['Control', 'Meta', 'Shift', 'Alt', 'Escape', 'Tab', 'Enter', 'Backspace', 'Delete']);
  if (ignored.has(e.key)) return null;
  const mod = Boolean(e.ctrlKey || e.metaKey);
  if (!mod && !e.altKey) return null;
  const key = e.code === 'Backslash' ? '\\' : normalizeKey(e.key);
  if (!key) return null;
  return {
    mod,
    shift: Boolean(e.shiftKey),
    alt: Boolean(e.altKey),
    key,
  };
}

export function findKeybindingConflict(
  action: KeybindingActionId,
  candidate: KeybindingSpec,
  all: Readonly<Record<KeybindingActionId, KeybindingSpec>>,
): KeybindingActionId | null {
  for (const id of ALL_KEYBINDING_IDS) {
    if (id === action) continue;
    const other = all[id];
    if (
      Boolean(other.mod) === Boolean(candidate.mod)
      && Boolean(other.shift) === Boolean(candidate.shift)
      && Boolean(other.alt) === Boolean(candidate.alt)
      && normalizeKey(other.key) === normalizeKey(candidate.key)
    ) {
      return id;
    }
  }
  return null;
}
