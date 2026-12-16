/**
 * Ensures `globalThis.document` mirrors `globalThis.window.document` before
 * `lit-html` evaluates in browser-emulated test realms.
 */
const g = globalThis as { document?: Document; window?: { document?: Document } };
if (typeof g.document === 'undefined' && g.window?.document) {
  g.document = g.window.document;
}
