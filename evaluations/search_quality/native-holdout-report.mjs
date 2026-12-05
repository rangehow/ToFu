import {readFile, writeFile} from 'node:fs/promises';
import {resolve} from 'node:path';

const [directory] = process.argv.slice(2);
if (!directory) throw new Error('Usage: node native-holdout-report.mjs OUTPUT_DIR');
const read = async name => JSON.parse(await readFile(resolve(directory, name), 'utf8'));
const corpus = await read('cohort.json');
const protocol = await read('protocol.json');
const rounds = await Promise.all([1, 2].map(async round => ({
  round,
  baseline: await read(`round-${round}-baseline.json`),
  candidate: await read(`round-${round}-candidate.json`),
})));

function median(values) {
  const ordered = [...values].sort((a, b) => a - b);
  if (!ordered.length) return null;
  const mid = Math.floor(ordered.length / 2);
  return ordered.length % 2 ? ordered[mid] : (ordered[mid - 1] + ordered[mid]) / 2;
}

function summarize(records, cases) {
  const accepted = new Map(cases.map(entry => [entry.id, entry]));
  const observations = records.filter(row => accepted.has(row.id));
  const latencies = observations.filter(row => !row.missing).map(row => row.elapsedMs).sort((a, b) => a - b);
  const expected = cases.filter(entry => !entry.expectNoEstablished);
  return {
    positiveCases: expected.length,
    referenceHits: observations.filter(row => row.rank !== null && !row.missing).length,
    firstRankHits: observations.filter(row => row.rank === 1).length,
    leadOnlyHits: observations.filter(row => row.leadOnly).length,
    passedControls: observations.filter(row => row.controlPassed === true).length,
    controls: cases.length - expected.length,
    missing: observations.filter(row => row.missing).length + cases.length - observations.length,
    medianMs: median(latencies),
    p90Ms: latencies[Math.ceil(latencies.length * 0.9) - 1] ?? null,
    slowestMs: latencies.at(-1) ?? null,
    medianResponseChars: median(observations.filter(row => !row.missing).map(row => row.responseChars)),
  };
}

function comparisons(round) {
  return Object.fromEntries(['baseline', 'candidate'].map(arm => {
    const run = round[arm];
    const groups = new Map();
    for (const entry of corpus.cases) {
      if (!groups.has(entry.family)) groups.set(entry.family, []);
      groups.get(entry.family).push(entry);
    }
    return [arm, {
      ...summarize(run.cases, corpus.cases),
      byFamily: Object.fromEntries([...groups].map(([name, cases]) =>
        [name, summarize(run.cases, cases)])),
      exit: run.exit,
      stderrReported: Boolean(run.stderr),
    }];
  }));
}

const effects = corpus.cases.map(entry => {
  const arms = Object.fromEntries(['baseline', 'candidate'].map(arm => {
    const records = rounds.map(round => round[arm].cases.find(row => row.id === entry.id));
    return [arm, {ranks: records.map(row => row?.rank ?? null),
      timesMs: records.map(row => row?.elapsedMs ?? null),
      sources: records.map(row => row?.rank ? row.rows[row.rank - 1] : null),
      controlPassed: records.map(row => row?.controlPassed ?? null)}];
  }));
  return {id: entry.id, family: entry.family, language: entry.language, ...arms};
});

const report = {protocol, rounds: rounds.map(round => ({round: round.round, ...comparisons(round)})), effects};
await writeFile(resolve(directory, 'summary.json'), JSON.stringify(report, null, 2) + '\n');
