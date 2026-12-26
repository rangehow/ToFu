// @ts-check
/* Generated lazy retained runtime: swarm. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { t } from '../i18n/index';
import { escapeHtml } from '../html-safety';
import { projectAgentTimeline } from '../conversation/presentation/agent-message-receipts';
import { swarmOutcomeStatus, swarmFailureReason, swarmAgentFailureCard } from '../conversation/presentation/swarm-failure-presentation';
import { mergeSwarmAgent, mergeSwarmAgentCards, normalizeSwarmAgent, swarmRoundAgentIds, swarmStatusAgents, swarmFrameMatchesExecution, swarmFrameExecutionTaskId, swarmLaunchSelection, swarmLaunchFailure, swarmRoundRunId, swarmRoundExplicitRunId, swarmAgentLogId, swarmAgentPhaseLabel, swarmAgentBrief, swarmRoundIsActive, swarmRoundNeedsRecovery, swarmRoundStatusIsActive, swarmStatusFingerprint } from '../conversation/presentation/swarm-agent-presentation';
import { createSwarmReconciliationScheduler, SWARM_RECONCILIATION_POLICY } from '../conversation/application/swarm-reconciliation-scheduler';
import { toolRoundSvg } from '../conversation/presentation/tool-round-icons';
import { explicitToolRoundDisplay } from '../conversation/presentation/tool-round-presentation';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('swarm runtime dependency is unavailable: Api');
const renderMarkdown = runtimeScope.renderMarkdown;
if (typeof renderMarkdown !== 'function') throw new Error('swarm runtime dependency is unavailable: renderMarkdown');
const debugLog = runtimeScope.debugLog;
if (typeof debugLog !== 'function') throw new Error('swarm runtime dependency is unavailable: debugLog');
const showToast = runtimeScope.showToast;
if (typeof showToast !== 'function') throw new Error('swarm runtime dependency is unavailable: showToast');
const errorEnvelopeMessage = runtimeScope.errorEnvelopeMessage;
if (typeof errorEnvelopeMessage !== 'function') throw new Error('swarm runtime dependency is unavailable: errorEnvelopeMessage');
const _safeClipboardWrite = runtimeScope._safeClipboardWrite;
if (typeof _safeClipboardWrite !== 'function') throw new Error('swarm runtime dependency is unavailable: _safeClipboardWrite');
const getActiveConv = runtimeScope.getActiveConv;
if (typeof getActiveConv !== 'function') throw new Error('swarm runtime dependency is unavailable: getActiveConv');
const getConvById = runtimeScope.getConvById;
if (typeof getConvById !== 'function') throw new Error('swarm runtime dependency is unavailable: getConvById');
const conversations = runtimeScope.conversations;
if (!conversations || typeof conversations !== 'object') throw new Error('swarm runtime dependency is unavailable: conversations');
/* ===== migrated source: ui/swarm_live_projection.js ===== */
/* Ephemeral swarm progress projection for conversation-scoped push frames. */


function _swarmFrameMatchesRound(ev, round) {
  if (!round || round._swarmSnapshot?.settled || round._swarmEndTime
      || !swarmFrameMatchesExecution(ev, round)) return false;
  const swarmId = ev.swarmId || ev.swarm_id;
  const roundId = swarmRoundRunId(round);
  return !swarmId || !roundId || swarmId === roundId;
}

function _handleSwarmPhase(ev, c) {
  const convId = c.convId, taskId = c.taskId;
  const assistantProjection = c.assistantProjection;
      /* Master-level swarm lifecycle: planning → spawning → wave_start → complete */
      if (!assistantProjection.toolRounds) assistantProjection.toolRounds = [];
      /* The push adapter has already selected the owning Turn. Post-reload,
         target its most recent UNSETTLED swarm round
         (no _swarmEndTime). A live event is positive evidence that panel is
         its addressee — the persisted round lost both the live flags and
         (usually) the _swarmRoundNum hint, so without this fallback every
         push-mirrored event was silently dropped and the panel sat
         "Unconfirmed" for the swarm's whole lifetime. A conversation runs
         one swarm wave at a time and settled rounds are excluded, so a
         finished wave can't steal a new wave's events. */
      const _mostRecentUnsettled = (m) => {
        const rounds = (m && m.toolRounds) || [];
        for (let i = rounds.length - 1; i >= 0; i--) {
          if (_swarmFrameMatchesRound(ev, rounds[i]) && (rounds[i]._swarm || rounds[i].toolName === "spawn_agents") && !rounds[i]._swarmEndTime) return rounds[i];
        }
        return null;
      };
      const _findSwarmRound = () => {
        const rn = assistantProjection._swarmRoundNum;
        /* When _swarmRoundNum is known, match it exactly. When it is NOT
           known, fall back to an ACTIVE panel only — never the first
           `_swarm` round, which could be a stale/empty (ghost) spawn round
           and would steal this swarm's events. */
        const inCurrent = (assistantProjection.toolRounds || []).find(
          r => _swarmFrameMatchesRound(ev, r) && !r._swarmEndTime && r._swarm && (rn ? r.roundNum === rn : (r._swarmActive || r._asyncRunning)));
        if (inCurrent) return inCurrent;
        return _mostRecentUnsettled(assistantProjection);
      };
      if (ev.phase === "spawning" || ev.phase === "planning" || ev.phase === "spawn_more") {
        /* Upgrade the existing tool_start round into a swarm panel */
        const launch = swarmLaunchSelection(assistantProjection.toolRounds, ev);
        if (launch.kind === 'ambiguous' || launch.kind === 'ended') return;
        let sr = launch.kind === 'matched' ? launch.round : undefined;
        const agentData = (ev.agents || []).map((a, i) => ({
          id: a.agentId || a.id || `agent-${i}`,
          role: a.role || "general",
          model: a.model || "",
          objective: a.objective || "",
          context: a.context || "",
          dependsOn: a.depends_on || a.dependsOn || [],
          status: "pending",
          phase: "waiting",
          preview: "",
          tools: [],
        }));
        if (sr) {
          sr.query = "Agent Swarm";

          sr._swarm = true;
          if (ev.swarmId || ev.swarm_id) sr._swarmRunId = ev.swarmId || ev.swarm_id;
          sr._swarmActive = true;
          sr._swarmStartTime = sr._swarmStartTime || Date.now();
          /* Backend-authoritative session key (conv-scoped). The reconciler
             probes /api/v4/swarm/status with THIS — never a guessed task id,
             whose alias may not exist (false-settle root cause). */
          if (ev.swarmKey) sr._swarmKey = ev.swarmKey;
          if (ev.phase === "spawn_more" && agentData.length) {
            /* Append new agents from spawn_more — don't replace existing ones */
            if (!sr._swarmAgents) sr._swarmAgents = [];
            const existingIds = new Set(sr._swarmAgents.map(a => a.id));
            for (const ad of agentData) {
              if (!existingIds.has(ad.id)) sr._swarmAgents.push(ad);
            }
          } else if (agentData.length) {
            sr._swarmAgents = agentData.map(ad => {
              const existing = (sr._swarmAgents || []).find(a => a.id === ad.id);
              return existing ? mergeSwarmAgent(ad, existing) : ad;
            });
          }
        } else {
          sr = {
            roundNum: (assistantProjection.toolRounds.length + 1),
            query: "Agent Swarm",
            results: null,
            status: "searching",
            toolName: "spawn_agents",

            // A legacy mirror may carry only conversation routing and a run ID.
            // Leave its producer unknown until the durable launch supplies it;
            // inventing taskId=runId prevents scoped reconciliation to that row.
            taskId: swarmFrameExecutionTaskId(ev) || undefined,
            attemptId: ev.attemptId || undefined,
            _swarmRunId: ev.swarmId || ev.swarm_id || undefined,
            _swarm: true,
            _swarmActive: true,
            _swarmStartTime: Date.now(),
            _swarmKey: ev.swarmKey || undefined,
            _swarmAgents: agentData,
          };
          assistantProjection.toolRounds.push(sr);
          assistantProjection._swarmRoundNum = sr.roundNum;
        }
      } else if (ev.phase === "error") {
        /* Driver-level crash (backend swarm_phase:error). This is THE error
           transparency path: settle the panel as Failed-with-reason instead
           of letting it drift into the Unconfirmed limbo. The terminal
           swarm_phase:complete frame follows right behind (it carries the
           same error field) and must not re-promote agents to a false done. */
        const sr = _findSwarmRound();
        if (sr) {
          sr._swarmError = ev.error || ev.content || "Swarm driver error";
          sr._swarmActive = false;
          sr._asyncRunning = false;
          if (!sr._swarmEndTime) {
            sr._swarmEndTime = Date.now();
            if (sr._swarmStartTime) {
              sr._elapsed = ((sr._swarmEndTime - sr._swarmStartTime) / 1000).toFixed(1) + "s";
            }
          }
          for (const a of (sr._swarmAgents || [])) {
            if (a.status === "pending" || a.status === "running"
                || a.status === "thinking" || !a.status) {
              /* The driver died mid-flight: no result was ever reported for
                 this agent — honest 'unknown' (无结果), not a fabricated done. */
              a.status = "unknown";
              a.phase = "unknown";
            }
          }
        }
      } else if (ev.phase === 'interrupted') {
        const sr = _findSwarmRound();
        if (sr) {

          if (!Array.isArray(sr._swarmAgents) || !sr._swarmAgents.length) {
            sr._swarmAgents = _recoverSwarmAgents(sr, assistantProjection.toolRounds);
          }
          sr._swarmActive = false;
          sr._asyncRunning = false;
          for (const agent of sr._swarmAgents || []) {
            if (['pending', 'running', 'thinking'].includes(agent.status)) {
              Object.assign(agent, mergeSwarmAgent(agent, {status: 'interrupted', phase: 'interrupted'}));
            }
          }
        }
      } else if (ev.phase === "complete") {
        /* Swarm finished — every agent terminated. Drop the async-
           running badge so the panel reads as truly complete.       */
        const sr = _findSwarmRound();
        if (sr) {
          sr.status = "done";
          sr._swarmActive = false;
          sr._asyncRunning = false;
          /* A driver error rides the terminal frame too (backend emits
             swarm_phase:error first, then complete with the same field). */
          if (ev.error) sr._swarmError = ev.error;
          // Freeze the wall-clock end so _buildSwarmPanelHTML doesn't keep
          // sliding the header timer forward via Date.now() on later re-renders.
          sr._swarmEndTime = Date.now();
          const elapsed = sr._swarmStartTime ? ((sr._swarmEndTime - sr._swarmStartTime) / 1000).toFixed(1) + "s" : "";
          sr._elapsed = elapsed;
          sr._swarmStats = {
            totalTokens: ev.totalTokens || 0,
            totalCostUsd: ev.totalCost || 0,
            agentCount: ev.agentCount || 0,
            failedCount: ev.failedCount || 0,
          };
          /* Update agent data from final results */
          if (ev.agents && sr._swarmAgents) {
            for (const ea of ev.agents) {
              const agent = sr._swarmAgents.find(a => a.id === ea.agentId || a.id === ea.id);
              if (agent) {
                agent.status = ea.status === "completed" ? "done" : (ea.status || "done");
                if (ea.model) agent.model = ea.model;
                if (ea.preview || ea.summary) agent.preview = ea.preview || ea.summary;
                if (ea.elapsed) agent.elapsed = ea.elapsed;
                if (ea.tokens) agent.tokens = ea.tokens;
              }
            }
          }
          for (const a of (sr._swarmAgents || [])) {
            /* After a driver error, an unreported agent stays 'unknown' —
               promoting it to done would be a false green over crashed work. */
            if (a.status === "pending" || a.status === "running") {
              a.status = "unknown";
              if (a.status === "unknown") a.phase = "unknown";
            }
            /* Advance phase in lockstep with status — otherwise an agent
               whose per-agent events were routed elsewhere stays frozen at
               its spawn-time phase ("waiting") and renders a "waiting" pill
               next to a done checkmark (status/phase desync). */
            if (a.status === "done" &&
                (a.phase === "waiting" || a.phase === "starting" ||
                 a.phase === "pending" || a.phase === "running" ||
                 a.phase === "thinking" || a.phase === "tool_use" || !a.phase)) {
              a.phase = "done";
            }
          }
        }
      }
}

