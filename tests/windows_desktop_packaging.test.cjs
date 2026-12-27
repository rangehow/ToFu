"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const {
  REPO_ROOT,
  PNG_SIG,
  sha256File,
  walkFiles,
  parseHardlinks,
  makeSyntheticCheckout,
  writeFakeBin,
  writeReleaseFixture,
  writeNodeShim,
  createZipFromDir,
  extractZip,
  readZipEntry,
  listZipEntries,
} = require("./desktop_packaging_helpers.cjs");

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
  assert.match(iss, /^CloseApplications=yes$/m);
  assert.match(iss, /^RestartApplications=no$/m);
  assert.doesNotMatch(iss, /^CloseApplicationsForce=/m, "CloseApplicationsForce is not a valid Inno Setup [Setup] directive");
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

test("Windows PowerShell helper scripts are PS 5.1 compatible pure ASCII and smoke_test.mjs passes syntax check", () => {
  for (const rel of ["desktop/windows/Create-Tofu-Shortcut.ps1", "desktop/windows/dev_build.ps1"]) {
    const ps1 = fs.readFileSync(path.join(REPO_ROOT, rel), "utf8");
    for (let i = 0; i < ps1.length; i++) {
      assert.ok(ps1.charCodeAt(i) < 128, `non-ASCII char at index ${i} in ${rel}`);
    }
    assert.match(ps1, /^#Requires -Version 5\.1/m, `${rel} must require PS 5.1`);
    assert.match(ps1, /\$LASTEXITCODE -ne 0/, `${rel} must check $LASTEXITCODE`);
    assert.equal((ps1.match(/\{/g) || []).length, (ps1.match(/\}/g) || []).length, `${rel} braces`);
    assert.equal((ps1.match(/\(/g) || []).length, (ps1.match(/\)/g) || []).length, `${rel} parens`);
  }
  const shortcut = fs.readFileSync(
    path.join(REPO_ROOT, "desktop", "windows", "Create-Tofu-Shortcut.ps1"),
    "utf8",
  );
  assert.match(shortcut, /static\\icons\\tofu\.ico/);
  assert.match(shortcut, /bin\\hardlinks\.tsv/);
  assert.match(shortcut, /New-Item -ItemType HardLink/);
  assert.match(
    shortcut,
    /autostart --enable --app-path "\$LauncherExe" --arg "--no-browser" --cwd "\$BundleRoot"/,
  );

  const syntax = spawnSync(
    process.execPath,
    ["--check", path.join(REPO_ROOT, "desktop", "windows", "smoke_test.mjs")],
    { encoding: "utf8" },
  );
  assert.equal(syntax.status, 0, syntax.stderr);
  const pkgSyntax = spawnSync(
    "bash",
    ["-n", path.join(REPO_ROOT, "desktop", "windows", "package.sh")],
    { encoding: "utf8" },
  );
  assert.equal(pkgSyntax.status, 0, pkgSyntax.stderr);
});

test("make build-native keeps the executable suffix on Windows multicall aliases", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-windows-make-"));
  try {
    const dir = path.join(work, "release");
    fs.mkdirSync(dir);
    for (const name of ["tofu", "tofu-server"]) writeFakeBin(dir, name + ".exe", 4096, name, false);
    const hasMake = spawnSync("make", ["--version"], { encoding: "utf8" }).status === 0;
    const makefileText = fs.readFileSync(path.join(REPO_ROOT, "Makefile"), "utf8");
    const recipeMatch = makefileText.match(/^build-native:.*\r?\n((?:\t.*\r?\n)+)/m);
    assert.ok(recipeMatch, "build-native recipe found in Makefile");
    const recipeText = recipeMatch[1]
      .split(/\r?\n/)
      .map((line) => line.replace(/^\t/, ""))
      .join("\n");
    // Extract only the multicall shell block (skipping the $(CARGO) build command)
    // and expand Make's line continuations and `$$` escaping for `bash -c`.
    const startIdx = recipeText.indexOf("set -eu;");
    assert.ok(startIdx >= 0, "multicall shell block found in build-native recipe");
    const shellRecipe = recipeText
      .slice(startIdx)
      .replace(/\\\r?\n/g, " ")
      .replace(/\$\$/g, "$");
    for (const pass of [1, 2]) {
      const run = hasMake
        ? spawnSync("make", ["build-native", "CARGO=true", "CARGO_TARGET_DIR=" + work], {
            cwd: REPO_ROOT,
            encoding: "utf8",
          })
        : spawnSync("bash", ["-c", shellRecipe], {
            cwd: REPO_ROOT,
            env: { ...process.env, CARGO: "true", CARGO_TARGET_DIR: work },
            encoding: "utf8",
          });
      assert.equal(run.status, 0, `pass ${pass}: ${run.stderr}`);
      for (const alias of ["tofu-manager", "tofu-engine", "tofu-mcp-host", "tofu-project-cli"]) {
        const target = alias === "tofu-manager" ? "tofu" : "tofu-server";
        assert.equal(
          fs.statSync(path.join(dir, alias + ".exe")).ino,
          fs.statSync(path.join(dir, target + ".exe")).ino,
        );
      }
    }
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test("stage_native_bundle.sh deduplicates Windows .exe aliases cleanly", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-stage-win-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const stageScript = path.join(repo, "scripts", "stage_native_bundle.sh");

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
    execFileSync("bash", [
      stageScript,
      "--exe-suffix",
      ".exe",
      "--bin-dir",
      winBinsStandalone,
      winStageStandalone,
      "0.20.0",
    ]);

    const filesStandalone = walkFiles(winStageStandalone);
    const exesStandalone = filesStandalone.filter((f) => f.endsWith(".exe"));
    assert.deepEqual(exesStandalone, primaryNames.map((name) => `bin/${name}.exe`).sort());
    assert.ok(
      !fs.existsSync(path.join(winStageStandalone, "target")),
      "target/release must be omitted on Windows",
    );
    assert.ok(filesStandalone.includes(".tofu-prebuilt"));
    assert.ok(filesStandalone.includes("static/icons/tofu.ico"));
    assert.ok(filesStandalone.includes("README-Windows.txt"));
    assert.ok(filesStandalone.includes("Create-Tofu-Shortcut.ps1"));
    assert.ok(filesStandalone.includes("static/application-shell/fragments/world_workspace.html"));
    assert.ok(!fs.existsSync(path.join(winStageStandalone, "frontend")));
    assert.equal(
      sha256File(path.join(winStageStandalone, "static/icons/tofu.ico")),
      sha256File(path.join(REPO_ROOT, "static/icons/tofu.ico")),
    );
    const linksStandalone = parseHardlinks(
      fs.readFileSync(path.join(winStageStandalone, "bin/hardlinks.tsv"), "utf8"),
    );
    assert.deepEqual(
      [...linksStandalone.entries()].sort(),
      [
        ["bin/tofu-engine.exe", "bin/tofu-server.exe"],
        ["bin/tofu-mcp-host.exe", "bin/tofu-server.exe"],
        ["bin/tofu-project-cli.exe", "bin/tofu-server.exe"],
      ],
    );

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
    const missing = spawnSync(
      "bash",
      [stageScript, "--exe-suffix", ".exe", "--bin-dir", winBinsSame, path.join(work, "incomplete"), "0.20.0"],
      { encoding: "utf8" },
    );
    assert.notEqual(missing.status, 0);
    assert.match(missing.stderr, /missing executable: .*tofu-fabric\.exe/);
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});

test("build_desktop_bundle.sh + desktop/windows/package.sh build Windows installer, portable ZIP, and release archives", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-win-bundle-"));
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

    const shimDir = path.join(work, "shims");
    fs.mkdirSync(shimDir);
    const capturedPs = path.join(work, "captured.ps1");
    fs.writeFileSync(
      path.join(shimDir, "uname"),
      `#!/usr/bin/env bash\nif [[ "\${1:-}" == "-m" ]]; then echo x86_64; else echo MINGW64_NT-10.0; fi\n`,
      { mode: 0o755 },
    );
    if (process.platform !== "win32") {
      fs.writeFileSync(
        path.join(shimDir, "cygpath"),
        `#!/usr/bin/env bash\nshift\nprintf '%s\\n' "$1"\n`,
        { mode: 0o755 },
      );
    }
    const helpersModule = JSON.stringify(path.join(REPO_ROOT, "tests", "desktop_packaging_helpers.cjs"));
    writeNodeShim(
      path.join(shimDir, "powershell"),
      `const crypto = require("node:crypto");
const fs = require("node:fs");
const { createZipFromDir } = require(${helpersModule});
const idx = process.argv.indexOf("-Command");
const cmd = process.argv[idx + 1];
fs.writeFileSync(${JSON.stringify(capturedPs)}, cmd);
const stage = cmd.match(/\\$stage = '([^']+)'/)[1];
const zip = cmd.match(/\\$zip = '([^']+)'/)[1];
const sha = cmd.match(/\\$sha = '([^']+)'/)[1];
const name = cmd.match(/\\$name = '([^']+)'/)[1];
createZipFromDir(stage, zip);
const digest = crypto.createHash("sha256").update(fs.readFileSync(zip)).digest("hex");
fs.writeFileSync(sha, digest + "  " + name + "\\n");
`,
    );

    const setupOut = path.join(work, "setup output");
    writeNodeShim(
      path.join(shimDir, "ISCC.exe"),
      `const fs = require("node:fs");
const path = require("node:path");
const args = process.argv.slice(2);
const opt = prefix => args.find(arg => arg.startsWith(prefix)).slice(prefix.length);
if (!fs.existsSync(args.at(-1))) process.exit(2);
const stage = opt("/DStageDir=");
if (!fs.existsSync(path.join(stage, ".tofu-prebuilt")) || !fs.existsSync(path.join(stage, "bin/tofu-fabric.exe"))) process.exit(3);
if (opt("/DAppVersion=") !== "0.20.0" || opt("/DTargetArch=") !== "x64compatible") process.exit(4);
fs.copyFileSync(path.join(stage, "Tofu.exe"), path.join(opt("/O"), opt("/F") + ".exe"));
`,
    );
    const setupArgs = [buildScript, "--skip-build", "--bin-dir", winBins, "--out", setupOut];
    const options = { env: { ...process.env, PATH: shimDir + path.delimiter + process.env.PATH } };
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

    const cross = path.join(work, "cross shims");
    fs.mkdirSync(cross);
    fs.writeFileSync(
      path.join(cross, "uname"),
      '#!/bin/sh\nif [ "$1" = -m ]; then echo x86_64; else echo Linux; fi\n',
      { mode: 0o755 },
    );
    fs.writeFileSync(
      path.join(cross, "winepath"),
      process.platform === "win32"
        ? '#!/usr/bin/env bash\nexec cygpath -w "$@"\n'
        : `#!/usr/bin/env bash\nshift\nprintf '%s\\n' "$1"\n`,
      { mode: 0o755 },
    );
    fs.writeFileSync(path.join(cross, "wine"), '#!/bin/sh\nexec "$@"\n', { mode: 0o755 });
    const crossOut = path.join(work, "cross output");
    execFileSync("bash", [...setupArgs.slice(0, -1), crossOut], {
      env: { ...options.env, PATH: cross + path.delimiter + options.env.PATH },
    });
    const crossSetup = path.join(crossOut, meta.filename);
    assert.equal(sha256File(crossSetup), meta.sha256);
    assert.equal(JSON.parse(fs.readFileSync(crossSetup + ".attestation.json", "utf8")).os, "windows");

    const armWinBins = path.join(work, "arm-win-bins");
    fs.mkdirSync(armWinBins);
    for (const [name, sz] of Object.entries(sizes)) {
      writeFakeBin(armWinBins, `${name}.exe`, Math.min(sz, 4096), `arm-${name}`, false, 0xaa64);
    }
    const armShims = path.join(work, "arm shims");
    fs.mkdirSync(armShims);
    fs.writeFileSync(
      path.join(armShims, "uname"),
      '#!/bin/sh\nif [ "$1" = -m ]; then echo x86_64; else echo Linux; fi\n',
      { mode: 0o755 },
    );
    fs.writeFileSync(
      path.join(armShims, "winepath"),
      process.platform === "win32"
        ? '#!/usr/bin/env bash\nexec cygpath -w "$@"\n'
        : `#!/usr/bin/env bash\nshift\nprintf '%s\\n' "$1"\n`,
      { mode: 0o755 },
    );
    fs.writeFileSync(path.join(armShims, "wine"), '#!/bin/sh\nexec "$@"\n', { mode: 0o755 });
    writeNodeShim(
      path.join(armShims, "ISCC.exe"),
      `const fs = require("node:fs");
const path = require("node:path");
const args = process.argv.slice(2);
const opt = prefix => args.find(arg => arg.startsWith(prefix)).slice(prefix.length);
const stage = opt("/DStageDir=");
if (opt("/DTargetArch=") !== "arm64") process.exit(4);
fs.copyFileSync(path.join(stage, "Tofu.exe"), path.join(opt("/O"), opt("/F") + ".exe"));
`,
    );
    const armOut = path.join(work, "arm-win-out");
    execFileSync("bash", [buildScript, "--skip-build", "--bin-dir", armWinBins, "--out", armOut], {
      env: { ...options.env, PATH: armShims + path.delimiter + options.env.PATH },
    });
    const armSetup = path.join(armOut, "Tofu-0.20.0-windows-aarch64.exe");
    assert.ok(fs.existsSync(armSetup), "ARM64 Windows installer must be named windows-aarch64");
    assert.equal(JSON.parse(fs.readFileSync(armSetup + ".attestation.json", "utf8")).arch, "aarch64");

    fs.writeFileSync(path.join(shimDir, "ISCC.exe"), "#!/usr/bin/env bash\nexit 1\n");
    assert.notEqual(spawnSync("bash", setupArgs, options).status, 0);
    assert.ok(!fs.existsSync(setup + ".attestation.json"));

    const winOut = path.join(work, "win-out");
    execFileSync(
      "bash",
      [buildScript, "--portable-zip", "--skip-build", "--bin-dir", winBins, "--out", winOut],
      { env: { ...process.env, PATH: `${shimDir}${path.delimiter}${process.env.PATH}` } },
    );

    const zipPath = path.join(winOut, "Tofu-0.20.0-windows-x86_64.zip");
    assert.ok(fs.existsSync(zipPath));
    assert.ok(fs.existsSync(`${zipPath}.sha256`));
    assert.ok(fs.existsSync(`${zipPath}.attestation.json`));
    const attestation = JSON.parse(fs.readFileSync(`${zipPath}.attestation.json`, "utf8"));
    const { treeSha256 } = JSON.parse(
      execFileSync(
        process.execPath,
        [path.join(repo, "scripts/frontend_bundle_digest.mjs"), "--project", repo],
        { encoding: "utf8" },
      ),
    );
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

    const unpacked = path.join(work, "unpacked");
    fs.mkdirSync(unpacked);
    extractZip(zipPath, unpacked);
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

    const winBinsMulticall = path.join(work, "win-bins-multicall");
    fs.mkdirSync(winBinsMulticall);
    for (const [name, sz] of Object.entries(sizes)) {
      if (name === "tofu-manager") continue;
      writeFakeBin(winBinsMulticall, `${name}.exe`, Math.min(sz, 4096), name, false);
    }
    const winOutMulticall = path.join(work, "win-out-multicall");
    execFileSync(
      "bash",
      [
        buildScript,
        "--portable-zip",
        "--skip-build",
        "--bin-dir",
        winBinsMulticall,
        "--out",
        winOutMulticall,
      ],
      { env: { ...process.env, PATH: `${shimDir}${path.delimiter}${process.env.PATH}` } },
    );
    const unpackedMulticall = path.join(work, "unpacked-multicall");
    fs.mkdirSync(unpackedMulticall);
    extractZip(
      path.join(winOutMulticall, "Tofu-0.20.0-windows-x86_64.zip"),
      unpackedMulticall,
    );
    const exesMulticall = walkFiles(unpackedMulticall).filter((f) => f.endsWith(".exe"));
    assert.equal(exesMulticall.length, Object.keys(sizes).length - 1);
    const linksMulticall = parseHardlinks(
      fs.readFileSync(path.join(unpackedMulticall, "bin/hardlinks.tsv"), "utf8"),
    );
    assert.equal(linksMulticall.get("bin/tofu.exe"), "Tofu.exe");
    assert.equal(linksMulticall.get("bin/tofu-manager.exe"), "Tofu.exe");

    const wrong = path.join(work, "wrong");
    const foreign = writeFakeBin(winBinsMulticall, "tofu-fabric.exe", 4096, "arm64", false, 0xaa64);
    for (const kind of ["ARM64", "truncated"]) {
      if (kind === "truncated") fs.truncateSync(foreign, 65);
      const run = spawnSync(
        "bash",
        [buildScript, "--skip-build", "--bin-dir", winBinsMulticall, "--out", wrong],
        { env: { ...process.env, PATH: `${shimDir}${path.delimiter}${process.env.PATH}` }, encoding: "utf8" },
      );
      assert.notEqual(run.status, 0, kind);
      assert.match(run.stderr, /PE.*tofu-fabric\.exe/);
      assert.ok(!fs.existsSync(path.join(wrong, "Tofu-0.20.0-windows-x86_64.zip.attestation.json")));
    }

    const release = path.join(work, "release");
    execFileSync("bash", [
      path.join(repo, "scripts/package_release.sh"),
      "bundle",
      "--platform",
      "windows-x86_64",
      "--version",
      "0.20.0",
      "--bin-dir",
      winBins,
      "--out",
      release,
    ]);
    const slot = JSON.parse(
      readZipEntry(path.join(release, "tofu-0.20.0-windows-x86_64.zip"), "release-slot.json").toString("utf8"),
    );
    const { artifact } = JSON.parse(
      fs.readFileSync(path.join(release, "platform-windows-x86_64.json"), "utf8"),
    );
    assert.deepEqual(slot.binaries["tofu-fabric"], {
      size: sizes["tofu-fabric"],
      sha256: sha256File(path.join(winBins, "tofu-fabric.exe")),
    });
    assert.deepEqual(slot.binaries["tofu-manager"], {
      size: sizes["tofu-manager"],
      sha256: sha256File(path.join(winBins, "tofu-manager.exe")),
    });
    assert.deepEqual(artifact.binaries, slot.binaries);
    const releaseZipList = [...listZipEntries(path.join(release, "tofu-0.20.0-windows-x86_64.zip")).keys()];
    assert.ok(releaseZipList.includes(".tofu-prebuilt"), "release ZIP must include .tofu-prebuilt");

    const splitFeOut = path.join(work, "split-fe");
    execFileSync("bash", [
      path.join(repo, "scripts/package_release.sh"),
      "bundle",
      "--frontend-only",
      "--version",
      "0.20.0",
      "--out",
      splitFeOut,
    ]);
    const feMeta = JSON.parse(
      fs.readFileSync(path.join(splitFeOut, "component-frontend.json"), "utf8"),
    );
    assert.equal(feMeta.component, "frontend");
    assert.match(feMeta.artifact.sha256, /^[0-9a-f]{64}$/);
    const splitPlatOut = path.join(work, "split-plat");
    execFileSync("bash", [
      path.join(repo, "scripts/package_release.sh"),
      "bundle",
      "--platform",
      "windows-x86_64",
      "--version",
      "0.20.0",
      "--bin-dir",
      winBins,
      "--skip-frontend-archive",
      "--frontend-sha256",
      feMeta.artifact.sha256,
      "--out",
      splitPlatOut,
    ]);
    assert.ok(!fs.existsSync(path.join(splitPlatOut, "component-frontend.json")));
    assert.deepEqual(
      fs.readdirSync(splitPlatOut).filter((f) => f.startsWith("tofu-frontend-")),
      [],
    );
    const splitSlot = JSON.parse(
      readZipEntry(path.join(splitPlatOut, "tofu-0.20.0-windows-x86_64.zip"), "release-slot.json").toString("utf8"),
    );
    assert.equal(splitSlot.frontend_sha256, feMeta.artifact.sha256);
    const mergedDir = path.join(work, "split-merged");
    fs.mkdirSync(mergedDir);
    for (const dir of [splitFeOut, splitPlatOut]) {
      for (const file of fs.readdirSync(dir)) {
        fs.copyFileSync(path.join(dir, file), path.join(mergedDir, file));
      }
    }
    const manifestPath = path.join(mergedDir, "release-manifest.json");
    execFileSync("bash", [
      path.join(repo, "scripts/package_release.sh"),
      "manifest",
      "--version",
      "0.20.0",
      "--tag",
      "v0.20.0",
      "--in-dir",
      mergedDir,
      "--out",
      manifestPath,
    ]);
    const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
    assert.equal(manifest.components.frontend.sha256, feMeta.artifact.sha256);
    assert.equal(
      manifest.platforms["windows-x86_64"].binaries["tofu-manager"].size,
      sizes["tofu-manager"],
    );
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});

for (const platform of ["windows-x86_64", "windows-arm64"]) {
  test(`updater ${platform} checks PE architecture before emitting any release files`, () => {
    const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-updater-win-arch-"));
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
          writeReleaseFixture(bins, name, true, wrong ? !arm : arm);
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
