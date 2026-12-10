/** Effect uncertainty is independent of the tool verdict and Turn completion.
 * Entry: toolEffectNotice. Reads only server-owned effect metadata and the
 * containing Turn lifecycle; no execution, replay decision or local state.
 */
import type { ToolExecutionEffect, TurnStatus } from '../../api/conversation-sync.generated';

export type ToolEffectNotice = 'reconcile' | 'idempotent' | null;

/** A `returned` effect: the handler ran and its response was captured. An
 * error status on such a round reports the operation's own outcome (a
 * command's nonzero exit, a refused write), never a tool that failed to
 * execute. Distinct from `toolEffectOutcome`, whose callers treat only
 * `not_started`/`unknown` specially. */
export function toolEffectReturned(value: unknown): boolean {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false;
  return (value as ToolExecutionEffect).state === 'returned';
}

/** Summary chrome follows host evidence, never diagnostic text or tool names. */
export function toolEffectOutcome(value: unknown, roundStatus?: string): 'not_started' | 'unknown' | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  const effect = value as ToolExecutionEffect;
  if (effect.state === 'not_started'
      && ['error', 'failed', 'rejected', 'aborted'].includes(roundStatus ?? '')) return 'not_started';
  return toolEffectNotice(effect, 'running', roundStatus) ? 'unknown' : null;
}

export function toolEffectNotice(effect: ToolExecutionEffect | undefined, turnStatus: TurnStatus, roundStatus?: string):
  ToolEffectNotice {
  if (!effect || effect.recovery === 'read_only') return null;
  const uncertain = (Boolean(effect.inspection) && roundStatus === 'error' && effect.state !== 'not_started')
    || effect.state === 'unknown'
    || (effect.state === 'entered' && turnStatus !== 'pending' && turnStatus !== 'running');
  if (!uncertain) return null;
  return effect.recovery === 'idempotent' ? 'idempotent' : 'reconcile';
}
