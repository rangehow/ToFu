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
FAILED=0

say() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*"; }
fail() { say "FAIL: $*"; FAILED=1; }

# request PATH OUTFILE -> HTTP status (000 on transport failure)
request() {
    local code
    code="$(curl -sS -m 10 -o "$2" -w '%{http_code}' "$BASE$1" 2>/dev/null)" || code="000"
    printf '%s' "$code"
}

# A Settings API route is present when the server answers anything except
# "route not found" or a server error. 401/403 still prove the route exists and
# authorization is doing its job.
route_exists() {
    local path="$1" code
    code="$(request "$path" "$WORK/body")"
    case "$code" in
        2??|401|403) return 0 ;;
        *) fail "GET $path -> HTTP $code"; return 1 ;;
    esac
}

code="$(request /api/health "$WORK/health")"
if [ "$code" != "200" ] || ! grep -q '"ok":true' "$WORK/health"; then
    fail "GET /api/health -> HTTP $code without ok=true"
fi

code="$(request /api/ready "$WORK/ready")"
if [ "$code" != "200" ] || ! grep -q '"ready":true' "$WORK/ready"; then
    fail "GET /api/ready -> HTTP $code without ready=true"
fi
if ! grep -q '"checks"' "$WORK/ready"; then
    fail "GET /api/ready has no application checks (stale binary)"
fi

code="$(request / "$WORK/root")"
if [ "$code" != "200" ]; then
    fail "GET / -> HTTP $code"
else
    if ! grep -q 'static/vite/' "$WORK/root"; then
        fail "GET / has no Vite asset"
    fi
    if ! grep -q '<script type="module"' "$WORK/root"; then
        fail "GET / has no module application entry"
    fi
    if grep -Eq 'Sign in required|requires a credential|Frontend build unavailable' "$WORK/root"; then
        fail "GET / returned the login or unavailable shell"
    fi
fi

# ── the served frontend bundle ──────────────────────────────────────────────
# A page that mentions `static/vite/` is not a page that loads a built bundle.
# Resolve the served manifest, its entry chunk and the shell's own script srcs,
# and make "a bundle was deployed" a measurement instead of an inference.
SCRIPTS_DIR="$(cd "$(dirname "$0")" && pwd -P)"
DIGEST_TOOL="$SCRIPTS_DIR/frontend_bundle_digest.mjs"
FRONTEND_READY=0
if [ ! -f "$DIGEST_TOOL" ]; then
    fail "cannot read $DIGEST_TOOL, so the served bundle cannot be resolved (broken scripts/ install)"
else
    code="$(request /static/vite/manifest.json "$WORK/vite-manifest.json")"
    if [ "$code" != "200" ]; then
        fail "GET /static/vite/manifest.json -> HTTP $code (no published frontend manifest; the shell would render from a fallback or not at all)"
    else
        if [ -n "${TOFU_SMOKE_FRONTEND_MANIFEST_SHA256:-}" ]; then
            served_sha="$(sha256sum "$WORK/vite-manifest.json" | awk '{print $1}')"
            if [ "$served_sha" != "$TOFU_SMOKE_FRONTEND_MANIFEST_SHA256" ]; then
                fail "GET /static/vite/manifest.json is ${served_sha:0:12} but the published bundle manifest is ${TOFU_SMOKE_FRONTEND_MANIFEST_SHA256:0:12}: the live server is not serving the deployed bundle"
            fi
        fi
        FRONTEND_VERDICT="$(SMOKE_MANIFEST="$WORK/vite-manifest.json" SMOKE_ROOT="$WORK/root" \
            SMOKE_DIGEST_TOOL="$DIGEST_TOOL" node - <<'NODE'
const fs = require("node:fs");
const path = require("node:path");

const fail = (message) => {
  process.stdout.write(`error\t${message.replace(/[\t\r\n]+/g, " ")}\n`);
  process.exit(0);
};

