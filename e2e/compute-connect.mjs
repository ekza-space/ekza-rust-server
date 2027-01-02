// Run with node e2e/compute-connect.mjs after cargo build --locked --bin server.
// Real HTTP, SQLite and operator CLI. Only loopback addresses and synthetic data.
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { randomBytes, randomUUID } from 'node:crypto';
import { EventEmitter, once } from 'node:events';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const root = fileURLToPath(new URL('../', import.meta.url));
const target = process.env.CARGO_TARGET_DIR ?? join(root, 'target');
const binary = resolve(process.env.SPACE_SERVER_BIN ?? join(target, 'debug/server'));
const host = '127.0.0.1';
const space = 'https://space.ekza.io';
const compute = 'https://compute.ekza.io';
const model = 'gemma4:26b-a4b-it-q4_K_M';
const key = () => randomBytes(32).toString('hex');
const [workerKey, sharedKey, guideKey, digest, alice, bob] = Array.from({ length: 6 }, key);
const accounts = new Map([
  [alice, { id: randomUUID(), username: 'Alice' }],
  [bob, { id: randomUUID(), username: 'Bob' }],
]);
const poll = { action: 'poll' };
const result = id => ({
  action: 'result', id,
  result: { model, done: true, response: 'Four.', prompt_eval_count: 21, eval_count: 3 },
});
const job = () => ({
  id: randomUUID(), model, system: 'Answer the practice question.',
  prompt: JSON.stringify({ history: [], question: 'What is two plus two?' }),
});
const upstream = { polls: 0, results: [], sessions: 0, waiting: null };
const temp = await mkdtemp(join(tmpdir(), 'ekza-compute-connect-'));
let server, exited, env, base;

async function listen(http) {
  http.listen(0, host);
  await once(http, 'listening');
  return 'http://' + host + ':' + http.address().port;
}

function reply(res, body, status = 200) {
  res.writeHead(status, { 'Content-Type': 'application/json' });
  res.end(JSON.stringify(body));
}

const mock = createServer(async (req, res) => {
  let text = '';
  for await (const chunk of req) text += chunk;
  const data = JSON.parse(text || '{}');
  const auth = req.headers.authorization;
  if (req.url === '/rpc') return reply(res, { jsonrpc: '2.0', id: data.id, result: { value: null } });
  if (req.url === '/v1/account/session') {
    upstream.sessions++;
    const account = accounts.get(auth?.replace(/^Bearer /, ''));
    if (!account) return reply(res, {}, 401);
    return reply(res, { account, projectId: 'ekza-space', expiresAt: new Date(Date.now() + 600000).toISOString() });
  }
  if (auth !== 'Bearer ' + guideKey) return reply(res, {}, 403);
  if (req.url === '/guide/history') return reply(res, { items: [] });
  if (req.url !== '/guide/worker' || data.owner !== 'worker') return reply(res, {}, 403);
  if (data.body.action === 'result') {
    upstream.results.push(data.body);
    // Deliberately accept everything. The room server must filter stale jobs and replays.
    return reply(res, { accepted: true });
  }
  if (data.body.action !== 'poll') return reply(res, {}, 400);
  upstream.polls++;
  const current = upstream.waiting;
  upstream.waiting = null;
  if (current?.gate) {
    const released = once(current.gate, 'release');
    current.gate.emit('started');
    await released;
  }
  reply(res, { job: current?.job ?? null });
});

async function start() {
  const probe = createServer();
  base = await listen(probe);
  await new Promise(resolve => probe.close(resolve));
  env.PORT = new URL(base).port;
  server = spawn(binary, [], { env, cwd: temp, stdio: ['ignore', 'ignore', 'inherit'] });
  exited = new Promise(resolve => server.once('close', resolve));
  await once(server, 'spawn');
  for (let i = 0; i < 100 && server.exitCode === null; i++) {
    try {
      const r = await fetch(base + '/health', { redirect: 'error', signal: AbortSignal.timeout(1000) });
      await r.body?.cancel();
      if (r.ok) return;
    } catch { /* Wait for the loopback socket. */ }
    await sleep(50);
  }
  throw Error('Room server did not start');
}

async function stop() {
  if (!server?.pid || server.exitCode !== null) return;
  server.kill('SIGTERM');
  const timer = setTimeout(() => server.kill('SIGKILL'), 3000);
  await exited;
  clearTimeout(timer);
}

async function review(action, id) {
  const { stdout } = await promisify(execFile)(binary, ['compute-review', action, id, digest], {
    env, cwd: temp, timeout: 5000,
  });
  assert.equal(JSON.parse(stdout).approved, action === 'approve');
}

