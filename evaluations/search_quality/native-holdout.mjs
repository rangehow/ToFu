import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {mkdir, readFile, writeFile} from 'node:fs/promises';
import {performance} from 'node:perf_hooks';
import {resolve} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {createInterface} from 'node:readline/promises';

const [manifestPath, baseline, candidate, outputDir] = process.argv.slice(2);
if (!outputDir) {
  throw new Error('Usage: node native-holdout.mjs MANIFEST BASELINE_HOST CANDIDATE_HOST OUTPUT_DIR');
}
const manifestBytes = await readFile(manifestPath);
const {name, cases} = JSON.parse(manifestBytes);
if (!Array.isArray(cases) || cases.length === 0 || new Set(cases.map(row => row.id)).size !== cases.length) {
  throw new Error('The cohort must contain unique case IDs');
}
const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const hosts = {baseline: resolve(baseline), candidate: resolve(candidate)};
const configDir = resolve(outputDir, 'config');
// Match the published Mwmbl free API rate in the evaluation workload.
const admissionIntervalMs = 200;
await mkdir(outputDir, {recursive: true});
await writeFile(resolve(outputDir, 'cohort.json'), manifestBytes, {flag: 'wx'});
await mkdir(configDir, {recursive: true});
await writeFile(resolve(configDir, 'server_config.json'), '{}\n');
const env = Object.fromEntries(Object.entries(process.env).filter(([name]) =>
  /^(PATH|SSL_CERT_FILE|SSL_CERT_DIR|http_proxy|https_proxy|all_proxy|no_proxy)$/i.test(name)));

function sourceMatches(value, reference) {
  try {
    const returned = new URL(value);
    const gold = new URL(reference.url);
    if (!['http:', 'https:'].includes(returned.protocol)) return false;
    const host = url => url.hostname.replace(/^www\./, '');
    const path = url => url.pathname.replace(/\/$/, '');
    if (host(returned) !== host(gold)) return false;
    if (reference.pathPattern) {
      if (!new RegExp(reference.pathPattern).test(path(returned))) return false;
    } else if (path(returned) !== path(gold)) {
      return false;
    }
    return [...gold.searchParams].every(([key, value]) => returned.searchParams.getAll(key).includes(value));
  } catch {
    return false;
  }
}

function parseReceipt(output) {
  const rows = [];
  const leads = [];
  for (const line of output.split('\n')) {
    const result = line.match(/^ +URL: (https?:\/\/\S+)$/);
    const lead = line.match(/^ +(?:Candidate URL|Candidate for follow-up): (https?:\/\/\S+)$/);
    const source = line.match(/^ +Source: (.+)$/);
    if (result) rows.push({url: result[1], source: null});
    if (lead) leads.push(lead[1]);
    if (source && rows.length) rows.at(-1).source = source[1];
  }
  return {rows, leads};
}

async function runArm(arm, round) {
  const child = spawn(hosts[arm], ['--native-network-owner', '7', '--native-network-config', configDir], {env});
  const closed = new Promise(resolve => child.once('close', (code, signal) => resolve({code, signal})));
  const done = new Map();
  let stderr = '';
  child.stderr.on('data', data => { stderr += data.toString(); });
  child.on('error', error => { stderr += error.message; });
  child.stdin.on('error', error => { stderr += error.message; });
  const reader = createInterface({input: child.stdout});
  const issuedAt = new Map();
  // Keep the executor watchdog separate from measured tool latency.
  const watchdog = setTimeout(() => child.kill('SIGKILL'), 90_000);
  const dispatch = (async () => {
    for (const [index, entry] of cases.entries()) {
      if (child.exitCode !== null || child.signalCode !== null) break;
      issuedAt.set(entry.id, performance.now());
      child.stdin.write(JSON.stringify({id: index + 1, method: 'native_web_search', params: {
        owner_user_id: 7, query: entry.query, max_results: 6, content_budget_chars: 2000,
      }}) + '\n');
      if (index + 1 < cases.length) await delay(admissionIntervalMs);
    }
  })();
  for await (const line of reader) {
    const response = JSON.parse(line);
    const entry = cases[Number(response.id) - 1];
    if (!entry || done.has(entry.id)) continue;
    const output = response.result?.output ?? '';
    const {rows, leads} = parseReceipt(output);
    const target = value => entry.sources.some(source => sourceMatches(value, source));
    const rankIndex = rows.findIndex(row => target(row.url));
    done.set(entry.id, {
      id: entry.id,
      elapsedMs: Math.round(performance.now() - issuedAt.get(entry.id)),
      responseChars: [...output].length,
      rank: rankIndex < 0 ? null : rankIndex + 1,
      leadOnly: rankIndex < 0 && leads.some(target),
      controlPassed: entry.expectNoEstablished ? rows.length === 0 : null,
      rows,
      leads,
      error: response.result?.is_error ?? Boolean(response.error),
      output,
    });
    if (done.size === cases.length) child.stdin.end();
  }
  await dispatch;
  const exit = await closed;
  clearTimeout(watchdog);
  await writeFile(resolve(outputDir, `round-${round}-${arm}.json`), JSON.stringify({
    arm, round, exit, stderr,
    cases: cases.map(entry => done.get(entry.id) ?? {id: entry.id, missing: true}),
  }, null, 2) + '\n');
  console.log(JSON.stringify({round, arm, responses: done.size, matched: [...done.values()].filter(row => row.rank).length, exit}));
}

await writeFile(resolve(outputDir, 'protocol.json'), JSON.stringify({
  name, manifestSha256: digest(manifestBytes),
  binaries: Object.fromEntries(await Promise.all(Object.entries(hosts).map(async ([name, path]) =>
    [name, {path, sha256: digest(await readFile(path))}]))),
  armOrder: [['baseline', 'candidate'], ['candidate', 'baseline']],
  transport: 'owner-bound native MCP',
  admissionIntervalMs,
  limits: {maxResults: 6, contentBudgetChars: 2000},
}, null, 2) + '\n');
for (const [round, order] of [['baseline', 'candidate'], ['candidate', 'baseline']].entries()) {
  for (const arm of order) await runArm(arm, round + 1);
}