function _handleSwarmAgent(ev, c) {
  const convId = c.convId, taskId = c.taskId;
  const assistantProjection = c.assistantProjection;
      /* The push adapter selects the owning Turn before invoking this reducer. */
      let _findOwningSwarmRound = () => {
        /* Strict ownership match: the panel must contain this agent_id.
           Returning a panel that does NOT own the agent would silently
           graft the agent onto the wrong panel (B11). Scan ALL `_swarm`
           rounds, not just the first: a multi-wave turn (spawn_agents
           called again in the same assistant turn — e.g. after a continued
           generation) has several swarm panels, and checking only the first
           one failed ownership for every later-wave agent. tool_call and
           progress events have no fallback below, so they were silently
           dropped — the panel showed agent cards but never the tool
           timeline. */
        const rounds = (assistantProjection.toolRounds || []).filter(r => _swarmFrameMatchesRound(ev, r) && !r._swarmEndTime);
        const owner = rounds.find(
          r => (r._swarmActive || r._swarm || r.toolName === 'spawn_agents')
            && swarmRoundAgentIds(r).includes(ev.agentId)
            && (r._swarmAgents || []).some(a => a.id === ev.agentId),
        );
        if (owner) return owner;
        /* Post-reload hydration: `_swarmAgents` is live-only, so after a
           page reload the durable spawn round has an empty roster while its
           persisted `_swarmSnapshot` still names every agent. Rebuild the
           missing cards from THIS round's own snapshot (never another
           round's — that would be the B11 cross-panel graft) so live
           tool_call/progress events reattach to real cards instead of
           vanishing until the agent's next phase event. */
        if (ev.agentId && typeof _recoverSwarmAgents === "function") {
          for (const r of rounds) {
            if (!r || !(r._swarmActive || r._swarm || r.toolName === 'spawn_agents')) continue;
            if (!swarmRoundAgentIds(r).includes(ev.agentId)) continue;
            const recovered = _recoverSwarmAgents(r, rounds);
            const have = new Set((r._swarmAgents || []).map(a => a.id));
            const missing = recovered.filter(a => a.id && !have.has(a.id));
            if (!missing.length) continue;
            r._swarmAgents = (r._swarmAgents || []).concat(missing);
            return r;
          }
        }
        /* Genuinely new agent (e.g. its phase event raced ahead of the
           spawning event) — only the swarm_agent_phase handler creates new
           agent cards. Pick the ACTIVE panel; if none is active yet (the
           spawning event hasn't landed), fall back to the LAST `_swarm`
           round — the most recent spawn, i.e. the one this wave belongs to.
           NEVER the first `_swarm` round, which may be a stale/empty (ghost)
           spawn round left over from a prior errored spawn_agents — grafting
           onto it splits one swarm across two panels. progress / complete /
           error events return null and become no-ops, preventing accidental
           cross-panel writes. */
        /* #6: terminal/phase events for an agent whose card doesn't exist yet
           (its start/phase event raced behind this one) resolve to the ACTIVE
           panel so the handler can CREATE the card rather than drop the event.
           progress stays no-op (it only refines an existing card). NEVER the
           first `_swarm` round — that may be a stale ghost spawn; prefer the
           active panel, else the most recent spawn (this wave). */
        if (_swarm_evtype === "swarm_agent_phase"
            || _swarm_evtype === "swarm_agent_complete"
            || _swarm_evtype === "swarm_agent_error") {
          const active = rounds.find(r => r._swarm && (r._swarmActive || r._asyncRunning));
          if (active) return active;
          for (let i = rounds.length - 1; i >= 0; i--) {
            if (rounds[i]._swarm) return rounds[i];
          }
          return null;
        }
        return null;
      };
      const _swarm_evtype = ev.type;
      /* A live per-agent event is positive liveness evidence: resurrect the
         panel's active flag so the pill leaves the "Unconfirmed" limbo the
         moment the first event lands — no waiting for the 20s reconciler
         sweep. Terminal events (complete/error) don't resurrect; the
         swarm_phase:complete frame owns the settle. */
      const _findOwningSwarmRoundLive = _findOwningSwarmRound;
      _findOwningSwarmRound = () => {
        const sr = _findOwningSwarmRoundLive();
        if (sr && !sr._swarmEndTime && !sr._swarmActive
            && _swarm_evtype !== "swarm_agent_complete"
            && _swarm_evtype !== "swarm_agent_error") {
          sr._swarmActive = true;
        }
        return sr;
      };

      if (_swarm_evtype === "swarm_agent_phase") {
      /* An individual agent changed phase (starting, thinking, tool_use, done, error) */
      const sr = _findOwningSwarmRound();
      if (sr) {
        if (!sr._swarmAgents) sr._swarmAgents = [];
        let agent = sr._swarmAgents.find(a => a.id === ev.agentId);
        if (!agent && ev.agentId) {
          /* ID not found — check if there's an existing agent with the same
             objective that hasn't been matched yet (stale from spawning event).
             This happens when the spawning event uses placeholder IDs that
             differ from the actual agent IDs assigned by the scheduler. */
          if (ev.objective) {
            const objNorm = ev.objective.trim().toLowerCase();
            agent = sr._swarmAgents.find(a =>
              a.id !== ev.agentId &&
              !a._idConfirmed &&
              (a.status === "pending" || a.status === "running" || a.phase === "starting" || a.phase === "queued" || !a.phase) &&
              a.objective && (a.objective.trim().toLowerCase().startsWith(objNorm) || objNorm.startsWith(a.objective.trim().toLowerCase()))
            );
          }
          if (agent) {
            /* Re-map: update the stale placeholder ID to the real agent ID */
            agent.id = ev.agentId;
            agent._idConfirmed = true;
          } else {
            /* Genuinely new agent (e.g. from spawn_more) — add dynamically */
            agent = { id: ev.agentId, role: ev.role || "agent", model: ev.model || "", objective: ev.objective || "",
                      status: "running", phase: "starting", preview: "", tools: [], _idConfirmed: true };
            sr._swarmAgents.push(agent);
          }
        }
        if (agent) agent._idConfirmed = true;
        if (agent) {
          Object.assign(agent, mergeSwarmAgent(agent, {
            status: ev.status, phase: ev.phase, round: ev.roundNum, waitReason: ev.waitReason,
          }));
          if (ev.model) agent.model = ev.model;
          if (ev.preview || ev.summary) agent.preview = ev.preview || ev.summary;
          if (ev.objective) agent.objective = ev.objective;
          if (ev.error) agent.preview = errorEnvelopeMessage(ev.error) || (typeof ev.error === 'string' ? ev.error : '');
          if (ev.elapsed) agent.elapsed = ev.elapsed;
          if (ev.tokens) agent.tokens = ev.tokens;
          /* Stamp a frontend-side start time on first transition to a
           * running phase so the agent card can show a live ticking
           * timer (the backend only sends `elapsed` on completion). */
          if (!agent._startedAt && (agent.status === "running" || agent.status === "thinking")) {
            agent._startedAt = Date.now();
          }
        }
      }
      } else if (_swarm_evtype === "swarm_agent_progress") {
      /* Agent progress: tool usage, partial results, etc. */
      const sr = _findOwningSwarmRound();
      if (sr && sr._swarmAgents) {
        const agent = sr._swarmAgents.find(a => a.id === ev.agentId);
        if (agent) {
          Object.assign(agent, mergeSwarmAgent(agent, {
            status: ev.status || 'running', phase: ev.phase, round: ev.roundNum,
          }));
          if (ev.preview) agent.preview = ev.preview;
          if (ev.toolNames) {
            agent.phase = "tool_use";
            if (!agent.tools) agent.tools = [];
            for (const tn of ev.toolNames) {
              if (!agent.tools.includes(tn)) agent.tools.push(tn);
            }
            agent.preview = `Using ${ev.toolNames.join(", ")}`;
          }
        }
      }
      } else if (_swarm_evtype === "swarm_agent_complete") {
      /* Individual agent finished */
      const sr = _findOwningSwarmRound();
      if (sr) {
        if (!sr._swarmAgents) sr._swarmAgents = [];
        let agent = sr._swarmAgents.find(a => a.id === ev.agentId);
        /* Fallback: match by objective if ID doesn't match (ID remap) */
        if (!agent && ev.objective) {
          const objNorm = ev.objective.trim().toLowerCase();
          agent = sr._swarmAgents.find(a =>
            a.objective && (a.objective.trim().toLowerCase().startsWith(objNorm) || objNorm.startsWith(a.objective.trim().toLowerCase())) &&
            a.status !== "done" && a.status !== "failed"
          );
          if (agent) agent.id = ev.agentId;
        }
        /* #6: out-of-order SSE — `complete` arrived before any `start`/`phase`
           event created this agent's card. Don't drop the terminal result;
           create the card now so the agent shows its real outcome instead of
           vanishing until the swarm_phase:complete sweep. Keyed by agentId. */
        if (!agent && ev.agentId) {
          agent = { id: ev.agentId, role: ev.role || "agent", model: ev.model || "",
                    objective: ev.objective || "", status: "running", phase: "running",
                    preview: "", tools: [], _idConfirmed: true };
          sr._swarmAgents.push(agent);
        }
        if (agent) {
          agent.status = swarmOutcomeStatus({ ...ev, status: ev.status || 'done' });
          agent.phase = agent.status === 'failed' ? 'error' : agent.status;
          if (ev.error) {
            agent.error = swarmFailureReason(ev.error);
            agent.failure = ev.error;
          }
          if (ev.model) agent.model = ev.model;
          if (ev.preview || ev.summary) agent.preview = ev.preview || ev.summary;
          if (ev.elapsed) agent.elapsed = ev.elapsed;
          if (ev.tokens) agent.tokens = ev.tokens;
          if (typeof ev.modifiedFiles === "number") agent.modifiedFiles = ev.modifiedFiles;
          if (ev.error) agent.preview = errorEnvelopeMessage(ev.error) || (typeof ev.error === 'string' ? ev.error : '');
        }
      }
      } else if (_swarm_evtype === "swarm_agent_error") {
      const sr = _findOwningSwarmRound();
      if (sr) {
        if (!sr._swarmAgents) sr._swarmAgents = [];
        let agent = sr._swarmAgents.find(a => a.id === ev.agentId);
        /* #6: terminal error raced ahead of start/phase — create the card so
           the failure is shown, not dropped. */
        if (!agent && ev.agentId) {
          agent = { id: ev.agentId, role: ev.role || "agent", model: ev.model || "",
                    objective: ev.objective || "", status: "failed", phase: "error",
                    preview: "", tools: [], _idConfirmed: true };
          sr._swarmAgents.push(agent);
        }
        if (agent) {
          agent.status = "failed";
          agent.phase = "error";
          agent.error = swarmFailureReason(ev.error || ev.content);

          agent.failure = ev.error || ev.content;
          agent.preview = agent.error || t('swarm.phase.failed');
        }
      }
      } else if (_swarm_evtype === "swarm_agent_tool_call") {
      /* Per-tool-call timeline entry from a sub-agent.
       * callStatus: 'running' (start) | 'done' | 'failed'
       * Keyed by callId so the start event creates the row and the
       * finish event updates the same row in place. */
      const sr = _findOwningSwarmRound();
      if (sr && sr._swarmAgents && ev.callId) {
        const agent = sr._swarmAgents.find(a => a.id === ev.agentId);
        if (agent) {
          const previous = (agent._toolCalls || []).find(call => call.callId === ev.callId);
          Object.assign(agent, mergeSwarmAgent(agent, {
            status: ev.status || "running", phase: "tool_use", model: ev.model, round: ev.roundNum,
            _toolCalls: [{
              callId: ev.callId, toolName: ev.toolName || previous?.toolName || "?",
              argsBrief: ev.argsBrief, status: ev.callStatus || "running",
              startedAt: previous?.startedAt || Date.now(), elapsed: ev.callElapsed,
              preview: ev.preview, error: ev.error,
              previewTruncated: ev.previewTruncated, previewFullChars: ev.previewFullChars,
              errorTruncated: ev.errorTruncated, errorFullChars: ev.errorFullChars,
            }],
          }));
        }
      }
      }  /* end inner _swarm_evtype dispatch */

}
/* ===== migrated source: ui/streaming_swarm_panel.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   ui/streaming_swarm_panel.js — swarm panel presentation helpers

   Swarm "Parallel Execution" panel rendering + the stuck-panel reconciler.
   This is a self-contained LEAF cluster: it produces panel HTML and runs a
   demand-scoped self-healing reconciler. Its public builders are consumed by
   ui/tool_rounds.js and the typed ConversationSurface adapter.

   Contents:
     _SW_SVG, _SW_FILE_WRITE_TOOLS,
     _swAgentModifiedCount, _SW_STATUS_SVG, _SW_STALE_MS, _swStatusIcon,
     _swElapsedText, _swTokenText,
     _swarmResultsByAgent, _recoverSwarmAgents, _buildSwarmPanelHTML,
     _swarmRoundTaskId, _settleStuckSwarmRound,
     _reconcileStuckSwarmPanelsOnce, _tickSwarmTimers (+ typed scheduler).

   Concatenated through the runtime manifest; symbols share runtime scope.
   ═══════════════════════════════════════════════════════════════════ */

