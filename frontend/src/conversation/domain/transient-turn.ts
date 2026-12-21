/**
 * Browser-lifecycle state attached only to transient Turn overlays.
 *
 * This state is deliberately outside TurnProjection: it is presentation
 * telemetry, never a durable conversation fact and never part of model
 * context.  The intersection remains assignable to TurnRecord so the normal
 * TurnStore selector and keyed ConversationSurface can render it.
 */
import type {
  TurnModelRoute,
  TurnRecord,
} from '../../api/conversation-sync.generated';

export interface TransientTurnPresentation {
  kind: 'attempt' | 'preparation' | 'autopilot-virtual-user' | 'image-generation';
  phase: string;
  seq?: number;
  label: string;
  detail: string;
  detailKey?: string;
  detailArgs?: Readonly<Record<string, string | number>>;
  tools?: ReadonlyArray<string>;
  toolContext?: string;
  toolContextTools?: ReadonlyArray<string>;
  attempt?: number;
  statusCode?: number;
  model?: string;
  providerId?: string;
  /** Backend epoch-ms wake deadline (`supply_wait`) for live countdown display. */
  wakeAtMs?: number;
  /** Planned wait duration in ms (`supply_wait`). */
  waitMs?: number;
  dispatchMode?: 'strict_model' | 'pool_rescue';
  modelRoute?: TurnModelRoute;
  thinkingLength?: number;
  /** Backend epoch-ms start (`tStart`) of the call(s) this row reports; the
   * row derives elapsed time from it instead of minting a client stopwatch. */
  startedAt?: number;

  /** Read-only context for a durable Goal phase; never an execution verdict. */
  goalProgress?: {
    iteration: string; role: string; rootSummary: boolean;
    currentPhase?: Omit<TransientTurnPresentation, 'goalProgress'>;
    workers: ReadonlyArray<{ text: string; status: string; phase: string; waitReason: string; latestTool?: string; toolError?: string }>;
  };
}

export type TransientTurnRecord = TurnRecord & {
  transientPresentation?: TransientTurnPresentation;
};

export function transientTurnPresentation(
  turn: TurnRecord,
): TransientTurnPresentation | null {
  return (turn as TransientTurnRecord).transientPresentation ?? null;
}
