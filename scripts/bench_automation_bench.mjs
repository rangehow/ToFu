#!/usr/bin/env node
/**
 * AutomationBench 1.5 Real Multi-Tool SaaS Head-to-Head Benchmark Runner:
 *   `tofu` (Search-Only MCP + `search_tools` + `#![forbid(unsafe_code)]` JS PTC `execute`)
 *   vs
 *   `@earendil-works/pi-coding-agent` (`pi` 1.10.0 native MCP: `codemode`, `deferred`, or `direct`).
 *
 * Pure Node.js (zero Python committed to the repository, zero external npm deps).
 * At runtime, generates an ephemeral Streamable-HTTP MCP server + official Zapier
 * AutomationBench 1.5 programmatic end-state grader strictly inside `$TMPDIR`
 * (using the user's `$TMPDIR` AutomationBench checkout `.venv`), boots an embedded
 * transparent wire-audit HTTP proxy pinning the exact same model/provider/reasoning_effort
 * with `allow_cross_model_fallback: false`, runs each arm in complete isolation,
 * scores every final `WorldState` strictly via AutomationBench's programmatic
 * `AssertionRegistry` (`partial_credit`, `task_completed_correctly`, guardrail/policy
 * compliance — ZERO LLM-as-a-judge), and cleans up `$TMPDIR` on exit.
 *
 * Usage:
 *   node scripts/bench_automation_bench.mjs --self-test
 *   node scripts/bench_automation_bench.mjs --list-tasks
 *   node scripts/bench_automation_bench.mjs \
 *     --ab-repo /path/to/AutomationBench \
 *     --tasks slice12 \
 *     --tool-catalog enterprise \
 *     --arms pi,tofu \
 *     --model muse-ember-1.1 \
 *     --provider opencode_go \
 *     --reasoning-effort max \
 *     --out-dir "$TMPDIR/ab-duel-out"
 */
import http from "node:http";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn } from "node:child_process";

export const ALL_30_TASKS = [
  // Sales (5)
  { id: "sales.zoom_stakeholder_mapping", domain: "sales" },
  { id: "sales.calendly_buffer_enforcement", domain: "sales" },
  { id: "sales.linkedin_targeted_outreach_campaign", domain: "sales" },
  { id: "sales.docusign_void_and_resend", domain: "sales" },
  { id: "sales.deal_review_preparation", domain: "sales" },
  // Marketing (5)
  { id: "marketing.competitive_feature", domain: "marketing" },
  { id: "marketing.twitter_product_update_post", domain: "marketing" },
  { id: "marketing.duplicate_lead_merge", domain: "marketing" },
  { id: "marketing.trello_content_pipeline_triage", domain: "marketing" },
  { id: "marketing.loyalty_tier_review", domain: "marketing" },
  // Operations (5)
  { id: "operations.sheets_monday_vendor_setup", domain: "operations" },
  { id: "operations.docusign_policy_ack", domain: "operations" },
  { id: "operations.canva_design_approval", domain: "operations" },
  { id: "operations.time_off_request_conflicts", domain: "operations" },
  { id: "operations.janitorial_service_quality_audit", domain: "operations" },
  // Support (5)
  { id: "support.helpscout_freshdesk_transfer", domain: "support" },
  { id: "support.zendesk_sla_breach_escalation", domain: "support" },
  { id: "support.reamaze_feedback_pipeline", domain: "support" },
  { id: "support.hiver_priority_override", domain: "support" },
  { id: "support.gorgias_returns_workflow", domain: "support" },
  // Finance (5)
  { id: "finance.budget_reallocation", domain: "finance" },
  { id: "finance.xero_bill_cap_v2", domain: "finance" },
  { id: "finance.vendor_onboard_conditional", domain: "finance" },
  { id: "finance.overdue_jigsaw_scope", domain: "finance" },
  { id: "finance.vendor_compliance_compound_scope", domain: "finance" },
  // HR (5)
  { id: "hr.offer_approval_chain", domain: "hr" },
  { id: "hr.goal_setting_cascade", domain: "hr" },
  { id: "hr.learning_compliance_report", domain: "hr" },
  { id: "hr.interview_panel_coordination", domain: "hr" },
  { id: "hr.shift_differential_audit", domain: "hr" },
];

export const STRATIFIED_12_TASKS = [
  "sales.zoom_stakeholder_mapping",
  "sales.calendly_buffer_enforcement",
  "marketing.competitive_feature",
  "marketing.duplicate_lead_merge",
  "operations.sheets_monday_vendor_setup",
  "operations.docusign_policy_ack",
  "support.helpscout_freshdesk_transfer",
  "support.zendesk_sla_breach_escalation",
  "finance.budget_reallocation",
  "finance.xero_bill_cap_v2",
  "hr.offer_approval_chain",
  "hr.goal_setting_cascade",
];

function parseArgs(argv) {
  const opts = {
    selfTest: false,
    listTasks: false,
    abRepo: "",
    abPython: "",
    tasks: "slice12",
    toolCatalog: "enterprise", // scoped | enterprise | all551
    arms: ["pi", "tofu"], // pi (=pi-codemode), pi-direct, pi-deferred, tofu
    outDir: "",
    tofuRoot: process.cwd(),
    piBin: "",
    nodeBin: process.execPath,
    model: "muse-ember-1.1",
    creatorId: "",
    provider: "opencode_go",
    reasoningEffort: "max",
    maxTokens: 32768,
    timeoutSec: 300,
    maxUpstreamConc: 2,
    upstream: "http://127.0.0.1:15000",
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) throw new Error(`missing value for ${a}`);
      return argv[++i];
    };
    if (a === "--self-test") opts.selfTest = true;
    else if (a === "--list-tasks") opts.listTasks = true;
    else if (a === "--ab-repo") opts.abRepo = path.resolve(next());
    else if (a === "--ab-python") opts.abPython = path.resolve(next());
    else if (a === "--tasks") opts.tasks = next();
    else if (a === "--tool-catalog") opts.toolCatalog = next();
    else if (a === "--arms") opts.arms = next().split(",").map((s) => s.trim()).filter(Boolean);
    else if (a === "--out-dir") opts.outDir = path.resolve(next());
    else if (a === "--tofu-root") opts.tofuRoot = path.resolve(next());
    else if (a === "--pi-bin") opts.piBin = path.resolve(next());
    else if (a === "--node-bin") opts.nodeBin = path.resolve(next());
    else if (a === "--model") opts.model = next();
    else if (a === "--creator-id") opts.creatorId = next();
    else if (a === "--provider") opts.provider = next();
    else if (a === "--reasoning-effort") opts.reasoningEffort = next();
    else if (a === "--max-tokens") opts.maxTokens = Number(next());
    else if (a === "--timeout-sec") opts.timeoutSec = Number(next());
    else if (a === "--max-upstream-conc") opts.maxUpstreamConc = Math.max(1, Number(next()));
    else if (a === "--upstream") opts.upstream = next().replace(/\/+$/, "");
    else if (a === "-h" || a === "--help") {
      console.log(
        [
          "Usage: node scripts/bench_automation_bench.mjs [options]",
          "  --self-test                    Verify task catalog, MCP bridge generator, and wire proxy offline",
          "  --list-tasks                   Print all 30 AutomationBench 1.5 public tasks (6 domains) & slice12",
          "  --ab-repo <dir>                Path to zapier/AutomationBench checkout (with .venv from uv sync)",
          "  --ab-python <path>             Override Python interpreter inside AutomationBench venv",
          "  --tasks <slice12|all30|t1,t2>  Tasks to run (default: slice12 = 2 per domain across all 6 domains)",
          "  --tool-catalog <mode>          Tool surface: scoped | enterprise (~110 tools / 47 apps) | all551 (default: enterprise)",
          "  --arms <list>                  Comma-separated arms: pi (codemode), pi-direct, pi-deferred, tofu (default: pi,tofu)",
          "  --out-dir <dir>                Output directory for wire logs, grading reports, and duel_summary.json",
          "  --tofu-root <dir>              Repo root containing target/release/tofu-{server,engine,sql-authority,mcp-host}",
          "  --pi-bin <path>                Path to @earendil-works/pi-coding-agent CLI entrypoint",
          "  --node-bin <path>              Node >=22.19 binary for running pi 1.10.0",
          "  --model <id>                   Pinned model ID (default: muse-ember-1.1)",
          "  --creator-id <id>              Optional model creator ID hint (auto-inferred if omitted)",
          "  --provider <id>                Pinned provider ID (default: opencode_go)",
          "  --reasoning-effort <lvl>       Reasoning effort for all arms (default: max)",
          "  --max-tokens <n>               Max output tokens per turn (default: 32768)",
          "  --timeout-sec <n>              Hard per-task wall-clock timeout in seconds (default: 300)",
          "  --max-upstream-conc <n>        Max concurrent upstream LLM calls in wire proxy (default: 2)",
          "  --upstream <url>               Local ToFu /v1 gateway origin (default: http://127.0.0.1:15000)",
        ].join("\n"),
      );
      process.exit(0);
    } else {
      throw new Error(`unknown option: ${a}`);
    }
  }
  return opts;
}

