/** Localized labels of the devices vocabulary: one literal i18n key per value, so the catalog gate sees each. */
import { t } from '../../i18n';
import { ageParts, isGeneratedName, type CapabilityReason, type DefaultKind, type FabricReachabilityState, type DeviceKind, type DeviceRow, type DeviceState, type Tier } from './model';

/** What the owner calls this kind of device when it has no meaningful name. */
export function roleLabel(kind: DeviceKind): string {
  switch (kind) {
    case 'self': return t('devicesPage.role.self');
    case 'computer': return t('devicesPage.role.computer');
    case 'server': return t('devicesPage.role.server');
    case 'browser': return t('devicesPage.role.browser');
    default: return String(kind ?? '');
  }
}

/** The row's name: an owner-chosen name when there is one, otherwise the job the device does. */
export function deviceDisplayName(row: DeviceRow): string {
  return isGeneratedName(row.name) ? roleLabel(row.kind) : row.name;
}

export function kindGroupHint(kind: DeviceKind): string {
  switch (kind) {
    case 'self': return '';
    case 'computer': return t('devicesPage.kindHint.computer');
    case 'server': return t('devicesPage.kindHint.server');
    case 'browser': return t('devicesPage.kindHint.browser');
    default: return '';
  }
}

export function capabilityReasonLabel(reason: CapabilityReason): string {
  switch (reason) {
    case 'home': return t('devicesPage.abilities.reason.home');
    case 'device': return t('devicesPage.abilities.reason.device');
    case 'unsupported': return t('devicesPage.abilities.reason.unsupported');
    default: return String(reason ?? '');
  }
}

export function kindGroupLabel(kind: DeviceKind): string {
  switch (kind) {
    case 'self': return t('devicesPage.kind.self');
    case 'computer': return t('devicesPage.kind.computer');
    case 'server': return t('devicesPage.kind.server');
    case 'browser': return t('devicesPage.kind.browser');
    default: return String(kind ?? '');
  }
}

export function kindShortLabel(kind: DeviceKind): string {
  switch (kind) {
    case 'self': return t('devicesPage.kindShort.self');
    case 'computer': return t('devicesPage.kindShort.computer');
    case 'server': return t('devicesPage.kindShort.server');
    case 'browser': return t('devicesPage.kindShort.browser');
    default: return String(kind ?? '');
  }
}

export function defaultKindLabel(kind: DefaultKind): string {
  switch (kind) {
    case 'computer': return t('devicesPage.defaultKind.computer');
    case 'server': return t('devicesPage.defaultKind.server');
    case 'browser': return t('devicesPage.defaultKind.browser');
    default: return String(kind ?? '');
  }
}

export function stateLabel(state: DeviceState): string {
  switch (state) {
    case 'online': return t('devicesPage.state.online');
    case 'offline': return t('devicesPage.state.offline');
    case 'never': return t('devicesPage.state.never');
    case 'pending': return t('devicesPage.state.pending');
    case 'conflict': return t('devicesPage.state.conflict');
    default: return String(state ?? '');
  }
}

export function routeLabel(route: string): string {
  switch (route) {
    case 'local': return t('devicesPage.route.local');
    case 'direct': return t('devicesPage.route.direct');
    case 'internal': return t('devicesPage.route.internal');
    case 'browser_relay': return t('devicesPage.route.browserRelay');
    case 'ssh': return t('devicesPage.route.ssh');
    case 'extension': return t('devicesPage.route.extension');
    case 'home_relay': return t('devicesPage.route.homeRelay');
    default: return route || t('devicesPage.route.unknown');
  }
}

export function tierLabel(tier: Tier): string {
  switch (tier) {
    case 'read': return t('devicesPage.tier.read');
    case 'write': return t('devicesPage.tier.write');
    case 'exec': return t('devicesPage.tier.exec');
    case 'gui': return t('devicesPage.tier.gui');
    case 'egress': return t('devicesPage.tier.egress');
    case 'codex_login': return t('devicesPage.tier.codexLogin');
    default: return String(tier ?? '');
  }
}

export function tierLongLabel(tier: Tier): string {
  switch (tier) {
    case 'read': return t('devicesPage.tierLong.read');
    case 'write': return t('devicesPage.tierLong.write');
    case 'exec': return t('devicesPage.tierLong.exec');
    case 'gui': return t('devicesPage.tierLong.gui');
    case 'egress': return t('devicesPage.tierLong.egress');
    case 'codex_login': return t('devicesPage.tierLong.codexLogin');
    default: return String(tier ?? '');
  }
}

export function ageLabel(thenMs: number, nowMs: number): string {
  const { unit, value } = ageParts(thenMs, nowMs);
  const n = String(value);
  switch (unit) {
    case 's': return t('devicesPage.age.seconds', { n });
    case 'm': return t('devicesPage.age.minutes', { n });
    case 'h': return t('devicesPage.age.hours', { n });
    case 'd': return t('devicesPage.age.days', { n });
    default: return `${n}${String(unit ?? '')}`;
  }
}

export function reachabilityBadgeClass(state: FabricReachabilityState): string {
  switch (state) {
    case 'reachable': return 'ui-badge ui-badge--success';
    case 'degraded':
    case 'auth_required':
    case 'stale': return 'ui-badge ui-badge--warning';
    case 'unavailable':
    case 'policy_denied': return 'ui-badge devices-fabric__badge--danger';
    default: return 'ui-badge';
  }
}

export function reachabilityLabel(state: FabricReachabilityState): string {
  switch (state) {
    case 'reachable': return t('devicesPage.fabric.reach.reachable');
    case 'auth_required': return t('devicesPage.fabric.reach.authRequired');
    case 'unavailable': return t('devicesPage.fabric.reach.unavailable');
    case 'policy_denied': return t('devicesPage.fabric.reach.policyDenied');
    case 'degraded': return t('devicesPage.fabric.reach.degraded');
    case 'stale': return t('devicesPage.fabric.reach.stale');
    default: return t('devicesPage.fabric.reach.unknown');
  }
}
