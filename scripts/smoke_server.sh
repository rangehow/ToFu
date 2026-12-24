#!/usr/bin/env bash
# Post-start application smoke gate for one Tofu server.
#
# A live process is not a working application: `/` can return the sign-in page,
# the Vite entry can be missing, or a Settings route can be absent. This gate
# fails before a release is marked ready when any of those is true.
#
# "The Vite entry can be missing" is checked against the SERVED manifest, not
# against a string that happens to be in the HTML. `f021ef08c` stopped tracking
# `static/vite/manifest.json`, so a checkout no longer implies a bundle; the host
# renders the shell from `previous-manifest.json` when the current manifest is
# unusable, so `/` can carry a plausible-looking `static/vite/...` script tag for
# a chunk the current build does not name. This gate therefore resolves the
# served bundle the way a browser would and refuses a fallback shell:
#
#   GET /static/vite/manifest.json        200, JSON, >= 1 entry, an entry chunk
#   GET /static/vite/<entry graph>        200, valid JavaScript (entry + direct
#                                         imports/dynamicImports > 1 KiB combined)
#   GET /                                every module script src it carries is
#                                        named by that manifest, and the manifest
#                                        says EXACTLY ONE entry chunk
#
# `TOFU_SMOKE_FRONTEND_MANIFEST_SHA256` (optional) makes the gate also require the
# served manifest to be the byte sequence the deploy measured and published,
# which is how "the live server serves the published bundle" is proven instead of
# assumed.
#
# Every bundle fact above comes from the URL, never from the filesystem. The
# server's static root is a configuration decision
# (`packages/tofu-server/src/config.rs`: `TOFU_FRONT_STATIC`, else
# `<project_root>/static`, else `<project_root>/current/static`), so reading a
# directory here would test a different directory than the one being served —
# `current/static` is exactly the stale copy a release slot could leave behind.
# Asking the server is also the only way to catch "the file is on disk but the
# route does not answer".
#
# Deliberately ignored: `TOFU_FRONT_STATIC` and `TOFU_PROJECT_PATH`. A shell copy
# of that resolution would be a second definition to drift from `config.rs`, and
# it would still be a guess about the live process — BASE asks the process itself.
#
# Usage: scripts/smoke_server.sh [BASE_URL]
#   BASE_URL defaults to http://127.0.0.1:${PORT:-15000}
set -euo pipefail

BASE="${1:-http://127.0.0.1:${PORT:-15000}}"
BASE="${BASE%/}"

# The scratch root is the caller's business only while it is USABLE. A gate run
# from a deploy that inherited a per-task TMPDIR (a Worker's engine sandbox, whose
# `data/scratch/engine-<pid>-<n>/…` directory is removed at teardown) used to die
# here on `mktemp` with a bare "No such file or directory", which killed the
# deploy with nothing recorded. Say what is wrong, name TMPDIR, and exit 78
# (EX_CONFIG) — distinct from 1, which means a check against the server failed:
# 1 says "the application is broken", 78 says "this gate could not run at all".
SCRATCH="${TMPDIR:-/tmp}"
if [ ! -d "$SCRATCH" ]; then
    printf 'smoke gate: TMPDIR=%s is not a directory, so no scratch directory can be created; set TMPDIR to a writable directory (or unset it to use /tmp)\n' "$SCRATCH" >&2
    exit 78
fi
if [ ! -w "$SCRATCH" ]; then
    printf 'smoke gate: TMPDIR=%s is not writable, so no scratch directory can be created; set TMPDIR to a writable directory (or unset it to use /tmp)\n' "$SCRATCH" >&2
    exit 78
fi
if ! WORK="$(mktemp -d "$SCRATCH/tofu-smoke.XXXXXX" 2>/dev/null)" || [ -z "$WORK" ]; then
    printf 'smoke gate: TMPDIR=%s is not usable: mktemp -d failed there, so the gate cannot run; set TMPDIR to a writable directory (or unset it to use /tmp)\n' "$SCRATCH" >&2
    exit 78
fi
trap 'rm -rf "$WORK"' EXIT

SCRIPTS_DIR="$(cd "$(dirname "$0")" && pwd -P)"
DIGEST_TOOL="$SCRIPTS_DIR/frontend_bundle_digest.mjs"

