#!/usr/bin/env node
// ════════════════════════════════════════════════════════════════════════════
//  release_build_verify.cjs — bind a release binary's BYTES to the TREE
// ════════════════════════════════════════════════════════════════════════════
//
//  Why this exists: a build receipt used to prove that the *tree* it named was
//  the tree on disk, and that the *file* at `target/release/tofu-engine` had a
//  given sha256. Both claims can be true of bytes compiled from a DIFFERENT
//  tree. Measured on the canonical checkout: `target/release` held binaries from
//  at least two tree states (`tofu-engine` on disk was `555a43d7`, 55502208
//  bytes, written at 22:38 with no receipt at all, while the newest receipt said
//  `23d7f2f4`, 55273464 bytes), `[profile.release]` had `incremental = true`, and
//  `target/release/incremental/` held 373 session directories shared by deploy
//  builds, tests and benches with the same crate compiled at 22:15 AND 22:35.
//  The audit could not tell "is the fix live?" from grep either: `deps/*.d` for
//  the manager listed `packages/tofu-manager/src/http.rs` but not
//  `tofu-core-rs/src/engine/stop_attribution.rs`.
//
//  So this file answers the question the receipt could not: are these BYTES the
//  compilation of THAT TREE? It does it two ways, both measurements:
//
//   1. DISTINCTIVE LITERALS. For every release binary it derives, from git
//      history (never hand-picked), up to three string literals that the tree's
//      own recent commits INTRODUCE in source files reachable from that binary
//      (`git log`/`git show --unified=0` over the binary's transitive path
//      dependency closure, oldest candidate skipped unless the commit that added
//      it is the one being examined). The literal must be absent from the file's
//      parent revision, so it is genuinely new, and it must be prose-like, so it
//      lands in rodata instead of being optimised into a length check. A binary
//      built from a different tree state cannot contain them.
//   2. THE BINARY'S OWN SOURCE FINGERPRINT. `tofu-manager source-fingerprint
//      --project <dir>` reports the fingerprint the binary EMBEDS at compile time
//      (`build.rs` -> `TOFU_MANAGER_SOURCE_FINGERPRINT`) next to the one the
//      tree on disk hashes to, and whether they are equal. The tree's opinion is
//      computed by the Rust implementation (`tofu-manager/src/source_identity.rs`)
//      — this tool never re-implements it, so the two can never drift.
//
//  Every result carries the reason names in `REASON` below. The build script
//  writes `verified: true|false` into its receipt, and `deploy_local.sh` refuses
//  (`artifact-unreceipted`, exit 33 / `build-literals-unverified`, exit 34) any
//  binary whose sha256 no verified receipt covers, or whose literals do not
//  verify against the bytes on disk.
//
//  Nothing here trusts a document: the literals are derived from git objects,
//  the fingerprint from the binary's own answer, and the bytes are read back off
//  disk.
//
//  CLI (used by the shell scripts, and by tests as the RED/GREEN harness):
//
//    node scripts/release_build_verify.cjs verify   --project DIR --plan-json J --revision REV
//                                                  [--target-dir DIR] [--roles a,b]
//    node scripts/release_build_verify.cjs coverage --project DIR --plan-json J --revision REV
//                                                  [--receipts DIR] [--target-dir DIR]
//    node scripts/release_build_verify.cjs derive   --project DIR --plan-json J --revision REV
//                                                  [--roles a,b]
//
//  `verify` prints the verification block and exits 7 when it is not verified.
//  `coverage` prints which receipt (if any) covers each on-disk artifact and
//  exits 33 when one is unreceipted. `derive` prints the derived literals.
"use strict";

const childProcess = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const SCHEMA = "tofu.build-verification/v1";
const RECEIPT_SCHEMA = "tofu.build-receipt/v1";

// The closed set of reasons a verification can fail. `scripts/deploy_local.sh`
// maps these to its own named gates, so a refusal always says WHY in words the
// operator can look up.
const REASON = {
  UNMAPPED_BINARY: "binary-has-no-source-in-this-workspace",
  ARTIFACT_MISSING: "artifact-missing",
  NO_RECEIPT: "no-receipt-covers-sha",
  RECEIPT_NOT_VERIFIED: "receipt-not-verified",
  LITERAL_ABSENT: "literal-absent",
  INSUFFICIENT_LITERALS: "insufficient-literals",
  FINGERPRINT_MISMATCH: "source-fingerprint-mismatch",
  FINGERPRINT_UNAVAILABLE: "source-fingerprint-unavailable",
};

// Three literals per binary: enough that a whole-object-code replay from another
// tree cannot pass by coincidence, and small enough that the walk back through
// history stays cheap. Derived, never hand-picked (see the header).
const LITERAL_TARGET = 3;
// How far back to walk when a binary's closure has been quiet. A merge commit
// introduces nothing, so the very first revision examined is often empty.
const SCAN_REVISIONS = 120;
// A literal must be long enough to be distinctive and prose-like, so it survives
// compilation as bytes in rodata instead of being folded away.
const LITERAL_MIN_LENGTH = 16;
const LITERAL_MAX_LENGTH = 120;

function readFileQuiet(file) {
  try {
    return fs.readFileSync(file);
  } catch {
    return null;
  }
}

function readText(file) {
  const buffer = readFileQuiet(file);
  return buffer === null ? null : buffer.toString("utf8");
}

function fileCacheKey(file) {
  try {
    const stat = fs.statSync(file);
    if (typeof stat.ino === "number" && stat.ino > 0) {
      return `ino:${stat.dev}:${stat.ino}`;
    }
    return `path:${path.resolve(file)}`;
  } catch {
    return null;
  }
}

// Per-invocation `(dev, ino)` single-read file cache: hardlinked binaries
// (e.g. `tofu-engine` -> `tofu-server`) and repeated hash + literal passes
// read and SHA-256 each distinct inode at most once.
function createFileReadCache() {
  const byKey = new Map();
  return {
    inspect(file) {
      const key = fileCacheKey(file);
      if (key === null) {
        return { exists: false, size: 0, sha256: "", bytes: null };
      }
      if (byKey.has(key)) return byKey.get(key);
      try {
        const bytes = fs.readFileSync(file);
        const sha256 = crypto.createHash("sha256").update(bytes).digest("hex");
        const entry = { exists: true, size: bytes.length, sha256, bytes };
        byKey.set(key, entry);
        return entry;
      } catch {
        const missing = { exists: false, size: 0, sha256: "", bytes: null };
        byKey.set(key, missing);
        return missing;
      }
    },
  };
}

function git(project, args, options) {
  try {
    return childProcess.execFileSync("git", ["-C", project, ...args], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      maxBuffer: 128 * 1024 * 1024,
      ...(options || {}),
    });
  } catch {
    return null;
  }
}

function gitBuffer(project, args) {
  try {
    return childProcess.execFileSync("git", ["-C", project, ...args], {
      stdio: ["ignore", "pipe", "pipe"],
      maxBuffer: 128 * 1024 * 1024,
    });
  } catch {
    return null;
  }
}

