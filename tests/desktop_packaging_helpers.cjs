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
  fs.mkdirSync(path.join(root, "desktop", "windows", "lang"), { recursive: true });
  const fragRelDir = path.join("frontend", "src", "application-shell", "fragments");
  fs.mkdirSync(path.join(root, fragRelDir), { recursive: true });
  for (const name of fs.readdirSync(path.join(REPO_ROOT, fragRelDir))) {
    if (name.endsWith(".html")) {
      fs.copyFileSync(path.join(REPO_ROOT, fragRelDir, name), path.join(root, fragRelDir, name));
    }
  }
  for (const isl of ["ChineseSimplified.isl", "ChineseTraditional.isl"]) {
    fs.copyFileSync(
      path.join(REPO_ROOT, "desktop", "windows", "lang", isl),
      path.join(root, "desktop", "windows", "lang", isl),
    );
  }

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

/**
 * Write a Node.js CLI shim that executes reliably from Git Bash on Windows even when
 * its filename ends in `.exe` (MSYS treats `.exe` shebang scripts as native binaries).
 */
function writeNodeShim(targetPath, scriptBody) {
  const jsFile = targetPath + ".js";
  fs.writeFileSync(jsFile, scriptBody);
  fs.chmodSync(jsFile, 0o755);
  const script = [
    "#!/usr/bin/env bash",
    'HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -W 2>/dev/null || pwd)"',
    `exec ${JSON.stringify(process.execPath)} "$HERE/${path.basename(targetPath)}.js" "$@"`,
    "",
  ].join("\n");
  fs.writeFileSync(targetPath, script, { mode: 0o755 });
}

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i += 1) c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

/** Deterministic store-only ZIP writer for cross-platform packaging tests. */
function createZipFromDir(stageDir, zipPath) {
  const files = walkFiles(stageDir);
  const localParts = [];
  const centralParts = [];
  let offset = 0;
  for (const rel of files) {
    const data = fs.readFileSync(path.join(stageDir, ...rel.split("/")));
    const nameBuf = Buffer.from(rel, "utf8");
    const crc = crc32(data);
    const lh = Buffer.alloc(30);
    lh.writeUInt32LE(0x04034b50, 0);
    lh.writeUInt16LE(20, 4);
    lh.writeUInt16LE(0x0800, 6);
    lh.writeUInt16LE(0, 8);
    lh.writeUInt32LE(0, 10);
    lh.writeUInt32LE(crc, 14);
    lh.writeUInt32LE(data.length, 18);
    lh.writeUInt32LE(data.length, 22);
    lh.writeUInt16LE(nameBuf.length, 26);
    lh.writeUInt16LE(0, 28);
    localParts.push(lh, nameBuf, data);

    const ch = Buffer.alloc(46);
    ch.writeUInt32LE(0x02014b50, 0);
    ch.writeUInt16LE(20, 4);
    ch.writeUInt16LE(20, 6);
    ch.writeUInt16LE(0x0800, 8);
    ch.writeUInt16LE(0, 10);
    ch.writeUInt32LE(0, 12);
    ch.writeUInt32LE(crc, 16);
    ch.writeUInt32LE(data.length, 20);
    ch.writeUInt32LE(data.length, 24);
    ch.writeUInt16LE(nameBuf.length, 28);
    ch.writeUInt32LE(offset, 42);
    centralParts.push(ch, nameBuf);
    offset += lh.length + nameBuf.length + data.length;
  }
  const cdBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(files.length, 8);
  eocd.writeUInt16LE(files.length, 10);
  eocd.writeUInt32LE(cdBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  fs.writeFileSync(zipPath, Buffer.concat([...localParts, cdBuf, eocd]));
}

function listZipEntries(zipPath) {
  const buf = fs.readFileSync(zipPath);
  let eocd = -1;
  for (let i = buf.length - 22; i >= Math.max(0, buf.length - 65557); i -= 1) {
    if (buf.readUInt32LE(i) === 0x06054b50) { eocd = i; break; }
  }
  if (eocd < 0) throw new Error(`not a ZIP file: ${zipPath}`);
  const count = buf.readUInt16LE(eocd + 10);
  let ptr = buf.readUInt32LE(eocd + 16);
  const out = new Map();
  for (let i = 0; i < count; i += 1) {
    if (buf.readUInt32LE(ptr) !== 0x02014b50) throw new Error("bad central directory signature");
    const method = buf.readUInt16LE(ptr + 10);
    const compSize = buf.readUInt32LE(ptr + 20);
    const nameLen = buf.readUInt16LE(ptr + 28);
    const extraLen = buf.readUInt16LE(ptr + 30);
    const commentLen = buf.readUInt16LE(ptr + 32);
    const localOff = buf.readUInt32LE(ptr + 42);
    const name = buf.toString("utf8", ptr + 46, ptr + 46 + nameLen);
    const lNameLen = buf.readUInt16LE(localOff + 26);
    const lExtraLen = buf.readUInt16LE(localOff + 28);
    const dataStart = localOff + 30 + lNameLen + lExtraLen;
    out.set(name, { method, raw: buf.subarray(dataStart, dataStart + compSize) });
    ptr += 46 + nameLen + extraLen + commentLen;
  }
  return out;
}

function readZipEntry(zipPath, entryName) {
  const entries = listZipEntries(zipPath);
  const row = entries.get(entryName);
  if (!row) throw new Error(`ZIP entry not found: ${entryName}`);
  return row.method === 0 ? Buffer.from(row.raw) : require("node:zlib").inflateRawSync(row.raw);
}

function extractZip(zipPath, destDir) {
  for (const [name, row] of listZipEntries(zipPath)) {
    if (name.endsWith("/")) continue;
    const data = row.method === 0 ? Buffer.from(row.raw) : require("node:zlib").inflateRawSync(row.raw);
    const dest = path.join(destDir, ...name.split("/"));
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.writeFileSync(dest, data);
  }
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
  writeNodeShim,
  createZipFromDir,
  extractZip,
  readZipEntry,
  listZipEntries,
};
