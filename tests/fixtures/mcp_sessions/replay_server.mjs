/** Replay recorded MCP JSON-RPC responses over a real stdio transport. */
import { appendFileSync, existsSync, readFileSync } from 'node:fs';
import readline from 'node:readline';
import { setTimeout } from 'node:timers/promises';

const [sessionPath, logPath, statePath] = process.argv.slice(2);
const session = JSON.parse(readFileSync(sessionPath, 'utf8'));
const plays = new Map();
const send = message => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...message }) + '\n');
const textResult = text => ({ content: [{ type: 'text', text }] });

if (statePath) appendFileSync(statePath + '.pids', `${process.pid}\n`);

function firstExit(name) {
  if (!statePath) return true;
  if (existsSync(statePath) && readFileSync(statePath, 'utf8').split('\n').includes(name)) return false;
  appendFileSync(statePath, name + '\n');
  return true;
}

function getScript(name, args) {
  let script = session.calls?.[name];
  if (script?.by) {
    script = script.cases[String(args[script.by])] ?? (script.reflect ? { reflect: script.reflect } : null);
  }
  if (Array.isArray(script)) {
    const index = plays.get(name) ?? 0;
    plays.set(name, index + 1);
    return script[Math.min(index, script.length - 1)];
  }
  return script;
}

const lines = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of lines) {
  if (!line.trim()) continue;
  const message = JSON.parse(line);
  const { id, method, params = {} } = message;
  if (method && logPath) appendFileSync(logPath, JSON.stringify({ method, params }) + '\n');
  if (id === undefined || !method) continue;
  if (method === 'initialize') {
    send({ id, result: {
      protocolVersion: params.protocolVersion || '2025-06-18',
      capabilities: { tools: { listChanged: Boolean(session.listChanged) } },
      serverInfo: session.serverInfo ?? { name: 'tofu-replay', version: '1.0.0' },
    } });
  } else if (method === 'ping') {
    send({ id, result: {} });
  } else if (method === 'tools/list') {
    while (session.toolsListReleaseFile && !existsSync(session.toolsListReleaseFile)) {
      await setTimeout(10);
    }
    const result = { tools: session.tools };
    if (session.catalogVersion) result._meta = { catalogVersion: session.catalogVersion };
    send({ id, result });
  } else if (method === 'tools/call') {
    const { name, arguments: args = {}, _meta } = params;
    const script = getScript(name, args);
    if (script == null) {
      send({ id, error: { code: -32602, message: `Unknown tool: ${name}` } });
      continue;
    }
    if (script.exit || (script.exit_once && firstExit(name))) process.exit(3);
    if (script.hang) continue;
    if (script.sleep) await setTimeout(script.sleep * 1_000);
    if (script.list_changed) {
      session.tools = session[script.list_changed];
      send({ method: 'notifications/tools/list_changed' });
    }
    if (Object.hasOwn(script, 'raw_result')) {
      process.stdout.write(`{"jsonrpc":"2.0","id":${JSON.stringify(id)},"result":${script.raw_result}}\n`);
    } else if (script.error) {
      send({ id, error: script.error });
    } else {
      let result = script.result;
      if (script.text_of_length) {
        result = textResult('0123456789'.repeat(Math.ceil(script.text_of_length / 10)).slice(0, script.text_of_length));
      } else if (script.reflect) {
        result = args[script.reflect] ?? null;
      } else if (script.echo) {
        result = { ...textResult('echo'), structuredContent: { arguments: params.arguments ?? null, meta: _meta ?? null } };
      }
      send({ id, result });
    }
  } else {
    send({ id, error: { code: -32601, message: 'Method not found' } });
  }
}
