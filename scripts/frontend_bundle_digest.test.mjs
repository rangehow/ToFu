import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  GATE_EXIT,
  checkBundleFreshness,
  computeAuthoringDigest,
} from "./frontend_bundle_digest.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DIGEST_SCRIPT = path.join(REPO_ROOT, "scripts/frontend_bundle_digest.mjs");

function makeFixture({ withAuthoringInputs = true, withAuthoringDigest = false } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-fe-freshness-"));
  fs.mkdirSync(path.join(root, "frontend/src"), { recursive: true });
  fs.mkdirSync(path.join(root, "static/vite/assets"), { recursive: true });

  fs.writeFileSync(
    path.join(root, "frontend/src/main.ts"),
    "export const version = 1;\n",
  );
  if (withAuthoringInputs) {
    fs.writeFileSync(
      path.join(root, "frontend/authoring-inputs.json"),
      JSON.stringify(
        {
          configPaths: ["frontend/authoring-inputs.json", "index.html"],
          sourceSuffixes: [".ts", ".js", ".css", ".json", ".html"],
          entries: { main: "frontend/src/main.ts" },
        },
        null,
        2,
      ),
    );
    fs.writeFileSync(path.join(root, "index.html"), "<html></html>\n");
  }

  fs.writeFileSync(
    path.join(root, "static/vite/assets/main-abc.js"),
    "console.log(1);\n",
  );
  const manifest = {
    "frontend/src/main.ts": {
      file: "assets/main-abc.js",
      isEntry: true,
    },
  };
  if (withAuthoringDigest) {
    manifest["frontend/src/main.ts"].tofuAuthoringSha256 = computeAuthoringDigest(root).digest;
  }
  fs.writeFileSync(
    path.join(root, "static/vite/manifest.json"),
    `${JSON.stringify(manifest, null, 2)}\n`,
  );
  return root;
}

