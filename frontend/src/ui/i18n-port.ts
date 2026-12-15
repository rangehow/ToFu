/**
 * Lightweight translation port for the pure `frontend/src/ui/` kit so UI
 * primitives localize across all 7 languages at runtime without statically
 * coupling the bundler-agnostic kit to Vite `?url` locale imports.
 */
export type UiTranslator = (key: string) => string;

let translator: UiTranslator | null = null;

export function setUiTranslator(fn: UiTranslator | null): void {
  translator = fn;
}

export function uiTranslate(key: string, fallback: string): string {
  if (!translator) return fallback;
  const value = translator(key);
  return value && value !== key ? value : fallback;
}
