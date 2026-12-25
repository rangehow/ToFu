/**
 * Pure Turn metadata and action-capability projection. Reads canonical route, cost,
 * finish and source facts.
 * Entry: metadataFrom, actionsFor.
 * Dependencies: conversation-sync.generated, turn-finish, types. */
import {
  type TurnProjection,
  type TurnRecord,
  type TurnStatus,
  type TurnTranslation,
} from '../../../api/conversation-sync.generated';
import {
  type TurnFinishPresentation,
} from '../turn-finish';
import {
  isAgentApiRound,
  resolveTurnServingRoute,
} from '../turn-serving-route';
import {
  type ConversationBlockViewModel,
  type TurnMetadataViewModel,
  type TranslationDisplayMode,
  type TranslationActivity,
  type ConversationTurnActionViewModel,
} from './types';

/** Display text of a failure value: a durable `{reason, error, at}` verdict,
 *  a live task's error string or an error envelope's message. */
function failureText(value: unknown): string {
  if (typeof value === 'string') return value.trim();
  if (!value || typeof value !== 'object' || Array.isArray(value)) return '';
  const record = value as Readonly<Record<string, unknown>>;
  for (const key of ['error', 'message', 'reason']) {
    const text = record[key];
    if (typeof text === 'string' && text.trim()) return text.trim();
  }
  return '';
}

const LEGACY_FALLBACK_TAG_RE = /^FALLBACK(?:$|[-_])/i;

function hasLegacyFallbackRoundTag(projection: TurnProjection): boolean {
  const lastTag = projection.lastRoundUsage?.tag;
  if (typeof lastTag === 'string' && LEGACY_FALLBACK_TAG_RE.test(lastTag.trim())) {
    return true;
  }
  const rounds = projection.apiRounds;
  if (!Array.isArray(rounds)) return false;
  return rounds.some((round) => {
    if (!isAgentApiRound(round)) return false;
    const tag = (round as Readonly<Record<string, unknown>>).tag;
    return typeof tag === 'string' && LEGACY_FALLBACK_TAG_RE.test(tag.trim());
  });
}

export function metadataFrom(
  projection: TurnProjection,
  blocks: ReadonlyArray<ConversationBlockViewModel>,
  preferredTranslationMode: TranslationDisplayMode,
  activity?: TranslationActivity,
  costSignature?: string,
  requestedModelHint?: string,
): TurnMetadataViewModel {
  const servingRoute = resolveTurnServingRoute(projection);
  const actualModel = servingRoute.model
    || (servingRoute.source !== 'projection' ? servingRoute.logicalModel : '')
    || projection.model
    || '';
  const hasExplicitFallback = Boolean(
    projection.fallbackModel || projection.fallbackFrom
    || projection.fallbackReason || projection.fallbackKind,
  );
  const fallbackInTimeline = (projection.activityTimeline?.entries ?? [])
    .some((entry) => entry.status === 'switched') || Boolean(
      projection.routeSnapshot?.transitions.some(
        (transition) => transition.kind !== 'initial',
      ),
    );
  // Historical projections written before `LiveProjection` persisted
  // `model_fallback` still stamped `tag: "FALLBACK"` on the serving round.
  // Surface the recorded switch honestly (requested model from the parent
  // turn's contextSnapshot when distinct, never inventing a failure cause).
  let legacyFallback: TurnMetadataViewModel['fallback'] | undefined;
  if (!hasExplicitFallback && !fallbackInTimeline && hasLegacyFallbackRoundTag(projection)) {
    const hint = typeof requestedModelHint === 'string' ? requestedModelHint.trim() : '';
    const candidateFrom = hint
      || (projection.model && projection.model !== actualModel ? projection.model : '');
    const fromModel = candidateFrom && candidateFrom !== actualModel ? candidateFrom : '';
    if (actualModel) {
      legacyFallback = {
        model: actualModel,
        ...(fromModel ? { from: fromModel } : {}),
      };
    }
  }
  const translationAvailable = blocks.some((block) => (
    (block.kind === 'text' || block.kind === 'thinking')
      && Boolean(block.translatedMarkdown)
  ) || (
    block.kind === 'proposed-plan' && Boolean(block.translatedMarkdown)
  ));
  const translation = projection.translation as TurnTranslation | undefined;
  const completed = translation?.status === 'completed'
    || translation?.status === 'skipped';
  const pending = activity?.status === 'pending'
    || (translation?.status === 'pending' && !translationAvailable);
  /* A live failed task reports the latest attempt; otherwise the durable
   * verdict (`_translateFailed`, projected as `sendFailure`) does. */
  const activityFailed = activity?.status === 'failed';
  const failed = !translationAvailable && !completed && !pending && (
    activityFailed || Boolean(translation?.sendFailure)
      || translation?.status === 'failed');
  const failureDetail = !failed ? '' : activityFailed
    ? failureText(activity?.error) || failureText(activity?.message)
    : failureText(translation?.sendFailure) || failureText(translation?.error);
  return {
    ...(actualModel ? { model: actualModel } : {}),
    ...(projection.preset ? { preset: projection.preset } : {}),
    ...((projection.providerId || projection.provider_id)
      ? { providerId: projection.providerId || projection.provider_id } : {}),
    ...(projection.thinkingDepth != null
      ? { thinkingDepth: projection.thinkingDepth } : {}),
    ...(projection.usage ? { usage: projection.usage } : {}),
    ...(costSignature ? { costSignature } : {}),
    ...(projection.lastRoundUsage
      ? { lastRoundUsage: projection.lastRoundUsage } : {}),
    ...(projection.routeSnapshot
      ? { routeSnapshot: projection.routeSnapshot } : {}),
    ...(projection.modifiedFiles != null
      ? { modifiedFiles: projection.modifiedFiles } : {}),
    ...(projection.modifiedFileList
      ? { modifiedFileList: projection.modifiedFileList } : {}),
    ...(projection.todoState ? { todoState: projection.todoState } : {}),
    ...(projection.waitingOn ? { waitingOn: projection.waitingOn } : {}),
    ...(projection.orchestration
      ? { orchestration: projection.orchestration } : {}),
    ...(projection.origin ? { origin: projection.origin } : {}),
    ...(hasExplicitFallback ? { fallback: {
      ...(projection.fallbackModel ? { model: projection.fallbackModel } : {}),
      ...(projection.fallbackFrom ? { from: projection.fallbackFrom } : {}),
      ...(projection.fallbackReason ? { reason: projection.fallbackReason } : {}),
      ...(projection.fallbackKind ? { kind: projection.fallbackKind } : {}),
    } } : legacyFallback ? { fallback: legacyFallback } : {}),
    fallbackInTimeline,
    translation: {
      completed,
      available: translationAvailable,
      displayMode: translationAvailable ? preferredTranslationMode : 'original',
      pending,
      failed,
      ...(failureDetail ? { failureDetail } : {}),
      ...(translation?.skippedReason
        ? { skippedReason: translation.skippedReason } : {}),
      ...(translation?.model ? { model: translation.model } : {}),
      ...((activity?.error ?? translation?.error) == null
        ? {} : { error: activity?.error ?? translation?.error }),
    },
  };
}

