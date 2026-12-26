#!/usr/bin/env node
/**
 * Standalone native desktop smoke verifier shared by local Windows development
 * and `.github/workflows/desktop.yml`.
 *
 * Modes:
 *   1. Live launch smoke against an already-staged/installed directory (Windows or Linux):
 *        node desktop/windows/smoke_test.mjs --stage <dir> [--os windows|linux] [--timeout-ms 120000]
 *   2. Full Windows Inno Setup installer lifecycle smoke (install -> data preservation ->
 *      in-place upgrade -> inventory/fabric/multicall -> live launch -> live-running upgrade ->
 *      uninstall while preserving data):
 *        node desktop/windows/smoke_test.mjs --installer <dist/Tofu-...-windows-x86_64.exe> [--keep-dir]
 */

import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");

function parseArgs(argv) {
  const opts = {
    stage: "",
    installer: "",
    assetOs: process.platform === "win32" ? "windows" : "linux",
    timeoutMs: 120_000,
    keepDir: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--stage") {
      opts.stage = argv[++i] || "";
    } else if (arg === "--installer") {
      opts.installer = argv[++i] || "";
    } else if (arg === "--os") {
      opts.assetOs = argv[++i] || opts.assetOs;
    } else if (arg === "--timeout-ms") {
      opts.timeoutMs = Number(argv[++i] || "120000");
    } else if (arg === "--keep-dir") {
      opts.keepDir = true;
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage:\n" +
          "  node desktop/windows/smoke_test.mjs --stage <dir> [--os windows|linux] [--timeout-ms N]\n" +
          "  node desktop/windows/smoke_test.mjs --installer <path/to/Tofu-setup.exe> [--keep-dir]",
      );
      process.exit(0);
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }
  if (!opts.stage && !opts.installer) {
    throw new Error("either --stage <dir> or --installer <exe> is required");
  }
  return opts;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const reservePort = () =>
  new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });

const httpRequest = (port, method, urlPath, body) =>
  new Promise((resolve, reject) => {
    const payload = body ? JSON.stringify(body) : null;
    const req = http.request(
      {
        hostname: "127.0.0.1",
        port,
        path: urlPath,
        method,
        timeout: 3000,
        headers: payload
          ? {
              "Content-Type": "application/json",
              "Content-Length": Buffer.byteLength(payload),
            }
          : {},
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () =>
          resolve({
            status: res.statusCode || 0,
            body: Buffer.concat(chunks).toString("utf8"),
          }),
        );
      },
    );
    req.on("timeout", () => req.destroy(new Error("request timeout")));
    req.on("error", reject);
    if (payload) req.write(payload);
    req.end();
  });

function dumpLogs(dir) {
  const logsDir = path.join(dir, "logs");
  for (const name of [
    "desktop.log",
    "server-manager.log",
    "native-storage-host.log",
    "server-console.log",
  ]) {
    const file = path.join(logsDir, name);
    if (fs.existsSync(file)) {
      const content = fs.readFileSync(file, "utf8");
      console.error(`===== ${name} =====\n${content.slice(-8000)}`);
    } else {
      console.error(`===== ${name} (absent) =====`);
    }
  }
}