async function post(path, token, body, expected = 200, origin) {
  const headers = { 'Content-Type': 'application/json' };
  if (token) headers.Authorization = 'Bearer ' + token;
  if (origin) headers.Origin = origin;
  const res = await fetch(base + path, {
    method: 'POST', headers, body: JSON.stringify(body), redirect: 'error', signal: AbortSignal.timeout(8000),
  });
  const raw = await res.text();
  assert.equal(res.status, expected, path + ' ' + (body.action ?? ''));
  for (const secret of [workerKey, sharedKey, guideKey, alice, bob]) {
    assert.ok(!raw.includes(secret), 'unexpected credential in response');
  }
  if (expected !== 200) return raw;
  assert.match(res.headers.get('cache-control') ?? '', /no-store/);
  return JSON.parse(raw);
}
const device = (body, status) => post('/api/v1/compute/device', workerKey, body, status);
const worker = (body, status) => post('/api/v1/compute/worker', workerKey, body, status);
const legacy = (body, status) => post('/api/characters/guide/worker', sharedKey, body, status);
const owner = (body, status, token = alice, origin = compute) =>
  post('/api/v1/compute/owner', token, body, status, origin);

// Use a barrier rather than sleeping: the server has already authorized the
// long poll, and the synthetic prompt has not left the Guide yet.
async function interruptPoll(send, interrupt) {
  const gate = new EventEmitter();
  const started = once(gate, 'started', { signal: AbortSignal.timeout(3000) });
  upstream.waiting = { job: job(), gate };
  const request = send(poll, 403);
  try {
    await Promise.race([started, request.then(() => assert.fail('Guide poll did not start'))]);
    await interrupt();
  } finally {
    gate.emit('release');
    const denied = await request;
    assert.equal(denied, '', 'prompt must not be sent after permission changed');
  }
}

