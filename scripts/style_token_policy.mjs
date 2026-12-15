/** Authored CSS admission: token declarations, cross-file ghost-token gate,
 * and exact unchanged legacy copies.
 * Entries: styleTokenViolations, unchangedLegacyTokenCopy, ghostTokenViolations.
 * Dependencies: node:crypto and PostCSS; no filesystem, ambient project or publishing.
 */
import { createHash } from 'node:crypto';
import postcss from 'postcss';

const HEX = /#[0-9a-fA-F]{3,8}\b/;
const FUNC_COLOR = /\b(?:rgba|hsla)\(/;
const LAYOUT_PROP = /^(?:(?:margin|padding|inset)(?:-[\w-]+)?|gap|(?:row|column)-gap|top|right|bottom|left)$/;
const RAW_PX = /(?<![\w.-])[+-]?(?:[1-9][0-9]*(?:\.[0-9]+)?|0\.[0-9]*[1-9][0-9]*)px\b/;
const FRACTIONAL_SPACE_CALC = /calc\(\s*var\(--space-1\)\s*(?:\*\s*-?[0-9]*\.[0-9]+|\/\s*[0-9]+)\s*\)/;
const INVERTED_TEXT_SHADOW = /color-mix\([^)]*var\(--text-primary\)/;

export function unchangedLegacyTokenCopy(text, sha256) {
  if (sha256 === undefined) return false;
  if (typeof sha256 !== 'string' || !/^[0-9a-f]{64}$/.test(sha256)) {
    throw new Error('legacyTokenSha256 must be a lowercase SHA-256 digest');
  }
  return createHash('sha256').update(text).digest('hex') === sha256;
}

export function styleTokenViolations(text, relativePath, options = {}) {
  const violations = [], source = postcss.parse(text, { from: relativePath });
  source.walkDecls(declaration => {
    const at = `${relativePath}:${declaration.source.start.line}`;
    const value = declaration.value;
    if (!options.allowColor && HEX.test(value)) violations.push(`${at} hex color: ${declaration.toString()}`);
    if (!options.allowColor && FUNC_COLOR.test(value)) violations.push(`${at} functional color: ${declaration.toString()}`);
    if (LAYOUT_PROP.test(declaration.prop) && RAW_PX.test(value)) {
      violations.push(`${at} raw px in layout property: ${declaration.toString()}`);
    }
    if (FRACTIONAL_SPACE_CALC.test(value)) {
      violations.push(`${at} fractional calc(var(--space-1) ...) bypass (use --space-*-5 tokens): ${declaration.toString()}`);
    }
    if (declaration.prop === 'box-shadow' && INVERTED_TEXT_SHADOW.test(value)) {
      violations.push(`${at} inverted dark-mode box-shadow via --text-primary (use --shadow-{card,popover,modal}): ${declaration.toString()}`);
    }
  });
  if (options.themeAgnostic) source.walkRules(rule => {
    if (rule.selector.includes('[data-theme')) {
      violations.push(`${relativePath}:${rule.source.start.line} [data-theme] selector in theme-agnostic kit: ${rule.selector}`);
    }
  });
  return violations;
}

function extractFallbacklessVarRefs(value) {
  const refs = [];
  let cursor = 0;
  while ((cursor = value.indexOf('var(', cursor)) !== -1) {
    let depth = 0;
    let end = cursor + 3;
    let commaAtDepth1 = -1;
    for (; end < value.length; end++) {
      const ch = value[end];
      if (ch === '(') depth++;
      else if (ch === ')') {
        depth--;
        if (depth === 0) break;
      } else if (ch === ',' && depth === 1 && commaAtDepth1 === -1) {
        commaAtDepth1 = end;
      }
    }
    if (depth === 0 && commaAtDepth1 === -1) {
      const name = value.slice(cursor + 4, end).trim();
      if (/^--[\w-]+$/.test(name)) refs.push(name);
    }
    cursor += 4;
  }
  return refs;
}

/** Reject fallback-less var(--name) references that are never declared in any
 * authored CSS file and are not in the explicit runtime-written allowlist. */
export function ghostTokenViolations(sources, options = {}) {
  const allowedDynamic = options.allowedDynamic instanceof Set
    ? options.allowedDynamic
    : new Set(options.allowedDynamic ?? []);
  const allowedPrefixes = options.allowedDynamicPrefixes ?? [];
  const defined = new Set();
  const parsed = sources.map(({ path, text }) => {
    const ast = postcss.parse(text, { from: path });
    ast.walkDecls(declaration => {
      if (declaration.prop.startsWith('--')) defined.add(declaration.prop);
    });
    return { path, ast };
  });
  const violations = [];
  for (const { path, ast } of parsed) {
    ast.walkDecls(declaration => {
      for (const name of extractFallbacklessVarRefs(declaration.value)) {
        if (defined.has(name) || allowedDynamic.has(name)) continue;
        if (allowedPrefixes.some(prefix => name.startsWith(prefix))) continue;
        const at = `${path}:${declaration.source.start.line}`;
        violations.push(`${at} undefined custom property (no fallback): ${name} in ${declaration.toString()}`);
      }
    });
  }
  return violations;
}