export async function runLiveLaunchSmoke({ stageDir, assetOs, timeoutMs = 120_000 }) {
  const absStage = path.resolve(stageDir);
  const launcher = path.join(absStage, assetOs === "windows" ? "Tofu.exe" : "Tofu");
  if (!fs.existsSync(launcher)) {
    throw new Error(`missing launcher executable: ${launcher}`);
  }
  const appPort = await reservePort();
  const mgrPort = await reservePort();
  const env = {
    ...process.env,
    TOFU_SUPERVISOR_PORT: String(mgrPort),
    TOFU_DESKTOP_NO_DIALOG: "1",
  };
  const child = spawn(
    launcher,
    ["--no-browser", "--no-tray", "--port", String(appPort)],
    { cwd: absStage, env, stdio: ["ignore", "pipe", "pipe"] },
  );
  let stdout = "";
  let stderr = "";
  let exited = null;
  child.stdout.on("data", (d) => (stdout += d.toString("utf8")));
  child.stderr.on("data", (d) => (stderr += d.toString("utf8")));
  child.on("exit", (code, signal) => {
    exited = { code, signal };
  });

  const stopChild = async () => {
    try {
      await httpRequest(mgrPort, "POST", "/stop", {
        projectPath: absStage,
        source: "desktop-smoke",
      });
    } catch {}
    if (!exited) {
      if (assetOs === "windows") {
        spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
          stdio: "ignore",
        });
      } else {
        try {
          child.kill("SIGTERM");
        } catch {}
      }
    }
    const stopDeadline = Date.now() + 20_000;
    while (!exited && Date.now() < stopDeadline) {
      await sleep(200);
    }
    if (!exited) {
      try {
        child.kill("SIGKILL");
      } catch {}
      await sleep(500);
    }
  };

  try {
    const deadline = Date.now() + timeoutMs;
    const desktopLogPath = path.join(absStage, "logs", "desktop.log");
    const readyMarker = `application ready at http://127.0.0.1:${appPort}`;
    let readyOk = false;
    while (Date.now() < deadline) {
      if (exited) {
        throw new Error(
          `launcher exited prematurely: code=${exited.code} signal=${exited.signal}\nstdout=${stdout}\nstderr=${stderr}`,
        );
      }
      try {
        const res = await httpRequest(appPort, "GET", "/api/ready");
        if (res.status === 200) {
          const json = JSON.parse(res.body);
          const desktopLog = fs.existsSync(desktopLogPath)
            ? fs.readFileSync(desktopLogPath, "utf8")
            : "";
          if (json.ok === true && json.ready === true && desktopLog.includes(readyMarker)) {
            readyOk = true;
            break;
          }
        }
      } catch {}
      await sleep(400);
    }
    if (!readyOk) {
      throw new Error(`application and launcher did not reach ready within ${timeoutMs}ms`);
    }

    const page = await httpRequest(appPort, "GET", "/");
    if (page.status !== 200) {
      throw new Error(`GET / returned HTTP ${page.status}`);
    }
    if (!/<script\s+type="module"\s+src="static\/vite\//.test(page.body)) {
      throw new Error("GET / HTML missing static/vite module script tag");
    }
    const controlFile = path.join(absStage, "data", "tofudb-authority", "CONTROL");
    if (!fs.existsSync(controlFile)) {
      throw new Error(`missing initialized TofuDB CONTROL file at ${controlFile}`);
    }
    console.log(
      `Live desktop launch smoke passed on ${assetOs} (app :${appPort}, manager :${mgrPort})`,
    );
  } catch (err) {
    dumpLogs(absStage);
    await stopChild();
    throw err;
  }
  await stopChild();
}

function runCommandChecked(cmd, args, opts = {}) {
  const res = spawnSync(cmd, args, { encoding: "utf8", ...opts });
  if (res.status !== 0) {
    throw new Error(
      `command failed (${cmd} ${args.join(" ")}): exit=${res.status}\nstdout=${res.stdout}\nstderr=${res.stderr}`,
    );
  }
  return res.stdout || "";
}

