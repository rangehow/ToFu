#!/usr/bin/env node
/**
 * Official Harbor Docker `terminal-bench/terminal-bench@4.1.0` Real-Container
 * Head-to-Head Benchmark Runner: `tofu run --profile minimal` vs `pi`.
 *
 * Pure Node.js (zero Python committed to the repository, zero external npm deps).
 * At runtime, generates the transient Harbor 0.28+ BaseInstalledAgent adapters
 * strictly inside `$TMPDIR`, runs an embedded transparent wire-audit HTTP proxy
 * (strict model/provider pin, zero cross-model fallback, Turn-1 wire anatomy,
 * real KV-cache hit%, byte-strict multi-turn prefix stability, OpenCode Go cost),
 * optionally pulls SHA256-verified official prebuilt images through an embedded
 * local OCI Registry v2 pull-through proxy when `dockerd` lacks proxy config,
 * and aggregates official Harbor verifier rewards, CTRF pass counts, and strict
 * Pydantic ATIF-v1.7 trajectory validation.
 *
 * Usage:
 *   node scripts/bench_harbor_docker.mjs --self-test
 *   node scripts/bench_harbor_docker.mjs --list-stratified
 *   node scripts/bench_harbor_docker.mjs \
 *     --dataset-dir /path/to/exported/tb41 \
 *     --tasks stratified16 \
 *     --arms pi,tofu \
 *     --tofu-bin ./target/release/tofu \
 *     --pi-tar /path/to/pi-runtime.tar.gz \
 *     --out-dir "$TMPDIR/harbor-duel-out"
 */
import http from "node:http";
import https from "node:https";
import tls from "node:tls";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, spawnSync } from "node:child_process";

export const STRATIFIED_16_TASKS = [
  { id: "mvcc-lsm-compaction", domain: "Build & Compilation", category: "Software/Databases", base: "ubuntu:24.04", workdir: "/app", outsideArtifacts: false },
  { id: "bun-sourcemap-leak", domain: "Build & Compilation", category: "Software/Systems", base: "oven/bun:1.2.15-debian", workdir: "/app", outsideArtifacts: false },
  { id: "wal-recovery-ordering", domain: "Software Engineering", category: "Software/Databases", base: "python:3.13-slim-bookworm", workdir: "/app", outsideArtifacts: false },
  { id: "sglang-qwen-burst", domain: "Software Engineering", category: "ML/Inference", base: "python:3.12-slim", workdir: "/app/sglang", outsideArtifacts: false },
  { id: "photonic-waveguide-routing", domain: "Algorithm & Data", category: "Software/Algorithms", base: "python:3.13-slim-bookworm", workdir: "/app", outsideArtifacts: false },
  { id: "embedding-drift-monitor", domain: "Algorithm & Data", category: "ML/Inference", base: "ubuntu:24.04", workdir: "/app", outsideArtifacts: false },
  { id: "risk-scorer-replay", domain: "Algorithm & Data", category: "ML/Evaluation", base: "python:3.12-slim-bookworm", workdir: "/app", outsideArtifacts: false },
  { id: "html-js-filter", domain: "Security & Forensics", category: "Security/AppSec", base: "python:3.12-slim-bookworm", workdir: "/app", outsideArtifacts: false },
  { id: "interleaved-vigenere", domain: "Security & Forensics", category: "Security/Cryptography", base: "python:3.13-slim-bookworm", workdir: "/app", outsideArtifacts: false },
  { id: "shadow-relay", domain: "Security & Forensics", category: "Security/Forensics", base: "python:3.13-slim-bookworm", workdir: "/app", outsideArtifacts: true },
  { id: "cargo-flight-dispatch", domain: "Operations & Systems", category: "Operations/Logistics", base: "python:3.13-slim-bookworm", workdir: "/app", outsideArtifacts: false },
  { id: "production-planning", domain: "Operations & Systems", category: "Operations/Supply chain", base: "python:3.13-slim-bookworm", workdir: "/app", outsideArtifacts: false },
  { id: "foodstuff-beta-activity", domain: "Science/Hardware/Media", category: "Science/Chemistry", base: "python:3.12-slim", workdir: "/app", outsideArtifacts: false },
  { id: "roy-polymorph-cn", domain: "Science/Hardware/Media", category: "Science/Chemistry", base: "ubuntu:22.04", workdir: "/app", outsideArtifacts: true },
  { id: "cad-model", domain: "Science/Hardware/Media", category: "Hardware/CAD", base: "python:3.12-slim", workdir: "/app", outsideArtifacts: false },
  { id: "music-harmony", domain: "Science/Hardware/Media", category: "Media/Music", base: "python:3.11-slim", workdir: "/app", outsideArtifacts: false },
];

