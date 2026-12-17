/**
 * Project the browser's language choice to the authenticated owner's durable
 * background-work mirror. The picker remains in index.ts. One coalesced intent
 * is queued; revisions fence delayed requests after an aborted/lost ACK.
 * Entry point: createLanguageMirror. All network and UI effects are ports.
 */
import type { UiLanguageMirror } from '../api/endpoint-registry/users';
import type { UiLanguage } from './languages.generated';

export type LanguageMirrorStatus = 'pending' | 'synced' | 'unsynced' | 'mismatch';
type Intent = { language: UiLanguage; initialize: boolean; generation: number };

export interface LanguageMirrorPorts {
  owner(): Promise<number | null>;
  read(signal: AbortSignal): Promise<UiLanguageMirror>;
  initialize(owner: number, language: UiLanguage, signal: AbortSignal): Promise<UiLanguageMirror>;
  write(owner: number, language: UiLanguage, revision: number, signal: AbortSignal): Promise<UiLanguageMirror>;
  isConflict(error: unknown): boolean;
  isLanguage(language: unknown): language is UiLanguage;
  status(value: LanguageMirrorStatus): void;
}

export function createLanguageMirror(ports: LanguageMirrorPorts) {
  let generation = 0;
  let pending: Intent | null = null;
  let running = false;
  let disposed = false;
  let active: AbortController | null = null;

  function checked(value: UiLanguageMirror, owner: number): UiLanguageMirror {
    if (!value || value.ownerId !== owner || !Number.isSafeInteger(value.revision)
        || value.revision < 0 || (value.revision === 0 && value.language !== null)
        || (value.revision > 0 && !ports.isLanguage(value.language))) {
      throw new Error('invalid UI-language mirror response');
    }
    return value;
  }

  async function run(intent: Intent): Promise<void> {
    const owner = await ports.owner();
    if (disposed || intent.generation !== generation) return;
    if (!Number.isSafeInteger(owner) || (owner ?? 0) < 1) throw new Error('authenticated owner unavailable');
    const ownerId = owner as number;
    const controller = new AbortController();
    active = controller;
    try {
      if (intent.initialize) {
        const current = checked(await ports.read(controller.signal), ownerId);
        if (disposed || intent.generation !== generation) return;
        const result = current.revision > 0
          ? current
          : checked(await ports.initialize(ownerId, intent.language, controller.signal), ownerId);
        if (!disposed && intent.generation === generation) {
          // A differing existing mirror is not a failed create. Keep the
          // local choice and require an explicit user action to replace it.
          ports.status(result.language === intent.language ? 'synced' : 'mismatch');
        }
        return;
      }
      let current = checked(await ports.read(controller.signal), ownerId);
      while (!disposed && intent.generation === generation) {
        // Even an equal value must advance the revision: an older request may
        // still be in flight after its ACK was lost or its fetch was aborted.
        try {
          const result = checked(await ports.write(
            ownerId, intent.language, current.revision, controller.signal), ownerId);
          if (result.language !== intent.language || result.revision !== current.revision + 1) {
            throw new Error('invalid UI-language write receipt');
          }
          if (!disposed && intent.generation === generation) ports.status('synced');
          return;
        } catch (error) {
          if (disposed || intent.generation !== generation) return;
          if (!ports.isConflict(error)) throw error;
          current = checked(await ports.read(controller.signal), ownerId);
        }
      }
    } finally {
      if (active === controller) active = null;
    }
  }

  async function drain(): Promise<void> {
    if (running || disposed) return;
    running = true;
    try {
      while (pending && !disposed) {
        const intent: Intent = pending;
        pending = null;
        try {
          await run(intent);
        } catch {
          if (!disposed && intent.generation === generation) ports.status('unsynced');
        }
      }
    } finally {
      running = false;
    }
  }

  function submit(language: UiLanguage, initialize: boolean): void {
    if (disposed || !ports.isLanguage(language)) return;
    pending = { language, initialize, generation: ++generation };
    active?.abort();
    ports.status('pending');
    void drain();
  }

  return Object.freeze({
    initialize: (language: UiLanguage) => submit(language, true),
    choose: (language: UiLanguage) => submit(language, false),
    dispose: () => { disposed = true; pending = null; active?.abort(); },
  });
}
