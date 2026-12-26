"use strict";

const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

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
    "desktop/windows/package.sh",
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

function writeReleaseFixture(dir, name, windows, arm) {
  if (windows) return writeFakeBin(dir, name + ".exe", 4096, name, false, arm ? 0xaa64 : 0x8664);
  const header = Buffer.alloc(32);
  header.writeUInt32LE(0xfeedfacf);
  header.writeUInt32LE(arm ? 0x0100000c : 0x01000007, 4);
  header.writeUInt32LE(arm ? 0 : 3, 8);
  header.writeUInt32LE(2, 12); // MH_EXECUTE
  fs.writeFileSync(path.join(dir, name), Buffer.concat([header, Buffer.from(name)]), { mode: 0o755 });
}

module.exports = {
  REPO_ROOT,
  PNG_SIG,
  sha256File,
  walkFiles,
  parseHardlinks,
  makeSyntheticCheckout,
  writeFakeBin,
  writeReleaseFixture,
};
