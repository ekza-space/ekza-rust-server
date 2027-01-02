// Real room server, loopback-only fake Registry and RPC. No credentials or room data from the host.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const target = process.env.CARGO_TARGET_DIR ?? join(root, 'target');
const binary = resolve(process.env.SPACE_SERVER_BIN ?? join(target, 'debug/server'));
const host = '127.0.0.1';

async function listen(server) {
  server.listen(0, host);
  await once(server, 'listening');
  return `http://${host}:${server.address().port}`;
}

export async function startFixture(origin = 'http://127.0.0.1:7117') {
  const players = ['Alice', 'Bob', 'Carlos', 'Eve'].map((username, index) => ({
    account: {
      username, id: `00000000-0000-4000-8000-00000000000${index + 1}`,
      handle: username.toLowerCase(), displayName: username,
      tag: String(10000001 + index), listed: username !== 'Eve',
    },
    token: `local-space-test-only-${username}-${'x'.repeat(32)}`,
    unavailable: false,
    revoked: false,
  }));
  const identity = ({ handle, displayName, tag }) => ({ handle, displayName, tag });
  let registry, configKey;
  const mock = createServer(async (req, res) => {
    const reply = (value, status = 200) => {
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(value));
    };
    const expiresAt = new Date(Date.now() + 600_000).toISOString();
    const projectId = 'ekza-space';
    const path = req.url.split('?')[0];
    if (path === '/rpc') {
      let raw = '';
      for await (const chunk of req) raw += chunk;
      const { id, params } = JSON.parse(raw);
      configKey ??= params[0];
      const data = Buffer.alloc(144);
      data.writeUInt32LE(1, 136);
      const value = params[0] === configKey ? { data: [data.toString('base64'), 'base64'] } : null;
      return reply({ jsonrpc: '2.0', id, result: { value } });
    }
    if (path === '/v2/avatars') return reply({ schema: 'ekza.avatar.catalog.v2', count: 0, items: [] });
    if (path === '/v1/account/device') {
      return reply({ deviceCode: 'd'.repeat(48), userCode: 'ABCDEFGH', verificationUrl: `${registry}/confirm`, expiresAt, interval: 3 });
    }
    if (path === '/confirm') return res.end('Local test only. Return to Space to play as Alice.');
    if (path === '/v1/account/device/poll') {
      return reply({ status: 'approved', scope: 'space-session', projectId, accessToken: players[0].token, expiresAt });
    }
    const player = players.find(p => req.headers.authorization === `Bearer ${p.token}`);
    if (!player || player.revoked) return reply({}, 401);
    if (player.unavailable) return reply({}, 503);
    const { account } = player;
    switch (path) {
      case '/v1/account/session': return reply({ projectId, expiresAt, account });
      case '/v1/account/library': return reply({ account, projectId, schema: 'ekza.account.library.v1', items: [] });
      case '/v1/account/space/players':
      case '/v1/account/space/identity': {
        let raw = '';
        for await (const chunk of req) raw += chunk;
        const body = JSON.parse(raw);
        if (body.accountId !== account.id) return reply({}, 403);
        if (path.endsWith('/identity')) {
          const handle = body.handle.trim().replace(/^@/, '').toLowerCase();
          if (players.some(p => p !== player && p.account.handle === handle)) return reply({}, 409);
          Object.assign(account, { displayName: body.displayName.trim(), handle, listed: body.listed });
          return reply({ ...identity(account), listed: account.listed });
        }
        const query = body.query.trim().toLowerCase();
        const items = players.map(p => p.account).filter(a => {
          if (!a.listed || !query) return false;
          if (query.startsWith('#')) return a.tag === query.slice(1);
          if (query.startsWith('@')) return query.length > 1 && a.handle.startsWith(query.slice(1));
          return a.displayName.toLowerCase().startsWith(query) || a.handle.startsWith(query) || a.tag === query;
        }).map(identity);
        return reply({ items });
      }
      case '/v1/account/space/wardrobe': return reply({ avatar: null });
      case '/v1/account/space/props': return reply({ accountId: account.id, items: [] });
      default: return reply({}, 404);
    }
  });

  const temp = await mkdtemp(join(tmpdir(), 'ekza-my-space-'));
  let url, child, exited, logs = '';
  async function stop() {
    if (!child) return;
    child.kill('SIGTERM');
    const timeout = setTimeout(() => child.kill('SIGKILL'), 5000);
    await exited;
    clearTimeout(timeout);
    child = undefined;
  }
  async function restart() {
    await stop();
    child = spawn(binary, [], {
      cwd: temp,
      env: {
        PATH: process.env.PATH, HOST: host, PORT: new URL(url).port, LOG_LEVEL: 'warn',
        DATA_DIR: join(temp, 'rooms'), STATIC_DIR: join(temp, 'static'),
        EKZA_REGISTRY_URL: registry, SOLANA_RPC_URL: `${registry}/rpc`, CORS_ALLOWED_ORIGINS: origin,
      },
    });
    exited = new Promise(done => child.once('close', done));
    for (const stream of [child.stdout, child.stderr]) {
      stream.on('data', chunk => { logs = (logs + chunk).slice(-4096); });
    }
    await once(child, 'spawn');
    for (let i = 0; i < 100 && child.exitCode === null; i++) {
      try {
        const response = await fetch(`${url}/health`, { signal: AbortSignal.timeout(1000) });
        await response.body?.cancel();
        if (response.ok) return;
      } catch { /* Wait for the loopback socket. */ }
      await sleep(100);
    }
    throw new Error(`Room server did not start: ${logs}`);
  }
  async function close() {
    await stop();
    mock.closeAllConnections();
    await new Promise(done => mock.close(done));
    await rm(temp, { recursive: true, force: true });
  }
  try {
    registry = await listen(mock);
    const probe = createServer();
    url = await listen(probe);
    await new Promise(done => probe.close(done));
    await restart();
    return { url, registry, players, restart, close };
  } catch (error) {
    await close();
    throw error;
  }
}