/* Inline SVG icon set for the swarm panel — no emoji (CLAUDE.md §3.4).
   `currentColor` lets each icon inherit the surrounding text/status color. */
const _SW_SVG = {
  /* hub-and-spoke: one parent forking into parallel agents */
  hub: '<svg viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="5" r="2.1"/><circle cx="5" cy="19" r="2.1"/><circle cx="19" cy="19" r="2.1"/><path d="M12 7.1v3.4M12 10.5L6 16.9M12 10.5l6 6.4"/></svg>',
  /* speech bubble — a message delivered into an agent's input */
  message: '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/></svg>',
  /* pencil — marks an agent that modified files on disk */
  pencil: '<svg viewBox="0 0 24 24" width="11" height="11" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 20h9"/><path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z"/></svg>',
  chevron: '<svg viewBox="0 0 16 16" width="12" height="12" fill="none" aria-hidden="true"><path d="m4.5 6 3.5 3.5L11.5 6" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>',
};
/* Tool names that mutate files on disk — mirrors packages/tofu-orchestration/src
   _FILE_WRITE_TOOLS. Used to flag sub-agents that edited the workspace. */
const _SW_FILE_WRITE_TOOLS = new Set([
  "write_file", "edit_file", "apply_diff", "apply_diffs", "insert_content", "insert_contents",
]);

/* How many file-mutating actions did this sub-agent take?
   Prefers the backend-supplied `modifiedFiles` count (survives reload);
   falls back to counting write-tool calls in the live `_toolCalls` timeline
   or the aggregate `tools` name list. Returns 0 when the agent touched no
   files (the common case — most agents only read). */
function _swAgentModifiedCount(a) {
  if (!a) return 0;
  if (typeof a.modifiedFiles === "number") return a.modifiedFiles;
  if (Array.isArray(a._toolCalls)) {
    const n = a._toolCalls.filter(c => _SW_FILE_WRITE_TOOLS.has(c.toolName)).length;
    if (n > 0) return n;
  }
  if (Array.isArray(a.tools)) {
    return a.tools.filter(t => _SW_FILE_WRITE_TOOLS.has(t)).length;
  }
  return 0;
}
const _SW_STATUS_SVG = {
  done: '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>',
  failed: '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>',
  running: '<svg viewBox="0 0 24 24" width="9" height="9" fill="currentColor"><circle cx="12" cy="12" r="7"/></svg>',
  pending: '<svg viewBox="0 0 24 24" width="9" height="9" fill="none" stroke="currentColor" stroke-width="2.5"><circle cx="12" cy="12" r="7"/></svg>',
  stale: '<svg viewBox="0 0 24 24" width="11" height="11" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><polyline points="12 7 12 12 15.5 14"/></svg>',
};
/* Offline fallback for an unsettled panel that lost its terminal push. */
const _SW_STALE_MS = 30 * 60 * 1000;
/* Fresh backend truth suppresses the age guess across several slow checks. */
const _SW_ACTIVE_CONFIRM_TTL_MS = 90 * 1000;
function _swStatusIcon(status) {
  if (status === 'done' || status === 'completed') return _SW_STATUS_SVG.done;
  if (status === 'failed' || status === 'error') return _SW_STATUS_SVG.failed;
  if (status === 'running' || status === 'thinking') return _SW_STATUS_SVG.running;
  return _SW_STATUS_SVG.pending;
}
/* One clock format for the run header, live agent rows and the 1Hz ticker. */
function _swElapsedText(seconds) {
  const sec = Math.max(0, seconds);
  return sec >= 60 ? `${Math.floor(sec / 60)}m${sec % 60}s` : `${sec}s`;
}
function _swTokenText(tokens) {
  return tokens >= 1000000 ? (tokens / 1000000).toFixed(1) + "m"
    : tokens > 1000 ? (tokens / 1000).toFixed(1) + "k" : String(tokens);
}

/* After a page reload the live-only `_swarmAgents` array is gone (it is
   synthesized from swarm_* SSE events and never persisted). Rebuild agent
   stubs from the persisted `spawn_agents` handle JSON stored in
   `round.toolContent` so the completed panel's body isn't empty when the
   user expands it. Returns [] when no handle is recoverable. */
/* Persisted swarm results are bare (legacy), a full tool-result/v2 envelope,
   or the sparse {summary, items} model projection — _model_projection in
   packages/tofu-core-rs/src/tools_catalog intentionally drops contractVersion from that
   projection, so the marker alone cannot gate unwrapping (conv mtgvz7gyrf3pg2:
   the spawn handle WAS persisted, but marker-gated recovery found no agents
   and the reloaded panel rendered 子智能体明细未被持久化). */
function _swarmUnwrapResultPayload(parsed) {
  if (!parsed || typeof parsed !== "object") return parsed;
  /* A bare payload carries its own fields at the top level — never unwrap it. */
  const barePayload = parsed.agent_id
    || ["agents", "spawned", "completed", "results"].some(key => Array.isArray(parsed[key]));
  const items = !barePayload && Array.isArray(parsed.items)
    && (parsed.contractVersion === "tofu.tool-result/v2"
        || (parsed.contractVersion === undefined
            && typeof parsed.summary === "string"))
    ? parsed.items : null;
  if (!items) return parsed;
  const payload = items.find(item => item && typeof item === "object" && (
    item.agent_id || ["agents", "spawned", "completed", "results"].some(
      key => Array.isArray(item[key])
    )
  ));
  return payload || items.find(item => item && typeof item === "object") || parsed;
}

function _recoverSwarmAgents(round, _allRounds) {
  /* Durable snapshot (root-cause fix) — preferred source after reload.
     The backend writes `round._swarmSnapshot` onto the spawn round when the
     swarm settles (and incrementally per agent), carrying each agent's REAL
     status/preview/tokens/elapsed/modifiedFiles. Unlike the handle + sibling
     recovery below, it works even when `await_agents` was NEVER called (the
     fire-and-forget case) — so those agents render with their true outcome,
     not `unknown` stubs. See packages/tofu-orchestration/src. */
  const snap = round && round._swarmSnapshot;
  if (snap && Array.isArray(snap.agents) && (snap.settled || snap.agents.length > 0)) {
    return snap.agents.map((a) => {
      const status = a.status || "unknown";
      /* Restore the tool timeline the backend persisted (see
         master._snapshot_tool_timeline). Without this the reloaded card
         showed no tools/timeline even though the agent used them live. */
      const tools = Array.isArray(a.tools) ? a.tools : [];
      /* The dock sends normalized snapshot agents back through this adapter;
         their wire aliases have already become `_toolCalls`/`_toolCallsOmitted`. */
      const toolCalls = Array.isArray(a.toolCalls) ? a.toolCalls
        : (Array.isArray(a._toolCalls) ? a._toolCalls : []);
      const toolCallsOmitted = typeof a.toolCallsOmitted === "number"
        ? a.toolCallsOmitted : a._toolCallsOmitted;
      /* Restore the live stopwatch's anchor (backend `startedAt`, epoch ms
         — see master._build_agent_snapshot). The per-agent timer renders only
         while the agent is running AND has a `_startedAt`; that field used to
         be minted client-side from Date.now() and was never persisted, so a
         reload rebuilt stubs WITHOUT it and the timer node disappeared for an
         agent that was still working. The `else if (a.elapsed)` fallback
         cannot cover that case: `elapsed` only exists once the agent has
         finished. Range-checked so a wrong-magnitude value (epoch seconds, or
         a double-converted ms) is dropped rather than rendered as a ~50-year
         / year-58000 elapsed — both fail silently, which is worse than the
         missing timer this restores. */
      let startedAt = 0;
      const rawStart = Number(a.startedAt);
      /* The server mints startedAt from ITS clock; a client running behind
         (VM drift, sleep/resume) would see it as "in the future" and the old
         `<= Date.now()` check dropped the anchor — the running agent's timer
         disappeared. Within a bounded skew window, clamp to local now so the
         timer starts at ~0s and counts; only true wrong-magnitude values
         (epoch seconds, double-converted ms) are still dropped. */
      const SWARM_START_SKEW_MS = 5 * 60 * 1000;
      if (Number.isFinite(rawStart) && rawStart > 1e12 &&
          rawStart <= Date.now() + SWARM_START_SKEW_MS) {
        startedAt = Math.min(rawStart, Date.now());
      } else if (a.startedAt != null && a.startedAt !== "") {
        console.warn("[Swarm] implausible startedAt for agent", a.id,
          "=", a.startedAt, "— timer anchor dropped");
      }
      return {
        id: a.id || "",
        executionTaskId: a.executionTaskId,
        conversationId: a.conversationId,
        role: a.role || "agent",
        model: a.model || "",
        objective: a.objective || "",
        status,
        phase: status,
        waitReason: a.waitReason,
        dependsOn: a.dependsOn,
        preview: a.preview || "",
        elapsed: (a.elapsed === 0 || a.elapsed) ? a.elapsed : "",
        tokens: (a.tokens === 0 || a.tokens) ? a.tokens : "",
        /* Model rounds run so far; the background-agent row shows the count. */
        round: a.round,
        modifiedFiles: typeof a.modifiedFiles === "number" ? a.modifiedFiles : 0,
        error: swarmFailureReason(a.error),
        failure: a.failure || a.error,

        messageReceipts: a.messageReceipts,
        messageReceiptsVersion: a.messageReceiptsVersion,
        tools,
        _toolCalls: toolCalls,
        _toolCallsOmitted: (typeof toolCallsOmitted === "number" && toolCallsOmitted > 0)
          ? toolCallsOmitted : 0,
        _startedAt: startedAt || undefined,
        /* Stall evidence persisted by the backend (master._build_agent_snapshot)
           — without carrying it here a reloaded stalled card loses its
           「静默 Ns」 label and falls back to the bare phase text. */
        stallSilentSeconds: (a.stallSilentSeconds === 0 || a.stallSilentSeconds)
          ? a.stallSilentSeconds : undefined,
        stallNote: a.stallNote || "",
      };
    });
  }

  /* Model receipts omit repeated objectives. Full native launch receipts ride
     frontend metadata; old persisted rounds keep their toolContent fallback. */
  const launchMeta = Array.isArray(round?.results)
    ? round.results.find((item) => item?.swarmLaunchReceipt?.status === "async_launched") : null;
  let handle = launchMeta?.swarmLaunchReceipt;
  if (!handle) {
    const tc = round && round.toolContent;
    if (!tc || typeof tc !== "string") return [];
    try {
      handle = _swarmUnwrapResultPayload(JSON.parse(tc));
    } catch (e) {
      return [];  /* tool result wasn't the JSON handle — nothing to recover */
    }
  }
  const list = (handle && Array.isArray(handle.agents)) ? handle.agents
    : (handle && Array.isArray(handle.spawned)) ? handle.spawned : [];
  /* Handle-only fallback when a brand-new launch receipt has not yet been
     hydrated with a server-side `_swarmSnapshot`. Authoritative settled and
     running rosters arrive directly on `round._swarmSnapshot` from Rust. */
  return list.map((a) => {
    const id = a.id || a.agent_id || a.agentId || "";
    const status = "unknown";
    return {
      id,
      role: a.role || "agent",
      ...normalizeSwarmAgent(a),
      model: a.model || "",
      objective: a.objective || "",
      status,
      phase: status,
      preview: "",
      elapsed: "",
      tokens: "",
      error: "",
      tools: [],
    };
  });
}