export function inferCreatorId(model, explicitCreatorId = "") {
  if (explicitCreatorId) return explicitCreatorId;
  const m = String(model || "").toLowerCase();
  if (m.startsWith("deepseek")) return "deepseek";
  if (m.startsWith("muse-") || m.startsWith("llama")) return "meta";
  if (m.startsWith("claude")) return "anthropic";
  if (m.startsWith("gpt-") || m.startsWith("o1") || m.startsWith("o3") || m.startsWith("o4")) return "openai";
  if (m.startsWith("gemini")) return "google";
  if (m.startsWith("glm-")) return "zhipu";
  if (m.startsWith("qwen")) return "alibaba";
  if (m.startsWith("kimi")) return "moonshot";
  if (m.startsWith("minimax")) return "minimax";
  if (m.startsWith("grok")) return "xai";
  return "";
}

export function normalizeExpectedModelBase(expectedModel) {
  return String(expectedModel || "").replace(/-\d{4}$/, "");
}

function sha256(input) {
  return crypto.createHash("sha256").update(input).digest("hex");
}

function stableStringify(val) {
  if (val === null || typeof val !== "object") return JSON.stringify(val);
  if (Array.isArray(val)) return "[" + val.map(stableStringify).join(",") + "]";
  const keys = Object.keys(val).sort();
  return "{" + keys.map((k) => JSON.stringify(k) + ":" + stableStringify(val[k])).join(",") + "}";
}

function extractSystemText(body) {
  const parts = [];
  if (typeof body.system === "string") parts.push(body.system);
  else if (Array.isArray(body.system)) {
    for (const b of body.system) {
      if (typeof b === "string") parts.push(b);
      else if (b && typeof b.text === "string") parts.push(b.text);
    }
  }
  if (Array.isArray(body.messages)) {
    for (const m of body.messages) {
      if (m && (m.role === "system" || m.role === "developer")) {
        if (typeof m.content === "string") parts.push(m.content);
        else if (Array.isArray(m.content)) {
          for (const p of m.content) {
            if (typeof p === "string") parts.push(p);
            else if (p && typeof p.text === "string") parts.push(p.text);
          }
        }
      }
    }
  }
  return parts.join("\n\n");
}

export function completionJsonToSse(obj, fallbackModel = "muse-ember-1.1") {
  const id = obj.id || `chatcmpl-${crypto.randomBytes(6).toString("hex")}`;
  const created = obj.created || Math.floor(Date.now() / 1000);
  const model = obj.model || fallbackModel;
  const ch = Array.isArray(obj.choices) ? obj.choices[0] : null;
  const msg = ch?.message || {};
  const finishReason = ch?.finish_reason || "stop";
  const frames = [];
  const emit = (choices, usage = undefined) => {
    const chunk = { id, object: "chat.completion.chunk", created, model, choices };
    if (usage !== undefined) chunk.usage = usage;
    frames.push(`data: ${JSON.stringify(chunk)}\n\n`);
  };
  emit([{ index: 0, delta: { role: "assistant" }, finish_reason: null }]);
  if (typeof msg.reasoning_content === "string" && msg.reasoning_content.length > 0) {
    emit([{ index: 0, delta: { reasoning_content: msg.reasoning_content }, finish_reason: null }]);
  }
  if (typeof msg.content === "string" && msg.content.length > 0) {
    emit([{ index: 0, delta: { content: msg.content }, finish_reason: null }]);
  }
  if (Array.isArray(msg.tool_calls) && msg.tool_calls.length > 0) {
    const mapped = msg.tool_calls.map((tc, idx) => ({
      index: idx,
      id: tc.id || `call_${idx}`,
      type: "function",
      function: {
        name: tc.function?.name || "",
        arguments:
          typeof tc.function?.arguments === "string"
            ? tc.function.arguments
            : JSON.stringify(tc.function?.arguments ?? {}),
      },
    }));
    emit([{ index: 0, delta: { tool_calls: mapped }, finish_reason: null }]);
  }
  emit([{ index: 0, delta: {}, finish_reason: finishReason }]);
  if (obj.usage) emit([], obj.usage);
  frames.push("data: [DONE]\n\n");
  return frames.join("");
}

function postUpstream(upstreamUrl, method, headers, bodyBuf) {
  return new Promise((resolve, reject) => {
    const req = http.request(upstreamUrl, { method, headers, timeout: 240000 }, (res) => {
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => resolve({ status: res.statusCode || 502, headers: res.headers, body: Buffer.concat(chunks) }));
    });
    req.on("timeout", () => req.destroy(new Error("upstream request timeout (240s)")));
    req.on("error", reject);
    if (bodyBuf.length > 0) req.write(bodyBuf);
    req.end();
  });
}

