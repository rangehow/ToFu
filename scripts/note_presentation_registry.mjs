#!/usr/bin/env node
/**
 * Read the note-presentation contract from the Rust context-composer registry.
 *
 * Single source: `packages/tofu-tasks-runtime/src/context_composer/registry.rs`.
 * The CLI exposes `context.registry_specs` and `context.note_display_policies`;
 * the retired Python registry was the previous authority.
 */

import { execFileSync } from 'node:child_process';
import { accessSync, constants } from 'node:fs';
import path from 'node:path';

const CLI_NAME = 'tofu-tasks-runtime-cli';
const BUILD_HINT =
  'cargo build --release --manifest-path packages/tofu-tasks-runtime/Cargo.toml';

function executable(file) {
  try {
    accessSync(file, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveRegistryCli(root) {
  const override = (process.env.TOFU_TASKS_RUNTIME_CLI || '').trim();
  const cargoTarget = process.env.CARGO_TARGET_DIR?.trim();
  const candidates = [
    override,
    cargoTarget && path.resolve(root, cargoTarget, 'debug', CLI_NAME),
    path.join(root, 'packages/tofu-tasks-runtime/target/release', CLI_NAME),
    path.join(root, 'packages/tofu-tasks-runtime/target/debug', CLI_NAME),
    path.join(root, 'target/release', CLI_NAME),
    path.join(root, 'target/debug', CLI_NAME),
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (executable(candidate)) return candidate;
  }
  throw new Error(`${CLI_NAME} is missing; build it with \`${BUILD_HINT}\``);
}

function call(cli, operation, root) {
  return JSON.parse(execFileSync(cli, [operation], {
    cwd: root,
    encoding: 'utf8',
    maxBuffer: 8 * 1024 * 1024,
    stdio: ['ignore', 'pipe', 'pipe'],
  }));
}

function presentation(row) {
  return {
    labelKey: row.label_key,
    tone: row.tone,
    fallback: row.fallback,
    glyph: row.glyph,
  };
}

export function readNotePresentationContract(root) {
  const cli = resolveRegistryCli(root);
  const registry = call(cli, 'context.registry_specs', root);
  const presentations = {};
  for (const spec of registry.specs || []) {
    if (spec.presentation) presentations[spec.id] = presentation(spec.presentation);
  }
  if (registry.session_context_presentation) {
    presentations.session_context_committed =
      presentation(registry.session_context_presentation);
  }
  const policies = call(cli, 'context.note_display_policies', root);
  return { presentations, policies };
}