/* Build the live swarm panel HTML (used during streaming) */
/* The action-registry DSL cannot express a method call chained into a
   property + another method (`this.closest(sel).classList.toggle(cls)`):
   the receiver `…closest(sel).classList` never resolves, so the click is
   refused with a console error and the panel never toggles. Route the
   swarm panel's collapse/expand through this named action instead. */
function _swarmToggleClass(el, selector, cls) {
  const target = el && typeof el.closest === "function" ? el.closest(selector) : null;
  if (target) {
    /* The debug anchor lives inside the swarm header; a click on it must open
     * the inspector, not collapse the panel. */
    if (cls === 'sw-collapsed'
        && typeof event !== 'undefined' && event && event.target
        && typeof event.target.closest === 'function'
        && event.target.closest('.ri-tool-anchor')) return;
    const open = target.classList.toggle(cls);
    if (cls === 'sw-a-open') target.setAttribute('data-sw-reader-open', String(open));
  }
}

/* Agent-ID chip copy — the inline form needed a parenthesised compound and
   setTimeout, both refused by the action DSL, so the chip silently did
   nothing. Named action keeps stopPropagation + clipboard + feedback. */
async function _swarmCopyAgentId(el, evt) {
  if (evt && typeof evt.stopPropagation === 'function') evt.stopPropagation();
  const token = el?.dataset?.grep;
  if (!el || !token) return;
  try {
    await navigator.clipboard.writeText(token);
    el.classList.add('sw-a-id-copied');
    el.title = t('timerBlock.idCopied');
  } catch {
    el.classList.remove('sw-a-id-copied');
    el.title = t('convLifecycle.copyFailed');
  }
}
function _buildSwarmPanelHTML(round, allRounds, inspectorAnchorHtml) {
  /* Live path: `_swarmAgents` is populated from swarm_* SSE events.
     Reload path: that field is gone, so recover agents from the persisted
     handle JSON + sibling result rounds — otherwise the completed panel
     renders an empty body. */
  const agents = mergeSwarmAgentCards(round, _recoverSwarmAgents(round, allRounds));
  /* Rendering is a pure read. Derive reload/settlement presentation on a
     local value rather than stamping the TurnStore projection object. */
  const launchFailure = swarmLaunchFailure(round);
  round = { ...round, _swarmAgents: agents, ...(launchFailure ? {
    _swarmError: launchFailure, _swarmActive: false, _asyncRunning: false,
    _swarmEndTime: round._swarmEndTime || round._swarmStartTime || Date.now(),
  } : {}) };
  /* #9: a durable snapshot marked settled:true is the authoritative "this
     swarm is over" signal. Stamp the round as settled on reload so the
     staleness guard and the 1Hz ticker can NEVER mis-fire on it (a round
     saved mid-flight with _swarmActive:true but a settled snapshot must read
     as Complete, not tick "Running" toward Stale). Idempotent. */
  if (round._swarmSnapshot && round._swarmSnapshot.settled
      && (round._swarmActive || round._asyncRunning || swarmRoundStatusIsActive(round.status)
          || !round._swarmEndTime)) {
    round._swarmActive = false;
    round._asyncRunning = false;
    if (swarmRoundStatusIsActive(round.status)) round.status = "done";
    if (!round._swarmEndTime) {
      round._swarmEndTime = round._swarmStartTime || Date.now();
    }
  }
  /* Wall-clock age is an offline fallback, never settlement authority. A fresh
     backend `active:true` confirmation suppresses it, so a legitimate long
     swarm cannot be mislabeled Stale; an unreachable zombie still converges. */
  const _swStartedAt = round._swarmStartTime || 0;
  const _backendConfirmedActive = !!round._swActiveConfirmedAt
    && (Date.now() - round._swActiveConfirmedAt) < _SW_ACTIVE_CONFIRM_TTL_MS;
  const isStale = !round._swarmEndTime
    && (round._swarmActive || round._asyncRunning)
    && _swStartedAt > 0
    && (Date.now() - _swStartedAt) > _SW_STALE_MS
    && !_backendConfirmedActive;
  const isActive = !isStale && swarmRoundIsActive(round, agents);
  const total = agents.length;
  const running = agents.filter(a => a.status === "running" || a.status === "thinking").length;
  const done = agents.filter(a => a.status === "done" || a.status === "completed").length;
  const failed = agents.filter(a => a.status === "failed" || a.status === "error").length;
  const aborted = agents.filter(a => ["aborted", "cancelled", "canceled"].includes(a.status)).length;

  const interrupted = agents.filter(a => a.status === 'interrupted').length;
  const stalled = agents.filter(a => a.status === "stalled").length;
  const pending = agents.filter(a => ['pending', 'queued', 'waiting'].includes(a.status)).length;
  const unknown = total - done - failed - aborted - interrupted - stalled - running - pending;
  const finished = done + failed + aborted;

  /* ── Elapsed timer ── */
  let elapsed = "";
  if (round._swarmStartTime && !isStale) {
    elapsed = _swElapsedText(Math.floor(((round._swarmEndTime || Date.now()) - round._swarmStartTime) / 1000));
  }
  /* When the panel is still active, expose the start timestamp so a
   * 1Hz ticker can update the elapsed text in place without going
   * through the fingerprint gate (which only fires on real state
   * changes — see _syncToolRoundsDOM). */
  const tickerAttr = (isActive && round._swarmStartTime)
    ? ` data-sw-start="${round._swarmStartTime}"` : "";
  const hasLiveAgentTimer = agents.some((agent) => agent
    && (agent.status === "running" || agent.status === "thinking")
    && agent._startedAt);
  if (tickerAttr || hasLiveAgentTimer) _swEnsureTicker();
  /* Rendering is the demand boundary: conversations outside the active
     surface incur no reconciliation clock. Live/reloaded unresolved panels
     keep a visibility-aware check armed until backend truth settles them. */
  if (isActive || round._swarmActive || round._asyncRunning) {
    _swDemandReconciliation(_SW_RECONCILE_INTERVAL_MS);
  }

  /* ── Header counts: the run's only quantitative summary (zero buckets
     omitted). The verdict chip and completion bar carry the rest, so no
     other line restates progress, totals or elapsed time. ── */
  let headerSubtitle = "";
  if (total > 0) {
    const parts = [];
    if (isActive && running > 0) parts.push(`<span class="sw-cnt-running">${escapeHtml(t('bgActivity.summaryRunning', { count: running }))}</span>`);
    if (done > 0) parts.push(`<span class="sw-cnt-done">${escapeHtml(t('swarm.summary.done', { count: done }))}</span>`);
    if (failed > 0) parts.push(`<span class="sw-cnt-failed">${escapeHtml(t('swarm.summary.failed', { count: failed }))}</span>`);
    if (aborted > 0) parts.push(escapeHtml(t('swarm.summary.aborted', { count: aborted })));

    if (interrupted > 0) parts.push(escapeHtml(t('swarm.summary.interrupted', { count: interrupted })));
    if (stalled > 0) parts.push(escapeHtml(t('swarm.summary.stalled', { count: stalled })));
    if (pending > 0 && isActive) parts.push(escapeHtml(t('bgActivity.summaryWaiting', { count: pending })));
    if (unknown > 0) parts.push(escapeHtml(t('swarm.summary.unknown', { count: unknown })));
    headerSubtitle = `<span class="sw-header-subtitle">${parts.join(" · ")}</span>`;
  }

  /* ── Verdict: ONE chip for the whole run, as [tone, label, tooltip]. The
     tone also tints the header glyph (data-sw-tone). Async outranks Complete
     while background agents remain unresolved. ── */
  const stillRunningAsync = !isStale && !!round._asyncRunning && (running > 0 || pending > 0);
  let verdict;
  if (launchFailure) {
    verdict = ["error", t('swarm.launchFailed')];
  } else if (failed > 0 && running === 0 && pending === 0 && finished === total) {
    verdict = ["error", t(done === 0 ? 'swarm.phase.failed' : 'swarm.failure.mixed')];
  } else if (interrupted > 0 && running === 0 && pending === 0) {
    verdict = ["stale", t('swarm.phase.interrupted'), t('swarm.restart.continueHint')];
  } else if (isStale) {
    verdict = ["stale", t('swarm.status.stale'), t('swarm.status.staleHint')];
  } else if (total === 0 && isActive) {
    verdict = ["planning", t('swarm.status.planning')];
  } else if (isActive && running === 0 && pending > 0 && unknown === 0) {
    verdict = ["queued", t('swarm.phase.queued')];
  } else if (isActive && running === 0 && unknown > 0) {
    verdict = ["stale", t('swarm.status.unconfirmed')];
  } else if (isActive) {
    verdict = ["running", t('swarm.phase.running')];
  } else if (stillRunningAsync) {
    verdict = ["async", t('swarm.status.background', { count: running + pending }), t('swarm.status.backgroundHint')];
  } else if (round._swarmError) {
    /* Explicit driver failure outranks inferred agent counts. */
    verdict = ["error", t('swarm.phase.failed'), round._swarmError];
  } else if (aborted > 0) {
    verdict = ["error", t(aborted === total ? 'swarm.phase.aborted' : 'swarm.status.partlyCancelled')];
  } else if (stalled > 0) {
    verdict = ["stale", t('swarm.phase.stalled')];
  } else if (failed > 0) {
    verdict = ["error", t(done === 0 ? 'swarm.phase.failed' : 'swarm.failure.mixed')];
  } else if (finished < total || (total === 0 && !round._swarmSnapshot?.settled)) {
    /* No terminal agent or settled snapshot is never Complete. Deliberately
       ignore `_swarmEndTime`: reconciliation freezes it even when truth for
       every agent remains unknown. */
    _swScheduleUnconfirmedProbe(round);
    verdict = ["stale", t('swarm.status.unconfirmed'), t('swarm.status.unconfirmedHint')];
  } else {
    verdict = ["done", t('swarm.phase.complete')];
  }
  const [tone, verdictLabel, verdictHint] = verdict;
  const verdictGlyph = (tone === "running" || tone === "planning") ? '<span class="sw-spinner"></span>'
    : tone === "async" ? '<span class="sw-async-dot"></span>'
    : tone === "done" ? _SW_STATUS_SVG.done
    : tone === "error" ? _SW_STATUS_SVG.failed
    : tone === "queued" ? _SW_STATUS_SVG.pending
    : _SW_STATUS_SVG.stale;
  const statusPill = `<span class="sw-status-pill sw-pill-${tone}"`
    + (verdictHint ? ` title="${escapeHtml(verdictHint)}"` : "")
    + `>${verdictGlyph} ${escapeHtml(verdictLabel)}</span>`;

  /* ── Completion bar (only when agents exist) ── */
  let progressBar = "";
  if (total > 0) {
    /* Completion matches the label, not admission: running and unresolved
       agents contribute no fill. Do not round unfinished rosters to 100%.
       The success color occupies its fraction of the finished portion.
       The header counts are the visible summary; the bar names its exact
       fraction to assistive technology instead of repeating it in text. */
    const hasErrors = failed + aborted > 0;
    const fillClass = hasErrors ? " has-errors" : "";
    const fillStyle = `width:${(finished / total) * 100}%;` +
      (hasErrors ? `--ok-pct:${(done / finished) * 100}%;` : "");
    const progressLabel = escapeHtml(t('swarm.summary.finished', { finished, total }));
    progressBar = `<div class="sw-progress" role="progressbar" aria-valuemin="0"` +
      ` aria-valuemax="${total}" aria-valuenow="${finished}" aria-label="${progressLabel}">` +
      `<div class="sw-progress-track">` +
        `<div class="sw-progress-fill${fillClass}" style="${fillStyle}"></div>` +
      `</div>` +
    `</div>`;
  }

  /* ── Agent cards (collapsible) ── */
  let agentCards = "";
  if (agents.length > 0) {
    agentCards = agents.map((a, i) => {
      const sIcon = _swStatusIcon(a.status);
      const taskNum = `#${i + 1}`;
      const objective = escapeHtml(a.objective || "");
      /* FULL answer — the panel is a debugging surface, so the sub-agent's
         result is never clipped. The durable snapshot carries the complete
         text and CSS owns the visual bounding (scroll), not a JS slice. */
      const preview = a.preview || a.error || "";
      /* Backend log token — matches `[Agent:%s]` in packages/tofu-orchestration/src
         (self.agent_id = f'agent-{role}-{spec.id}') so a user copying
         the chip can grep server logs directly. */
      const role = (a.role || "general");
      const canonicalId = (a.id || "");
      const grepToken = swarmAgentLogId(a);
      const roleLabel = escapeHtml(role);
      const idChip = canonicalId
        ? `<button type="button" class="sw-a-id" title="${escapeHtml(t('swarm.copyAgentId'))}" data-grep="${escapeHtml(grepToken)}" data-tofu-action="_swarmCopyAgentId(this,event)">${escapeHtml(grepToken)}</button>`
        : "";
      /* Concrete model this agent runs on (spec override → role tier →
         parent default), resolved server-side and sent on spawn / start /
         complete events. */
      const modelChip = a.model
        ? `<span class="sw-a-model" title="${escapeHtml(a.model)}">${escapeHtml(a.model)}</span>`
        : "";

      /* ── Status class ── */
      let sClass;
      if (a.status === "done" || a.status === "completed") sClass = "sw-a-done";
      else if (a.status === "failed" || a.status === "error") sClass = "sw-a-failed";
      else if (['aborted', 'cancelled', 'canceled'].includes(a.status)) sClass = 'sw-a-failed';
      else if (a.status === "stalled") sClass = "sw-a-stalled";
      else if (a.status === "running" || a.status === "thinking") sClass = "sw-a-running";
      else sClass = "sw-a-pending";

      /* ── Phase pill: one word per state, whichever event vocabulary
         delivered it (policy in swarm-agent-presentation.ts). ── */
      const phaseLabel = swarmAgentPhaseLabel(a, (key, _fallback, args) => t(key, args));

      /* ── Agent elapsed ── */
      let agentTimer = "";
      const aRunning = a.status === "running" || a.status === "thinking";
      if (aRunning && a._startedAt) {
        // Live-ticking timer driven by the 1Hz updater (data-sw-start).
        const txt = _swElapsedText(Math.floor((Date.now() - a._startedAt) / 1000));
        agentTimer = `<span class="sw-a-timer" data-sw-start="${a._startedAt}">${txt}</span>`;
      } else if (Number(a.elapsed) > 0) {
        agentTimer = `<span class="sw-a-timer">${_swElapsedText(Math.round(Number(a.elapsed)))}</span>`;
      }

      /* ── Agent body, in reading order: brief → work → result ── */
      let bodyContent = "";

      /* The brief stays one quiet line (its opening sentence) until the
         reader opens it; the full instructions are never clipped. */
      if (objective) {
        const brief = escapeHtml(swarmAgentBrief(a.objective));
        bodyContent += `<details class="sw-a-task"><summary>` +
          `<span class="sw-a-task-label">${escapeHtml(t('swarm.taskInstructions'))}</span>` +
          `<span class="sw-a-task-brief">${brief}</span></summary>` +
          `<div class="sw-a-objective">${objective}</div></details>`;
      }

      /* Prerequisites use the same #N ordinals as the agent rows. */
      if (a.dependsOn && a.dependsOn.length > 0) {
        const depHTML = a.dependsOn.map(depId => {
          const depIndex = agents.findIndex(x => x.id === depId);
          const depAgent = agents[depIndex];
          const depLabel = depAgent ? `#${depIndex + 1}` : depId;
          const depDone = depAgent && (depAgent.status === "done" || depAgent.status === "completed");
          return `<span class="sw-dep-tag${depDone ? ' sw-dep-done' : ''}">${depDone ? _SW_STATUS_SVG.done + ' ' : ''}${escapeHtml(depLabel)}</span>`;
        }).join("");
        bodyContent += `<div class="sw-a-deps"><span class="sw-a-deps-label">${escapeHtml(t('swarm.dependsOn'))}</span>${depHTML}</div>`;
      }

      /* Per-call timeline in the parent tool panel's glyph language: one
         tool glyph per row, tinted by the call's state. Earlier calls fold
         above the latest one, so the body reads chronologically. */
      const projectedCalls = projectAgentTimeline(a, t);
      const timelineCalls = projectedCalls.filter(call => call.entryKind !== 'message_receipt');
      const messageCalls = projectedCalls.filter(call => call.entryKind === 'message_receipt');
      const omittedToolCalls = Number(a._toolCallsOmitted || 0);

      /* Tool names alone are evidence only when no per-call record exists. */
      if (timelineCalls.length === 0 && omittedToolCalls === 0 && a.tools && a.tools.length > 0) {
        const toolHTML = a.tools.slice(-6).map(name => {
          const td = explicitToolRoundDisplay(name);
          const label = td ? (td.label || name) : name;
          return `<span class="sw-a-tool-tag" title="${escapeHtml(name)}">${toolRoundSvg({ toolName: name })}${escapeHtml(label)}</span>`;
        }).join("");
        const more = a.tools.length > 6 ? `<span class="sw-a-tool-tag">+${a.tools.length - 6}</span>` : "";
        bodyContent += `<div class="sw-a-tools">${toolHTML}${more}</div>`;
      }

      if (timelineCalls.length > 0 || messageCalls.length > 0 || omittedToolCalls > 0) {
        const renderCall = (c, index) => {
          const glyph = c.entryKind === 'message_receipt'
            ? _SW_SVG.message : toolRoundSvg({ toolName: c.toolName });
          const elapsedStr = (typeof c.elapsed === "number") ? `${c.elapsed.toFixed(1)}s` : "";
          const detailIsError = !!c.error || !!c.errorTruncated
            || Number(c.errorFullChars || 0) > 0;
          const detail = detailIsError ? (c.error || "") : (c.preview || "");
          const detailTruncated = detailIsError
            ? !!c.errorTruncated : !!c.previewTruncated;
          const fullChars = Number(detailIsError
            ? c.errorFullChars : c.previewFullChars) || detail.length;
          const omittedChars = Math.max(0, fullChars - detail.length);
          const truncationNote = detailTruncated
            ? `<div class="sw-tl-truncated">${escapeHtml(t("swarm.toolPreviewTruncated", { count: omittedChars.toLocaleString() }))}</div>`
            : "";
          const expandable = !!detail || detailTruncated;
          const latest = c.entryKind !== 'message_receipt' && index === timelineCalls.length - 1;
          const toggle = expandable && (!latest || c.entryKind === 'message_receipt');
          const rowTag = toggle ? 'details' : 'div';
          const lineTag = toggle ? 'summary' : 'div';
          const row = `<${rowTag} class="sw-tl-row sw-tl-${escapeHtml(c.entryKind === 'message_receipt' ? 'receipt' : c.status || 'unknown')}${toggle ? ' sw-tl-expandable' : ''}" data-call-id="${escapeHtml(c.callId || '')}">` +
              `<${lineTag} class="sw-tl-line">` +
                `<span class="sw-tl-icon">${glyph}</span>` +
                `<span class="sw-tl-name">${escapeHtml(c.toolName || "?")}</span>` +
                (c.argsBrief ? `<span class="sw-tl-args" title="${escapeHtml(c.argsBrief)}">${escapeHtml(c.argsBrief)}</span>` : "") +
                (elapsedStr ? `<span class="sw-tl-elapsed">${elapsedStr}</span>` : "") +
                (toggle ? `<span class="sw-tl-chev">${_SW_SVG.chevron}</span>` : "") +
              `</${lineTag}>` +
              (expandable
                ? `<div class="sw-tl-detail${detailIsError ? ' sw-tl-detail-error' : ''}">${escapeHtml(detail)}${truncationNote}</div>`
                : "") +
            `</${rowTag}>`;
          return latest ? `<div class="sw-a-latest"><div class="sw-a-activity-label">${escapeHtml(c.entryKind === 'message_receipt' ? t('tool.agentMessageReceived') : t('swarm.latestTool'))}</div>${row}</div>` : row;
        };
        const rowsHTML = timelineCalls.map(renderCall);
        const messageHTML = messageCalls.length
          ? `<details class="sw-a-messages"><summary>${escapeHtml(t('swarm.messagesTitle'))} · ${messageCalls.length}</summary>${messageCalls.map(renderCall).join('')}</details>` : '';
        const omittedHTML = omittedToolCalls > 0
          ? `<div class="sw-tl-omitted">${escapeHtml(t("swarm.toolCallsOmitted", { count: omittedToolCalls.toLocaleString() }))}</div>`
          : "";
        const latestHTML = rowsHTML.pop() || '';
        const historyHTML = rowsHTML.length || omittedToolCalls > 0
          ? `<details class="sw-a-tool-history"><summary>${escapeHtml(t('swarm.recentTools', { count: rowsHTML.length + omittedToolCalls }))}</summary>${omittedHTML}${rowsHTML.join('')}</details>` : '';
        bodyContent += `<div class="sw-a-timeline">${historyHTML}${latestHTML}${messageHTML}</div>`;
      } else if (aRunning) {
        bodyContent += `<div class="sw-a-activity-empty">${escapeHtml(t('swarm.awaitingTools'))}</div>`;
      }

      // Preview — live stream with typing cursor
      if (preview && (a.status === "running" || a.status === "thinking")) {
        bodyContent += `<div class="sw-a-preview sw-a-preview-live">${escapeHtml(preview)}<span class="sw-typing-cursor">▍</span></div>`;
      } else if (preview && (a.status === "done" || a.status === "completed")) {
        bodyContent += `<div class="sw-a-preview">${escapeHtml(preview)}</div>`;
      } else if (a.status === "failed" || a.status === "error") {
        const failure = swarmAgentFailureCard(a.failure || a.error, preview,
          _swAgentModifiedCount(a), (key) => t(key));
        bodyContent += `<div class="sw-a-err" role="note">` +
          `<div class="sw-a-err-title">${escapeHtml(failure.title)}</div>` +
          `<div>${escapeHtml(failure.recovery)}</div>` +
          `<details class="sw-a-err-details"><summary>${escapeHtml(t('swarm.failure.details'))}</summary>` +
          `<div class="sw-a-err-reason">${escapeHtml(failure.detail)}</div></details></div>`;

        if (a.preview && a.preview !== a.error && a.preview !== failure.detail) {
          bodyContent += `<div class="sw-a-preview">${escapeHtml(a.preview)}</div>`;
        }
      }

      /* Elapsed already sits on the agent row; only usage remains. */
      if (a.tokens) {
        bodyContent += `<div class="sw-a-meta">${_swTokenText(a.tokens)} tok</div>`;
      }

      /* Auto-open running agents, collapse done ones */
      const autoOpen = ["running", "thinking", "failed", "error"].includes(a.status) ? " sw-a-open" : "";

      /* File-modification flag — agents that wrote/edited files warrant
         closer review, so mark them with a pencil pill + the edit count. */
      const editCount = _swAgentModifiedCount(a);
      const editPill = editCount > 0
        ? `<span class="sw-a-edited" title="${escapeHtml(t('swarm.editedFiles', { count: editCount }))}">${_SW_SVG.pencil}${editCount}</span>`
        : "";

      const nodeKey = canonicalId || `agent-${i + 1}`;
      const depAttr = (a.dependsOn && a.dependsOn.length > 0)
        ? ` data-depends-on="${escapeHtml(a.dependsOn.join(','))}"`
        : "";
      return `<div class="sw-agent ${sClass}${autoOpen}" data-node-id="${escapeHtml(nodeKey)}" data-agent-id="${escapeHtml(a.id || '')}" data-sw-agent-status="${escapeHtml(a.status || '')}"${depAttr}>` +
        `<div class="sw-a-header" data-tofu-action="_swarmToggleClass(this,'.sw-agent','sw-a-open')">` +
          `<span class="sw-a-status-icon">${sIcon}</span>` +
          `<span class="sw-a-num">${taskNum}</span>` +
          `<span class="sw-a-ident"><span class="sw-a-role-tag">${roleLabel}</span>` +
            ((idChip || modelChip) ? `<span class="sw-a-ids">${idChip}${modelChip}</span>` : "") +
          `</span>` +
          editPill +
          `<span class="sw-a-phase-pill">${escapeHtml(phaseLabel)}</span>` +
          agentTimer +
          `<span class="sw-a-chevron">${_SW_SVG.chevron}</span>` +
        `</div>` +
        (bodyContent ? `<div class="sw-a-body">${bodyContent}</div>` : "") +
      `</div>`;
    }).join("");
  }

  /* ── Empty-body note ──
     A settled panel whose roster is unrecoverable (no durable snapshot and
     the persisted spawn handle gone or unparseable) used to render
     header-only: the collapse toggle then hid zero elements and the click
     read as dead. Render an honest note so the header always has something
     to expand. */
  let emptyNote = "";
  if (agents.length === 0 && !isActive) {
    emptyNote = launchFailure
      ? `<div class="sw-agent-grid"><div class="sw-a-err" role="note"><div class="sw-a-err-title">${escapeHtml(t('swarm.launchFailed'))}</div><div>${escapeHtml(t('swarm.launchFailedHint'))}</div><details class="sw-a-err-details"><summary>${escapeHtml(t('swarm.failure.details'))}</summary><pre class="sw-a-err-reason">${escapeHtml(launchFailure)}</pre></details></div></div>`
      : `<div class="sw-agent-grid"><div class="sw-empty">${escapeHtml(t("swarm.panelEmpty"))}</div></div>`;
  }
  /* ── Usage footer: run totals only (count and elapsed live in the header) ── */
  let statsFooter = "";
  const stats = round._swarmStats;
  if (stats && (stats.totalTokens || stats.totalCostUsd)) {
    const footerParts = [];
    if (stats.totalTokens) footerParts.push(`${_swTokenText(stats.totalTokens)} tok`);
    if (stats.totalCostUsd) footerParts.push(`$${stats.totalCostUsd.toFixed(4)}`);
    statsFooter = `<div class="sw-footer">${footerParts.join('<span class="sw-footer-sep">·</span>')}</div>`;
  }

  return `<div class="sw-panel${isActive ? ' sw-active' : ' sw-complete'}" data-sw-tone="${tone}">` +
    `<div class="sw-header" data-tofu-action="_swarmToggleClass(this,'.sw-panel','sw-collapsed')">` +
      `<div class="sw-header-left">` +
        `<span class="sw-header-icon" aria-hidden="true">${_SW_SVG.hub}</span>` +
        `<div class="sw-header-info">` +
          `<span class="sw-header-title">${escapeHtml(t('swarm.title'))}</span>` +
          headerSubtitle +
        `</div>` +
      `</div>` +
      `<div class="sw-header-right">` +
        /* The debug anchor leads the cluster: it is hover-only chrome in the
           reading surface, so at rest it must not hold a gap before the caret. */
        (inspectorAnchorHtml || "") +
        statusPill +
        (elapsed ? `<span class="sw-header-timer"${tickerAttr}>${elapsed}</span>` : "") +
        `<span class="sw-chevron">${_SW_SVG.chevron}</span>` +
      `</div>` +
    `</div>` +
    progressBar +
    (agentCards ? `<div class="sw-agent-grid">${agentCards}</div>` : emptyNote) +
    statsFooter +
  `</div>`;
}

