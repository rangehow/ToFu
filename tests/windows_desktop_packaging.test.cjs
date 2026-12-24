"use strict";

const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const REPO_ROOT = path.resolve(__dirname, "..");
const PNG_SIG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function sha256File(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function walkFiles(dir, base = dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkFiles(full, base));
    } else if (entry.isFile()) {
      out.push(path.relative(base, full).split(path.sep).join("/"));
    }
  }
  return out.sort();
}

function parseHardlinks(text) {
  const map = new Map();
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const parts = line.split("\t");
    assert.equal(parts.length, 2, `invalid hardlinks.tsv row: ${raw}`);
    map.set(parts[0], parts[1]);
  }
  return map;
}

function makeSyntheticCheckout(root) {
  fs.mkdirSync(path.join(root, "scripts"), { recursive: true });
  fs.mkdirSync(path.join(root, "contracts"), { recursive: true });
  fs.mkdirSync(path.join(root, "static", "icons"), { recursive: true });
  fs.mkdirSync(path.join(root, "static", "vite", "assets"), { recursive: true });
  fs.mkdirSync(path.join(root, "desktop", "windows"), { recursive: true });

  for (const rel of [
    "scripts/stage_native_bundle.sh",
    "scripts/build_desktop_bundle.sh",
    "scripts/linux_desktop_arch.mjs",
    "scripts/package_release.sh",
    "scripts/verify_macos_dmg.sh",
    "scripts/frontend_bundle_digest.mjs",
    "static/icons/tofu.ico",
    "desktop/tofu.desktop",
    "desktop/install-linux.sh",
    "desktop/windows/README-Windows.txt",
    "desktop/windows/Tofu.iss",
    "desktop/windows/wizard-sidebar.png",
    "desktop/windows/wizard-small.png",
    "desktop/windows/Create-Tofu-Shortcut.ps1",
  ]) {
    fs.copyFileSync(path.join(REPO_ROOT, rel), path.join(root, rel));
    if (rel.endsWith(".sh")) fs.chmodSync(path.join(root, rel), 0o755);
  }

  fs.writeFileSync(path.join(root, "VERSION"), "0.20.0\n");
  fs.writeFileSync(path.join(root, "index.html"), "<!doctype html><title>Tofu</title>\n");
  fs.writeFileSync(path.join(root, "contracts", "storage_v2.json"), '{"schema":2}\n');
  fs.writeFileSync(
    path.join(root, "contracts", "native_storage_connection_v2.json"),
    '{"schema":2}\n',
  );
  fs.writeFileSync(
    path.join(root, "static", "vite", "assets", "main-test.js"),
    'console.log("tofu");\n',
  );
  fs.writeFileSync(
    path.join(root, "static", "vite", "manifest.json"),
    JSON.stringify({
      "frontend/src/main.ts": {
        file: "assets/main-test.js",
        isEntry: true,
      },
    }),
  );
}

function writeFakeBin(dir, name, sizeBytes, seed, executable, machine = 0x8664) {
  const buf = Buffer.alloc(sizeBytes);
  const tag = Buffer.from(`TOFU-BIN:${seed}:`);
  for (let i = 0; i < sizeBytes; i++) {
    buf[i] = tag[i % tag.length] ^ ((i * 31) & 0xff);
  }
  if (name.endsWith(".exe")) {
    // Synthetic DOS/PE headers only. Native execution belongs to the Windows job.
    buf.write("MZ");
    buf.writeUInt32LE(0x80, 0x3c);
    buf.write("PE\0\0", 0x80);
    buf.writeUInt16LE(machine, 0x84);
    buf.writeUInt16LE(0xf0, 0x94);
    buf.writeUInt16LE(0x22, 0x96);
    buf.writeUInt16LE(0x20b, 0x98);
  }
  const full = path.join(dir, name);
  fs.writeFileSync(full, buf);
  if (executable) fs.chmodSync(full, 0o755);
  return full;
}

test("static/icons/tofu.ico is a valid multi-size PNG-compressed ICO (16/32/48/256)", () => {
  const icoPath = path.join(REPO_ROOT, "static", "icons", "tofu.ico");
  assert.ok(fs.existsSync(icoPath), "static/icons/tofu.ico must exist");
  const buf = fs.readFileSync(icoPath);
  assert.ok(buf.length >= 6 + 4 * 16, "ICO too small");
  assert.equal(buf.readUInt16LE(0), 0, "ICONDIR.idReserved must be 0");
  assert.equal(buf.readUInt16LE(2), 1, "ICONDIR.idType must be 1 (ICO)");
  const count = buf.readUInt16LE(4);
  assert.equal(count, 4, "expected 4 icon frames");

  const expectedSizes = [16, 32, 48, 256];
  let prevEnd = 6 + count * 16;
  for (let i = 0; i < count; i++) {
    const base = 6 + i * 16;
    const expected = expectedSizes[i];
    const rawW = buf.readUInt8(base);
    const rawH = buf.readUInt8(base + 1);
    assert.equal(rawW === 0 ? 256 : rawW, expected, `frame ${i} width`);
    assert.equal(rawH === 0 ? 256 : rawH, expected, `frame ${i} height`);
    assert.equal(buf.readUInt16LE(base + 6), 32, `frame ${i} bit count`);
    const bytesInRes = buf.readUInt32LE(base + 8);
    const offset = buf.readUInt32LE(base + 12);
    assert.ok(offset >= prevEnd && offset + bytesInRes <= buf.length, `frame ${i} bounds`);
    prevEnd = offset + bytesInRes;
    const frame = buf.subarray(offset, offset + bytesInRes);
    assert.ok(frame.subarray(0, 8).equals(PNG_SIG), `frame ${i} must be PNG-compressed`);
    assert.equal(frame.subarray(12, 16).toString("ascii"), "IHDR");
    assert.equal(frame.readUInt32BE(16), expected, `frame ${i} PNG width`);
    assert.equal(frame.readUInt32BE(20), expected, `frame ${i} PNG height`);
  }
});

