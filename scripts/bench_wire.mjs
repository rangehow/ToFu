// Benchmark gateway and request auditing. The callers supply their
// existing listener, request overrides, stream marker and audit fields.
import http from "node:http";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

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

export function sha256(input) {
  return crypto.createHash("sha256").update(input).digest("hex");
}

export function stableStringify(val) {
  if (val === null || typeof val !== "object") return JSON.stringify(val);
  if (Array.isArray(val)) return "[" + val.map(stableStringify).join(",") + "]";
  const keys = Object.keys(val).sort();
  return "{" + keys.map((k) => JSON.stringify(k) + ":" + stableStringify(val[k])).join(",") + "}";
}

export function extractSystemText(body) {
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

export function completionFrames(obj, fallbackModel) {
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

export function startBenchProxy(opts, logDir, profile) {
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
      await new Promise((r) => setTimeout(r, profile.releaseDelayMs));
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
              console.error(`[${profile.logName}] rejected fallback (attempt ${attempt}): model=${gotModel} billing=${gotBilling}`);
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
    let sessionId = req.headers["x-opencode-session"] || profile.defaultSession;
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
        profile.prepareRequest?.(parsedReq, origMaxTokens);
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

        const results = profile.inspectToolResults?.(msgs);
        const newToolResults = results?.slice(state.seenToolResultCount);
        if (results) state.seenToolResultCount = results.length;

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
      res.write(profile.streamOpening);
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
            res.end(profile.completionJsonToSse(respObj, opts.model));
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
    server.listen(0, profile.listenHost, () => resolve({ server, port: server.address().port }));
  });
}
