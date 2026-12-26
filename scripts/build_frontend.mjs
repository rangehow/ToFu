#!/usr/bin/env node

import { createHash } from 'node:crypto';
import { spawn } from 'node:child_process';
import { build } from 'vite';
import {
  mkdir, mkdtemp, readFile, readdir, rm, stat, utimes,
} from 'node:fs/promises';
import { dirname, join, relative, resolve } from 'node:path';
import { composeRuntime } from './compose_frontend_runtime.mjs';
import { composeStyles } from './compose_frontend_styles.mjs';
import { createViteArtifactValidator, portableViteManifest, safeViteAsset } from './vite_asset_manifest.mjs';
import { publishViteGeneration } from './vite_asset_publication.mjs';
import { syncFrontendVendorAssets } from './frontend_vendor_assets.mjs';

import { generateSystemNotePresentation } from './gen_system_note_presentation.mjs';
import { syncSystemNotePresentationEmbed } from './check_note_presentation_parity.mjs';
import { composeSettingsPanels } from './compose_settings_panels.mjs';
import {
  generateI18nContract,
  readI18nCatalog,
} from './gen_i18n_contract.mjs';
import {
  planDanglingRetainedDeletions,
  planRetentionDeletions,
  referencedAssets,
  retentionPolicyFromEnvironment,
} from './vite_asset_retention.mjs';

const root = resolve(import.meta.dirname, '..');

await import('../frontend/scripts/generate-rich-response.mjs');
// The ship coordinator supplies an isolated project root. Keep the regular
// npm build and prepare-frontend entry points on the checkout by default.
const [mode, stage, ...extra] = process.argv.slice(2);
if (mode !== undefined && (mode !== '--stage' || !stage || extra.length)) {
  throw new Error('usage: build_frontend.mjs [--stage PROJECT_DIR]');
}
const liveDir = join(stage ? resolve(stage) : root, 'static', 'vite');
const assetsDir = join(liveDir, 'assets');
const authoringDigestField = 'tofuAuthoringSha256';
const authoringInputs = JSON.parse(await readFile(
  join(root, 'frontend', 'authoring-inputs.json'), 'utf8',
));
if (!Array.isArray(authoringInputs.configPaths)
    || !Array.isArray(authoringInputs.sourceSuffixes)) {
  throw new Error('frontend/authoring-inputs.json has an invalid shape');
}
const requiredEntries = Object.values(authoringInputs.entries);
const artifactValidator = createViteArtifactValidator(requiredEntries);
const mainEntry = authoringInputs.entries.main;
const authoringConfigPaths = authoringInputs.configPaths;
const authoringSuffixes = new Set(authoringInputs.sourceSuffixes);

async function readJson(path) {
  return JSON.parse(await readFile(path, 'utf8'));
}

async function listFiles(directory, prefix = '') {
  let rows = [];
  try {
    rows = await readdir(directory, { withFileTypes: true });
  } catch (error) {
    if (error && error.code === 'ENOENT') return [];
    throw error;
  }
  const subdirs = [];
  const output = [];
  for (const row of rows) {
    const name = prefix ? `${prefix}/${row.name}` : row.name;
    if (row.isDirectory()) subdirs.push(listFiles(join(directory, row.name), name));
    else if (row.isFile()) output.push(name);
  }
  if (subdirs.length) {
    for (const nested of await Promise.all(subdirs)) {
      output.push(...nested);
    }
  }
  return output;
}