function parseArgs(argv) {
  const opts = {
    selfTest: false,
    listStratified: false,
    datasetDir: "",
    pullImages: false,
    tasks: "stratified16",
    arms: ["pi", "tofu"],
    outDir: "",
    tofuBin: path.resolve("target/release/tofu"),
    piTar: "",
    tofuProfile: "minimal",
    tofuSandbox: "auto",
    tofuCommandTimeout: 120,
    tofuArmTag: "tofu",
    model: "deepseek-v4.1-flash-1017",
    creatorId: "",
    provider: "opencode_go",
    piVersion: "1.10.0",
    reasoningEffort: "low",
    maxTokens: 32768,
    timeoutSec: 420,
    concurrency: 4,
    maxUpstreamConc: 3,
    upstream: "http://127.0.0.1:15000",
    bridgeHost: "",
    useSgDocker: false,
    uvxBin: process.env.UVX_BIN || "uvx",
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) throw new Error(`missing value for ${a}`);
      return argv[++i];
    };
    if (a === "--self-test") opts.selfTest = true;
    else if (a === "--list-stratified") opts.listStratified = true;
    else if (a === "--dataset-dir") opts.datasetDir = path.resolve(next());
    else if (a === "--pull-images") opts.pullImages = true;
    else if (a === "--tasks") opts.tasks = next();
    else if (a === "--arms") opts.arms = next().split(",").map((s) => s.trim()).filter(Boolean);
    else if (a === "--out-dir") opts.outDir = path.resolve(next());
    else if (a === "--tofu-bin") opts.tofuBin = path.resolve(next());
    else if (a === "--pi-tar") opts.piTar = path.resolve(next());
    else if (a === "--tofu-profile") opts.tofuProfile = next();
    else if (a === "--tofu-sandbox") opts.tofuSandbox = next();
    else if (a === "--tofu-command-timeout") opts.tofuCommandTimeout = Number(next());
    else if (a === "--tofu-arm-tag") opts.tofuArmTag = next();
    else if (a === "--model") opts.model = next();
    else if (a === "--creator-id") opts.creatorId = next();
    else if (a === "--provider") opts.provider = next();
    else if (a === "--pi-version") opts.piVersion = next();
    else if (a === "--reasoning-effort") opts.reasoningEffort = next();
    else if (a === "--max-tokens") opts.maxTokens = Number(next());
    else if (a === "--timeout-sec") opts.timeoutSec = Number(next());
    else if (a === "--concurrency") opts.concurrency = Math.max(1, Number(next()));
    else if (a === "--max-upstream-conc") opts.maxUpstreamConc = Math.max(1, Number(next()));
    else if (a === "--upstream") opts.upstream = next().replace(/\/+$/, "");
    else if (a === "--bridge-host") opts.bridgeHost = next();
    else if (a === "--sg-docker") opts.useSgDocker = true;
    else if (a === "--uvx-bin") opts.uvxBin = next();
    else if (a === "-h" || a === "--help") {
      console.log(
        [
          "Usage: node scripts/bench_harbor_docker.mjs [options]",
          "  --self-test                    Verify wire proxy, prefix stability, SSE bridge, and adapter generation offline",
          "  --list-stratified              Print the 16 stratified official terminal-bench@4.1.0 tasks across all 6 domains",
          "  --dataset-dir <dir>            Path to exported terminal-bench@4.1.0 dataset directory",
          "  --pull-images                  Pull & SHA256-verify prebuilt task images via host $http_proxy into local Docker",
          "  --tasks <stratified16|t1,t2>   Task list to run (default: stratified16)",
          "  --arms <pi,tofu>               Comma-separated arms to execute (default: pi,tofu)",
          "  --out-dir <dir>                Output directory for Harbor jobs, wire logs, and duel_summary.json",
          "  --tofu-bin <path>              Path to Linux `tofu` binary (default: ./target/release/tofu)",
          "  --pi-tar <path>                Tarball containing bin/node + node_modules/@earendil-works/pi-coding-agent",
          "  --tofu-profile <p>             ToFu tool profile (default: minimal)",
          "  --tofu-sandbox <m>             ToFu --sandbox mode: auto|workspace|none (default: auto)",
          "  --tofu-command-timeout <sec>   ToFu --command-timeout default per-command cap (0 to omit, default: 120)",
          "  --tofu-arm-tag <tag>           Wire log tag for tofu arm (default: tofu)",
          "  --model <id>                   Pinned model ID (default: deepseek-v4.1-flash-1017)",
          "  --creator-id <id>              Optional model creator ID hint (auto-inferred if omitted)",
          "  --provider <id>                Pinned provider ID (default: opencode_go)",
          "  --pi-version <ver>             Pi version label for Harbor metadata (default: 1.10.0)",
          "  --reasoning-effort <lvl>       Reasoning effort for both arms (default: low)",
          "  --max-tokens <n>               Max output tokens per round for both arms (default: 32768)",
          "  --timeout-sec <n>              Hard per-task wall-clock timeout in seconds (default: 420)",
          "  --concurrency <n>              Harbor parallel container trials (default: 4)",
          "  --max-upstream-conc <n>        Max concurrent upstream LLM calls in wire proxy (default: 3)",
          "  --upstream <url>               Local ToFu /v1 gateway origin (default: http://127.0.0.1:15000)",
          "  --bridge-host <ip>             Docker bridge gateway IP reachable from containers (auto-detected if omitted)",
          "  --sg-docker                    Wrap docker / harbor invocations in `sg docker -c ...`",
          "  --uvx-bin <path>               Path to uvx binary (default: uvx)",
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

function shQuote(s) {
  return `'${String(s).replace(/'/g, `'\\''`)}'`;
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

function inspectToolResults(messages) {
  const results = [];
  if (!Array.isArray(messages)) return results;
  for (let i = 0; i < messages.length; i++) {
    const m = messages[i];
    if (!m || m.role !== "tool") continue;
    const text = typeof m.content === "string" ? m.content : JSON.stringify(m.content ?? "");
    results.push({
      index: i,
      tool_call_id: m.tool_call_id || null,
      bytes: Buffer.byteLength(text, "utf8"),
      lines: text ? text.split("\n").length : 0,
      has_truncated_marker: /truncat|offload/i.test(text),
      has_permission_denied: /permission denied|eacces|operation not permitted|outside.*workspace|confined/i.test(text),
      preview_head: text.slice(0, 200),
      preview_tail: text.slice(-200),
    });
  }
  return results;
}

export function completionJsonToSse(obj, fallbackModel = "deepseek-v4.1-flash-1017") {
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
      await new Promise((r) => setTimeout(r, 250));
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
              console.error(`[wire-proxy] rejected fallback (attempt ${attempt}): model=${gotModel} billing=${gotBilling}`);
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
    let sessionId = req.headers["x-opencode-session"] || "bench-default";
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
          seenToolResultCount: 0,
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

        const allToolResults = inspectToolResults(msgs);
        const newToolResults = allToolResults.slice(state.seenToolResultCount);
        state.seenToolResultCount = allToolResults.length;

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
          new_tool_results: newToolResults,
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
      res.write(": harbor-wire-proxy-open\n\n");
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
    server.listen(0, "0.0.0.0", () => resolve({ server, port: server.address().port }));
  });
}

// Local OCI Registry v2 pull-through proxy for hosts whose dockerd lacks $http_proxy.
function startOciPullProxy(upstreamProxy) {
  const tokenCache = new Map();
  const connectViaProxy = (targetHost, targetPort) => {
    const p = new URL(upstreamProxy);
    return new Promise((resolve, reject) => {
      const req = http.request({
        host: p.hostname,
        port: Number(p.port || 80),
        method: "CONNECT",
        path: `${targetHost}:${targetPort}`,
        headers: { Host: `${targetHost}:${targetPort}` },
      });
      req.on("connect", (res, socket) => {
        if (res.statusCode !== 200) {
          socket.destroy();
          return reject(new Error(`CONNECT ${targetHost}:${targetPort} -> HTTP ${res.statusCode}`));
        }
        const tlsSock = tls.connect({ socket, servername: targetHost }, () => resolve(tlsSock));
        tlsSock.on("error", reject);
      });
      req.on("error", reject);
      req.end();
    });
  };
  const httpsViaProxy = (urlStr, method = "GET", headers = {}, maxRedirects = 6) =>
    new Promise(async (resolve, reject) => {
      try {
        const u = new URL(urlStr);
        const socket = await connectViaProxy(u.hostname, Number(u.port || 443));
        const req = https.request(
          { hostname: u.hostname, port: Number(u.port || 443), path: u.pathname + u.search, method, headers: { ...headers, Host: u.host }, createConnection: () => socket },
          (res) => {
            if ([301, 302, 303, 307, 308].includes(res.statusCode) && res.headers.location && maxRedirects > 0) {
              res.resume();
              const nextUrl = new URL(res.headers.location, urlStr).toString();
              const nextHeaders = { ...headers };
              if (new URL(nextUrl).hostname !== u.hostname) {
                delete nextHeaders.Authorization;
                delete nextHeaders.authorization;
              }
              httpsViaProxy(nextUrl, method, nextHeaders, maxRedirects - 1).then(resolve, reject);
              return;
            }
            resolve(res);
          },
        );
        req.on("error", reject);
        req.end();
      } catch (err) {
        reject(err);
      }
    });
  const getToken = async (repo) => {
    const cached = tokenCache.get(repo);
    if (cached && cached.expiresAt > Date.now() + 30000) return cached.token;
    const res = await httpsViaProxy(`https://auth.docker.io/token?service=registry.docker.io&scope=repository:${encodeURIComponent(repo)}:pull`, "GET", { Accept: "application/json" });
    const chunks = [];
    for await (const c of res) chunks.push(c);
    const data = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    const token = data.token || data.access_token;
    tokenCache.set(repo, { token, expiresAt: Date.now() + Number(data.expires_in || 300) * 1000 });
    return token;
  };
  const server = http.createServer(async (req, res) => {
    try {
      if (req.url === "/v2/" || req.url === "/v2") {
        res.writeHead(200, { "Docker-Distribution-Api-Version": "registry/2.0", "Content-Length": "2" });
        return res.end("{}");
      }
      const m = req.url.match(/^\/v2\/(.+)\/(manifests|blobs)\/([^?]+)(\?.*)?$/);
      if (!m) {
        res.writeHead(404, { "Content-Type": "application/json" });
        return res.end("{}");
      }
      let repo = m[1];
      if (!repo.includes("/")) repo = `library/${repo}`;
      const token = await getToken(repo);
      const fwd = { Authorization: `Bearer ${token}` };
      if (req.headers.accept) fwd.Accept = req.headers.accept;
      if (req.headers.range) fwd.Range = req.headers.range;
      const up = await httpsViaProxy(`https://registry-1.docker.io/v2/${repo}/${m[2]}/${m[3]}${m[4] || ""}`, req.method, fwd);
      const out = {};
      for (const k of ["content-type", "content-length", "docker-content-digest", "docker-distribution-api-version", "etag", "accept-ranges", "content-range"]) {
        if (up.headers[k] !== undefined) out[k] = up.headers[k];
      }
      res.writeHead(up.statusCode || 502, out);
      if (req.method === "HEAD") {
        up.resume();
        return res.end();
      }
      up.pipe(res);
    } catch (err) {
      if (!res.headersSent) res.writeHead(502, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ error: err.message }));
    }
  });
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve({ server, port: server.address().port })));
}