SMOKE_BASE="$BASE" \
SMOKE_DIGEST_TOOL="$DIGEST_TOOL" \
SMOKE_EXPECTED_MANIFEST_SHA="${TOFU_SMOKE_FRONTEND_MANIFEST_SHA256:-}" \
node - <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
const https = require("node:https");
const { pathToFileURL } = require("node:url");

const base = process.env.SMOKE_BASE;
const digestTool = process.env.SMOKE_DIGEST_TOOL;
const expectedManifestSha = process.env.SMOKE_EXPECTED_MANIFEST_SHA || "";

let failed = false;
function nowHms() {
  const d = new Date();
  const p = (n) => String(n).padStart(2, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}
function say(msg) {
  process.stdout.write(`${nowHms()} ${msg}\n`);
}
function fail(msg) {
  say(`FAIL: ${msg}`);
  failed = true;
}

// Single HTTP/HTTPS GET matching `curl -sS -m 10` (10s I/O timeout, status "000" on error).
function fetchPath(urlPath) {
  return new Promise((resolve) => {
    let target;
    try {
      target = new URL(`${base}${urlPath}`);
    } catch {
      resolve({ status: "000", body: Buffer.alloc(0) });
      return;
    }
    const client = target.protocol === "https:" ? https : http;
    const req = client.get(target, { timeout: 10000 }, (res) => {
      const chunks = [];
      res.on("data", (chunk) => chunks.push(chunk));
      res.on("end", () => {
        resolve({
          status: String(res.statusCode || 0).padStart(3, "0"),
          body: Buffer.concat(chunks),
        });
      });
      res.on("error", () => resolve({ status: "000", body: Buffer.alloc(0) }));
    });
    req.on("timeout", () => {
      req.destroy();
      resolve({ status: "000", body: Buffer.alloc(0) });
    });
    req.on("error", () => resolve({ status: "000", body: Buffer.alloc(0) }));
  });
}

(async () => {
  // Issue all independent endpoint probes concurrently instead of serially
  // forking curl + grep per route.
  const [
    healthRes,
    readyRes,
    rootRes,
    manifestRes,
    serverConfigRes,
    modelRoutingRes,
    authModeRes,
  ] = await Promise.all([
    fetchPath("/api/health"),
    fetchPath("/api/ready"),
    fetchPath("/"),
    fs.existsSync(digestTool) ? fetchPath("/static/vite/manifest.json") : Promise.resolve(null),
    fetchPath("/api/v4/server-config"),
    fetchPath("/api/v4/model-routing"),
    fetchPath("/api/v4/auth/mode"),
  ]);

  const healthText = healthRes.body.toString("utf8");
  if (healthRes.status !== "200" || !healthText.includes('"ok":true')) {
    fail(`GET /api/health -> HTTP ${healthRes.status} without ok=true`);
  }

  const readyText = readyRes.body.toString("utf8");
  if (readyRes.status !== "200" || !readyText.includes('"ready":true')) {
    fail(`GET /api/ready -> HTTP ${readyRes.status} without ready=true`);
  }
  if (!readyText.includes('"checks"')) {
    fail("GET /api/ready has no application checks (stale binary)");
  }

  let authMode = "";
  if (authModeRes.status.startsWith("2")) {
    try {
      const parsedAuth = JSON.parse(authModeRes.body.toString("utf8"));
      authMode = String(
        (parsedAuth && parsedAuth.data && parsedAuth.data.mode) ||
          (parsedAuth && parsedAuth.mode) ||
          ""
      )
        .trim()
        .toLowerCase();
    } catch {}
  }
  const requiresAuth = authMode === "private" || authMode === "multi-user";
  const adminRes = requiresAuth ? await fetchPath("/admin") : null;

  const rootHtml = rootRes.body.toString("utf8");
  let shellHtml = rootHtml;
  let shellLabel = "/";
  if (requiresAuth) {
    if (!(rootRes.status === "401" || rootRes.status === "302" || rootRes.status === "303")) {
      fail(`GET / -> HTTP ${rootRes.status} (expected 401/302/303 auth challenge in ${authMode} mode)`);
    }
    shellLabel = "/admin";
    shellHtml = adminRes ? adminRes.body.toString("utf8") : "";
    if (!adminRes || adminRes.status !== "200") {
      fail(`GET /admin -> HTTP ${adminRes ? adminRes.status : "000"}`);
    } else {
      if (!shellHtml.includes("static/vite/")) {
        fail("GET /admin has no Vite asset");
      }
      if (!shellHtml.includes('<script type="module"')) {
        fail("GET /admin has no module application entry");
      }
    }
  } else if (rootRes.status !== "200") {
    fail(`GET / -> HTTP ${rootRes.status}`);
  } else {
    if (!rootHtml.includes("static/vite/")) {
      fail("GET / has no Vite asset");
    }
    if (!rootHtml.includes('<script type="module"')) {
      fail("GET / has no module application entry");
    }
    if (/Sign in required|requires a credential|Frontend build unavailable/.test(rootHtml)) {
      fail("GET / returned the login or unavailable shell");
    }
  }

  // ── the served frontend bundle ──────────────────────────────────────────
  if (!fs.existsSync(digestTool)) {
    fail(`cannot read ${digestTool}, so the served bundle cannot be resolved (broken scripts/ install)`);
  } else if (manifestRes.status !== "200") {
    fail(`GET /static/vite/manifest.json -> HTTP ${manifestRes.status} (no published frontend manifest; the shell would render from a fallback or not at all)`);
  } else {
    if (expectedManifestSha) {
      const servedSha = crypto.createHash("sha256").update(manifestRes.body).digest("hex");
      if (servedSha !== expectedManifestSha) {
        fail(`GET /static/vite/manifest.json is ${servedSha.slice(0, 12)} but the published bundle manifest is ${expectedManifestSha.slice(0, 12)}: the live server is not serving the deployed bundle`);
      }
    }

    const modulo = await import(pathToFileURL(digestTool).href);
    let bundleError = null;
    let manifest = null;
    try {
      manifest = JSON.parse(manifestRes.body.toString("utf8"));
    } catch (error) {
      bundleError = `it is not JSON (${error.message})`;
    }
    if (!bundleError && (!manifest || typeof manifest !== "object" || Array.isArray(manifest))) {
      bundleError = "it is not a JSON object";
    }
    if (!bundleError && Object.keys(manifest).length === 0) {
      bundleError = "it names no entries";
    }
    let entryNormalised = "";
    const entryDeps = new Set();
    let servedScripts = [];
    if (!bundleError) {
      const entry = modulo.entryChunk(manifest);
      if (!entry) {
        bundleError = "it names no entry chunk (no 'frontend/src/main.ts' and no entry with isEntry=true)";
      } else {
        entryNormalised = String(entry).replace(/^\/+/, "");
        const named = new Set(modulo.referencedFiles(manifest));
        if (!named.has(entryNormalised)) {
          bundleError = `its entry chunk '${entry}' is not one of its own files`;
        } else {
          const entryRecord =
            (manifest["frontend/src/main.ts"] && typeof manifest["frontend/src/main.ts"] === "object"
              ? manifest["frontend/src/main.ts"]
              : Object.values(manifest).find(
                  (item) => item && typeof item === "object" && String(item.file || "").replace(/^\/+/, "") === entryNormalised
                )) || {};
          for (const field of ["imports", "dynamicImports"]) {
            const list = Array.isArray(entryRecord[field]) ? entryRecord[field] : [];
            for (const key of list) {
              const target = manifest[key];
              if (target && typeof target === "object" && typeof target.file === "string") {
                const depFile = target.file.replace(/^\/+/, "");
                if (depFile && depFile !== entryNormalised && /\.m?js$/i.test(depFile)) {
                  entryDeps.add(depFile);
                }
              }
            }
          }

          const sources = [];
          for (const tag of shellHtml.match(/<script\b[^>]*>/gi) || []) {
            if (!/type\s*=\s*["']module["']/i.test(tag)) continue;
            const src = (tag.match(/src\s*=\s*["']([^"']+)["']/i) || [])[1];
            if (!src) continue;
            const normalised = src.replace(/^\.?\//, "").split("?")[0].split("#")[0];
            if (/^(?:[a-z]+:)?\/\//i.test(normalised)) continue;
            sources.push({ raw: src, normalised });
          }
          const served = sources.filter((source) => source.normalised.startsWith("static/vite/"));
          const adminRecord =
            manifest["frontend/src/admin.ts"] && typeof manifest["frontend/src/admin.ts"] === "object"
              ? manifest["frontend/src/admin.ts"]
              : null;
          const expectedShellEntry = requiresAuth
            ? (adminRecord && typeof adminRecord.file === "string"
                ? adminRecord.file.replace(/^\/+/, "")
                : "")
            : entryNormalised;
          if (served.length === 0) {
            bundleError = `the ${shellLabel} shell's module scripts (${sources.map((source) => source.raw).join(", ") || "none"}) load nothing from static/vite/, so it is not the application shell of a built bundle`;
          } else {
            for (const source of served) {
              const inside = source.normalised.slice("static/vite/".length);
              if (!named.has(inside)) {
                bundleError = `the ${shellLabel} shell loads '${source.raw}', which the served manifest does not name (a fallback or stale shell: the deployed bundle is not the one being served)`;
                break;
              }
            }
            if (!bundleError && expectedShellEntry) {
              const expected = `static/vite/${expectedShellEntry}`;
              if (!served.some((source) => source.normalised === expected)) {
                bundleError = `the ${shellLabel} shell does not load the served manifest's entry chunk '${expected}' (it loads ${served.map((source) => source.raw).join(", ")})`;
              } else {
                servedScripts = served.map((source) => source.normalised.slice("static/vite/".length));
              }
            } else if (!bundleError) {
              servedScripts = served.map((source) => source.normalised.slice("static/vite/".length));
            }
          }
        }
      }
    }

    if (bundleError) {
      fail(`GET /static/vite/manifest.json does not describe a servable bundle: ${bundleError.replace(/[\t\r\n]+/g, " ")}`);
    } else if (entryNormalised) {
      const checks = [
        { relative: entryNormalised, label: "the manifest entry chunk", accumulate: true },
        ...[...entryDeps].map((relative) => ({ relative, label: "a manifest entry import", accumulate: true })),
        ...servedScripts
          .filter((relative) => relative !== entryNormalised)
          .map((relative) => ({ relative, label: "a module script the shell loads", accumulate: false })),
      ];
      const fetched = await Promise.all(checks.map((item) => fetchPath(`/static/vite/${item.relative}`)));
      let entryGraphBytes = 0;
      let chunkFailed = false;
      for (let i = 0; i < checks.length; i += 1) {
        const { relative, label, accumulate } = checks[i];
        const res = fetched[i];
        if (res.status !== "200") {
          fail(`GET /static/vite/${relative} -> HTTP ${res.status} (${label})`);
          chunkFailed = true;
          continue;
        }
        const size = res.body.length;
        if (size === 0) {
          fail(`GET /static/vite/${relative} -> 0 bytes (${label}; empty JavaScript chunk)`);
          chunkFailed = true;
          continue;
        }
        const first = res.body.subarray(0, 64).toString("utf8").replace(/\s+/g, "")[0] || "";
        if (first === "<") {
          fail(`GET /static/vite/${relative} served HTML (${label}; the bundle is not there)`);
          chunkFailed = true;
          continue;
        }
        const text = res.body.toString("utf8");
        if (!/(function|=>|const |let |var |export |import |class )/.test(text)) {
          fail(`GET /static/vite/${relative} is not JavaScript (${label})`);
          chunkFailed = true;
          continue;
        }
        if (accumulate) {
          entryGraphBytes += size;
        } else if (size <= 1024) {
          fail(`GET /static/vite/${relative} -> ${size} bytes (${label}; a real chunk is larger than 1 KiB)`);
          chunkFailed = true;
        }
      }
      if (!failed && !chunkFailed && entryGraphBytes <= 1024) {
        fail(`GET /static/vite/${entryNormalised} -> ${entryGraphBytes} bytes (the manifest entry chunk; a real entry graph is larger than 1 KiB)`);
      }
    }
  }

  for (const [routePath, res] of [
    ["/api/v4/server-config", serverConfigRes],
    ["/api/v4/model-routing", modelRoutingRes],
  ]) {
    const code = res.status;
    if (!(code.startsWith("2") || code === "401" || code === "403")) {
      fail(`GET ${routePath} -> HTTP ${code}`);
    }
  }

  if (!authModeRes.status.startsWith("2")) {
    fail(`GET /api/v4/auth/mode -> HTTP ${authModeRes.status}`);
  }

  if (failed) {
    say(`smoke gate failed for ${base}`);
    process.exitCode = 1;
    return;
  }
  say("smoke gate passed: health, ready, app shell, frontend-bundle, server-config, model-routing, auth-mode");
})();
NODE
