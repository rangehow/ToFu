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
    "scripts/frontend_bundle_digest.mjs",
    "static/icons/tofu.ico",
    "desktop/tofu.desktop",
    "desktop/install-linux.sh",
    "desktop/windows/README-Windows.txt",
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

function writeFakeBin(dir, name, sizeBytes, seed, executable) {
  const buf = Buffer.alloc(sizeBytes);
  const tag = Buffer.from(`TOFU-BIN:${seed}:`);
  for (let i = 0; i < sizeBytes; i++) {
    buf[i] = tag[i % tag.length] ^ ((i * 31) & 0xff);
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
  assert.match(ps1, /\$LASTEXITCODE -ne 0/);
  assert.equal((ps1.match(/\{/g) || []).length, (ps1.match(/\}/g) || []).length);
  assert.equal((ps1.match(/\(/g) || []).length, (ps1.match(/\)/g) || []).length);
});

test("stage_native_bundle.sh deduplicates Windows .exe aliases and preserves Linux hardlinks", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-stage-pkg-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const stageScript = path.join(repo, "scripts", "stage_native_bundle.sh");

    // 1. Windows with 7 distinct binaries (including standalone tofu-manager.exe).
    const winBins7 = path.join(work, "win-bins-7");
    fs.mkdirSync(winBins7);
    const primaryNames = [
      "tofu",
      "tofu-server",
      "tofu-db",
      "tofu-sql-authority",
      "tofu-overleaf-mcp",
      "tofu-node",
      "tofu-manager",
    ];
    for (const [idx, name] of primaryNames.entries()) {
      writeFakeBin(winBins7, `${name}.exe`, 4096 + idx * 128, name, false);
    }
    const winStage7 = path.join(work, "win-stage-7");
    execFileSync("bash", [stageScript, "--exe-suffix", ".exe", "--bin-dir", winBins7, winStage7, "0.20.0"]);

    const files7 = walkFiles(winStage7);
    const exes7 = files7.filter((f) => f.endsWith(".exe"));
    assert.equal(exes7.length, 7, `expected 7 unique .exe files, got: ${exes7.join(", ")}`);
    assert.ok(!fs.existsSync(path.join(winStage7, "target")), "target/release must be omitted on Windows");
    assert.ok(files7.includes(".tofu-prebuilt"));
    assert.ok(files7.includes("static/icons/tofu.ico"));
    assert.ok(files7.includes("README-Windows.txt"));
    assert.ok(files7.includes("Create-Tofu-Shortcut.ps1"));
    assert.equal(
      sha256File(path.join(winStage7, "static/icons/tofu.ico")),
      sha256File(path.join(REPO_ROOT, "static/icons/tofu.ico")),
    );
    const links7 = parseHardlinks(fs.readFileSync(path.join(winStage7, "bin/hardlinks.tsv"), "utf8"));
    assert.deepEqual(
      [...links7.entries()].sort(),
      [
        ["bin/tofu-engine.exe", "bin/tofu-server.exe"],
        ["bin/tofu-mcp-host.exe", "bin/tofu-server.exe"],
        ["bin/tofu-project-cli.exe", "bin/tofu-server.exe"],
      ],
    );

    // 2. Windows where tofu-manager.exe is byte-identical to tofu.exe -> deduplicated to 6 files.
    const winBinsSame = path.join(work, "win-bins-same");
    fs.mkdirSync(winBinsSame);
    for (const [idx, name] of primaryNames.slice(0, 6).entries()) {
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
    assert.equal(exesSame.length, 6);
    const linksSame = parseHardlinks(
      fs.readFileSync(path.join(winStageSame, "bin/hardlinks.tsv"), "utf8"),
    );
    assert.equal(linksSame.get("bin/tofu-manager.exe"), "bin/tofu.exe");

    // 3. Windows rejects duplicate payloads between distinct primary binaries.
    const winBinsDup = path.join(work, "win-bins-dup");
    fs.mkdirSync(winBinsDup);
    for (const [idx, name] of primaryNames.slice(0, 6).entries()) {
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

    // 4. Linux staging preserves hardlinks in bin/ and target/release/ with no hardlinks.tsv.
    const linBins = path.join(work, "lin-bins");
    fs.mkdirSync(linBins);
    for (const [idx, name] of primaryNames.slice(0, 6).entries()) {
      writeFakeBin(linBins, name, 2048 + idx * 64, name, true);
    }
    const linStage = path.join(work, "lin-stage");
    execFileSync("bash", [stageScript, "--bin-dir", linBins, linStage, "0.20.0"]);
    assert.ok(!fs.existsSync(path.join(linStage, "bin/hardlinks.tsv")));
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

test("build_desktop_bundle.sh emits zero-duplicate Windows ZIP (~5.4x smaller) and valid Linux tarball", () => {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-bundle-pkg-"));
  try {
    const repo = path.join(work, "repo");
    makeSyntheticCheckout(repo);
    const buildScript = path.join(repo, "scripts", "build_desktop_bundle.sh");

    // Proportional sizes (1 KB == 1 MB of the real 299 MB unique / 1,613 MB duplicated release):
    // 160*8 + 55*3 + (24+20+16+14+10)*2 = 1,613 KB vs 299 KB unique (5.39x).
    const sizes = {
      "tofu-server": 160 * 1024,
      tofu: 55 * 1024,
      "tofu-db": 24 * 1024,
      "tofu-manager": 20 * 1024,
      "tofu-sql-authority": 16 * 1024,
      "tofu-node": 14 * 1024,
      "tofu-overleaf-mcp": 10 * 1024,
    };
    const uniqueTotal = Object.values(sizes).reduce((a, b) => a + b, 0);
    // Naive layout: 8x tofu-server, 3x tofu, 2x each of the 5 others = 21 copies.
    const naiveTotal =
      sizes["tofu-server"] * 8 +
      sizes.tofu * 3 +
      (sizes["tofu-db"] +
        sizes["tofu-manager"] +
        sizes["tofu-sql-authority"] +
        sizes["tofu-node"] +
        sizes["tofu-overleaf-mcp"]) *
        2;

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

    const winOut = path.join(work, "win-out");
    execFileSync("bash", [buildScript, "--skip-build", "--bin-dir", winBins, "--out", winOut], {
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
    ]) {
      assert.ok(zipFiles.includes(req), `ZIP missing required entry: ${req}`);
    }
    const zipExes = zipFiles.filter((f) => f.endsWith(".exe"));
    assert.equal(zipExes.length, 7, `expected 7 .exe entries in ZIP, got ${zipExes.join(", ")}`);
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
    assert.ok(naiveTotal / actualTotal > 5.3, `expected >5.3x reduction, got ${naiveTotal / actualTotal}`);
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

    // Also verify 6-binary Windows bundle (no standalone tofu-manager.exe) rewrites
    // bin/tofu-manager.exe -> Tofu.exe directly (no 2-hop chain through bin/tofu.exe).
    const winBins6 = path.join(work, "win-bins-6");
    fs.mkdirSync(winBins6);
    for (const [name, sz] of Object.entries(sizes)) {
      if (name === "tofu-manager") continue;
      writeFakeBin(winBins6, `${name}.exe`, Math.min(sz, 4096), name, false);
    }
    const winOut6 = path.join(work, "win-out-6");
    execFileSync("bash", [buildScript, "--skip-build", "--bin-dir", winBins6, "--out", winOut6], {
      env: { ...process.env, PATH: `${shimDir}:${process.env.PATH}` },
    });
    const unpacked6 = path.join(work, "unpacked-6");
    fs.mkdirSync(unpacked6);
    execFileSync("unzip", ["-q", path.join(winOut6, "Tofu-0.20.0-windows-x86_64.zip"), "-d", unpacked6]);
    const exes6 = walkFiles(unpacked6).filter((f) => f.endsWith(".exe"));
    assert.equal(exes6.length, 6);
    const links6 = parseHardlinks(fs.readFileSync(path.join(unpacked6, "bin/hardlinks.tsv"), "utf8"));
    assert.equal(links6.get("bin/tofu.exe"), "Tofu.exe");
    assert.equal(links6.get("bin/tofu-manager.exe"), "Tofu.exe");

    // Linux desktop tarball still preserves hardlinks and includes .tofu-prebuilt + tofu.ico.
    const linBins = path.join(work, "lin-bins");
    fs.mkdirSync(linBins);
    for (const [name, sz] of Object.entries(sizes)) {
      if (name === "tofu-manager") continue;
      writeFakeBin(linBins, name, Math.min(sz, 4096), name, true);
    }
    const linOut = path.join(work, "lin-out");
    // Exercise a full-size directory listing, including entries after the
    // early VERSION match, so validation cannot depend on pipe buffering.
    const assets = path.join(repo, "static", "icons");
    for (let i = 0; i < 1024; i++) {
      fs.writeFileSync(path.join(assets, `icon-${String(i).padStart(128, "0")}.svg`), "<svg/>");
    }
    execFileSync("bash", [buildScript, "--skip-build", "--bin-dir", linBins, "--out", linOut]);
    const arch = os.arch() === "arm64" ? "aarch64" : "x86_64";
    const tarball = path.join(linOut, `Tofu-0.20.0-linux-${arch}.tar.gz`);
    assert.ok(fs.existsSync(tarball));
    const listing = execFileSync("tar", ["-tvzf", tarball], { encoding: "utf8" });
    const hardlinkLines = listing.split("\n").filter((l) => l.startsWith("h"));
    assert.ok(hardlinkLines.length >= 10, `expected >=10 POSIX hardlinks in tarball, got ${hardlinkLines.length}`);
    assert.ok(hardlinkLines.some((l) => /tofu-(server|engine|mcp-host|project-cli)/.test(l)));
    assert.match(listing, /\.tofu-prebuilt/);
    assert.match(listing, /static\/icons\/tofu\.ico/);
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
});
