/**
 * Exact identity, semantic category and user-facing intent of one tool/program block.
 * Entry points: toolSummaryIdentity, toolCategoryOf, toolPanelCategoryOf.
 * Pure projection shared by native header decoration, category filtering and
 * round search (`../ui/tool-summary.ts`, `../ui/round-outline.ts`,
 * `grouped-turn-layout.ts`) and the live-status row (`view-model/live-turns.ts`).
 * Dependencies: view-model block types only; no DOM.
 */
import type { ConversationBlockViewModel } from './view-model/types';
import { recordedCommandText, serializedArgumentsPreview, shellPromptOnly } from './tool-payload-values';

export type ToolCategory = 'read' | 'search' | 'edit' | 'run' | 'web' | 'agent' | 'other';
export type ToolFilterBucket = 'read' | 'run' | 'edit' | 'other';

const record = (value: unknown): Record<string, unknown> => value && typeof value === 'object'
  && !Array.isArray(value) ? value as Record<string, unknown> : {};
const text = (value: unknown): string => typeof value === 'string' ? value : '';

function parseArgs(raw: unknown): Record<string, unknown> {
  let input = raw;
  if (typeof input === 'string' && input.length <= 120_000) {
    try { input = JSON.parse(input); } catch { input = null; }
  }
  return record(input);
}

function extractReadPaths(args: Record<string, unknown>): string {
  let reads = args.reads;
  if (typeof reads === 'string' && reads.length <= 120_000) {
    try { reads = JSON.parse(reads); } catch { reads = null; }
  }
  if (Array.isArray(reads) && reads.length) {
    return reads.slice(0, 4).map((entry) => {
      if (typeof entry === 'string') return entry.trim();
      const obj = record(entry);
      const p = text(obj.path).trim() || text(obj.file_path).trim();
      if (!p) return '';
      const sl = typeof obj.start_line === 'number' ? obj.start_line
        : typeof obj.offset === 'number' ? obj.offset : null;
      const el = typeof obj.end_line === 'number' ? obj.end_line : null;
      if (sl !== null && el !== null) return `${p} L${sl}-${el}`;
      if (sl !== null) return `${p} L${sl}+`;
      return p;
    }).filter(Boolean).join(', ');
  }
  if (Array.isArray(args.paths) && args.paths.length) {
    return args.paths.slice(0, 4).map(text).filter(Boolean).join(', ');
  }
  return '';
}

function extractBatchTarget(args: Record<string, unknown>): string {
  if (Array.isArray(args.searches) && args.searches.length) {
    return args.searches.slice(0, 3).map((entry) => {
      const obj = record(entry);
      return text(obj.query) || text(obj.pattern) || text(obj.glob);
    }).filter(Boolean).join(', ');
  }
  if (Array.isArray(args.urls) && args.urls.length) {
    return args.urls.slice(0, 3).map((entry) => (
      typeof entry === 'string' ? entry : text(record(entry).url)
    )).filter(Boolean).join(', ');
  }
  if (Array.isArray(args.queries) && args.queries.length) {
    return args.queries.slice(0, 3).map((entry) => (
      typeof entry === 'string' ? entry : text(record(entry).query)
    )).filter(Boolean).join(', ');
  }
  if (Array.isArray(args.edits) && args.edits.length) {
    const paths = new Set<string>();
    for (const entry of args.edits.slice(0, 8)) {
      const p = text(record(entry).path).trim();
      if (p) paths.add(p);
    }
    return [...paths].slice(0, 3).join(', ');
  }
  if (Array.isArray(args.names) && args.names.length) {
    return args.names.slice(0, 4).map(text).filter(Boolean).join(', ');
  }
  return '';
}

