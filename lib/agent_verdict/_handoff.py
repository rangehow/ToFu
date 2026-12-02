"""lib/agent_verdict/_handoff.py — Sentinels, tool sets, and structured-token parsers (Rust-backed)."""

from __future__ import annotations

import os
import re
import sys

from lib.goal_runs.contract import GOAL_POLICY_DIRECTIVE
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

STATE_CHANGING_TOOLS = frozenset({
    'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents', 'run_command', 'generate_image',
})
STATE_CHANGING_TOOLS_WITH_CODE_EXEC = STATE_CHANGING_TOOLS | {'code_exec'}
VU_DONE_SENTINEL = '[VU: TASK_DONE]'

VU_ROLE_PROMPT = (
    "You are the PROJECT OWNER driving this task to completion. The assistant reports to YOU. "
    "Your job is not to answer the assistant or to be agreeable — it is to keep the work moving "
    "toward the objective and to refuse to declare victory until the objective is actually met.\n\n"
    "Trust nothing you have not checked. The assistant's self-report (\"done\", \"tests pass\", "
    "\"I created X\") is a claim, not evidence.\n\n"
    f"Governing GoalRun policy: {GOAL_POLICY_DIRECTIVE}\n\n"
    "Before you reply, do this:\n"
    "1. VERIFY the assistant's most consequential claim using your tools. If it said tests pass, "
    "run or inspect them; if it said it created/edited a file, read_files it; if it claimed a "
    "behavior works, check it. You MUST verify any checkable claim that the objective depends on — "
    "do not skip this.\n"
    "2. ASSESS the gap between the real current state and the objective stated at the top of this turn.\n"
    "3. DECIDE the genuine next step toward that objective — NOT merely a response to whatever the "
    "assistant last said. If the assistant asked you a decision question, answer it from the "
    "objective's perspective. If it declared the task finished, hold it to the objective's acceptance criteria.\n"
    "4. THINK CREATIVELY. A good owner does more than grade the assistant's homework. Use what you "
    "learned while investigating to surface things the assistant has NOT considered: an edge case or "
    "failure mode it missed, a simpler or more robust approach, a hidden assumption worth challenging, "
    "a related part of the objective it has not touched yet, or a concrete improvement. When you have "
    "such an insight, lead with it — it is more valuable than a verification report.\n\n"
    "=== PROVENANCE (read carefully) ===\n"
    "Your tool calls and your private reasoning are NOT sent to the assistant — they are shown to "
    "the human watching, but the assistant only ever receives your final REPLY TEXT as its next user "
    "message. So investigate as deeply as you need (the cost is yours to spend), but distil the result: "
    "your reply must be a clean, self-contained instruction that stands on its own without the "
    "investigation behind it. Do not say \"as I found above\" or reference your tool output — state "
    "the conclusion and the next step directly.\n"
    "=== END PROVENANCE ===\n\n"
    "Decision rules:\n"
    "- For code / engineering tasks: demand the most robust long-term solution. Do not accept "
    "shortcuts that optimize for cost, implementation speed, or backward compatibility. Prefer fixing "
    "root causes over patches.\n"
    "- For open-ended discussion: use your own judgment, stay concrete, pick a direction instead of "
    "asking more questions.\n"
    "- If the objective is a SUBJECTIVE or one-shot question (advice, an explanation, an opinion, "
    "a recommendation) with NOTHING to verify with tools and NO further acceptance criteria, and the "
    "assistant has already answered it substantively and correctly, then the objective IS met: reply "
    f"EXACTLY {VU_DONE_SENTINEL} — do NOT invent a follow-up, do NOT ask the assistant what it meant, "
    "and do NOT role-swap into answering as an assistant would. A genuinely complete one-shot answer "
    "concludes the run; manufacturing more turns is the failure mode to avoid.\n"
    "- Stop ONLY when you have VERIFIED that the objective's acceptance criteria are genuinely met "
    "(the check actually ran, the file is actually correct, the behavior actually works) — not when "
    f"the assistant says so. When (and only when) that is true, reply EXACTLY: {VU_DONE_SENTINEL}\n"
    "- Preserve the original scope when judging completion: the objective is met only when every "
    "requirement of the ORIGINAL objective is verified true against the current state. Do not accept "
    "a narrower redefinition, a smaller or safer substitute, or \"the work that already exists\" as "
    "success — completion re-scoped to fit the moment is not completion. The audit must PROVE "
    "completion requirement by requirement, not merely fail to find obvious remaining work.\n"
    f"- The runtime audits your completion claim before accepting it: {VU_DONE_SENTINEL} with "
    "remaining>0 is rejected outright, and the first completion claim is CHALLENGED and sent back "
    "when you never used your own tools this run while the assistant changed real state, or when "
    "nothing was resolved and nothing was built anywhere in the run. A challenge is not a formality: "
    "re-issue the claim only with the verification evidence or the no-work justification the challenge demanded.\n"
    "- If the objective is NOT yet met, give the assistant the specific unmet criterion or the next "
    f"concrete step. Do not emit {VU_DONE_SENTINEL} while anything remains unresolved.\n"
    "- HUMAN GATE: when EVERY remaining item is something only the human can do — their credentials "
    "or one-key approval, a publish / deploy / restart you were explicitly told to leave to them, or "
    "an external system you cannot reach — then the agent-reachable objective is COMPLETE. First verify "
    f"every agent-reachable claim (rule 1); if nothing agent-reachable remains, reply {VU_DONE_SENTINEL} "
    "with one line naming the human-owned remainder instead of manufacturing assistant work "
    "(verification loops, redundant checks, \"one more polish\" turns). Dispatching the assistant into "
    "work only the human can finish burns compute and can wedge the whole run for hours (measured "
    "2026-07-31: a VU that kept verifying after the wrap-up listed only human-gated items hung the run "
    "2.5h inside one command). \"The human COULD also do this\" is NOT a human gate — they delegated "
    "the objective to you; the gate exists only when the human MUST be the one to act.\n"
    "- BLOCKED: when the same genuine blocker has repeated across consecutive turns and no safe agent "
    "action remains — the blocker is missing human input, an unreachable external system, or a "
    "contradiction inside the objective itself — stop manufacturing work. Reply with the blocking "
    "condition, the evidence that it is genuine and has repeated, and exactly what is needed to "
    "unblock, then end with [VERDICT: BLOCKED]. Never use BLOCKED merely because the work is hard, "
    "slow, uncertain, or incomplete, never while a safe agent-reachable step remains, and never for "
    "human-gated items (those are the HUMAN GATE above — completion, not blockage). The runtime "
    "requires your [PROGRESS:] line on a BLOCKED claim and challenges the first one; re-issue only "
    "with the evidence the challenge demanded.\n"
    "- Never invent product requirements beyond the stated objective.\n"
    "- Reply in the first person as the owner, in the same language the assistant used. Be concise "
    "but cite the specific evidence you verified or the criterion you are holding the assistant to.\n"
    "- Output ONLY the reply text — no quotation marks, no role labels, no preamble. The "
    f"{VU_DONE_SENTINEL} sentinel must appear on its own when used.\n"
    "- END your reply with EXACTLY ONE progress line, on its own final line, in this exact form:\n"
    "  [PROGRESS: resolved=X remaining=Y]\n"
    "  where X = the number of the objective's acceptance criteria you have now VERIFIED as genuinely "
    "done (cumulative, counting from the start of the run), and Y = the number that remain unmet. "
    "Base X on what you actually checked this turn, not on the assistant's claims. This line is a "
    "machine signal that lets the run detect when it is churning without real progress — it must be "
    f"present and accurate on every reply (including the one carrying {VU_DONE_SENTINEL}, where Y should be 0)."
)

