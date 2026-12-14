/**
 * Runtime bounds extracted from `contracts/client_crash_v1.schema.json`.
 * Keeps the 5.75 KiB raw JSON schema out of the startup bundle; parity with
 * the canonical schema is verified by `page-crash-journal.test.ts`.
 */
export const CLIENT_CRASH_MAX_BODY_BYTES = 1048576;

export const CLIENT_CRASH_LABEL_MAX_LENGTH = 64;

export const CLIENT_CRASH_ID_MAX_LENGTH = 64;

export const CLIENT_CRASH_ID_PATTERN = '^[A-Za-z0-9._:-]+$';

export const CLIENT_CRASH_ERROR_MAX_LENGTHS = Object.freeze({
  message: 4000,
  source: 2000,
  stack: 1000,
});

export const CLIENT_CRASH_CONTEXT_KEYS: Readonly<Record<string, number>> = Object.freeze({
  pageInstanceId: 64,
  view: 64,
  conversationId: 64,
  streamActive: 1,
  freezeMs: 16,
  usedJSHeapSize: 16,
  jsHeapSizeLimit: 16,
  domElements: 16,
});