test("no legacy tracked .bmp files under desktop/ or static/", () => {
  const tracked = execFileSync("git", ["ls-files", "desktop/", "static/"], {
    cwd: REPO_ROOT,
    encoding: "utf8",
  })
    .split("\n")
    .filter(Boolean);
  const bmps = tracked.filter((f) => f.toLowerCase().endsWith(".bmp"));
  assert.deepEqual(bmps, [], `unexpected tracked BMP files: ${bmps.join(", ")}`);
});

test("Windows Inno Setup installer has branded HiDPI PNG banners and force-close service teardown", () => {
  const iss = fs.readFileSync(path.join(REPO_ROOT, "desktop", "windows", "Tofu.iss"), "utf8");
  assert.match(iss, /^WizardImageFile=wizard-sidebar\.png$/m);
  assert.match(iss, /^WizardSmallImageFile=wizard-small\.png$/m);
  assert.match(iss, /^CloseApplicationsForce=yes$/m);
  assert.doesNotMatch(iss, /^AppMutex=/m, "AppMutex must not block [Code] force-close prompt");
  assert.match(iss, /AppUserModelID:\s*"Tofu\.Desktop\.App"/);
  assert.match(iss, /function PrepareToInstall/);
  assert.match(iss, /function InitializeUninstall/);
  assert.match(iss, /StopAllTofuServices/);
  assert.match(iss, /desktop --stop --project/);
  assert.match(iss, /taskkill\.exe/);
  for (const [name, w, h] of [
    ["wizard-sidebar.png", 328, 628],
    ["wizard-small.png", 110, 116],
  ]) {
    const buf = fs.readFileSync(path.join(REPO_ROOT, "desktop", "windows", name));
    assert.ok(buf.subarray(0, 8).equals(PNG_SIG), `${name} must be a PNG`);
    assert.equal(buf.subarray(12, 16).toString("ascii"), "IHDR");
    assert.equal(buf.readUInt32BE(16), w, `${name} width`);
    assert.equal(buf.readUInt32BE(20), h, `${name} height`);
  }
});

