/** Compose narrow tool-group owners; scoped contexts expire after each render, weak immutable title indexes expire with projections. */
import { createToolGroupContext, createStandaloneTitleIndex } from './context';
import { createToolInspectorRenderer } from './inspector';
import { renderToolSlot } from './slot';
import { renderToolGroups } from './batch';
import { renderToolPanel } from './panel';
import { isBatchExecutionGateway } from '../../presentation/execution-gateway';
import type { ToolGroupPorts, ToolGroupRound, ToolNarrationSegment, ToolGroupSession } from './contracts';
export { narrationByRound, renderNarration } from './narration';
export function createToolGroupPresentation(ports: ToolGroupPorts) {
  const inspector = createToolInspectorRenderer(ports);
  const standaloneSuffix = createStandaloneTitleIndex();
  const createSession = (allRounds: readonly ToolGroupRound[]): ToolGroupSession => {
    const visibleRounds = allRounds.filter(round => !isBatchExecutionGateway(round));
    const context = createToolGroupContext(visibleRounds);
    const slot = (round: ToolGroupRound, batched = false) =>
      renderToolSlot(round, allRounds, context.suffix(round), ports, inspector, batched);
    return {
      renderSlot: round => slot(round),
      renderGroups: (rounds, narration) => renderToolGroups(
        rounds === allRounds ? visibleRounds : rounds.filter(round => !isBatchExecutionGateway(round)),
        visibleRounds, context, slot, ports, narration,
      ),
    };
  };
  return Object.freeze({
    createSession,
    renderInspector: inspector,
    renderSlot: (round: ToolGroupRound, allRounds: readonly ToolGroupRound[]) =>
      renderToolSlot(round, allRounds, standaloneSuffix(round, allRounds), ports, inspector),
    renderPanel: (rounds: readonly ToolGroupRound[], segments?: readonly ToolNarrationSegment[]) =>
      renderToolPanel(rounds, segments, ports, createSession(rounds)),
  });
}
