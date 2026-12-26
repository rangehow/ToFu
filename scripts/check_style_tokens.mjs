#!/usr/bin/env node

/**
 * Design-token gate for authored CSS (docs/DESIGN_SYSTEM.md).
 *
 * Files outside the legacy allowlist or an unchanged manifest-bound copy use tokens:
 *   1. no hex colors (`#abc` / `#aabbccdd`)
 *   2. no rgba()/hsla() paints
 *   3. no raw px in margin/padding/gap/inset properties (0 is fine)
 *   4. (ui kit only) no [data-theme] selectors — themes adapt via tokens
 *   5. (all authored CSS under frontend/src/) no fallback-less `var(--name)`
 *      referencing a custom property defined nowhere (except explicit JS-written
 *      runtime properties listed below)
 * The token layer itself (00-design-tokens.css) is exempt from rules 1–2:
 * defining colors is its job.
 *
 * Also asserts the composed-stylesheet size budget (personal-computer
 * resource budget: CSS is shipped to every session).
 *
 * Legacy files are allow-listed explicitly; the list only ever SHRINKS.
 * Split copies have exact manifest hashes, never a blanket exemption.
 * (phase-4 migration). A file added under frontend/src/styles that is not
 * listed here is gated automatically — that is the point.
 *
 * Exit 0 = clean; exit 1 = violations (printed with file:line).
 */

import fs from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  ghostTokenViolations,
  styleTokenViolations,
  unchangedLegacyTokenCopy,
} from './style_token_policy.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

/** Legacy allowlist — retired (0 entries; 100% of authored CSS is strictly gated). */
const LEGACY_ALLOWLIST = new Set();

/** Custom properties written dynamically at runtime via element.style.setProperty().
 * Each entry names an exact JS/TS writer; keep closed so typos fail the gate. */
const RUNTIME_WRITTEN_CUSTOM_PROPERTIES = new Set([
  // frontend/src/runtime/sections/ui/streaming_swarm_panel.js
  '--ok-pct',
  // frontend/src/features/world/panel.ts
  '--w',
  // frontend/src/rich-response/artifact-delivery.ts
  '--link-x',
  '--link-y',
  '--link-w',
  '--link-h',
  // frontend/src/features/coordinator-task-history.ts
  '--coordinator-history-group-height',
  '--coordinator-history-task-height',
  // frontend/src/features/project-coordination-canvas.ts
  '--graph-width-1',
  '--graph-width-2',
  '--graph-width-3',
  '--graph-height-1',
  '--graph-height-2',
  '--graph-height-3',
  '--graph-x-1',
  '--graph-x-2',
  '--graph-x-3',
  '--graph-y-1',
  '--graph-y-2',
  '--graph-y-3',
]);

/** The token layer defines colors; everyone else consumes them. */
const COLOR_DEFINITION_FILES = new Set([
  'styles/application/00-design-tokens.css',
  // Standalone /admin Vite entry does not load static/styles.css.
  'admin/studio-console-tokens.css',
]);
/** The kit must stay theme-agnostic (rule 4 applies only to it). */
const THEME_AGNOSTIC_FILES = new Set(['styles/application/30-ui-kit.css']);

/** Composed-sheet budgets in bytes (docs/DESIGN_SYSTEM.md#budgets). */
const SHEET_BUDGETS = new Map([
  ['static/styles.css', 1_500_000],
]);

async function listCssFiles(dir, prefix) {
  const entries = await fs.readdir(path.join(root, dir), { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    if (entry.isFile() && entry.name.endsWith('.css') && !entry.name.endsWith('.generated.css')) {
      files.push(`${prefix}/${entry.name}`);
    }
  }
  return files;
}

async function listAllAuthoredCss(dir, relPrefix = '') {
  const entries = await fs.readdir(path.join(root, dir), { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const rel = relPrefix ? `${relPrefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) {
      files.push(...(await listAllAuthoredCss(path.join(dir, entry.name), rel)));
    } else if (entry.isFile() && entry.name.endsWith('.css') && !entry.name.endsWith('.generated.css')) {
      files.push(rel);
    }
  }
  return files;
}

async function main() {
  // Gate EVERY hand-authored CSS file under frontend/src/ (including styles/,
  // features/, surfaces/, conversation/ui/) — zero loopholes.
  const allCssPaths = (await listAllAuthoredCss('frontend/src')).sort();

  // Manifest hashes admit unchanged byte copies from a retired giant sheet.
  // A changed owner automatically returns to strict tokens; hashes never grant
  // an open-ended exemption and may not be refreshed for new raw declarations.
  const frozen = new Map();
  for (const domain of ['application', 'settings']) {
    const manifest = JSON.parse(await fs.readFile(path.join(root,
      'frontend/src/styles', domain, 'manifest.json'), 'utf8'));
    for (const row of [...manifest.sections, ...(manifest.deferredSections ?? [])]) {
      if (row.legacyTokenSha256 === undefined) continue;
      const rel = `styles/${domain}/${row.path}`;
      if (!allCssPaths.includes(rel) || frozen.has(rel)) throw new Error(`invalid frozen stylesheet owner: ${rel}`);
      // Validate the digest even when the file itself already passes tokens.
      unchangedLegacyTokenCopy('', row.legacyTokenSha256);
      frozen.set(rel, row.legacyTokenSha256);
    }
  }
  const violations = [];
  let unchangedCopies = 0;
  const allCssSources = [];
  for (const rel of allCssPaths) {
    const text = await fs.readFile(path.join(root, 'frontend/src', rel), 'utf8');
    allCssSources.push({ path: `frontend/src/${rel}`, text });
    if (LEGACY_ALLOWLIST.has(rel)) continue;
    if (unchangedLegacyTokenCopy(text, frozen.get(rel))) { unchangedCopies++; continue; }
    violations.push(...styleTokenViolations(text, `frontend/src/${rel}`, {
      allowColor: COLOR_DEFINITION_FILES.has(rel), themeAgnostic: THEME_AGNOSTIC_FILES.has(rel),
    }));
  }

  // Cross-file zero-ghost-token gate across all authored CSS under frontend/src/.
  violations.push(...ghostTokenViolations(allCssSources, {
    allowedDynamic: RUNTIME_WRITTEN_CUSTOM_PROPERTIES,
  }));

  const budgetNotes = [];
  for (const [sheet, budget] of SHEET_BUDGETS) {
    const size = (await fs.stat(path.join(root, sheet))).size;
    budgetNotes.push(`${sheet} ${size}B / ${budget}B`);
    if (size > budget) {
      violations.push(`${sheet} ${size}B exceeds budget ${budget}B (docs/DESIGN_SYSTEM.md#budgets)`);
    }
  }

  if (violations.length > 0) {
    console.error(`style-token gate: ${violations.length} violation(s)`);
    for (const violation of violations) console.error(`  - ${violation}`);
    process.exit(1);
  }
  console.log(
    `style-token gate: clean (${allCssPaths.length - LEGACY_ALLOWLIST.size - unchangedCopies} gated files, `
    + `${LEGACY_ALLOWLIST.size} legacy allow-listed, ${unchangedCopies} unchanged legacy copies, `
    + `${allCssSources.length} ghost-checked sheets, ${budgetNotes.join(', ')})`);
}

await main();
