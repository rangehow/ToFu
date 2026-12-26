"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const {
  sha256File,
  makeSyntheticCheckout,
  writeFakeBin,
  writeReleaseFixture,
} = require("./desktop_packaging_helpers.cjs");

test("stage_native_bundle.sh preserves Linux POSIX hardlinks without hardlinks.tsv", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-stage-linux-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const stageScript = path.join(repo, "scripts", "stage_native_bundle.sh");

    const primaryNames = [
      "tofu",
      "tofu-server",
      "tofu-db",
      "tofu-sql-authority",
      "tofu-overleaf-mcp",
      "tofu-node",
      "tofu-fabric",
    ];
    const linBins = path.join(work, "lin-bins");
    fs.mkdirSync(linBins);
    for (const [idx, name] of primaryNames.entries()) {
      writeFakeBin(linBins, name, 2048 + idx * 64, name, true);
    }
    const linStage = path.join(work, "lin-stage");
    execFileSync("bash", [stageScript, "--bin-dir", linBins, linStage, "0.20.0"]);
    assert.ok(!fs.existsSync(path.join(linStage, "bin/hardlinks.tsv")));
    assert.equal(
      sha256File(path.join(linStage, "bin/tofu-fabric")),
      sha256File(path.join(linBins, "tofu-fabric")),
    );
    const serverStat = fs.statSync(path.join(linStage, "bin/tofu-server"));
    for (const alias of [
      "bin/tofu-engine",
      "bin/tofu-mcp-host",
      "bin/tofu-project-cli",
      "target/release/tofu-server",
      "target/release/tofu-engine",
    ]) {
      const st = fs.statSync(path.join(linStage, alias));
      assert.equal(st.dev, serverStat.dev, `${alias} dev`);
      assert.equal(st.ino, serverStat.ino, `${alias} must hardlink to bin/tofu-server`);
    }
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test("build_desktop_bundle.sh builds Linux tarball with POSIX hardlinks and ELF arch verification", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-linux-bundle-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const buildScript = path.join(repo, "scripts", "build_desktop_bundle.sh");
    const primary = [
      "tofu-server",
      "tofu",
      "tofu-db",
      "tofu-sql-authority",
      "tofu-node",
      "tofu-fabric",
      "tofu-overleaf-mcp",
    ];
    const linBins = path.join(work, "lin-bins");
    fs.mkdirSync(linBins);
    const arch = os.arch() === "arm64" ? "x86_64" : "aarch64";
    for (const name of primary) {
      const file = writeFakeBin(linBins, name, 4096, name, true);
      const elf = fs.readFileSync(file);
      elf.write("\x7fELF\x02\x01");
      elf.writeUInt16LE(3, 16);
      elf.writeUInt16LE(arch === "aarch64" ? 183 : 62, 18);
      fs.writeFileSync(file, elf);
    }
    const linOut = path.join(work, "lin-out");
    const assets = path.join(repo, "static", "icons");
    for (let i = 0; i < 1024; i++) {
      fs.writeFileSync(path.join(assets, `icon-${String(i).padStart(128, "0")}.svg`), "<svg/>");
    }
    execFileSync("bash", [buildScript, "--skip-build", "--bin-dir", linBins, "--out", linOut]);
    const tarball = path.join(linOut, `Tofu-0.20.0-linux-${arch}.tar.gz`);
    assert.ok(fs.existsSync(tarball));
    assert.equal(JSON.parse(fs.readFileSync(tarball + ".attestation.json", "utf8")).arch, arch);
    const listing = execFileSync("tar", ["-tvzf", tarball], { encoding: "utf8" });
    const hardlinkLines = listing.split("\n").filter((l) => l.startsWith("h"));
    assert.ok(
      hardlinkLines.length >= 10,
      `expected >=10 POSIX hardlinks in tarball, got ${hardlinkLines.length}`,
    );
    assert.ok(hardlinkLines.some((l) => /tofu-(server|engine|mcp-host|project-cli)/.test(l)));
    assert.match(listing, /\.tofu-prebuilt/);
    assert.match(listing, /bin\/tofu-fabric/);
    assert.match(listing, /static\/icons\/tofu\.ico/);

    const fabric = path.join(linOut, "desktop/Tofu/bin/tofu-fabric");
    const foreignElf = fs.readFileSync(fabric);
    foreignElf.writeUInt16LE(arch === "aarch64" ? 62 : 183, 18);
    fs.writeFileSync(fabric, foreignElf);
    const mixed = spawnSync("node", [
      path.join(repo, "scripts/linux_desktop_arch.mjs"),
      path.dirname(path.dirname(fabric)),
    ]);
    assert.notEqual(mixed.status, 0);
    assert.match(mixed.stderr.toString(), /tofu-fabric/);
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});

