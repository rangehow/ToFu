#!/usr/bin/env node
/**
 * Read the note-presentation contract from the canonical context registry.
 *
 * Single source: `contracts/context_registry_v1.json` (also embedded by
 * `packages/tofu-core-rs/src/engine/context_registry.rs`).
 */

import { readFileSync } from 'node:fs';
import path from 'node:path';

const CONTRACT_RELATIVE_PATH = 'contracts/context_registry_v1.json';

function presentation(row) {
  return {
    labelKey: row.label_key,
    tone: row.tone,
    fallback: row.fallback,
    glyph: row.glyph,
  };
}

function buildDisplayPolicies(specs) {
  const policies = {};
  for (const spec of specs) {
    if (spec.lane === 'telemetry' || spec.lane === 'bootstrap') continue;
    policies[spec.id] = {
      noteKind: spec.note_kind || 'context-injection',
      groupContext: Boolean(spec.group_context),
      provenanceField: spec.provenance_field || '',
      authority: spec.authority,
    };
  }
  policies.session_context_committed = {
    noteKind: 'session-context',
    groupContext: true,
    provenanceField: '',
    authority: 'platform',
  };
  return policies;
}

export function readNotePresentationContract(root) {
  const contractPath = path.join(root, CONTRACT_RELATIVE_PATH);
  const registry = JSON.parse(readFileSync(contractPath, 'utf8'));
  const specs = registry.specs || [];
  const presentations = {};
  for (const spec of specs) {
    if (spec.presentation) presentations[spec.id] = presentation(spec.presentation);
  }
  if (registry.session_context_presentation) {
    presentations.session_context_committed =
      presentation(registry.session_context_presentation);
  }
  const policies = buildDisplayPolicies(specs);
  return { presentations, policies };
}