// ── the workspace: which sources make up which binary ───────────────────────
// `-p <package> --bin <name>` pairs are read out of the build plan's own argv, so
// the mapping is the one the compiler was given. The package's DIRECTORY and its
// transitive `path = "../x"` dependency closure are read out of the manifests.
function tomlStringArray(text, key) {
  const match = new RegExp(`^\\s*${key}\\s*=\\s*\\[`, "m").exec(text);
  if (!match) return [];
  const start = match.index + match[0].length;
  const end = text.indexOf("]", start);
  if (end === -1) return [];
  const body = text.slice(start, end);
  const values = [];
  const re = /"([^"]*)"/g;
  let found;
  while ((found = re.exec(body)) !== null) values.push(found[1]);
  return values;
}

// Only the tables whose dependencies are LINKED INTO the release binary. A
// `[dev-dependencies]` path crate is compiled for tests, never for the shipped
// binary, so a literal taken from it would be absent from a correct build — a
// false refusal. Excluding them is what keeps the check honest in both
// directions.
function dependencyPathDeps(manifestText) {
  const out = [];
  let table = "";
  for (const rawLine of manifestText.split("\n")) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const header = /^\[([^\]]+)\]$/.exec(line);
    if (header) {
      table = header[1].trim();
      continue;
    }
    const isLinkedTable =
      table === "dependencies" ||
      table === "build-dependencies" ||
      /^target\..*\.(dependencies|build-dependencies)$/.test(table);
    if (!isLinkedTable) continue;
    const dependency = /path\s*=\s*"([^"]+)"/.exec(line);
    if (dependency) out.push(dependency[1]);
  }
  return out;
}

function normalizeRelative(value) {
  return value.replace(/\\/g, "/").replace(/^\.\//, "").replace(/\/+$/, "");
}

function loadWorkspace(project) {
  const rootText = readText(path.join(project, "Cargo.toml"));
  const members = [];
  if (rootText) {
    for (const entry of tomlStringArray(rootText, "members")) {
      if (entry.includes("*")) continue;
      const dir = normalizeRelative(entry);
      const manifestText = readText(path.join(project, dir, "Cargo.toml"));
      if (!manifestText) continue;
      const name = /^\s*name\s*=\s*"([^"]+)"/m.exec(manifestText);
      members.push({ dir, name: name ? name[1] : "", manifestText });
    }
  }
  const byDir = new Map(members.map((member) => [member.dir, member]));
  const byName = new Map(members.filter((member) => member.name).map((member) => [member.name, member]));
  const closureCache = new Map();
  const closureOf = (dir) => {
    if (closureCache.has(dir)) return closureCache.get(dir);
    const seen = new Set();
    const queue = [dir];
    while (queue.length) {
      const current = queue.shift();
      if (seen.has(current)) continue;
      seen.add(current);
      const member = byDir.get(current);
      if (!member) continue;
      for (const dependency of dependencyPathDeps(member.manifestText)) {
        const resolved = normalizeRelative(path.posix.normalize(path.posix.join(current, dependency)));
        if (byDir.has(resolved) && !seen.has(resolved)) queue.push(resolved);
      }
    }
    closureCache.set(dir, seen);
    return seen;
  };
  // `present` is what keeps "nothing to check" honest: a checkout that HAS a
  // workspace and still cannot map a binary is a hole in the mapping, while a
  // checkout with no workspace at all (the fixture projects under tests/) has no
  // source to bind the bytes to and the receipt says exactly that.
  return { members, byDir, byName, closureOf, present: members.length > 0 };
}

// The binary a plan artifact names, and the package that produces it.
// Multicall hardlinks (e.g. `tofu-engine` -> `tofu-server`) have no separate
// `-p ... --bin ...` pair in `commandArgv`; they inherit the package that built
// their link source so their bytes are bound to the same `[[bin]]` crate.
function binariesFromPlan(plan) {
  const argv = Array.isArray(plan && plan.commandArgv) ? plan.commandArgv : [];
  const byBinary = new Map();
  let packageName = "";
  for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    if (argument === "-p" || argument === "--package") {
      packageName = String(argv[index + 1] || "");
      index += 1;
      continue;
    }
    if (argument === "--bin") {
      const binary = String(argv[index + 1] || "");
      if (binary) byBinary.set(binary, packageName);
      index += 1;
    }
  }
  const multicallLinks = Array.isArray(plan && plan.multicallLinks) ? plan.multicallLinks : [];
  for (const entry of multicallLinks) {
    if (!entry || typeof entry !== "object") continue;
    const sourceBin = typeof entry.source === "string" && entry.source ? path.basename(entry.source) : "";
    const targetBin = typeof entry.target === "string" && entry.target ? path.basename(entry.target) : "";
    if (sourceBin && targetBin && !byBinary.has(targetBin) && byBinary.has(sourceBin)) {
      byBinary.set(targetBin, byBinary.get(sourceBin));
    }
  }
  return byBinary;
}

function closureForRole(plan, artifact, workspace) {
  const byBinary = binariesFromPlan(plan);
  const binary = path.basename(artifact.path);
  const packageName = byBinary.get(binary) || "";
  const member = packageName ? workspace.byName.get(packageName) : null;
  if (!member) {
    return { binary, packageName, ownDirs: [], dirs: [], mapped: false };
  }
  const dirs = [...workspace.closureOf(member.dir)].sort();
  return { binary, packageName, ownDirs: [member.dir], dirs, mapped: dirs.length > 0 };
}

// ── distinctive literals, derived from git history ──────────────────────────
const TEST_FILE = /(^|\/)tests?\//;

function isCompiledSource(file, packageDirs) {
  if (!file.endsWith(".rs")) return false;
  if (TEST_FILE.test(file)) return false;
  // Cargo builds examples and benchmarks as separate targets. A module
  // such as src/examples/mod.rs still belongs to the runtime.
  if (packageDirs.some((dir) =>
    file.startsWith(`${dir}/examples/`) || file.startsWith(`${dir}/benches/`)
  )) return false;
  // `src/.../tests.rs`, `..._tests.rs`, and `tests_*.rs` are `#[cfg(test)]`-only modules.
  if (/(^|\/)tests?\.rs$/.test(file)) return false;
  if (/_tests?\.rs$/.test(file)) return false;
  if (/(^|\/)tests?_[^/]*\.rs$/.test(file)) return false;
  return true;
}

function looksDistinctive(literal) {
  if (literal.length < LITERAL_MIN_LENGTH || literal.length > LITERAL_MAX_LENGTH) return false;
  // No escapes: the regex below refuses to capture them, and a literal that
  // needed one would not appear verbatim in rodata.
  if (!/^[\x20-\x7e]+$/.test(literal)) return false;
  if (/[{}]/.test(literal)) return false;
  if ((literal.match(/[A-Za-z]/g) || []).length < 8) return false;
  // Prose-like: a message, not an identifier or a format fragment.
  if (!/ /.test(literal)) return false;
  return true;
}