test("checkBundleFreshness detects stale mtime when manifest has no authoring digest", () => {
  const root = makeFixture({ withAuthoringInputs: true, withAuthoringDigest: false });
  try {
    const manifestPath = path.join(root, "static/vite/manifest.json");
    const srcPath = path.join(root, "frontend/src/main.ts");
    const nowSec = Date.now() / 1000;

    // Source older than manifest -> fresh.
    fs.utimesSync(srcPath, nowSec - 20, nowSec - 20);
    fs.utimesSync(path.join(root, "frontend/authoring-inputs.json"), nowSec - 20, nowSec - 20);
    fs.utimesSync(path.join(root, "index.html"), nowSec - 20, nowSec - 20);
    fs.utimesSync(manifestPath, nowSec - 5, nowSec - 5);

    const fresh = checkBundleFreshness(root, "static/vite");
    assert.equal(fresh.fresh, true, JSON.stringify(fresh));

    // Editing a test-only file newer than manifest must NOT mark the bundle stale.
    const unitTestPath = path.join(root, "frontend/src/main.test.ts");
    fs.writeFileSync(unitTestPath, "export {};\n");
    fs.utimesSync(unitTestPath, nowSec + 10, nowSec + 10);
    assert.equal(checkBundleFreshness(root, "static/vite").fresh, true);

    // Modifying a real frontend source newer than manifest -> stale (exit 35 in CLI).
    fs.writeFileSync(srcPath, "export const version = 2;\n");
    fs.utimesSync(srcPath, nowSec + 20, nowSec + 20);

    const stale = checkBundleFreshness(root, "static/vite");
    assert.equal(stale.fresh, false, JSON.stringify(stale));
    assert.ok(stale.newerFiles.includes("frontend/src/main.ts"), JSON.stringify(stale));

    const cli = spawnSync(
      process.execPath,
      [DIGEST_SCRIPT, "--project", root, "--path", "static/vite", "--check-freshness"],
      { encoding: "utf8" },
    );
    assert.equal(cli.status, GATE_EXIT["frontend-bundle-stale"]);
    assert.equal(cli.status, 35);
    assert.match(cli.stderr, /frontend-bundle-stale:/);
    assert.match(cli.stderr, /frontend\/src\/main\.ts/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("checkBundleFreshness uses recorded tofuAuthoringSha256 content digest when present", () => {
  const root = makeFixture({ withAuthoringInputs: true, withAuthoringDigest: true });
  try {
    const manifestPath = path.join(root, "static/vite/manifest.json");
    const srcPath = path.join(root, "frontend/src/main.ts");
    const nowSec = Date.now() / 1000;

    // Touching mtime without changing bytes stays fresh when authoring digest matches.
    fs.utimesSync(manifestPath, nowSec - 30, nowSec - 30);
    fs.utimesSync(srcPath, nowSec + 10, nowSec + 10);
    const untouched = checkBundleFreshness(root, "static/vite");
    assert.equal(untouched.fresh, true, JSON.stringify(untouched));
    assert.equal(untouched.mode, "authoring-digest");

    // Changing source bytes fails freshness even if mtime is backdated older than manifest.
    fs.writeFileSync(srcPath, "export const version = 99;\n");
    fs.utimesSync(srcPath, nowSec - 60, nowSec - 60);
    const drifted = checkBundleFreshness(root, "static/vite");
    assert.equal(drifted.fresh, false, JSON.stringify(drifted));
    assert.equal(drifted.mode, "authoring-digest");
    assert.match(drifted.detail, /tofuAuthoringSha256/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("checkBundleFreshness treats binary-only staging dirs without frontend sources as fresh", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-fe-nosrc-"));
  try {
    fs.mkdirSync(path.join(root, "static/vite/assets"), { recursive: true });
    fs.writeFileSync(path.join(root, "static/vite/assets/main-abc.js"), "console.log(1);\n");
    fs.writeFileSync(
      path.join(root, "static/vite/manifest.json"),
      JSON.stringify({ "frontend/src/main.ts": { file: "assets/main-abc.js", isEntry: true } }),
    );
    const res = checkBundleFreshness(root, "static/vite");
    assert.equal(res.fresh, true, JSON.stringify(res));
    assert.equal(res.mode, "no-authoring-sources");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("deploy_local.sh --skip-frontend refuses stale frontend sources (exit 35) unless --allow-stale-frontend is passed", () => {
  const root = makeFixture({ withAuthoringInputs: true, withAuthoringDigest: true });
  try {
    fs.mkdirSync(path.join(root, "scripts"), { recursive: true });
    fs.mkdirSync(path.join(root, "data/releases"), { recursive: true });
    fs.mkdirSync(path.join(root, "target/release"), { recursive: true });
    fs.copyFileSync(path.join(REPO_ROOT, "scripts/deploy_local.sh"), path.join(root, "scripts/deploy_local.sh"));
    fs.copyFileSync(DIGEST_SCRIPT, path.join(root, "scripts/frontend_bundle_digest.mjs"));
    fs.chmodSync(path.join(root, "scripts/deploy_local.sh"), 0o755);

    // Mutate frontend source without rebuilding static/vite/manifest.json.
    fs.writeFileSync(path.join(root, "frontend/src/main.ts"), "export const version = 2;\n");

    const env = { ...process.env };
    for (const key of [
      "GIT_DIR",
      "GIT_WORK_TREE",
      "GIT_INDEX_FILE",
      "GIT_COMMON_DIR",
      "GIT_OBJECT_DIRECTORY",
      "GIT_ALTERNATE_OBJECT_DIRECTORIES",
      "GIT_PREFIX",
      "GIT_SUPER_PREFIX",
    ]) {
      delete env[key];
    }

    const refused = spawnSync(
      "bash",
      [path.join(root, "scripts/deploy_local.sh"), "--skip-frontend", "--no-prune"],
      { cwd: root, env, encoding: "utf8" },
    );
    assert.equal(refused.status, 35, `${refused.stdout}\n${refused.stderr}`);
    assert.match(`${refused.stdout}\n${refused.stderr}`, /REFUSED \(frontend-bundle-stale\)/);
    assert.match(`${refused.stdout}\n${refused.stderr}`, /--allow-stale-frontend/);

    // With --allow-stale-frontend, the freshness gate is bypassed with a warning
    // (the deploy later stops at cargo/stubbed tools, never at exit 35).
    const stubBin = path.join(root, "stub-bin");
    fs.mkdirSync(stubBin, { recursive: true });
    fs.writeFileSync(path.join(stubBin, "cargo"), "#!/usr/bin/env bash\nexit 99\n");
    fs.chmodSync(path.join(stubBin, "cargo"), 0o755);

    const overridden = spawnSync(
      "bash",
      [
        path.join(root, "scripts/deploy_local.sh"),
        "--skip-frontend",
        "--allow-stale-frontend",
        "--no-prune",
      ],
      { cwd: root, env: { ...env, PATH: `${stubBin}:${env.PATH || ""}` }, encoding: "utf8" },
    );
    const out = `${overridden.stdout}\n${overridden.stderr}`;
    assert.notEqual(overridden.status, 35, out);
    assert.match(out, /WARNING: --allow-stale-frontend set/);
    assert.match(out, /Frontend bundle asserted: static\/vite manifest/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
