#!/usr/bin/env node

/**
 * Parallel frontend verification runner.
 *
 * Every read-only frontend contract/composition/i18n/typecheck/unit-test gate
 * runs concurrently across available hardware cores instead of serially through
 * `&&` chains, while keeping mutating production bundle publication strictly
 * after the read-only phase so no check observes mid-write generated files.
 */

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const nodeBin = process.execPath;
const tscEntry = path.join(root, 'node_modules', 'typescript', 'bin', 'tsc');
const vitestEntry = path.join(root, 'node_modules', 'vitest', 'vitest.mjs');

function listMatchingFiles(directory, suffix) {
  const full = path.join(root, directory);
  if (!fs.existsSync(full)) return [];
  return fs.readdirSync(full)
    .filter((entry) => entry.endsWith(suffix))
    .sort()
    .map((entry) => path.join(directory, entry));
}

function buildCheckTasks({ includeUnit, only }) {
  const nodeTestFiles = [
    ...listMatchingFiles('tests', '.test.cjs'),
    'tests/ui_nav/ui_nav_generator.test.mjs',
    ...listMatchingFiles('frontend/unit', '.test.cjs'),
    ...listMatchingFiles('frontend/src/features/office-game/testing', '.test.cjs'),
  ].filter((relative) => fs.existsSync(path.join(root, relative)));

  const tasks = [
    // Longest-running tasks first (LPT) so slow gates start immediately.
    { name: 'check:node-tests', cmd: nodeBin, args: ['--test', ...nodeTestFiles] },
    { name: 'typecheck', cmd: nodeBin, args: [tscEntry, '-p', 'tsconfig.json', '--noEmit'] },
    ...(includeUnit ? [{ name: 'test:unit', cmd: nodeBin, args: [vitestEntry, 'run'] }] : []),
    {
      name: 'check:api-contract',
      cmd: nodeBin,
      args: ['--test', 'tests/frontend_api_inventory.test.mjs', 'tests/frontend_api_lists.test.mjs'],
    },
    { name: 'check:lazy-bindings', cmd: nodeBin, args: ['scripts/check_lazy_runtime_bindings.mjs'] },
    { name: 'check:i18n-dead-keys', cmd: nodeBin, args: ['scripts/check_i18n_dead_keys.mjs', '--fail'] },
    { name: 'check:actions', cmd: nodeBin, args: ['scripts/update_runtime_actions.mjs', '--check'] },
    { name: 'check:runtime-compose', cmd: nodeBin, args: ['scripts/compose_frontend_runtime.mjs', '--check'] },
    { name: 'check:i18n-usage', cmd: nodeBin, args: ['scripts/check_i18n_usage.mjs'] },
    { name: 'check:ui-nav', cmd: nodeBin, args: ['scripts/gen_ui_nav_targets.mjs', '--check'] },
    { name: 'check:tdz', cmd: nodeBin, args: ['scripts/check_frontend_tdz.mjs'] },
    { name: 'check:reachability', cmd: nodeBin, args: ['scripts/check_runtime_reachability.mjs'] },
    { name: 'check:renderer-boundaries', cmd: nodeBin, args: ['scripts/check_conversation_renderer_boundaries.mjs'] },
    { name: 'check:styles-compose', cmd: nodeBin, args: ['scripts/compose_frontend_styles.mjs', '--check'] },
    { name: 'check:i18n-contract', cmd: nodeBin, args: ['scripts/gen_i18n_contract.mjs', '--check'] },
    { name: 'check:style-tokens', cmd: nodeBin, args: ['scripts/check_style_tokens.mjs'] },
    { name: 'check:timer-styles', cmd: nodeBin, args: ['--test', 'tests/timer_style_ownership.test.cjs'] },
    { name: 'check:vendor', cmd: nodeBin, args: ['scripts/frontend_vendor_assets.mjs', '--check'] },
    { name: 'check:settings-panels', cmd: nodeBin, args: ['scripts/compose_settings_panels.mjs', '--check'] },
    { name: 'check:frontend-map', cmd: nodeBin, args: ['scripts/gen_frontend_map.mjs', '--check'] },
    { name: 'check:note-presentation', cmd: nodeBin, args: ['scripts/gen_system_note_presentation.mjs', '--check'] },
    { name: 'check:note-parity', cmd: nodeBin, args: ['scripts/check_note_presentation_parity.mjs'] },
    { name: 'check:rich-response-contract', cmd: nodeBin, args: ['frontend/scripts/generate-rich-response.mjs', '--check'] },
    { name: 'check:responsiveness-invariants', cmd: nodeBin, args: ['scripts/check_frontend_responsiveness_invariants.mjs'] },
  ];

  if (only && only.size > 0) {
    return tasks.filter((task) => only.has(task.name));
  }
  return tasks;
}