for (const platform of ["darwin-x86_64", "darwin-arm64"]) {
  test(`updater ${platform} checks Mach-O architecture before emitting any release files`, () => {
    const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-updater-darwin-arch-"));
    try {
      const repo = path.join(work, "repo");
      const bins = path.join(work, "bins");
      makeSyntheticCheckout(repo);
      fs.mkdirSync(bins);
      const arm = platform.endsWith("-arm64");
      const primary = [
        "tofu",
        "tofu-server",
        "tofu-db",
        "tofu-sql-authority",
        "tofu-overleaf-mcp",
        "tofu-node",
        "tofu-fabric",
        "tofu-manager",
      ];
      for (const variant of ["matching", "mislabeled", "mixed"]) {
        const out = path.join(work, variant);
        for (const name of primary) {
          const wrong = variant === "mislabeled" || (variant === "mixed" && name === "tofu-manager");
          writeReleaseFixture(bins, name, false, wrong ? !arm : arm);
        }
        const run = spawnSync(
          "bash",
          [
            path.join(repo, "scripts/package_release.sh"),
            "bundle",
            "--platform",
            platform,
            "--version",
            "0.20.0",
            "--bin-dir",
            bins,
            "--out",
            out,
          ],
          { encoding: "utf8" },
        );
        if (variant === "matching") {
          assert.equal(run.status, 0, run.stderr);
          const record = JSON.parse(
            fs.readFileSync(path.join(out, `platform-${platform}.json`), "utf8"),
          );
          assert.equal(record.platform, platform);
          assert.equal(record.artifact.sha256, sha256File(path.join(out, record.artifact.file)));
          if (platform === "darwin-arm64") {
            const stage = path.join(work, "deduplicated");
            execFileSync("bash", [
              path.join(repo, "scripts/stage_native_bundle.sh"),
              "--platform",
              platform,
              "--bin-dir",
              bins,
              "--no-hardlink-dups",
              stage,
              "0.20.0",
            ]);
            assert.ok(fs.existsSync(path.join(stage, "bin/hardlinks.tsv")));
          }
        } else {
          assert.notEqual(run.status, 0, variant);
          assert.ok(run.stderr.includes(platform), run.stderr);
          if (variant === "mixed") assert.match(run.stderr, /bin\/tofu-manager/);
          assert.deepEqual(
            fs.readdirSync(out).filter((f) => !f.startsWith("stage-")),
            [],
          );
          assert.ok(!fs.existsSync(path.join(out, `stage-${platform}`, "release-slot.json")));
        }
      }
    } finally {
      fs.rmSync(work, { recursive: true, force: true });
    }
  });
}