const READ_TOOLS = new Set([
  'read_file', 'read_files', 'desktop_read_file', 'list_dir', 'list_files',
  'desktop_list_files', 'git_status', 'git_diff', 'git_log', 'repo_map',
  'code_symbols', 'read_tool_artifact', 'read_skill_resource', 'load_skill',
  'inspect_image', 'inspect_video', 'get_conversation', 'list_conversations',
  'todo_list', 'project_info', 'project_list', 'worktree_list',
]);
const SEARCH_TOOLS = new Set([
  'grep_search', 'search_files', 'glob', 'find_files', 'search_tools',
  'search_memories', 'search_knowledge', 'search_tool_artifact', 'search_skills',
]);
const EDIT_TOOLS = new Set([
  'edit_file', 'multi_edit', 'write_file', 'desktop_write_file', 'apply_diff',
  'apply_diffs', 'apply_patch', 'patch_file', 'insert_content', 'insert_contents',
  'delete_file', 'move_file', 'create_file', 'create_directory', 'mkdir',
  'project_commit', 'create_memory', 'update_memory', 'delete_memory', 'merge_memories',
]);
const RUN_TOOLS = new Set([
  'run_command', 'desktop_run_command', 'code_exec', 'bash_exec', 'shell', 'bash',
  'exec_command', 'execute', 'execute_program', 'execute_tools', 'poll', 'kill',
  'check_background_command', 'kill_background_command', 'browser_execute_js',
]);
const WEB_TOOLS = new Set([
  'web_search', 'web_fetch', 'fetch_url', 'download_file', 'resource_download',
]);
const AGENT_TOOLS = new Set([
  'spawn_agents', 'spawn_subagent', 'await_agents', 'get_agent_result',
  'subagent_status', 'swarm_status', 'terminate_subagent', 'send_agent_message',
  'delegate_project_work', 'await_project_workers', 'review_project_work',
  'cancel_project_work', 'report_to_user', 'finish_project_request',
  'ask_human', 'ask_user_question', 'request_approval', 'request_user_decision',
]);

/** Pure semantic category for icon tinting and row decoration. */
export function toolCategoryOf(toolName: string): ToolCategory {
  const raw = toolName.trim().toLowerCase();
  if (!raw) return 'other';
  const leaf = raw.split('__').pop() ?? raw;
  if (EDIT_TOOLS.has(leaf)) return 'edit';
  if (RUN_TOOLS.has(leaf)) return 'run';
  if (SEARCH_TOOLS.has(leaf)) return 'search';
  if (READ_TOOLS.has(leaf)) return 'read';
  if (WEB_TOOLS.has(leaf) || leaf.startsWith('browser_')) return 'web';
  if (AGENT_TOOLS.has(leaf)) return 'agent';
  if (/^(write|edit|patch|apply_diff|apply_patch|delete|move|insert|create)_/.test(leaf)) return 'edit';
  if (/search|grep|find|glob|lookup/.test(leaf)) return 'search';
  if (/^(read|list|ls|get|inspect|view|show|describe|git)_/.test(leaf)) return 'read';
  if (/^(run|exec|bash|shell|poll|kill)_/.test(leaf)) return 'run';
  return 'other';
}

/** Collapse detailed category into the 4 top-level panel filter buckets. */
export function toolFilterBucketOf(toolName: string): ToolFilterBucket {
  const cat = toolCategoryOf(toolName);
  if (cat === 'read' || cat === 'search') return 'read';
  if (cat === 'run') return 'run';
  if (cat === 'edit') return 'edit';
  return 'other';
}

export function toolSummaryIdentity(block: ConversationBlockViewModel): { name: string; target: string; intent: string } {
  if (block.kind !== 'tool' && block.kind !== 'program') return { name: '', target: '', intent: '' };
  const source = record(block.source);
  const round = record(block.round);
  const args = parseArgs(round.toolArgs ?? source.input);
  const meta = record(Array.isArray(round.results) ? round.results[0] : null);
  const name = text(round.toolName) || text(source.name) || text(source.toolName);
  const readPaths = extractReadPaths(args);
  const batchTarget = extractBatchTarget(args);
  const moveTarget = text(args.source || args.from) && text(args.destination || args.to)
    ? `${text(args.source || args.from)} → ${text(args.destination || args.to)}` : '';
  const commandTarget = recordedCommandText(text(args.command))
    || recordedCommandText(text(args.code))
    || recordedCommandText(text(meta.command));
  const target = [
    args.path, args.file_path, readPaths, moveTarget, batchTarget,
    commandTarget, args.url, args.query, args.pattern, args.describe,
    args.cwd, args.root,
  ].map(text).find(Boolean) ?? '';
  const rawQueryText = text(round.query);
  const shellTool = name === 'run_command' || name === 'code_exec';
  const rawQuery = shellPromptOnly(rawQueryText)
    || (shellTool && serializedArgumentsPreview(rawQueryText))
    || (name === 'external_tool' && !rawQueryText.trim())
    ? '' : rawQueryText;
  const bareReadQuery = (name === 'read_file' && rawQuery === 'Read file')
    || (name === 'read_files' && rawQuery === 'Read files (empty)');
  const intent = text(args.description) || text(meta.description)
    || (bareReadQuery && target ? `Read ${target}` : rawQuery) || name;
  return { name, target: target.slice(0, 2000), intent: intent.slice(0, 2000) };
}
