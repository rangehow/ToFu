/**
 * Lightweight, schema-free rich-response detectors and loaded-module disposal
 * hooks kept in the eager bundle (<1 KiB).
 * Heavy schema validation, charts, timelines, citations, and renderer DOM live
 * in `markdown.ts`, `renderer.ts`, and `tool-result.ts` and load lazily on
 * first `tofu-ui` fence, `ask_human` guidance control, or rich tool payload.
 */
import type { choice_prompt, form_prompt } from './contract.generated';

export type GuidanceAnswerMode = 'choice' | 'free_text' | 'batch';

export function isGuidanceAnswerMode(value: unknown): value is GuidanceAnswerMode {
  return value === 'choice' || value === 'free_text' || value === 'batch';
}

export function guidancePromptBlock(
  mode: GuidanceAnswerMode,
  interactionId: string,
  title: string,
): choice_prompt | form_prompt {
  return mode === 'choice'
    ? { type: 'choice_prompt', id: 'human-choice', title, interactionId }
    : { type: 'form_prompt', id: 'human-choice', title, interactionId };
}

/** Exact synchronous check matching `splitRichMarkdown` fence admission. */
export function hasRichResponseFence(source: string): boolean {
  if (!source || !source.includes('tofu-ui')) return false;
  return /^ {0,3}(?:`{3,}|~{3,})[ \t]*tofu-ui[ \t]*$/m.test(source);
}

/** Fast conservative check for tool payloads that may project to a RichResponse.
 * Zero false negatives: every input accepted by `projectRichToolResult` returns true. */
export function mayHaveRichToolResult(values: readonly unknown[], toolName = ''): boolean {
  if (toolName === 'compute_catalog'
      || /^mcp__(.+)__(?:get_queue_resource|compute_catalog)$/.test(toolName)) {
    return true;
  }
  const queue = values.slice();
  const visited = new WeakSet<object>();
  for (let cursor = 0; cursor < queue.length; cursor += 1) {
    const value = queue[cursor];
    if (typeof value === 'string') {
      if (value.includes('richResponse')) return true;
      continue;
    }
    if (!value || typeof value !== 'object' || Array.isArray(value)) continue;
    if (visited.has(value)) continue;
    visited.add(value);
    const record = value as Record<string, unknown>;
    if (Object.hasOwn(record, 'richResponse')) return true;
    for (const key of ['meta', 'content', 'structuredContent', 'structured_content', 'result']) {
      if (Object.hasOwn(record, key)) {
        const nested = record[key];
        if (Array.isArray(nested)) {
          for (const item of nested) {
            if (item && typeof item === 'object'
                && (item as { type?: unknown }).type === 'text'
                && typeof (item as { text?: unknown }).text === 'string') {
              queue.push((item as { text: string }).text);
            }
          }
        } else {
          queue.push(nested);
        }
      }
    }
  }
  return false;
}

let richMarkdownDisposer: ((host: HTMLElement) => void) | null = null;
let richResponseDisposer: ((host: HTMLElement) => void) | null = null;

export function registerRichMarkdownDisposer(dispose: (host: HTMLElement) => void): void {
  richMarkdownDisposer = dispose;
}

export function registerRichResponseDisposer(dispose: (host: HTMLElement) => void): void {
  richResponseDisposer = dispose;
}

export function disposeRichMarkdownIfLoaded(host: HTMLElement): void {
  richMarkdownDisposer?.(host);
}

export function disposeRichResponseIfLoaded(host: HTMLElement): void {
  richResponseDisposer?.(host);
}
