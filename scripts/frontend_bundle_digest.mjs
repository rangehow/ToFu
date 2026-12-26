#!/usr/bin/env node
// One implementation of "what frontend bundle is this, exactly?", shared by the
// three places that have to agree about it:
//
//   scripts/build_release_binaries.sh   records it in the build receipt
//   scripts/deploy_local.sh             re-measures it (gate) and asserts it
//   (tests)                             pin the same numbers offline
//
// Why this file exists: `f021ef08c` stopped tracking `static/vite/manifest.json`
// because it is pure build output that had only churned in key ORDER. That was
// right for the commit, and it removed an incidental guarantee — a checkout
// used to *have* a manifest, so a missing one was unusual — and nothing replaced
// it. A deploy could then serve `/` from whatever `static/vite/` happened to
// contain, or from the host's own `previous-manifest.json` fallback, and no
// receipt could tell a freshly built bundle from a stale or absent one. A named
// measurement is that guarantee, made explicit.
//
// ── What is measured, and why it is enough ──────────────────────────────────
//
// `manifestSha256` is sha256 of `static/vite/manifest.json` itself. Vite writes
// that file from the build graph, so its bytes pin the name -> hashed-file map
// the server renders `<script>`/`<link>` tags from: which chunks exist, which
// one is the entry, and every import/stylesheet/font edge between them. (This is
// the file whose key ORDER used to churn the tree; a digest of it is exact, so
// the ordering question does not come back — different order means different
// bundle only if the bytes differ, which is what a digest should say.)
//
// `treeSha256` folds that digest together with per-file digests of every file the
// manifest NAMES — union over all entries of `file`, `css[]` and `assets[]`,
// transitively reachable through `imports`/`dynamicImports` because those name
// other entries of the same manifest:
//
//   sha256( "tofu.frontend-bundle/v1\n"
//           "manifest <manifestSha256>\n"
//           for each referenced path in byte order: "<path>\t<size>\t<sha256>\n" )
//
// Together they answer the question the deploy actually has: is the bundle that
// will be served the bundle that was built and published? The manifest digest
// pins the graph, the per-file digests pin every byte the graph reaches, so
// "same names, different content" (a half-written chunk, a hand-patched asset, a
// bundle from another build that kept its hashes) needs a sha256 collision to
// pass. Files the manifest does not name are deliberately NOT folded in: the
// served shell renders tags from the manifest entry, so an unreferenced leftover
// in `assets/` cannot be requested by the page at all — including it would
// instead make the digest sensitive to retention/GC bookkeeping that changes
// nothing a browser can load. Byte-order sorting makes the digest independent of
// directory iteration order.
//
// Usage:
//   node scripts/frontend_bundle_digest.mjs [--project DIR] [--path static/vite]
//                                           [--quiet]
//   stdout: one-line JSON (see `document` below)
//   exit 0 ok
//   exit 28 `frontend-bundle-missing`    no manifest at all (nothing to serve)
//   exit 29 `frontend-bundle-malformed`  the manifest does not describe a
//                                        servable bundle (bad JSON, no entries,
//                                        no entry chunk, or it names a file that
//                                        is not on disk)
//   exit 35 `frontend-bundle-stale`      with `--check-freshness`: frontend
//                                        authoring sources changed or are newer
//                                        than `static/vite/manifest.json`
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

export const SCHEMA = "tofu.frontend-bundle/v1";
export const GATE_EXIT = {
  "frontend-bundle-missing": 28,
  "frontend-bundle-malformed": 29,
  "frontend-bundle-stale": 35,
};

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const AUTHORING_INPUTS_REL = "frontend/authoring-inputs.json";
const AUTHORING_DIGEST_FIELD = "tofuAuthoringSha256";
const DEFAULT_MAIN_ENTRY = "frontend/src/main.ts";

function parseArgs(argv) {
  const options = {
    project: path.resolve(SCRIPT_DIR, ".."),
    bundlePath: "static/vite",
    quiet: false,
    checkFreshness: false,
  };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    switch (arg) {
      case "--project":
        options.project = path.resolve(argv[++index] || ".");
        break;
      case "--path":
        options.bundlePath = String(argv[++index] || "static/vite").replace(/\/+$/, "");
        break;
      case "--quiet":
        options.quiet = true;
        break;
      case "--check-freshness":
        options.checkFreshness = true;
        break;
      case "-h":
      case "--help":
        options.help = true;
        break;
      default:
        return { error: `unknown argument '${arg}'` };
    }
  }
  return options;
}