try {
  const registry = await listen(mock);
  const legacyFile = join(temp, 'legacy-key');
  await writeFile(legacyFile, sharedKey, { mode: 0o600 });
  await writeFile(join(temp, '.env'), '');
  env = {
    PATH: process.env.PATH, HOST: host, LOG_LEVEL: 'warn', DATA_DIR: join(temp, 'data'), STATIC_DIR: join(temp, 'static'),
    EKZA_REGISTRY_URL: registry, SOLANA_RPC_URL: registry + '/rpc', CORS_ALLOWED_ORIGINS: space,
    EKZA_HALL_GUIDE_PUBLIC: '1', EKZA_HALL_GUIDE_PORT: new URL(registry).port, EKZA_HALL_GUIDE_KEY: guideKey,
    EKZA_HALL_WORKER_KEY_FILE: legacyFile,
  };
  await start();
  const list = { action: 'list' };
  await owner(list, 403, alice, 'https://invalid.example');
  await owner(list, 403, alice, '');
  assert.equal(upstream.sessions, 0);
  await owner(list, 401, key());
  await post('/api/v1/compute/device', workerKey, { action: 'status' }, 403, space);
  const history = { action: 'history' };
  const ranking = { action: 'ranking' };
  const joinRanking = { action: 'setRanking', listed: true };
  await owner(history, 401, key());
  await owner(ranking, 403, alice, 'https://invalid.example');
  await owner(joinRanking, 403);
  await owner({ ...joinRanking, username: 'Fake' }, 400);
  await owner({ ...history, owner: accounts.get(bob).id }, 400);
  await owner({ ...history, before: '2099-12-31' }, 400);
  await device(history, 400);
  await worker(ranking, 400);
  await legacy(poll);
  const pair = { action: 'pair', name: 'Local GPU', digest };
  const { code, id } = await device(pair);
  assert.match(code, /^[0-9A-F]{12}$/);
  assert.match(id, /^[0-9a-f]{32}$/);
  const preview = await owner({ action: 'preview', code }, 200, alice, space);
  assert.equal(preview.device.id, id);
  assert.equal(preview.device.state, 'pending');
  await worker(poll, 403);
  const claim = { action: 'claim', code, id, allowGuide: true };
  await owner({ ...claim, allowGuide: false }, 403);
  assert.equal((await owner(claim)).device.state, 'paired');
  await owner(claim, 403, bob);
  assert.deepEqual(await owner(list, 200, bob), { devices: [], points: { total: 0, today: 0 } });
  await owner({ action: 'pause', id }, 403, bob);
  await worker(poll, 403);
  assert.equal((await device({ action: 'test', ms: 925 })).device.state, 'review');
  await worker(poll, 403);
  assert.equal(upstream.polls, 1, 'no pre-approval polls reach Guide');
  console.log('PASS account binding, origin policy, consent and synthetic-only state');

  await interruptPoll(legacy, () => review('approve', id));
  await legacy(poll, 403);
  await post('/api/v1/compute/worker', workerKey, poll, 403, compute);
  assert.equal((await device({ action: 'heartbeat' })).device.online, true);
  await worker({ action: 'gpuLoad', gpuPercent: 38 });
  assert.deepEqual((await owner(list)).points, { total: 0, today: 0 });
  upstream.waiting = { job: job() };
  const failed = { action: 'result', id: (await worker(poll)).job.id, result: null };
  assert.deepEqual(await worker(failed), { accepted: true });
  assert.deepEqual(upstream.results.splice(0), [failed]);
  assert.deepEqual((await owner(list)).points, { total: 0, today: 0 });
  const question = job();
  upstream.waiting = { job: question };
  assert.deepEqual(await worker(poll), { job: question });
  const answer = result(question.id);
  assert.deepEqual(await worker({ ...answer, id: randomUUID() }), { accepted: false });
  assert.deepEqual(await worker(answer), { accepted: true });
  assert.deepEqual(await worker(answer), { accepted: false });
  assert.deepEqual(upstream.results, [answer]);
  const { devices: [active], points } = await owner(list);
  assert.deepEqual(points, { total: 1, today: 1 });
  assert.deepEqual((await owner(list, 200, bob)).points, { total: 0, today: 0 });
  assert.equal(active.replies, 1);
  assert.equal(active.gpuPercent, 38);
  console.log('PASS operator cutover during legacy poll, one answer, replay protection and telemetry');

  const activity = await owner(history);
  assert.match(activity.through, /^\d{4}-\d{2}-\d{2}$/);
  assert.deepEqual(activity, {
    through: activity.through, since: activity.through, undated: 0,
    days: [{ date: activity.through, points: 1 }],
  });
  assert.deepEqual((await owner(history, 200, bob)).days, []);
  assert.deepEqual(await owner(ranking), {
    listed: false, username: 'Alice', rank: null, participants: 0, entries: [],
  });
  const published = await owner(joinRanking);
  assert.deepEqual(published, {
    listed: true, username: 'Alice', rank: 1, participants: 1,
    entries: [{ username: 'Alice', rank: 1, total: 1, me: true }],
  });
  assert.deepEqual(await owner(ranking, 200, bob), {
    listed: false, username: 'Bob', rank: null, participants: 1,
    entries: [{ username: 'Alice', rank: 1, total: 1, me: false }],
  });
  console.log('PASS one dated credit, private history and opt-in by verified username');

  const pause = { action: 'pause', id };
  const resume = { action: 'resume', id };
  await interruptPoll(worker, async () => {
    await owner(pause);
    await device({ action: 'resume' }, 403);
    assert.deepEqual(await post('/api/characters/guide/history', null, {}, 200, space), { items: [] });
    await owner(resume);
  });
  upstream.waiting = { job: job() };
  const late = result((await worker(poll)).job.id);
  await owner(pause);
  await worker(late, 403);
  await owner(resume);
  assert.deepEqual(await worker(late), { accepted: false });
  assert.deepEqual(upstream.results, [answer]);
  console.log('PASS owner pause during poll, old generation dropped after resume, history stays reachable');

  await review('disable', id);
  await legacy(poll, 403);
  await worker(poll, 403);
  await review('approve', id);
  await stop();
  await start();
  await legacy(poll, 403);
  assert.equal((await owner(list)).devices[0].replies, 1);
  assert.deepEqual(await worker(poll), { job: null });
  await owner({ action: 'revoke', id });
  assert.equal((await owner(list)).points.total, 1, 'unlink preserves credits after restart');
  assert.deepEqual((await owner(history)).days, activity.days);
  assert.deepEqual(await owner(ranking), published);
  assert.deepEqual((await owner({ action: 'setRanking', listed: false })).entries, []);
  assert.equal((await owner(ranking, 200, bob)).participants, 0);
  assert.equal((await owner(list)).points.total, 1, 'opt-out keeps all credits');
  await worker(poll, 410);
  await legacy(poll, 403);
  assert.deepEqual(upstream.results, [answer]);
  console.log('PASS explicit disable, persistent approval across restart and permanent key retirement');
} finally {
  await stop();
  mock.closeAllConnections();
  await new Promise(resolve => mock.close(resolve));
  await rm(temp, { recursive: true, force: true });
}