// Runtime-generated ephemeral Harbor 0.28+ adapter (written strictly to $TMPDIR; never committed).
export function renderEphemeralHarborAdapterSource() {
  return `import json, os, shlex, tempfile, time, uuid
from pathlib import Path
from typing import override
from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import BaseInstalledAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from harbor.models.trajectories import Trajectory

def _task_name(logs_dir: Path) -> str:
    n = logs_dir.parent.name
    return n.split("__", 1)[0] if "__" in n else n

def _wrap_timeout(inner: str, timeout_sec: int) -> str:
    return (
        f"if command -v timeout >/dev/null 2>&1; then "
        f"timeout -s TERM -k 10 {int(timeout_sec)} sh -c {shlex.quote(inner)}; "
        f"else sh -c {shlex.quote(inner)}; fi"
    )

class PiBenchAgent(BaseInstalledAgent):
    capabilities = AgentCapabilities(base_url=True, reasoning_effort=True, atif=False)
    @staticmethod
    @override
    def name() -> str: return "pi-bench"
    @override
    def version(self) -> str | None: return self._version or os.environ.get("PI_BENCH_VERSION", "1.10.0")
    @override
    async def install(self, environment: BaseEnvironment) -> None:
        tar_path = Path(os.environ["PI_RUNTIME_TAR"]).resolve()
        await environment.upload_file(tar_path, "/tmp/harbor-pi-runtime.tar.gz")
        res = await environment.exec(
            "set -e; mkdir -p /opt/harbor-pi && tar -xzf /tmp/harbor-pi-runtime.tar.gz -C /opt/harbor-pi "
            "&& rm -f /tmp/harbor-pi-runtime.tar.gz && /opt/harbor-pi/bin/node /opt/harbor-pi/node_modules/.bin/pi --version",
            user="root",
        )
        if res.return_code != 0: raise RuntimeError(f"pi install failed: {res.stdout} {res.stderr}")
    @override
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        arm, task = os.environ.get("PI_BENCH_ARM_TAG", "pi"), _task_name(self.logs_dir)
        sess = f"{arm}-{task}-{uuid.uuid4().hex[:8]}"
        model = os.environ.get("BENCH_MODEL", "deepseek-v4.1-flash-1017")
        reasoning = os.environ.get("BENCH_REASONING_EFFORT", "low")
        max_tokens = int(os.environ.get("BENCH_MAX_TOKENS", "32768"))
        timeout_sec = int(os.environ.get("BENCH_AGENT_TIMEOUT_SEC", "420"))
        models = {"providers": {"tofu-bench": {
            "baseUrl": f"{os.environ['WIRE_PROXY_BASE_URL'].rstrip('/')}/s/{arm}/{task}/{sess}/v1",
            "api": "openai-completions", "apiKey": "harbor-local",
            "compat": {"supportsDeveloperRole": False, "supportsReasoningEffort": True, "maxTokensField": "max_tokens"},
            "models": [{"id": model, "name": model, "reasoning": True, "thinkingLevelMap": {"minimal": "minimal", "low": "low", "medium": "medium", "high": "high", "xhigh": "xhigh", "max": "max"}, "input": ["text"], "contextWindow": 1048576, "maxTokens": max_tokens, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}}],
        }}}
        with tempfile.TemporaryDirectory() as td:
            (Path(td) / "instruction.txt").write_text(instruction, encoding="utf-8")
            (Path(td) / "models.json").write_text(json.dumps(models, indent=2), encoding="utf-8")
            await environment.exec("mkdir -p /logs/agent/pi-config && chmod 0777 /logs/agent/pi-config", user="root")
            await environment.upload_file(Path(td) / "instruction.txt", "/logs/agent/instruction.txt")
            await environment.upload_file(Path(td) / "models.json", "/logs/agent/pi-config/models.json")
            await environment.exec("chmod 0644 /logs/agent/instruction.txt /logs/agent/pi-config/models.json", user="root")
        inner = (
            f"PI_OFFLINE=1 PI_CODING_AGENT_DIR=/logs/agent/pi-config PATH=\\"/opt/harbor-pi/bin:$PATH\\" "
            f"exec /opt/harbor-pi/bin/node /opt/harbor-pi/node_modules/.bin/pi -p --mode json "
            f"--provider tofu-bench --model {shlex.quote(model)} --thinking {shlex.quote(reasoning)} "
            f"--no-extensions --no-mcp --no-skills --no-prompt-templates --no-themes --no-context-files --no-session "
            f"< /logs/agent/instruction.txt > /logs/agent/pi.jsonl 2> /logs/agent/pi.stderr"
        )
        t0 = time.monotonic()
        res = await environment.exec(_wrap_timeout(inner, timeout_sec), timeout_sec=timeout_sec + 30)
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        try: await environment.download_file("/logs/agent/pi.jsonl", self.logs_dir / "pi.jsonl")
        except Exception: pass
        (self.logs_dir / "run_meta.json").write_text(json.dumps({
            "arm": arm, "task_name": task, "session_id": sess, "model": model, "reasoning_effort": reasoning,
            "max_tokens": max_tokens, "timeout_sec": timeout_sec, "exit_code": res.return_code,
            "timed_out": res.return_code in (124, 137, 143), "elapsed_ms": elapsed_ms,
        }, indent=2), encoding="utf-8")

class TofuBenchAgent(BaseInstalledAgent):
    capabilities = AgentCapabilities(base_url=True, reasoning_effort=True, atif=True)
    @staticmethod
    @override
    def name() -> str: return "tofu-headless"
    @override
    def version(self) -> str | None: return self._version or "0.19.4"
    @override
    async def install(self, environment: BaseEnvironment) -> None:
        local_bin = Path(os.environ["TOFU_LINUX_BIN"]).resolve()
        await environment.upload_file(local_bin, "/usr/local/bin/tofu")
        res = await environment.exec("chmod +x /usr/local/bin/tofu && /usr/local/bin/tofu run --help >/dev/null && /usr/local/bin/tofu --version", user="root")
        (self.logs_dir / "install_check.json").write_text(json.dumps({"return_code": res.return_code, "stdout": (res.stdout or "")[:2000], "stderr": (res.stderr or "")[:2000]}, indent=2), encoding="utf-8")
        if res.return_code != 0: raise RuntimeError(f"tofu install failed: {res.stdout} {res.stderr}")
    @override
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        arm, task = os.environ.get("TOFU_BENCH_ARM_TAG", "tofu"), _task_name(self.logs_dir)
        sess = f"{arm}-{task}-{uuid.uuid4().hex[:8]}"
        model = os.environ.get("BENCH_MODEL", "deepseek-v4.1-flash-1017")
        reasoning = os.environ.get("BENCH_REASONING_EFFORT", "low")
        profile = os.environ.get("TOFU_BENCH_PROFILE", "minimal")
        sandbox = os.environ.get("TOFU_BENCH_SANDBOX", "auto")
        cmd_to = os.environ.get("TOFU_BENCH_COMMAND_TIMEOUT", "")
        max_tokens = int(os.environ.get("BENCH_MAX_TOKENS", "32768"))
        timeout_sec = int(os.environ.get("BENCH_AGENT_TIMEOUT_SEC", "420"))
        base_url = f"{os.environ['WIRE_PROXY_BASE_URL'].rstrip('/')}/s/{arm}/{task}/{sess}/v1"
        with tempfile.TemporaryDirectory() as td:
            (Path(td) / "instruction.txt").write_text(instruction, encoding="utf-8")
            await environment.exec("mkdir -p /logs/agent", user="root")
            await environment.upload_file(Path(td) / "instruction.txt", "/logs/agent/instruction.txt")
        cmd_to_flag = f" --command-timeout {shlex.quote(cmd_to)}" if cmd_to and float(cmd_to) > 0 else ""
        inner = (
            f"OPENAI_API_KEY=harbor-local exec /usr/local/bin/tofu run "
            f"--model {shlex.quote(model)} --provider-url {shlex.quote(base_url)} --protocol openai "
            f"--profile {shlex.quote(profile)} --sandbox {shlex.quote(sandbox)}{cmd_to_flag} "
            f"--reasoning-effort {shlex.quote(reasoning)} --mode json --max-tokens {max_tokens} "
            f"--export-atif /logs/agent/trajectory.json "
            f"< /logs/agent/instruction.txt > /logs/agent/tofu.ndjson 2> /logs/agent/tofu.stderr"
        )
        t0 = time.monotonic()
        res = await environment.exec(_wrap_timeout(inner, timeout_sec), timeout_sec=timeout_sec + 30)
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        try: await environment.download_file("/logs/agent/trajectory.json", self.logs_dir / "trajectory.json")
        except Exception: pass
        atif_info = {"exists": False, "valid": False, "error": "missing trajectory.json"}
        atif_local = self.logs_dir / "trajectory.json"
        if atif_local.exists():
            try:
                traj = Trajectory.model_validate_json(atif_local.read_text(encoding="utf-8"))
                fm = traj.final_metrics
                if fm is not None:
                    context.n_input_tokens, context.n_output_tokens, context.n_cache_tokens, context.cost_usd = (
                        fm.total_prompt_tokens, fm.total_completion_tokens, fm.total_cached_tokens, fm.total_cost_usd
                    )
                atif_info = {"exists": True, "valid": True, "schema_version": traj.schema_version, "steps": len(traj.steps), "error": None}
            except Exception as exc:
                atif_info = {"exists": True, "valid": False, "error": str(exc)[:1000]}
        (self.logs_dir / "run_meta.json").write_text(json.dumps({
            "arm": arm, "task_name": task, "session_id": sess, "model": model, "profile": profile, "sandbox": sandbox,
            "reasoning_effort": reasoning, "max_tokens": max_tokens, "timeout_sec": timeout_sec,
            "exit_code": res.return_code, "timed_out": res.return_code in (124, 137, 143), "elapsed_ms": elapsed_ms, "atif": atif_info,
        }, indent=2), encoding="utf-8")
`;
}

