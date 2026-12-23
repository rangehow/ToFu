/** Skills panel shared types, constants, mutable state holder, and helpers. */
import { errorMessage } from '../../api/errors';
import type { SkillContext } from '../../api/endpoint-registry/skills';
import { asRecord } from '../../core/value-guards';
import type { SkillProject } from './library';
import { featureRegistry } from '../../feature-registry';
import type { I18nKey } from '../../i18n';
import type { LifecycleScope } from '../../lifecycle';
import { showSkillsToast } from './package-install-panel';

export type SkillScope = 'catalog' | 'installed';
export type InstallScope = 'global' | 'project';

export interface SkillRequirements {
  bins?: string[];
  env?: string[];
}

export interface CatalogSkill {
  id: string;
  name: string;
  description?: string;
  tags?: string[];
  author?: string;
  category?: string;
  icon?: string;
  featured?: boolean;
  homepage?: string;
  install_note?: string;
  requires?: SkillRequirements;
  installed?: boolean;
  installed_memory_id?: string;
  installable?: boolean;
  unavailable_reason?: string;
  catalog_id?: string;
  source?: string;
  source_revision?: string;
  verified?: boolean;
  signed?: boolean;
  publisher?: string;
  downloads?: number;
  installed_source_revision?: string;
  update_available?: boolean;
  remote_rank?: number;
}

export interface InstalledSkill extends SkillContext {
  source_path?: string;
  shadowed_by?: string;
  id: string;
  name: string;
  description?: string;
  tags?: string[];
  scope?: string;
  enabled?: boolean;
  eligible?: boolean;
  ineligible_reasons?: string[];
  is_package?: boolean;
  requires_env?: string[];
  updated?: string;
  catalog_id?: string;
  source_revision?: string;
  source_registry?: string;
}

export interface SkillEnvRow {
  name: string;
  declared?: boolean;
  configured?: boolean;
  hint?: string;
}

export interface SkillFile {
  path: string;
  size: number;
  kind?: string;
}

export interface ResponseLike {
  ok: boolean;
  status?: number;
  statusText?: string;
  json(): Promise<Record<string, unknown>>;
}

export interface SkillsApi {
  catalog(): Promise<{ catalog?: CatalogSkill[] } | null>;
  catalogSearch(query: string, limit: number): Promise<{
    catalog?: CatalogSkill[];
    online?: {
      ok?: boolean;
      error?: string;
      cached?: boolean;
      verified_count?: number;
    };
  } | null>;
  list(
    scope: string,
    projectPath?: string,
  ): Promise<{ skills?: InstalledSkill[]; destinations?: { global?: string; project?: string } } | null>;
  envStatus(id: string, context?: SkillContext): Promise<{ env?: SkillEnvRow[] } | null>;
  envSet(id: string, name: string, value: string, context?: SkillContext): Promise<ResponseLike | null>;
  envDelete(id: string, name: string, context?: SkillContext): Promise<ResponseLike | null>;
  setScope(
    id: string,
    scope: InstallScope,
    context?: SkillContext,
    targetProjectPath?: string,
  ): Promise<ResponseLike | null>;
  catalogInstall(
    id: string,
    scope: InstallScope,
    sourceRevision?: string,
    overwrite?: boolean,
    projectPath?: string,
  ): Promise<ResponseLike | null>;
  uninstall(id: string, context?: SkillContext): Promise<ResponseLike | null>;
  toggle(id: string, context?: SkillContext): Promise<ResponseLike | null>;
  files(id: string, context?: SkillContext): Promise<{
    count?: number;
    root?: string;
    files?: SkillFile[];
  } | null>;
}

export type SkillsWindow = Window & {
  Api?: { skills?: SkillsApi };
  t?: (key: string, values?: Record<string, unknown>) => string;
  Icon?: (name: string, size?: number) => string;
  debugLog?: (message: string, kind?: string) => void;
  showConfirm?: (message: string, options?: { danger?: boolean }) => Promise<boolean>;
  _populateSkillsTab?: () => Promise<void>;
  _skillsSetScope?: (scope: SkillScope) => void;
  _skillsFilter?: (query: string) => void;
  _skillsSetCategory?: (category: string) => void;
  _skillsSetPage?: (page: number) => void;
  _skillsRender?: () => void;
  _skillsEnvToggleEditor?: (skillId: string, envName: string) => void;
  _skillsEnvSave?: (skillId: string, envName: string) => Promise<void>;
  _skillsEnvDelete?: (skillId: string, envName: string) => Promise<void>;
  _skillsMoveScope?: (
    skillId: string,
    scope: InstallScope,
    button?: HTMLButtonElement | null,
  ) => Promise<void>;
  _skillsCatalogInstall?: (
    skillId: string,
    button?: HTMLButtonElement | null,
    sourceRevision?: string,
  ) => Promise<void>;
  _skillsUninstall?: (skillId: string) => Promise<void>;
  _skillsToggleEnabled?: (
    skillId: string,
    button?: HTMLButtonElement | null,
  ) => Promise<void>;
  _skillsViewFiles?: (skillId: string) => Promise<void>;
  _skillsCloseFiles?: (event?: Event) => void;
  _destroySkills?: () => void;
};

