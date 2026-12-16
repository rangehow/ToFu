/**
 * Ensure `globalThis.document` is populated from `globalThis.window.document`
 * before `lit-html` evaluates its module body in headless Node/JSDOM test
 * harnesses that expose `global.window` prior to setting `global.document`.
 * Complete no-op in real browsers and standard jsdom environments.
 */
if (
  typeof globalThis.document === "undefined"
  && typeof globalThis.window !== "undefined"
  && globalThis.window?.document
) {
  (globalThis as unknown as { document: Document }).document = globalThis.window.document;
}
