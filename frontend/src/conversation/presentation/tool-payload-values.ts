/**
 * Shared untrusted tool-payload reads for presentation and card actions.
 * Entry points: record, field, stringField, scalarText, safeCoercedText,
 * boundedEllipsisText, boundedSliceText, boundedCommandText,
 * shellPromptOnly, serializedArgumentsPreview, recordedCommandText,
 * commandFromQuery, and nonNegativeInteger.
 * No DOM, input mutation or application state dependencies.
 */
import { asRecordOrEmpty as record, nonNegativeInteger } from '../../core/value-guards';

export type UnknownRecord = Readonly<Record<string, unknown>>;

export type BoundedText = Readonly<{
  value: string;
  truncated: boolean;
}>;

export type BoundedTextSlice = Readonly<{
  value: string;
  truncated: boolean;
  omittedUnits: number;
}>;

export { record, nonNegativeInteger };

/** A throwing getter is unavailable metadata; inherited fields remain valid. */
export function field(value: unknown, name: string): unknown {
  try {
    return record(value)[name];
  } catch {
    return undefined;
  }
}

export function stringField(value: unknown, name: string): string {
  const candidate = field(value, name);
  return typeof candidate === 'string' ? candidate : '';
}

export function scalarText(value: unknown): string {
  if (typeof value === 'string') return value;
  if (
    typeof value === 'number'
    || typeof value === 'boolean'
    || typeof value === 'bigint'
  ) return String(value);
  return '';
}

/** String coercion resilient to throwing `toString()` / Symbol values. */
export function safeCoercedText(value: unknown): string {
  if (value === null || value === undefined) return '';
  const scalar = scalarText(value);
  if (scalar || typeof value === 'string') return scalar;
  try {
    return String(value);
  } catch {
    return '';
  }
}

/** Bound text with an ellipsis (`…`) suffix when exceeding `limit` UTF-16 code units. */
export function boundedEllipsisText(
  value: unknown,
  limit: number,
  options?: { coerce?: boolean; freeze?: boolean },
): BoundedText {
  const text = options?.coerce ? safeCoercedText(value) : scalarText(value);
  const truncated = text.length > limit;
  const result: BoundedText = {
    value: truncated ? `${text.slice(0, limit)}…` : text,
    truncated,
  };
  return options?.freeze ? Object.freeze(result) : result;
}

/** Bound string-only text strictly to `limit` units (no ellipsis). */
export function boundedSliceText(value: unknown, limit: number): BoundedText {
  const text = typeof value === 'string' ? value : '';
  return { value: text.slice(0, limit), truncated: text.length > limit };
}

/** Bound string-only command text from the head or tail, tracking omitted units. */
export function boundedCommandText(
  value: unknown,
  limit: number,
  tail = false,
): BoundedTextSlice {
  const text = typeof value === 'string' ? value : '';
  const truncated = text.length > limit;
  return {
    value: tail && truncated ? text.slice(-limit) : text.slice(0, limit),
    truncated,
    omittedUnits: truncated ? text.length - limit : 0,
  };
}

/** A recorded shell prompt alone (`$`) is not command evidence. */
export function shellPromptOnly(value: string): boolean {
  return value.trim() === '$';
}

/** A serialized arguments-object preview (`{"command": ...}`) is not a displayable command. */
export function serializedArgumentsPreview(value: string): boolean {
  const trimmed = value.trim();
  return /^\{\s*"/.test(trimmed) || /^\{\s*\}/.test(trimmed);
}

/** Normalize one recorded command: strip one leading `$ ` prompt and reject prompt-only text. */
export function recordedCommandText(value: string): string {
  const trimmed = value.trim();
  if (!trimmed || shellPromptOnly(trimmed)) return '';
  return trimmed.replace(/^\$\s+/, '');
}

/**
 * Command evidence from a round's display query. ACP argument-JSON previews are
 * rejected instead of being rendered after a fabricated shell prompt.
 */
export function commandFromQuery(value: string): string {
  return serializedArgumentsPreview(value) ? '' : recordedCommandText(value);
}