function refuse(gate, detail) {
  process.stderr.write(`${gate}: ${detail}\n`);
  process.exit(GATE_EXIT[gate] || 1);
}

const sha256 = (bytes) => crypto.createHash("sha256").update(bytes).digest("hex");

// A manifest path is relative to the bundle directory and must stay inside it:
// a `../` in build output is not something a deploy should follow.
function safeRelative(value) {
  const normalised = String(value).replace(/\\/g, "/").replace(/^\/+/, "");
  if (!normalised || normalised.split("/").includes("..") || path.isAbsolute(normalised)) {
    return null;
  }
  return normalised;
}

/** Every file the manifest names, deduplicated, in byte order. */
export function referencedFiles(manifest) {
  const files = new Set();
  for (const entry of Object.values(manifest)) {
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) continue;
    const push = (value) => {
      if (typeof value !== "string") return;
      const relative = safeRelative(value);
      if (relative) files.add(relative);
    };
    push(entry.file);
    for (const key of ["css", "assets"]) {
      if (Array.isArray(entry[key])) entry[key].forEach(push);
    }
  }
  return [...files].sort((left, right) => Buffer.compare(Buffer.from(left), Buffer.from(right)));
}

/** The entry chunk the served shell renders as `<script type="module">`. */
export function entryChunk(manifest) {
  const named = manifest["frontend/src/main.ts"];
  if (named && typeof named === "object" && typeof named.file === "string") return named.file;
  const entries = Object.values(manifest).filter(
    (entry) => entry && typeof entry === "object" && entry.isEntry === true && typeof entry.file === "string",
  );
  if (entries.length === 0) return "";
  const main = entries.find((entry) => entry.file.startsWith("assets/main-"));
  return (main || entries[0]).file;
}

export function measureBundle(project, bundlePath = "static/vite") {
  const bundleDir = path.resolve(project, bundlePath);
  const manifestPath = path.join(bundleDir, "manifest.json");
  const relativeManifestPath = path.posix.join(String(bundlePath).replace(/\\/g, "/"), "manifest.json");
  let raw;
  try {
    raw = fs.readFileSync(manifestPath);
  } catch (error) {
    refuse(
      "frontend-bundle-missing",
      `${relativeManifestPath} is not readable (${error.code || error.message}); nothing can serve the application shell from this checkout`,
    );
  }
  let manifest;
  try {
    manifest = JSON.parse(raw.toString("utf8"));
  } catch (error) {
    refuse("frontend-bundle-malformed", `${relativeManifestPath} is not JSON (${error.message})`);
  }
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) {
    refuse("frontend-bundle-malformed", `${relativeManifestPath} is not a JSON object`);
  }
  const entries = Object.keys(manifest).length;
  if (entries === 0) {
    refuse("frontend-bundle-malformed", `${relativeManifestPath} names no entries, so it describes no bundle`);
  }
  const files = referencedFiles(manifest);
  if (files.length === 0) {
    refuse(
      "frontend-bundle-malformed",
      `${relativeManifestPath} names no asset files (no 'file', 'css' or 'assets' anywhere), so it describes no bundle`,
    );
  }
  const entry = entryChunk(manifest);
  if (!entry) {
    refuse(
      "frontend-bundle-malformed",
      `${relativeManifestPath} has no entry chunk (no 'frontend/src/main.ts' and no entry with isEntry=true)`,
    );
  }

  const digest = crypto.createHash("sha256");
  const manifestSha256 = sha256(raw);
  digest.update(`${SCHEMA}\n`);
  digest.update(`manifest ${manifestSha256}\n`);
  let bytes = 0;
  for (const relative of files) {
    const file = path.join(bundleDir, relative);
    let content;
    try {
      content = fs.readFileSync(file);
    } catch (error) {
      refuse(
        "frontend-bundle-malformed",
        `${relativeManifestPath} names '${relative}', which is not readable on disk (${error.code || error.message}); the bundle it describes cannot be served`,
      );
    }
    bytes += content.length;
    digest.update(`${relative}\t${content.length}\t${sha256(content)}\n`);
  }

  return {
    schema: SCHEMA,
    path: String(bundlePath).replace(/\\/g, "/"),
    manifestPath: relativeManifestPath,
    manifestSha256,
    treeSha256: digest.digest("hex"),
    files: files.length,
    bytes,
    entries,
    entryChunk: entry,
  };
}

