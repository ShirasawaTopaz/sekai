const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { mkdtemp, mkdir, rm } = require('node:fs/promises');
const { tmpdir } = require('node:os');
const { join, resolve } = require('node:path');
const { createInterface } = require('node:readline');
const { test } = require('node:test');

const binary = process.env.SEKAI_TEST_AGENT;
const start = data => spawn(resolve(binary), ['console', '--desktop-managed', '--data-dir', data], {
  windowsHide: true, stdio: ['pipe', 'pipe', 'inherit'],
  env: { ...process.env, SEKAI_AGENT_WORKER_LISTEN: '127.0.0.1:0' },
});

function handshake(child) {
  const lines = createInterface({ input: child.stdout });
  return Promise.race([once(lines, 'line').then(([line]) => JSON.parse(line)),
    once(child, 'exit').then(([code]) => { throw new Error('Rust exited ' + code); })]);
}

async function firstEvent(port, token, cursor) {
  const abort = new AbortController();
  try {
    const response = await fetch('http://127.0.0.1:' + port + '/api/host-events', {
      headers: { Authorization: 'Bearer ' + token, ...(cursor ? { 'Last-Event-ID': cursor } : {}) },
      signal: AbortSignal.any([abort.signal, AbortSignal.timeout(4000)]),
    });
    assert.equal(response.status, 200);
    let pending = '';
    for await (const chunk of response.body.pipeThrough(new TextDecoderStream())) {
      pending += chunk;
      if (!pending.includes('\n\n')) continue;
      const [, id, data] = /id: (\S+)\ndata: ([^\n]+)/.exec(pending);
      return { id, ...JSON.parse(data) };
    }
    throw new Error('No SSE event');
  } finally { abort.abort(); }
}

test('managed Rust releases the data lock and resumes sequenced streams', { skip: !binary, timeout: 15000 }, async () => {
  const folder = await mkdtemp(join(tmpdir(), 'sekai-managed-test-'));
  const data = join(folder, 'data');
  const path = join(folder, 'workspace');
  await mkdir(path);
  let agent = start(data);
  try {
    const { version, port, token } = await handshake(agent);
    assert.equal(version, 1);
    assert.match(token, /^[0-9a-f]{64}$/);
    const competitor = start(data);
    const [status] = await once(competitor, 'exit');
    assert.notEqual(status, 0);
    assert.equal((await fetch('http://127.0.0.1:' + port + '/api/host-events')).status, 401);
    const first = await firstEvent(port, token);
    assert.equal(first.kind, 'reset');
    const mutation = await fetch('http://127.0.0.1:' + port + '/api/workspaces', {
      method: 'POST', headers: { Authorization: 'Bearer ' + token, 'Content-Type': 'application/json' },
      body: JSON.stringify({ path }),
    });
    assert.equal(mutation.status, 200);
    const next = await firstEvent(port, token, first.id);
    assert.deepEqual([next.kind, next.sequence], ['selection', first.sequence + 1]);
    const stream = firstEvent(port, token, first.id);
    assert.equal((await stream).id, next.id);
    const stopped = once(agent, 'exit');
    agent.stdin.end();
    assert.deepEqual(await stopped, [0, null]);
    agent = start(data);
    const restarted = await handshake(agent);
    const reset = await firstEvent(restarted.port, restarted.token, next.id);
    assert.equal(reset.kind, 'reset');
    assert.notEqual(reset.id.split(':')[0], next.id.split(':')[0]);
  } finally {
    if (agent.exitCode === null && agent.signalCode === null) {
      const stopped = once(agent, 'exit');
      agent.stdin.end();
      await stopped;
    }
    await rm(folder, { recursive: true, force: true });
  }
});
