export interface TurnCommandConfig {
  flowDefinition?: unknown;
  flowBuiltin?: unknown;
  flowId?: unknown;
  autopilotRunId?: unknown;
  flowRunId?: unknown;
}

export interface TurnSubmissionInput {
  commandId?: unknown;
  settings?: unknown;
  config?: TurnCommandConfig | null;
  signal: AbortSignal;
  /**
   * Per-send delivery decision from the post-send dialog when a turn is
   * already running on the lane: 'steer' injects into the running reply at
   * the next tool-call boundary, while 'queue' holds the message for dispatch
   * as a fresh turn once the lane settles. Omitted when the lane was idle so
   * a server-side lane-busy race is surfaced for an explicit decision.
   */
  injectMode?: 'steer' | 'queue';
}

export interface TurnSubmissionExtra {
  commandId: string;
  settings: unknown;
  laneId: 'main';
  actor: 'planner' | 'assistant';
  kind: 'flow_node' | 'reply';
  runId: string;
  injectMode?: 'steer' | 'queue';
  requestOptions: {
    signal: AbortSignal;
    headers?: { 'Idempotency-Key': string };
  };
}

export interface TurnOperationInput {
  conversationId?: unknown;
  projectionRevision?: unknown;
  /** Turn settlement carrying the server-advertised resume options. */
  settlement?: unknown;
}

export interface TurnOperationOptions {
  commandId?: unknown;
  inputUpdate?: unknown;
  expectedInputProjectionRevision?: unknown;
  /** Exact anchor from the server's first offered checkpoint/resume option. */
  resumeAnchor?: unknown;
  /** Late ask_human answer carried by the ``answer_guidance`` operation. */
  humanResponse?: unknown;
  /** The owner's acknowledgement naming exactly the later Turns to discard. */
  discardLaterTurnIds?: readonly string[];
  discardLaterTurnsReviewRevision?: number;
}


function turnProjectionRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : {};
}

/**
 * Build the input projection for an explicit regenerate action.
 *
 * Existing Turn context remains immutable historical evidence while the user
 * only changes composer/project controls. Regenerate is the explicit boundary
 * that creates a new attempt, so its atomic inputUpdate replaces that evidence
 * with the context live at the click. The legacy `_ctx` field is removed to
 * keep `contextSnapshot` as the single wire representation.
 */
export function rebindTurnInputContext(
  inputProjection: unknown,
  currentSnapshot: unknown,
): Record<string, unknown> {
  const projection = { ...turnProjectionRecord(inputProjection) };
  delete projection._ctx;
  if (currentSnapshot && typeof currentSnapshot === 'object'
      && !Array.isArray(currentSnapshot)) {
    projection.contextSnapshot = {
      blockId: 'turn-context',
      snapshot: { ...currentSnapshot as Record<string, unknown> },
    };
  } else {
    delete projection.contextSnapshot;
  }
  return projection;
}

/**
 * Build the contextSnapshot-only inputUpdate for a resume operation
 * (continue / checkpoint_resume / answer_guidance).
 *
 * Resume never rewrites the submitted turn's content: the storage authority
 * applies this surgically onto the current parent projection, so the
 * info-rail facts (model, tools, …) reflect the configuration the resume was
 * sent with. Returns null when no live snapshot exists so the caller omits
 * inputUpdate entirely.
 */
export function resumeCtxInputUpdate(
  currentSnapshot: unknown,
): Record<string, unknown> | null {
  if (!currentSnapshot || typeof currentSnapshot !== 'object'
      || Array.isArray(currentSnapshot)) {
    return null;
  }
  return {
    contextSnapshot: {
      blockId: 'turn-context',
      snapshot: { ...currentSnapshot as Record<string, unknown> },
    },
  };
}

export function createTurnCommandId(): string {
  try {
    const id = globalThis.crypto?.randomUUID?.();
    if (id) return id;
  } catch {
    // Older embedded webviews can expose crypto without randomUUID access.
  }
  return `cmd_${Date.now().toString(36)}_${Math.random().toString(36).slice(2)}`;
}

function compactUploadedImages(value: unknown): unknown {
  const source = turnProjectionRecord(value);
  if (!Array.isArray(source.images)) return value;
  let changed = false;
  const images = source.images.map((entry: unknown) => {
    const image = turnProjectionRecord(entry);
    const url = image.url;
    // The upload response gives a durable server-relative ref. Sending its
    // original base64 AND data-URL preview again can exceed turn.create_pair's
    // 8 MiB wire bound even when the displayed message contains little text.
    if (typeof url !== 'string'
        || !/^\/api\/images\/[A-Za-z0-9][A-Za-z0-9_.-]*$/.test(url)
        || url.includes('..')) return entry;
    if (!('base64' in image) && image.preview === url) return entry;
    changed = true;
    const compact: Record<string, unknown> = { ...image, preview: url };
    delete compact.base64;
    return compact;
  });
  return changed ? { ...source, images } : value;
}

