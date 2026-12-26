#!/usr/bin/env node
/**
 * Chassis anti-regression guardrails & monotonic ratchet gate (pure Node, zero Python).
 *
 * Enforces three hard invariants across the unified Rust workspace:
 *   1. Production Mutex/RwLock/Condvar poison-panic guard (strict monotonic ratchet;
 *      zero new `.lock()/.read()/.write()/.wait_timeout().unwrap()/.expect()` allowed).
 *   2. Per-crate production `.unwrap()` baseline ratchet (strictly non-increasing).
 *   3. Production panic-family macro baseline ratchet (`panic!(` / `unreachable!(` /
 *      `todo!(` / `unimplemented!(`; strictly non-increasing, failures name the exact
 *      regressed `file:line`).
 *   4. `contracts/resource_policy_v1.json` class coverage (Principle 3: only
 *      `unlimited` | `fixed` | `retention`) + zero tracked Python files regression gate.
 *
 * Usage:
 *   node scripts/check_chassis_guardrails.mjs [--root DIR] [--baseline PATH] [--write-baseline] [--json]
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const BASELINE_FORMAT = "tofu.chassis-guardrails/v1";
export const DEFAULT_BASELINE_REL = "docs/chassis_guardrails_baseline.json";
export const DEFAULT_FILE_LINE_CAP = 2000;
const MINIFIED_JSON_BYTE_LIMIT = 4096;
const MINIFIED_JSON_MIN_LINES = 5;
const VALID_RESOURCE_CLASSES = new Set(["unlimited", "fixed", "retention"]);

const EXCLUDED_DIR_NAMES = new Set([
  "tests",
  "benches",
  "examples",
  "target",
  "vendor",
  "node_modules",
  ".git",
]);

export function isTargetBuildDir(name) {
  return name === "target" || /^target[-_]/.test(name);
}

export const isTargetDirName = isTargetBuildDir;

function isExcludedDirName(name) {
  return EXCLUDED_DIR_NAMES.has(name) || isTargetBuildDir(name);
}

export function isProductionRustFile(relPosixPath) {
  if (!relPosixPath.endsWith(".rs")) return false;
  if (relPosixPath.startsWith("packages/tofu-engine-e2e/")) return false;
  const segments = relPosixPath.split("/");
  for (let i = 0; i < segments.length - 1; i += 1) {
    if (isExcludedDirName(segments[i])) return false;
  }
  const base = segments[segments.length - 1];
  if (
    base === "build.rs" ||
    base === "tests.rs" ||
    base === "test_support.rs" ||
    base === "test_helpers.rs" ||
    base === "fixtures.rs" ||
    base.startsWith("tests_") ||
    base.startsWith("test_") ||
    base.endsWith("_tests.rs") ||
    base.endsWith("_test.rs") ||
    base.endsWith("_test_support.rs") ||
    base.endsWith("_test_helpers.rs") ||
    base.startsWith("generated_") ||
    base.endsWith("_generated.rs")
  ) {
    return false;
  }
  return segments.includes("src");
}

function maskCommentsOnly(source) {
  const n = source.length;
  const out = new Array(n);
  let i = 0;
  while (i < n) {
    const ch = source[i];
    const next = i + 1 < n ? source[i + 1] : "";
    if (ch === "/" && next === "/") {
      while (i < n && source[i] !== "\n") {
        out[i] = " ";
        i += 1;
      }
      continue;
    }
    if (ch === "/" && next === "*") {
      let depth = 1;
      out[i] = " ";
      out[i + 1] = " ";
      i += 2;
      while (i < n && depth > 0) {
        if (source[i] === "/" && source[i + 1] === "*") {
          depth += 1;
          out[i] = " ";
          out[i + 1] = " ";
          i += 2;
        } else if (source[i] === "*" && source[i + 1] === "/") {
          depth -= 1;
          out[i] = " ";
          out[i + 1] = " ";
          i += 2;
        } else {
          out[i] = source[i] === "\n" ? "\n" : " ";
          i += 1;
        }
      }
      continue;
    }
    out[i] = ch;
    i += 1;
  }
  return out.join("");
}

const CFG_FALSE = 0;
const CFG_TRUE = 1;
const CFG_UNKNOWN = 2;

function evalCfgExprInProduction(compactExpr) {
  let pos = 0;
  const len = compactExpr.length;

  function parseExpr() {
    if (compactExpr.startsWith("not(", pos)) {
      pos += 4;
      const inner = parseExpr();
      if (inner === null || pos >= len || compactExpr[pos] !== ")") return null;
      pos += 1;
      if (inner === CFG_FALSE) return CFG_TRUE;
      if (inner === CFG_TRUE) return CFG_FALSE;
      return CFG_UNKNOWN;
    }
    if (compactExpr.startsWith("all(", pos) || compactExpr.startsWith("any(", pos)) {
      const isAll = compactExpr[pos + 1] === "l";
      pos += 4;
      const args = [];
      while (pos < len && compactExpr[pos] !== ")") {
        const arg = parseExpr();
        if (arg === null) return null;
        args.push(arg);
        if (pos < len && compactExpr[pos] === ",") {
          pos += 1;
        } else {
          break;
        }
      }
      if (pos >= len || compactExpr[pos] !== ")") return null;
      pos += 1;
      if (isAll) {
        if (args.includes(CFG_FALSE)) return CFG_FALSE;
        if (args.every((v) => v === CFG_TRUE)) return CFG_TRUE;
        return CFG_UNKNOWN;
      }
      if (args.includes(CFG_TRUE)) return CFG_TRUE;
      if (args.every((v) => v === CFG_FALSE)) return CFG_FALSE;
      return CFG_UNKNOWN;
    }

    const start = pos;
    let inString = false;
    while (pos < len) {
      const ch = compactExpr[pos];
      if (inString) {
        if (ch === "\\" && pos + 1 < len) {
          pos += 2;
          continue;
        }
        if (ch === '"') inString = false;
        pos += 1;
        continue;
      }
      if (ch === '"') {
        inString = true;
        pos += 1;
        continue;
      }
      if (ch === "," || ch === ")") break;
      pos += 1;
    }
    if (pos === start) return null;
    const atom = compactExpr.slice(start, pos);
    return atom === "test" ? CFG_FALSE : CFG_UNKNOWN;
  }

  const value = parseExpr();
  if (value === null || pos !== len) return null;
  return value;
}

export function isCfgTestAttributeBody(attrBody) {
  const compact = attrBody.replace(/\s+/g, "");
  if (!compact.startsWith("cfg(") || !compact.endsWith(")")) {
    return false;
  }
  const inner = compact.slice(4, -1);
  return evalCfgExprInProduction(inner) === CFG_FALSE;
}

/**
 * Identify out-of-line Rust source files within a crate's `src/` tree that are
 * referenced exclusively by `#[cfg(test)]` / `#[cfg(all(..., test, ...))]`
 * module declarations (including `#[path = "..."]`), never by a non-test `mod`.
 */