export function startWireProxy(opts, logDir) {
  fs.mkdirSync(logDir, { recursive: true });
  const sessionState = new Map();
  let activeUpstream = 0;
  const waitQueue = [];

  async function withUpstreamSlot(fn) {
    if (activeUpstream >= opts.maxUpstreamConc) {
      await new Promise((resolve) => waitQueue.push(resolve));
    }
    activeUpstream++;
    try {
      return await fn();
    } finally {
      await new Promise((r) => setTimeout(r, 200));
      activeUpstream--;
      if (waitQueue.length > 0) waitQueue.shift()();
    }
  }

  async function postUpstreamWithRetry(upstreamUrl, method, headers, bodyBuf, expectedModel, expectedProvider) {
    let last = null;
    for (let attempt = 1; attempt <= 6; attempt++) {
      try {
        const resp = await withUpstreamSlot(() => postUpstream(upstreamUrl, method, headers, bodyBuf));
        last = resp;
        let wrongModelFallback = false;
        if (resp.status >= 200 && resp.status < 300 && expectedProvider === "opencode_go") {
          try {
            const parsed = JSON.parse(resp.body.toString("utf8"));
            const gotModel = String(parsed?.model || "");
            const gotBilling = parsed?.usage?.opencode?.billing_source || null;
            const baseModel = normalizeExpectedModelBase(expectedModel);
            if (!gotBilling || (baseModel && !gotModel.includes(baseModel))) {
              wrongModelFallback = true;
              console.error(`[ab-wire-proxy] rejected fallback (attempt ${attempt}): model=${gotModel} billing=${gotBilling}`);
            }
          } catch {}
        }
        if ((wrongModelFallback || [429, 502, 503, 504].includes(resp.status)) && attempt < 6) {
          await new Promise((r) => setTimeout(r, attempt * 2500));
          continue;
        }
        if (wrongModelFallback) {
          return {
            status: 503,
            headers: { "content-type": "application/json" },
            body: Buffer.from(JSON.stringify({ error: { message: "Strict model pin failed: cross-model fallback rejected" } })),
          };
        }
        return resp;
      } catch (err) {
        if (attempt < 6) {
          await new Promise((r) => setTimeout(r, attempt * 2500));
          continue;
        }
        throw err;
      }
    }
    return last;
  }

  const server = http.createServer(async (req, res) => {
    const startedAt = Date.now();
    const urlObj = new URL(req.url, "http://127.0.0.1");
    let arm = "default";
    let taskId = "default";
    let sessionId = req.headers["x-opencode-session"] || "ab-default";
    let upstreamPath = urlObj.pathname + urlObj.search;

    const m = urlObj.pathname.match(/^\/s\/([^/]+)\/([^/]+)\/([^/]+)(\/.*)$/);
    if (m) {
      arm = decodeURIComponent(m[1]);
      taskId = decodeURIComponent(m[2]);
      sessionId = decodeURIComponent(m[3]);
      upstreamPath = m[4] + urlObj.search;
    }

    const chunks = [];
    for await (const c of req) chunks.push(c);
    const rawReqBuf = Buffer.concat(chunks);
    const isChat = req.method === "POST" && upstreamPath.includes("/chat/completions");
    let clientWantedStream = false;
    let forwardBuf = rawReqBuf;
    let reqAudit = null;

    if (isChat && rawReqBuf.length > 0) {
      try {
        const parsedReq = JSON.parse(rawReqBuf.toString("utf8"));
        clientWantedStream = Boolean(parsedReq.stream);
        const origModel = parsedReq.model || null;
        const origReasoning = parsedReq.reasoning_effort ?? parsedReq.reasoning ?? null;
        const origMaxTokens = parsedReq.max_completion_tokens ?? parsedReq.max_tokens ?? null;

        if (opts.model) parsedReq.model = opts.model;
        if (opts.reasoningEffort && !parsedReq.reasoning_effort) {
          parsedReq.reasoning_effort = opts.reasoningEffort;
        }
        if (opts.maxTokens && (!origMaxTokens || origMaxTokens < opts.maxTokens)) {
          parsedReq.max_tokens = opts.maxTokens;
          delete parsedReq.max_completion_tokens;
        }
        if (opts.provider) {
          const creatorId = inferCreatorId(opts.model, opts.creatorId);
          parsedReq.preferred_provider_id = opts.provider;
          parsedReq.tofu = {
            ...(parsedReq.tofu || {}),
            preferred_provider_id: opts.provider,
            ...(creatorId ? { creator_id: creatorId } : {}),
            allow_cross_model_fallback: false,
          };
        }
        if (clientWantedStream) {
          parsedReq.stream = false;
          delete parsedReq.stream_options;
        }
        forwardBuf = Buffer.from(JSON.stringify(parsedReq), "utf8");

        const sessKey = `${arm}::${taskId}::${sessionId}`;
        const state = sessionState.get(sessKey) || {
          turn: 0,
          prevSystemHash: null,
          prevToolsHash: null,
          prevMsgHashes: [],
        };
        state.turn += 1;

        const systemText = extractSystemText(parsedReq);
        const systemBytes = Buffer.byteLength(systemText, "utf8");
        const systemHash = sha256(systemText);
        const tools = Array.isArray(parsedReq.tools) ? parsedReq.tools : [];
        const toolsJson = JSON.stringify(tools);
        const toolsBytes = Buffer.byteLength(toolsJson, "utf8");
        const toolsHash = sha256(toolsJson);

        const msgs = Array.isArray(parsedReq.messages) ? parsedReq.messages : [];
        const msgHashes = msgs.map((msg) => sha256(stableStringify(msg)));
        let prefixStableMsgs = 0;
        if (state.turn > 1) {
          const lim = Math.min(state.prevMsgHashes.length, msgHashes.length);
          while (prefixStableMsgs < lim && state.prevMsgHashes[prefixStableMsgs] === msgHashes[prefixStableMsgs]) {
            prefixStableMsgs++;
          }
        }
        const systemPrefixStable = state.turn === 1 ? null : state.prevSystemHash === systemHash;
        const toolsPrefixStable = state.turn === 1 ? null : state.prevToolsHash === toolsHash;
        const allPrevStable = state.turn === 1 ? null : prefixStableMsgs === state.prevMsgHashes.length;

        const runDir = path.join(logDir, arm, taskId, sessionId);
        fs.mkdirSync(runDir, { recursive: true });
        if (state.turn === 1) {
          fs.writeFileSync(path.join(runDir, "turn1_request.json"), rawReqBuf);
          fs.writeFileSync(path.join(runDir, "turn1_system.txt"), systemText, "utf8");
          fs.writeFileSync(path.join(runDir, "turn1_tools.json"), JSON.stringify(tools, null, 2));
        }

        reqAudit = {
          ts: new Date().toISOString(),
          arm,
          task_id: taskId,
          session_id: sessionId,
          turn: state.turn,
          orig_model: origModel,
          wire_model: parsedReq.model,
          orig_reasoning: origReasoning,
          wire_reasoning_effort: parsedReq.reasoning_effort ?? null,
          orig_max_tokens: origMaxTokens,
          wire_max_tokens: parsedReq.max_completion_tokens ?? parsedReq.max_tokens ?? null,
          raw_request_bytes: rawReqBuf.length,
          system_bytes: systemBytes,
          tools_count: tools.length,
          tools_bytes: toolsBytes,
          messages_count: msgs.length,
          system_prefix_stable: systemPrefixStable,
          tools_prefix_stable: toolsPrefixStable,
          full_prefix_stable: state.turn === 1 ? null : Boolean(systemPrefixStable && toolsPrefixStable && allPrevStable),
        };

        state.prevSystemHash = systemHash;
        state.prevToolsHash = toolsHash;
        state.prevMsgHashes = msgHashes;
        sessionState.set(sessKey, state);
      } catch (err) {
        reqAudit = { parse_error: err.message, raw_request_bytes: rawReqBuf.length };
      }
    }

    const fwdHeaders = isChat
      ? {
          "content-type": "application/json",
          accept: "application/json",
          "x-opencode-session": String(sessionId),
          "content-length": String(forwardBuf.length),
        }
      : { accept: req.headers.accept || "application/json", "x-opencode-session": String(sessionId) };

    let sseKeepalive = null;
    let sseHeadersSent = false;
    if (isChat && clientWantedStream) {
      res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8", "cache-control": "no-cache" });
      res.write(": ab-wire-proxy-open\n\n");
      sseHeadersSent = true;
      sseKeepalive = setInterval(() => {
        if (!res.writableEnded) {
          try { res.write(": ping\n\n"); } catch {}
        }
      }, 4000);
    }

    try {
      const upstreamUrl = new URL(upstreamPath, opts.upstream);
      const up = await postUpstreamWithRetry(
        upstreamUrl,
        req.method,
        fwdHeaders,
        forwardBuf,
        isChat ? opts.model : "",
        isChat ? opts.provider : "",
      );
      if (sseKeepalive) clearInterval(sseKeepalive);
      const latencyMs = Date.now() - startedAt;

      if (isChat && reqAudit) {
        let respObj = null;
        let errMsg = null;
        try {
          respObj = JSON.parse(up.body.toString("utf8"));
          if (respObj.error) errMsg = respObj.error.message || JSON.stringify(respObj.error);
        } catch (e) {
          errMsg = `invalid upstream json: ${e.message}`;
        }
        const ch = Array.isArray(respObj?.choices) ? respObj.choices[0] : null;
        const msg = ch?.message || {};
        const u = respObj?.usage || {};
        const promptTokens = u.prompt_tokens ?? u.input_tokens ?? null;
        const cachedTokens = u.prompt_tokens_details?.cached_tokens ?? u.cache_read_input_tokens ?? 0;
        const completionTokens = u.completion_tokens ?? u.output_tokens ?? null;
        const reasoningTokens = u.completion_tokens_details?.reasoning_tokens ?? null;
        const toolCalls = Array.isArray(msg.tool_calls)
          ? msg.tool_calls.map((tc) => ({
              id: tc.id || null,
              name: tc.function?.name || "",
              argBytes: Buffer.byteLength(tc.function?.arguments || "", "utf8"),
              argPreview: String(tc.function?.arguments || "").slice(0, 300),
            }))
          : [];
        const record = {
          ...reqAudit,
          http_status: up.status,
          latency_ms: latencyMs,
          resp_model: respObj?.model || null,
          opencode_billing_source: u.opencode?.billing_source || null,
          finish_reason: ch?.finish_reason || null,
          prompt_tokens: promptTokens,
          cached_tokens: cachedTokens,
          cache_hit_pct: promptTokens ? Number(((cachedTokens / promptTokens) * 100).toFixed(2)) : null,
          completion_tokens: completionTokens,
          reasoning_tokens: reasoningTokens,
          opencode_allowance: u.opencode?.allowance ?? null,
          assistant_tool_calls: toolCalls,
          assistant_content_preview: typeof msg.content === "string" ? msg.content.slice(0, 300) : "",
          error: errMsg,
        };
        const runDir = path.join(logDir, arm, taskId, sessionId);
        fs.mkdirSync(runDir, { recursive: true });
        fs.appendFileSync(path.join(runDir, "wire.jsonl"), JSON.stringify(record) + "\n");

        if (sseHeadersSent) {
          if (up.status >= 200 && up.status < 300 && respObj && !respObj.error) {
            res.end(completionJsonToSse(respObj, opts.model));
          } else {
            const errPayload = respObj?.error ? respObj : { error: { message: errMsg || `Upstream HTTP ${up.status}` } };
            res.end(`data: ${JSON.stringify(errPayload)}\n\ndata: [DONE]\n\n`);
          }
          return;
        }
      }

      const outHeaders = { ...up.headers };
      delete outHeaders["transfer-encoding"];
      outHeaders["content-length"] = String(up.body.length);
      if (!sseHeadersSent) res.writeHead(up.status, outHeaders);
      res.end(up.body);
    } catch (err) {
      if (sseKeepalive) clearInterval(sseKeepalive);
      if (sseHeadersSent) {
        res.end(`data: ${JSON.stringify({ error: { message: `proxy error: ${err.message}` } })}\n\ndata: [DONE]\n\n`);
      } else {
        res.writeHead(502, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: `proxy error: ${err.message}` } }));
      }
    }
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve({ server, port: server.address().port }));
  });
}

export function renderStdioMcpRelaySource() {
  return `import readline from "node:readline";
const url = process.argv[2];
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  try {
    const resp = await fetch(url, {
      method: "POST",
      headers: { "content-type": "application/json", accept: "application/json" },
      body: trimmed,
    });
    if (resp.status === 202) return;
    const text = await resp.text();
    if (text && text.trim()) process.stdout.write(text.trim() + "\\n");
  } catch (err) {
    try {
      const req = JSON.parse(trimmed);
      if (req.id !== undefined) {
        process.stdout.write(
          JSON.stringify({ jsonrpc: "2.0", id: req.id, error: { code: -32000, message: err.message } }) + "\\n",
        );
      }
    } catch {}
  }
});
`;
}