function literalsOnLine(codeLine) {
  const out = [];
  let inString = false;
  let escape = false;
  let hasEscape = false;
  let current = "";
  for (let i = 0; i < codeLine.length; i += 1) {
    const ch = codeLine[i];
    if (!inString) {
      // Stop at an unquoted line comment so trailing `// "prose"` is ignored
      // while preserving `//` inside string literals (e.g. URLs).
      if (ch === "/" && codeLine[i + 1] === "/") break;
      if (ch === '"') {
        inString = true;
        escape = false;
        hasEscape = false;
        current = "";
      }
      continue;
    }
    if (escape) {
      escape = false;
      continue;
    }
    if (ch === "\\") {
      escape = true;
      hasEscape = true;
      continue;
    }
    if (ch === '"') {
      inString = false;
      if (!hasEscape && looksDistinctive(current)) out.push(current);
      continue;
    }
    current += ch;
  }
  return out;
}

// 3-valued evaluation of Rust `#[cfg(...)]` predicates for a release build on
// `hostPlatform` (`true` = active, `false` = provably inactive on this host,
// `null` = unknown/feature-dependent). Only provably inactive regions are
// excluded, so feature-gated host code stays verified.
function evalCfgExpr(raw, hostPlatform) {
  const platform = hostPlatform || process.platform;
  const isWindows = platform === "win32";
  const isUnix = !isWindows;
  const hostOs =
    platform === "linux"
      ? "linux"
      : platform === "darwin"
        ? "macos"
        : isWindows
          ? "windows"
          : platform;
  const hostFamily = isWindows ? "windows" : "unix";

  const tokens = [];
  let i = 0;
  while (i < raw.length) {
    const ch = raw[i];
    if (/\s/.test(ch)) {
      i += 1;
      continue;
    }
    if (ch === "(" || ch === ")" || ch === "," || ch === "=") {
      tokens.push({ type: ch, value: ch });
      i += 1;
      continue;
    }
    if (ch === '"') {
      let s = "";
      i += 1;
      while (i < raw.length && raw[i] !== '"') {
        if (raw[i] === "\\" && i + 1 < raw.length) {
          s += raw[i + 1];
          i += 2;
        } else {
          s += raw[i];
          i += 1;
        }
      }
      if (i < raw.length && raw[i] === '"') i += 1;
      tokens.push({ type: "str", value: s });
      continue;
    }
    if (/[A-Za-z_]/.test(ch)) {
      let ident = "";
      while (i < raw.length && /[A-Za-z0-9_]/.test(raw[i])) {
        ident += raw[i];
        i += 1;
      }
      tokens.push({ type: "ident", value: ident });
      continue;
    }
    return null;
  }

  let pos = 0;
  function parseExpr() {
    const tok = tokens[pos];
    if (!tok || tok.type !== "ident") return null;
    pos += 1;
    const name = tok.value;
    if (tokens[pos] && tokens[pos].type === "(") {
      pos += 1;
      const args = [];
      while (pos < tokens.length && tokens[pos].type !== ")") {
        args.push(parseExpr());
        if (tokens[pos] && tokens[pos].type === ",") pos += 1;
      }
      if (tokens[pos] && tokens[pos].type === ")") pos += 1;
      if (name === "not") {
        if (args.length !== 1) return null;
        return args[0] === true ? false : args[0] === false ? true : null;
      }
      if (name === "all") {
        if (args.some((v) => v === false)) return false;
        if (args.every((v) => v === true)) return true;
        return null;
      }
      if (name === "any") {
        if (args.some((v) => v === true)) return true;
        if (args.every((v) => v === false)) return false;
        return null;
      }
      return null;
    }
    if (tokens[pos] && tokens[pos].type === "=") {
      pos += 1;
      const rhs = tokens[pos];
      if (!rhs || rhs.type !== "str") return null;
      pos += 1;
      if (name === "target_os") return rhs.value === hostOs;
      if (name === "target_family") return rhs.value === hostFamily;
      return null;
    }
    if (name === "test" || name === "debug_assertions") return false;
    if (name === "unix") return isUnix;
    if (name === "windows") return isWindows;
    return null;
  }

  try {
    const result = parseExpr();
    return pos === tokens.length ? result : null;
  } catch {
    return null;
  }
}

const CFG_DECL_KEYWORDS = new Set([
  "pub",
  "crate",
  "async",
  "const",
  "unsafe",
  "extern",
  "fn",
  "struct",
  "enum",
  "union",
  "trait",
  "impl",
  "mod",
  "type",
  "static",
  "use",
  "macro_rules",
]);

function skipRustStringOrComment(src, i) {
  const ch = src[i];
  // Line comment
  if (ch === "/" && src[i + 1] === "/") {
    const nl = src.indexOf("\n", i + 2);
    return nl === -1 ? src.length : nl + 1;
  }
  // Nested block comment
  if (ch === "/" && src[i + 1] === "*") {
    let depth = 1;
    let j = i + 2;
    while (j < src.length && depth > 0) {
      if (src[j] === "/" && src[j + 1] === "*") {
        depth += 1;
        j += 2;
      } else if (src[j] === "*" && src[j + 1] === "/") {
        depth -= 1;
        j += 2;
      } else {
        j += 1;
      }
    }
    return j;
  }
  // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
  if (
    (ch === "r" || ((ch === "b" || ch === "c") && src[i + 1] === "r")) &&
    (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1]))
  ) {
    let j = ch === "r" ? i + 1 : i + 2;
    let hashes = 0;
    while (j < src.length && src[j] === "#") {
      hashes += 1;
      j += 1;
    }
    if (src[j] === '"') {
      j += 1;
      const close = '"' + "#".repeat(hashes);
      const end = src.indexOf(close, j);
      return end === -1 ? src.length : end + close.length;
    }
  }
  // Normal string literal
  if (ch === '"') {
    let j = i + 1;
    while (j < src.length) {
      if (src[j] === "\\") {
        j += 2;
        continue;
      }
      if (src[j] === '"') return j + 1;
      j += 1;
    }
    return src.length;
  }
  // Char literal (distinguished from lifetime `'a`)
  if (ch === "'") {
    if (src[i + 1] === "\\") {
      let j = i + 2;
      while (j < src.length && j < i + 14) {
        if (src[j] === "'") return j + 1;
        j += 1;
      }
    } else if (i + 2 < src.length && src[i + 1] !== "'" && src[i + 2] === "'") {
      return i + 3;
    }
  }
  return i;
}

