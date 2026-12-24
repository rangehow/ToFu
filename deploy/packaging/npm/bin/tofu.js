#!/usr/bin/env node
"use strict";

// Thin npm entrypoint (mirrors Codex / OpenCode npm wrappers): ensures the
// verified native Rust Tofu slot exists under ~/.tofu/runtime (or TOFU_INSTALL_DIR,
// avoiding collision with ~/.tofu/desktop_agent.json) and execs `tofu` directly
// with zero overhead.

const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const installDir =
  (process.env.TOFU_INSTALL_DIR && process.env.TOFU_INSTALL_DIR.trim()) ||
  path.join(os.homedir(), ".tofu", "runtime");
const exe = process.platform === "win32" ? "tofu.exe" : "tofu";
const candidates = [
  path.join(installDir, "current", "bin", exe),
  path.join(installDir, "bin", exe),
  path.join(os.homedir(), ".tofu", "current", "bin", exe),
  path.join(os.homedir(), ".tofu", "bin", exe),
  path.join(os.homedir(), "tofu", "current", "bin", exe),
  path.join(os.homedir(), "tofu", "bin", exe),
];

function findBinary() {
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

let bin = findBinary();
if (!bin) {
  console.error(`Bootstrapping verified native Tofu runtime into ${installDir}...`);
  if (process.platform === "win32") {
    const escapedDir = installDir.replace(/'/g, "''");
    const res = spawnSync(
      "powershell",
      [
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        `& ([scriptblock]::Create((irm https://raw.githubusercontent.com/rangehow/ToFu/main/install.ps1))) -Dir '${escapedDir}' -NoLaunch`,
      ],
      { stdio: "inherit" }
    );
    if (res.status !== 0) process.exit(res.status || 1);
  } else {
    const res = spawnSync(
      "bash",
      [
        "-c",
        'curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh | bash -s -- --dir "$TOFU_BOOTSTRAP_DIR" --prebuilt-only --no-launch',
      ],
      {
        stdio: "inherit",
        env: { ...process.env, TOFU_BOOTSTRAP_DIR: installDir },
      }
    );
    if (res.status !== 0) process.exit(res.status || 1);
  }
  bin = findBinary();
  if (!bin) {
    console.error(`Tofu binary not found after bootstrap under ${installDir}`);
    process.exit(1);
  }
}

const child = spawnSync(bin, process.argv.slice(2), { stdio: "inherit" });
process.exit(child.status === null ? 1 : child.status);