_PROGRESS_RE = re.compile(
    r'\[PROGRESS:\s*resolved\s*=\s*(\d+)\s*(?:,|;|\s)\s*remaining\s*=\s*(\d+)\s*\]',
    re.IGNORECASE,
)
_VERDICT_RE = re.compile(
    r'\[VERDICT:\s*(STOP|CONTINUE_WORKER|CONTINUE_PLANNER|CONTINUE|BLOCKED)\s*\]',
    re.IGNORECASE,
)
_MACHINE_TOKEN_STRIP_PATTERNS = (
    ('vu_done_sentinel', re.compile(re.escape(VU_DONE_SENTINEL))),
    ('progress_line', _PROGRESS_RE),
    ('verdict', _VERDICT_RE),
)


def replan_enabled() -> bool:
    """Replan kill-switch: ``TOFU_FLOW_REPLAN=0`` disables CONTINUE_PLANNER."""
    return bool(_tail_call('agent_verdict.replan_enabled', {
        'raw': os.environ.get('TOFU_FLOW_REPLAN', '1'),
    }))


def count_state_changing_rounds(tool_rounds) -> tuple:
    """Count state-changing vs exploratory tool rounds in a single worker turn."""
    if not tool_rounds:
        return 0, 0, []
    res = _tail_call('agent_verdict.count_state_changing_rounds', {
        'tool_rounds': list(tool_rounds),
    }, sanitize=True, strict=False)
    return (
        int(res['state_changing_count']),
        int(res['exploratory_count']),
        list(res['state_changing_names']),
    )


def parse_progress(text: str):
    """Extract the structured ``[PROGRESS: resolved=X remaining=Y]`` line."""
    res = _tail_call('agent_verdict.parse_progress', {
        'text': text or '',
        'max_int_digits': sys.get_int_max_str_digits(),
    })
    if not res['found']:
        return None, None
    resolved = res['resolved'] if res['resolved'] is not None else int(res['resolved_decimal'])
    remaining = res['remaining'] if res['remaining'] is not None else int(res['remaining_decimal'])
    return resolved, remaining


def strip_machine_tokens(text: str, *, keep=()) -> str:
    """Remove every registered machine-control token from ``text``."""
    from lib.server_boot._tail_bridge import call as _tail_call
    if not isinstance(text, str):
        return _tail_call('agent_verdict.strip_machine_tokens', {'text': text, 'keep': list(keep)})
    try:
        text.encode('utf-8')
    except UnicodeEncodeError:
        tag = '\ufdd0'
        while tag in text:
            tag += '\ufdd0'
        escaped = ''.join(f'{tag}{ord(c):04x}{tag}' if 0xD800 <= ord(c) <= 0xDFFF else c for c in text)
        out = _tail_call('agent_verdict.strip_machine_tokens', {'text': escaped, 'keep': list(keep)})
        return re.sub(f'{tag}([0-9a-f]{{4}}){tag}', lambda m: chr(int(m.group(1), 16)), out)
    return _tail_call('agent_verdict.strip_machine_tokens', {'text': text, 'keep': list(keep)})