export function findCfgTestOnlyModuleFiles(root, crateSrcRelFiles) {
  const fileSet = new Set(crateSrcRelFiles);
  const cfgTestTargets = new Set();
  const nonTestTargets = new Set();
  const modDeclRe =
    /((?:#\[[^\]]*\]\s*)*)(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*;/g;

  for (const relPath of crateSrcRelFiles) {
    if (!relPath.endsWith(".rs")) continue;
    const raw = fs.readFileSync(path.join(root, relPath), "utf8");
    const noComments = maskCommentsOnly(raw);
    const dir = path.posix.dirname(relPath);
    const stem = path.posix.basename(relPath, ".rs");

    for (const match of noComments.matchAll(modDeclRe)) {
      const attrsText = match[1] ?? "";
      const modName = match[2];
      let hasCfgTest = false;
      let explicitPath = null;
      for (const attr of attrsText.matchAll(/#\[([^\]]*)\]/g)) {
        const body = attr[1];
        if (isCfgTestAttributeBody(body)) {
          hasCfgTest = true;
        }
        const pathMatch = body.match(/^\s*path\s*=\s*"([^"]+)"\s*$/);
        if (pathMatch) {
          explicitPath = pathMatch[1];
        }
      }

      const candidates = [];
      if (explicitPath) {
        candidates.push(path.posix.normalize(path.posix.join(dir, explicitPath)));
      } else if (stem === "lib" || stem === "main" || stem === "mod") {
        candidates.push(path.posix.normalize(path.posix.join(dir, `${modName}.rs`)));
        candidates.push(path.posix.normalize(path.posix.join(dir, modName, "mod.rs")));
      } else {
        candidates.push(path.posix.normalize(path.posix.join(dir, stem, `${modName}.rs`)));
        candidates.push(path.posix.normalize(path.posix.join(dir, stem, modName, "mod.rs")));
      }

      for (const candidate of candidates) {
        if (!fileSet.has(candidate)) continue;
        if (hasCfgTest) {
          cfgTestTargets.add(candidate);
        } else {
          nonTestTargets.add(candidate);
        }
      }
    }
  }

  const excluded = new Set();
  for (const relPath of cfgTestTargets) {
    if (!nonTestTargets.has(relPath)) {
      excluded.add(relPath);
    }
  }
  return excluded;
}

function isIdentChar(ch) {
  return (
    (ch >= "a" && ch <= "z") ||
    (ch >= "A" && ch <= "Z") ||
    (ch >= "0" && ch <= "9") ||
    ch === "_"
  );
}

/**
 * Strip comments, string/raw-string/char literals, and `#[cfg(test)]` /
 * `#[cfg(all(..., test, ...))]` / `#[test]` / `#[tokio::test]` items while
 * preserving exact 1-based line numbers by replacing stripped content with
 * spaces (retaining newlines).
 */
export function stripNonProductionRust(source) {
  const n = source.length;
  // Pass 1: mask comments & string/char literals with spaces (preserving \n),
  // keeping raw source indices 1:1.
  const masked = new Array(n);
  let i = 0;
  while (i < n) {
    const ch = source[i];
    const next = i + 1 < n ? source[i + 1] : "";

    // Line comment
    if (ch === "/" && next === "/") {
      while (i < n && source[i] !== "\n") {
        masked[i] = " ";
        i += 1;
      }
      continue;
    }

    // Nested block comment
    if (ch === "/" && next === "*") {
      let depth = 1;
      masked[i] = " ";
      masked[i + 1] = " ";
      i += 2;
      while (i < n && depth > 0) {
        if (source[i] === "/" && source[i + 1] === "*") {
          depth += 1;
          masked[i] = " ";
          masked[i + 1] = " ";
          i += 2;
        } else if (source[i] === "*" && source[i + 1] === "/") {
          depth -= 1;
          masked[i] = " ";
          masked[i + 1] = " ";
          i += 2;
        } else {
          masked[i] = source[i] === "\n" ? "\n" : " ";
          i += 1;
        }
      }
      continue;
    }

    // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
    if (
      (ch === "r" || ((ch === "b" || ch === "c") && next === "r")) &&
      (i === 0 || !isIdentChar(source[i - 1]))
    ) {
      let j = ch === "r" ? i + 1 : i + 2;
      let hashes = 0;
      while (j < n && source[j] === "#") {
        hashes += 1;
        j += 1;
      }
      if (j < n && source[j] === '"') {
        for (let k = i; k <= j; k += 1) masked[k] = " ";
        i = j + 1;
        while (i < n) {
          if (source[i] === '"') {
            let match = true;
            for (let h = 0; h < hashes; h += 1) {
              if (source[i + 1 + h] !== "#") {
                match = false;
                break;
              }
            }
            if (match) {
              for (let k = 0; k <= hashes; k += 1) masked[i + k] = " ";
              i += hashes + 1;
              break;
            }
          }
          masked[i] = source[i] === "\n" ? "\n" : " ";
          i += 1;
        }
        continue;
      }
    }

    // Standard / byte string literal
    if (ch === '"') {
      masked[i] = " ";
      i += 1;
      while (i < n) {
        if (source[i] === "\\") {
          masked[i] = " ";
          if (i + 1 < n) {
            masked[i + 1] = source[i + 1] === "\n" ? "\n" : " ";
          }
          i += 2;
          continue;
        }
        if (source[i] === '"') {
          masked[i] = " ";
          i += 1;
          break;
        }
        masked[i] = source[i] === "\n" ? "\n" : " ";
        i += 1;
      }
      continue;
    }

    // Char literal vs lifetime: `'x'`, `'\''`, `'\\'`, `'\n'`, `'\x7f'`, `'\u{...}'`
    if (ch === "'") {
      if (i + 3 < n && source[i + 1] === "\\" && source[i + 2] !== "\n") {
        let j = i + 3;
        while (j < n && source[j] !== "'" && source[j] !== "\n") j += 1;
        if (j < n && source[j] === "'") {
          for (let k = i; k <= j; k += 1) masked[k] = " ";
          i = j + 1;
          continue;
        }
      } else if (i + 2 < n && source[i + 1] !== "'" && source[i + 1] !== "\n") {
        const cp = source.codePointAt(i + 1);
        const charLen = cp !== undefined && cp > 0xffff ? 2 : 1;
        if (i + 1 + charLen < n && source[i + 1 + charLen] === "'") {
          for (let k = i; k <= i + 1 + charLen; k += 1) masked[k] = " ";
          i += 2 + charLen;
          continue;
        }
      }
    }

    masked[i] = ch;
    i += 1;
  }

  // Pass 2: mask out items annotated with test-only `#[cfg(...)]`,
  // `#![cfg(...)]`, `#[test]`, or `#[tokio::test...]`.
  const code = masked.join("");
  const out = masked.slice();
  const isTestAttr = (attrBody) => {
    const compact = attrBody.replace(/\s+/g, "");
    if (compact === "test" || compact.endsWith("::test") || compact.includes("::test(")) {
      return true;
    }
    return isCfgTestAttributeBody(attrBody);
  };

  const BLOCK_OR_SEMI_ITEM_KEYWORDS = new Set([
    "fn",
    "struct",
    "enum",
    "union",
    "trait",
    "impl",
    "mod",
    "macro_rules",
  ]);
  const SEMI_ITEM_KEYWORDS = new Set(["use", "static", "type", "let", "crate"]);
  const CONTINUATION_PUNCT = new Set([".", "?", "+", "-", "*", "/", "%", "&", "|", "^", "=", "!", ":"]);

  function readIdentAt(pos) {
    let p = pos;
    while (p < n && /\s/.test(code[p])) p += 1;
    const start = p;
    if (p < n && ((code[p] >= "a" && code[p] <= "z") || (code[p] >= "A" && code[p] <= "Z") || code[p] === "_")) {
      p += 1;
      while (p < n && isIdentChar(code[p])) p += 1;
    }
    return { word: code.slice(start, p), start, end: p };
  }

  function classifyAnnotatedConstruct(startPos) {
    let p = startPos;
    let sawConst = false;
    let sawExtern = false;
    while (p < n) {
      const tok = readIdentAt(p);
      if (!tok.word) break;
      if (tok.word === "pub") {
        p = tok.end;
        let q = p;
        while (q < n && /\s/.test(code[q])) q += 1;
        if (q < n && code[q] === "(") {
          let d = 1;
          q += 1;
          while (q < n && d > 0) {
            if (code[q] === "(") d += 1;
            else if (code[q] === ")") d -= 1;
            q += 1;
          }
          p = q;
        }
        continue;
      }
      if (tok.word === "default" || tok.word === "async" || tok.word === "unsafe") {
        p = tok.end;
        continue;
      }
      if (tok.word === "const") {
        sawConst = true;
        p = tok.end;
        continue;
      }
      if (tok.word === "extern") {
        sawExtern = true;
        p = tok.end;
        continue;
      }
      if (BLOCK_OR_SEMI_ITEM_KEYWORDS.has(tok.word)) {
        return "block_or_semi_item";
      }
      if (SEMI_ITEM_KEYWORDS.has(tok.word) || sawConst) {
        return "semi_item";
      }
      return "comma_or_block_member";
    }
    if (sawExtern) {
      let q = p;
      while (q < n && /\s/.test(code[q])) q += 1;
      if (q < n && code[q] === "{") return "block_or_semi_item";
    }
    if (sawConst) return "semi_item";
    return "comma_or_block_member";
  }

  let idx = 0;
  while (idx < n) {
    // Inner attribute `#![...]` applies to the remainder of its enclosing block (or file).
    if (code[idx] === "#" && code[idx + 1] === "!" && code[idx + 2] === "[") {
      const attrStart = idx;
      let j = idx + 3;
      let bracketDepth = 1;
      while (j < n && bracketDepth > 0) {
        if (code[j] === "[") bracketDepth += 1;
        else if (code[j] === "]") bracketDepth -= 1;
        j += 1;
      }
      const attrBody = code.slice(attrStart + 3, j - 1);
      if (isTestAttr(attrBody)) {
        let end = j;
        let braceDepth = 0;
        while (end < n) {
          if (code[end] === "{") braceDepth += 1;
          else if (code[end] === "}") {
            if (braceDepth === 0) break;
            braceDepth -= 1;
          }
          end += 1;
        }
        for (let m = attrStart; m < end; m += 1) {
          if (out[m] !== "\n") out[m] = " ";
        }
        idx = end;
        continue;
      }
      idx = j;
      continue;
    }

    if (code[idx] === "#" && code[idx + 1] === "[") {
      const attrStart = idx;
      let j = idx + 2;
      let bracketDepth = 1;
      while (j < n && bracketDepth > 0) {
        if (code[j] === "[") bracketDepth += 1;
        else if (code[j] === "]") bracketDepth -= 1;
        j += 1;
      }
      const attrBody = code.slice(attrStart + 2, j - 1);
      if (isTestAttr(attrBody)) {
        // Consume any subsequent stacked attributes `#[...]` before the annotated item.
        let k = j;
        while (k < n) {
          while (k < n && /\s/.test(code[k])) k += 1;
          if (code[k] === "#" && code[k + 1] === "[") {
            let d = 1;
            k += 2;
            while (k < n && d > 0) {
              if (code[k] === "[") d += 1;
              else if (code[k] === "]") d -= 1;
              k += 1;
            }
          } else {
            break;
          }
        }
        const kind = classifyAnnotatedConstruct(k);
        let parenDepth = 0;
        let bracketD = 0;
        let braceDepth = 0;
        let angleDepth = 0;
        let end = k;

        if (kind === "block_or_semi_item") {
          while (end < n) {
            const c = code[end];
            if (c === "(") parenDepth += 1;
            else if (c === ")" && parenDepth > 0) parenDepth -= 1;
            else if (c === "[") bracketD += 1;
            else if (c === "]" && bracketD > 0) bracketD -= 1;
            else if (c === ";" && parenDepth === 0 && bracketD === 0) {
              end += 1;
              break;
            } else if (c === "{" && parenDepth === 0 && bracketD === 0) {
              let bd = 1;
              end += 1;
              while (end < n && bd > 0) {
                if (code[end] === "{") bd += 1;
                else if (code[end] === "}") bd -= 1;
                end += 1;
              }
              break;
            } else if (c === "}" && parenDepth === 0 && bracketD === 0) {
              break;
            }
            end += 1;
          }
        } else if (kind === "semi_item") {
          while (end < n) {
            const c = code[end];
            if (c === "(") parenDepth += 1;
            else if (c === ")") {
              if (parenDepth > 0) parenDepth -= 1;
              else if (bracketD === 0 && braceDepth === 0) break;
            } else if (c === "[") bracketD += 1;
            else if (c === "]") {
              if (bracketD > 0) bracketD -= 1;
              else if (parenDepth === 0 && braceDepth === 0) break;
            } else if (c === "{") braceDepth += 1;
            else if (c === "}") {
              if (braceDepth > 0) braceDepth -= 1;
              else if (parenDepth === 0 && bracketD === 0) break;
            } else if (c === ";" && parenDepth === 0 && bracketD === 0 && braceDepth === 0) {
              end += 1;
              break;
            }
            end += 1;
          }
        } else {
          // Struct field / initializer / enum variant / match arm / expression.
          while (end < n) {
            const c = code[end];
            if (c === "(") parenDepth += 1;
            else if (c === ")") {
              if (parenDepth > 0) parenDepth -= 1;
              else if (bracketD === 0 && braceDepth === 0) break;
            } else if (c === "[") bracketD += 1;
            else if (c === "]") {
              if (bracketD > 0) bracketD -= 1;
              else if (parenDepth === 0 && braceDepth === 0) break;
            } else if (c === "{") {
              braceDepth += 1;
            } else if (c === "}") {
              if (braceDepth > 0) {
                braceDepth -= 1;
                if (braceDepth === 0 && parenDepth === 0 && bracketD === 0 && angleDepth === 0) {
                  let p = end + 1;
                  while (p < n && /\s/.test(code[p])) p += 1;
                  if (p < n && (code[p] === "," || code[p] === ";")) {
                    end = p + 1;
                    break;
                  }
                  const nextTok = readIdentAt(p);
                  if (nextTok.word === "else") {
                    end += 1;
                    continue;
                  }
                  if (p < n && CONTINUATION_PUNCT.has(code[p])) {
                    end += 1;
                    continue;
                  }
                  end += 1;
                  break;
                }
              } else if (parenDepth === 0 && bracketD === 0) {
                // Enclosing `}` (e.g. final struct field without trailing comma): stop before it.
                break;
              }
            } else if (
              c === "<" &&
              parenDepth === 0 &&
              bracketD === 0 &&
              braceDepth === 0 &&
              end > 0 &&
              (isIdentChar(code[end - 1]) ||
                (end >= 2 && code[end - 2] === ":" && code[end - 1] === ":")) &&
              code[end + 1] !== "=" &&
              code[end + 1] !== "<"
            ) {
              angleDepth += 1;
            } else if (
              c === ">" &&
              angleDepth > 0 &&
              parenDepth === 0 &&
              bracketD === 0 &&
              braceDepth === 0 &&
              (end === 0 || (code[end - 1] !== "-" && code[end - 1] !== "="))
            ) {
              angleDepth -= 1;
            } else if (
              c === "," &&
              parenDepth === 0 &&
              bracketD === 0 &&
              braceDepth === 0 &&
              angleDepth === 0
            ) {
              end += 1;
              break;
            } else if (c === ";" && parenDepth === 0 && bracketD === 0 && braceDepth === 0) {
              end += 1;
              break;
            }
            end += 1;
          }
        }

        for (let m = attrStart; m < end; m += 1) {
          if (out[m] !== "\n") out[m] = " ";
        }
        idx = end;
        continue;
      }
      idx = j;
      continue;
    }
    idx += 1;
  }

  return out.join("");
}

function indexToLine(text, index) {
  let line = 1;
  for (let i = 0; i < index; i += 1) {
    if (text[i] === "\n") line += 1;
  }
  return line;
}

/**
 * Scan one Rust source file's production code for:
 *  - `lockPoison`: `.lock()/.read()/.write()/.wait(...)/.wait_timeout(...)/.wait_while(...)/.wait_timeout_while(...).unwrap()/.expect(`
 *  - `unwraps`: `.unwrap()`
 *  - `panicMacros`: `panic!` / `unreachable!` / `todo!` / `unimplemented!` with `(`, `[`, or `{`
 */
export function scanRustSource(source, relPath) {
  const prod = stripNonProductionRust(source);
  const lockPoison = [];
  const unwraps = [];
  const panicMacros = [];

  const lockCallStartRe =
    /\.\s*(?:(lock|read|write)\s*\(\s*\)|(wait|wait_timeout|wait_while|wait_timeout_while)\s*\()/g;
  const followPanicRe = /^\s*\.\s*(unwrap|expect)\s*\(/;
  for (const match of prod.matchAll(lockCallStartRe)) {
    const method = match[1] ?? match[2];
    let afterArgs = (match.index ?? 0) + match[0].length;
    if (match[2] !== undefined) {
      let depth = 1;
      while (afterArgs < prod.length && depth > 0) {
        if (prod[afterArgs] === "(") depth += 1;
        else if (prod[afterArgs] === ")") depth -= 1;
        afterArgs += 1;
      }
      if (depth !== 0) continue;
    }
    const follow = followPanicRe.exec(prod.slice(afterArgs));
    if (!follow) continue;
    const line = indexToLine(prod, match.index ?? 0);
    lockPoison.push({
      file: relPath,
      line,
      method,
      panicOp: follow[1],
    });
  }

  const unwrapRe = /\.\s*unwrap\s*\(\s*\)/g;
  for (const match of prod.matchAll(unwrapRe)) {
    const line = indexToLine(prod, match.index ?? 0);
    unwraps.push({
      file: relPath,
      line,
    });
  }

  const panicMacroRe = /\b(panic|unreachable|todo|unimplemented)\s*!\s*[(\[{]/g;
  for (const match of prod.matchAll(panicMacroRe)) {
    const line = indexToLine(prod, match.index ?? 0);
    panicMacros.push({
      file: relPath,
      line,
      macro: match[1],
    });
  }

  return { lockPoison, unwraps, panicMacros };
}

function listWorkspaceCrates(root) {
  const cargoTomlPath = path.join(root, "Cargo.toml");
  const text = fs.readFileSync(cargoTomlPath, "utf8");
  const crates = [];
  let inWorkspace = false;
  let inMembers = false;
  for (const rawLine of text.split("\n")) {
    const line = rawLine.trim();
    if (line.startsWith("[")) {
      inWorkspace = line === "[workspace]";
      inMembers = false;
      continue;
    }
    if (inWorkspace && line.startsWith("members")) {
      inMembers = true;
    }
    if (inMembers) {
      for (const m of line.matchAll(/"([^"]+)"/g)) {
        const rel = m[1].trim();
        if (!rel) continue;
        const manifestPath = path.join(root, rel, "Cargo.toml");
        if (!fs.existsSync(manifestPath)) continue;
        const manifest = fs.readFileSync(manifestPath, "utf8");
        const nameMatch = manifest.match(/^\s*name\s*=\s*"([^"]+)"/m);
        if (nameMatch) {
          crates.push({ name: nameMatch[1], relPath: rel });
        }
      }
      if (line.includes("]")) inMembers = false;
    }
  }
  crates.sort((a, b) => a.name.localeCompare(b.name));
  return crates;
}

function walkFiles(dir, root, out = []) {
  if (!fs.existsSync(dir)) return out;
  const entries = fs.readdirSync(dir, { withFileTypes: true });
  entries.sort((a, b) => a.name.localeCompare(b.name));
  for (const entry of entries) {
    if (entry.isSymbolicLink()) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (isExcludedDirName(entry.name)) continue;
      walkFiles(full, root, out);
    } else if (entry.isFile()) {
      out.push(path.relative(root, full).replace(/\\/g, "/"));
    }
  }
  return out;
}

function listFilesUnder(root, relDirs) {
  const normalizedDirs = relDirs
    .map((d) => d.replace(/\\/g, "/").replace(/\/+$/, ""))
    .filter((d) => d.length > 0 && fs.existsSync(path.join(root, d)));
  if (normalizedDirs.length === 0) return [];

  if (fs.existsSync(path.join(root, ".git"))) {
    try {
      const stdout = execFileSync(
        "git",
        [
          "-C",
          root,
          "ls-files",
          "-z",
          "--cached",
          "--others",
          "--exclude-standard",
          "--",
          ...normalizedDirs,
        ],
        {
          encoding: "utf8",
          maxBuffer: 64 * 1024 * 1024,
          stdio: ["ignore", "pipe", "pipe"],
        },
      );
      const out = [];
      const seen = new Set();
      for (const rawPath of stdout.split("\0")) {
        if (!rawPath) continue;
        const relPath = rawPath.replace(/\\/g, "/");
        if (seen.has(relPath)) continue;
        seen.add(relPath);
        const segments = relPath.split("/");
        let excluded = false;
        for (let i = 0; i < segments.length - 1; i += 1) {
          if (isExcludedDirName(segments[i])) {
            excluded = true;
            break;
          }
        }
        if (excluded) continue;
        const full = path.join(root, relPath);
        let st;
        try {
          st = fs.lstatSync(full);
        } catch {
          continue;
        }
        if (st.isSymbolicLink() || !st.isFile()) continue;
        out.push(relPath);
      }
      out.sort((a, b) => a.localeCompare(b));
      return out;
    } catch {
      // Fall through to filesystem walk.
    }
  }

  const out = [];
  for (const relDir of normalizedDirs) {
    walkFiles(path.join(root, relDir), root, out);
  }
  out.sort((a, b) => a.localeCompare(b));
  return out;
}

function findPythonFiles(root) {
  // Prefer git ls-files when inside a Git checkout so untracked local trees
  // (like gitignored promo/ or scratch) are never miscounted; fall back to
  // filesystem walk for synthetic unit-test fixtures.
  if (fs.existsSync(path.join(root, ".git"))) {
    try {
      const stdout = execFileSync(
        "git",
        ["-C", root, "ls-files", "--", "*.py", "*.pyc", "*.pyo"],
        { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
      );
      return stdout
        .split("\n")
        .map((s) => s.trim())
        .filter(Boolean);
    } catch {
      // Fall through to filesystem walk.
    }
  }
  const found = [];
  const walk = (dir) => {
    if (!fs.existsSync(dir)) return;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      if (entry.isSymbolicLink()) continue;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (
          entry.name === ".git" ||
          entry.name === "node_modules" ||
          isTargetDirName(entry.name) ||
          entry.name === "data" ||
          entry.name === "promo" ||
          entry.name === "codex"
        ) {
          continue;
        }
        walk(full);
      } else if (/\.(py|pyc|pyo)$/i.test(entry.name)) {
        found.push(path.relative(root, full).replace(/\\/g, "/"));
      }
    }
  };
  walk(root);
  found.sort();
  return found;
}

export function validateResourcePolicy(root) {
  const errors = [];
  const policyPath = path.join(root, "contracts/resource_policy_v1.json");
  if (!fs.existsSync(policyPath)) {
    return ["missing contracts/resource_policy_v1.json"];
  }
  let doc;
  try {
    doc = JSON.parse(fs.readFileSync(policyPath, "utf8"));
  } catch (err) {
    return [`contracts/resource_policy_v1.json invalid JSON: ${err.message}`];
  }
  if (doc.contract_version !== "tofu.resource-policy/v1") {
    errors.push(
      `contracts/resource_policy_v1.json contract_version must be "tofu.resource-policy/v1"`,
    );
  }
  if (!VALID_RESOURCE_CLASSES.has(doc.process_priority?.class)) {
    errors.push(
      `contracts/resource_policy_v1.json process_priority.class invalid: ${doc.process_priority?.class}`,
    );
  }
  if (doc.runtime_parallelism?.class !== "unlimited") {
    errors.push(
      `contracts/resource_policy_v1.json runtime_parallelism.class must be "unlimited" (Principle 3)`,
    );
  }
  const settings = doc.launch_settings;
  if (!settings || typeof settings !== "object" || Array.isArray(settings)) {
    errors.push("contracts/resource_policy_v1.json missing launch_settings object");
  } else {
    const keys = Object.keys(settings);
    if (keys.length === 0) {
      errors.push("contracts/resource_policy_v1.json launch_settings must not be empty");
    }
    for (const key of keys) {
      const spec = settings[key];
      if (!spec || typeof spec !== "object") {
        errors.push(`launch_settings.${key} must be an object`);
        continue;
      }
      if (!VALID_RESOURCE_CLASSES.has(spec.class)) {
        errors.push(
          `launch_settings.${key}.class must be one of unlimited|fixed|retention (got ${JSON.stringify(spec.class)})`,
        );
      }
      if (typeof spec.policy_owner !== "string" || spec.policy_owner.trim().length === 0) {
        errors.push(`launch_settings.${key} missing non-empty policy_owner`);
      }
      if (
        !spec.defaults ||
        typeof spec.defaults !== "object" ||
        spec.defaults.personal === undefined ||
        spec.defaults.distributed === undefined
      ) {
        errors.push(`launch_settings.${key} must declare personal and distributed defaults`);
      }
    }
  }

  const rsPolicyPath = path.join(root, "packages/tofu-manager/src/resource_policy.rs");
  if (fs.existsSync(rsPolicyPath)) {
    const rsText = fs.readFileSync(rsPolicyPath, "utf8");
    if (!rsText.includes("contracts/resource_policy_v1.json")) {
      errors.push(
        "packages/tofu-manager/src/resource_policy.rs must embed contracts/resource_policy_v1.json as single source of truth",
      );
    }
  }
  return errors;
}

const HANDWRITTEN_CODE_EXTS = new Set([".rs", ".ts", ".tsx", ".js", ".mjs"]);
const HANDWRITTEN_SCAN_ROOTS = ["packages", "plugins", "frontend/src", "scripts"];

export function isHandwrittenSizeTrackedFile(relPosixPath) {
  const ext = path.posix.extname(relPosixPath);
  if (!HANDWRITTEN_CODE_EXTS.has(ext)) return false;
  if (
    !HANDWRITTEN_SCAN_ROOTS.some(
      (prefix) => relPosixPath === prefix || relPosixPath.startsWith(`${prefix}/`),
    )
  ) {
    return false;
  }
  const segments = relPosixPath.split("/");
  for (let i = 0; i < segments.length - 1; i += 1) {
    const seg = segments[i];
    if (
      isTargetBuildDir(seg) ||
      seg === "node_modules" ||
      seg === "vendor" ||
      seg === ".git" ||
      seg === "fixtures"
    ) {
      return false;
    }
  }
  const base = segments[segments.length - 1];
  if (
    base === "app-runtime.js" ||
    base === "unicode_tables.rs" ||
    base === "unicode_re_tables.rs" ||
    base.startsWith("generated_") ||
    base.endsWith("_generated.rs") ||
    base.includes(".generated.")
  ) {
    return false;
  }
  return true;
}

export function measureOversizedFiles(root, lineCap = DEFAULT_FILE_LINE_CAP) {
  const oversized = {};
  const files = listFilesUnder(root, HANDWRITTEN_SCAN_ROOTS);
  for (const relPath of files) {
    if (!isHandwrittenSizeTrackedFile(relPath)) continue;
    const buf = fs.readFileSync(path.join(root, relPath));
    let lines = 0;
    for (let i = 0; i < buf.length; i += 1) {
      if (buf[i] === 0x0a) lines += 1;
    }
    if (buf.length > 0 && buf[buf.length - 1] !== 0x0a) lines += 1;
    if (lines > lineCap) {
      oversized[relPath] = lines;
    }
  }
  const sorted = {};
  for (const file of Object.keys(oversized).sort()) {
    sorted[file] = oversized[file];
  }
  return sorted;
}

export function validateReadableJsonRegistries(root) {
  const errors = [];
  const files = listFilesUnder(root, ["packages", "plugins", "contracts"]);
  for (const relPath of files) {
    if (!relPath.endsWith(".json")) continue;
    const segments = relPath.split("/");
    if (
      segments.slice(0, -1).some(
        (seg) =>
          isTargetBuildDir(seg) ||
          ["fixtures", "generated", "node_modules", "vendor", ".git"].includes(seg),
      )
    ) {
      continue;
    }
    const stat = fs.statSync(path.join(root, relPath));
    if (stat.size <= MINIFIED_JSON_BYTE_LIMIT) continue;
    const buf = fs.readFileSync(path.join(root, relPath));
    let lines = 1;
    for (let i = 0; i < buf.length; i += 1) {
      if (buf[i] === 0x0a) lines += 1;
    }
    if (lines < MINIFIED_JSON_MIN_LINES) {
      errors.push(
        `[readable-json-registry] ${relPath} is ${stat.size} bytes on ${lines} line(s); pretty-print tracked JSON registries (> ${MINIFIED_JSON_BYTE_LIMIT} bytes) so LLMs can read and diff them cleanly`,
      );
    }
  }
  return errors;
}

export function measureWorkspace(root) {
  const crates = listWorkspaceCrates(root);
  const unwrapCounts = {};
  const lockPoisonCounts = {};
  const panicMacroCounts = {};
  const unwrapLocations = {};
  const lockPoisonLocations = {};
  const panicMacroLocations = {};
  const panicMacroFileCounts = {};

  const crateSrcRelDirs = crates.map((crate) => path.posix.join(crate.relPath, "src"));
  const allTrackedCrateSrcFiles = listFilesUnder(root, crateSrcRelDirs);
  const filesByCrate = new Map(crates.map((crate) => [crate.name, []]));
  // Match longest prefix first so nested crates (if any) map deterministically.
  const cratesByPrefix = [...crates]
    .map((crate) => ({
      name: crate.name,
      prefix: `${path.posix.join(crate.relPath, "src")}/`,
    }))
    .sort((a, b) => b.prefix.length - a.prefix.length);
  for (const relPath of allTrackedCrateSrcFiles) {
    for (const entry of cratesByPrefix) {
      if (relPath.startsWith(entry.prefix)) {
        filesByCrate.get(entry.name).push(relPath);
        break;
      }
    }
  }

  for (const crate of crates) {
    const allSrcFiles = filesByCrate.get(crate.name) ?? [];
    const cfgTestOnlyFiles = findCfgTestOnlyModuleFiles(root, allSrcFiles);
    const files = allSrcFiles.filter(
      (relPath) => isProductionRustFile(relPath) && !cfgTestOnlyFiles.has(relPath),
    );
    let unwrapTotal = 0;
    let lockTotal = 0;
    let panicMacroTotal = 0;
    const crateUnwraps = [];
    const crateLocks = [];
    const cratePanicMacros = [];
    for (const relPath of files) {
      const source = fs.readFileSync(path.join(root, relPath), "utf8");
      const { lockPoison, unwraps, panicMacros } = scanRustSource(source, relPath);
      unwrapTotal += unwraps.length;
      lockTotal += lockPoison.length;
      panicMacroTotal += panicMacros.length;
      crateUnwraps.push(...unwraps);
      crateLocks.push(...lockPoison);
      cratePanicMacros.push(...panicMacros);
      if (panicMacros.length > 0) {
        panicMacroFileCounts[relPath] = panicMacros.length;
      }
    }
    unwrapCounts[crate.name] = unwrapTotal;
    lockPoisonCounts[crate.name] = lockTotal;
    panicMacroCounts[crate.name] = panicMacroTotal;
    unwrapLocations[crate.name] = crateUnwraps;
    lockPoisonLocations[crate.name] = crateLocks;
    panicMacroLocations[crate.name] = cratePanicMacros;
  }

  const sortedPanicMacroFileCounts = {};
  for (const file of Object.keys(panicMacroFileCounts).sort()) {
    sortedPanicMacroFileCounts[file] = panicMacroFileCounts[file];
  }
  const oversizedFiles = measureOversizedFiles(root, DEFAULT_FILE_LINE_CAP);

  return {
    crates: crates.map((c) => c.name),
    unwrapCounts,
    lockPoisonCounts,
    panicMacroCounts,
    unwrapLocations,
    lockPoisonLocations,
    panicMacroLocations,
    panicMacroFileCounts: sortedPanicMacroFileCounts,
    oversizedFiles,
  };
}

export function evaluateGuardrails(root, baselinePath) {
  const measured = measureWorkspace(root);
  const errors = [];
  const tightenHints = [];

  if (!fs.existsSync(baselinePath)) {
    errors.push(
      `baseline file missing at ${path.relative(root, baselinePath)}; run: make guardrails-baseline`,
    );
  } else {
    let baseline;
    try {
      baseline = JSON.parse(fs.readFileSync(baselinePath, "utf8"));
    } catch (err) {
      errors.push(`invalid baseline JSON: ${err.message}`);
      baseline = null;
    }
    if (baseline) {
      if (baseline.format !== BASELINE_FORMAT) {
        errors.push(`baseline format must be ${BASELINE_FORMAT}`);
      }
      const baseLocks = baseline.lockPoison ?? {};
      const baseUnwraps = baseline.unwrapCounts ?? {};
      const basePanicMacros = baseline.panicMacros ?? {};
      const basePanicMacroFiles = baseline.panicMacroFiles ?? {};
      const hasFileSizeRatchet =
        baseline.oversizedFiles !== undefined && baseline.oversizedFiles !== null;
      const baseOversizedFiles = baseline.oversizedFiles ?? {};
      const lineCap = Number.isInteger(baseline.fileSizeLineCap)
        ? baseline.fileSizeLineCap
        : DEFAULT_FILE_LINE_CAP;

      for (const crateName of measured.crates) {
        const curLock = measured.lockPoisonCounts[crateName] ?? 0;
        const maxLock = baseLocks[crateName] ?? 0;
        if (curLock > maxLock) {
          const sample = (measured.lockPoisonLocations[crateName] ?? [])
            .slice(0, 10)
            .map((loc) => `  - ${loc.file}:${loc.line} (.${loc.method}().${loc.panicOp}())`)
            .join("\n");
          errors.push(
            `[lock-poison regression] crate \`${crateName}\` has ${curLock} production lock/condvar unwrap/expect(s) (baseline ceiling: ${maxLock}). Return a typed error / propagate lock poisoning on mutable state machines (only recover via \`.unwrap_or_else(|p| p.into_inner())\` when invariants are demonstrably preserved after a panic):\n${sample}`,
          );
        } else if (curLock < maxLock) {
          tightenHints.push(
            `lockPoison.${crateName}: ${maxLock} -> ${curLock}`,
          );
        }

        const curUnwrap = measured.unwrapCounts[crateName] ?? 0;
        const maxUnwrap = baseUnwraps[crateName] ?? 0;
        if (curUnwrap > maxUnwrap) {
          const sample = (measured.unwrapLocations[crateName] ?? [])
            .slice(0, 10)
            .map((loc) => `  - ${loc.file}:${loc.line}`)
            .join("\n");
          errors.push(
            `[unwrap-ratchet regression] crate \`${crateName}\` has ${curUnwrap} production \`.unwrap()\` call(s) (baseline ceiling: ${maxUnwrap}):\n${sample}`,
          );
        } else if (curUnwrap < maxUnwrap) {
          tightenHints.push(
            `unwrapCounts.${crateName}: ${maxUnwrap} -> ${curUnwrap}`,
          );
        }

        const curPanicMacro = measured.panicMacroCounts[crateName] ?? 0;
        const maxPanicMacro = basePanicMacros[crateName] ?? 0;
        if (curPanicMacro > maxPanicMacro) {
          const locations = measured.panicMacroLocations[crateName] ?? [];
          const currentByFile = new Map();
          for (const loc of locations) {
            currentByFile.set(loc.file, (currentByFile.get(loc.file) ?? 0) + 1);
          }
          const regressedFiles = [...currentByFile.entries()]
            .filter(([file, count]) => count > (basePanicMacroFiles[file] ?? 0))
            .map(([file]) => file)
            .sort();
          const regressedSet = new Set(regressedFiles);
          const selected = regressedFiles.length > 0
            ? locations.filter((loc) => regressedSet.has(loc.file))
            : locations;
          const sample = selected
            .slice(0, 20)
            .map((loc) => `  - ${loc.file}:${loc.line} (${loc.macro}!())`)
            .join("\n");
          const fileScope =
            regressedFiles.length > 0
              ? `in regressed file(s): ${regressedFiles.join(", ")}`
              : "across production source";
          errors.push(
            `[panic-macro regression] crate \`${crateName}\` has ${curPanicMacro} production panic-family macro invocation(s) (panic!/unreachable!/todo!/unimplemented!, baseline ceiling: ${maxPanicMacro}), ${fileScope}. Replace with a typed error or explicit handling:\n${sample}`,
          );
        } else if (curPanicMacro < maxPanicMacro) {
          tightenHints.push(
            `panicMacros.${crateName}: ${maxPanicMacro} -> ${curPanicMacro}`,
          );
        }
      }

      if (hasFileSizeRatchet) {
        const currentOversized =
          lineCap === DEFAULT_FILE_LINE_CAP
            ? measured.oversizedFiles
            : measureOversizedFiles(root, lineCap);
        for (const [file, lines] of Object.entries(currentOversized)) {
          const ceiling = baseOversizedFiles[file];
          if (ceiling === undefined) {
            errors.push(
              `[file-size ratchet] new/grown hand-written file \`${file}\` has ${lines} lines (cap: ${lineCap}). Decompose into domain-named submodules instead of growing a monolith.`,
            );
          } else if (lines > ceiling) {
            errors.push(
              `[file-size ratchet] \`${file}\` grew ${ceiling} -> ${lines} lines (baseline ceiling: ${ceiling}). Split by domain module or extract inline tests instead of inflating this file.`,
            );
          } else if (lines < ceiling) {
            tightenHints.push(`oversizedFiles.${file}: ${ceiling} -> ${lines}`);
          }
        }
        for (const file of Object.keys(baseOversizedFiles)) {
          if (currentOversized[file] === undefined) {
            tightenHints.push(`oversizedFiles.${file}: ${baseOversizedFiles[file]} -> <=${lineCap}`);
          }
        }
      }
    }
  }

  errors.push(...validateResourcePolicy(root));
  errors.push(...validateReadableJsonRegistries(root));

  const pyFiles = findPythonFiles(root);
  if (pyFiles.length > 0) {
    errors.push(
      `[zero-python regression] found ${pyFiles.length} tracked Python file(s) in Rust-only repo:\n` +
        pyFiles.slice(0, 10).map((f) => `  - ${f}`).join("\n"),
    );
  }

  return {
    ok: errors.length === 0,
    cratesScanned: measured.crates.length,
    totalProductionUnwraps: Object.values(measured.unwrapCounts).reduce((a, b) => a + b, 0),
    totalProductionLockPoison: Object.values(measured.lockPoisonCounts).reduce((a, b) => a + b, 0),
    totalProductionPanicMacros: Object.values(measured.panicMacroCounts).reduce((a, b) => a + b, 0),
    pythonFiles: pyFiles.length,
    errors,
    tightenHints,
    measured,
  };
}

export function writeBaseline(root, baselinePath) {
  const measured = measureWorkspace(root);
  const payload = {
    format: BASELINE_FORMAT,
    note: "Monotonic non-increasing production panic and file-size ratchet generated by `make guardrails-baseline`. Counts may only decrease; never raise ceilings without owner review.",
    lockPoison: measured.lockPoisonCounts,
    unwrapCounts: measured.unwrapCounts,
    panicMacros: measured.panicMacroCounts,
    panicMacroFiles: measured.panicMacroFileCounts,
    fileSizeLineCap: DEFAULT_FILE_LINE_CAP,
    oversizedFiles: measured.oversizedFiles,
  };
  fs.mkdirSync(path.dirname(baselinePath), { recursive: true });
  fs.writeFileSync(baselinePath, `${JSON.stringify(payload, null, 2)}\n`, "utf8");
  return payload;
}

function main() {
  const args = process.argv.slice(2);
  let root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
  let baselineOverride = null;
  let writeMode = false;
  let jsonMode = false;

  for (let i = 0; i < args.length; i += 1) {
    const arg = args[i];
    if (arg === "--root") {
      root = path.resolve(args[++i] ?? "");
    } else if (arg === "--baseline") {
      baselineOverride = args[++i] ?? "";
    } else if (arg === "--write-baseline") {
      writeMode = true;
    } else if (arg === "--json") {
      jsonMode = true;
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage: node scripts/check_chassis_guardrails.mjs [--root DIR] [--baseline PATH] [--write-baseline] [--json]",
      );
      process.exit(0);
    } else {
      console.error(`unknown option: ${arg}`);
      process.exit(2);
    }
  }

  const baselinePath = baselineOverride
    ? path.resolve(baselineOverride)
    : path.join(root, DEFAULT_BASELINE_REL);

  if (writeMode) {
    const payload = writeBaseline(root, baselinePath);
    const totalUnwraps = Object.values(payload.unwrapCounts).reduce((a, b) => a + b, 0);
    const totalLocks = Object.values(payload.lockPoison).reduce((a, b) => a + b, 0);
    const totalPanicMacros = Object.values(payload.panicMacros).reduce((a, b) => a + b, 0);
    console.log(
      `wrote ${path.relative(root, baselinePath)} (${Object.keys(payload.unwrapCounts).length} crates, lockPoison=${totalLocks}, unwraps=${totalUnwraps}, panicMacros=${totalPanicMacros})`,
    );
    process.exit(0);
  }

  const result = evaluateGuardrails(root, baselinePath);
  if (jsonMode) {
    const { measured: _measured, ...summary } = result;
    console.log(JSON.stringify(summary, null, 2));
  } else if (result.ok) {
    console.log(
      `chassis guardrails clean: ${result.cratesScanned} crates, lockPoison=${result.totalProductionLockPoison}, unwraps=${result.totalProductionUnwraps}, panicMacros=${result.totalProductionPanicMacros}, pythonFiles=0, resourcePolicy=ok`,
    );
    for (const hint of result.tightenHints) {
      console.log(`tighten ${DEFAULT_BASELINE_REL}: ${hint}`);
    }
  } else {
    for (const err of result.errors) {
      console.error(err);
    }
  }
  process.exit(result.ok ? 0 : 1);
}

const isMain =
  process.argv[1] &&
  path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
if (isMain) {
  main();
}