/** True only when a turn carries explicit recorded acceptance-review state or criteria. */
export function hasRecordedTurnReview(reviewState: unknown): boolean {
  if (!reviewState || typeof reviewState !== 'object' || Array.isArray(reviewState)) {
    return false;
  }
  const rec = reviewState as Readonly<Record<string, unknown>>;
  if (Array.isArray(rec.criteria) && rec.criteria.length > 0) return true;
  if (typeof rec.status === 'string') {
    const status = rec.status.trim().toLowerCase();
    if (status && status !== 'unconfigured') return true;
  }
  if (typeof rec.requirementsRevision === 'number' && rec.requirementsRevision > 0) return true;
  if (typeof rec.decisionsRevision === 'number' && rec.decisionsRevision > 0) return true;
  return false;
}

export function actionsFor(
  actor: TurnRecord['actor'],
  laneId: string,
  commandPending: string | null,
  finish: TurnFinishPresentation | null,
  translation: TurnMetadataViewModel['translation'],
  status: TurnStatus,
  taskId: string | undefined,
  requestInspectorEnabled: boolean,
  backgroundCommandInjected: boolean,
  internalCoordinationTurn = false,
  recordedReview: boolean | unknown = false,
): ConversationTurnActionViewModel[] {
  const disabled = Boolean(commandPending);
  if (laneId !== 'main') {
    return [{ action: 'copy', disabled: false }];
  }
  if (internalCoordinationTurn) {
    if (status === 'pending' || status === 'running') return [];
    return [
      { action: 'copy', disabled: false },
      ...(requestInspectorEnabled && taskId
        ? [{ action: 'inspect' as const, operation: taskId, disabled: false }]
        : []),
      { action: 'delete', disabled },
    ];
  }
  const hasReview = typeof recordedReview === 'boolean'
    ? recordedReview
    : hasRecordedTurnReview(recordedReview);
  const review: ConversationTurnActionViewModel[] = actor === 'assistant'
    && !backgroundCommandInjected
    && hasReview
    ? [{ action: 'review', disabled: false }] : [];
  if (status === 'pending' || status === 'running') return review;
  const actions: ConversationTurnActionViewModel[] = [
    { action: 'copy', disabled: false },
    ...review,
    ...(requestInspectorEnabled && taskId
      ? [{ action: 'inspect' as const, operation: taskId, disabled: false }]
      : []),
    /* A background-command completion turn is machine-authored evidence:
     * editing would rewrite the injected payload and regenerating would
     * re-run a notice, so only copy/inspect/delete stay meaningful. */
    ...(backgroundCommandInjected ? [] : [{ action: 'edit' as const, disabled }]),
  ];
  if (actor === 'human') {
    if (!backgroundCommandInjected) {
      actions.push({ action: 'regenerate', disabled });
    }
  } else {
    const resume = finish?.resumeOptions?.[0];
    if (resume?.operation) {
      actions.push({ action: 'resume', operation: resume.operation, disabled });
    }
    actions.push(
      {
        action: 'translate',
        ...(translation.available ? {
          operation: translation.displayMode === 'translated'
            ? 'show-original' : 'show-translated',
        } : {}),
        disabled,
      },
      { action: 'export', disabled: false },
      { action: 'promote-decision', disabled },
      { action: 'branch', disabled },
    );
  }
  actions.push({ action: 'delete', disabled });
  return actions;
}