test("macOS cross-build uses launcher architecture and checks the mounted payload before attesting", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-dmg-test-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const bins = path.join(work, "bins");
    const shims = path.join(work, "tools");
    fs.mkdirSync(bins);
    fs.mkdirSync(shims);
    for (const name of [
      "tofu",
      "tofu-server",
      "tofu-db",
      "tofu-sql-authority",
      "tofu-overleaf-mcp",
      "tofu-node",
      "tofu-fabric",
    ]) {
      writeReleaseFixture(bins, name, false, false);
    }
    const shim = (name, body) =>
      fs.writeFileSync(path.join(shims, name), "#!/usr/bin/env bash\nset -eu\n" + body + "\n", {
        mode: 0o755,
      });
    shim("uname", 'if [[ "$1" == -m ]]; then echo arm64; else echo Darwin; fi');
    shim(
      "lipo",
      `[[ "$1" == -archs ]] && node -e '
      const fs = require("node:fs");
      const h = fs.readFileSync(process.argv[1]);
      if (h.length < 16 || h.readUInt32LE(0) !== 0xfeedfacf) process.exit(1);
      const cpu = h.readUInt32LE(4);
      if (cpu === 0x0100000c) console.log("arm64");
      else if (cpu === 0x01000007) console.log("x86_64");
      else process.exit(1);
    ' "$2"`,
    );
    shim("codesign", '[[ "$1" == --verify || "$*" == *"--sign - "* ]]');
    shim(
      "plutil",
      `case "$2" in
      CFBundleIdentifier) echo com.tofu.desktop ;;
      CFBundleShortVersionString) echo 0.20.0 ;;
      CFBundleExecutable) echo Tofu ;;
      *) exit 1 ;;
    esac`,
    );
    shim(
      "hdiutil",
      `case "$1" in
      create) tar -C "$5" -cf "\${!#}" . ;;
      verify) tar -tf "$2" >/dev/null ;;
      attach)
        tar -xf "\${!#}" -C "$6"
        if [[ -n "\${CORRUPT_MOUNT:-}" ]]; then
          node -e '
            const fs = require("node:fs");
            const h = Buffer.alloc(32);
            h.writeUInt32LE(0xfeedfacf, 0);
            h.writeUInt32LE(0x0100000c, 4);
            h.writeUInt32LE(2, 12);
            fs.writeFileSync(process.argv[1], h);
          ' "$6/Tofu.app/Contents/Resources/bin/tofu-fabric"
          chmod +x "$6/Tofu.app/Contents/Resources/bin/tofu-fabric"
        fi ;;
      detach) rm -r "$2/Tofu.app" "$2/Applications"; touch "$TMPDIR/detached" ;;
      *) exit 1 ;;
    esac`,
    );
    const out = path.join(work, "dist");
    const build = (corrupt) =>
      spawnSync(
        "bash",
        [path.join(repo, "scripts/build_desktop_bundle.sh"), "--skip-build", "--bin-dir", bins, "--out", out],
        {
          env: { PATH: `${shims}:${process.env.PATH}`, TMPDIR: work, CORRUPT_MOUNT: corrupt },
          encoding: "utf8",
        },
      );
    const result = build("");
    assert.equal(result.status, 0, result.stderr);
    const dmg = path.join(out, "Tofu-0.20.0-macos-x86_64.dmg");
    const att = JSON.parse(fs.readFileSync(dmg + ".attestation.json", "utf8"));
    assert.equal(att.arch, "x86_64");
    assert.equal(att.filename, path.basename(dmg));
    assert.equal(att.sha256, sha256File(dmg));
    const resourcesDir = path.join(out, "desktop", "Tofu.app", "Contents", "Resources");
    assert.ok(!fs.existsSync(path.join(resourcesDir, "tofu.desktop")));
    assert.ok(!fs.existsSync(path.join(resourcesDir, "install.sh")));
    assert.ok(fs.existsSync(path.join(work, "detached")));
    fs.unlinkSync(path.join(work, "detached"));

    const failed = build("yes");
    assert.notEqual(failed.status, 0);
    assert.match(failed.stderr, /wrong architecture .*tofu-fabric/);
    assert.ok(fs.existsSync(path.join(work, "detached")));
    assert.ok(!fs.existsSync(dmg + ".attestation.json"));
    assert.ok(!fs.existsSync(dmg + ".sha256"));

    writeReleaseFixture(bins, "tofu-fabric", false, true);
    const badStage = build("");
    assert.notEqual(badStage.status, 0);
    assert.match(badStage.stderr, /invalid Mach-O executable for darwin-x86_64: bin\/tofu-fabric/);
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});
