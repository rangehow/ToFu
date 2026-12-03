#!/usr/bin/env node

/**
 * Parity gate: the retained-JS runtime cannot import the generated TS
 * contract, so it embeds a mirror of the backend registry's
 * InjectionSpec.presentation between BEGIN/END GENERATED markers in
 * `frontend/src/runtime/sections/ui/tool_rounds.js`. This gate regenerates
 * the authoritative map from the registry (same source as
 * `gen_system_note_presentation.mjs`) and fails if the embed has drifted —
 * keeping the single-source-of-truth invariant across both render surfaces.
 */

import fs from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { readNotePresentationContract } from './note_presentation_registry.mjs';

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const runtimePath = path.join(repositoryRoot, 'frontend/src/runtime/sections/ui/tool_rounds.js');

function readRegistry() {
  return readNotePresentationContract(repositoryRoot).presentations;
}

function renderEmbed(registry) {
  const reasons = Object.keys(registry).sort();
  const lines = reasons.map((reason) => {
    const p = registry[reason];
    return `  ${reason}: { labelKey: '${p.labelKey}', tone: '${p.tone}' },`;
  });
  return `const _SEG_NOTE_REASON_CHIP = {\n${lines.join('\n')}\n};`;
}

function extractEmbed(source) {
  const match = source.match(
    /BEGIN GENERATED \(registry note_presentations\) \*\/\s*\n([\s\S]*?)\n\/\* END GENERATED \*\//);
  if (!match) {
    throw new Error('GENERATED markers not found in tool_rounds.js — the embed was edited by hand');
  }
  return match[1].trim();
}

export async function syncSystemNotePresentationEmbed({ check = true } = {}) {
  const registry = readRegistry();
  const expected = renderEmbed(registry);
  const source = await fs.readFile(runtimePath, 'utf8');
  const actual = extractEmbed(source);
  if (actual !== expected) {
    if (!check) {
      const marker = /(BEGIN GENERATED \(registry note_presentations\) \*\/\s*\n)([\s\S]*?)(\n\/\* END GENERATED \*\/)/g;
      if ([...source.matchAll(marker)].length !== 1) {
        throw new Error('Expected exactly one owned note-presentation embed');
      }
      await fs.writeFile(runtimePath, source.replace(marker,
        (_match, before, _old, after) => before + expected + after), 'utf8');
      process.stdout.write('system-note runtime presentation embed generated\n');
      return;
    }
    throw new Error(
      'system-note reason chip embed in tool_rounds.js has drifted from the registry. '
      + 'Run npm run generate:note-presentation.',
    );
  }
  process.stdout.write('system-note presentation parity verified (registry ↔ TS ↔ JS runtime)\n');
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const mode = process.argv[2] || '--check';
  if (!['--check', '--write'].includes(mode)) {
    throw new Error('usage: check_note_presentation_parity.mjs [--check|--write]');
  }
  await syncSystemNotePresentationEmbed({ check: mode === '--check' });
}
