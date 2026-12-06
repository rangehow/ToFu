/** Read the original request attached to a pending managed file history command. */
import type { FileChangesCommandRequest, TurnRecord } from './conversation-sync.generated';

export function fileChangesResume(turn: TurnRecord): {
  operation: 'undo' | 'redo';
  request: FileChangesCommandRequest;
} | undefined {
  const block = turn.projection.fileChanges;
  if (turn.status !== 'completed' || !block?.taskId) return;
  const state = block.state;
  if (state !== 'undoing' && state !== 'redoing') return;
  const request = block.effect?.resumeRequest;
  if (!request || typeof request !== 'object' || Array.isArray(request)
      || !('commandId' in request) || !('expectedProjectionRevision' in request)) return;
  const { commandId, expectedProjectionRevision } = request;
  if (typeof commandId !== 'string' || !commandId || commandId !== block.commandId
      || typeof expectedProjectionRevision !== 'number' || !Number.isSafeInteger(expectedProjectionRevision)
      || expectedProjectionRevision < 0 || expectedProjectionRevision !== turn.projectionRevision - 1) return;
  return {
    operation: state === 'undoing' ? 'undo' : 'redo',
    request: { commandId, expectedProjectionRevision },
  };
}
