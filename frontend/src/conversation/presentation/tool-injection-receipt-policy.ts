/**
 * Pure display-coverage policy and bounds for synthetic tool-injection receipts.
 *
 * Responsibility: own `TOOL_INJECTION_PRESENTATION_LIMITS`, safe untrusted
 * array reads (`arrayField`), and `injectionReceiptDisplaysFullPayload` so
 * eager grouping callers do not pull in the SVG/Markdown injection presenter.
 * No DOM or browser globals; never mutates input.
 */

import { TOOL_RESULT_SURFACES } from './tool-result-surfaces.generated';
import { field } from './tool-payload-values';

const PREVIEW_ITEMS = 16;
const AGENT_IDENTITIES = 4;
const SENDER_BUBBLES = 3;
const IDENTIFIER_UNITS = 512;
const TITLE_UNITS = 512;
const XML_INPUT_UNITS = TOOL_RESULT_SURFACES.notifications.swarm.displayScanChars;
const MARKDOWN_UNITS = TOOL_RESULT_SURFACES.notifications.swarm.displayReportChars;
const RAW_TEXT_UNITS = 16_384;
const ERROR_UNITS = 4_096;
const OUTPUT_PATH_UNITS = 4_096;
const ROLE_UNITS = 512;
const STATUS_UNITS = 128;
const META_UNITS = 128;
const STALL_TOOL_UNITS = 512;
const STALL_PROMPT_UNITS = 32_768;

export const TOOL_INJECTION_PRESENTATION_LIMITS = Object.freeze({
  previewItems: PREVIEW_ITEMS,
  agentIdentities: AGENT_IDENTITIES,
  senderBubbles: SENDER_BUBBLES,
  identifierUnits: IDENTIFIER_UNITS,
  titleUnits: TITLE_UNITS,
  xmlInputUnits: XML_INPUT_UNITS,
  markdownUnits: MARKDOWN_UNITS,
  rawTextUnits: RAW_TEXT_UNITS,
  errorUnits: ERROR_UNITS,
  outputPathUnits: OUTPUT_PATH_UNITS,
  roleUnits: ROLE_UNITS,
  statusUnits: STATUS_UNITS,
  metaUnits: META_UNITS,
  stallToolUnits: STALL_TOOL_UNITS,
  stallPromptUnits: STALL_PROMPT_UNITS,
});

const EMPTY_ARRAY: readonly unknown[] = Object.freeze([]);

export function arrayField(value: unknown, name: string): readonly unknown[] {
  const candidate = field(value, name);
  if (!Array.isArray(candidate)) return EMPTY_ARRAY;
  try {
    void candidate.length;
    return candidate;
  } catch {
    return EMPTY_ARRAY;
  }
}

/** Full display coverage, not merely a matching stored preview. Structured
 * inbox reports render selected fields, so cannot replace a verbatim witness.
 * Keep this beside the renderer's own item/text bounds to prevent drift.
 */
export function injectionReceiptDisplaysFullPayload(value: unknown, lane: 'inbox' | 'peer'): boolean {
  const previews = arrayField(value, 'previews');
  const count = field(value, 'count');
  if (!previews.length || previews.length > PREVIEW_ITEMS
      || (count !== undefined && count !== previews.length)) return false;
  return previews.every(preview => {
    const text = field(preview, 'text');
    if (field(preview, 'textTruncated') || typeof text !== 'string' || !text) return false;
    if (lane === 'inbox') return text.length <= RAW_TEXT_UNITS && !field(preview, 'injectionPayload');
    return text === text.trim() && text.length <= MARKDOWN_UNITS;
  });
}