/* ── Stuck swarm-panel reconciler (Option 2) ──
 * The live `_swarmActive` / `_asyncRunning` flags are cleared ONLY by a
 * terminal `swarm_phase:complete` SSE event (sse_handlers_swarm.js) or an
 * inbox-inject that observes all agents terminal (sse_handlers_lifecycle.js).
 * If the server restarts (or the SSE stream drops) after the swarm finished
 * but before that event reaches an open tab, the panel is stuck "Running"
 * forever with no poll loop running to fix it — the exact zombie the user
 * reported. The staleness guard above hides the symptom after _SW_STALE_MS;
 * this reconciler fixes the root state sooner by asking the backend whether
 * the swarm is actually still alive, and settling the panel if not.
 *
 * Runs on a slow, backed-off interval (not per-second) and only while the
 * visible surface has demand. Both live and reloaded unresolved rosters
 * recover through the same bounded merge; parent liveness is not proof that
 * child pushes arrived. Settled snapshots always win over late responses. */
function _swarmRoundExplicitSessionKey(round) {
  if (!round) return "";
  if (round._swarmKey) return String(round._swarmKey);
  const snap = round._swarmSnapshot;
  const snapKey = snap && (snap.swarm_key || snap.swarmKey);
  if (snapKey) return String(snapKey);
  if (round.toolContent) {
    try {
      const parsed = typeof round.toolContent === "string"
        ? JSON.parse(round.toolContent) : round.toolContent;
      const handle = _swarmUnwrapResultPayload(parsed);
      const key = handle && (handle.swarm_key || handle.swarmKey);
      if (key) return String(key);
    } catch { /* Not a JSON handle; fall through to session aliases. */ }
  }
  if (Array.isArray(round.results)) {
    for (const result of round.results) {
      if (!result || typeof result !== "object") continue;
      const receipt = result.swarmLaunchReceipt;
      const key = result.swarm_key || result.swarmKey
        || (receipt && (receipt.swarm_key || receipt.swarmKey));
      if (key) return String(key);
    }
  }
  if (snap && snap.task_id) return String(snap.task_id);
  return "";
}

