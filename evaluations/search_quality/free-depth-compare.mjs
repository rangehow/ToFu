#!/usr/bin/env node
// Compare recorded free-search outputs on one frozen case manifest.
//
// This is a delivery report, not a leaderboard. Each arm supplies JSONL records:
//   {"case_id":"wcag-target","output":"...","elapsed_ms":1234,"error":false,
//    "cost_usd":0,"provider":"tofu-free"}
// Facts are literal substring checks; authority hosts are discovery hints only.

import {readFile, writeFile} from 'node:fs/promises';

const args = process.argv.slice(2);
const value = flag => {
  const index = args.indexOf(flag);
  return index >= 0 ? args[index + 1] : undefined;
};
const manifestPath = value('--manifest');
const outBase = value('--out');
const arms = args
  .map((arg, index) => arg === '--arm' ? args[index + 1] : undefined)
  .filter(Boolean)
  .map(spec => {
    const [name, path] = spec.split('=', 2);
    if (!name || !path) throw new Error(`bad --arm ${spec}; use name=path`);
    return {name, path};
  });
if (!manifestPath || !outBase || arms.length === 0) {
  throw new Error('usage: free-depth-compare.mjs --manifest M --arm name=results.jsonl [--arm ...] --out report');
}

const manifest = JSON.parse(await readFile(manifestPath, 'utf8'));
if (!Array.isArray(manifest.cases) || manifest.cases.length === 0) {
  throw new Error('manifest has no cases');
}

async function loadArm(arm) {
  const rows = new Map();
  const text = await readFile(arm.path, 'utf8');
  for (const [index, line] of text.split('\n').entries()) {
    if (!line.trim()) continue;
    let record;
    try {
      record = JSON.parse(line);
    } catch {
      throw new Error(`${arm.name}:${index + 1}: invalid JSONL`);
    }
    if (!record.case_id) throw new Error(`${arm.name}:${index + 1}: missing case_id`);
    if (rows.has(record.case_id)) throw new Error(`${arm.name}: duplicate ${record.case_id}`);
    rows.set(record.case_id, record);
  }
  return rows;
}

const reports = [];
for (const arm of arms) {
  const rows = await loadArm(arm);
  const cases = [];
  for (const test of manifest.cases) {
    const record = rows.get(test.id);
    if (!record) {
      cases.push({id: test.id, missing: true, facts_present: 0, facts_total: test.facts.length, error: true});
      continue;
    }
    const output = String(record.output ?? '');
    const lower = output.toLowerCase();
    const facts = test.facts.filter(fact => lower.includes(fact.toLowerCase()));
    const hosts = (test.authority_hosts ?? []).filter(host => lower.includes(host.toLowerCase()));
    cases.push({
      id: test.id,
      elapsed_ms: Number(record.elapsed_ms ?? 0),
      chars: [...output].length,
      error: Boolean(record.error),
      facts_present: facts.length,
      facts_total: test.facts.length,
      missing_facts: test.facts.filter(fact => !facts.includes(fact)),
      authority_hosts_present: hosts,
      authority_hosts_total: (test.authority_hosts ?? []).length,
      provider: record.provider ?? null,
      cost_usd: record.cost_usd ?? null,
    });
  }
  const timed = cases.filter(row => Number.isFinite(row.elapsed_ms) && !row.missing);
  reports.push({
    arm: arm.name,
    cases,
    total_facts_present: cases.reduce((sum, row) => sum + row.facts_present, 0),
    total_facts: cases.reduce((sum, row) => sum + row.facts_total, 0),
    errors: cases.filter(row => row.error || row.missing).length,
    mean_elapsed_ms: timed.length
      ? Math.round(timed.reduce((sum, row) => sum + row.elapsed_ms, 0) / timed.length)
      : null,
    declared_cost_usd: cases.reduce((sum, row) => sum + Number(row.cost_usd ?? 0), 0),
  });
}

const report = {
  format: 'tofu.free-depth-compare/v1',
  manifest: {name: manifest.name, frozen: manifest.frozen, cases: manifest.cases.length},
  generated_at: new Date().toISOString(),
  arms: reports,
  limits: [
    'Literal facts are not semantic entailment or answer correctness.',
    'Authority-host presence is a discovery hint, never document credit.',
    'Each arm must use the same cases, model/tool surface and declared budget.',
    'Missing or failed cases stay in the denominator.',
  ],
};
await writeFile(`${outBase}.json`, JSON.stringify(report, null, 2) + '\n');

const lines = [
  `# Free depth comparison: ${manifest.name}`,
  '',
  `Cases: ${manifest.cases.length}. Frozen: ${manifest.frozen}.`,
  '',
  '| Arm | Case | Facts | Authority host | ms | Error |',
  '|---|---|---:|---|---:|---|',
];
for (const arm of reports) {
  for (const row of arm.cases) {
    lines.push(
      `| ${arm.arm} | ${row.id} | ${row.missing ? 'missing' : `${row.facts_present}/${row.facts_total}`} | ` +
      `${row.authority_hosts_present?.length ?? 0}/${row.authority_hosts_total ?? 0} | ` +
      `${row.elapsed_ms ?? ''} | ${row.error ? 'yes' : 'no'} |`,
    );
  }
}
lines.push('', '## Totals', '');
for (const arm of reports) {
  lines.push(
    `- **${arm.arm}**: facts ${arm.total_facts_present}/${arm.total_facts}; ` +
    `errors ${arm.errors}; mean ${arm.mean_elapsed_ms ?? 'unknown'} ms; ` +
    `declared cost ${arm.declared_cost_usd ? `$${arm.declared_cost_usd}` : '$0'}.`,
  );
}
lines.push('', '## Limits', '', ...report.limits.map(limit => `- ${limit}`), '');
await writeFile(`${outBase}.md`, lines.join('\n'));
console.log(`wrote ${outBase}.json and ${outBase}.md`);
