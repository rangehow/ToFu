/** Settled/live panel count, attention and complete grouped projection; no DOM or transport work. */
import { escapeHtml } from '../../../html-safety';
import { presentToolExecutionPanel } from '../../presentation/tool-execution-groups';
import { isBatchExecutionGateway } from '../../presentation/execution-gateway';
import { narrationByRound } from './narration';
import type { ToolGroupRound, ToolNarrationSegment, ToolGroupPorts, ToolGroupSession } from './contracts';
export function renderToolPanel(allRounds: readonly ToolGroupRound[], segments: readonly ToolNarrationSegment[] | undefined, ports: ToolGroupPorts, session: ToolGroupSession): string {
  const visibleRounds = allRounds.filter(round => !isBatchExecutionGateway(round));
  const anyActive = visibleRounds.some((r) => r.status === "searching" || r.status === "queued" || r._swarmActive);
  /* The header counts REAL tool rounds only — never the display-only
   *   inject chips (swarm-inbox / peer / steer / stall-nudge) that ride the
   *   panel for chronological context. They are not calls the model made, and
   *   counting them lied twice over: a hydrated turn reported N+chips tools,
   *   and a TRIMMED turn (toolRounds stripped for transport, only the
   *   `_stallNudges` sidecar survived) rendered its lone chip as "使用了 1 个
   *   工具" (conv msg0cop6qf64ee — 32 real rounds hidden behind the trim).
   *   Parity with the segment-timeline path (renderSegmentTimelineHTML),
   *   which already counts realRounds only. When ONLY chips remain the count
   *   header is omitted entirely — "0 tools used" is not a useful claim; the
   *   trimmed-activity affordance below the panel carries the real count. */
  const realRounds = visibleRounds.filter((r) => r && !r._inboxInject
    && !r._peerInject && !r._userSteerInject && !r._bgCommandInject && !r._stallNudge
    && !r._programSynthetic);
  const panel = presentToolExecutionPanel(realRounds, visibleRounds, anyActive, ports.text, escapeHtml, ports.icon('chevronDown', 16));
  const headerHtml = realRounds.length ? panel.html : "";
  /* Per-round narration (translated-in-place) for the SETTLED grouped panel.
   * The map is empty when callers do not supply segments. */
  const narrByRound = narrationByRound(segments);
  // Paper's grouped fallback has no chat Turn to recover an omitted tail.
  // Keep every projected round; the existing panel fold and per-slot
  // content-visibility continue to defer off-screen layout and paint.
  const lines = session.renderGroups(allRounds, narrByRound);
  return `<div class="ptool-panel${panel.active ? " ptool-panel-active" : ""}${panel.collapsed ? " collapsed" : ""}"${realRounds.length && !panel.active ? ' data-collapsible="true"' : ''} data-attention="${panel.attention}">
       ${headerHtml}
       <div class="ptool-panel-body" data-full-count="${realRounds.length}">${lines}</div>
     </div>`;
}