(async () => {
  const modulo = await import(require("node:url").pathToFileURL(process.env.SMOKE_DIGEST_TOOL).href);
  let manifest;
  try {
    manifest = JSON.parse(fs.readFileSync(process.env.SMOKE_MANIFEST, "utf8"));
  } catch (error) {
    fail(`it is not JSON (${error.message})`);
  }
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) fail("it is not a JSON object");
  const entries = Object.keys(manifest).length;
  if (entries === 0) fail("it names no entries");
  const entry = modulo.entryChunk(manifest);
  if (!entry) fail("it names no entry chunk (no 'frontend/src/main.ts' and no entry with isEntry=true)");
  const entryNormalised = String(entry).replace(/^\/+/, "");
  const named = new Set(modulo.referencedFiles(manifest));
  if (!named.has(entryNormalised)) fail(`its entry chunk '${entry}' is not one of its own files`);
  const entryRecord =
    (manifest["frontend/src/main.ts"] && typeof manifest["frontend/src/main.ts"] === "object"
      ? manifest["frontend/src/main.ts"]
      : Object.values(manifest).find(
          (item) => item && typeof item === "object" && String(item.file || "").replace(/^\/+/, "") === entryNormalised
        )) || {};
  const entryDeps = new Set();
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

  let html = "";
  try {
    html = fs.readFileSync(process.env.SMOKE_ROOT, "utf8");
  } catch (error) {
    fail(`GET / could not be read (${error.message})`);
  }
  const sources = [];
  for (const tag of html.match(/<script\b[^>]*>/gi) || []) {
    if (!/type\s*=\s*["']module["']/i.test(tag)) continue;
    const src = (tag.match(/src\s*=\s*["']([^"']+)["']/i) || [])[1];
    if (!src) continue;
    const normalised = src.replace(/^\.?\//, "").split("?")[0].split("#")[0];
    if (/^(?:[a-z]+:)?\/\//i.test(normalised)) continue;
    sources.push({ raw: src, normalised });
  }
  const served = sources.filter((source) => source.normalised.startsWith("static/vite/"));
  if (served.length === 0) {
    fail(`the shell's module scripts (${sources.map((source) => source.raw).join(", ") || "none"}) load nothing from static/vite/, so it is not the application shell of a built bundle`);
  }
  for (const source of served) {
    const inside = source.normalised.slice("static/vite/".length);
    if (!named.has(inside)) {
      fail(`the shell loads '${source.raw}', which the served manifest does not name (a fallback or stale shell: the deployed bundle is not the one being served)`);
    }
  }
  const expected = `static/vite/${String(entry).replace(/^\/+/, "")}`;
  if (!served.some((source) => source.normalised === expected)) {
    fail(`the shell does not load the served manifest's entry chunk '${expected}' (it loads ${served.map((source) => source.raw).join(", ")})`);
  }
  process.stdout.write(`entry\t${entryNormalised}\n`);
  for (const dep of entryDeps) {
    process.stdout.write(`entrydep\t${dep}\n`);
  }
  for (const source of served) {
    process.stdout.write(`scriptsrc\t${source.normalised.slice("static/vite/".length)}\n`);
  }
  process.stdout.write(`files\t${[...named].join(",")}\n`);
})();
NODE
)" || FRONTEND_VERDICT="error	the bundle resolver exited without a verdict"
        FRONTEND_READY=1
    fi
fi

if [ "$FRONTEND_READY" -eq 1 ]; then
    FRONTEND_ENTRY=""
    ENTRY_GRAPH_BYTES=0
    while IFS=$'\t' read -r kind value; do
        case "$kind" in
            error)
                fail "GET /static/vite/manifest.json does not describe a servable bundle: $value"
                FRONTEND_READY=0
                ;;
            entry) FRONTEND_ENTRY="$value" ;;
            entrydep) printf '%s\n' "$value" >>"$WORK/vite-entry-deps" ;;
            scriptsrc) printf '%s\n' "$value" >>"$WORK/vite-scripts" ;;
        esac
    done <<<"$FRONTEND_VERDICT"

    # The entry chunk first: it is the file whose absence produced a 500 on `/`
    # in production. Code-split builds may keep the entry bootstrapper under
    # 1 KiB while dynamically importing the application chunk, so verify each
    # chunk in the entry graph is served JavaScript and require the combined
    # served entry graph to exceed 1 KiB.
    check_bundle_script() { # relative-path label [accumulate-entry-graph]
        local relative="$1" label="$2" accumulate="${3:-0}" status size first
        status="$(request "/static/vite/$relative" "$WORK/bundle-script")"
        if [ "$status" != "200" ]; then
            fail "GET /static/vite/$relative -> HTTP $status ($label)"
            return 0
        fi
        size="$(wc -c <"$WORK/bundle-script" | tr -d ' ')"
        if [ "$size" -eq 0 ]; then
            fail "GET /static/vite/$relative -> 0 bytes ($label; empty JavaScript chunk)"
            return 0
        fi
        first="$(head -c 64 "$WORK/bundle-script" | tr -d '[:space:]' | cut -c1)"
        if [ "$first" = "<" ]; then
            fail "GET /static/vite/$relative served HTML ($label; the bundle is not there)"
            return 0
        fi
        if ! grep -Eq '(function|=>|const |let |var |export |import |class )' "$WORK/bundle-script"; then
            fail "GET /static/vite/$relative is not JavaScript ($label)"
            return 0
        fi
        if [ "$accumulate" = "1" ]; then
            ENTRY_GRAPH_BYTES=$((ENTRY_GRAPH_BYTES + size))
        elif [ "$size" -le 1024 ]; then
            fail "GET /static/vite/$relative -> $size bytes ($label; a real chunk is larger than 1 KiB)"
        fi
    }
    if [ -n "$FRONTEND_ENTRY" ]; then
        check_bundle_script "$FRONTEND_ENTRY" "the manifest entry chunk" 1
        if [ -f "$WORK/vite-entry-deps" ]; then
            while IFS= read -r relative; do
                [ -z "$relative" ] && continue
                check_bundle_script "$relative" "a manifest entry import" 1
            done <"$WORK/vite-entry-deps"
        fi
        if [ "$FAILED" -eq 0 ] && [ "$ENTRY_GRAPH_BYTES" -le 1024 ]; then
            fail "GET /static/vite/$FRONTEND_ENTRY -> $ENTRY_GRAPH_BYTES bytes (the manifest entry chunk; a real entry graph is larger than 1 KiB)"
        fi
    fi
    if [ -f "$WORK/vite-scripts" ]; then
        while IFS= read -r relative; do
            [ "$relative" = "$FRONTEND_ENTRY" ] && continue
            check_bundle_script "$relative" "a module script the shell loads" 0
        done <"$WORK/vite-scripts"
    fi
fi

route_exists /api/v4/server-config
route_exists /api/v4/model-routing

code="$(request /api/v4/auth/mode "$WORK/auth")"
case "$code" in
    2??) : ;;
    *) fail "GET /api/v4/auth/mode -> HTTP $code" ;;
esac

if [ "$FAILED" -ne 0 ]; then
    say "smoke gate failed for $BASE"
    exit 1
fi
say "smoke gate passed: health, ready, app shell, frontend-bundle, server-config, model-routing, auth-mode"