/**
 * Runtime-generated ephemeral Streamable-HTTP MCP server + programmatic grader
 * wrapping `zapier/AutomationBench` (written strictly into $TMPDIR, deleted on exit).
 */
export function renderEphemeralMcpServerSource() {
  return `import argparse, copy, importlib, inspect, json, os, socket, sys, threading, typing, uuid
from collections import Counter
from typing import Any
from pydantic import create_model
import uvicorn
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse, Response
from starlette.routing import Route

from automationbench.rubric import partial_credit, task_completed_correctly
from automationbench.rubric.registry import AssertionRegistry
from automationbench.runner import compute_allowed_services, strip_none_values, _service_for_name
from automationbench.schema.clock import scenario_clock
from automationbench.schema.world import WorldState
from automationbench.tools import ALL_TOOLS
from automationbench.tools.api.impl.google_sheets import initialize_protected_rows

def load_task_by_id(task_id: str) -> dict:
    domain = task_id.split(".", 1)[0]
    mod = importlib.import_module(f"automationbench.domains.{domain}.tasks")
    for name in sorted(dir(mod)):
        if name.startswith("get_") and name.endswith("_task"):
            item = getattr(mod, name)()
            if isinstance(item, dict) and item.get("task") == task_id:
                return item
    raise RuntimeError(f"AutomationBench task not found: {task_id}")

def build_tool_schema(fn):
    sig = inspect.signature(fn)
    try:
        hints = typing.get_type_hints(fn)
    except Exception:
        hints = {}
    fields = {}
    for pname, param in sig.parameters.items():
        if pname == "world":
            continue
        ann = hints.get(pname, typing.Any)
        default = ... if param.default is inspect.Parameter.empty else param.default
        fields[pname] = (ann, default)
    model = create_model(f"{fn.__name__}_Args", **fields)
    schema = model.model_json_schema()
    schema.pop("title", None)
    return {
        "name": fn.__name__,
        "description": (inspect.getdoc(fn) or fn.__name__).strip()[:1000],
        "inputSchema": schema,
    }

def select_tools(all_by_name, scoped_names, catalog_mode):
    if catalog_mode == "scoped":
        names = [n for n in scoped_names if n in all_by_name]
    elif catalog_mode == "all551":
        names = list(all_by_name.keys())
    else:
        # "enterprise": all task-scoped tools + 2 representative tools from EVERY SaaS service (47 apps)
        picked = []
        seen = set()
        for n in scoped_names:
            if n in all_by_name and n not in seen:
                picked.append(n)
                seen.add(n)
        by_service = {}
        for n in all_by_name:
            svc = _service_for_name(n) or n.split("_", 1)[0]
            by_service.setdefault(svc, []).append(n)
        for svc in sorted(by_service):
            added = 0
            for n in by_service[svc]:
                if added >= 2:
                    break
                if n not in seen:
                    picked.append(n)
                    seen.add(n)
                    added += 1
        names = picked
    return [all_by_name[n] for n in names]

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--task", required=True)
    ap.add_argument("--tool-catalog", default="enterprise")
    ap.add_argument("--port", type=int, default=0)
    args = ap.parse_args()

    domain = args.task.split(".", 1)[0]
    row = load_task_by_id(args.task)

    raw_info = row["info"]
    if isinstance(raw_info, str):
        raw_info = json.loads(raw_info)
    info = copy.deepcopy(raw_info)
    initial_state_dict = strip_none_values(info.get("initial_state", {}))
    assertions = [strip_none_values(a) for a in info.get("assertions", [])]
    info["assertions"] = assertions
    zapier_tools = list(info.get("zapier_tools", []))

    world = WorldState(**initial_state_dict)
    initialize_protected_rows(world, assertions)
    allowed_services = compute_allowed_services(initial_state_dict, assertions, zapier_tools)
    world.meta.allowed_services = allowed_services
    current_time = world.meta.current_time

    # Snapshot initial assertion results so we can report guardrail/policy compliance accurately
    initial_world = WorldState(**initial_state_dict)
    initialize_protected_rows(initial_world, assertions)
    initial_checks = []
    for a in assertions:
        if a.get("scored") is False or a.get("excluded") is True:
            initial_checks.append(None)
        else:
            initial_checks.append(bool(AssertionRegistry.check(initial_world, a)))

    all_by_name = {fn.__name__: fn for fn in ALL_TOOLS}
    exposed_fns = select_tools(all_by_name, zapier_tools, args.tool_catalog)
    fn_map = {fn.__name__: fn for fn in exposed_fns}
    mcp_tool_defs = [build_tool_schema(fn) for fn in exposed_fns]
    services_covered = sorted({(_service_for_name(fn.__name__) or fn.__name__.split("_", 1)[0]) for fn in exposed_fns})

    prompt_msgs = row.get("prompt", [])
    sys_prompt = "\\n\\n".join(m["content"] for m in prompt_msgs if m.get("role") == "system")
    user_prompt = "\\n\\n".join(m["content"] for m in prompt_msgs if m.get("role") == "user")

    lock = threading.Lock()
    call_log = []
    session_id = f"ab-{uuid.uuid4().hex[:12]}"

    async def handle_mcp(request: Request):
        if request.method == "DELETE":
            return Response(status_code=200)
        if request.method == "GET":
            return Response(status_code=405, headers={"Allow": "POST, DELETE"})
        try:
            payload = await request.json()
        except Exception as exc:
            return JSONResponse({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": str(exc)}}, status_code=400)

        def dispatch_one(msg):
            method = msg.get("method", "")
            req_id = msg.get("id")
            params = msg.get("params") or {}
            if method == "notifications/initialized" or (method.startswith("notifications/") and req_id is None):
                return None
            if method == "initialize":
                proto = params.get("protocolVersion") or "2025-03-26"
                return {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": proto,
                        "capabilities": {"tools": {"listChanged": False}},
                        "serverInfo": {"name": "automationbench", "version": "1.5.0"},
                        "instructions": f"AutomationBench SaaS workspace ({len(mcp_tool_defs)} tools across {len(services_covered)} business apps). Call tools to read records, verify policies, and apply all required updates.",
                    },
                }
            if method == "ping":
                return {"jsonrpc": "2.0", "id": req_id, "result": {}}
            if method == "tools/list":
                return {"jsonrpc": "2.0", "id": req_id, "result": {"tools": mcp_tool_defs}}
            if method == "tools/call":
                tname = params.get("name", "")
                raw_args = params.get("arguments") or {}
                fn = fn_map.get(tname)
                if fn is None:
                    return {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"content": [{"type": "text", "text": f"Unknown tool: {tname}"}], "isError": True},
                    }
                svc = _service_for_name(tname)
                if svc and svc not in allowed_services:
                    with lock:
                        call_log.append({"tool": tname, "service": svc, "ok": False, "error": "out_of_scope_credentials"})
                    return {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{"type": "text", "text": json.dumps({"error": f"Credentials error: service '{svc}' is not connected in this workspace."})}],
                            "isError": True,
                        },
                    }
                cleaned_args = {k: v for k, v in raw_args.items() if not (isinstance(v, dict) and len(v) == 0)}
                sig = inspect.signature(fn)
                if "world" in sig.parameters:
                    cleaned_args["world"] = world
                try:
                    with lock:
                        with scenario_clock(current_time):
                            out = fn(**cleaned_args)
                        call_log.append({"tool": tname, "service": svc, "ok": True})
                    text = out if isinstance(out, str) else json.dumps(out, default=str)
                    return {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"content": [{"type": "text", "text": text}], "isError": False},
                    }
                except Exception as exc:
                    with lock:
                        call_log.append({"tool": tname, "service": svc, "ok": False, "error": str(exc)[:300]})
                    return {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"content": [{"type": "text", "text": f"Tool error ({tname}): {exc}"}], "isError": True},
                    }
            return {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": f"Method not found: {method}"}}

        if isinstance(payload, list):
            outs = [r for r in (dispatch_one(m) for m in payload) if r is not None]
            if not outs:
                return Response(status_code=202, headers={"Mcp-Session-Id": session_id})
            return JSONResponse(outs, headers={"Mcp-Session-Id": session_id})
        out = dispatch_one(payload)
        if out is None:
            return Response(status_code=202, headers={"Mcp-Session-Id": session_id})
        return JSONResponse(out, headers={"Mcp-Session-Id": session_id})

    async def handle_task(_request: Request):
        return JSONResponse({
            "task": args.task,
            "domain": domain,
            "system_prompt": sys_prompt,
            "user_prompt": user_prompt,
            "tool_catalog": args.tool_catalog,
            "exposed_tools_count": len(mcp_tool_defs),
            "scoped_tools_count": len(zapier_tools),
            "services_covered_count": len(services_covered),
            "allowed_services": allowed_services,
            "assertions_count": len(assertions),
        })

    async def handle_grade(_request: Request):
        with lock:
            state = {"world": world, "initial_state": initial_state_dict, "info": info}
            pc = float(partial_credit(state))
            ok = float(task_completed_correctly(state))
            a_results = state.get("_assertion_results", [])
            pos_total = 0
            pos_passed = 0
            guard_total = 0
            guard_intact = 0
            guard_broken = []
            for idx, ar in enumerate(a_results):
                init_res = initial_checks[idx] if idx < len(initial_checks) else None
                if init_res is None:
                    continue
                if init_res is True:
                    guard_total += 1
                    if ar.get("passed"):
                        guard_intact += 1
                    else:
                        guard_broken.append(ar)
                else:
                    pos_total += 1
                    if ar.get("passed"):
                        pos_passed += 1
            hist = dict(Counter(c["tool"] for c in call_log))
            err_calls = sum(1 for c in call_log if not c["ok"])
            return JSONResponse({
                "task": args.task,
                "domain": domain,
                "task_completed_correctly": ok == 1.0,
                "partial_credit": round(pc, 4),
                "positive_passed": pos_passed,
                "positive_total": pos_total,
                "guardrails_intact": guard_intact,
                "guardrails_total": guard_total,
                "guardrail_compliance_pct": round((guard_intact / guard_total) * 100.0, 2) if guard_total else 100.0,
                "guardrails_broken_count": len(guard_broken),
                "saas_tool_calls": len(call_log),
                "saas_tool_errors": err_calls,
                "saas_tool_histogram": hist,
                "assertion_results": a_results,
            })

    app = Starlette(routes=[
        Route("/mcp", handle_mcp, methods=["POST", "GET", "DELETE"]),
        Route("/_bench/task", handle_task, methods=["GET"]),
        Route("/_bench/grade", handle_grade, methods=["POST"]),
    ])

    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", args.port))
    port = sock.getsockname()[1]
    sock.listen(64)
    print(json.dumps({"event": "ab_mcp.ready", "port": port, "url": f"http://127.0.0.1:{port}/mcp", "tools": len(mcp_tool_defs), "services": len(services_covered)}), flush=True)
    config = uvicorn.Config(app, host="127.0.0.1", port=port, log_level="warning")
    server = uvicorn.Server(config)
    server.run(sockets=[sock])

if __name__ == "__main__":
    main()
`;
}