function listFilesSync(directory, prefix = "") {
  let rows;
  try {
    rows = fs.readdirSync(directory, { withFileTypes: true });
  } catch (error) {
    if (error && error.code === "ENOENT") return [];
    throw error;
  }
  const output = [];
  for (const row of rows) {
    if (row.isSymbolicLink()) continue;
    const name = prefix ? `${prefix}/${row.name}` : row.name;
    if (row.isDirectory()) {
      output.push(...listFilesSync(path.join(directory, row.name), name));
    } else if (row.isFile()) {
      output.push(name);
    }
  }
  return output;
}

/**
 * Collect frontend authoring input paths matching `scripts/build_frontend.mjs`
 * (`frontend/authoring-inputs.json` configPaths + non-test files under `frontend/src/`).
 */
export function listAuthoringInputs(project) {
  const authoringPath = path.join(project, ...AUTHORING_INPUTS_REL.split("/"));
  const srcRoot = path.join(project, "frontend", "src");
  const hasAuthoringFile = fs.existsSync(authoringPath);
  const hasSrcDir = fs.existsSync(srcRoot);
  if (!hasAuthoringFile && !hasSrcDir) {
    return {
      hasSources: false,
      hasAuthoringFile: false,
      mainEntry: DEFAULT_MAIN_ENTRY,
      inputs: [],
    };
  }

  let configPaths = [];
  let sourceSuffixes = null;
  let mainEntry = DEFAULT_MAIN_ENTRY;
  if (hasAuthoringFile) {
    const parsed = JSON.parse(fs.readFileSync(authoringPath, "utf8"));
    if (Array.isArray(parsed.configPaths)) {
      configPaths = parsed.configPaths;
    }
    if (Array.isArray(parsed.sourceSuffixes)) {
      sourceSuffixes = new Set(parsed.sourceSuffixes.map((s) => String(s).toLowerCase()));
    }
    if (parsed.entries && typeof parsed.entries.main === "string" && parsed.entries.main) {
      mainEntry = parsed.entries.main;
    }
  }

  const inputs = [];
  for (const rel of configPaths) {
    const abs = path.join(project, ...String(rel).split("/"));
    try {
      if (fs.statSync(abs).isFile()) inputs.push(String(rel));
    } catch (error) {
      if (!error || error.code !== "ENOENT") throw error;
    }
  }
  if (hasSrcDir) {
    for (const rel of listFilesSync(srcRoot)) {
      const basename = rel.slice(rel.lastIndexOf("/") + 1);
      const lower = basename.toLowerCase();
      if (lower.includes(".test.") || lower.includes(".spec.")) continue;
      if (sourceSuffixes) {
        const dot = basename.lastIndexOf(".");
        const suffix = dot >= 0 ? basename.slice(dot).toLowerCase() : "";
        if (!sourceSuffixes.has(suffix)) continue;
      }
      inputs.push(`frontend/src/${rel}`);
    }
  }
  inputs.sort();
  return {
    hasSources: inputs.length > 0,
    hasAuthoringFile,
    mainEntry,
    inputs,
  };
}

/**
 * Compute the exact `tofu-vite-authoring-v1` digest that `scripts/build_frontend.mjs`
 * stamps into `manifest[mainEntry].tofuAuthoringSha256`.
 */
export function computeAuthoringDigest(project) {
  const listed = listAuthoringInputs(project);
  const digest = crypto.createHash("sha256");
  digest.update(Buffer.from("tofu-vite-authoring-v1\0", "utf8"));
  for (const rel of listed.inputs) {
    digest.update(Buffer.from(rel, "utf8"));
    digest.update(Buffer.from([0]));
    digest.update(fs.readFileSync(path.join(project, ...rel.split("/"))));
    digest.update(Buffer.from([0]));
  }
  return {
    ...listed,
    digest: digest.digest("hex"),
  };
}