// Compute byte-index ranges of Rust source regions excluded by `#[cfg(...)]` or
// `#![cfg(...)]` on `hostPlatform` (including `#[cfg(test)]`, `#[cfg(windows)]`,
// `#[cfg(not(unix))]`, etc.).
function inactiveCfgRanges(content, hostPlatform) {
  const ranges = [];
  const scopes = [
    {
      inactive: false,
      inactiveStart: -1,
      pendingStart: -1,
      pendingIsDecl: false,
      parenDepth: 0,
      bracketDepth: 0,
    },
  ];
  const len = content.length;
  let i = 0;

  while (i < len) {
    const skipped = skipRustStringOrComment(content, i);
    if (skipped > i) {
      i = skipped;
      continue;
    }
    const scope = scopes[scopes.length - 1];
    const ch = content[i];

    // Attributes: `#[...]` or `#![...]`
    if (ch === "#" && (content[i + 1] === "[" || (content[i + 1] === "!" && content[i + 2] === "["))) {
      const attrStart = i;
      const isInner = content[i + 1] === "!";
      const bodyStart = isInner ? i + 3 : i + 2;
      let j = bodyStart;
      let depth = 1;
      while (j < len && depth > 0) {
        const innerSkip = skipRustStringOrComment(content, j);
        if (innerSkip > j) {
          j = innerSkip;
          continue;
        }
        if (content[j] === "[") depth += 1;
        else if (content[j] === "]") depth -= 1;
        j += 1;
      }
      const attrBody = content.slice(bodyStart, Math.max(bodyStart, j - 1)).trim();
      const cfgMatch = /^cfg\s*\(([\s\S]*)\)$/.exec(attrBody);
      if (cfgMatch && evalCfgExpr(cfgMatch[1], hostPlatform) === false) {
        if (isInner) {
          if (!scope.inactive) {
            scope.inactive = true;
            scope.inactiveStart = attrStart;
          }
        } else if (scope.pendingStart === -1) {
          scope.pendingStart = attrStart;
          scope.pendingIsDecl = false;
        }
      }
      i = j;
      continue;
    }

    if (scope.pendingStart !== -1 && scope.parenDepth === 0 && scope.bracketDepth === 0 && /[A-Za-z_]/.test(ch)) {
      let j = i;
      while (j < len && /[A-Za-z0-9_]/.test(content[j])) j += 1;
      const word = content.slice(i, j);
      if (CFG_DECL_KEYWORDS.has(word)) scope.pendingIsDecl = true;
      i = j;
      continue;
    }

    if (ch === "(") {
      scope.parenDepth += 1;
      i += 1;
      continue;
    }
    if (ch === ")") {
      if (scope.parenDepth > 0) {
        scope.parenDepth -= 1;
      } else if (scope.pendingStart !== -1) {
        ranges.push([scope.pendingStart, i]);
        scope.pendingStart = -1;
        scope.pendingIsDecl = false;
      }
      i += 1;
      continue;
    }
    if (ch === "[") {
      scope.bracketDepth += 1;
      i += 1;
      continue;
    }
    if (ch === "]") {
      if (scope.bracketDepth > 0) {
        scope.bracketDepth -= 1;
      } else if (scope.pendingStart !== -1) {
        ranges.push([scope.pendingStart, i]);
        scope.pendingStart = -1;
        scope.pendingIsDecl = false;
      }
      i += 1;
      continue;
    }

    if (ch === "{") {
      if (scope.pendingStart !== -1 && scope.parenDepth === 0 && scope.bracketDepth === 0) {
        const start = scope.pendingStart;
        scope.pendingStart = -1;
        scope.pendingIsDecl = false;
        scopes.push({
          inactive: true,
          inactiveStart: start,
          pendingStart: -1,
          pendingIsDecl: false,
          parenDepth: 0,
          bracketDepth: 0,
        });
      } else {
        scopes.push({
          inactive: false,
          inactiveStart: -1,
          pendingStart: -1,
          pendingIsDecl: false,
          parenDepth: 0,
          bracketDepth: 0,
        });
      }
      i += 1;
      continue;
    }

    if (ch === "}") {
      if (scope.pendingStart !== -1) {
        ranges.push([scope.pendingStart, i]);
        scope.pendingStart = -1;
        scope.pendingIsDecl = false;
      }
      if (scopes.length > 1) {
        const closed = scopes.pop();
        if (closed.inactive) {
          ranges.push([closed.inactiveStart, i + 1]);
          // Carry inactive status across chained `else` on `#[cfg(...)] if ... { ... } else { ... }`.
          let k = i + 1;
          while (k < len) {
            if (/\s/.test(content[k])) {
              k += 1;
              continue;
            }
            const nextSkip = skipRustStringOrComment(content, k);
            if (nextSkip > k) {
              k = nextSkip;
              continue;
            }
            break;
          }
          if (content.slice(k, k + 4) === "else" && !/[A-Za-z0-9_]/.test(content[k + 4] || "")) {
            const parent = scopes[scopes.length - 1];
            if (parent.pendingStart === -1) {
              parent.pendingStart = k;
              parent.pendingIsDecl = false;
            }
          }
        }
      }
      i += 1;
      continue;
    }

    if (ch === ";" && scope.pendingStart !== -1 && scope.parenDepth === 0 && scope.bracketDepth === 0) {
      ranges.push([scope.pendingStart, i + 1]);
      scope.pendingStart = -1;
      scope.pendingIsDecl = false;
      i += 1;
      continue;
    }

    if (
      ch === "," &&
      scope.pendingStart !== -1 &&
      !scope.pendingIsDecl &&
      scope.parenDepth === 0 &&
      scope.bracketDepth === 0
    ) {
      ranges.push([scope.pendingStart, i + 1]);
      scope.pendingStart = -1;
      scope.pendingIsDecl = false;
      i += 1;
      continue;
    }

    i += 1;
  }

  if (scopes[0].inactive) {
    ranges.push([scopes[0].inactiveStart, len]);
  } else if (scopes[0].pendingStart !== -1) {
    ranges.push([scopes[0].pendingStart, len]);
  }
  return ranges;
}

// Returns true iff every quoted occurrence of `literal` in `content` falls
// inside a `#[cfg(...)]` / `#![cfg(...)]` region that is provably inactive on
// this host's release target (such as `#[cfg(test)]`, `#[cfg(windows)]`, or
// `#[cfg(not(unix))]` on Linux).
function insideInactiveCfg(content, literal, ranges) {
  if (!ranges.length) return false;
  const quoted = `"${literal}"`;
  let found = 0;
  let searchFrom = 0;
  while (true) {
    const at = content.indexOf(quoted, searchFrom);
    if (at === -1) break;
    found += 1;
    const end = at + quoted.length;
    const excluded = ranges.some(([start, stop]) => at >= start && end <= stop);
    if (!excluded) return false;
    searchFrom = at + 1;
  }
  return found > 0;
}

