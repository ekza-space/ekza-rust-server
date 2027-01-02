// From the server repo: [SPACE_SERVER_BIN=/path/to/server] node e2e/my-space.mjs
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { startFixture } from './my-space-fixture.mjs';

const require = createRequire(import.meta.url);
// Use e2e's installed dependency, or the same client in an adjacent Space checkout.
const paths = ['.', '../../space/'].map(path => fileURLToPath(new URL(path, import.meta.url)));
const { io } = require(require.resolve('socket.io-client', { paths }));
const sockets = [];
let claimId = 0;

function event(socket, name, matches = () => true) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      socket.off(name, receive);
      reject(new Error(`Timeout waiting for ${name} on ${socket.id}`));
    }, 8000);
    function receive(value) {
      if (!matches(value)) return;
      clearTimeout(timer);
      socket.off(name, receive);
      resolve(value);
    }
    socket.on(name, receive);
  });
}

async function connect(player) {
  const socket = io(fixture.url, { autoConnect: false, forceNew: true, reconnection: false, transports: ['websocket'] });
  sockets.push(socket);
  const ready = event(socket, 'auth nonce');
  socket.connect();
  await ready;
  if (player) {
    const reply = await socket.timeout(8000).emitWithAck('ekza request', { op: 'session', token: player.token });
    assert.equal(reply.data?.account.id, player.account.id, JSON.stringify(reply));
  }
  return socket;
}

function disconnect() {
  for (const socket of sockets.splice(0)) socket.disconnect();
}

async function join(socket, invite) {
  const claim = { roomId: `1/home/${invite}`, claimId: ++claimId };
  const roster = event(socket, 'existing clients');
  const ready = event(socket, 'presence ready');
  socket.emit('join-space', claim);
  const [clients, confirmation] = await Promise.all([roster, ready]);
  assert.deepEqual(confirmation, claim);
  return clients;
}

function home(socket, op, invite, fields = {}) {
  return socket.timeout(8000).emitWithAck('home request', { op, invite, ...fields });
}

async function mine(socket) {
  const response = await home(socket, 'mine');
  assert.match(response.invite, /^[0-9a-f]{32}$/, JSON.stringify(response));
  assert.notEqual(response.invite, '0'.repeat(32));
  return response.invite;
}

function snapshot(value, mine, revision, layout = [], strokes = []) {
  assert.equal(typeof value.now, 'number', JSON.stringify(value));
  assert.deepEqual(value.room, { id: 1, until: 0, mine, revision });
  assert.deepEqual(value.layout, layout);
  assert.deepEqual(value.strokes, strokes);
  if (!mine) {
    for (const player of fixture.players) {
      assert.ok(!JSON.stringify(value).includes(player.account.id), 'private account ID in guest view');
      assert.ok(!JSON.stringify(value).includes(player.token), 'private session in guest view');
    }
  }
}

const layout = [{ prop: 'cloud-sofa', x: -6, z: 0, turn: 1 }];
const strokes = [{ color: 3, width: 7, points: [[10, 40], [250, 150]] }];
const fixture = await startFixture();
const [alice, bob] = fixture.players;
try {
  const [owner, other, guest] = await Promise.all([connect(alice), connect(bob), connect()]);
  assert.equal((await home(guest, 'mine')).error, 'login_required');
  const [invite, second] = await Promise.all([mine(owner), mine(other)]);
  assert.notEqual(second, invite);
  assert.equal(await mine(owner), invite);
  assert.equal((await home(guest, 'open', invite)).error, 'wrong_room');
  assert.equal((await home(guest, 'open', '0'.repeat(32))).error, 'invalid_home');
  const missing = ['1'.repeat(32), '2'.repeat(32), '3'.repeat(32)].find(id => id !== invite && id !== second);
  for (const malformed of ['0'.repeat(32), 'A'.repeat(32), invite.slice(1), missing]) {
    const claim = { roomId: `1/home/${malformed}`, claimId: ++claimId };
    const denied = event(guest, 'room error');
    guest.emit('join-space', claim);
    assert.deepEqual(await denied, { ...claim, code: 'invalid_room' });
  }
  assert.deepEqual(Object.keys(await join(other, second)), [other.id]);
  const unrelated = [];
  other.on('home changed', id => unrelated.push(id));
  assert.equal((await home(other, 'open', invite)).error, 'wrong_room');
  console.log('PASS distinct permanent links, guest creation denied, malformed and unclaimed rooms rejected');

  assert.deepEqual(Object.keys(await join(guest, invite)), [guest.id]);
  const arrival = event(guest, 'new user', player => player.id === owner.id);
  const [roster, player] = await Promise.all([join(owner, invite), arrival]);
  assert.deepEqual(Object.keys(roster).sort(), [guest.id, owner.id].sort());
  assert.equal(player.userData.nickname, alice.account.username);
  const moved = event(guest, 'move', pose => pose.id === owner.id);
  owner.emit('move', { position: [3, 0, 4], rotation: 0, seq: 1 });
  assert.deepEqual((await moved).position, [3, 0, 4]);
  const initial = await home(owner, 'open', invite);
  const revision = initial.room.revision;
  assert.ok(Number.isSafeInteger(revision));
  snapshot(initial, true, revision);
  snapshot(await home(guest, 'open', invite), false, revision);
  const rejected = await home(guest, 'furnish', invite, { revision, layout });
  assert.equal(rejected.error, 'not_owner');
  console.log('PASS guest and owner meet, exchange movement, guest cannot furnish');

  const furnished = event(guest, 'home changed');
  const [first, notification] = await Promise.all([
    home(owner, 'furnish', invite, { revision, layout }), furnished,
  ]);
  assert.equal(notification, invite);
  snapshot(first, true, revision + 1, layout);
  snapshot(await home(guest, 'open', invite), false, revision + 1, layout);
  assert.equal((await home(owner, 'paint', invite, { revision, strokes })).error, 'conflict');
  const painted = event(guest, 'home changed');
  const [saved, change] = await Promise.all([
    home(owner, 'paint', invite, { revision: revision + 1, strokes }), painted,
  ]);
  assert.equal(change, invite);
  snapshot(saved, true, revision + 2, layout, strokes);
  snapshot(await home(guest, 'open', invite), false, revision + 2, layout, strokes);
  assert.deepEqual(unrelated, []);
  await join(other, invite);
  const erase = { revision: revision + 2, strokes: [] };
  assert.equal((await home(other, 'paint', invite, erase)).error, 'not_owner');
  snapshot(await home(other, 'open', invite), false, revision + 2, layout, strokes);
  console.log('PASS versioned furniture and mural, conflict, private room events, second profile read-only');

  disconnect();
  await fixture.restart();
  const visitor = await connect();
  await join(visitor, invite);
  snapshot(await home(visitor, 'open', invite), false, revision + 2, layout, strokes);
  const returning = await connect(alice);
  assert.equal(await mine(returning), invite);
  await join(returning, invite);
  snapshot(await home(returning, 'open', invite), true, revision + 2, layout, strokes);
  alice.unavailable = true;
  assert.equal((await home(returning, 'paint', invite, erase)).error, 'storage');
  alice.unavailable = false;
  alice.revoked = true;
  assert.equal((await home(returning, 'paint', invite, erase)).error, 'login_required');
  assert.equal((await home(returning, 'mine')).error, 'login_required');
  snapshot(await home(visitor, 'open', invite), false, revision + 2, layout, strokes);
  console.log('PASS server restart, visit without owner online, Registry outage and revocation block edits');
} finally {
  disconnect();
  await fixture.close();
}