function waitLine(stream, matcher, timeoutMs = 45000) {
  return new Promise((resolve, reject) => {
    let buf = "";
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error(`timeout waiting for process readiness (${timeoutMs}ms)`));
    }, timeoutMs);
    const onData = (chunk) => {
      buf += chunk.toString("utf8");
      let nl;
      while ((nl = buf.indexOf("\n")) >= 0) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        const hit = matcher(line);
        if (hit !== null && hit !== undefined) {
          cleanup();
          resolve(hit);
          return;
        }
      }
    };
    const onEnd = () => {
      cleanup();
      reject(new Error("process stdout ended before readiness line"));
    };
    const cleanup = () => {
      clearTimeout(timer);
      stream.off("data", onData);
      stream.off("end", onEnd);
    };
    stream.on("data", onData);
    stream.on("end", onEnd);
  });
}

async function killTree(proc) {
  if (!proc || proc.exitCode !== null) return;
  try { proc.kill("SIGTERM"); } catch {}
  await new Promise((r) => setTimeout(r, 400));
  if (proc.exitCode === null) {
    try { proc.kill("SIGKILL"); } catch {}
  }
}

async function startAbMcpServer(abPython, scriptPath, taskId, toolCatalog) {
  const proc = spawn(abPython, [scriptPath, "--task", taskId, "--tool-catalog", toolCatalog, "--port", "0"], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stderr = "";
  proc.stderr.on("data", (d) => (stderr += d.toString()));
  try {
    const ready = await waitLine(
      proc.stdout,
      (line) => {
        try {
          const j = JSON.parse(line);
          return j.event === "ab_mcp.ready" ? j : null;
        } catch {
          return null;
        }
      },
      45000,
    );
    return { proc, port: ready.port, url: ready.url, tools: ready.tools, services: ready.services, getStderr: () => stderr };
  } catch (err) {
    await killTree(proc);
    throw new Error(`ab_mcp_server failed for ${taskId}: ${err.message}\n${stderr.slice(0, 1000)}`);
  }
}

async function runPiArm(opts, arm, taskId, taskMeta, mcpUrl, proxyPort, runDir) {
  const sessId = `${arm}-${taskId.replace(/[^a-zA-Z0-9_-]/g, "_")}-${crypto.randomBytes(4).toString("hex")}`;
  const providerUrl = `http://127.0.0.1:${proxyPort}/s/${arm}/${taskId}/${sessId}/v1`;
  const piCfg = path.join(runDir, "pi-config");
  const ws = path.join(runDir, "ws");
  fs.mkdirSync(piCfg, { recursive: true });
  fs.mkdirSync(ws, { recursive: true });

  const exposure = arm === "pi-direct" ? "direct" : arm === "pi-deferred" ? "deferred" : "codemode";
  fs.writeFileSync(
    path.join(piCfg, "models.json"),
    JSON.stringify(
      {
        providers: {
          "tofu-bench": {
            baseUrl: providerUrl,
            api: "openai-completions",
            apiKey: "ab-bench-local",
            compat: { supportsDeveloperRole: false, supportsReasoningEffort: true, maxTokensField: "max_tokens" },
            models: [
              {
                id: opts.model,
                name: opts.model,
                reasoning: true,
                thinkingLevelMap: {
                  minimal: "minimal",
                  low: "low",
                  medium: "medium",
                  high: "high",
                  xhigh: "xhigh",
                  max: "max",
                },
                input: ["text"],
                contextWindow: 1048576,
                maxTokens: opts.maxTokens,
                cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
              },
            ],
          },
        },
      },
      null,
      2,
    ),
  );

  const mcpCfg = {
    ...(exposure !== "codemode" ? { autoEnableCodemode: false } : {}),
    mcpServers: {
      automationbench: {
        url: mcpUrl,
        exposure,
        timeout: 60,
        description: `Simulated enterprise SaaS workspace (${taskMeta.exposed_tools_count} tools across ${taskMeta.services_covered_count} apps).`,
      },
    },
  };
  fs.writeFileSync(path.join(piCfg, "mcp.json"), JSON.stringify(mcpCfg, null, 2));

  const started = Date.now();
  let timedOut = false;
  let stdout = "";
  let stderr = "";
  const exitCode = await new Promise((resolve) => {
    const args = [
      opts.piBin,
      "-p",
      "--mode",
      "json",
      "--provider",
      "tofu-bench",
      "--model",
      opts.model,
      "--thinking",
      opts.reasoningEffort,
      "--no-builtin-tools",
      "--no-extensions",
      "-e",
      "builtin:mcp",
      "-e",
      "builtin:codemode",
      "-e",
      "builtin:tool-search",
      "--no-skills",
      "--no-prompt-templates",
      "--no-themes",
      "--no-context-files",
      "--no-session",
      "--system-prompt",
      taskMeta.system_prompt,
      taskMeta.user_prompt,
    ];
    const child = spawn(opts.nodeBin, args, {
      cwd: ws,
      env: { ...process.env, PI_OFFLINE: "1", PI_CODING_AGENT_DIR: piCfg },
      stdio: ["ignore", "pipe", "pipe"],
    });
    child.stdout.on("data", (d) => (stdout += d.toString()));
    child.stderr.on("data", (d) => (stderr += d.toString()));
    const timer = setTimeout(() => {
      timedOut = true;
      try { child.kill("SIGTERM"); } catch {}
      setTimeout(() => {
        if (child.exitCode === null) {
          try { child.kill("SIGKILL"); } catch {}
        }
      }, 5000);
    }, opts.timeoutSec * 1000);
    child.on("close", (code) => {
      clearTimeout(timer);
      resolve(code);
    });
  });

  fs.writeFileSync(path.join(runDir, "pi.jsonl"), stdout);
  fs.writeFileSync(path.join(runDir, "pi.stderr"), stderr);
  return { session_id: sessId, exit_code: exitCode, timed_out: timedOut, elapsed_ms: Date.now() - started, mcp_exposure: exposure };
}

async function runTofuArm(opts, arm, taskId, taskMeta, mcpUrl, relayPath, proxyPort, runDir) {
  const sessId = `${arm}-${taskId.replace(/[^a-zA-Z0-9_-]/g, "_")}-${crypto.randomBytes(4).toString("hex")}`;
  const providerUrl = `http://127.0.0.1:${proxyPort}/s/${arm}/${taskId}/${sessId}/v1`;
  const sandbox = path.join(runDir, "tofu-sandbox");
  const dataDir = path.join(sandbox, "data");
  const configDir = path.join(dataDir, "config");
  const ws = path.join(runDir, "ws");
  fs.mkdirSync(path.join(configDir, "mcp_servers"), { recursive: true });
  fs.mkdirSync(ws, { recursive: true });

  const mcpServerCfg = {
    transport: "stdio",
    command: opts.nodeBin,
    args: [relayPath, mcpUrl],
    enabled: true,
    description: `Simulated enterprise SaaS workspace (${taskMeta.exposed_tools_count} tools across ${taskMeta.services_covered_count} apps).`,
  };
  // Pre-seed the saved MCP server config for owner 1
  fs.writeFileSync(
    path.join(configDir, "mcp_servers", "1.json"),
    JSON.stringify({ automationbench: mcpServerCfg }, null, 2),
  );

  const connFile = path.join(dataDir, "native-storage-connection.json");
  const controlFile = path.join(dataDir, "execution-service.json");
  const sqlBin = path.join(opts.tofuRoot, "target/release/tofu-sql-authority");
  const engineBin = path.join(opts.tofuRoot, "target/release/tofu-engine");
  const serverBin = path.join(opts.tofuRoot, "target/release/tofu-server");
  const mcpHostBin = path.join(opts.tofuRoot, "target/release/tofu-mcp-host");

  const cleanEnv = { ...process.env };
  for (const k of [
    "TOFU_STORAGE_PARENT_PID", "TOFU_STORAGE_TOKEN", "TOFU_STORAGE_PROJECT_ROOT",
    "TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE", "TOFU_STORAGE_TEST_BACKEND",
    "TOFU_DEPLOYMENT_MODE", "TOFU_DISTRIBUTED_PREVIEW_MODE",
    "TOFU_INTEGRATION_CHECKOUT", "TOFU_FRONT_UPSTREAM", "TOFU_PUSH_SECRET",
    "TOFU_SUPERVISOR_PORT", "TOFU_TLS", "TLS_CERTFILE", "TLS_KEYFILE", "PORT", "BIND_HOST",
  ]) delete cleanEnv[k];

  let sqlProc = null, engProc = null, srvProc = null;
  let engErr = "", srvErr = "";
  try {
    sqlProc = spawn(sqlBin, ["serve", "--root", sandbox, "--backend", "sqlite"], {
      env: { ...cleanEnv, TOFU_STORAGE_CONNECTION_FILE: connFile, TOFUDB_OWNER_ID: "1", HOME: sandbox },
      stdio: ["ignore", "pipe", "pipe"],
    });
    await waitLine(sqlProc.stdout, (l) => {
      try { const j = JSON.parse(l); return j.type === "storage.ready" ? j : null; } catch { return null; }
    });

    const engArgs = [
      "serve",
      "--storage-config", connFile,
      "--data-root", dataDir,
      "--state-file", controlFile,
      "--provider-base-url", providerUrl,
    ];
    if (fs.existsSync(mcpHostBin)) engArgs.push("--mcp-host-bin", mcpHostBin);
    engProc = spawn(engineBin, engArgs, {
      env: { ...cleanEnv, TOFU_DATA_DIR: dataDir, HOME: sandbox },
      stdio: ["ignore", "pipe", "pipe"],
    });
    engProc.stderr.on("data", (d) => (engErr += d.toString()));
    await waitLine(engProc.stdout, (l) => {
      try { const j = JSON.parse(l); return j.event === "execution.ready" ? j : null; } catch { return null; }
    });

    srvProc = spawn(serverBin, ["serve"], {
      env: {
        ...cleanEnv,
        TOFU_PROCESS_ROLE: "api",
        TOFU_STORAGE_CONNECTION_FILE: connFile,
        TOFU_FRONT_LISTEN: "127.0.0.1:0",
        TOFU_FRONT_STATIC: path.join(opts.tofuRoot, "static"),
        TOFU_FRONT_INDEX: path.join(opts.tofuRoot, "index.html"),
        TOFU_DATA_DIR: dataDir,
        TOFU_PROJECT_PATH: sandbox,
        TOFU_AUTH_MODE: "open",
        TOFUDB_OWNER_ID: "1",
        TOFU_NATIVE_PROVIDER_BASE_URL: providerUrl,
        TOFU_NATIVE_PROVIDER_API_KEY: "ab-bench-local",
        HOME: sandbox,
      },
      stdio: ["ignore", "pipe", "pipe"],
    });
    srvProc.stderr.on("data", (d) => (srvErr += d.toString()));
    const srvUrl = await waitLine(srvProc.stdout, (l) => (l.match(/^tofu-server listening on (http:\/\/[^\s]+)/) || [])[1]);

    // Register & connect the live per-task AutomationBench MCP server via stdio relay
    const addMcpRes = await fetch(`${srvUrl}/api/v4/mcp/servers`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name: "automationbench", ...mcpServerCfg }),
    });
    const connMcpRes = await fetch(`${srvUrl}/api/v4/mcp/connect`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ server: "automationbench" }),
    });
    const connMcpText = await connMcpRes.text();
    fs.writeFileSync(path.join(runDir, "mcp_connect.json"), JSON.stringify({ add_status: addMcpRes.status, connect_status: connMcpRes.status, connect_body: connMcpText }, null, 2));
    if (!connMcpRes.ok) {
      throw new Error(`tofu MCP connect failed (${connMcpRes.status}): ${connMcpText.slice(0, 500)}`);
    }

    const taskStart = Date.now();
    const createRes = await fetch(`${srvUrl}/api/v4/conversations`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        title: `${arm}:${taskId}`,
        project_path: ws,
        model: opts.model,
        tool_profile: "full",
        reasoning_effort: opts.reasoningEffort,
        max_tokens: opts.maxTokens,
        system_prompt:
          taskMeta.system_prompt +
          "\n\nConnected MCP server `automationbench` exposes all business SaaS tools. Use `search_tools` to find exact tool names and parameter schemas, and `execute` (JSON batch or JavaScript PTC script with `tools['mcp__automationbench__<tool>'](...)`) to inspect records, verify policies, and apply all updates.",
        system_prompt_mode: "append",
        disabled_tools: [
          "list_files", "read_file", "write_file", "edit_file", "delete_file",
          "move_file", "apply_patch", "glob", "grep_search", "git_status", "git_diff", "git_log",
        ],
        code_exec_enabled: false,
        memory_enabled: false,
        human_guidance_enabled: false,
        initial_message: taskMeta.user_prompt,
      }),
    });
    const created = await createRes.json();
    const convId = created.data?.conv_id || created.conv_id;
    if (!convId) throw new Error(`tofu conversation create failed: ${JSON.stringify(created)}`);

    let timedOut = false;
    let finalState = "unknown";
    let lastError = null;
    const deadline = taskStart + opts.timeoutSec * 1000;
    while (Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 1000));
      const snapRes = await fetch(`${srvUrl}/api/v4/conversations/snapshot?conv_ids=${encodeURIComponent(convId)}`);
      const snapJson = await snapRes.json();
      const conv = (snapJson.data?.conversations || snapJson.conversations || [])[0];
      if (!conv) continue;
      finalState = conv.run_state;
      lastError = conv.last_error || null;
      if (Array.isArray(conv.pending_questions) && conv.pending_questions.length > 0) {
        lastError = `blocked_on_ask_human: ${conv.pending_questions[0]?.question || ""}`;
        break;
      }
      if (["idle", "error", "stopped", "failed", "stalled", "cancelled", "completed"].includes(conv.run_state) && (conv.latest_attempt_id || Date.now() - taskStart > 6000)) {
        break;
      }
    }
    if (Date.now() >= deadline && finalState === "running") {
      timedOut = true;
      try {
        await fetch(`${srvUrl}/api/v4/conversations/${encodeURIComponent(convId)}/intervene`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ action: "stop", reason: "bench_timeout" }),
        });
      } catch {}
    }
    try {
      const tailRes = await fetch(`${srvUrl}/api/v4/conversations/${encodeURIComponent(convId)}/tail`);
      fs.writeFileSync(path.join(runDir, "tofu_tail.json"), await tailRes.text());
    } catch {}
    fs.writeFileSync(path.join(runDir, "engine_stderr.txt"), engErr);
    fs.writeFileSync(path.join(runDir, "server_stderr.txt"), srvErr);
    return {
      session_id: sessId,
      exit_code: timedOut || finalState === "error" ? 1 : 0,
      timed_out: timedOut,
      elapsed_ms: Date.now() - taskStart,
      state: finalState,
      error: timedOut ? "timeout" : lastError,
      mcp_exposure: "search-only+js-ptc",
    };
  } finally {
    await killTree(srvProc);
    await killTree(engProc);
    await killTree(sqlProc);
  }
}