async function readViteAuthoringDigest() {
  const [configEntries, srcFiles] = await Promise.all([
    Promise.all(authoringConfigPaths.map(async (relativePath) => {
      try {
        const info = await stat(join(root, ...relativePath.split('/')));
        return info.isFile() ? relativePath : null;
      } catch (error) {
        if (!error || error.code !== 'ENOENT') throw error;
        return null;
      }
    })),
    listFiles(join(root, 'frontend', 'src')),
  ]);
  const inputs = configEntries.filter(Boolean);
  for (const relativePath of srcFiles) {
    const basename = relativePath.slice(relativePath.lastIndexOf('/') + 1);
    const lower = basename.toLowerCase();
    // Test/spec files are not Vite module-graph inputs; exclude them so a
    // test-only commit does not force a full bundle rebuild.
    if (lower.includes('.test.') || lower.includes('.spec.')) continue;
    const dot = basename.lastIndexOf('.');
    const suffix = dot >= 0 ? basename.slice(dot).toLowerCase() : '';
    if (authoringSuffixes.has(suffix)) {
      inputs.push(`frontend/src/${relativePath}`);
    }
  }
  inputs.sort();
  const contents = await Promise.all(
    inputs.map((relativePath) => readFile(join(root, ...relativePath.split('/')))),
  );
  const digest = createHash('sha256');
  digest.update(Buffer.from('tofu-vite-authoring-v1\0', 'utf8'));
  for (let index = 0; index < inputs.length; index += 1) {
    digest.update(Buffer.from(inputs[index], 'utf8'));
    digest.update(Buffer.from([0]));
    digest.update(contents[index]);
    digest.update(Buffer.from([0]));
  }
  return digest.digest('hex');
}

/* Baseline bundle-size guard, post-manifest-validation: assert the primary
 * entry's gzip size stays under a ratcheted ceiling so an unbounded bundle
 * regression fails the build rather than slipping through unchecked. This is
 * deliberately lean — a single first-paint guard, not the full budget
 * framework; broader budget checks stay opt-in via their own CI target. The
 * ceiling is overridable via TOFU_BUILD_MAIN_MAX_KIB.
 * 622 (from 620, 2026-11-13): the office world became the default landing, so
 * first paint now carries the lazy world-loader entry and the office-facts
 * client (the office itself stays a lazy chunk). 623 (2026-11-14): cross-tab
 * crash detection, so that a crashed tab the owner closed is still recorded;
 * sizes and alternatives: docs/FRONTEND_ARCHITECTURE.md, "First-paint
 * ceiling". 630 (owner decision 2026-11-24): NOT bundle growth — Node 22's
 * zlib (motley/zlib-ng) gzips the SAME startup graph ~3.5 KiB larger than the
 * classic zlib the 623 ceiling was calibrated on (committed graph: 625.9 KiB
 * under node 22.6, 622.4 under classic zlib; pruned graph 626.0). The ceiling
 * follows the measuring toolchain so the ratchet keeps catching real growth
 * instead of failing every build. 628 (owner decision 2026-11-27): the css,
 * markdown and ini grammars moved to the shared lazy highlight.js chunk, so
 * the measured startup graph fell from 631.2 to 627.4 KiB. The ceiling
 * ratchets down to lock that structural saving in; the restart policy below
 * keeps an overage from blocking a restart. 508 (Wave P1, 2026-12-14):
 * lazy-split rich-response, rich tool-round presenters, highlight.js core +
 * grammars, model-brand-icons, 13 non-startup API endpoint domains, retained
 * swarm/presence/mobile-panels/upload-preview runtime bundles, inline editor,
 * coordination tool cards, cache-break dictionary, and human-guidance actions,
 * and compiled CONVERSATION_SYNC_SCHEMAS to direct TS validators, cutting
 * main.ts from 627.9 to 488.4 KiB gzip (-139.5 KiB / -22.2%). */
const BUILD_MAIN_MAX_KIB = Math.max(1,
  Number.parseInt(process.env.TOFU_BUILD_MAIN_MAX_KIB || '', 10) || 508);

/* Owner decision 2026-11-27: a restart must never be refused because the
 * startup graph crossed this ceiling. Automatic artifact preparation
 * (`tofu ctl prepare-frontend`, used by the in-app restart and the
 * post-landing refresh) builds with TOFU_FRONTEND_BUDGET_POLICY=report: the
 * complete, validated, canary-passing graph is published and the overage is
 * reported as TOFU_BUNDLE_BUDGET_VIOLATION, while an explicit
 * `npm run build:frontend` keeps the default `enforce` and exits nonzero.
 * The measurement stays the ratchet signal; it is not a boot prerequisite. */