async function runWindowsInstallerLifecycleSmoke({ installerPath, timeoutMs, keepDir }) {
  if (process.platform !== "win32") {
    throw new Error("--installer lifecycle smoke must run on Windows");
  }
  const absInstaller = path.resolve(installerPath);
  if (!fs.existsSync(absInstaller)) {
    throw new Error(`missing Windows installer: ${absInstaller}`);
  }
  const installDir = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-win-smoke-"));
  const runInstaller = () =>
    runCommandChecked(absInstaller, [
      "/VERYSILENT",
      "/SUPPRESSMSGBOXES",
      "/NORESTART",
      `/DIR=${installDir}`,
    ]);

  try {
    console.log(`[1/6] Installing ${path.basename(absInstaller)} -> ${installDir}`);
    runInstaller();
    if (
      !fs.existsSync(path.join(installDir, "Tofu.exe")) ||
      !fs.existsSync(path.join(installDir, ".tofu-prebuilt"))
    ) {
      throw new Error("installed folder missing Tofu.exe or .tofu-prebuilt");
    }

    console.log("[2/6] Verifying alias materialization, data preservation & upgrade");
    runCommandChecked(path.join(installDir, "Tofu.exe"), ["--help"], { cwd: installDir });
    fs.mkdirSync(path.join(installDir, "data"), { recursive: true });
    fs.writeFileSync(path.join(installDir, "data", "upgrade-test"), "preserved\n");
    runInstaller();
    if (fs.readFileSync(path.join(installDir, "data", "upgrade-test"), "utf8").trim() !== "preserved") {
      throw new Error("in-place upgrade did not preserve data/upgrade-test");
    }

    console.log("[3/6] Verifying frontend digest, binaries, multicall & Resource Fabric");
    runCommandChecked(process.execPath, [
      path.join(REPO_ROOT, "scripts", "frontend_bundle_digest.mjs"),
      "--project",
      installDir,
      "--quiet",
    ]);
    runCommandChecked(path.join(installDir, "Tofu.exe"), ["--help"], { cwd: installDir });
    const cli = path.join(installDir, "bin", "tofu.exe");
    const inventory = JSON.parse(runCommandChecked(cli, ["version", "--json"], { cwd: installDir }));
    const missing = (inventory.binaries || []).filter(
      (b) => !b.found || !["self", "sibling"].includes(b.source),
    );
    if (missing.length > 0) {
      throw new Error(`missing bundled executables: ${missing.map((b) => b.name).join(", ")}`);
    }
    const fabric = JSON.parse(
      execFileSync(cli, ["fabric", "self-check"], { cwd: installDir, input: "", encoding: "utf8" }),
    );
    if (!fabric.ok || !(fabric.commands || []).includes("resource-center")) {
      throw new Error("Resource Fabric self-check did not report resource-center");
    }

    console.log("[4/6] Running live headless launch gate (/api/ready + / + TofuDB CONTROL)");
    await runLiveLaunchSmoke({ stageDir: installDir, assetOs: "windows", timeoutMs });

    console.log("[5/6] Verifying live-running in-place upgrade");
    const livePort = await reservePort();
    const liveChild = spawn(
      path.join(installDir, "Tofu.exe"),
      ["--no-browser", "--no-tray", "--port", String(livePort)],
      {
        cwd: installDir,
        env: { ...process.env, TOFU_DESKTOP_NO_DIALOG: "1" },
        stdio: "ignore",
      },
    );
    let liveExited = false;
    liveChild.on("exit", () => {
      liveExited = true;
    });
    const liveDeadline = Date.now() + 60_000;
    let liveReady = false;
    while (Date.now() < liveDeadline) {
      if (liveExited) {
        throw new Error("Tofu.exe exited prematurely before live-upgrade check reached /api/ready");
      }
      try {
        const res = await httpRequest(livePort, "GET", "/api/ready");
        const data = JSON.parse(res.body);
        if (res.status === 200 && data.ok === true && data.ready === true) {
          liveReady = true;
          break;
        }
      } catch {}
      await sleep(500);
    }
    if (!liveReady) {
      dumpLogs(installDir);
      spawnSync("taskkill", ["/PID", String(liveChild.pid), "/T", "/F"], { stdio: "ignore" });
      throw new Error("live-upgrade check failed: /api/ready never reported ready: true");
    }
    runInstaller();
    if (fs.readFileSync(path.join(installDir, "data", "upgrade-test"), "utf8").trim() !== "preserved") {
      throw new Error("live-running upgrade did not preserve data/upgrade-test");
    }

    console.log("[6/6] Verifying silent uninstall preserves user data");
    runCommandChecked(path.join(installDir, "unins000.exe"), [
      "/VERYSILENT",
      "/SUPPRESSMSGBOXES",
      "/NORESTART",
    ]);
    if (
      fs.existsSync(path.join(installDir, "Tofu.exe")) ||
      fs.existsSync(path.join(installDir, "bin", "tofu.exe"))
    ) {
      throw new Error("uninstall left Tofu.exe or bin/tofu.exe behind");
    }
    if (fs.readFileSync(path.join(installDir, "data", "upgrade-test"), "utf8").trim() !== "preserved") {
      throw new Error("uninstall removed user data/upgrade-test");
    }
    console.log("Full Windows installer lifecycle smoke passed!");
  } finally {
    if (!keepDir) {
      fs.rmSync(installDir, { recursive: true, force: true });
    } else {
      console.log(`Kept smoke directory: ${installDir}`);
    }
  }
}

const isMain =
  process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));

if (isMain) {
  (async () => {
    const opts = parseArgs(process.argv.slice(2));
    if (opts.installer) {
      await runWindowsInstallerLifecycleSmoke({
        installerPath: opts.installer,
        timeoutMs: opts.timeoutMs,
        keepDir: opts.keepDir,
      });
    } else {
      await runLiveLaunchSmoke({
        stageDir: opts.stage,
        assetOs: opts.assetOs,
        timeoutMs: opts.timeoutMs,
      });
    }
  })().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