function runCommand(task) {
  return new Promise((resolve) => {
    const started = performance.now();
    const child = spawn(task.cmd, task.args, {
      cwd: root,
      env: process.env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => { stdout += String(chunk); });
    child.stderr.on('data', (chunk) => { stderr += String(chunk); });
    child.on('error', (error) => {
      resolve({
        name: task.name,
        ok: false,
        code: 1,
        elapsed: (performance.now() - started) / 1000,
        stdout,
        stderr: `${stderr}\n${error.message}`,
      });
    });
    child.on('close', (code) => {
      resolve({
        name: task.name,
        ok: code === 0,
        code: code ?? 1,
        elapsed: (performance.now() - started) / 1000,
        stdout,
        stderr,
      });
    });
  });
}

async function runPool(tasks) {
  const concurrency = Math.max(1, Math.min(tasks.length, os.availableParallelism()));
  let cursor = 0;
  const outcomes = new Array(tasks.length);
  async function worker() {
    while (true) {
      const index = cursor;
      cursor += 1;
      if (index >= tasks.length) return;
      const outcome = await runCommand(tasks[index]);
      outcomes[index] = outcome;
      const tag = outcome.ok ? 'ok  ' : 'FAIL';
      process.stdout.write(`  [${tag}] ${outcome.name.padEnd(32)} (${outcome.elapsed.toFixed(2)}s)\n`);
    }
  }
  await Promise.all(Array.from({ length: concurrency }, () => worker()));
  return outcomes;
}

function parseArgs(argv) {
  let mode = 'fast';
  let only = null;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--mode') {
      mode = argv[i + 1] || 'fast';
      i += 1;
    } else if (arg === '--only') {
      only = new Set((argv[i + 1] || '').split(',').map((s) => s.trim()).filter(Boolean));
      i += 1;
    } else if (arg === '--help' || arg === '-h') {
      process.stdout.write(
        'usage: node scripts/check_frontend_parallel.mjs [--mode fast|full|test-all] [--only task1,task2]\n',
      );
      process.exit(0);
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }
  if (!['fast', 'full', 'test-all'].includes(mode)) {
    throw new Error(`unknown --mode ${mode}; expected fast, full, or test-all`);
  }
  return { mode, only };
}

const started = performance.now();
const { mode, only } = parseArgs(process.argv.slice(2));
const includeUnit = mode === 'fast' || mode === 'test-all';
const includeBuild = mode === 'full' || mode === 'test-all';
const tasks = buildCheckTasks({ includeUnit, only });

const outcomes = await runPool(tasks);
const failed = outcomes.filter((item) => !item.ok);

if (failed.length > 0) {
  for (const item of failed) {
    process.stderr.write(`\n=== FAILED ${item.name} (exit=${item.code}, ${item.elapsed.toFixed(2)}s) ===\n`);
    if (item.stdout) process.stderr.write(item.stdout);
    if (item.stderr) process.stderr.write(item.stderr);
  }
  process.stderr.write(
    `check-frontend-parallel: ${outcomes.length - failed.length} passed, ${failed.length} failed `
    + `in ${((performance.now() - started) / 1000).toFixed(2)}s\n`,
  );
  process.exit(1);
}

if (includeBuild) {
  const buildOutcome = await runCommand({
    name: 'build:frontend',
    cmd: nodeBin,
    args: ['scripts/build_frontend.mjs'],
  });
  const tag = buildOutcome.ok ? 'ok  ' : 'FAIL';
  process.stdout.write(`  [${tag}] ${'build:frontend'.padEnd(32)} (${buildOutcome.elapsed.toFixed(2)}s)\n`);
  if (!buildOutcome.ok) {
    if (buildOutcome.stdout) process.stderr.write(buildOutcome.stdout);
    if (buildOutcome.stderr) process.stderr.write(buildOutcome.stderr);
    process.exit(1);
  }
}

const totalTasks = outcomes.length + (includeBuild ? 1 : 0);
process.stdout.write(
  `check-frontend-parallel: ${totalTasks} passed, 0 failed in ${((performance.now() - started) / 1000).toFixed(2)}s\n`,
);