const BUDGET_POLICY = (() => {
  const value = (process.env.TOFU_FRONTEND_BUDGET_POLICY || 'enforce').trim().toLowerCase();
  if (value !== 'enforce' && value !== 'report') {
    throw new Error(`unknown TOFU_FRONTEND_BUDGET_POLICY ${JSON.stringify(value)}; `
      + "expected 'enforce' or 'report'");
  }
  return value;
})();

async function runBundleBudget(manifest, artifactDir) {
  const [{ gzip }, { promisify }] = await Promise.all([
    import('node:zlib'),
    import('node:util'),
  ]);
  const gzipAsync = promisify(gzip);
  const failures = [];
  const entryAssets = requiredEntries.map((entry) => {
    const pending = [entry];
    if (authoringInputs.startupDynamicImports?.includes(entry)) {
      pending.push(...(manifest[entry]?.dynamicImports || []));
    }
    const seen = new Set();
    const assets = new Set();
    while (pending.length) {
      const key = pending.pop();
      if (seen.has(key)) continue;
      seen.add(key);
      const row = manifest[key];
      const asset = row && safeViteAsset(artifactDir, row.file);
      if (!asset) throw new Error(`frontend bundle budget: missing startup owner ${key}`);
      assets.add(asset);
      pending.push(...(row.imports || []));
    }
    return { entry, assets };
  });
  const uniqueAssets = [...new Set(entryAssets.flatMap(({ assets }) => [...assets]))];
  const gzippedSizes = new Map(await Promise.all(
    uniqueAssets.map(async (asset) => {
      const compressed = await gzipAsync(await readFile(join(artifactDir, asset)), { level: 9 });
      return [asset, compressed.length];
    }),
  ));
  for (const { entry, assets } of entryAssets) {
    let bytes = 0;
    for (const asset of assets) bytes += gzippedSizes.get(asset);
    const kib = bytes / 1024;
    process.stdout.write(`bundle budget: ${entry} = ${kib.toFixed(1)} KiB gzip `
      + `(ceiling ${BUILD_MAIN_MAX_KIB} KiB)\n`);
    if (kib > BUILD_MAIN_MAX_KIB) {
      failures.push({
        entry,
        measuredKiB: Number(kib.toFixed(1)),
        ceilingKiB: BUILD_MAIN_MAX_KIB,
        overKiB: Number((kib - BUILD_MAIN_MAX_KIB).toFixed(1)),
      });
    }
  }
  // Critical CSS ships to every session but historically sat outside the
  // JS startup accounting above; report its gzip size in the same log so
  // growth is visible. Enforcement stays with the raw-byte sheet budgets
  // in scripts/check_style_tokens.mjs — no second ceiling is invented here.
  const cssSheets = await Promise.all(['styles.css'].map(async (sheet) => {
    try {
      const compressed = await gzipAsync(await readFile(join(root, 'static', sheet)), { level: 9 });
      return { sheet, bytes: compressed.length };
    } catch {
      return null;
    }
  }));
  for (const row of cssSheets) {
    if (!row) continue;
    process.stdout.write(`bundle budget: ${row.sheet} = ${(row.bytes / 1024).toFixed(1)} KiB gzip `
      + `(critical CSS, reported)\n`);
  }
  if (!failures.length) return;
  const detail = 'frontend bundle budget rejected the published graph: '
    + failures.map(row => `${row.entry} is ${row.overKiB} KiB over the build ceiling`)
      .join('; ');
  if (BUDGET_POLICY === 'enforce') throw new Error(detail);
  process.stdout.write(`TOFU_BUNDLE_BUDGET_VIOLATION `
    + `${JSON.stringify({ detail, violations: failures })}\n`);
  process.stderr.write('bundle budget violation published under automatic artifact '
    + `preparation: ${detail}\n`);
}