export function buildTurnSubmitRequest(
  inputTurn: unknown,
  config: unknown,
  extra?: Record<string, unknown> | null,
): Record<string, unknown> {
  const request = {
    commandId: createTurnCommandId(),
    inputTurn,
    config,
    ...(extra || {}),
  };
  request.inputTurn = compactUploadedImages(request.inputTurn);
  if ('message' in request) {
    request.message = compactUploadedImages(request.message);
  }
  return request;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

/**
 * The exact anchor the settlement advertised for this resume operation.
 * Continue/checkpoint_resume are fenced on echoing it (the front host
 * refuses a resume without the advertised anchor, and storage conflicts on
 * a stale one), so an ordinary click that carries no explicit anchor —
 * the manual Continue button, boot-time pending resume — resolves it here,
 * at the one builder every attempt operation passes through. Regenerate
 * starts over and answer_guidance names its question separately, so
 * neither derives one; a resume with no matching offer invents none and
 * lets the server fence it.
 */
function advertisedResumeAnchor(
  turn: TurnOperationInput,
  operation: string,
): Record<string, unknown> | undefined {
  if (operation !== 'continue' && operation !== 'checkpoint_resume') return undefined;
  const options = turnProjectionRecord(turn.settlement).resumeOptions;
  if (!Array.isArray(options)) return undefined;
  for (const item of options) {
    if (!isRecord(item) || item.operation !== operation) continue;
    return isRecord(item.anchor) ? { ...item.anchor } : undefined;
  }
  return undefined;
}

function nonNegativeInteger(value: unknown): number {
  const parsed = Number(value);
  return Number.isInteger(parsed) && parsed >= 0 ? parsed : 0;
}

export function buildTurnOperationRequest(
  turn: TurnOperationInput,
  operation: string,
  config?: unknown,
  options?: TurnOperationOptions | null,
): Record<string, unknown> {
  const request: Record<string, unknown> = {
    commandId: String(options?.commandId || createTurnCommandId()),
    operation,
    expectedProjectionRevision: nonNegativeInteger(turn.projectionRevision),
    config: config || {},
  };
  if (options?.inputUpdate) {
    request.inputUpdate = options.inputUpdate;
    // The CreateAttemptRequest schema types this as integer. Assigning
    // `undefined` still *presents* the key, so client validation fails with
    // `$.expectedInputProjectionRevision: expected integer` before the
    // continue/resume request can leave the browser.
    request.expectedInputProjectionRevision = nonNegativeInteger(
      options.expectedInputProjectionRevision,
    );
  }
  const resumeAnchor = isRecord(options?.resumeAnchor)
    ? options.resumeAnchor
    : advertisedResumeAnchor(turn, operation);
  if (resumeAnchor) {
    request.resumeAnchor = resumeAnchor;
  }
  if (options?.humanResponse != null) {
    request.humanResponse = String(options.humanResponse);
  }
  if (options?.discardLaterTurnIds) {
    request.discardLaterTurnIds = [...options.discardLaterTurnIds];
    const revision = options.discardLaterTurnsReviewRevision;
    if (typeof revision === 'number' && Number.isSafeInteger(revision) && revision >= 0) {
      request.config = { ...turnProjectionRecord(request.config), discardLaterTurnsReviewRevision: revision };
    }
  }
  return request;
}

/** Build the exact Turn/Attempt command envelope used by the send pipeline. */
export function buildTurnSubmissionExtra(
  input: TurnSubmissionInput,
): TurnSubmissionExtra {
  const config = input.config || {};
  const commandId = String(input.commandId || '');
  const flow = Boolean(
    config.flowDefinition || config.flowBuiltin || config.flowId,
  );
  const requestOptions: TurnSubmissionExtra['requestOptions'] = {
    signal: input.signal,
  };
  if (commandId) {
    requestOptions.headers = { 'Idempotency-Key': commandId };
  }
  return {
    commandId,
    settings: input.settings,
    laneId: 'main',
    actor: 'assistant',
    kind: flow ? 'flow_node' : 'reply',
    runId: String(config.autopilotRunId || config.flowRunId || ''),
    ...(input.injectMode ? { injectMode: input.injectMode } : {}),
    requestOptions,
  };
}
