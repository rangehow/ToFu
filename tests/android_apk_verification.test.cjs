"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

test("APK verifier separates debug and pinned release builds and refuses invalid SDK results", () => {
  const root = path.resolve(__dirname, "..");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-apk-"));
  try {
    const gradle = fs.readFileSync(path.join(root, "android/app/build.gradle.kts"), "utf8");
    const version = gradle.match(/versionName = "([^"]+)"/)[1];
    const code = gradle.match(/versionCode = (\d+)/)[1];
    const pin = "ab".repeat(32);
    const fixture = path.join(dir, "fixture app.apk");
    fs.writeFileSync(fixture, "fixture, not a real APK");
    const signer = "Signer #1 certificate DN: CN=Test\nSigner #1 certificate SHA-256 digest: " + pin;
    const app = "package: name='com.tofu.client' versionCode='" + code + "' versionName='" + version + "' platformBuildVersionName='14'";
    const debug = app.replace("client'", "client.debug'").replace(version, version + "-debug") + "\napplication-debuggable";
    // Only the SDK output and exit code are simulated. No signing keys are used.
    const shim = (name, body) => fs.writeFileSync(path.join(dir, name),
      "#!/bin/sh\nset -eu\n" + body + "\n", { mode: 0o755 });
    shim("apksigner", '[ "$1" = verify ] && [ "$2" = --print-certs ] && [ -f "$3" ] || exit 2\ncat signer\nexit "$VERIFY_EXIT"');
    shim("aapt", '[ "$1" = dump ] && [ "$2" = badging ] && [ -f "$3" ] || exit 2\ncat badging');
    const run = (variant, manifest, cert = signer, exit = 0, fingerprint = pin) => {
      fs.writeFileSync(path.join(dir, "badging"), manifest + "\n");
      fs.writeFileSync(path.join(dir, "signer"), cert + "\n");
      return spawnSync(process.execPath, [path.join(root, "scripts/verify_android_apk.mjs"), variant,
        fixture, ...(variant === "release" ? [fingerprint] : [])], {
        cwd: dir, encoding: "utf8", env: { PATH: dir + ":/usr/bin:/bin", VERIFY_EXIT: String(exit) },
      });
    };
    const release = run("release", app);
    assert.equal(release.status, 0, release.stderr);
    const record = JSON.parse(release.stdout);
    assert.equal(record.sha256, createHash("sha256").update(fs.readFileSync(fixture)).digest("hex"));
    assert.equal(record.versionName, version);
    assert.equal(record.versionCode, Number(code));
    assert.equal(record.signerSha256, pin);
    const publicCert = signer.replace("CN=Test", "CN=Android Debug, O=Android, C=US");
    const dev = run("debug", debug, publicCert);
    assert.equal(dev.status, 0, dev.stderr);
    assert.equal(JSON.parse(dev.stdout).applicationId, "com.tofu.client.debug");
    for (const result of [
      run("debug", app, publicCert),
      run("release", debug),
      run("release", app + "\napplication-debuggable"),
      run("release", app.replace(version, "unexpected")),
      run("release", app.replace("versionCode='" + code, "versionCode='0")),
      run("release", app, publicCert),
      run("release", app, signer + "\n" + signer.replaceAll("#1", "#2")),
      run("release", app, signer, 0, "cd".repeat(32)),
      run("release", app, signer, 0, ""),
      run("release", app, signer, 1),
    ]) {
      assert.notEqual(result.status, 0);
      assert.equal(result.stdout, "", "a rejected APK must not get a verification record");
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