/**
 * Verify that `static/vite/manifest.json` is fresh relative to `frontend/src/`
 * and `frontend/authoring-inputs.json`.
 *
 * Uses the exact recorded `tofuAuthoringSha256` content digest when present in
 * the manifest (immune to `git checkout` mtime noise and catches backdated edits),
 * and falls back to `mtimeMs` comparison when the manifest predates that field.
 */
export function checkBundleFreshness(project, bundlePath = "static/vite") {
  const bundleDir = path.resolve(project, bundlePath);
  const manifestPath = path.join(bundleDir, "manifest.json");
  const relativeManifestPath = path.posix.join(String(bundlePath).replace(/\\/g, "/"), "manifest.json");
  const manifestStat = fs.statSync(manifestPath);
  const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));

  const listed = listAuthoringInputs(project);
  if (!listed.hasSources) {
    return {
      fresh: true,
      mode: "no-authoring-sources",
      newerFiles: [],
    };
  }

  const newer = [];
  for (const rel of listed.inputs) {
    const abs = path.join(project, ...rel.split("/"));
    try {
      const info = fs.statSync(abs);
      if (info.mtimeMs > manifestStat.mtimeMs) {
        newer.push({ path: rel, mtimeMs: info.mtimeMs });
      }
    } catch (error) {
      if (!error || error.code !== "ENOENT") throw error;
    }
  }
  newer.sort((a, b) => b.mtimeMs - a.mtimeMs || a.path.localeCompare(b.path));
  const newerFiles = newer.map((item) => item.path);

  const recorded = manifest?.[listed.mainEntry]?.[AUTHORING_DIGEST_FIELD];
  if (typeof recorded === "string" && recorded.length > 0 && listed.hasAuthoringFile) {
    const current = computeAuthoringDigest(project).digest;
    if (current === recorded) {
      return {
        fresh: true,
        mode: "authoring-digest",
        recordedAuthoringSha256: recorded,
        currentAuthoringSha256: current,
        newerFiles,
      };
    }
    const sample = newerFiles.length > 0
      ? ` (newer sources: ${newerFiles.slice(0, 5).join(", ")}${newerFiles.length > 5 ? `, +${newerFiles.length - 5} more` : ""})`
      : "";
    return {
      fresh: false,
      mode: "authoring-digest",
      recordedAuthoringSha256: recorded,
      currentAuthoringSha256: current,
      newerFiles,
      detail: `${relativeManifestPath} ${AUTHORING_DIGEST_FIELD} ${recorded.slice(0, 12)} != current frontend sources ${current.slice(0, 12)}${sample}; rebuild with './scripts/deploy_local.sh --frontend-only', re-run without --skip-frontend, or pass --allow-stale-frontend to override`,
    };
  }

  if (newerFiles.length > 0) {
    const sample = `${newerFiles.slice(0, 5).join(", ")}${newerFiles.length > 5 ? `, +${newerFiles.length - 5} more` : ""}`;
    return {
      fresh: false,
      mode: "mtime",
      newerFiles,
      detail: `frontend source(s) newer than ${relativeManifestPath}: ${sample}; rebuild with './scripts/deploy_local.sh --frontend-only', re-run without --skip-frontend, or pass --allow-stale-frontend to override`,
    };
  }

  return {
    fresh: true,
    mode: "mtime",
    newerFiles: [],
  };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));

if (isMain) {
  const options = parseArgs(process.argv.slice(2));
  if (options.help) {
    process.stdout.write(
      "usage: node scripts/frontend_bundle_digest.mjs [--project DIR] [--path static/vite] [--check-freshness] [--quiet]\n",
    );
    process.exit(0);
  }
  if (options.error) {
    process.stderr.write(`frontend_bundle_digest: ${options.error}\n`);
    process.exit(2);
  }
  const document = measureBundle(options.project, options.bundlePath);
  if (options.checkFreshness) {
    const freshness = checkBundleFreshness(options.project, options.bundlePath);
    if (!freshness.fresh) {
      refuse("frontend-bundle-stale", freshness.detail);
    }
  }
  if (!options.quiet) process.stdout.write(`${JSON.stringify(document)}\n`);
  process.exit(0);
}
