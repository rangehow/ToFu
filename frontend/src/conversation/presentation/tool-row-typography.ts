/**
 * Pure verb/target split for reading tool-row intent labels.
 *
 * Responsibility: split a native intent label such as `Read src/a.ts`,
 * `Search /re/ in src` or a shell command into verb, separator and target
 * without changing, translating or reordering any character. Entry point:
 * `splitToolRowLabel`. Unknown labels return null and render unchanged. No
 * DOM, state or transport.
 */

export interface ToolRowLabelParts {
  readonly leading: string;
  readonly verb: string;
  readonly separator: string;
  readonly target: string;
  readonly targetMonospace: boolean;
}

const ENGLISH_VERBS = new Set([
  'read', 'search', 'grep', 'list', 'find', 'edit', 'write', 'create', 'delete',
  'remove', 'move', 'rename', 'apply', 'insert', 'update', 'fetch', 'inspect',
  'view', 'show', 'get', 'run', 'execute', 'recall', 'think', 'open', 'close',
  'screenshot', 'click', 'type', 'navigate', 'spawn', 'use', 'call', 'install',
  'load', 'delete', 'patch', 'replace', 'status', 'list_dir',
]);
const CHINESE_VERBS = /^(读取|搜索|查找|列表|编辑|写入|应用补丁|删除|运行|执行|查看|获取)(?=[\s:：]|$)/;
const PATCH_VERB = /^(\s*)(apply)(\s+)(patch|diff)(\s*:?\s*)([\s\S]*)$/i;
const READ_FILES_VERB = /^(\s*)(read)(\s+)(files?|knowledge|saved tool results)(\s*:?\s*)([\s\S]*)$/i;
const ASCII_WORD = /^(\s*)([A-Za-z][A-Za-z0-9_-]*)([\s\S]*)$/;
const COMMAND_WORD = /^(\s*)([A-Za-z0-9_./-]+)([\s\S]*)$/;
const SEPARATOR = /^\s*:?\s*/;

/**
 * @param label native label text
 * @param command true for `.ptool-cmd-desc-command` shell labels
 */
export function splitToolRowLabel(label: string, command = false): ToolRowLabelParts | null {
  if (!label.trim()) return null;
  if (command) {
    const match = COMMAND_WORD.exec(label);
    if (!match || !match[3].trim()) return null;
    const rest = match[3];
    const separator = /^\s+/.exec(rest)?.[0] ?? '';
    const target = rest.slice(separator.length);
    if (!sepIsPresent(separator)) return null;
    return { leading: match[1], verb: match[2], separator, target, targetMonospace: true };
  }
  const patch = PATCH_VERB.exec(label);
  if (patch && patch[6].trim()) {
    return {
      leading: patch[1], verb: `${patch[2]} ${patch[4]}`, separator: patch[5],
      target: patch[6], targetMonospace: true,
    };
  }
  const readFiles = READ_FILES_VERB.exec(label);
  if (readFiles && readFiles[6].trim()) {
    return {
      leading: readFiles[1], verb: `${readFiles[2]} ${readFiles[4]}`, separator: readFiles[5],
      target: readFiles[6], targetMonospace: true,
    };
  }
  const chinese = CHINESE_VERBS.exec(label);
  if (chinese) {
    const rest = label.slice(chinese[0].length);
    const separator = SEPARATOR.exec(rest)?.[0] ?? '';
    const target = rest.slice(separator.length);
    if (!target.trim()) return null;
    return { leading: '', verb: chinese[1], separator, target, targetMonospace: true };
  }
  const word = ASCII_WORD.exec(label);
  if (!word || !ENGLISH_VERBS.has(word[2].toLowerCase())) return null;
  const rest = word[3];
  const separator = SEPARATOR.exec(rest)?.[0] ?? '';
  if (!sepIsPresent(separator)) return null;
  const target = rest.slice(separator.length);
  if (!target.trim()) return null;
  return {
    leading: word[1], verb: word[2], separator, target,
    targetMonospace: true,
  };
}

function sepIsPresent(value: string): boolean {
  return value.length > 0 && /[\s:]/.test(value);
}