/** An explicit Playwright Node, or this process's binary when it really is
 *  Node. Empty means "let Playwright resolve its own driver", the correct
 *  fallback when ``process.execPath`` is a loader wrapper instead of Node. */
/** Mirrors ``EXIT_CHROMIUM_UNAVAILABLE`` in scripts/frontend_bundle_canary.mjs. */
const CANARY_EXIT_CHROMIUM_UNAVAILABLE = 69;

/** A missing host prerequisite, reported as one message, not a stack trace. */
class BuildPrerequisiteError extends Error {}

async function runBundleCanary(artifactDir) {
  const script = join(root, 'scripts', 'frontend_bundle_canary.mjs');
  await new Promise((resolvePromise, rejectPromise) => {
    const child = spawn(
      process.execPath, [script, '--artifact-dir', artifactDir],
      { cwd: root, env: { ...process.env }, stdio: 'inherit' },
    );
    child.once('error', rejectPromise);
    child.once('exit', (code, signal) => {
      if (code === 0) resolvePromise();
      else if (code === CANARY_EXIT_CHROMIUM_UNAVAILABLE) {
        // The canary already printed the one actionable message.
        rejectPromise(new BuildPrerequisiteError(
          'frontend build stopped before publication: the bundle canary needs '
          + 'a headless Chromium (see the message above); nothing was published',
        ));
      } else rejectPromise(new Error(
        `frontend bundle canary rejected unpublished graph `
        + `(exit=${String(code)}, signal=${String(signal)})`,
      ));
    });
  });
}

function runNodeAuditScript(scriptPath, label) {
  return new Promise((resolvePromise, rejectPromise) => {
    const child = spawn(
      process.execPath, [scriptPath],
      { cwd: root, env: { ...process.env }, stdio: ['ignore', 'pipe', 'pipe'] },
    );
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => { stdout += chunk; });
    child.stderr.on('data', (chunk) => { stderr += chunk; });
    child.once('error', rejectPromise);
    child.once('exit', (code, signal) => {
      if (code === 0) resolvePromise();
      else {
        const detail = `${stderr}\n${stdout}`.trim();
        rejectPromise(new Error(
          detail || `${label} failed (exit=${String(code)}, signal=${String(signal)})`,
        ));
      }
    });
  });
}

