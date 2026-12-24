#!/usr/bin/env node
/**
 * Static frontend anti-freeze and responsiveness invariant gate.
 *
 * Permanently blocks regressions of the P0/P1/P2 root causes of main-thread
 * freezes, layout cascades, V8 OOMs, and reconnect storms:
 *  1. No subtree `:has()` selectors on `.chat-container`, `.chat-inner`,
 *     `.message`, `.conversation-turn`, or `[data-prn]` in application styles.
 *  2. No blanket `content-visibility: visible` overriding off-screen `.message`
 *     turns (only `.cv-off` or `[data-tctx-in-view="true"]` may lift it).
 *  3. No `subtree: true` `MutationObserver` on `.chat-container` / `.chat-inner`
 *     in `info-rail.js`.
 *  4. Complete i18n coverage across all locales for every `conversationBar.*`
 *     telemetry key used by `context-meter.ts`.
 *  5. Bounded loop guard in `world/layout.ts` (`fitOffice` never uses an
 *     unbounded `while (!fits(...))` halving loop).
 *  6. Equal-jitter minimum floor in `push.js` reconnect backoff (never raw
 *     `Math.random() * baseDelay` with 0ms floor).
 *  7. No zero-delay `schedule(0)` spin inside `devices/relay.ts` loop `finally`.
 *  8. No un-snapshotted live-`Set` iteration over listener/handler/callback
 *     collections in `frontend/src/` (must snapshot via `[...set]` or
 *     `Array.from(set)` so re-subscribing listeners cannot infinite-loop).
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const failures = [];

function rel(filePath) {
  return path.relative(ROOT, filePath).split(path.sep).join('/');
}

function stripCssComments(source) {
  return source.replace(/\/\*[\s\S]*?\*\//g, '');
}

function checkCssInvariants() {
  const stylesDir = path.join(ROOT, 'frontend/src/styles/application');
  const files = fs.readdirSync(stylesDir)
    .filter((name) => name.endsWith('.css'))
    .sort()
    .map((name) => path.join(stylesDir, name));

  const forbiddenHasPatterns = [
    { re: /\.chat-container(?:\.[A-Za-z0-9_-]+|\[[^\]]*\])*(?::not\()?:has\(/, label: '.chat-container subtree :has()' },
    { re: /\.chat-inner(?:\.[A-Za-z0-9_-]+|\[[^\]]*\])*(?::not\()?:has\((?!\s*>\s*\.welcome\s*\))/, label: '.chat-inner subtree :has()' },
    { re: /\.message(?:\.[A-Za-z0-9_-]+|\[[^\]]*\])*(?::not\()?:has\(/, label: '.message subtree :has()' },
    { re: /\.conversation-turn(?:\.[A-Za-z0-9_-]+|\[[^\]]*\])*(?::not\()?:has\(/, label: '.conversation-turn subtree :has()' },
    { re: /\[data-prn\](?:\.[A-Za-z0-9_-]+|\[[^\]]*\])*(?::not\()?:has\(/, label: '[data-prn] subtree :has()' },
  ];

  // Extract selector + declaration blocks cleanly (handling nested @container/@media).
  const ruleRe = /([^{}@]+)\{([^{}]+)\}/g;

  for (const file of files) {
    const raw = fs.readFileSync(file, 'utf8');
    const clean = stripCssComments(raw);

    for (const { re, label } of forbiddenHasPatterns) {
      if (re.test(clean)) {
        failures.push(`${rel(file)}: forbidden ${label} selector (use O(1) explicit data-attribute instead)`);
      }
    }

    let match;
    while ((match = ruleRe.exec(clean)) !== null) {
      const selector = match[1].trim();
      const body = match[2];
      if (!/content-visibility\s*:\s*visible\b/i.test(body)) continue;
      // Split comma-separated selectors and inspect any targeting `.message` turns.
      for (const part of selector.split(',')) {
        const s = part.trim();
        if (!/(?:^|[\s>+~])\.message(?=$|[:.\[\s>+~])/.test(s)) continue;
        // Skip rules targeting descendants inside `.message` (e.g., `.message .foo`).
        if (/\.message\S*\s+/.test(s)) continue;
        const allowed = s.includes('.cv-off')
          || s.includes('[data-tctx-in-view="true"]')
          || s.includes('.streaming')
          || s.includes('[data-turn-status="running"]');
        if (!allowed) {
          failures.push(
            `${rel(file)}: blanket \`content-visibility: visible\` on off-screen .message selector \`${s}\``,
          );
        }
      }
    }
  }
}

function checkInfoRailObserverInvariant() {
  const infoRailPath = path.join(ROOT, 'frontend/src/runtime/sections/info-rail.js');
  const source = fs.readFileSync(infoRailPath, 'utf8');
  if (/new\s+MutationObserver\b/.test(source) && /subtree\s*:\s*true/.test(source)) {
    failures.push(
      `${rel(infoRailPath)}: subtree MutationObserver on .chat-container is forbidden; use ResizeObserver + IntersectionObserver + explicit scheduleRailTracks()`,
    );
  }
}

function checkConversationBarI18nInvariant() {
  const meterPath = path.join(ROOT, 'frontend/src/features/conversation-bar/context-meter.ts');
  const meterSrc = fs.readFileSync(meterPath, 'utf8');
  const keys = new Set();
  for (const m of meterSrc.matchAll(/conversationBar\.([A-Za-z0-9_]+)/g)) {
    keys.add(`conversationBar.${m[1]}`);
  }
  const extraBlock = meterSrc.match(/extraTelemetryDefs[\s\S]*?\]\s*as\s*const/);
  if (extraBlock) {
    for (const m of extraBlock[0].matchAll(/key:\s*'([A-Za-z0-9_]+)'/g)) {
      keys.add(`conversationBar.${m[1]}`);
    }
  }
  const localesDir = path.join(ROOT, 'frontend/src/i18n/locales');
  const localeFiles = fs.readdirSync(localesDir).filter((f) => f.endsWith('.json')).sort();
  for (const localeFile of localeFiles) {
    const data = JSON.parse(fs.readFileSync(path.join(localesDir, localeFile), 'utf8'));
    for (const key of keys) {
      if (typeof data[key] !== 'string' || !data[key].trim()) {
        failures.push(`frontend/src/i18n/locales/${localeFile}: missing required key "${key}"`);
      }
    }
  }
}

function checkWorldLayoutInvariant() {
  const layoutPath = path.join(ROOT, 'frontend/src/features/world/layout.ts');
  const source = fs.readFileSync(layoutPath, 'utf8');
  if (/while\s*\(\s*!fits\s*\(/.test(source)) {
    failures.push(`${rel(layoutPath)}: unbounded \`while (!fits(...))\` loop in fitOffice risks infinite loop / V8 OOM`);
  }
  if (!/MIN_READABLE_SCALE/.test(source)) {
    failures.push(`${rel(layoutPath)}: fitOffice must enforce a positive MIN_READABLE_SCALE lower bound`);
  }
}

function checkPushBackoffInvariant() {
  const pushPath = path.join(ROOT, 'frontend/src/runtime/sections/push.js');
  const source = fs.readFileSync(pushPath, 'utf8');
  if (/=\s*Math\.random\(\)\s*\*\s*baseDelay/.test(source)) {
    failures.push(`${rel(pushPath)}: zero-floor reconnect backoff \`Math.random() * baseDelay\` is forbidden; use equal jitter with a positive lower bound`);
  }
}

function checkRelaySpinInvariant() {
  const relayPath = path.join(ROOT, 'frontend/src/features/devices/relay.ts');
  const source = fs.readFileSync(relayPath, 'utf8');
  const loopMatch = source.match(/async function loop[\s\S]*?^}/m);
  if (loopMatch && /finally\s*\{[\s\S]*?schedule\s*\(\s*0\s*\)/.test(loopMatch[0])) {
    failures.push(`${rel(relayPath)}: zero-delay \`schedule(0)\` in relay loop finally causes busy spin on error`);
  }
}

function walkFrontendSourceFiles(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walkFrontendSourceFiles(full, out);
    } else if (
      /\.(ts|js|mjs)$/.test(entry.name)
      && !/\.test\.|\.generated\.js$|^app-runtime\.js$/.test(entry.name)
    ) {
      out.push(full);
    }
  }
  return out;
}

function checkLiveSetListenerIterationInvariant() {
  const files = walkFrontendSourceFiles(path.join(ROOT, 'frontend/src'));
  const callbackNameRe = /(listener|subscriber|handler|callback|observer|hinted)/i;
  for (const file of files) {
    const source = fs.readFileSync(file, 'utf8');
    const candidateSets = new Set();
    for (const m of source.matchAll(/\b(?:const|let|var)\s+([A-Za-z0-9_$]+)\s*(?::[^=]+)?=\s*new\s+Set\b/g)) {
      if (callbackNameRe.test(m[1])) candidateSets.add(m[1]);
    }
    for (const m of source.matchAll(/\b(?:const|let|var)\s+([A-Za-z0-9_$]*(?:handlers|Handlers|listeners|Listeners|subscribers|Subscribers))\s*=\s*[A-Za-z0-9_$.]+\.get\(/g)) {
      candidateSets.add(m[1]);
    }
    if (candidateSets.size === 0) continue;
    const lines = source.split('\n');
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      for (const name of candidateSets) {
        const directForOf = new RegExp(`for\\s*\\(\\s*(?:const|let|var)\\s+[A-Za-z0-9_$]+\\s+of\\s+${name}\\b`);
        const directForEach = new RegExp(`\\b${name}\\.forEach\\(`);
        if (directForOf.test(line) || directForEach.test(line)) {
          failures.push(
            `${rel(file)}:${i + 1}: un-snapshotted live-Set listener iteration on \`${name}\` (use \`[...${name}]\` to prevent re-subscription infinite loops)`,
          );
        }
      }
    }
  }
}

checkCssInvariants();
checkInfoRailObserverInvariant();
checkConversationBarI18nInvariant();
checkWorldLayoutInvariant();
checkPushBackoffInvariant();
checkRelaySpinInvariant();
checkLiveSetListenerIterationInvariant();

if (failures.length > 0) {
  process.stderr.write(`Frontend responsiveness invariant check FAILED (${failures.length}):\n`);
  for (const item of failures) process.stderr.write(`  - ${item}\n`);
  process.exit(1);
}

process.stdout.write('frontend responsiveness invariants verified (CSS :has/content-visibility, info-rail observer, conversationBar i18n, fitOffice bound, push backoff, relay backoff, snapshotted Set listeners)\n');
