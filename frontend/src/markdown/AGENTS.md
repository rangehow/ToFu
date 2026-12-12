# Markdown rendering guidance

This directory owns the Markdown pipeline; parser installation stays in
`../markdown-policy.ts`. Read `docs/RENDER_CONTRACT.md` for user behavior.

- `index.ts` composes injected ports, environment invalidation and lifecycle.
- `prepare-source.ts`, `fences.ts`, `table-repair.ts` normalize source without DOM.
- `streaming-prefix.ts` computes exact raw-source closed block boundaries for
  O(tail) streaming reuse (preserving inline code brackets, complete inline
  links/images, task checkboxes, CJK headings/emphasis, and self-contained math
  while isolating reference definitions, raw HTML containers, and loose lists).
- `html-policy.ts` owns sanitizer, navigation and math-output ordering.
- `code-blocks.ts`, `highlight-worker.ts`, and `highlight-worker-client.ts` own
  scratch DOM, lazy Web Worker off-main-thread syntax highlighting with exact
  cache reuse and synchronous fallback, and mounted lazy-language completion.
- `render-cache.ts` owns exact-source LRU identity and shared variant capacity.
- `deferred-enrichment.ts` owns the temporary selection listener; clear queued
  work when the renderer changes document or is disposed.
- Retained `core/markdown.js` supplies runtime ports and delegated copy/fold
  actions only. Do not restore pipeline logic or cache state to that bridge.
- Streaming bypasses cache/highlighting/math layout. Clear cached/owned state on
  disposal; detached scratch nodes never stand for mounted content.

Verify with `markdown-rendering.test.cjs`, Markdown frontend contracts, then
`check:frontend` and the conversation-reading browser gate.