test("Create-Tofu-Shortcut.ps1 is PS 5.1 compatible pure ASCII and covers icon + hardlinks + exit codes", () => {
  const ps1 = fs.readFileSync(
    path.join(REPO_ROOT, "desktop", "windows", "Create-Tofu-Shortcut.ps1"),
    "utf8",
  );
  for (let i = 0; i < ps1.length; i++) {
    assert.ok(ps1.charCodeAt(i) < 128, `non-ASCII char at index ${i} in Create-Tofu-Shortcut.ps1`);
  }
  assert.match(ps1, /^#Requires -Version 5\.1/m);
  assert.match(ps1, /static\\icons\\tofu\.ico/);
  assert.match(ps1, /bin\\hardlinks\.tsv/);
  assert.match(ps1, /New-Item -ItemType HardLink/);
  assert.match(ps1, /autostart --enable --app-path "\$LauncherExe" --arg "--no-browser" --cwd "\$BundleRoot"/);
  assert.match(ps1, /\$LASTEXITCODE -ne 0/);
  assert.equal((ps1.match(/\{/g) || []).length, (ps1.match(/\}/g) || []).length);
  assert.equal((ps1.match(/\(/g) || []).length, (ps1.match(/\)/g) || []).length);
});

test("make build-native keeps the executable suffix on Windows multicall aliases", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-windows-make-"));
  try {
    const dir = path.join(work, "release");
    fs.mkdirSync(dir);
    for (const name of ["tofu", "tofu-server"]) writeFakeBin(dir, name + ".exe", 4096, name, false);
    // Stand in only for Cargo. Run the real post-build alias recipe twice.
    for (const pass of [1, 2]) {
      const run = spawnSync("make", ["build-native", "CARGO=true", "CARGO_TARGET_DIR=" + work],
        { cwd: REPO_ROOT, encoding: "utf8" });
      assert.equal(run.status, 0, `pass ${pass}: ${run.stderr}`);
      for (const alias of ["tofu-manager", "tofu-engine", "tofu-mcp-host", "tofu-project-cli"]) {
        const target = alias === "tofu-manager" ? "tofu" : "tofu-server";
        assert.equal(fs.statSync(path.join(dir, alias + ".exe")).ino, fs.statSync(path.join(dir, target + ".exe")).ino);
      }
    }
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test("stage_native_bundle.sh deduplicates Windows .exe aliases and preserves Linux hardlinks", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-stage-pkg-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const stageScript = path.join(repo, "scripts", "stage_native_bundle.sh");

    // 1. Windows with distinct binaries (including standalone tofu-manager.exe).
    const winBinsStandalone = path.join(work, "win-bins-standalone");
    fs.mkdirSync(winBinsStandalone);
    const primaryNames = [
      "tofu",
      "tofu-server",
      "tofu-db",
      "tofu-sql-authority",
      "tofu-overleaf-mcp",
      "tofu-node",
      "tofu-fabric",
      "tofu-manager",
    ];
    for (const [idx, name] of primaryNames.entries()) {
      writeFakeBin(winBinsStandalone, `${name}.exe`, 4096 + idx * 128, name, false);
    }
    const winStageStandalone = path.join(work, "win-stage-standalone");
    execFileSync("bash", [stageScript, "--exe-suffix", ".exe", "--bin-dir", winBinsStandalone, winStageStandalone, "0.20.0"]);

    const filesStandalone = walkFiles(winStageStandalone);
    const exesStandalone = filesStandalone.filter((f) => f.endsWith(".exe"));
    assert.deepEqual(exesStandalone, primaryNames.map((name) => `bin/${name}.exe`).sort());
    assert.ok(!fs.existsSync(path.join(winStageStandalone, "target")), "target/release must be omitted on Windows");
    assert.ok(filesStandalone.includes(".tofu-prebuilt"));
    assert.ok(filesStandalone.includes("static/icons/tofu.ico"));
    assert.ok(filesStandalone.includes("README-Windows.txt"));
    assert.ok(filesStandalone.includes("Create-Tofu-Shortcut.ps1"));
    assert.equal(
      sha256File(path.join(winStageStandalone, "static/icons/tofu.ico")),
      sha256File(path.join(REPO_ROOT, "static/icons/tofu.ico")),
    );
    const linksStandalone = parseHardlinks(fs.readFileSync(path.join(winStageStandalone, "bin/hardlinks.tsv"), "utf8"));
    assert.deepEqual(
      [...linksStandalone.entries()].sort(),
      [
        ["bin/tofu-engine.exe", "bin/tofu-server.exe"],
        ["bin/tofu-mcp-host.exe", "bin/tofu-server.exe"],
        ["bin/tofu-project-cli.exe", "bin/tofu-server.exe"],
      ],
    );

    // 2. Windows where tofu-manager.exe is byte-identical to tofu.exe -> deduplicated.
    const winBinsSame = path.join(work, "win-bins-same");
    fs.mkdirSync(winBinsSame);
    for (const [idx, name] of primaryNames.slice(0, -1).entries()) {
      writeFakeBin(winBinsSame, `${name}.exe`, 4096 + idx * 128, name, false);
    }
    fs.copyFileSync(path.join(winBinsSame, "tofu.exe"), path.join(winBinsSame, "tofu-manager.exe"));
    const winStageSame = path.join(work, "win-stage-same");
    execFileSync("bash", [
      stageScript,
      "--exe-suffix",
      ".exe",
      "--bin-dir",
      winBinsSame,
      winStageSame,
      "0.20.0",
    ]);
    const exesSame = walkFiles(winStageSame).filter((f) => f.endsWith(".exe"));
    assert.equal(exesSame.length, primaryNames.length - 1);
    const linksSame = parseHardlinks(
      fs.readFileSync(path.join(winStageSame, "bin/hardlinks.tsv"), "utf8"),
    );
    assert.equal(linksSame.get("bin/tofu-manager.exe"), "bin/tofu.exe");

    // 3. Windows rejects duplicate payloads between distinct primary binaries.
    const winBinsDup = path.join(work, "win-bins-dup");
    fs.mkdirSync(winBinsDup);
    for (const [idx, name] of primaryNames.slice(0, -1).entries()) {
      writeFakeBin(winBinsDup, `${name}.exe`, 4096 + idx * 128, name, false);
    }
    fs.copyFileSync(path.join(winBinsDup, "tofu-db.exe"), path.join(winBinsDup, "tofu-node.exe"));
    const dupRun = spawnSync(
      "bash",
      [stageScript, "--exe-suffix", ".exe", "--bin-dir", winBinsDup, path.join(work, "win-dup"), "0.20.0"],
      { encoding: "utf8" },
    );
    assert.notEqual(dupRun.status, 0, "duplicate .exe payload must be rejected");
    assert.match(dupRun.stderr, /duplicate \.exe payload/);

    fs.unlinkSync(path.join(winBinsSame, "tofu-fabric.exe"));
    const missing = spawnSync("bash", [stageScript, "--exe-suffix", ".exe", "--bin-dir",
      winBinsSame, path.join(work, "incomplete"), "0.20.0"], { encoding: "utf8" });
    assert.notEqual(missing.status, 0);
    assert.match(missing.stderr, /missing executable: .*tofu-fabric\.exe/);

    // 4. Linux staging preserves hardlinks in bin/ and target/release/ with no hardlinks.tsv.
    const linBins = path.join(work, "lin-bins");
    fs.mkdirSync(linBins);
    for (const [idx, name] of primaryNames.slice(0, -1).entries()) {
      writeFakeBin(linBins, name, 2048 + idx * 64, name, true);
    }
    const linStage = path.join(work, "lin-stage");
    execFileSync("bash", [stageScript, "--bin-dir", linBins, linStage, "0.20.0"]);
    assert.ok(!fs.existsSync(path.join(linStage, "bin/hardlinks.tsv")));
    assert.equal(sha256File(path.join(linStage, "bin/tofu-fabric")), sha256File(path.join(linBins, "tofu-fabric")));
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

test("build_desktop_bundle.sh builds a Windows installer, deduplicated portable ZIP and Linux tarball", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-bundle-pkg-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const buildScript = path.join(repo, "scripts", "build_desktop_bundle.sh");

    const sizes = {
      "tofu-server": 160 * 1024,
      tofu: 55 * 1024,
      "tofu-db": 24 * 1024,
      "tofu-manager": 20 * 1024,
      "tofu-sql-authority": 16 * 1024,
      "tofu-node": 14 * 1024,
      "tofu-fabric": 4 * 1024,
      "tofu-overleaf-mcp": 10 * 1024,
    };
    const uniqueTotal = Object.values(sizes).reduce((a, b) => a + b, 0);
    const winBins = path.join(work, "win-bins");
    fs.mkdirSync(winBins);
    for (const [name, sz] of Object.entries(sizes)) {
      writeFakeBin(winBins, `${name}.exe`, sz, name, false);
    }

    // Isolated PATH shims for uname/cygpath/powershell to exercise the Windows branch on Linux.
    const shimDir = path.join(work, "shims");
    fs.mkdirSync(shimDir);
    const capturedPs = path.join(work, "captured.ps1");
    fs.writeFileSync(
      path.join(shimDir, "uname"),
      `#!/usr/bin/env bash\nif [[ "\${1:-}" == "-m" ]]; then echo x86_64; else echo MINGW64_NT-10.0; fi\n`,
      { mode: 0o755 },
    );
    fs.writeFileSync(
      path.join(shimDir, "cygpath"),
      `#!/usr/bin/env bash\nshift\nprintf '%s\\n' "$1"\n`,
      { mode: 0o755 },
    );
    fs.writeFileSync(
      path.join(shimDir, "powershell"),
      `#!/usr/bin/env node
const crypto = require("node:crypto");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const idx = process.argv.indexOf("-Command");
const cmd = process.argv[idx + 1];
fs.writeFileSync(${JSON.stringify(capturedPs)}, cmd);
const stage = cmd.match(/\\$stage = '([^']+)'/)[1];
const zip = cmd.match(/\\$zip = '([^']+)'/)[1];
const sha = cmd.match(/\\$sha = '([^']+)'/)[1];
const name = cmd.match(/\\$name = '([^']+)'/)[1];
execFileSync("zip", ["-qr", zip, "."], { cwd: stage });
const digest = crypto.createHash("sha256").update(fs.readFileSync(zip)).digest("hex");
fs.writeFileSync(sha, digest + "  " + name + "\\n");
`,
      { mode: 0o755 },
    );

    const setupOut = path.join(work, "setup output");
    // Exercise the Windows compiler boundary separately from the portable ZIP.
    fs.writeFileSync(path.join(shimDir, "ISCC.exe"), `#!/usr/bin/env node
const fs = require("node:fs");
const path = require("node:path");
const args = process.argv.slice(2);
const opt = prefix => args.find(arg => arg.startsWith(prefix)).slice(prefix.length);
if (!fs.existsSync(args.at(-1))) process.exit(2);
const stage = opt("/DStageDir=");
if (!fs.existsSync(path.join(stage, ".tofu-prebuilt")) || !fs.existsSync(path.join(stage, "bin/tofu-fabric.exe"))) process.exit(3);
if (opt("/DAppVersion=") !== "0.20.0" || opt("/DTargetArch=") !== "x64compatible") process.exit(4);
fs.copyFileSync(path.join(stage, "Tofu.exe"), path.join(opt("/O"), opt("/F") + ".exe"));
`, { mode: 0o755 });
    const setupArgs = [buildScript, "--skip-build", "--bin-dir", winBins, "--out", setupOut];
    const options = { env: { ...process.env, PATH: shimDir + ":" + process.env.PATH } };
    execFileSync("bash", setupArgs, options);
    const setup = path.join(setupOut, "Tofu-0.20.0-windows-x86_64.exe");
    assert.ok(fs.existsSync(setup));
    assert.ok(!fs.existsSync(setup.replace(/\.exe$/, ".zip")));
    const meta = JSON.parse(fs.readFileSync(setup + ".attestation.json", "utf8"));
    assert.equal(meta.filename, path.basename(setup));
    assert.equal(meta.format, "exe");
    assert.equal(meta.runtime_kind, "rust-native");
    assert.equal(meta.sha256, sha256File(setup));
    assert.equal(meta.size, fs.statSync(setup).size);
    assert.equal(fs.readFileSync(setup + ".sha256", "utf8").trim(), meta.sha256 + "  " + meta.filename);
    // A Linux cross build must package the validated PE payload as an EXE, too.
    const cross = path.join(work, "cross shims");
    fs.mkdirSync(cross);
    fs.writeFileSync(path.join(cross, "uname"), '#!/bin/sh\nif [ "$1" = -m ]; then echo x86_64; else echo Linux; fi\n', { mode: 0o755 });
    fs.copyFileSync(path.join(shimDir, "cygpath"), path.join(cross, "winepath"));
    fs.writeFileSync(path.join(cross, "wine"), '#!/bin/sh\nexec "$@"\n', { mode: 0o755 });
    const crossOut = path.join(work, "cross output");
    execFileSync("bash", [...setupArgs.slice(0, -1), crossOut], {
      env: { ...options.env, PATH: cross + ":" + options.env.PATH },
    });
    const crossSetup = path.join(crossOut, meta.filename);
    assert.equal(sha256File(crossSetup), meta.sha256);
    assert.equal(JSON.parse(fs.readFileSync(crossSetup + ".attestation.json", "utf8")).os, "windows");
    // A Linux cross build of ARM64 PE binaries must detect aarch64 from tofu.exe
    // rather than host uname -m and pass /DTargetArch=arm64 to Inno Setup.
    const armWinBins = path.join(work, "arm-win-bins");
    fs.mkdirSync(armWinBins);
    for (const [name, sz] of Object.entries(sizes)) {
      writeFakeBin(armWinBins, `${name}.exe`, Math.min(sz, 4096), `arm-${name}`, false, 0xaa64);
    }
    const armShims = path.join(work, "arm shims");
    fs.mkdirSync(armShims);
    fs.writeFileSync(path.join(armShims, "uname"), '#!/bin/sh\nif [ "$1" = -m ]; then echo x86_64; else echo Linux; fi\n', { mode: 0o755 });
    fs.copyFileSync(path.join(shimDir, "cygpath"), path.join(armShims, "winepath"));
    fs.writeFileSync(path.join(armShims, "wine"), '#!/bin/sh\nexec "$@"\n', { mode: 0o755 });
    fs.writeFileSync(path.join(armShims, "ISCC.exe"), `#!/usr/bin/env node
const fs = require("node:fs");
const path = require("node:path");
const args = process.argv.slice(2);
const opt = prefix => args.find(arg => arg.startsWith(prefix)).slice(prefix.length);
const stage = opt("/DStageDir=");
if (opt("/DTargetArch=") !== "arm64") process.exit(4);
fs.copyFileSync(path.join(stage, "Tofu.exe"), path.join(opt("/O"), opt("/F") + ".exe"));
`, { mode: 0o755 });
    const armOut = path.join(work, "arm-win-out");
    execFileSync("bash", [buildScript, "--skip-build", "--bin-dir", armWinBins, "--out", armOut], {
      env: { ...options.env, PATH: armShims + ":" + options.env.PATH },
    });
    const armSetup = path.join(armOut, "Tofu-0.20.0-windows-aarch64.exe");
    assert.ok(fs.existsSync(armSetup), "ARM64 Windows installer must be named windows-aarch64");
    assert.equal(JSON.parse(fs.readFileSync(armSetup + ".attestation.json", "utf8")).arch, "aarch64");

    fs.writeFileSync(path.join(shimDir, "ISCC.exe"), "#!/usr/bin/env bash\nexit 1\n");
    assert.notEqual(spawnSync("bash", setupArgs, options).status, 0);
    assert.ok(!fs.existsSync(setup + ".attestation.json"));

    const winOut = path.join(work, "win-out");
    execFileSync("bash", [buildScript, "--portable-zip", "--skip-build", "--bin-dir", winBins, "--out", winOut], {
      env: { ...process.env, PATH: `${shimDir}:${process.env.PATH}` },
    });

    const zipPath = path.join(winOut, "Tofu-0.20.0-windows-x86_64.zip");
    assert.ok(fs.existsSync(zipPath));
    assert.ok(fs.existsSync(`${zipPath}.sha256`));
    assert.ok(fs.existsSync(`${zipPath}.attestation.json`));
    const attestation = JSON.parse(fs.readFileSync(`${zipPath}.attestation.json`, "utf8"));
    const { treeSha256 } = JSON.parse(execFileSync(process.execPath, [
      path.join(repo, "scripts/frontend_bundle_digest.mjs"), "--project", repo,
    ], { encoding: "utf8" }));
    assert.equal(attestation.build_fingerprint.split(":").at(-1), treeSha256.slice(0, 12));
    assert.equal(attestation.sha256, sha256File(zipPath));
    assert.equal(attestation.size, fs.statSync(zipPath).size);

    const psText = fs.readFileSync(capturedPs, "utf8");
    for (const token of [
      "System.IO.Compression",
      "CreateEntryFromFile",
      "-Force",
      "'.tofu-prebuilt'",
      "'static/icons/tofu.ico'",
      "'bin/hardlinks.tsv'",
      "SHA256",
      "target/release",
    ]) {
      assert.ok(psText.includes(token), `emitted PowerShell missing ${token}`);
    }
    assert.equal((psText.match(/\{/g) || []).length, (psText.match(/\}/g) || []).length);
    assert.equal((psText.match(/\(/g) || []).length, (psText.match(/\)/g) || []).length);

    // Extract with unzip and inspect exact ZIP payload contents and dedup ratio.
    const unpacked = path.join(work, "unpacked");
    fs.mkdirSync(unpacked);
    execFileSync("unzip", ["-q", zipPath, "-d", unpacked]);
    const zipFiles = walkFiles(unpacked);
    for (const req of [
      "Tofu.exe",
      "VERSION",
      ".tofu-prebuilt",
      "index.html",
      "static/vite/manifest.json",
      "static/icons/tofu.ico",
      "contracts/storage_v2.json",
      "contracts/native_storage_connection_v2.json",
      "README-Windows.txt",
      "Create-Tofu-Shortcut.ps1",
      "bin/hardlinks.tsv",
      "bin/tofu-server.exe",
      "bin/tofu-manager.exe",
      "bin/tofu-db.exe",
      "bin/tofu-sql-authority.exe",
      "bin/tofu-overleaf-mcp.exe",
      "bin/tofu-node.exe",
      "bin/tofu-fabric.exe",
    ]) {
      assert.ok(zipFiles.includes(req), `ZIP missing required entry: ${req}`);
    }
    const zipExes = zipFiles.filter((f) => f.endsWith(".exe"));
    assert.equal(zipExes.length, Object.keys(sizes).length);
    const digests = new Set();
    let actualTotal = 0;
    for (const rel of zipExes) {
      const full = path.join(unpacked, rel);
      actualTotal += fs.statSync(full).size;
      const d = sha256File(full);
      assert.ok(!digests.has(d), `duplicate .exe digest inside ZIP for ${rel}`);
      digests.add(d);
    }
    assert.equal(actualTotal, uniqueTotal);
    const links = parseHardlinks(fs.readFileSync(path.join(unpacked, "bin/hardlinks.tsv"), "utf8"));
    assert.deepEqual(
      [...links.entries()].sort(),
      [
        ["bin/tofu-engine.exe", "bin/tofu-server.exe"],
        ["bin/tofu-mcp-host.exe", "bin/tofu-server.exe"],
        ["bin/tofu-project-cli.exe", "bin/tofu-server.exe"],
        ["bin/tofu.exe", "Tofu.exe"],
      ],
    );

    // Also verify Windows bundle (no standalone tofu-manager.exe) rewrites
    // bin/tofu-manager.exe -> Tofu.exe directly (no 2-hop chain through bin/tofu.exe).
    const winBinsMulticall = path.join(work, "win-bins-multicall");
    fs.mkdirSync(winBinsMulticall);
    for (const [name, sz] of Object.entries(sizes)) {
      if (name === "tofu-manager") continue;
      writeFakeBin(winBinsMulticall, `${name}.exe`, Math.min(sz, 4096), name, false);
    }
    const winOutMulticall = path.join(work, "win-out-multicall");
    execFileSync("bash", [buildScript, "--portable-zip", "--skip-build", "--bin-dir", winBinsMulticall, "--out", winOutMulticall], {
      env: { ...process.env, PATH: `${shimDir}:${process.env.PATH}` },
    });
    const unpackedMulticall = path.join(work, "unpacked-multicall");
    fs.mkdirSync(unpackedMulticall);
    execFileSync("unzip", ["-q", path.join(winOutMulticall, "Tofu-0.20.0-windows-x86_64.zip"), "-d", unpackedMulticall]);
    const exesMulticall = walkFiles(unpackedMulticall).filter((f) => f.endsWith(".exe"));
    assert.equal(exesMulticall.length, Object.keys(sizes).length - 1);
    const linksMulticall = parseHardlinks(fs.readFileSync(path.join(unpackedMulticall, "bin/hardlinks.tsv"), "utf8"));
    assert.equal(linksMulticall.get("bin/tofu.exe"), "Tofu.exe");
    assert.equal(linksMulticall.get("bin/tofu-manager.exe"), "Tofu.exe");

    // A foreign or truncated component must not get a rust-native attestation.
    const wrong = path.join(work, "wrong");
    const foreign = writeFakeBin(winBinsMulticall, "tofu-fabric.exe", 4096, "arm64", false, 0xaa64);
    for (const kind of ["ARM64", "truncated"]) {
      if (kind === "truncated") fs.truncateSync(foreign, 65);
      const run = spawnSync("bash", [buildScript, "--skip-build", "--bin-dir", winBinsMulticall, "--out", wrong], {
        env: { ...process.env, PATH: `${shimDir}:${process.env.PATH}` }, encoding: "utf8",
      });
      assert.notEqual(run.status, 0, kind);
      assert.match(run.stderr, /PE.*tofu-fabric\.exe/);
      assert.ok(!fs.existsSync(path.join(wrong, "Tofu-0.20.0-windows-x86_64.zip.attestation.json")));
    }

    // The same payload is used for updater archives. Both records must cover the binary.
    const release = path.join(work, "release");
    execFileSync("bash", [path.join(repo, "scripts/package_release.sh"), "bundle", "--platform",
      "windows-x86_64", "--version", "0.20.0", "--bin-dir", winBins, "--out", release]);
    const slot = JSON.parse(execFileSync("unzip", ["-p", path.join(release,
      "tofu-0.20.0-windows-x86_64.zip"), "release-slot.json"], { encoding: "utf8" }));
    const {artifact} = JSON.parse(fs.readFileSync(path.join(release, "platform-windows-x86_64.json"), "utf8"));
    assert.deepEqual(slot.binaries["tofu-fabric"], {
      size: sizes["tofu-fabric"], sha256: sha256File(path.join(winBins, "tofu-fabric.exe")),
    });
    assert.deepEqual(slot.binaries["tofu-manager"], {
      size: sizes["tofu-manager"], sha256: sha256File(path.join(winBins, "tofu-manager.exe")),
    });
    assert.deepEqual(artifact.binaries, slot.binaries);
    const releaseZipList = execFileSync("unzip", ["-Z1", path.join(release,
      "tofu-0.20.0-windows-x86_64.zip")], { encoding: "utf8" }).split("\n").filter(Boolean);
    assert.ok(releaseZipList.includes(".tofu-prebuilt"), "release ZIP must include .tofu-prebuilt");

    // Split single-frontend-job release flow (--frontend-only + --skip-frontend-archive).
    const splitFeOut = path.join(work, "split-fe");
    execFileSync("bash", [path.join(repo, "scripts/package_release.sh"), "bundle",
      "--frontend-only", "--version", "0.20.0", "--out", splitFeOut]);
    const feMeta = JSON.parse(fs.readFileSync(path.join(splitFeOut, "component-frontend.json"), "utf8"));
    assert.equal(feMeta.component, "frontend");
    assert.match(feMeta.artifact.sha256, /^[0-9a-f]{64}$/);
    const splitPlatOut = path.join(work, "split-plat");
    execFileSync("bash", [path.join(repo, "scripts/package_release.sh"), "bundle",
      "--platform", "windows-x86_64", "--version", "0.20.0", "--bin-dir", winBins,
      "--skip-frontend-archive", "--frontend-sha256", feMeta.artifact.sha256,
      "--out", splitPlatOut]);
    assert.ok(!fs.existsSync(path.join(splitPlatOut, "component-frontend.json")),
      "--skip-frontend-archive must not emit component-frontend.json");
    assert.deepEqual(
      fs.readdirSync(splitPlatOut).filter((f) => f.startsWith("tofu-frontend-")),
      [],
      "--skip-frontend-archive must not emit tofu-frontend-* archives",
    );
    const splitSlot = JSON.parse(execFileSync("unzip", ["-p", path.join(splitPlatOut,
      "tofu-0.20.0-windows-x86_64.zip"), "release-slot.json"], { encoding: "utf8" }));
    assert.equal(splitSlot.frontend_sha256, feMeta.artifact.sha256);
    const mergedDir = path.join(work, "split-merged");
    fs.mkdirSync(mergedDir);
    for (const dir of [splitFeOut, splitPlatOut]) {
      for (const file of fs.readdirSync(dir)) {
        fs.copyFileSync(path.join(dir, file), path.join(mergedDir, file));
      }
    }
    const manifestPath = path.join(mergedDir, "release-manifest.json");
    execFileSync("bash", [path.join(repo, "scripts/package_release.sh"), "manifest",
      "--version", "0.20.0", "--tag", "v0.20.0", "--in-dir", mergedDir, "--out", manifestPath]);
    const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
    assert.equal(manifest.components.frontend.sha256, feMeta.artifact.sha256);
    assert.equal(manifest.platforms["windows-x86_64"].binaries["tofu-manager"].size, sizes["tofu-manager"]);

    // Linux desktop tarball still preserves hardlinks and includes .tofu-prebuilt + tofu.ico.
    const linBins = path.join(work, "lin-bins");
    fs.mkdirSync(linBins);
    const arch = os.arch() === "arm64" ? "x86_64" : "aarch64";
    for (const [name, sz] of Object.entries(sizes)) {
      if (name === "tofu-manager") continue;
      const file = writeFakeBin(linBins, name, Math.min(sz, 4096), name, true);
      const elf = fs.readFileSync(file);
      elf.write("\x7fELF\x02\x01");
      elf.writeUInt16LE(3, 16);
      elf.writeUInt16LE(arch === "aarch64" ? 183 : 62, 18);
      fs.writeFileSync(file, elf);
    }
    const linOut = path.join(work, "lin-out");
    // Exercise a full-size directory listing, including entries after the
    // early VERSION match, so validation cannot depend on pipe buffering.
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
    assert.ok(hardlinkLines.length >= 10, `expected >=10 POSIX hardlinks in tarball, got ${hardlinkLines.length}`);
    assert.ok(hardlinkLines.some((l) => /tofu-(server|engine|mcp-host|project-cli)/.test(l)));
    assert.match(listing, /\.tofu-prebuilt/);
    assert.match(listing, /bin\/tofu-fabric/);
    assert.match(listing, /static\/icons\/tofu\.ico/);
    const fabric = path.join(linOut, "desktop/Tofu/bin/tofu-fabric");
    const foreignElf = fs.readFileSync(fabric);
    foreignElf.writeUInt16LE(arch === "aarch64" ? 62 : 183, 18);
    fs.writeFileSync(fabric, foreignElf);
    const mixed = spawnSync("node", [path.join(repo, "scripts/linux_desktop_arch.mjs"), path.dirname(path.dirname(fabric))]);
    assert.notEqual(mixed.status, 0);
    assert.match(mixed.stderr.toString(), /tofu-fabric/);
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});

function writeReleaseFixture(dir, name, windows, arm) {
  if (windows) return writeFakeBin(dir, name + ".exe", 4096, name, false, arm ? 0xaa64 : 0x8664);
  // A thin, little-endian mach_header_64. These fixtures are never executed.
  const header = Buffer.alloc(32);
  header.writeUInt32LE(0xfeedfacf);
  header.writeUInt32LE(arm ? 0x0100000c : 0x01000007, 4);
  header.writeUInt32LE(arm ? 0 : 3, 8);
  header.writeUInt32LE(2, 12); // MH_EXECUTE
  fs.writeFileSync(path.join(dir, name), Buffer.concat([header, Buffer.from(name)]), { mode: 0o755 });
}

for (const platform of ["windows-x86_64", "windows-arm64", "darwin-x86_64", "darwin-arm64"]) {
  test(`updater ${platform} checks architecture before emitting any release files`, () => {
    const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-updater-arch-"));
    try {
      const repo = path.join(work, "repo");
      const bins = path.join(work, "bins");
      makeSyntheticCheckout(repo);
      fs.mkdirSync(bins);
      const windows = platform.startsWith("windows-");
      const arm = platform.endsWith("-arm64");
      const primary = ["tofu", "tofu-server", "tofu-db", "tofu-sql-authority", "tofu-overleaf-mcp",
        "tofu-node", "tofu-fabric", "tofu-manager"];
      for (const variant of ["matching", "mislabeled", "mixed"]) {
        const out = path.join(work, variant);
        for (const name of primary) {
          const wrong = variant === "mislabeled" || (variant === "mixed" && name === "tofu-manager");
          writeReleaseFixture(bins, name, windows, wrong ? !arm : arm);
        }
        const run = spawnSync("bash", [path.join(repo, "scripts/package_release.sh"), "bundle",
          "--platform", platform, "--version", "0.20.0", "--bin-dir", bins, "--out", out], { encoding: "utf8" });
        if (variant === "matching") {
          assert.equal(run.status, 0, run.stderr);
          const record = JSON.parse(fs.readFileSync(path.join(out, `platform-${platform}.json`), "utf8"));
          assert.equal(record.platform, platform);
          assert.equal(record.artifact.sha256, sha256File(path.join(out, record.artifact.file)));
          if (platform === "darwin-arm64") {
            // A deduplicated stage also carries a text alias table in bin/.
            const stage = path.join(work, "deduplicated");
            execFileSync("bash", [path.join(repo, "scripts/stage_native_bundle.sh"), "--platform",
              platform, "--bin-dir", bins, "--no-hardlink-dups", stage, "0.20.0"]);
            assert.ok(fs.existsSync(path.join(stage, "bin/hardlinks.tsv")));
          }
        } else {
          assert.notEqual(run.status, 0, variant);
          assert.ok(run.stderr.includes(platform), run.stderr);
          if (variant === "mixed") assert.match(run.stderr, /bin\/tofu-manager/);
          assert.deepEqual(fs.readdirSync(out).filter(f => !f.startsWith("stage-")), []);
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
    for (const name of ["tofu", "tofu-server", "tofu-db", "tofu-sql-authority", "tofu-overleaf-mcp", "tofu-node", "tofu-fabric"]) {
      writeReleaseFixture(bins, name, false, false);
    }
    // Shell-only stand-ins for Apple's tools. Never use a real signing identity.
    const shim = (name, body) => fs.writeFileSync(path.join(shims, name),
      "#!/usr/bin/env bash\nset -eu\n" + body + "\n", { mode: 0o755 });
    shim("uname", 'if [[ "$1" == -m ]]; then echo arm64; else echo Darwin; fi');
    shim("lipo", `[[ "$1" == -archs ]] && node -e '
      const fs = require("node:fs");
      const h = fs.readFileSync(process.argv[1]);
      if (h.length < 16 || h.readUInt32LE(0) !== 0xfeedfacf) process.exit(1);
      const cpu = h.readUInt32LE(4);
      if (cpu === 0x0100000c) console.log("arm64");
      else if (cpu === 0x01000007) console.log("x86_64");
      else process.exit(1);
    ' "$2"`);
    shim("codesign", '[[ "$1" == --verify || "$*" == *"--sign - "* ]]');
    shim("plutil", `case "$2" in
      CFBundleIdentifier) echo com.tofu.desktop ;;
      CFBundleShortVersionString) echo 0.20.0 ;;
      CFBundleExecutable) echo Tofu ;;
      *) exit 1 ;;
    esac`);
    shim("hdiutil", `case "$1" in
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
    esac`);
    const out = path.join(work, "dist");
    const build = (corrupt) => spawnSync("bash", [path.join(repo, "scripts/build_desktop_bundle.sh"),
      "--skip-build", "--bin-dir", bins, "--out", out], {
      env: { PATH: `${shims}:${process.env.PATH}`, TMPDIR: work, CORRUPT_MOUNT: corrupt }, encoding: "utf8",
    });
    const result = build("");
    assert.equal(result.status, 0, result.stderr);
    const dmg = path.join(out, "Tofu-0.20.0-macos-x86_64.dmg");
    const att = JSON.parse(fs.readFileSync(dmg + ".attestation.json", "utf8"));
    assert.equal(att.arch, "x86_64");
    assert.equal(att.filename, path.basename(dmg));
    assert.equal(att.sha256, sha256File(dmg));
    const resourcesDir = path.join(out, "desktop", "Tofu.app", "Contents", "Resources");
    assert.ok(!fs.existsSync(path.join(resourcesDir, "tofu.desktop")),
      "macOS Tofu.app must not bundle Linux tofu.desktop");
    assert.ok(!fs.existsSync(path.join(resourcesDir, "install.sh")),
      "macOS Tofu.app must not bundle Linux install.sh");
    assert.ok(fs.existsSync(path.join(work, "detached")));
    fs.unlinkSync(path.join(work, "detached"));
    const failed = build("yes");
    assert.notEqual(failed.status, 0);
    assert.match(failed.stderr, /wrong architecture .*tofu-fabric/);
    assert.ok(fs.existsSync(path.join(work, "detached")));
    assert.ok(!fs.existsSync(dmg + ".attestation.json"));
    assert.ok(!fs.existsSync(dmg + ".sha256"));
    // Staging itself must reject a mismatched Mach-O binary before building Tofu.app/DMG.
    writeReleaseFixture(bins, "tofu-fabric", false, true);
    const badStage = build("");
    assert.notEqual(badStage.status, 0);
    assert.match(badStage.stderr, /invalid Mach-O executable for darwin-x86_64: bin\/tofu-fabric/);
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});
