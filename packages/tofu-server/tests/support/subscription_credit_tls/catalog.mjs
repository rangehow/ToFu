// A local TLS catalog behind an exact CONNECT proxy. No request is sent upstream.
import {createServer as serveHttp} from 'node:http';
import {createServer as serveHttps} from 'node:https';
import {connect} from 'node:net';
import {execFileSync} from 'node:child_process';
import {appendFileSync, existsSync, readFileSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';

const root = process.argv[2];
const knownKey = 'credit-rotation-new-synthetic-only';
const raceKey = 'credit-rotation-race-synthetic-only';
const wrongWireKey = 'credit-rotation-wrong-wire-synthetic-only';
const wire = 'credit-rotation-fixture-wire';
const path = name => join(root, name);
const openssl = (...args) => execFileSync('openssl', args, {cwd: root, stdio: 'ignore'});
writeFileSync(path('tls.ext'), 'basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:api.openai.com,DNS:api.kimi.com\nextendedKeyUsage=serverAuth\n');
openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1', '-subj', '/CN=ToFu credit fixture',
  '-addext', 'basicConstraints=critical,CA:TRUE', '-keyout', 'ca-key.pem', '-out', 'ca.pem');
openssl('req', '-new', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=api.openai.com', '-keyout', 'tls-key.pem', '-out', 'tls.csr');
openssl('x509', '-req', '-in', 'tls.csr', '-CA', 'ca.pem', '-CAkey', 'ca-key.pem', '-CAcreateserial', '-days', '1',
  '-out', 'tls-cert.pem', '-extfile', 'tls.ext');

const catalog = serveHttps({key: readFileSync(path('tls-key.pem')), cert: readFileSync(path('tls-cert.pem'))}, async (req, res) => {
  if (!req.headers.authorization) {
    res.writeHead(401).end();
    return;
  }
  if (req.headers.host === 'api.kimi.com' && req.method === 'GET' && req.url === '/coding/v1/models') {
    if (req.headers['x-msh-platform'] !== 'tofu' || !req.headers['user-agent']?.startsWith('Tofu/')) {
      appendFileSync(path('calls'), 'unexpected-kimi-identity\n');
      res.writeHead(400).end();
      return;
    }
    const k = req.headers.authorization;
    if (['Bearer kimi-plan-first-synthetic-only', 'Bearer kimi-plan-followup-synthetic-only'].includes(k)) {
      appendFileSync(path('calls'), k === 'Bearer kimi-plan-first-synthetic-only' ? 'kimi-first\n' : 'kimi-followup\n');
      res.writeHead(200, {'content-type': 'application/json'}).end(JSON.stringify({data: [
        {id: 'k3.1-pro'}, {id: 'unregistered-kimi-plan-model'}
      ]}));
    } else if (k === 'Bearer kimi-plan-wrong-wire-synthetic-only') {
      appendFileSync(path('calls'), 'kimi-wrong-wire\n');
      res.writeHead(200, {'content-type': 'application/json'}).end(JSON.stringify({data: [
        {id: 'unregistered-kimi-plan-model'}
      ]}));
    } else {
      appendFileSync(path('calls'), 'kimi-rejected\n');
      res.writeHead(401).end();
    }
    return;
  }
  if (req.method !== 'GET' || req.url !== '/v1/models' || req.headers.host !== 'api.openai.com') {
    appendFileSync(path('calls'), 'unexpected\n');
    res.writeHead(404).end();
    return;
  }
  const key = req.headers.authorization;
  if (key === `Bearer ${raceKey}`) {
    appendFileSync(path('calls'), 'race\n');
    for (let attempt = 0; attempt < 500 && !existsSync(path('release')); attempt++) await delay(20);
    if (!existsSync(path('release'))) {
      res.writeHead(504).end();
      return;
    }
  } else if (key === `Bearer ${knownKey}`) {
    appendFileSync(path('calls'), 'accepted\n');
  } else if (key === 'Bearer credit-add-new-synthetic-only') {
    appendFileSync(path('calls'), 'added\n');
  } else if (key === 'Bearer credit-first-link-synthetic-only') {
    appendFileSync(path('calls'), 'first-link\n');
    res.writeHead(200, {'content-type': 'application/json'}).end(JSON.stringify({data: [
      {id: 'gpt-4.1-mini'}, {id: 'unregistered-model-fixture'}
    ]}));
    return;
  } else if (key === `Bearer ${wrongWireKey}`) {
    appendFileSync(path('calls'), 'unrelated\n');
    res.writeHead(200, {'content-type': 'application/json'}).end(JSON.stringify({data: [{id: 'unrelated-model'}]}));
    return;
  } else {
    appendFileSync(path('calls'), 'rejected\n');
    res.writeHead(401).end();
    return;
  }
  res.writeHead(200, {'content-type': 'application/json'}).end(JSON.stringify({data: [{id: wire}]}));
});

await new Promise(resolve => catalog.listen(0, '127.0.0.1', resolve));
const proxy = serveHttp((_, res) => res.writeHead(405).end());
proxy.on('connect', (req, client, head) => {
  if (!['api.openai.com:443', 'api.kimi.com:443'].includes(req.url)) {
    client.end('HTTP/1.1 403 Forbidden\r\n\r\n');
    return;
  }
  const local = connect(catalog.address().port, '127.0.0.1', () => {
    client.write('HTTP/1.1 200 Connection Established\r\n\r\n');
    if (head.length) local.write(head);
    client.pipe(local).pipe(client);
  });
  client.on('error', () => local.destroy());
  local.on('error', () => client.destroy());
});
await new Promise(resolve => proxy.listen(0, '127.0.0.1', resolve));
console.log(proxy.address().port);