export const PAGE_SIZE = 12;
export const ONLINE_SEARCH_LIMIT = 8;
export const ONLINE_SEARCH_DEBOUNCE_MS = 350;
export const CATEGORY_ORDER = [
  'Documents', 'Coding', 'Creative', 'Infrastructure',
  'Productivity', 'Research', 'Other',
] as const;

export interface SkillsPanelState {
  catalog: CatalogSkill[];
  onlineCatalog: CatalogSkill[];
  installed: InstalledSkill[];
  projects: SkillProject[];
  projectFilter: string;
  libraryWarning: string;
  installDirectories: Map<string, string>;
  scope: SkillScope;
  activeCategory: string;
  searchQuery: string;
  page: number;
  envStatus: Record<string, SkillEnvRow[]>;
  viewScope: LifecycleScope | null;
  populateGeneration: number;
  filesGeneration: number;
  dataEpoch: number;
  onlineSearchTimer: number | null;
  onlineSearchGeneration: number;
  onlineSearchPending: boolean;
  onlineSearchError: string;
  onlineSearchQuery: string;
}

export const skillsState: SkillsPanelState = {
  catalog: [],
  onlineCatalog: [],
  installed: [],
  projects: [],
  projectFilter: 'all',
  libraryWarning: '',
  installDirectories: new Map<string, string>(),
  scope: 'catalog',
  activeCategory: 'all',
  searchQuery: '',
  page: 1,
  envStatus: {},
  viewScope: null,
  populateGeneration: 0,
  filesGeneration: 0,
  dataEpoch: 0,
  onlineSearchTimer: null,
  onlineSearchGeneration: 0,
  onlineSearchPending: false,
  onlineSearchError: '',
  onlineSearchQuery: '',
};

export interface SkillsPanelCallbacks {
  populateSkillsTab: () => Promise<void>;
  render: () => void;
}

export const skillsCallbacks: SkillsPanelCallbacks = {
  populateSkillsTab: async () => {},
  render: () => {},
};

export function skillKey(item: InstalledSkill): string {
  return item.skill_ref || item.id;
}

export function selectedSkill(key: string): InstalledSkill | undefined {
  return skillsState.installed.find((item) => skillKey(item) === key)
    || skillsState.installed.find((item) => item.id === key);
}

export function skillContext(key: string): SkillContext | undefined {
  const item = selectedSkill(key);
  return item ? { project_path: item.project_path, skill_ref: item.skill_ref } : undefined;
}

export function skillId(key: string): string {
  return selectedSkill(key)?.id || key;
}

export function globals(): SkillsWindow {
  return featureRegistry as unknown as SkillsWindow;
}

export function api(): SkillsApi {
  const value = globals().Api?.skills;
  if (!value) throw new Error('Skills API is not ready');
  return value;
}

export function translate(key: I18nKey, values?: Record<string, unknown>): string {
  return globals().t?.(key, values) || key;
}

export { errorMessage };

export function toast(message: string, kind?: 'error' | 'success'): void {
  showSkillsToast(message, kind);
}

export function debug(message: string, kind?: string): void {
  globals().debugLog?.(message, kind);
}

export function icon(name: string, size: number): string {
  return globals().Icon?.(name, size) || '';
}

export async function json(response: ResponseLike | null): Promise<Record<string, unknown>> {
  if (!response) return {};
  try {
    return asRecord(await response.json()) ?? {};
  } catch {
    return {};
  }
}

export async function requireOk(response: ResponseLike | null): Promise<Record<string, unknown>> {
  const body = await json(response);
  if (!response?.ok) {
    const detail = typeof body.error === 'string'
      ? body.error
      : response?.statusText || translate('skills.noResponse');
    throw new Error(detail);
  }
  return body;
}