function _swarmRoundTaskId(msg, conv, round) {
  /* Probe-key precedence, most-authoritative first:
     1. an explicit session key persisted on the launch (``round._swarmKey``,
        snapshot, toolContent ``swarm_key``, or receipt). Native admitted
        swarms use ``swarm:<owner>:<conversation>``, not the bare conv id.
     2. ``conv.id`` — legacy conv-scoped sessions whose key was the conv id.
     3. the SPAWNING task id (``msg._taskId``) — resolves via the server-side
        alias table. ONLY a fallback: probing with a LATER turn's task id
        misses the alias table and answers active:false for a LIVE swarm. */
  return _swarmRoundExplicitSessionKey(round) || (conv && conv.id)
      || (msg && msg._taskId) || null;
}

function _applyBackendSwarmAgents(round, backendAgents, beforeProbeFingerprint) {
  /* Apply the /api/v4/swarm/status per-agent rows onto the panel roster.
     Shared by the settle path (_settleStuckSwarmRound) and the resurrect
     path (reconciler active===true): the backend vocabulary maps
     'completed'→'done' and carries the failure reason, so a panel that
     re-attaches to a LIVE swarm shows real per-agent progress instead of
     frozen spawn-time stubs. Agents the panel never heard of (a spawn_more
     wave launched while this tab was detached) are grafted on. Returns the
     Set of roster ids that had a backend row (matched + grafted), so the
     settle path can tell "no authoritative row" apart from "backend row". */
  backendAgents = swarmStatusAgents(round, backendAgents || []);
  round._swarmAgents = mergeSwarmAgentCards(round, _recoverSwarmAgents(round, []));
  // A pending/running response sampled before a push cannot undo that newer
  // admission transition. Terminal evidence still wins. The baseline exists
  // only for this bounded probe, never as another agent-state registry.
  if (beforeProbeFingerprint !== undefined
      && beforeProbeFingerprint !== swarmStatusFingerprint(round._swarmAgents)) {
    backendAgents = backendAgents.filter(agent => ['completed', 'done', 'failed',
      'error', 'aborted', 'cancelled', 'canceled', 'stalled'].includes(agent.status));
  }
  const byId = {};
  for (const ba of (backendAgents || [])) {
    const id = ba && (ba.id || ba.agentId);
    if (id) byId[id] = ba;
  }
  if (!Array.isArray(round._swarmAgents)) round._swarmAgents = [];
  const answered = new Set();
  for (const a of round._swarmAgents) {
    const ba = a && a.id ? byId[a.id] : null;
    if (!ba) continue;
    answered.add(a.id);
    /* Shared merge below owns all status precedence, including cancellation
       and stale pending replies; never mutate the base verdict before merging. */
    /* Error transparency: the backend status carries the failure reason
       (in-memory get_status AND the durable persisted row) — show WHY, not
       just THAT. */
    if (ba.error) {
      a.failure = ba.error;
      a.error = swarmFailureReason(ba.error);
      if (!a.preview) a.preview = a.error;
    }
    if (ba.role && !a.role) a.role = ba.role;
    if (ba.objective && !a.objective) a.objective = ba.objective;
    Object.assign(a, mergeSwarmAgent(a, ba));
  }
  /* Graft agents the panel never heard of (spawn_more while detached). */
  for (const ba of (backendAgents || [])) {
    const id = ba && (ba.id || ba.agentId);
    if (!id || answered.has(id)) continue;
    if (round._swarmAgents.some(a => a && a.id === id)) continue;
    const ns = ba.status === "completed" ? "done" : (ba.status || "pending");
    round._swarmAgents.push({
      ...normalizeSwarmAgent(ba),
      id,
      role: ba.role || "general",
      objective: ba.objective || "",
      status: ns,
      phase: ns === "done" ? "done" : ns === "failed" ? "error" : ns,
      preview: ba.preview || swarmFailureReason(ba.error),
      error: swarmFailureReason(ba.error),
      failure: ba.error,
      tools: ba.tools || [],
    });
    answered.add(id);
  }
  return answered;
}

function _settleStuckSwarmRound(round, backendAgents) {
  /* Apply backend truth; preserve missing per-agent outcomes as unknown. */
  round._swarmActive = false;
  round._asyncRunning = false;
  if (round.status !== "done") round.status = "done";
  if (!round._swarmEndTime) {
    round._swarmEndTime = Date.now();
    if (round._swarmStartTime) {
      round._elapsed = ((round._swarmEndTime - round._swarmStartTime) / 1000).toFixed(1) + "s";
    }
  }
  const answered = _applyBackendSwarmAgents(round, backendAgents);
  for (const a of (round._swarmAgents || [])) {
    if (a && a.id && answered.has(a.id)) continue;
    if (a.status === "running" || a.status === "thinking"
        || a.status === "pending" || !a.status) {
      /* The swarm ended, but this agent's outcome is not known. */
      a.status = "unknown";
      a.phase = "unknown";
    }
  }
}

const _SW_RECONCILE_INTERVAL_MS = SWARM_RECONCILIATION_POLICY.intervalMs;
const _SW_RECONCILE_FAST_MS = SWARM_RECONCILIATION_POLICY.fastMs;
const _swFastProbeAtByRoundKey = new Map();

function _swarmPresentationRoundKey(round, index) {
  /* Provider call ids and model rounds repeat after continue/regenerate.
     Recovery owns one scoped launch, never an array position or bare call id.
     A changed roster/run invalidates an in-flight response; fresh discovery
     will probe that new owner instead of grafting the old reply onto it. */
  const callId = String(round?.toolCallId || round?.id || '');
  return JSON.stringify([
    String(round?.attemptId || ''), String(round?.taskId || ''),
    swarmRoundRunId(round || {}), callId,
    round?.llmRound ?? null, round?.roundNum ?? null,
    swarmRoundAgentIds(round || {}).slice().sort(),
    callId ? null : round?._swarmStartTime ?? null,
    callId ? null : index ?? null,
  ]);
}

function _swScheduleUnconfirmedProbe(round) {
  /* First-truth fast path: rendering an Unconfirmed pill advances the shared
     demand scheduler instead of creating a second, untracked timer class. */
  const now = Date.now();
  const key = _swarmPresentationRoundKey(round);
  const previous = _swFastProbeAtByRoundKey.get(key) || 0;
  if (now - previous < 15000) return;
  _swFastProbeAtByRoundKey.set(key, now);
  if (_swFastProbeAtByRoundKey.size > 256) {
    for (const [candidate, timestamp] of _swFastProbeAtByRoundKey) {
      if (now - timestamp > 60000) _swFastProbeAtByRoundKey.delete(candidate);
    }
  }
  _swDemandReconciliation(_SW_RECONCILE_FAST_MS);
}

const _swReconcileStateByConv = new WeakMap();
const _swReconcileStateFallback = new Map();

function _swReconcileStateKey(convId, turnId, round, index) {
  return JSON.stringify([convId, turnId, _swarmPresentationRoundKey(round, index)]);
}

function _swReconcileStateMap(conv) {
  if (conv && typeof conv === 'object') {
    let map = _swReconcileStateByConv.get(conv);
    if (!map) {
      map = new Map();
      _swReconcileStateByConv.set(conv, map);
    }
    return map;
  }
  return _swReconcileStateFallback;
}

