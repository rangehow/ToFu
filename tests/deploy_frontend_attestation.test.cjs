"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const ROOT = path.resolve(__dirname, "..");
const RECEIPT_SCRIPT = path.join(ROOT, "scripts/deploy_receipt.sh");

function sha256(text) {
  return crypto.createHash("sha256").update(text).digest("hex");
}

test("deploy_receipt.sh frontend updates expected manifest digest while preserving the prevSha256 hash chain", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-fe-attest-"));
  try {
    const slotSha = "a".repeat(64);
    const oldManifestSha = "1".repeat(64);
    const oldTreeSha = "2".repeat(64);
    const newManifestSha = "3".repeat(64);
    const newTreeSha = "4".repeat(64);
    const slotDir = path.join(tmp, slotSha);
    fs.mkdirSync(slotDir, { recursive: true });
    fs.writeFileSync(path.join(slotDir, "manifest.json"), JSON.stringify({
      sha256: slotSha,
      sourceRevision: "b".repeat(40),
    }));

    const runReceipt = (args, extraEnv = {}) => {
      const res = spawnSync("bash", [RECEIPT_SCRIPT, ...args], {
        cwd: ROOT,
        env: { ...process.env, TOFU_RECEIPT_SERVING: "off", ...extraEnv },
        encoding: "utf8",
      });
      return res;
    };

    assert.equal(
      runReceipt(["begin", "--release-dir", slotDir, "--revision", "b".repeat(40), "--server-sha", slotSha]).status,
      0,
    );
    assert.equal(
      runReceipt(["stage", "--release-dir", slotDir, "--state", "published"]).status,
      0,
    );

    const buildBlock = JSON.stringify({
      provider: "tofu-xtask-ship",
      command: "cargo build --locked --offline --release -p tofu-server --bin tofu-server",
      locked: true,
      offline: true,
      profile: "release",
      sourceRevision: "b".repeat(40),
      headAtStart: "b".repeat(40),
      headAtFinish: "b".repeat(40),
      sourceMovedDuringBuild: false,
      verified: true,
      literalsChecked: 1,
      reused: false,
      artifacts: [
        { role: "server", path: "target/release/tofu-server", kind: "file", sha256: slotSha, size: 100 },
        {
          role: "frontend",
          path: "static/vite",
          kind: "tree",
          source: "checkout",
          sha256: oldTreeSha,
          size: 2048,
          manifestSha256: oldManifestSha,
          files: 10,
          entries: 1,
          entryChunk: "assets/main-old.js",
        },
      ],
      frontend: {
        source: "checkout",
        path: "static/vite",
        manifestPath: "static/vite/manifest.json",
        manifestSha256: oldManifestSha,
        treeSha256: oldTreeSha,
        files: 10,
        entries: 1,
        entryChunk: "assets/main-old.js",
      },
    });
    const prov = runReceipt(["provenance", "--release-dir", slotDir], { DEPLOY_RECEIPT_BUILD: buildBlock });
    assert.equal(prov.status, 0, prov.stderr);

    const conf = runReceipt([
      "confirm",
      "--release-dir", slotDir,
      "--live-digest", slotSha,
      "--live-frontend-manifest-sha", oldManifestSha,
    ]);
    assert.equal(conf.status, 0, conf.stderr);

    // Refuses a live mismatch before mutating the receipt.
    const badRefresh = runReceipt(
      [
        "frontend",
        "--release-dir", slotDir,
        "--live-frontend-manifest-sha", sha256("other"),
      ],
      {
        DEPLOY_RECEIPT_FRONTEND: JSON.stringify({
          source: "checkout",
          manifestSha256: newManifestSha,
          treeSha256: newTreeSha,
          files: 12,
          entries: 1,
          bytes: 4096,
          entryChunk: "assets/main-new.js",
        }),
      },
    );
    assert.equal(badRefresh.status, 7);

    // Valid zero-downtime frontend attestation succeeds, updates both top-level and build frontend digests,
    // and keeps the hash chain valid.
    const okRefresh = runReceipt(
      [
        "frontend",
        "--release-dir", slotDir,
        "--live-frontend-manifest-sha", newManifestSha,
        "--detail", "zero-downtime refresh test",
      ],
      {
        DEPLOY_RECEIPT_FRONTEND: JSON.stringify({
          source: "checkout",
          manifestSha256: newManifestSha,
          treeSha256: newTreeSha,
          files: 12,
          entries: 1,
          bytes: 4096,
          entryChunk: "assets/main-new.js",
        }),
      },
    );
    assert.equal(okRefresh.status, 0, okRefresh.stderr);

    const doc = JSON.parse(fs.readFileSync(path.join(slotDir, "deploy-receipt.json"), "utf8"));
    assert.equal(doc.state, "verified");
    assert.equal(doc.frontend.manifestSha256, newManifestSha);
    assert.equal(doc.liveFrontendManifestSha256, newManifestSha);
    assert.equal(doc.build.frontend.manifestSha256, newManifestSha);
    assert.equal(doc.build.artifacts.find((a) => a.role === "frontend").manifestSha256, newManifestSha);

    const chainCheck = runReceipt(["verify-chain", "--release-dir", slotDir]);
    assert.equal(chainCheck.status, 0, chainCheck.stderr);

    const showCheck = runReceipt(["show", "--release-dir", slotDir]);
    assert.equal(showCheck.status, 0, showCheck.stderr);
    assert.match(showCheck.stdout, /verified/i);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