function runDockerSync(useSgDocker, dockerArgs) {
  if (useSgDocker) {
    return spawnSync("sg", ["docker", "-c", `docker ${dockerArgs.map(shQuote).join(" ")}`], { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 });
  }
  return spawnSync("docker", dockerArgs, { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 });
}

function detectBridgeGateway(useSgDocker) {
  const r = runDockerSync(useSgDocker, ["network", "inspect", "bridge", "--format", "{{range .IPAM.Config}}{{.Gateway}}{{end}}"]);
  return (r.stdout || "").trim() || "172.17.0.1";
}

function summarizeWireSession(wirePath, expectedModel = "deepseek-v4.1-flash-1017") {
  if (!wirePath || !fs.existsSync(wirePath)) return null;
  const rows = fs.readFileSync(wirePath, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l));
  if (rows.length === 0) return null;
  const t1 = rows[0];
  const baseModel = normalizeExpectedModelBase(expectedModel);
  let totalPrompt = 0, totalCached = 0, totalComp = 0, totalReason = 0;
  let laterPrompt = 0, laterCached = 0, prefixStable = 0, followTurns = 0;
  let toolCalls = 0, editWriteCalls = 0, emptyLengthTurns = 0, permDenied = 0, badModel = 0, nonGo = 0, httpErr = 0, allowance = 0;
  let reasoningSentCount = 0;
  for (let i = 0; i < rows.length; i++) {
    const r = rows[i];
    totalPrompt += r.prompt_tokens || 0;
    totalCached += r.cached_tokens || 0;
    totalComp += r.completion_tokens || 0;
    totalReason += r.reasoning_tokens || 0;
    allowance += r.opencode_allowance || 0;
    if (r.wire_reasoning_effort != null) reasoningSentCount++;
    if (baseModel && !String(r.resp_model || "").includes(baseModel)) badModel++;
    if (!r.opencode_billing_source) nonGo++;
    if (!r.http_status || r.http_status >= 400 || r.error) httpErr++;
    if (i > 0) {
      followTurns++;
      laterPrompt += r.prompt_tokens || 0;
      laterCached += r.cached_tokens || 0;
      if (r.full_prefix_stable) prefixStable++;
    }
    const tcs = r.assistant_tool_calls || [];
    toolCalls += tcs.length;
    for (const tc of tcs) {
      if (["edit_file", "write_file", "edit", "write"].includes(tc.name)) editWriteCalls++;
    }
    if (r.finish_reason === "length" && tcs.length === 0 && !String(r.assistant_content_preview || "").trim()) {
      emptyLengthTurns++;
    }
    for (const tr of r.new_tool_results || []) {
      if (tr.has_permission_denied) permDenied++;
    }
  }
  return {
    turns: rows.length,
    tool_calls: toolCalls,
    edit_write_calls: editWriteCalls,
    empty_length_turns: emptyLengthTurns,
    turn1_prompt_tokens: t1.prompt_tokens || 0,
    turn1_sys_bytes: t1.system_bytes || 0,
    turn1_tools_count: t1.tools_count || 0,
    turn1_tools_bytes: t1.tools_bytes || 0,
    turn1_raw_request_bytes: t1.raw_request_bytes || 0,
    wire_reasoning_effort_turns: reasoningSentCount,
    wire_reasoning_effort_t1: t1.wire_reasoning_effort ?? null,
    total_prompt_tokens: totalPrompt,
    total_cached_tokens: totalCached,
    total_completion_tokens: totalComp,
    total_reasoning_tokens: totalReason,
    overall_cache_hit_pct: totalPrompt ? Number(((totalCached / totalPrompt) * 100).toFixed(2)) : 0,
    turn2plus_cache_hit_pct: laterPrompt ? Number(((laterCached / laterPrompt) * 100).toFixed(2)) : 0,
    prefix_stable_turns: prefixStable,
    total_follow_turns: followTurns,
    permission_denied_results: permDenied,
    bad_model_turns: badModel,
    non_go_turns: nonGo,
    http_error_turns: httpErr,
    opencode_allowance_sum: Number(allowance.toFixed(6)),
  };
}