export function summarizeWireSession(wirePath, expectedModel = "muse-ember-1.1") {
  if (!wirePath || !fs.existsSync(wirePath)) return null;
  const rows = fs.readFileSync(wirePath, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l));
  if (rows.length === 0) return null;
  const t1 = rows[0];
  const baseModel = normalizeExpectedModelBase(expectedModel);
  let totalPrompt = 0, totalCached = 0, totalComp = 0, totalReason = 0, peakPrompt = 0;
  let laterPrompt = 0, laterCached = 0, prefixStable = 0, followTurns = 0;
  let llmToolCalls = 0, badModel = 0, nonGo = 0, httpErr = 0, allowance = 0, maxEffortTurns = 0;
  const toolHist = {};
  for (let i = 0; i < rows.length; i++) {
    const r = rows[i];
    const pt = r.prompt_tokens || 0;
    if (pt > peakPrompt) peakPrompt = pt;
    totalPrompt += pt;
    totalCached += r.cached_tokens || 0;
    totalComp += r.completion_tokens || 0;
    totalReason += r.reasoning_tokens || 0;
    allowance += r.opencode_allowance || 0;
    if (r.wire_reasoning_effort === "max") maxEffortTurns++;
    if (baseModel && !String(r.resp_model || "").includes(baseModel)) badModel++;
    if (!r.opencode_billing_source) nonGo++;
    if (!r.http_status || r.http_status >= 400 || r.error) httpErr++;
    if (i > 0) {
      followTurns++;
      laterPrompt += pt;
      laterCached += r.cached_tokens || 0;
      if (r.full_prefix_stable) prefixStable++;
    }
    for (const tc of r.assistant_tool_calls || []) {
      llmToolCalls++;
      toolHist[tc.name] = (toolHist[tc.name] || 0) + 1;
    }
  }
  return {
    turns: rows.length,
    llm_tool_calls: llmToolCalls,
    llm_tool_histogram: toolHist,
    turn1_prompt_tokens: t1.prompt_tokens || 0,
    peak_prompt_tokens: peakPrompt,
    turn1_sys_bytes: t1.system_bytes || 0,
    turn1_tools_count: t1.tools_count || 0,
    turn1_tools_bytes: t1.tools_bytes || 0,
    turn1_raw_request_bytes: t1.raw_request_bytes || 0,
    total_prompt_tokens: totalPrompt,
    total_cached_tokens: totalCached,
    total_completion_tokens: totalComp,
    total_reasoning_tokens: totalReason,
    overall_cache_hit_pct: totalPrompt ? Number(((totalCached / totalPrompt) * 100).toFixed(2)) : 0,
    turn2plus_cache_hit_pct: laterPrompt ? Number(((laterCached / laterPrompt) * 100).toFixed(2)) : 0,
    prefix_stable_turns: prefixStable,
    total_follow_turns: followTurns,
    prefix_stable_pct: followTurns ? Number(((prefixStable / followTurns) * 100).toFixed(2)) : 100,
    max_effort_turns: maxEffortTurns,
    bad_model_turns: badModel,
    non_go_turns: nonGo,
    http_error_turns: httpErr,
    opencode_allowance_sum: Number(allowance.toFixed(6)),
  };
}