// Returns true iff `content` contains at least one active (non-comment,
// non-attribute, non-inactive-cfg) string literal equal to `literal`.
// Used to confirm a literal introduced by an ancestor commit still survives in
// active release source at the target `revision` (e.g. wasn't subsequently
// deleted or moved behind `#[cfg(test)]`).
function hasActiveLiteralInSource(content, literal, ranges) {
  if (content === null) return false;
  const quoted = `"${literal}"`;
  if (!content.includes(quoted)) return false;
  let offset = 0;
  for (const rawLine of content.split("\n")) {
    const lineLen = rawLine.length;
    if (!/^\s*(\/\/|\/\*|\*|#\[|#!\[)/.test(rawLine) && rawLine.includes(quoted)) {
      if (literalsOnLine(rawLine).includes(literal)) {
        let searchFrom = 0;
        while (true) {
          const rel = rawLine.indexOf(quoted, searchFrom);
          if (rel === -1) break;
          const start = offset + rel;
          const end = start + quoted.length;
          const excluded = ranges.some(([s, stop]) => start >= s && end <= stop);
          if (!excluded) return true;
          searchFrom = rel + 1;
        }
      }
    }
    offset += lineLen + 1;
  }
  return false;
}

function deriveRoleLiterals(project, dirs, revision, target, sharedCaches) {
  const literals = [];
  if (!dirs.length) return { literals, scannedRevisions: 0 };
  const log = git(project, ["log", `-n${SCAN_REVISIONS}`, "--format=%H", revision, "--", ...dirs]);
  if (!log) return { literals, scannedRevisions: 0 };
  const revisions = log.split("\n").map((line) => line.trim()).filter((line) => /^[0-9a-f]{40}$/.test(line));
  const contentCache = (sharedCaches && sharedCaches.contentCache) || new Map();
  const contentAt = (revisionSpec, file) => {
    const key = `${revisionSpec}\0${file}`;
    if (contentCache.has(key)) return contentCache.get(key);
    const text = git(project, ["cat-file", "-p", `${revisionSpec}:${file}`]);
    contentCache.set(key, text);
    return text;
  };
  const inactiveRangesCache = (sharedCaches && sharedCaches.inactiveRangesCache) || new Map();
  const inactiveRangesFor = (revisionSpec, file, text) => {
    const key = `${revisionSpec}\0${file}`;
    if (inactiveRangesCache.has(key)) return inactiveRangesCache.get(key);
    const ranges = inactiveCfgRanges(text);
    inactiveRangesCache.set(key, ranges);
    return ranges;
  };

  const scanCommitLines = (rev, lines) => {
    let file = null;
    // One literal per file per revision: three literals from three different
    // commits are three independent witnesses that these bytes were compiled
    // from this history, where three from one hunk are one witness repeated.
    let fileUsed = false;
    for (const line of lines) {
      if (literals.length >= target) break;
      if (line.startsWith("+++ b/")) {
        file = line.slice(6);
        fileUsed = false;
        continue;
      }
      if (line.startsWith("+++ ") || line.startsWith("--- ")) {
        file = line.startsWith("+++ ") ? line.slice(4) : file;
        continue;
      }
      if (!line.startsWith("+") || !file || !isCompiledSource(file, dirs)) continue;
      if (fileUsed) continue;
      if (line.startsWith("+++")) continue;
      const codeLine = line.slice(1);
      // A literal written in a comment is documentation, not object code. Doc
      // comments are the reason this filter exists: "executing as pid 3683" was
      // derived from `/// ... "executing as pid 3683" ...` and, correctly, is not
      // in any binary.
      if (/^\s*(\/\/|\/\*|\*|#\[|#!\[)/.test(codeLine)) continue;
      // Extract candidate prose literals BEFORE invoking `git cat-file`: most
      // added Rust lines carry no prose literal, so skipping them avoids
      // hundreds of redundant blob reads.
      const candidates = literalsOnLine(codeLine).filter(
        (literal) =>
          !literals.some(
            (chosen) =>
              chosen.literal === literal ||
              chosen.literal.includes(literal) ||
              literal.includes(chosen.literal),
          ),
      );
      if (candidates.length === 0) continue;
      const content = contentAt(rev, file);
      const headContent = rev === revision ? content : contentAt(revision, file);
      // Skip files deleted before `revision`: their literals cannot exist in
      // binaries compiled from `revision`.
      if (headContent === null) continue;
      // `refs` naming a file the diff says was added: fine, there is no parent
      // version, so every literal on the line is new.
      for (const literal of candidates) {
        if (content !== null && insideInactiveCfg(content, literal, inactiveRangesFor(rev, file, content))) continue;
        // Must still exist in active compiled source at `revision` (not deleted
        // or moved into `#[cfg(test)]` by a later commit).
        if (!hasActiveLiteralInSource(headContent, literal, inactiveRangesFor(revision, file, headContent))) continue;
        const parent = contentAt(`${rev}^`, file);
        // Introduced, not moved: the parent revision of this file must not
        // already contain the literal. A moved line is not evidence of a tree.
        if (parent !== null && parent.includes(literal)) continue;
        literals.push({ literal, revision: rev, file });
        fileUsed = true;
        break;
      }
    }
  };

  // Fetch 1-parent unified diffs in exponentially growing batches starting at
  // `target` (standard exponential search; zero tuning knobs). Most roles hit
  // `target` within the first 1-6 commits in a single `git show` subprocess
  // instead of spawning one process per revision, while preserving identical
  // commit order and `scannedRevisions` accounting.
  const COMMIT_MARKER = "__TOFU_VERIFY_COMMIT__:";
  let scanned = 0;
  let offset = 0;
  let batchSize = Math.max(1, target);
  while (offset < revisions.length && literals.length < target) {
    const batch = revisions.slice(offset, offset + batchSize);
    offset += batch.length;
    batchSize *= 2;
    // `--first-parent` forces a standard 1-parent unified diff (single `+`
    // prefix against `rev^`) even on merge commits; without it `git show`
    // emits combined diffs (`++`), whose extra `+` defeated the leading
    // comment/attribute filter and extracted doc-comment prose as literals.
    const diff = git(project, [
      "show", "--first-parent", "--unified=0", "--no-color", "--no-ext-diff", "--no-renames",
      `--format=${COMMIT_MARKER}%H`, ...batch, "--", ...dirs,
    ]);
    if (!diff) {
      scanned += batch.length;
      continue;
    }
    const allLines = diff.split("\n");
    let nextExpected = 0;
    let currentRev = null;
    let currentLines = [];
    for (const line of allLines) {
      if (
        nextExpected < batch.length &&
        line.startsWith(COMMIT_MARKER) &&
        line.slice(COMMIT_MARKER.length) === batch[nextExpected]
      ) {
        if (currentRev !== null) {
          scanned += 1;
          scanCommitLines(currentRev, currentLines);
          if (literals.length >= target) {
            currentRev = null;
            break;
          }
        }
        currentRev = batch[nextExpected];
        nextExpected += 1;
        currentLines = [];
        continue;
      }
      if (currentRev !== null) currentLines.push(line);
    }
    if (currentRev !== null && literals.length < target) {
      scanned += 1;
      scanCommitLines(currentRev, currentLines);
    }
  }
  return { literals, scannedRevisions: scanned };
}

// A plan can contain several names for the same package. Git history is a
// property of the revision and ordered directories; the presence of each
// witness is still measured against each artifact's own bytes.
function literalDeriver(project, revision) {
  const history = new Map();
  const sharedCaches = { contentCache: new Map(), inactiveRangesCache: new Map() };
  return (dirs) => {
    const key = JSON.stringify(dirs);
    if (!history.has(key)) {
      history.set(key, deriveRoleLiterals(project, dirs, revision, LITERAL_TARGET, sharedCaches));
    }
    return history.get(key);
  };
}

// ── the binary's own answer about the tree it was compiled from ─────────────
function isNativeBinary(file) {
  const fd = (() => {
    try {
      return fs.openSync(file, "r");
    } catch {
      return null;
    }
  })();
  if (fd === null) return false;
  try {
    const head = Buffer.alloc(4);
    const read = fs.readSync(fd, head, 0, 4, 0);
    if (read < 4) return false;
    if (head[0] === 0x7f && head.subarray(1, 4).toString("latin1") === "ELF") return true;
    // Mach-O (thin and fat) — the macOS bundle is a release artifact too.
    const magic = head.readUInt32BE(0);
    return magic === 0xfeedface || magic === 0xfeedfacf || magic === 0xcafebabe || magic === 0xcefaedfe || magic === 0xcffaedfe;
  } finally {
    fs.closeSync(fd);
  }
}

// Written by the BINARY: `embedded` is what it compiled in, `checkout` is what
// the tree on disk hashes to, computed by `source_identity.rs` itself.
function sourceFingerprint(project, binaryPath) {
  if (!isNativeBinary(binaryPath)) {
    return { status: "skipped-non-native", detail: "not a native binary, so it cannot report a source fingerprint" };
  }
  const result = childProcess.spawnSync(binaryPath, ["source-fingerprint", "--project", project], {
    encoding: "utf8",
    timeout: 180000,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const stdout = String(result.stdout || "").trim();
  let document = null;
  try {
    document = JSON.parse(stdout.split("\n").filter((line) => line.trim() !== "").pop() || "");
  } catch {
    document = null;
  }
  if (!document || typeof document !== "object" || Array.isArray(document)) {
    return {
      status: "unavailable",
      detail: `the binary answered 'source-fingerprint --project' with no JSON (exit ${result.status === null ? "no status" : result.status}): ${String(result.stderr || stdout).trim().slice(0, 200) || "no output"}`,
      exitCode: result.status,
    };
  }
  const embedded = String(document.embedded || "");
  const checkout = String(document.checkout || "");
  if (!/^[0-9a-f]{64}$/.test(embedded)) {
    return { status: "unavailable", detail: `the binary reported no embedded source fingerprint ('${embedded}')` };
  }
  if (!/^[0-9a-f]{64}$/.test(checkout)) {
    return {
      status: "unavailable",
      embedded,
      detail: `the tree at ${project} has no readable source fingerprint ('${checkout || document.error || "no value"}')`,
    };
  }
  return {
    status: embedded === checkout ? "match" : "mismatch",
    embedded,
    checkout,
    exitCode: result.status,
    detail: embedded === checkout
      ? "the fingerprint the binary embeds equals the one this tree hashes to"
      : `the binary embeds ${embedded.slice(0, 12)} but this tree hashes to ${checkout.slice(0, 12)}`,
  };
}

// ── measurement ────────────────────────────────────────────────────────────
function resolveArtifact(project, relative, targetDir) {
  const value = String(relative || "");
  if (path.isAbsolute(value)) return value;
  if (targetDir && value.startsWith("target/release/")) {
    return path.join(targetDir, "release", value.slice("target/release/".length));
  }
  return path.join(project, value);
}

function measureArtifacts(project, plan, options) {
  const targetDir = (options && options.targetDir) || "";
  const fileCache = (options && options.fileCache) || createFileReadCache();
  return plan.artifacts.map((entry) => {
    const kind = entry.kind || "file";
    const file = resolveArtifact(project, entry.path, targetDir);
    if (kind === "tree") {
      return { role: entry.role, path: entry.path, kind, file, sha256: "", size: 0 };
    }
    const inspected = fileCache.inspect(file);
    return { role: entry.role, path: entry.path, kind, file, sha256: inspected.sha256, size: inspected.size };
  });
}

const FINGERPRINT_ROLE = "manager";
const FINGERPRINT_BINARY = "tofu-manager";

function verifyArtifacts(options) {
  const project = String(options.project || "");
  const plan = options.plan || {};
  const revision = String(options.revision || "").trim().toLowerCase();
  const workspace = loadWorkspace(project);
  const fileCache = createFileReadCache();
  const measured = measureArtifacts(project, plan, { ...options, fileCache });
  const derive = literalDeriver(project, revision);
  // WHICH SOURCES the literals come from. `own` (the default) is the package
  // that defines the `[[bin]]`: that code is what this binary is the compilation
  // of, and the strings it reaches are linked into it. `closure` widens to every
  // workspace crate it depends on — more witnesses that the tree is this tree,
  // but a crate the binary never reaches keeps its code out of the link, and a
  // symbol the linker dropped would look exactly like a stale build. Measured on
  // a fresh build: `tofu-sql-authority` did NOT contain a literal from
  // `tofu-contracts`' `route_registry::ROUTES` table, which nothing in the
  // authority's own code reaches. So `own` is the honest default and `closure`
  // stays available for an investigation.
  const literalScope = options.scope === "closure" ? "closure" : "own";
  const failures = [];
  const binaries = [];

  for (const artifact of measured) {
    if (artifact.kind !== "file") continue;
    const record = {
      role: artifact.role,
      path: artifact.path,
      sha256: artifact.sha256,
      size: artifact.size,
      literals: [],
      literalStatus: "not-checksummed",
      sourceFingerprint: null,
    };
    if (!artifact.sha256) {
      record.literalStatus = "artifact-missing";
      failures.push({
        reason: REASON.ARTIFACT_MISSING,
        role: artifact.role,
        path: artifact.path,
        sha256: "",
        detail: `${artifact.path} is not on disk, so nothing can prove what its bytes are`,
      });
      binaries.push(record);
      continue;
    }
    const closure = closureForRole(plan, artifact, workspace);
    record.binary = closure.binary;
    record.package = closure.packageName;
    record.closure = closure.dirs;
    record.literalScope = literalScope;
    const deriveDirs = literalScope === "closure" ? closure.dirs : closure.ownDirs;
    if (!closure.mapped) {
      if (workspace.present) {
        // The plan names a binary whose source this checkout does not contain:
        // nothing can bind those bytes, so say so and fail rather than record an
        // empty check as a pass.
        record.literalStatus = "unmapped";
        failures.push({
          reason: REASON.UNMAPPED_BINARY,
          role: artifact.role,
          path: artifact.path,
          sha256: artifact.sha256,
          detail:
            `this checkout's workspace has no package '${closure.packageName || closure.binary}' for ${artifact.path}, `
            + `so no source binds those bytes to ${revision.slice(0, 12)}`,
        });
        binaries.push(record);
        continue;
      }
      // No workspace at all (a fixture project): there is no source to bind, and
      // the status records that instead of passing the check off as done.
      record.literalStatus = "not-applicable";
      if (closure.binary === FINGERPRINT_BINARY) {
        record.sourceFingerprint = sourceFingerprint(project, artifact.file);
        if (record.sourceFingerprint.status === "mismatch" || record.sourceFingerprint.status === "unavailable") {
          failures.push({
            reason: record.sourceFingerprint.status === "mismatch"
              ? REASON.FINGERPRINT_MISMATCH
              : REASON.FINGERPRINT_UNAVAILABLE,
            role: artifact.role,
            path: artifact.path,
            sha256: artifact.sha256,
            detail: record.sourceFingerprint.detail,
          });
        }
      }
      binaries.push(record);
      continue;
    }
    const bytes = fileCache.inspect(artifact.file).bytes || Buffer.alloc(0);
    if (closure.binary === FINGERPRINT_BINARY) {
      record.sourceFingerprint = sourceFingerprint(project, artifact.file);
      if (record.sourceFingerprint.status === "mismatch" || record.sourceFingerprint.status === "unavailable") {
        failures.push({
          reason: record.sourceFingerprint.status === "mismatch"
            ? REASON.FINGERPRINT_MISMATCH
            : REASON.FINGERPRINT_UNAVAILABLE,
          role: artifact.role,
          path: artifact.path,
          sha256: artifact.sha256,
          detail: record.sourceFingerprint.detail,
        });
      }
    }
    const fingerprintByteBound = Boolean(
      record.sourceFingerprint
      && record.sourceFingerprint.status === "match"
      && typeof record.sourceFingerprint.embedded === "string"
      && /^[0-9a-f]{64}$/.test(record.sourceFingerprint.embedded)
      && bytes.includes(Buffer.from(record.sourceFingerprint.embedded, "utf8"))
    );
    const derived = derive(deriveDirs);
    record.derivedFrom = deriveDirs;
    record.literalsScannedRevisions = derived.scannedRevisions;
    if (derived.literals.length === 0) {
      record.literalStatus = "insufficient-literals";
      failures.push({
        reason: REASON.INSUFFICIENT_LITERALS,
        role: artifact.role,
        path: artifact.path,
        sha256: artifact.sha256,
        detail:
          `no distinctive literal could be derived from ${derived.scannedRevisions} revision(s) of `
          + `[${deriveDirs.join(", ")}] for ${closure.binary}: this build cannot prove its bytes belong to ${revision.slice(0, 12)}`,
      });
    } else {
      let presentCount = 0;
      const missingCandidates = [];
      for (const candidate of derived.literals) {
        const present = bytes.includes(Buffer.from(candidate.literal, "utf8"));
        record.literals.push({ ...candidate, present });
        if (present) {
          presentCount += 1;
        } else {
          missingCandidates.push(candidate);
        }
      }
      if (missingCandidates.length === 0) {
        record.literalStatus = "present";
      } else if (fingerprintByteBound && presentCount > 0) {
        // `tofu-manager` is a dual lib+bin crate whose library exports CLI-only
        // functions (`native_engine::prepare_managed_engine`) that `--gc-sections`
        // strips from the `tofu-manager` binary. When the binary embeds the exact
        // 64-hex SHA-256 source-fingerprint over every file in `packages/tofu-manager`
        // AND at least one active runtime literal is present, dead-stripped lib
        // symbols are not stale bytes.
        record.literalStatus = "fingerprint-verified";
      } else {
        for (const candidate of missingCandidates) {
          failures.push({
            reason: REASON.LITERAL_ABSENT,
            role: artifact.role,
            path: artifact.path,
            sha256: artifact.sha256,
            literal: candidate.literal,
            literalRevision: candidate.revision,
            literalFile: candidate.file,
            detail:
              `the literal "${candidate.literal}" was introduced by ${candidate.revision.slice(0, 12)} in `
              + `${candidate.file} and does not appear in the bytes of ${artifact.path} (sha256 ${artifact.sha256.slice(0, 12)}): `
              + `these bytes are not the compilation of ${revision.slice(0, 12)}`,
          });
        }
        record.literalStatus = "absent";
      }
    }
    binaries.push(record);
  }

  return {
    schema: SCHEMA,
    // Did the checkout this receipt describes contain workspace sources at all?
    // The publish gate needs the distinction to tell "nothing to check" from
    // "the check found no source and would otherwise pass silently".
    workspacePresent: workspace.present,
    sourceRevision: revision,
    verifiedAt: new Date().toISOString().replace(/\.\d+Z$/, "Z"),
    verified: failures.length === 0 && binaries.length > 0,
    literalTarget: LITERAL_TARGET,
    binaries,
    failures,
  };
}

// ── is an on-disk artifact covered by a verified receipt? ───────────────────
function listReceipts(receiptsDir) {
  let names = [];
  try {
    names = fs.readdirSync(receiptsDir);
  } catch {
    return [];
  }
  return names
    .filter((name) => /^build-.*\.json$/.test(name))
    .map((name) => path.join(receiptsDir, name))
    .sort();
}

function readReceipt(file) {
  const text = readText(file);
  if (text === null) return null;
  try {
    const document = JSON.parse(text);
    return document && typeof document === "object" && !Array.isArray(document) ? document : null;
  } catch {
    return null;
  }
}

function coverage(options) {
  const project = String(options.project || "");
  const plan = options.plan || {};
  const revision = String(options.revision || "").trim().toLowerCase();
  const receiptsDir = options.receiptsDir || path.join(project, "data", "releases");
  const receipts = listReceipts(receiptsDir)
    .map((file) => ({ file, document: readReceipt(file) }))
    .filter((entry) => entry.document);
  const fileCache = createFileReadCache();
  const measured = measureArtifacts(project, plan, { ...options, fileCache });
  const roles = [];
  const failures = [];

  for (const artifact of measured) {
    if (artifact.kind !== "file") continue;
    const role = { role: artifact.role, path: artifact.path, sha256: artifact.sha256, receipt: "", verified: false };
    if (!artifact.sha256) {
      role.reason = REASON.ARTIFACT_MISSING;
      failures.push({ reason: REASON.ARTIFACT_MISSING, role: artifact.role, path: artifact.path, sha256: "", detail: `${artifact.path} is not on disk` });
      roles.push(role);
      continue;
    }
    const candidates = receipts
      .filter((entry) => {
        const document = entry.document;
        if (String(document.schema || "") !== RECEIPT_SCHEMA) return false;
        if (document.verified !== true) return false;
        if (document.sourceMovedDuringBuild !== false) return false;
        if (String(document.sourceRevision || "").trim().toLowerCase() !== revision) return false;
        const artifacts = Array.isArray(document.artifacts) ? document.artifacts : [];
        return artifacts.some(
          (entryArtifact) =>
            String(entryArtifact.role || "") === artifact.role &&
            String(entryArtifact.sha256 || "").trim().toLowerCase() === artifact.sha256,
        );
      })
      .sort((left, right) => String(right.document.finishedAt || "").localeCompare(String(left.document.finishedAt || "")));
    if (candidates.length === 0) {
      // Name the near miss, so "no receipt" is actionable instead of mysterious:
      // a receipt that describes this sha256 but is unverified, or one that is
      // verified but describes another tree, are very different stories.
      const describing = receipts.filter((entry) => {
        const artifacts = Array.isArray(entry.document.artifacts) ? entry.document.artifacts : [];
        return artifacts.some(
          (entryArtifact) =>
            String(entryArtifact.role || "") === artifact.role &&
            String(entryArtifact.sha256 || "").trim().toLowerCase() === artifact.sha256,
        );
      });
      let detail;
      if (describing.length === 0) {
        role.reason = REASON.NO_RECEIPT;
        detail = `no build receipt in ${receiptsDir} covers ${artifact.path} with sha256 ${artifact.sha256.slice(0, 12)}`;
      } else {
        const near = describing[0];
        const reasons = [];
        if (near.document.verified !== true) reasons.push(`it records verified=${JSON.stringify(near.document.verified)}`);
        if (near.document.sourceMovedDuringBuild !== false) reasons.push("it records that the tree moved while it compiled");
        if (String(near.document.sourceRevision || "").trim().toLowerCase() !== revision) {
          reasons.push(`it names source revision ${String(near.document.sourceRevision || "").slice(0, 12)} and this tree is ${revision.slice(0, 12)}`);
        }
        role.reason = REASON.RECEIPT_NOT_VERIFIED;
        detail = `${artifact.path} (sha256 ${artifact.sha256.slice(0, 12)}) is described by ${path.basename(near.file)} but that receipt does not bind it to this tree: ${reasons.join("; ")}`;
      }
      failures.push({ reason: role.reason, role: artifact.role, path: artifact.path, sha256: artifact.sha256, detail });
      roles.push(role);
      continue;
    }
    const covering = candidates[0];
    // The receipt's literals are re-checked against the bytes that are on disk
    // right now: a receipt covers a sha256, and this is the proof that the file
    // really has it AND that the tree's own literals are in it.
    const bytes = fileCache.inspect(artifact.file).bytes || Buffer.alloc(0);
    const recorded = Array.isArray(covering.document.verification && covering.document.verification.binaries)
      ? covering.document.verification.binaries.find((entry) => String(entry.role) === artifact.role)
      : null;
    const literals = recorded && Array.isArray(recorded.literals) ? recorded.literals : [];
    const absent = literals.filter((entry) => !bytes.includes(Buffer.from(String(entry.literal || ""), "utf8")));
    if (absent.length) {
      role.reason = REASON.LITERAL_ABSENT;
      failures.push({
        reason: REASON.LITERAL_ABSENT,
        role: artifact.role,
        path: artifact.path,
        sha256: artifact.sha256,
        literal: String(absent[0].literal || ""),
        detail:
          `${path.basename(covering.file)} records the literal "${String(absent[0].literal || "")}" for ${artifact.path}, and it is not in the bytes`,
      });
      roles.push(role);
      continue;
    }
    role.receipt = covering.file;
    role.verified = true;
    role.literals = literals.length;
    roles.push(role);
  }

  const literalsChecked = roles.reduce((total, role) => total + (Number(role.literals) || 0), 0);
  const covered = failures.length === 0 && roles.length > 0;
  return {
    schema: "tofu.build-coverage/v1",
    sourceRevision: revision,
    receiptsDir,
    covered,
    literalsChecked,
    roles,
    failures,
    // One sentence for the caller's refusal: the deploy prints it verbatim, so the
    // operator reads WHICH binary and WHY rather than "no receipt".
    detail: covered
      ? `${roles.length} artifact(s) covered by verified receipts (${literalsChecked} literal(s) re-checked against the bytes)`
      : failures.map((failure) => failure.detail).join(" | "),
  };
}

// ── CLI ────────────────────────────────────────────────────────────────────
function parseArgv(argv) {
  const options = { command: argv[0] || "", rest: {} };
  for (let index = 1; index < argv.length; index += 1) {
    const argument = argv[index];
    if (!argument.startsWith("--")) continue;
    const key = argument.slice(2).replace(/^([a-z0-9-]*)$/, "$1");
    const value = argv[index + 1] && !argv[index + 1].startsWith("--") ? argv[++index] : "true";
    options.rest[key] = value;
  }
  return options;
}

function planFromOptions(rest) {
  if (rest["plan-json"]) {
    try {
      return JSON.parse(rest["plan-json"]);
    } catch (error) {
      process.stderr.write(`release_build_verify: --plan-json is not JSON: ${error.message}\n`);
      return null;
    }
  }
  if (rest["plan-file"]) {
    const text = readText(rest["plan-file"]);
    if (text === null) {
      process.stderr.write(`release_build_verify: cannot read --plan-file ${rest["plan-file"]}\n`);
      return null;
    }
    try {
      return JSON.parse(text);
    } catch (error) {
      process.stderr.write(`release_build_verify: --plan-file is not JSON: ${error.message}\n`);
      return null;
    }
  }
  process.stderr.write("release_build_verify: --plan-json or --plan-file is required\n");
  return null;
}

function restrictRoles(plan, rolesOption) {
  if (!rolesOption || rolesOption === "true") return plan;
  const wanted = new Set(String(rolesOption).split(",").map((value) => value.trim()).filter((value) => value));
  return { ...plan, artifacts: (plan.artifacts || []).filter((entry) => wanted.has(entry.role)) };
}

function main() {
  const parsed = parseArgv(process.argv.slice(2));
  const rest = parsed.rest;
  const project = String(rest.project || process.cwd());
  const rawPlan = planFromOptions(rest);
  if (!rawPlan) {
    process.exitCode = 2;
    return;
  }
  const plan = restrictRoles(rawPlan, rest.roles);
  const targetDir = rest["target-dir"] || "";
  const revision = String(rest.revision || "").trim().toLowerCase();
  if (!/^[0-9a-f]{40}$/.test(revision)) {
    process.stderr.write(`release_build_verify: --revision must be a full 40-hex revision (got '${revision}')\n`);
    process.exitCode = 2;
    return;
  }

  // Never call `process.exit(...)` immediately after `process.stdout.write(...)`:
  // piped stdout is asynchronous in Node.js, so payloads >8KB can be truncated
  // before the stream flushes. Setting `process.exitCode` and returning lets
  // Node drain stdout/stderr completely before exiting.
  if (parsed.command === "verify") {
    const verification = verifyArtifacts({ project, plan, revision, targetDir, scope: rest.scope });
    process.stdout.write(`${JSON.stringify(verification, null, 2)}\n`);
    process.exitCode = verification.verified ? 0 : 7;
    return;
  }
  if (parsed.command === "coverage") {
    const result = coverage({ project, plan, revision, targetDir, receiptsDir: rest.receipts || "" });
    process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
    process.exitCode = result.covered ? 0 : 33;
    return;
  }
  if (parsed.command === "derive") {
    const workspace = loadWorkspace(project);
    const derive = literalDeriver(project, revision);
    const out = {};
    for (const artifact of plan.artifacts || []) {
      if ((artifact.kind || "file") !== "file") continue;
      const closure = closureForRole(plan, artifact, workspace);
      const deriveDirs = (rest.scope === "closure" ? closure.dirs : closure.ownDirs);
      out[artifact.role] = {
        binary: closure.binary,
        package: closure.packageName,
        closure: closure.dirs,
        derivedFrom: deriveDirs,
        ...derive(deriveDirs),
      };
    }
    process.stdout.write(`${JSON.stringify(out, null, 2)}\n`);
    process.exitCode = 0;
    return;
  }
  process.stderr.write(
    "usage: release_build_verify.cjs verify|coverage|derive --project DIR --plan-json J --revision REV [--target-dir DIR] [--roles a,b]\n",
  );
  process.exitCode = 2;
}

module.exports = {
  SCHEMA,
  RECEIPT_SCHEMA,
  REASON,
  LITERAL_TARGET,
  loadWorkspace,
  binariesFromPlan,
  closureForRole,
  deriveRoleLiterals,
  verifyArtifacts,
  coverage,
  sourceFingerprint,
  measureArtifacts,
  isNativeBinary,
  resolveArtifact,
};

if (require.main === module) main();