export function aggregateDuelSummary(opts, taskIds, jobsDir, wireDir) {
  const summary = {
    generated_at: new Date().toISOString(),
    model: opts.model,
    creator_id: inferCreatorId(opts.model, opts.creatorId),
    provider: opts.provider,
    reasoning_effort: opts.reasoningEffort,
    max_tokens: opts.maxTokens,
    timeout_sec: opts.timeoutSec,
    tasks: taskIds,
    arms: {},
  };
  for (const arm of opts.arms) {
    const wireArmTag = arm === "pi" ? "pi" : opts.tofuArmTag;
    const jobDir = path.join(jobsDir, `arm-${arm}`);
    const perTask = {};
    let solved = 0, ctrfPassed = 0, ctrfTotal = 0, atifValid = 0, atifChecked = 0, timedOutCount = 0;
    let totalTurns = 0, totalTools = 0, totalEditWriteCalls = 0, totalEmptyLengthTurns = 0, totalPrompt = 0, totalCached = 0, laterPrompt = 0, laterCached = 0;
    let totalComp = 0, totalReason = 0, prefixStable = 0, followTurns = 0, permDenied = 0;
    let badModel = 0, nonGo = 0, httpErr = 0, allowance = 0, t1PromptSum = 0, t1Count = 0;
    let t1SysBytes = 0, t1ToolsBytes = 0, t1ToolsCount = 0, totalElapsedMs = 0, exceptions = 0;
    const trialEntries = fs.existsSync(jobDir)
      ? fs.readdirSync(jobDir, { withFileTypes: true }).filter((d) => d.isDirectory())
      : [];
    for (const taskId of taskIds) {
      const trialDirEntry = trialEntries.find((d) => d.name === taskId || d.name.startsWith(`${taskId}__`));
      const trialDir = trialDirEntry ? path.join(jobDir, trialDirEntry.name) : null;
      let reward = null, exception = null, ctrf = null, runMeta = null;
      if (trialDir) {
        const resPath = path.join(trialDir, "result.json");
        if (fs.existsSync(resPath)) {
          try {
            const r = JSON.parse(fs.readFileSync(resPath, "utf8"));
            reward = r?.verifier_result?.rewards?.reward ?? null;
            exception = r?.exception_info ?? null;
          } catch {}
        }
        const ctrfPath = path.join(trialDir, "verifier", "ctrf.json");
        if (fs.existsSync(ctrfPath)) {
          try {
            const c = JSON.parse(fs.readFileSync(ctrfPath, "utf8"));
            const s = c?.results?.summary || {};
            ctrf = { passed: s.passed || 0, failed: s.failed || 0, tests: s.tests || 0 };
          } catch {}
        }
        const metaPath = path.join(trialDir, "agent", "run_meta.json");
        if (fs.existsSync(metaPath)) {
          try {
            runMeta = JSON.parse(fs.readFileSync(metaPath, "utf8"));
          } catch {}
        }
      }
      const sessId = runMeta?.session_id;
      let wirePath = sessId ? path.join(wireDir, wireArmTag, taskId, sessId, "wire.jsonl") : null;
      if (!wirePath || !fs.existsSync(wirePath)) {
        const taskWireRoot = path.join(wireDir, wireArmTag, taskId);
        if (fs.existsSync(taskWireRoot)) {
          const sessions = fs.readdirSync(taskWireRoot).sort();
          const lastSess = sessions[sessions.length - 1];
          if (lastSess) wirePath = path.join(taskWireRoot, lastSess, "wire.jsonl");
        }
      }
      const wire = summarizeWireSession(wirePath, opts.model);
      if (reward === 1 || reward === 1.0) solved++;
      if (exception) exceptions++;
      if (ctrf) {
        ctrfPassed += ctrf.passed;
        ctrfTotal += ctrf.tests;
      }
      if (runMeta?.timed_out) timedOutCount++;
      if (runMeta?.elapsed_ms) totalElapsedMs += runMeta.elapsed_ms;
      if (runMeta?.atif) {
        atifChecked++;
        if (runMeta.atif.valid) atifValid++;
      }
      if (wire) {
        totalTurns += wire.turns;
        totalTools += wire.tool_calls;
        totalEditWriteCalls += wire.edit_write_calls || 0;
        totalEmptyLengthTurns += wire.empty_length_turns || 0;
        totalPrompt += wire.total_prompt_tokens;
        totalCached += wire.total_cached_tokens;
        laterPrompt += Math.max(0, wire.total_prompt_tokens - wire.turn1_prompt_tokens);
        // Recompute Turn-2+ cached accurately from wire rows
        const rows = fs.readFileSync(wirePath, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l));
        for (let i = 1; i < rows.length; i++) laterCached += rows[i].cached_tokens || 0;
        totalComp += wire.total_completion_tokens;
        totalReason += wire.total_reasoning_tokens;
        prefixStable += wire.prefix_stable_turns;
        followTurns += wire.total_follow_turns;
        permDenied += wire.permission_denied_results;
        badModel += wire.bad_model_turns;
        nonGo += wire.non_go_turns;
        httpErr += wire.http_error_turns;
        allowance += wire.opencode_allowance_sum;
        t1PromptSum += wire.turn1_prompt_tokens;
        t1Count++;
        t1SysBytes = wire.turn1_sys_bytes;
        t1ToolsBytes = wire.turn1_tools_bytes;
        t1ToolsCount = wire.turn1_tools_count;
      }
      perTask[taskId] = { reward, exception, ctrf, run_meta: runMeta, wire };
    }
    const turnsList = Object.values(perTask).map((t) => t.wire?.turns || 0).sort((a, b) => a - b);
    const mid = Math.floor(turnsList.length / 2);
    const medianTurns = turnsList.length === 0 ? 0 : turnsList.length % 2 === 1 ? turnsList[mid] : Number(((turnsList[mid - 1] + turnsList[mid]) / 2).toFixed(2));
    summary.arms[arm] = {
      tasks_count: taskIds.length,
      solved,
      solve_rate_pct: taskIds.length ? Number(((solved / taskIds.length) * 100).toFixed(2)) : 0,
      ctrf_passed: ctrfPassed,
      ctrf_total: ctrfTotal,
      ctrf_pass_rate_pct: ctrfTotal ? Number(((ctrfPassed / ctrfTotal) * 100).toFixed(2)) : 0,
      timed_out_count: timedOutCount,
      exceptions,
      atif_valid: atifValid,
      atif_checked: atifChecked,
      total_turns: totalTurns,
      mean_turns: taskIds.length ? Number((totalTurns / taskIds.length).toFixed(2)) : 0,
      median_turns: medianTurns,
      total_tool_calls: totalTools,
      mean_tool_calls: taskIds.length ? Number((totalTools / taskIds.length).toFixed(2)) : 0,
      total_edit_write_calls: totalEditWriteCalls,
      total_empty_length_turns: totalEmptyLengthTurns,
      turn1_sys_bytes: t1SysBytes,
      turn1_tools_count: t1ToolsCount,
      turn1_tools_bytes: t1ToolsBytes,
      avg_turn1_prompt_tokens: t1Count ? Number((t1PromptSum / t1Count).toFixed(1)) : 0,
      total_prompt_tokens: totalPrompt,
      total_cached_tokens: totalCached,
      total_completion_tokens: totalComp,
      total_reasoning_tokens: totalReason,
      overall_cache_hit_pct: totalPrompt ? Number(((totalCached / totalPrompt) * 100).toFixed(2)) : 0,
      turn2plus_cache_hit_pct: laterPrompt ? Number(((laterCached / laterPrompt) * 100).toFixed(2)) : 0,
      prefix_stable_turns: prefixStable,
      total_follow_turns: followTurns,
      prefix_stable_pct: followTurns ? Number(((prefixStable / followTurns) * 100).toFixed(2)) : 100,
      permission_denied_results: permDenied,
      bad_model_turns: badModel,
      non_go_turns: nonGo,
      http_error_turns: httpErr,
      opencode_allowance_sum: Number(allowance.toFixed(6)),
      sum_task_elapsed_sec: Number((totalElapsedMs / 1000).toFixed(1)),
      per_task: perTask,
    };
  }
  return summary;
}

