/** Pure payroll & harness telemetry projection for the Tofu Office.
 * Maps real daily LLM spend (GET /api/v4/router/office/payroll) into workplace
 * salary slips, department budgets, desk wealth tiers and floating "+¥" coin
 * delta events without inventing or approximating any financial figures.
 * Pure (no DOM, no I/O). Entry points: indexPayroll, payrollIncreases, wageTier,
 * formatWageCny, formatTokenCompact, localIsoDate, shiftIsoDate. */
import type {
  RouterOfficePayroll,
  RouterOfficePayrollCompany,
  RouterOfficePayrollDepartment,
  RouterOfficePayrollStaff,
} from '../../api/router.generated';
import type { TeamKind } from './model';

export const PERSONAL_DEPT_KEY = '__personal__';

export type OfficePayroll = RouterOfficePayroll;
export type DepartmentPayroll = RouterOfficePayrollDepartment;
export type StaffPayroll = RouterOfficePayrollStaff;
export type CompanyPayroll = RouterOfficePayrollCompany;

/** Logarithmic visual tier for real daily CNY spend on a desk (0 = none, 4 = high spend). */
export type WageTier = 0 | 1 | 2 | 3 | 4;

export interface PayrollIndex {
  readonly raw: OfficePayroll;
  readonly byDepartment: ReadonlyMap<string, DepartmentPayroll>;
  readonly byCoordinator: ReadonlyMap<string, DepartmentPayroll>;
  readonly byPerson: ReadonlyMap<string, StaffPayroll>;
  readonly personal: DepartmentPayroll | null;
}

export interface WageDeltaEvent {
  readonly conversationId: string;
  readonly deltaCny: number;
}

const trimPath = (path: string) => path.replace(/[\\/]+$/, '');

export function wageTier(costCny: number): WageTier {
  if (!Number.isFinite(costCny) || costCny <= 0) return 0;
  if (costCny < 1) return 1;
  if (costCny < 10) return 2;
  if (costCny < 50) return 3;
  return 4;
}

export function formatWageCny(costCny: number, compact = false): string {
  const safe = Number.isFinite(costCny) && costCny > 0 ? costCny : 0;
  if (compact) {
    if (safe <= 0) return '';
    if (safe < 0.01) return '¥<0.01';
    if (safe < 10) return `¥${safe.toFixed(2)}`;
    if (safe < 100) return `¥${safe.toFixed(1)}`;
    return `¥${Math.round(safe)}`;
  }
  if (safe > 0 && safe < 0.01) return `¥${safe.toFixed(4)}`;
  return `¥${safe.toFixed(2)}`;
}

export function formatWageUsd(costUsd: number): string {
  const safe = Number.isFinite(costUsd) && costUsd > 0 ? costUsd : 0;
  if (safe > 0 && safe < 0.01) return `$${safe.toFixed(4)}`;
  return `$${safe.toFixed(2)}`;
}

export function formatTokenCompact(tokens: number): string {
  const safe = Number.isFinite(tokens) && tokens > 0 ? Math.round(tokens) : 0;
  if (safe >= 1_000_000) return `${(Math.round((safe / 100_000)) / 10).toFixed(1)}M`;
  if (safe >= 1_000) return `${safe >= 100_000 ? Math.round(safe / 1_000) : (Math.round(safe / 100) / 10).toFixed(1)}k`;
  return String(safe);
}

export function formatPercent(ratio: number): string {
  const safe = Number.isFinite(ratio) ? Math.max(0, Math.min(1, ratio)) : 0;
  return `${Math.round(safe * 100)}%`;
}

export function indexPayroll(payroll: OfficePayroll | null): PayrollIndex | null {
  if (!payroll) return null;
  const byDepartment = new Map<string, DepartmentPayroll>();
  const byCoordinator = new Map<string, DepartmentPayroll>();
  const byPerson = new Map<string, StaffPayroll>();
  let personal: DepartmentPayroll | null = null;
  for (const dept of payroll.departments) {
    if (dept.kind === 'personal' || dept.key === PERSONAL_DEPT_KEY) {
      personal = dept;
      byDepartment.set(PERSONAL_DEPT_KEY, dept);
    } else {
      byDepartment.set(trimPath(dept.key), dept);
    }
    if (dept.coordinatorId) byCoordinator.set(dept.coordinatorId, dept);
    for (const member of dept.staff) {
      byPerson.set(member.conversationId, member);
    }
  }
  return { raw: payroll, byDepartment, byCoordinator, byPerson, personal };
}

export function departmentForTeam(
  index: PayrollIndex | null,
  teamKey: string,
  leadId: string,
  kind: TeamKind,
): DepartmentPayroll | null {
  if (!index) return null;
  const byLead = leadId ? index.byCoordinator.get(leadId) : undefined;
  if (byLead) return byLead;
  const byPath = index.byDepartment.get(trimPath(teamKey));
  if (byPath) return byPath;
  if (kind === 'router' || kind === 'watchdog') {
    return index.raw.departments.find(dept => dept.kind === kind) ?? null;
  }
  return null;
}

/** Real positive daily wage increases between two snapshots for the same date,
 * used to spawn floating "+¥" receipt badges above active desks. */
export function payrollIncreases(
  previous: PayrollIndex | null,
  next: PayrollIndex | null,
): WageDeltaEvent[] {
  if (!previous || !next || previous.raw.date !== next.raw.date) return [];
  const deltas: WageDeltaEvent[] = [];
  for (const [conversationId, staff] of next.byPerson) {
    const before = previous.byPerson.get(conversationId)?.costCny ?? 0;
    const delta = staff.costCny - before;
    if (delta >= 0.01) {
      deltas.push({ conversationId, deltaCny: Math.round(delta * 100) / 100 });
    }
  }
  return deltas;
}

export function localIsoDate(ms: number): string {
  const date = new Date(ms);
  const y = date.getFullYear();
  const m = String(date.getMonth() + 1).padStart(2, '0');
  const d = String(date.getDate()).padStart(2, '0');
  return `${y}-${m}-${d}`;
}

export function shiftIsoDate(dateStr: string, deltaDays: number): string {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(dateStr);
  if (!match) return dateStr;
  const utc = Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3]) + deltaDays);
  const shifted = new Date(utc);
  const y = shifted.getUTCFullYear();
  const m = String(shifted.getUTCMonth() + 1).padStart(2, '0');
  const d = String(shifted.getUTCDate()).padStart(2, '0');
  return `${y}-${m}-${d}`;
}
