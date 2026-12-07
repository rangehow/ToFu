import {spawn} from 'node:child_process';
import {createInterface} from 'node:readline';
import {readFileSync, writeFileSync, mkdirSync} from 'node:fs';

const manifestPath = process.argv[2] || 'evaluations/search_quality/free-depth-cases.json';
const outDir = process.argv[3] || '/tmp/opencode/pi-arm';
const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'));
const proxy = process.env.TOFU_LIVE_PROXY || process.env.HTTPS_PROXY || process.env.https_proxy || '';
const server = `${process.env.HOME}/.pi/agent/npm/node_modules/pi-web-access/dist/mcp-cli.js`;
mkdirSync(outDir, {recursive: true});

async function callCase(test) {
  const child = spawn(process.execPath, [server], {
    stdio: ['pipe', 'pipe', 'inherit'],
    env: process.env,
  });
  const rl = createInterface({input: child.stdout});
  let nextId = 1;
  const pending = new Map();
  rl.on('line', line => {
    if (!line.trim()) return;
    let msg;
    try { msg = JSON.parse(line); } catch { return; }
    if (msg.id && pending.has(msg.id)) {
      pending.get(msg.id)(msg);
      pending.delete(msg.id);
    }
  });
  const request = (method, params) => {
    const id = nextId++;
    return new Promise(resolve => {
      pending.set(id, resolve);
      child.stdin.write(JSON.stringify({jsonrpc: '2.0', id, method, params}) + '\n');
    });
  };
  const close = () => child.kill('SIGTERM');
  try {
    await request('initialize', {
      protocolVersion: '2024-11-05',
      capabilities: {},
      clientInfo: {name: 'free-depth-pi-arm', version: '1.0.0'},
    });
    child.stdin.write(JSON.stringify({jsonrpc: '2.0', method: 'notifications/initialized', params: {}}) + '\n');
    const started = Date.now();
    const response = await Promise.race([
      request('tools/call', {
        name: 'web_search',
        arguments: {
          query: test.query,
          numResults: 6,
          includeContent: true,
          proxy,
        },
      }),
      new Promise(resolve => setTimeout(() => resolve({timeout: true}), 120_000)),
    ]);
    const elapsed = Date.now() - started;
    if (response.timeout) {
      return {case_id: test.id, elapsed_ms: elapsed, output: 'timeout after 120000 ms', error: true, provider: 'pi-web-access', cost_usd: 0};
    }
    if (response.error) {
      return {case_id: test.id, elapsed_ms: elapsed, output: JSON.stringify(response.error), error: true, provider: 'pi-web-access', cost_usd: 0};
    }
    const result = response.result?.result ?? response.result ?? {};
    const output = (result.content ?? [])
      .filter(part => part.type === 'text')
      .map(part => part.text ?? '')
      .join('\n');
    return {
      case_id: test.id,
      elapsed_ms: elapsed,
      output,
      error: Boolean(result.isError) || !output,
      provider: 'pi-web-access/exa',
      cost_usd: 0,
    };
  } catch (error) {
    return {case_id: test.id, elapsed_ms: 0, output: String(error), error: true, provider: 'pi-web-access', cost_usd: 0};
  } finally {
    close();
  }
}

const records = [];
for (const test of manifest.cases) {
  process.stderr.write(`CASE ${test.id} ... `);
  const record = await callCase(test);
  records.push(record);
  writeFileSync(`${outDir}/${test.id}.json`, JSON.stringify(record, null, 2) + '\n');
  process.stderr.write(`${record.error ? 'ERROR' : 'ok'} ${record.elapsed_ms}ms ${record.output.length} chars\n`);
  process.stdout.write(JSON.stringify(record) + '\n');
}
writeFileSync(`${outDir}/results.jsonl`, records.map(record => JSON.stringify(record)).join('\n') + '\n');

for (const test of manifest.cases) {
  const record = records.find(row => row.case_id === test.id);
  const lower = record.output.toLowerCase();
  const facts = test.facts.filter(fact => lower.includes(fact.toLowerCase()));
  const hosts = (test.authority_hosts ?? []).filter(host => lower.includes(host.toLowerCase()));
  console.log(`CASE ${test.id} error=${record.error} elapsed_ms=${record.elapsed_ms} chars=${[...record.output].length} expected=${facts.length}/${test.facts.length} hosts=${hosts.length}/${(test.authority_hosts ?? []).length}`);
}