function _swReconcileStateFor(key, conv) {
  const now = Date.now();
  const bucket = _swReconcileStateMap(conv);
  let state = bucket.get(key);
  if (!state) {
    state = {
      checked: false,
      unknowns: 0,
      unchangedActivePolls: 0,
      activeFingerprint: '',
      nextProbeAt: 0,
      transientErrors: 0,
      at: now,
    };
    bucket.set(key, state);
  } else {
    state.at = now;
  }
  return state;
}

function _swFindPresentationRound(projection, identity) {
  const rounds = Array.isArray(projection?.toolRounds)
    ? projection.toolRounds : [];
  const matches = rounds.filter((round, index) =>
    _swarmPresentationRoundKey(round, index) === identity);
  /* Absent or ambiguous identity is not permission to mutate a nearby launch. */
  return matches.length === 1 && swarmRoundNeedsRecovery(matches[0])
    ? matches[0] : null;
}

function _swUpdateReconciledRound(entry, updateRound) {
  const owner = runtimeScope.ConversationSwarmPresentation;
  return owner?.update?.(entry.conv, entry.turnId, (projection) => {
    const round = _swFindPresentationRound(
      projection, entry.roundIdentity,
    );
    if (!round) return false;
    if ((!Array.isArray(round._swarmAgents) || round._swarmAgents.length === 0)
        && typeof _recoverSwarmAgents === 'function') {
      const recovered = _recoverSwarmAgents(round, projection.toolRounds || []);
      if (recovered.length) round._swarmAgents = recovered;
    }
    updateRound(round);
    return true;
  });
}

/* The owner's live activity feed lists this run with an unfinished roster
   agent. A status probe that answers unknown cannot outvote that evidence. */
function _swLiveActivityHoldsRun(taskId, runId, agentIds) {
  const swarms = runtimeScope.backgroundActivitySwarms?.() || [];
  return swarms.some((frame) => {
    const frameRun = String(frame?.swarm_id || frame?.swarm_run_id || '');
    if (runId ? frameRun !== runId : frame?.swarm_key !== taskId) return false;
    return (frame.agents || []).some((agent) => agent
      && (!agentIds.size || agentIds.has(String(agent.id)))
      && ['pending', 'running', 'retrying', 'thinking', 'waiting', 'queued']
        .includes(agent.status));
  });
}

async function _reconcileStuckSwarmPanelsOnce() {
  if (typeof Api === "undefined" || !Api.swarm || !Api.swarm.status) return null;
  if (typeof conversations === "undefined" || !Array.isArray(conversations)) return null;
  const owner = runtimeScope.ConversationSwarmPresentation;
  if (!owner?.candidates || !owner?.update) return null;
  let nextDelayMs = null;
  const requestFollowup = (delayMs = _SW_RECONCILE_INTERVAL_MS) => {
    const boundedDelay = Math.max(0, Number(delayMs) || 0);
    nextDelayMs = nextDelayMs == null
      ? boundedDelay : Math.min(nextDelayMs, boundedDelay);
  };
  /* Discover immutable Turn identities; probe each backend task once. */
  const probes = new Map();
  for (const conv of conversations) {
    if (!conv?.id) continue;
    for (const turn of owner.candidates(conv)) {
      const projection = turn?.projection || {};
      const rounds = Array.isArray(projection.toolRounds)
        ? projection.toolRounds : [];
      const messageView = {
        ...projection, role: 'assistant', _turnId: turn.turnId,
      };
      rounds.forEach((round, roundIndex) => {
        if (!round || !swarmRoundNeedsRecovery(round)) return;
        const stateKey = _swReconcileStateKey(
          conv.id, turn.turnId, round, roundIndex,
        );
        const reconcileState = _swReconcileStateFor(stateKey, conv);
        if (reconcileState.checked) return;
        const now = Date.now();
        if (now < Number(reconcileState.nextProbeAt || 0)) {
          requestFollowup(reconcileState.nextProbeAt - now);
          return;
        }
        /* Parent liveness does not prove child telemetry arrived. The same
           bounded, monotonic recovery merge heals missed pushes on live Turns. */
        const agents = mergeSwarmAgentCards(round, _recoverSwarmAgents(round, rounds));
        if (!(round._swarmActive || round._asyncRunning)) {
          const settledSnapshot = Boolean(
            round._swarmSnapshot?.settled,
          );
          const unresolved = agents.length === 0 || agents.some((agent) => !agent || !agent.status
            || ['pending', 'running', 'thinking', 'unknown', 'stalled',
              'waiting', 'queued'].includes(agent.status));
          if (settledSnapshot || !unresolved) return;
        }
        const taskId = _swarmRoundTaskId(messageView, conv, round);
        if (!taskId) return;
        const entry = {
          conv,
          turnId: turn.turnId,
          roundIdentity: _swarmPresentationRoundKey(round, roundIndex),
          roundIndex,
          roundNum: round.roundNum,
          startedAt: Number(round._swarmStartTime || 0),
          stateKey,
          agentFingerprint: swarmStatusFingerprint(agents),
        };
        /* One probe per run: the conversation's later wave never answers for
           this launch, and an ended run's roster is answered from its durable
           run results. A launch without run evidence keeps the session probe. */
        const runId = swarmRoundExplicitRunId(round);
        const probeKey = JSON.stringify([taskId, runId]);
        if (!probes.has(probeKey)) {
          probes.set(probeKey, { taskId, runId, agentIds: new Set(), entries: [] });
        }
        const probe = probes.get(probeKey);
        for (const agentId of swarmRoundAgentIds(round)) probe.agentIds.add(agentId);
        probe.entries.push(entry);
      });
    }
  }
  const pushCheck = typeof runtimeScope !== 'undefined' ? runtimeScope.pushIsConnected : undefined;
  const pushLive = typeof pushCheck === 'function' && pushCheck() === true;
  for (const { taskId, runId, agentIds, entries } of probes.values()) {
    let status;
    try {
      status = await Api.swarm.status(taskId,
        runId ? { run: runId, agents: [...agentIds] } : undefined);
    } catch (error) {
      const httpStatus = Number(error?.status || error?.problem?.status || 0);
      const errCode = String(error?.problem?.code || error?.code || '');
      if (httpStatus === 404 || httpStatus === 410 || errCode === 'not_found') {
        if (!_swLiveActivityHoldsRun(taskId, runId, agentIds)) {
          for (const entry of entries) {
            _swUpdateReconciledRound(entry, (round) => {
              _settleStuckSwarmRound(round, []);
            });
            _swReconcileStateFor(entry.stateKey, entry.conv).checked = true;
          }
        }
        continue;
      }
      if (httpStatus === 401 || httpStatus === 403) {
        // Terminal auth rejection: never keep polling an unauthorized route.
        continue;
      }
      console.warn('[Swarm] reconcile probe failed task=' +
        String(taskId).slice(0, 8) + ': ' + (error?.message || error));
      if (!pushLive) {
        const now = Date.now();
        for (const entry of entries) {
          const rs = _swReconcileStateFor(entry.stateKey, entry.conv);
          rs.transientErrors = (rs.transientErrors || 0) + 1;
          const backoffMs = Math.min(
            120000,
            _SW_RECONCILE_INTERVAL_MS * (2 ** Math.min(rs.transientErrors - 1, 3)),
          );
          rs.nextProbeAt = now + backoffMs;
          requestFollowup(backoffMs);
        }
      }
      continue;
    }
    if (!status) {
      if (!pushLive) {
        const now = Date.now();
        for (const entry of entries) {
          const rs = _swReconcileStateFor(entry.stateKey, entry.conv);
          rs.unknowns += 1;
          const age = entry.startedAt ? now - entry.startedAt : Infinity;
          if (rs.unknowns >= 3 && age > 60000 && !_swLiveActivityHoldsRun(taskId, runId, agentIds)) {
            _swUpdateReconciledRound(entry, (round) => {
              _settleStuckSwarmRound(round, []);
            });
            rs.checked = true;
          } else {
            const backoffMs = Math.min(
              120000,
              _SW_RECONCILE_INTERVAL_MS * (2 ** Math.min(rs.unknowns - 1, 3)),
            );
            rs.nextProbeAt = now + backoffMs;
            requestFollowup(backoffMs);
          }
        }
      }
      continue;
    }
    if (status.awaitingContinue === true && status.known === true) {
      for (const entry of entries) {
        _swUpdateReconciledRound(entry, (round) => {
          _applyBackendSwarmAgents(round, status.agents, entry.agentFingerprint);
          round._swarmActive = false;
          round._asyncRunning = false;
        });
      }
      continue;
    }
    if (status.active === false && status.known !== false) {
      for (const entry of entries) {
        console.warn('[Swarm] backend reports task=' +
          String(taskId).slice(0, 8) + ' inactive; settling round ' +
          String(entry.roundNum || ''));
        _swUpdateReconciledRound(entry, (round) => {
          _settleStuckSwarmRound(round, status.agents);
        });
        _swReconcileStateFor(entry.stateKey, entry.conv).checked = true;
      }
      continue;
    }
    if (status.active !== true && _swLiveActivityHoldsRun(taskId, runId, agentIds)) {
      if (!pushLive) requestFollowup();
      continue;
    }
    if (status.active !== true) {
      const now = Date.now();
      for (const entry of entries) {
        const reconcileState = _swReconcileStateFor(entry.stateKey, entry.conv);
        reconcileState.unchangedActivePolls = 0;
        reconcileState.activeFingerprint = '';
        reconcileState.nextProbeAt = 0;
        reconcileState.transientErrors = 0;
        reconcileState.unknowns += 1;
        const age = entry.startedAt ? now - entry.startedAt : Infinity;
        if (reconcileState.unknowns < 3 || age <= 60000) {
          if (!pushLive) requestFollowup();
          continue;
        }
        const terminalAgents = (status.agents || []).filter((agent) => agent
          && ['completed', 'failed', 'done', 'cancelled', 'aborted']
            .includes(agent.status));
        _swUpdateReconciledRound(entry, (round) => {
          _settleStuckSwarmRound(round, terminalAgents);
        });
        reconcileState.checked = true;
      }
      continue;
    }
    const now = Date.now();
    for (const entry of entries) {
      const reconcileState = _swReconcileStateFor(entry.stateKey, entry.conv);
      reconcileState.unknowns = 0;
      reconcileState.transientErrors = 0;
      const fingerprint = swarmStatusFingerprint(status.agents || []);
      if (fingerprint === reconcileState.activeFingerprint) {
        reconcileState.unchangedActivePolls += 1;
      } else {
        reconcileState.activeFingerprint = fingerprint;
        reconcileState.unchangedActivePolls = 0;
      }
      /* Live PushHub (`swarm` channel) + Conversation Sync v3 SSE now drive
         active swarms and Rust hydrates `_swarmSnapshot` on every sync/history
         read. When PushHub is connected, never arm the 20→40→80→120s periodic
         self-rescue poll timer; only schedule a follow-up when push is offline. */
      if (!pushLive) {
        const backoffMs = Math.min(
          120000,
          _SW_RECONCILE_INTERVAL_MS
            * (2 ** Math.min(reconcileState.unchangedActivePolls, 3)),
        );
        reconcileState.nextProbeAt = now + backoffMs;
        requestFollowup(backoffMs);
      }
      _swUpdateReconciledRound(entry, (round) => {
        round._swActiveConfirmedAt = now;
        round._swarmActive = true;
        if (!round._swarmStartTime && status.created_at) {
          const createdMs = Number(status.created_at) * 1000;
          if (Number.isFinite(createdMs) && createdMs > 1e12
              && createdMs <= now) round._swarmStartTime = createdMs;
        }
        _applyBackendSwarmAgents(round, status.agents, entry.agentFingerprint);
      });
      if (status.error) {
        console.warn('[Swarm] reconcile status error task=' +
          String(taskId).slice(0, 8) + ': ' + status.error);
      }
    }
  }
  return nextDelayMs;
}

function _swReconcileDocumentHidden() {
  return typeof document !== 'undefined'
    && (document.hidden === true || document.visibilityState === 'hidden'
      || runtimeScope.nativeVisibility?.isHidden() === true);
}

function _swParseActiveStart(el, now) {
  const start = +el.getAttribute('data-sw-start');
  if (!Number.isFinite(start) || start <= 0) return 0;
  /* Freeze zombie elapsed text at the same offline-staleness boundary. */
  if (now - start > _SW_STALE_MS) return 0;
  return start;
}

