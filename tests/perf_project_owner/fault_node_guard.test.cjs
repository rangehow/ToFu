// Run under fault_offline_runner.py: exercise the guard from the actual Node
// runtime, not just from Python. No server is created or address contacted.
const assert = require('node:assert/strict');
const net = require('node:net');
const path = require('node:path');
// Convenience against an accidental naked invocation, not proof by itself.
assert.equal(process.env.TOFU_FAULT_SECCOMP, '1', 'use the seccomp launcher');

async function refused(options) {
  const error = await new Promise((resolve, reject) => {
    const client = net.createConnection(options);
    client.once('connect', () => { client.destroy(); reject(new Error('connection unexpectedly opened')); });
    client.once('error', resolve);
  });
  assert.equal(error.code, 'EPERM');
}
(async () => {
  await refused({ host: '127.0.0.1', port: 9, family: 4 });
  await refused({ path: path.join(process.env.SCRATCH, 'synthetic-not-listening.sock') });
  console.log('Node IPv4 and UNIX socket creation denied with EPERM');
})().catch(error => { console.error(error); process.exitCode = 1; });
