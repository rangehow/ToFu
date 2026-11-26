#!/usr/bin/env node
/** Rebuild the delivered Vite graph from merged sources during Git integration.
 *
 * The two manifests are generated delivery artifacts: a worktree build records
 * checkout-local module ids and every source change moves chunk hashes, so
 * three-way merging them is never correct. ``generated_integration`` runs this
 * generator inside its private merged tree only when a delivery conflicts on
 * ``static/vite``; ``--write`` builds from the merged sources, ``--check``
 * validates the published graph and its previous generation.
 */
import { spawnSync } from 'node:child_process';
import { access, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { createViteArtifactValidator } from './vite_asset_manifest.mjs';

const root = process.cwd();
const liveDir = join(root, 'static', 'vite');
const manifestPath = join(liveDir, 'manifest.json');
const previousPath = join(liveDir, 'previous-manifest.json');

async function entries() {
  const contract = JSON.parse(await readFile(
    join(root, 'frontend', 'authoring-inputs.json'), 'utf8'));
  return Object.values(contract.entries || {});
}

async function validate(manifest, selectedEntries) {
  const validator = createViteArtifactValidator(selectedEntries);
  await validator.validateCandidate(manifest, liveDir);
}

async function checkPublished() {
  const current = JSON.parse(await readFile(manifestPath, 'utf8'));
  await validate(current, await entries());
  let previous;
  try {
    previous = JSON.parse(await readFile(previousPath, 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') return;
    throw error;
  }
  // An intact older generation may predate newly registered entries; its own
  // declared entries and referenced bytes still have to remain servable.
  const previousEntries = Object.keys(previous)
    .filter(key => previous[key]?.isEntry === true);
  if (previousEntries.length) await validate(previous, previousEntries);
}

async function writePublished() {
  const result = spawnSync(
    process.execPath, [join(root, 'scripts', 'build_frontend.mjs')],
    { cwd: root, stdio: 'inherit', env: process.env },
  );
  if (result.status !== 0) {
    process.exitCode = result.status ?? 1;
    return;
  }
  // The build removes previous-manifest.json when the merged previous graph
  // cannot be validated. Keep a valid serving fallback instead of turning the
  // generated output into a modify/delete merge.
  try {
    await access(previousPath);
  } catch {
    const current = JSON.parse(await readFile(manifestPath, 'utf8'));
    await writeFile(previousPath, `${JSON.stringify(current, null, 2)}\n`, 'utf8');
  }
  await checkPublished();
}

if (process.argv.includes('--check')) {
  await checkPublished();
} else if (process.argv.includes('--write')) {
  await writePublished();
} else {
  console.error('Usage: node scripts/gen_vite_conflict_outputs.mjs --write|--check');
  process.exitCode = 2;
}