async function runSelfTest() {
  const tmp = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), "tofu-harbor-selftest-"));
  try {
    // 1. Validate stratified 16-task catalog covers all 6 domains
    const domains = new Set(STRATIFIED_16_TASKS.map((t) => t.domain));
    if (STRATIFIED_16_TASKS.length !== 16 || domains.size !== 6) {
      throw new Error(`expected 16 tasks across 6 domains, got ${STRATIFIED_16_TASKS.length}/${domains.size}`);
    }
    // 2. Validate ephemeral Harbor adapter generation
    const adapterSrc = renderEphemeralHarborAdapterSource();
    if (!adapterSrc.includes("class TofuBenchAgent") || !adapterSrc.includes("Trajectory.model_validate_json") || !adapterSrc.includes("exec /usr/local/bin/tofu run")) {
      throw new Error("ephemeral Harbor adapter template missing required invariants");
    }
    // 3. Validate wire proxy + strict model pin + creator_id auto-inference + byte-strict prefix stability + SSE bridge against mock upstream
    let mockTurn = 0;
    const mockUpstream = http.createServer(async (req, res) => {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
      if (body.tofu?.allow_cross_model_fallback !== false) {
        res.writeHead(400, { "content-type": "application/json" });
        return res.end(JSON.stringify({ error: { message: "missing allow_cross_model_fallback=false" } }));
      }
      if (body.tofu?.creator_id !== "meta") {
        res.writeHead(400, { "content-type": "application/json" });
        return res.end(JSON.stringify({ error: { message: `expected creator_id=meta, got ${body.tofu?.creator_id}` } }));
      }
      mockTurn++;
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        id: `mock-${mockTurn}`,
        model: "muse-ember-1.1",
        choices: [{ index: 0, finish_reason: "stop", message: { role: "assistant", reasoning_content: "ok", content: "done" } }],
        usage: {
          prompt_tokens: mockTurn === 1 ? 1000 : 1200,
          completion_tokens: 20,
          prompt_tokens_details: { cached_tokens: mockTurn === 1 ? 0 : 1000 },
          completion_tokens_details: { reasoning_tokens: 8 },
          opencode: { billing_source: "go-plus", allowance: 0.0005 },
        },
      }));
    });
    await new Promise((r) => mockUpstream.listen(0, "127.0.0.1", r));
    const upPort = mockUpstream.address().port;
    const wireDir = path.join(tmp, "wire");
    const proxy = await startWireProxy(
      { upstream: `http://127.0.0.1:${upPort}`, model: "muse-ember-1.1", creatorId: "", provider: "opencode_go", maxUpstreamConc: 2 },
      wireDir,
    );
    try {
      const base = `http://127.0.0.1:${proxy.port}/s/tofu/mock-task/sess-1/v1/chat/completions`;
      const m1 = [{ role: "system", content: "sys" }, { role: "user", content: "hi" }];
      const r1 = await fetch(base, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model: "muse-ember-1.1", reasoning_effort: "max", stream: true, messages: m1, tools: [] }) });
      const sse1 = await r1.text();
      if (!sse1.includes("data: [DONE]") || !sse1.includes('"reasoning_content":"ok"')) {
        throw new Error(`unexpected SSE bridge output: ${sse1}`);
      }
      const m2 = [...m1, { role: "assistant", content: "done" }, { role: "user", content: "next" }];
      await (await fetch(base, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model: "muse-ember-1.1", reasoning_effort: "max", stream: false, messages: m2, tools: [] }) })).text();
      const s = summarizeWireSession(path.join(wireDir, "tofu", "mock-task", "sess-1", "wire.jsonl"), "muse-ember-1.1");
      if (!s || s.turns !== 2 || s.prefix_stable_turns !== 1 || s.total_follow_turns !== 1 || s.bad_model_turns !== 0 || s.non_go_turns !== 0 || s.wire_reasoning_effort_turns !== 2 || s.wire_reasoning_effort_t1 !== "max" || s.edit_write_calls !== 0 || s.empty_length_turns !== 0) {
        throw new Error(`unexpected wire summary: ${JSON.stringify(s)}`);
      }
    } finally {
      proxy.server.close();
      mockUpstream.close();
    }
    console.log("HARBOR_BENCH_SELF_TEST_PASSED (16-task catalog, adapter generator, wire proxy, prefix stability, SSE bridge OK)");
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function preparePulledDataset(opts, taskIds, stagingDir) {
  const upstreamProxy = process.env.HTTPS_PROXY || process.env.https_proxy || process.env.HTTP_PROXY || process.env.http_proxy || "http://127.0.0.1:17890";
  const oci = await startOciPullProxy(upstreamProxy);
  const outDataset = path.join(stagingDir, "dataset");
  fs.mkdirSync(outDataset, { recursive: true });
  try {
    for (const t of taskIds) {
      const srcDir = path.join(opts.datasetDir, t);
      const tomlPath = path.join(srcDir, "task.toml");
      let toml = fs.readFileSync(tomlPath, "utf8");
      const refs = [...toml.matchAll(/docker_image\s*=\s*"([^"]+)"/g)].map((m) => m[1]);
      for (const ref of refs) {
        const atIdx = ref.indexOf("@sha256:");
        const tagOnly = atIdx >= 0 ? ref.slice(0, atIdx) : ref;
        const digestPart = atIdx >= 0 ? ref.slice(atIdx) : "";
        const chk = runDockerSync(opts.useSgDocker, ["image", "inspect", "--format", "{{.Id}}", tagOnly]);
        if (chk.status !== 0) {
          const pullRef = digestPart ? `127.0.0.1:${oci.port}/${tagOnly.split(":")[0]}${digestPart}` : `127.0.0.1:${oci.port}/${tagOnly}`;
          const pr = runDockerSync(opts.useSgDocker, ["pull", pullRef]);
          if (pr.status !== 0) throw new Error(`docker pull ${pullRef} failed: ${pr.stderr}`);
          const tr = runDockerSync(opts.useSgDocker, ["tag", pullRef, tagOnly]);
          if (tr.status !== 0) throw new Error(`docker tag failed: ${tr.stderr}`);
          runDockerSync(opts.useSgDocker, ["rmi", pullRef]);
        }
        toml = toml.replace(`"${ref}"`, `"${tagOnly}"`);
      }
      const dstDir = path.join(outDataset, t);
      fs.cpSync(srcDir, dstDir, { recursive: true });
      fs.writeFileSync(path.join(dstDir, "task.toml"), toml, "utf8");
    }
    return outDataset;
  } finally {
    oci.server.close();
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.listStratified) {
    for (const t of STRATIFIED_16_TASKS) {
      console.log(`${t.id.padEnd(28)} | ${t.domain.padEnd(24)} | ${t.category.padEnd(23)} | ${t.base.padEnd(25)} | wd=${t.workdir}`);
    }
    return;
  }
  if (opts.selfTest) {
    await runSelfTest();
    return;
  }
  if (!opts.datasetDir || !opts.outDir) {
    throw new Error("Required: --dataset-dir <dir> --out-dir <dir> (or --self-test / --list-stratified)");
  }
  const taskIds = opts.tasks === "stratified16"
    ? STRATIFIED_16_TASKS.map((t) => t.id)
    : opts.tasks.split(",").map((s) => s.trim()).filter(Boolean);

  const scratch = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), "tofu-harbor-run-"));
  fs.writeFileSync(path.join(scratch, "harbor_agents.py"), renderEphemeralHarborAdapterSource(), "utf8");
  const datasetToRun = opts.pullImages ? await preparePulledDataset(opts, taskIds, scratch) : opts.datasetDir;
  const bridgeHost = opts.bridgeHost || detectBridgeGateway(opts.useSgDocker);
  const wireDir = path.join(opts.outDir, "wire");
  const jobsDir = path.join(opts.outDir, "harbor_jobs");
  fs.mkdirSync(wireDir, { recursive: true });
  fs.mkdirSync(jobsDir, { recursive: true });

  const proxy = await startWireProxy(opts, wireDir);
  try {
    for (const arm of opts.arms) {
      const isPi = arm === "pi";
      const jobName = `arm-${arm}`;
      const harborArgs = [
        opts.uvxBin, "--with", "socksio", "--from", "harbor", "harbor", "run",
        "-p", datasetToRun, "--env", "docker", "--no-force-build", "--delete",
        "--agent-import-path", isPi ? "harbor_agents:PiBenchAgent" : "harbor_agents:TofuBenchAgent",
        "-m", opts.model, "-n", String(opts.concurrency), "-o", jobsDir, "--job-name", jobName,
        ...taskIds.flatMap((t) => ["-i", t]),
      ];
      const env = {
        ...process.env,
        PYTHONPATH: `${scratch}:${process.env.PYTHONPATH || ""}`,
        WIRE_PROXY_BASE_URL: `http://${bridgeHost}:${proxy.port}`,
        PI_RUNTIME_TAR: opts.piTar,
        TOFU_LINUX_BIN: opts.tofuBin,
        TOFU_BENCH_PROFILE: opts.tofuProfile,
        TOFU_BENCH_SANDBOX: opts.tofuSandbox,
        TOFU_BENCH_COMMAND_TIMEOUT: String(opts.tofuCommandTimeout || 0),
        TOFU_BENCH_ARM_TAG: isPi ? "pi" : opts.tofuArmTag,
        PI_BENCH_ARM_TAG: "pi",
        PI_BENCH_VERSION: opts.piVersion,
        BENCH_MODEL: opts.model,
        BENCH_REASONING_EFFORT: opts.reasoningEffort,
        BENCH_MAX_TOKENS: String(opts.maxTokens),
        BENCH_AGENT_TIMEOUT_SEC: String(opts.timeoutSec),
        OPENAI_API_KEY: "harbor-local",
      };
      const armStart = Date.now();
      await new Promise((resolve) => {
        const child = opts.useSgDocker
          ? spawn("sg", ["docker", "-c", harborArgs.map(shQuote).join(" ")], { env, stdio: "inherit" })
          : spawn(harborArgs[0], harborArgs.slice(1), { env, stdio: "inherit" });
        child.on("close", resolve);
      });
      fs.writeFileSync(
        path.join(opts.outDir, `arm-${arm}-wallclock.json`),
        JSON.stringify({ arm, wall_clock_sec: Number(((Date.now() - armStart) / 1000).toFixed(1)) }, null, 2),
      );
    }
    const summary = aggregateDuelSummary(opts, taskIds, jobsDir, wireDir);
    for (const arm of opts.arms) {
      const wcPath = path.join(opts.outDir, `arm-${arm}-wallclock.json`);
      if (fs.existsSync(wcPath) && summary.arms[arm]) {
        summary.arms[arm].job_wall_clock_sec = JSON.parse(fs.readFileSync(wcPath, "utf8")).wall_clock_sec;
      }
    }
    fs.writeFileSync(path.join(opts.outDir, "duel_summary.json"), JSON.stringify(summary, null, 2));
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