async function main() {
  // Run independent pre-Vite composition branches concurrently while honoring
  // the strict dependency order: settings panels + system-note presentation
  // feed `composeRuntime`, which writes the retained runtime files that both
  // Vite and the read-only lazy-binding / TDZ audits consume.
  const [, , i18nCatalog] = await Promise.all([
    syncFrontendVendorAssets(),
    composeStyles({ check: Boolean(stage) }),
    generateI18nContract(),
    (async () => {
      await Promise.all([
        composeSettingsPanels({ check: Boolean(stage) }),
        generateSystemNotePresentation().then(() => syncSystemNotePresentationEmbed({ check: false })),
      ]);
      await composeRuntime();
    })(),
  ]);
  // Overlap CPU-bound read-only TypeScript binding & TDZ audits on separate
  // processes concurrently with `vite build`. Both MUST succeed before
  // `publishViteGeneration` is entered, preserving strict fail-closed gating.
  const runtimeAuditPromise = Promise.all([
    runNodeAuditScript(join(root, 'scripts', 'check_lazy_runtime_bindings.mjs'), 'lazy runtime binding audit'),
    runNodeAuditScript(join(root, 'scripts', 'check_frontend_tdz.mjs'), 'frontend TDZ audit'),
  ]);
  // Prevent unhandled rejection if `readViteAuthoringDigest` or `vite build`
  // throws before `runtimeAuditPromise` is awaited.
  runtimeAuditPromise.catch(() => {});

  const [authoringDigest, , { manifest: previousManifest, assets: previousAssets }] = await Promise.all([
    readViteAuthoringDigest(),
    mkdir(dirname(liveDir), { recursive: true }),
    // Snapshot the live graph before invoking Vite. This also protects against
    // build-tool configuration drift that might otherwise touch the live outDir.
    artifactValidator.readPrevious(liveDir),
  ]);

  const temporaryDir = await mkdtemp(join(dirname(liveDir), '.vite-build-'));
  try {
    process.env.TOFU_VITE_OUT_DIR = temporaryDir;
    await Promise.all([
      build({ configFile: join(root, 'vite.config.mjs') }),
      runtimeAuditPromise,
    ]);
    const [catalogAfterBuild, authoringDigestAfterBuild, rawNextManifest] = await Promise.all([
      readI18nCatalog(),
      readViteAuthoringDigest(),
      readJson(join(temporaryDir, 'manifest.json')),
    ]);
    if (catalogAfterBuild.digest !== i18nCatalog.digest) {
      throw new Error('i18n locale sources changed during the frontend build; retry the build');
    }
    if (authoringDigestAfterBuild !== authoringDigest) {
      throw new Error('frontend authoring inputs changed during the frontend build; retry the build');
    }
    const nextManifest = portableViteManifest(rawNextManifest);
    // Vite's ES module workers (`new Worker(new URL('./...ts', import.meta.url))`)
    // are emitted into `assets/` by a child Rollup build without adding their
    // hashed files to the parent `manifest.json`. Record any emitted sibling
    // worker assets on their owning manifest entry so validation, atomic
    // publication, retention, and bundle digests cover the complete graph.
    const emittedAssets = new Set(await listFiles(join(temporaryDir, 'assets')));
    const manifestKnownFiles = new Set();
    for (const row of Object.values(nextManifest)) {
      if (!row || typeof row !== 'object' || Array.isArray(row)) continue;
      if (typeof row.file === 'string') manifestKnownFiles.add(row.file);
      for (const field of ['css', 'assets']) {
        if (Array.isArray(row[field])) {
          for (const rel of row[field]) {
            if (typeof rel === 'string') manifestKnownFiles.add(rel);
          }
        }
      }
    }
    const candidateJsEntries = Object.values(nextManifest).filter(
      (row) => row && typeof row === 'object' && !Array.isArray(row)
        && typeof row.file === 'string' && /\.m?js$/i.test(row.file),
    );
    await Promise.all(candidateJsEntries.map(async (row) => {
      const source = await readFile(join(temporaryDir, row.file), 'utf8');
      const queue = [];
      const visited = new Set();
      const extraWorkers = [];
      for (const refName of referencedAssets(source)) {
        const rel = `assets/${refName}`;
        if (!emittedAssets.has(refName) || manifestKnownFiles.has(rel) || visited.has(refName)) continue;
        visited.add(refName);
        queue.push(refName);
        extraWorkers.push(rel);
      }
      // Follow transitive sibling imports inside emitted worker chunks so any
      // helper chunks spawned by the worker build are published and retained too.
      while (queue.length > 0) {
        const name = queue.shift();
        if (!/\.(?:m?js|css)$/i.test(name)) continue;
        const workerSource = await readFile(join(temporaryDir, 'assets', ...name.split('/')), 'utf8');
        for (const refName of referencedAssets(workerSource)) {
          const rel = `assets/${refName}`;
          if (!emittedAssets.has(refName) || manifestKnownFiles.has(rel) || visited.has(refName)) continue;
          visited.add(refName);
          queue.push(refName);
          extraWorkers.push(rel);
        }
      }
      if (extraWorkers.length === 0) return;
      extraWorkers.sort();
      const existing = Array.isArray(row.assets) ? row.assets : [];
      const merged = [...new Set([...existing, ...extraWorkers])];
      row.assets = merged;
    }));
    // Keep source and deployable locale chunks in one atomic generation. The
    // server validates this digest before serving any Vite entry, so editing a
    // locale without rebuilding fails closed instead of silently serving the
    // previous language chunks.
    nextManifest[mainEntry].tofuI18nCatalogSha256 = i18nCatalog.digest;
    nextManifest[mainEntry][authoringDigestField] = authoringDigest;
    const nextAssets = await publishViteGeneration({
      manifest: nextManifest, artifactDir: temporaryDir, liveDir,
      previousManifest: previousManifest && portableViteManifest(previousManifest),
      validator: artifactValidator,
      checkBudget: runBundleBudget, checkBoot: runBundleCanary,
    });

    // Re-stamp the live graph: atomicCopy short-circuits existing names, so
    // without the touch a dropped file would keep its first-publication
    // mtime and lose most of its retention grace exactly when long-lived
    // tabs start being the only consumers of that generation.
    const buildTime = new Date();
    const [, listedAssets] = await Promise.all([
      Promise.all([...nextAssets].map(
        (asset) => utimes(join(liveDir, asset), buildTime, buildTime).catch(() => {}),
      )),
      listFiles(assetsDir),
    ]);

    // The current and previous graphs stay pinned unconditionally; older
    // dropped generations survive within the bounded retention window so a
    // tab open across several rebuilds can still fetch its lazy chunks.
    const retained = new Set([...nextAssets, ...previousAssets].map((path) => path.slice('assets/'.length)));
    const retentionCandidates = (await Promise.all(
      listedAssets
        .filter((file) => !retained.has(file))
        .map(async (file) => {
          try {
            const info = await stat(join(assetsDir, ...file.split('/')));
            return {
              name: file,
              size: info.size,
              mtimeMs: info.mtimeMs,
            };
          } catch (error) {
            // A concurrent build may prune between the listing and the stat;
            // an already-gone candidate needs no deletion plan entry.
            if (!error || error.code !== 'ENOENT') throw error;
            return null;
          }
        }),
    )).filter(Boolean);
    const deletions = planRetentionDeletions(
      retentionCandidates,
      Date.now(),
      retentionPolicyFromEnvironment(),
    );
    const deleted = new Set(deletions);
    const pinned = new Set(
      [...nextAssets, ...previousAssets].map((path) => path.slice('assets/'.length)),
    );
    const kept = new Set(pinned);
    for (const candidate of retentionCandidates) {
      if (!deleted.has(candidate.name)) kept.add(candidate.name);
    }
    // A retained older chunk whose sibling import was pruned can never load.
    // Read the surviving older chunks' references and drop whole broken
    // chains instead of leaving a cached page a dangling import to follow.
    const references = new Map();
    const olderJsCss = [...kept].filter((name) => !pinned.has(name) && /\.(?:js|css)$/i.test(name));
    await Promise.all(olderJsCss.map(async (name) => {
      try {
        const source = await readFile(join(assetsDir, ...name.split('/')), 'utf8');
        references.set(name, [...referencedAssets(source)]);
      } catch (error) {
        if (!error || error.code !== 'ENOENT') throw error;
      }
    }));
    const dangling = planDanglingRetainedDeletions({ keep: kept, pinned, references });
    for (const name of dangling) {
      deletions.push(name);
      deleted.add(name);
    }
    await Promise.all(deletions.map(
      (name) => rm(join(assetsDir, ...name.split('/')), { force: true }),
    ));
    await artifactValidator.validateCandidate(await readJson(join(liveDir, 'manifest.json')), liveDir);
    process.stdout.write(
      `Published ${nextAssets.size} Vite assets; retained ${previousAssets.size} from the previous graph; `
      + `kept ${retentionCandidates.length - deletions.length} older-generation files, `
      + `pruned ${deletions.length} (${dangling.length} with dangling imports).\n`,
    );
  } finally {
    delete process.env.TOFU_VITE_OUT_DIR;
    await rm(temporaryDir, { recursive: true, force: true });
  }
}

try {
  await main();
} catch (error) {
  if (!(error instanceof BuildPrerequisiteError)) throw error;
  process.stderr.write(`${error.message}\n`);
  process.exitCode = 1;
}
