"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const ROOT = path.resolve(__dirname, "..");
const SCRIPT = path.join(ROOT, "scripts/manager_activation.sh");
const FINGERPRINT = "a".repeat(64);

function sha256(text) {
  return crypto.createHash("sha256").update(text).digest("hex");
}

function makeFixture(label) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), `tofu-mgr-pub-${label}-`));
  const published = path.join(root, "data/releases/manager-current/tofu-manager");
  fs.mkdirSync(path.dirname(published), { recursive: true });
  const body = `#!/bin/sh\nprintf '%s\\n' ${FINGERPRINT}\n`;
  fs.writeFileSync(published, body, { mode: 0o755 });
  const procRoot = path.join(root, "proc");
  const pidDir = path.join(procRoot, "4242");
  fs.mkdirSync(pidDir, { recursive: true });
  fs.writeFileSync(path.join(pidDir, "cmdline"), `${published}\0`);
  fs.writeFileSync(path.join(pidDir, "status"), "Name:\ttofu-manager\nPPid:\t1\n");
  return { root, published, procRoot, publishedSha: sha256(body) };
}

function startStub(getHealth, onReload) {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      let raw = "";
      req.on("data", (chunk) => {
        raw += chunk;
      });
      req.on("end", () => {
        if (req.method === "GET" && req.url === "/health") {
          const payload = JSON.stringify(getHealth());
          res.writeHead(200, { "content-type": "application/json" });
          res.end(payload);
          return;
        }
        if (req.method === "POST" && req.url === "/reload") {
          const reply = onReload ? onReload(raw) : { status: 409, body: { ok: false } };
          res.writeHead(reply.status, { "content-type": "application/json" });
          res.end(JSON.stringify(reply.body));
          return;
        }
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: false }));
      });
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        url: `http://127.0.0.1:${addr.port}`,
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

function runScript(args) {
  return new Promise((resolve, reject) => {
    const child = spawn("bash", [SCRIPT, ...args], {
      cwd: ROOT,
      env: { ...process.env, TOFU_MANAGER_ACTIVATION_NO_RESTART: "1" },
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    child.on("error", reject);
    child.on("close", (code) => {
      resolve({ code, stdout, stderr, json: JSON.parse(stdout) });
    });
  });
}

test("manager_activation treats matching digest with servingImage.published=false as stale and activates via reload", async () => {
  const fx = makeFixture("unpublished");
  let publishedFlag = false;
  let reloadCalls = 0;
  const stub = await startStub(
    () => ({
      ok: true,
      managerPid: 4242,
      binarySha256: fx.publishedSha,
      executable: {
        sha256: fx.publishedSha,
        path: publishedFlag ? fx.published : path.join(fx.root, "target/release/tofu-manager"),
        profile: "release",
        pathClass: publishedFlag ? "published-release" : "workspace-release",
        published: publishedFlag,
        pid: 4242,
      },
    }),
    () => {
      reloadCalls += 1;
      publishedFlag = true;
      return { status: 202, body: { ok: true, reloading: true, binarySha256: fx.publishedSha } };
    },
  );
  try {
    const measured = await runScript([
      "measure",
      "--project", fx.root,
      "--supervisor", stub.url,
      "--proc-root", fx.procRoot,
      "--json",
    ]);
    assert.equal(measured.code, 3);
    assert.equal(measured.json.active, false);
    assert.equal(measured.json.reason, "stale");
    assert.equal(measured.json.activation, "stale");
    assert.equal(measured.json.checks.servingImagePublished, false);
    assert.match(measured.json.detail, /not published/);

    const activated = await runScript([
      "activate",
      "--project", fx.root,
      "--supervisor", stub.url,
      "--proc-root", fx.procRoot,
      "--timeout", "5",
      "--no-restart",
      "--json",
    ]);
    assert.equal(reloadCalls, 1);
    assert.equal(activated.code, 0);
    assert.equal(activated.json.active, true);
    assert.equal(activated.json.reason, "active");
    assert.equal(activated.json.checks.servingImagePublished, true);
    assert.equal(activated.json.recovery.reloadAttempted, true);
    assert.equal(activated.json.recovery.reloaded, true);
  } finally {
    await stub.close();
    fs.rmSync(fx.root, { recursive: true, force: true });
  }
});

test("manager_activation handles missing executable (legacy) and missing executable.published (fail-closed)", async () => {
  const fx = makeFixture("legacy");
  let payload = { ok: true, managerPid: 4242, binarySha256: fx.publishedSha };
  const stub = await startStub(() => payload);
  try {
    const legacy = await runScript([
      "measure",
      "--project", fx.root,
      "--supervisor", stub.url,
      "--proc-root", fx.procRoot,
      "--json",
    ]);
    assert.equal(legacy.code, 0);
    assert.equal(legacy.json.active, true);
    assert.equal(legacy.json.servingImage.known, false);
    assert.equal(legacy.json.checks.servingImagePublished, null);

    payload = {
      ok: true,
      managerPid: 4242,
      binarySha256: fx.publishedSha,
      executable: { sha256: fx.publishedSha, pid: 4242 },
    };
    const missingPublished = await runScript([
      "measure",
      "--project", fx.root,
      "--supervisor", stub.url,
      "--proc-root", fx.procRoot,
      "--json",
    ]);
    assert.equal(missingPublished.code, 3);
    assert.equal(missingPublished.json.active, false);
    assert.equal(missingPublished.json.reason, "stale");
    assert.equal(missingPublished.json.checks.servingImagePublished, false);

    payload = {
      ok: true,
      managerPid: 4242,
      binarySha256: fx.publishedSha,
      executable: {
        sha256: fx.publishedSha,
        path: fx.published,
        pathClass: "published-release",
        published: true,
        pid: 4242,
      },
    };
    const active = await runScript([
      "measure",
      "--project", fx.root,
      "--supervisor", stub.url,
      "--proc-root", fx.procRoot,
      "--json",
    ]);
    assert.equal(active.code, 0);
    assert.equal(active.json.active, true);
    assert.equal(active.json.checks.servingImagePublished, true);
  } finally {
    await stub.close();
    fs.rmSync(fx.root, { recursive: true, force: true });
  }
});
