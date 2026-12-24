/** Rich slot routing and sibling labels; tool bodies and Swarm lifecycle are injected collaborators. */
import { escapeHtml } from '../../../html-safety';

import { programOwnsGateway } from '../../presentation/program-activity';
import { isBatchExecutionGateway } from '../../presentation/execution-gateway';
import { isProgramToolRound, isSwarmToolRound } from '../../presentation/tool-round-presentation';
import { isActiveToolStatus, programChildParentCallId } from '../../presentation/tool-execution-groups';
import type { ToolGroupPorts, ToolGroupRound } from './contracts';
export function renderToolSlot(round: ToolGroupRound, context: readonly ToolGroupRound[], suffix: string,
  ports: ToolGroupPorts, inspector: (round: ToolGroupRound) => string, batched = false): string {

  if (isBatchExecutionGateway(round) || programOwnsGateway(round, context)) return '';
  if (isProgramToolRound(round)) {
    return `<div data-prn="${round.roundNum}" data-prn-kind="program">${ports.renderProgram(round, batched)}</div>`;
  }
  const displayed = suffix ? { ...round, query: String(round.query || '') + suffix } : round;
  const isSwarm = isSwarmToolRound(displayed);
  /* The debug anchor joins the swarm header-right cluster; the slot no longer
   * renders the solo right-aligned row that used to sit under the panel. */
  const swarmAnchor = isSwarm ? inspector(displayed) : '';
  const isRunning = isActiveToolStatus(displayed.status)
    && String(displayed.status ?? '').toLowerCase() !== 'queued';
  const inner = (isSwarm ? ports.renderSwarm(displayed, context, swarmAnchor) : null)
    ?? ports.renderLine(displayed, isRunning);
  const swarmAttr = isSwarm ? ' data-prn-kind="swarm"' : '';
  const isInteractive = !isSwarm && (
    inner.includes('hg-card')
    || inner.includes('ptool-cmd-stdin')
    || inner.includes('ptool-pending')
    || inner.includes('sw-panel')
  );
  const interactiveAttr = isInteractive ? ' data-prn-interactive="true"' : '';
  const parentId = programChildParentCallId(displayed);
  const parentAttr = parentId ? ` class="ptool-parent-child" data-parent-tool-call-id="${escapeHtml(parentId)}"` : '';
  /* Swarm debug anchor renders inline in the swarm header-right cluster
   * (renderSwarm consumes it via ports) — never a solo right-aligned row
   * under the panel. */
  return `<div data-prn="${displayed.roundNum}"${swarmAttr}${interactiveAttr}${parentAttr}>${inner}</div>`;
}