function _swResumeTimerTicker() {
  if (typeof document === 'undefined'
      || typeof document.querySelectorAll !== 'function') return;
  const now = Date.now();
  for (const el of document.querySelectorAll('.sw-panel [data-sw-start]')) {
    if (_swParseActiveStart(el, now) > 0) {
      _swEnsureTicker();
      return;
    }
  }
}

function _swSubscribeReconcileVisibility(listener) {
  if (typeof document === 'undefined'
      || typeof document.addEventListener !== 'function') return () => {};
  document.addEventListener('visibilitychange', listener);
  return () => document.removeEventListener('visibilitychange', listener);
}

const _swReconciliationScheduler = createSwarmReconciliationScheduler({
  schedule: {
    now: Date.now,
    setTimeout: (callback, delayMs) => globalThis.setTimeout(callback, delayMs),
    clearTimeout: (handle) => globalThis.clearTimeout(handle),
  },
  visibility: {
    isHidden: _swReconcileDocumentHidden,
    subscribe: _swSubscribeReconcileVisibility,
  },
  reconcile: _reconcileStuckSwarmPanelsOnce,
  onHidden: _swStopTimerTicker,
  onVisible: _swResumeTimerTicker,
  onError: (error) => console.warn('[Swarm] reconcile cycle failed: ' +
    (error?.message || error)),
});

function _swDemandReconciliation(delayMs = _SW_RECONCILE_INTERVAL_MS) {
  if (typeof window === 'undefined') return;
  _swReconciliationScheduler.demand(delayMs);
}

if (typeof runtimeScope !== 'undefined'
    && typeof runtimeScope.pushOnReconnect === 'function'
    && !runtimeScope.__swarmReconcileReconnectWired) {
  runtimeScope.__swarmReconcileReconnectWired = true;
  runtimeScope.pushOnReconnect(() => { _swDemandReconciliation(0); });
}

/* Update elapsed nodes in place without defeating the render fingerprint. */
function _tickSwarmTimers() {
  const els = document.querySelectorAll('.sw-panel [data-sw-start]');
  if (!els.length) {
    /* A future live render re-arms, so an empty tick stops immediately. */
    _swStopTimerTicker();
    return;
  }
  const now = Date.now();
  let hasActive = false;
  for (const el of els) {
    const start = _swParseActiveStart(el, now);
    if (!start) continue;
    hasActive = true;
    const txt = _swElapsedText(Math.floor((now - start) / 1000));
    if (el.textContent !== txt) el.textContent = txt;
  }
  if (!hasActive) {
    /* Every matching node is stale or invalid; stop until a fresh render re-arms. */
    _swStopTimerTicker();
  }
}
/* Lazy 1Hz ticker: armed only when rendering a live elapsed-time node and
   stopped once no fresh matching nodes remain in the DOM. */
function _swStopTimerTicker() {
  if (runtimeScope._swTimerTicker != null
      && typeof clearInterval === 'function') {
    clearInterval(runtimeScope._swTimerTicker);
  }
  runtimeScope._swTimerTicker = null;
}
function _swEnsureTicker() {
  if (typeof window !== 'undefined' && !_swReconcileDocumentHidden()
      && runtimeScope._swTimerTicker == null
      && typeof setInterval === 'function') {
    runtimeScope._swTimerTicker = setInterval(_tickSwarmTimers, 1000);
  }
}

/* Incremental DOM subtree patcher: mutates only changed attributes and text
   leaves when structure matches, avoiding full innerHTML replacement and Blink
   style/layout invalidation across thousands of nodes. */
const _swLastHtmlByPanel = new WeakMap();

function _syncElementAttributes(cur, nxt) {
  for (let i = cur.attributes.length - 1; i >= 0; i -= 1) {
    const name = cur.attributes[i].name;
    if (name === 'open' && cur.tagName === 'DETAILS') continue;
    if (!nxt.hasAttribute(name)) cur.removeAttribute(name);
  }
  for (let i = 0; i < nxt.attributes.length; i += 1) {
    const attr = nxt.attributes[i];
    if (attr.name === 'open' && cur.tagName === 'DETAILS') continue;
    if (cur.getAttribute(attr.name) !== attr.value) {
      cur.setAttribute(attr.name, attr.value);
    }
  }
}

function _patchSwarmSubtree(cur, nxt) {
  if (!cur || !nxt) return;
  const curNodes = Array.from(cur.childNodes);
  const nxtNodes = Array.from(nxt.childNodes);
  const minLen = Math.min(curNodes.length, nxtNodes.length);
  for (let i = 0; i < minLen; i += 1) {
    const c = curNodes[i];
    const n = nxtNodes[i];
    if (c.nodeType !== n.nodeType) {
      cur.replaceChild(n, c);
    } else if (c.nodeType === 3) {
      if (c.nodeValue !== n.nodeValue) c.nodeValue = n.nodeValue;
    } else if (c.nodeType === 1) {
      if (c.tagName !== n.tagName) {
        cur.replaceChild(n, c);
      } else {
        _syncElementAttributes(c, n);
        if (c.childElementCount === 0 && n.childElementCount === 0) {
          if (c.textContent !== n.textContent) c.textContent = n.textContent;
        } else {
          _patchSwarmSubtree(c, n);
        }
      }
    }
  }
  for (let i = curNodes.length - 1; i >= nxtNodes.length; i -= 1) {
    curNodes[i].remove();
  }
  for (let i = minLen; i < nxtNodes.length; i += 1) {
    cur.appendChild(nxtNodes[i]);
  }
}

/* Keyed in-place DOM reconciler for live Swarm panels: preserves existing
   `.sw-agent[data-node-id]` card nodes, user-toggled `sw-a-open` classes, and
   open `<details>` disclosures across status/timer ticks instead of rebuilding
   the panel subtree. */
function _patchSwarmPanelDOM(existingPanel, nextHtml) {
  if (!existingPanel || !nextHtml || typeof document === 'undefined') return false;
  if (_swLastHtmlByPanel.get(existingPanel) === nextHtml) return true;
  const tpl = document.createElement('template');
  tpl.innerHTML = nextHtml;
  const nextPanel = tpl.content.firstElementChild;
  if (!nextPanel || !nextPanel.classList.contains('sw-panel')) return false;

  const wasCollapsed = existingPanel.classList.contains('sw-collapsed');
  const nextClassName = wasCollapsed ? `${nextPanel.className} sw-collapsed` : nextPanel.className;
  if (existingPanel.className !== nextClassName) existingPanel.className = nextClassName;
  const nextTone = nextPanel.getAttribute('data-sw-tone');
  if (nextTone != null && existingPanel.getAttribute('data-sw-tone') !== nextTone) {
    existingPanel.setAttribute('data-sw-tone', nextTone);
  }

  const patchSlot = (selector) => {
    const cur = existingPanel.querySelector(selector);
    const nxt = nextPanel.querySelector(selector);
    if (cur && nxt) {
      _syncElementAttributes(cur, nxt);
      _patchSwarmSubtree(cur, nxt);
    }
  };
  patchSlot('.sw-header-info');
  patchSlot('.sw-header-right');

  const curProg = existingPanel.querySelector(':scope > .sw-progress');
  const nxtProg = nextPanel.querySelector(':scope > .sw-progress');
  if (curProg && nxtProg) {
    _syncElementAttributes(curProg, nxtProg);
    _patchSwarmSubtree(curProg, nxtProg);
  } else if (!curProg && nxtProg) {
    existingPanel.querySelector(':scope > .sw-header')?.after(nxtProg);
  } else if (curProg && !nxtProg) {
    curProg.remove();
  }

  const curGrid = existingPanel.querySelector(':scope > .sw-agent-grid');
  const nxtGrid = nextPanel.querySelector(':scope > .sw-agent-grid');
  if (curGrid && nxtGrid) {
    const existingById = new Map();
    for (const card of curGrid.querySelectorAll(':scope > .sw-agent[data-node-id]')) {
      existingById.set(card.getAttribute('data-node-id'), card);
    }
    const nextCards = Array.from(nxtGrid.querySelectorAll(':scope > .sw-agent[data-node-id]'));
    if (nextCards.length > 0) {
      const seen = new Set();
      nextCards.forEach((nxtCard, index) => {
        const key = nxtCard.getAttribute('data-node-id');
        seen.add(key);
        const curCard = existingById.get(key);
        if (!curCard) {
          const ref = curGrid.children[index] || null;
          curGrid.insertBefore(nxtCard, ref);
          return;
        }
        const wasOpen = curCard.classList.contains('sw-a-open');
        const prevStatus = curCard.getAttribute('data-sw-agent-status');
        const nextStatus = nxtCard.getAttribute('data-sw-agent-status');
        const cardClass = (wasOpen && prevStatus === nextStatus)
          ? `${nxtCard.className} sw-a-open` : nxtCard.className;
        if (curCard.className !== cardClass) curCard.className = cardClass;
        if (nextStatus != null && prevStatus !== nextStatus) {
          curCard.setAttribute('data-sw-agent-status', nextStatus);
        }
        const nextDeps = nxtCard.getAttribute('data-depends-on');
        if (nextDeps != null) {
          if (curCard.getAttribute('data-depends-on') !== nextDeps) {
            curCard.setAttribute('data-depends-on', nextDeps);
          }
        } else if (curCard.hasAttribute('data-depends-on')) {
          curCard.removeAttribute('data-depends-on');
        }

        const curHdr = curCard.querySelector(':scope > .sw-a-header');
        const nxtHdr = nxtCard.querySelector(':scope > .sw-a-header');
        if (curHdr && nxtHdr) {
          _syncElementAttributes(curHdr, nxtHdr);
          _patchSwarmSubtree(curHdr, nxtHdr);
        }
        const curBody = curCard.querySelector(':scope > .sw-a-body');
        const nxtBody = nxtCard.querySelector(':scope > .sw-a-body');
        if (curBody && nxtBody) {
          _syncElementAttributes(curBody, nxtBody);
          _patchSwarmSubtree(curBody, nxtBody);
        } else if (!curBody && nxtBody) {
          curCard.appendChild(nxtBody);
        } else if (curBody && !nxtBody) {
          curBody.remove();
        }
        const expectedAt = curGrid.children[index];
        if (expectedAt !== curCard) curGrid.insertBefore(curCard, expectedAt || null);
      });
      for (const [key, card] of existingById.entries()) {
        if (!seen.has(key)) card.remove();
      }
    } else {
      _patchSwarmSubtree(curGrid, nxtGrid);
    }
  } else if (!curGrid && nxtGrid) {
    existingPanel.appendChild(nxtGrid);
  } else if (curGrid && !nxtGrid) {
    curGrid.remove();
  }

  const curFooter = existingPanel.querySelector(':scope > .sw-footer');
  const nxtFooter = nextPanel.querySelector(':scope > .sw-footer');
  if (curFooter && nxtFooter) {
    _syncElementAttributes(curFooter, nxtFooter);
    _patchSwarmSubtree(curFooter, nxtFooter);
  } else if (!curFooter && nxtFooter) {
    existingPanel.appendChild(nxtFooter);
  } else if (curFooter && !nxtFooter) {
    curFooter.remove();
  }
  _swLastHtmlByPanel.set(existingPanel, nextHtml);
  return true;
}
if (typeof runtimeScope !== 'undefined' && runtimeScope) {
  runtimeScope._patchSwarmPanelDOM = _patchSwarmPanelDOM;
}

// BEGIN GENERATED LAZY RUNTIME PORTS — swarm
runtimeScope._buildSwarmPanelHTML = _buildSwarmPanelHTML;
runtimeScope._recoverSwarmAgents = _recoverSwarmAgents;
runtimeScope._handleSwarmPhase = _handleSwarmPhase;
runtimeScope._handleSwarmAgent = _handleSwarmAgent;
runtimeScope._swDemandReconciliation = _swDemandReconciliation;
runtimeScope._reconcileStuckSwarmPanelsOnce = _reconcileStuckSwarmPanelsOnce;
runtimeScope._swEnsureTicker = _swEnsureTicker;
runtimeScope._swStopTimerTicker = _swStopTimerTicker;
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — swarm
runtimeScope._swarmCopyAgentId = _swarmCopyAgentId;
runtimeScope._swarmToggleClass = _swarmToggleClass;
// END GENERATED LAZY RUNTIME ACTIONS