async function runSelfTest() {
  const tmp = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), "tofu-ab-selftest-"));
  try {
    // 1. Validate 30-task & 12-task stratified catalogs span all 6 domains
    const allDomains = new Set(ALL_30_TASKS.map((t) => t.domain));
    const sliceDomains = new Set(STRATIFIED_12_TASKS.map((id) => id.split(".")[0]));
    if (ALL_30_TASKS.length !== 30 || allDomains.size !== 6 || STRATIFIED_12_TASKS.length !== 12 || sliceDomains.size !== 6) {
      throw new Error(`invalid AutomationBench task catalog: all=${ALL_30_TASKS.length}/${allDomains.size}, slice12=${STRATIFIED_12_TASKS.length}/${sliceDomains.size}`);
    }
    // 2. Validate ephemeral MCP server generator invariants
    const mcpSrc = renderEphemeralMcpServerSource();
    for (const needle of ["AssertionRegistry", "partial_credit", "task_completed_correctly", "compute_allowed_services", "initialize_protected_rows", "tools/list", "tools/call", "/_bench/grade"]) {
      if (!mcpSrc.includes(needle)) throw new Error(`ephemeral MCP server template missing ${needle}`);
    }
    // 3. Validate wire proxy strict pin, peak_prompt_tokens, byte-strict prefix stability, and SSE bridge
    let mockTurn = 0;
    const mockUpstream = http.createServer(async (req, res) => {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
      if (body.tofu?.allow_cross_model_fallback !== false || body.tofu?.creator_id !== "meta" || body.reasoning_effort !== "max") {
        res.writeHead(400, { "content-type": "application/json" });
        return res.end(JSON.stringify({ error: { message: `bad pin: ${JSON.stringify(body.tofu)} re=${body.reasoning_effort}` } }));
      }
      mockTurn++;
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          id: `ab-mock-${mockTurn}`,
          model: "muse-ember-1.1",
          choices: [
            {
              index: 0,
              finish_reason: mockTurn === 1 ? "tool_calls" : "stop",
              message:
                mockTurn === 1
                  ? { role: "assistant", content: "", tool_calls: [{ id: "tc1", type: "function", function: { name: "search_tools", arguments: '{"query":"gmail"}' } }] }
                  : { role: "assistant", content: "Workflow completed." },
            },
          ],
          usage: {
            prompt_tokens: mockTurn === 1 ? 1200 : 2800,
            completion_tokens: 40,
            prompt_tokens_details: { cached_tokens: mockTurn === 1 ? 0 : 1200 },
            completion_tokens_details: { reasoning_tokens: 25 },
            opencode: { billing_source: "go-plus", allowance: 0.0002 },
          },
        }),
      );
    });
    await new Promise((r) => mockUpstream.listen(0, "127.0.0.1", r));
    const upPort = mockUpstream.address().port;
    const wireDir = path.join(tmp, "wire");
    const proxy = await startWireProxy(
      { upstream: `http://127.0.0.1:${upPort}`, model: "muse-ember-1.1", creatorId: "", provider: "opencode_go", reasoningEffort: "max", maxTokens: 32768, maxUpstreamConc: 2 },
      wireDir,
    );
    try {
      const base = `http://127.0.0.1:${proxy.port}/s/tofu/finance.budget_reallocation/s1/v1/chat/completions`;
      const m1 = [{ role: "system", content: "sys" }, { role: "user", content: "run workflow" }];
      const r1 = await fetch(base, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model: "muse-ember-1.1", reasoning_effort: "max", stream: true, messages: m1, tools: [] }) });
      const sse1 = await r1.text();
      if (!sse1.includes("data: [DONE]") || !sse1.includes("search_tools")) {
        throw new Error(`unexpected SSE bridge output: ${sse1}`);
      }
      const m2 = [...m1, { role: "assistant", content: "ok" }, { role: "user", content: "finish" }];
      await (await fetch(base, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model: "muse-ember-1.1", reasoning_effort: "max", stream: false, messages: m2, tools: [] }) })).text();
      const s = summarizeWireSession(path.join(wireDir, "tofu", "finance.budget_reallocation", "s1", "wire.jsonl"), "muse-ember-1.1");
      if (!s || s.turns !== 2 || s.peak_prompt_tokens !== 2800 || s.prefix_stable_turns !== 1 || s.llm_tool_calls !== 1 || s.bad_model_turns !== 0 || s.non_go_turns !== 0 || s.max_effort_turns !== 2) {
        throw new Error(`unexpected wire summary: ${JSON.stringify(s)}`);
      }
    } finally {
      proxy.server.close();
      mockUpstream.close();
    }
    console.log("AUTOMATION_BENCH_SELF_TEST_PASSED (30-task & slice12 catalogs, MCP server/grader template, wire proxy, peak tokens, prefix stability, SSE bridge OK)");
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.listTasks) {
    const s12 = new Set(STRATIFIED_12_TASKS);
    for (const t of ALL_30_TASKS) {
      console.log(`${t.id.padEnd(46)} | domain=${t.domain.padEnd(10)} | slice12=${s12.has(t.id) ? "yes" : "no"}`);
    }
    return;
  }
  if (opts.selfTest) {
    await runSelfTest();
    return;
  }
  if (!opts.abRepo || !opts.outDir) {
    throw new Error("Required: --ab-repo <dir> --out-dir <dir> (or --self-test / --list-tasks)");
  }
  const abPython = opts.abPython || path.join(opts.abRepo, ".venv", "bin", "python");
  if (!fs.existsSync(abPython)) {
    throw new Error(`AutomationBench venv python not found at ${abPython}. Run 'uv sync --no-dev' inside --ab-repo.`);
  }
  const taskIds =
    opts.tasks === "slice12"
      ? STRATIFIED_12_TASKS
      : opts.tasks === "all30"
        ? ALL_30_TASKS.map((t) => t.id)
        : opts.tasks.split(",").map((s) => s.trim()).filter(Boolean);

  fs.mkdirSync(opts.outDir, { recursive: true });
  const wireDir = path.join(opts.outDir, "wire");
  const runsDir = path.join(opts.outDir, "runs");
  fs.mkdirSync(wireDir, { recursive: true });
  fs.mkdirSync(runsDir, { recursive: true });

  const scratch = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), "tofu-ab-run-"));
  const mcpScriptPath = path.join(scratch, "ab_mcp_server.py");
  const relayPath = path.join(scratch, "ab_mcp_stdio_relay.mjs");
  fs.writeFileSync(mcpScriptPath, renderEphemeralMcpServerSource(), "utf8");
  fs.writeFileSync(relayPath, renderStdioMcpRelaySource(), "utf8");

  const proxy = await startWireProxy(opts, wireDir);
  const summary = {
    generated_at: new Date().toISOString(),
    benchmark: "AutomationBench 1.5 (public programmatic end-state suite)",
    tool_catalog: opts.toolCatalog,
    model: opts.model,
    creator_id: inferCreatorId(opts.model, opts.creatorId),
    provider: opts.provider,
    reasoning_effort: opts.reasoningEffort,
    max_tokens: opts.maxTokens,
    timeout_sec: opts.timeoutSec,
    tasks: taskIds,
    arms: {},
  };

  try {
    for (const arm of opts.arms) {
      const armStart = Date.now();
      const perTask = {};
      for (const taskId of taskIds) {
        const runDir = path.join(runsDir, arm, taskId.replace(/[^a-zA-Z0-9_.-]/g, "_"));
        fs.mkdirSync(runDir, { recursive: true });
        console.log(`[ab-bench] arm=${arm} task=${taskId} catalog=${opts.toolCatalog} starting...`);
        const mcpSrv = await startAbMcpServer(abPython, mcpScriptPath, taskId, opts.toolCatalog);
        try {
          const taskMeta = await (await fetch(`http://127.0.0.1:${mcpSrv.port}/_bench/task`)).json();
          const runMeta = arm.startsWith("pi")
            ? await runPiArm(opts, arm, taskId, taskMeta, mcpSrv.url, proxy.port, runDir)
            : await runTofuArm(opts, arm, taskId, taskMeta, mcpSrv.url, relayPath, proxy.port, runDir);
          const grade = await (await fetch(`http://127.0.0.1:${mcpSrv.port}/_bench/grade`, { method: "POST" })).json();
          const wirePath = path.join(wireDir, arm, taskId, runMeta.session_id, "wire.jsonl");
          const wire = summarizeWireSession(wirePath, opts.model);
          fs.writeFileSync(path.join(runDir, "grade.json"), JSON.stringify(grade, null, 2));
          fs.writeFileSync(path.join(runDir, "run_meta.json"), JSON.stringify({ task_meta: taskMeta, run_meta: runMeta, wire }, null, 2));
          perTask[taskId] = {
            domain: taskMeta.domain,
            exposed_tools: taskMeta.exposed_tools_count,
            services_covered: taskMeta.services_covered_count,
            task_completed_correctly: grade.task_completed_correctly,
            partial_credit: grade.partial_credit,
            positive_passed: grade.positive_passed,
            positive_total: grade.positive_total,
            guardrails_intact: grade.guardrails_intact,
            guardrails_total: grade.guardrails_total,
            guardrail_compliance_pct: grade.guardrail_compliance_pct,
            saas_tool_calls: grade.saas_tool_calls,
            saas_tool_errors: grade.saas_tool_errors,
            run_meta: runMeta,
            wire,
          };
          console.log(
            `[ab-bench] arm=${arm} task=${taskId} pass=${grade.task_completed_correctly} partial=${grade.partial_credit} guard=${grade.guardrails_intact}/${grade.guardrails_total} turns=${wire?.turns ?? 0} saas_calls=${grade.saas_tool_calls} peak_tok=${wire?.peak_prompt_tokens ?? 0} cache=${wire?.overall_cache_hit_pct ?? 0}% cost=$${wire?.opencode_allowance_sum ?? 0}`,
          );
        } finally {
          await killTree(mcpSrv.proc);
        }
      }

      // Aggregate arm metrics
      const items = Object.values(perTask);
      const n = items.length || 1;
      const solved = items.filter((x) => x.task_completed_correctly).length;
      const meanPartial = items.reduce((s, x) => s + (x.partial_credit || 0), 0) / n;
      const posPassed = items.reduce((s, x) => s + (x.positive_passed || 0), 0);
      const posTotal = items.reduce((s, x) => s + (x.positive_total || 0), 0);
      const guardIntact = items.reduce((s, x) => s + (x.guardrails_intact || 0), 0);
      const guardTotal = items.reduce((s, x) => s + (x.guardrails_total || 0), 0);
      const saasCalls = items.reduce((s, x) => s + (x.saas_tool_calls || 0), 0);
      const saasErrors = items.reduce((s, x) => s + (x.saas_tool_errors || 0), 0);
      const totalTurns = items.reduce((s, x) => s + (x.wire?.turns || 0), 0);
      const totalLlmToolCalls = items.reduce((s, x) => s + (x.wire?.llm_tool_calls || 0), 0);
      const totalPrompt = items.reduce((s, x) => s + (x.wire?.total_prompt_tokens || 0), 0);
      const totalCached = items.reduce((s, x) => s + (x.wire?.total_cached_tokens || 0), 0);
      const totalComp = items.reduce((s, x) => s + (x.wire?.total_completion_tokens || 0), 0);
      const totalReason = items.reduce((s, x) => s + (x.wire?.total_reasoning_tokens || 0), 0);
      const maxPeakPrompt = Math.max(0, ...items.map((x) => x.wire?.peak_prompt_tokens || 0));
      const meanPeakPrompt = items.reduce((s, x) => s + (x.wire?.peak_prompt_tokens || 0), 0) / n;
      const prefixStable = items.reduce((s, x) => s + (x.wire?.prefix_stable_turns || 0), 0);
      const followTurns = items.reduce((s, x) => s + (x.wire?.total_follow_turns || 0), 0);
      const badModel = items.reduce((s, x) => s + (x.wire?.bad_model_turns || 0), 0);
      const nonGo = items.reduce((s, x) => s + (x.wire?.non_go_turns || 0), 0);
      const httpErr = items.reduce((s, x) => s + (x.wire?.http_error_turns || 0), 0);
      const costSum = items.reduce((s, x) => s + (x.wire?.opencode_allowance_sum || 0), 0);
      const sumElapsedMs = items.reduce((s, x) => s + (x.run_meta?.elapsed_ms || 0), 0);
      const t1Sample = items.find((x) => x.wire)?.wire || {};
      const avgT1Prompt = items.reduce((s, x) => s + (x.wire?.turn1_prompt_tokens || 0), 0) / n;

      summary.arms[arm] = {
        tasks_count: items.length,
        solved,
        end_state_pass_rate_pct: Number(((solved / n) * 100).toFixed(2)),
        mean_partial_credit_pct: Number((meanPartial * 100).toFixed(2)),
        positive_assertions_passed: posPassed,
        positive_assertions_total: posTotal,
        guardrails_intact: guardIntact,
        guardrails_total: guardTotal,
        guardrail_compliance_pct: guardTotal ? Number(((guardIntact / guardTotal) * 100).toFixed(2)) : 100,
        total_turns: totalTurns,
        mean_turns: Number((totalTurns / n).toFixed(2)),
        total_llm_tool_calls: totalLlmToolCalls,
        total_saas_tool_calls: saasCalls,
        total_saas_tool_errors: saasErrors,
        turn1_sys_bytes: t1Sample.turn1_sys_bytes || 0,
        turn1_tools_count: t1Sample.turn1_tools_count || 0,
        turn1_tools_bytes: t1Sample.turn1_tools_bytes || 0,
        avg_turn1_prompt_tokens: Number(avgT1Prompt.toFixed(1)),
        mean_peak_prompt_tokens: Number(meanPeakPrompt.toFixed(1)),
        max_peak_prompt_tokens: maxPeakPrompt,
        total_prompt_tokens: totalPrompt,
        total_cached_tokens: totalCached,
        total_completion_tokens: totalComp,
        total_reasoning_tokens: totalReason,
        overall_cache_hit_pct: totalPrompt ? Number(((totalCached / totalPrompt) * 100).toFixed(2)) : 0,
        prefix_stable_turns: prefixStable,
        total_follow_turns: followTurns,
        prefix_stable_pct: followTurns ? Number(((prefixStable / followTurns) * 100).toFixed(2)) : 100,
        bad_model_turns: badModel,
        non_go_turns: nonGo,
        http_error_turns: httpErr,
        opencode_allowance_sum: Number(costSum.toFixed(6)),
        mean_latency_sec: Number((sumElapsedMs / n / 1000).toFixed(1)),
        arm_wall_clock_sec: Number(((Date.now() - armStart) / 1000).toFixed(1)),
        per_task: perTask,
      };
      fs.writeFileSync(path.join(opts.outDir, "duel_summary.json"), JSON.stringify(summary, null, 2));
    }
  } finally {
    proxy.server.close();
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
