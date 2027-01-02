// From the server repo: [SPACE_SERVER_BIN=/path/to/server] node e2e/friends.mjs
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { startFixture } from './my-space-fixture.mjs';

const require = createRequire(import.meta.url);
const paths = ['.', '../../space/'].map(path => fileURLToPath(new URL(path, import.meta.url)));
const { io } = require(require.resolve('socket.io-client', { paths }));
const fixture = await startFixture();
const [alice, bob, carlos, eve] = fixture.players;
const sockets = [];
let claimId = 0;

const event = (socket, name) =>
  once(socket, name, { signal: AbortSignal.timeout(8000) }).then(([value]) => value);
const send = (socket, name, payload) => socket.timeout(8000).emitWithAck(name, payload);
const identity = ({ account: { displayName, handle, tag } }) => ({ displayName, handle, tag });
const friend = (player, online, canVisit) => ({ ...identity(player), online, canVisit });

async function connect(player) {
  const socket = io(fixture.url, { autoConnect: false, forceNew: true, reconnection: false, transports: ['websocket'] });
  sockets.push(socket);
  const nonce = event(socket, 'auth nonce');
  socket.connect();
  await nonce;
  if (player) {
    const reply = await send(socket, 'ekza request', { op: 'session', token: player.token });
    assert.equal(reply.data?.account.id, player.account.id);
    socket.accountId = player.account.id;
  }
  return socket;
}

function disconnect() {
  for (const socket of sockets.splice(0)) socket.disconnect();
}

async function join(socket, roomId, denied = false) {
  const claim = { roomId, claimId: ++claimId };
  if (denied) {
    const failure = event(socket, 'room error');
    socket.emit('join-space', claim);
    assert.deepEqual(await failure, { ...claim, code: 'invalid_room' });
    return;
  }
  const roster = event(socket, 'existing clients');
  const ready = event(socket, 'presence ready');
  socket.emit('join-space', claim);
  const [players, confirmation] = await Promise.all([roster, ready]);
  assert.deepEqual(confirmation, claim);
  return Object.keys(players).sort();
}

function noPrivateFields(value) {
  const raw = JSON.stringify(value);
  for (const { account, token } of fixture.players) {
    assert.ok(!raw.includes(account.id), 'private account ID returned');
    assert.ok(!raw.includes(token), 'private session returned');
  }
}

async function friends(socket, op = 'list', player, error) {
  const extra = player?.account ? { tag: player.account.tag } : player;
  const result = await send(socket, 'friends request', { op, accountId: socket.accountId, ...extra });
  noPrivateFields(result);
  assert.equal(result.error, error, `${op} returned ${JSON.stringify(result)}`);
  if (!error && op === 'visit') {
    assert.match(result.visit, /^[0-9a-f]{32}$/);
    assert.deepEqual(Object.keys(result), ['visit']);
  }
  return result;
}

const home = (socket, op, invite, fields) => send(socket, 'home request', { op, invite, ...fields });
const settings = { online: true, visits: true };
const empty = { friends: [], incoming: [], outgoing: [], settings };

try {
  const [guest, a, hidden] = await Promise.all([connect(), connect(alice), connect(eve)]);
  await friends(guest, 'list', { accountId: alice.account.id }, 'login_required');
  await friends(a, 'list', { accountId: bob.account.id }, 'login_required');
  await friends(a, 'request', alice, 'self');
  await friends(a, 'request', { tag: 'bob' }, 'invalid_request');
  await friends(a, 'settings', { visits: false }, 'invalid_request');
  assert.deepEqual(await friends(a), empty);
  await join(a, '1');
  const search = async query => {
    const result = await send(a, 'ekza request', { op: 'findPlayers', accountId: alice.account.id, query });
    assert.equal(result.ok, true);
    noPrivateFields(result.data);
    return result.data.items;
  };
  assert.deepEqual(await search('@Bo'), [identity(bob)]);
  assert.deepEqual(await search('#' + eve.account.tag), []);
  await friends(a, 'request', eve, 'not_found');
  await join(hidden, '1');
  const notice = event(hidden, 'friends changed');
  assert.deepEqual(await friends(a, 'request', eve), { ...empty, outgoing: [identity(eve)] });
  assert.equal(await notice, true, 'a socket invalidation must not carry a profile');
  assert.deepEqual(await friends(hidden), { ...empty, incoming: [identity(alice)] });
  assert.deepEqual(await friends(a, 'cancel', eve), empty);
  await friends(hidden, 'accept', alice, 'conflict');
  console.log('PASS profile search, hidden room cards, identity checks, cancellation and private notifications');

  const c = await connect(carlos);
  await friends(c, 'request', alice);
  assert.deepEqual(await friends(a, 'decline', carlos), empty);
  assert.deepEqual(await friends(c), empty);
  const sender = await connect(alice);
  const { invite } = await home(sender, 'mine');
  assert.match(invite, /^[0-9a-f]{32}$/);
  assert.deepEqual(await friends(sender, 'request', bob), { ...empty, outgoing: [identity(bob)] });
  await friends(sender, 'accept', bob, 'conflict');
  await friends(sender, 'request', bob, 'conflict');
  await friends(sender, 'visit', bob, 'visit_unavailable');
  disconnect();
  await fixture.restart();

  const receiver = await connect(bob);
  assert.deepEqual(await friends(receiver), { ...empty, incoming: [identity(alice)] });
  await friends(receiver, 'request', alice, 'conflict');
  await friends(receiver, 'cancel', alice, 'conflict');
  await friends(receiver, 'visit', alice, 'visit_unavailable');
  assert.deepEqual(await friends(receiver, 'accept', alice), { ...empty, friends: [friend(alice, false, true)] });
  const { visit } = await friends(receiver, 'visit', alice);
  assert.notEqual(visit, invite);
  const room = '1/visit/' + visit;
  const direct = '1/home/' + invite;
  const seen = [];
  receiver.onAny((name, ...args) => seen.push([name, ...args]));
  assert.deepEqual(await join(receiver, room), [receiver.id]);
  const view = await home(receiver, 'open', visit);
  assert.equal(view.room.mine, false);
  assert.equal((await home(receiver, 'furnish', visit, { revision: view.room.revision, layout: [] })).error, 'not_owner');
  console.log('PASS offline request across restart, mutual consent, visit while host is offline');

  const [owner, anonymous, stranger] = await Promise.all([connect(alice), connect(), connect(carlos)]);
  assert.deepEqual((await friends(owner)).friends, [friend(bob, true, true)]);
  // First access by a confirmed friend provisions the same island as its owner.
  const reverse = await friends(owner, 'visit', bob);
  assert.match(reverse.visit, /^[a-f0-9]{32}$/);
  await join(owner, '1/visit/' + reverse.visit);
  assert.equal((await home(owner, 'open', reverse.visit)).room.mine, false);
  const ownBob = await home(receiver, 'mine');
  assert.notEqual(ownBob.invite, reverse.visit);
  assert.notEqual(ownBob.invite, invite);
  await friends(stranger, 'visit', alice, 'visit_unavailable');
  await join(anonymous, room, true);
  await join(stranger, room, true);
  await join(anonymous, '1/home/' + visit, true);
  assert.deepEqual(await join(owner, direct), [owner.id, receiver.id].sort());
  assert.deepEqual(await join(anonymous, direct), [owner.id, receiver.id, anonymous.id].sort());
  const movement = event(receiver, 'move');
  owner.emit('move', { position: [1, 0, 3], rotation: 0, seq: 1 });
  assert.equal((await movement).id, owner.id);
  const changes = Promise.all([event(receiver, 'home changed'), event(anonymous, 'home changed')]);
  const layout = [{ prop: 'cloud-sofa', x: -6, z: 0, turn: 1 }];
  const saved = await home(owner, 'furnish', invite, { revision: view.room.revision, layout });
  assert.deepEqual(saved.layout, layout);
  assert.deepEqual(await changes, [visit, invite]);
  assert.deepEqual((await home(receiver, 'open', visit)).layout, layout);
  noPrivateFields(seen);
  assert.ok(!JSON.stringify(seen).includes(invite), 'friend obtained a transferable home invite');
  console.log('PASS shared roster, live changes and movement without sharing guest credentials');

  const second = await connect(bob);
  await join(second, room);
  const deleted = event(owner, 'delete');
  receiver.disconnect();
  await deleted;
  assert.deepEqual((await friends(owner)).friends, [friend(bob, true, true)]);
  await friends(owner, 'settings', { online: false, visits: true });
  assert.deepEqual((await friends(second)).friends, [friend(alice, false, true)]);
  const revoked = event(second, 'room error');
  await friends(owner, 'settings', { online: false, visits: false });
  assert.equal((await revoked).code, 'invalid_room');
  assert.equal((await home(second, 'open', visit)).error, 'wrong_room');
  await join(second, room, true);
  assert.deepEqual((await home(anonymous, 'open', invite)).layout, layout);
  disconnect();
  await fixture.restart();

  const bobAgain = await connect(bob);
  assert.deepEqual((await friends(bobAgain)).friends, [friend(alice, false, false)]);
  await friends(bobAgain, 'visit', alice, 'visit_unavailable');
  const aliceAgain = await connect(alice);
  assert.deepEqual((await friends(aliceAgain)).settings, { online: false, visits: false });
  assert.deepEqual((await friends(bobAgain)).friends, [friend(alice, false, false)]);
  await join(bobAgain, room, true);
  await friends(aliceAgain, 'settings', settings);
  const reopened = await friends(bobAgain, 'visit', alice);
  const reopenedRoom = '1/visit/' + reopened.visit;
  await join(bobAgain, reopenedRoom);
  console.log('PASS multiple devices, private online status and access revocation across restart');

  const rename = await send(aliceAgain, 'ekza request', { op: 'editIdentity', accountId: alice.account.id,
    displayName: 'Алиса', handle: 'new_alice', listed: false });
  assert.equal(rename.ok, true);
  await friends(aliceAgain);
  assert.deepEqual((await friends(bobAgain)).friends, [friend(alice, true, true)]);
  alice.unavailable = true;
  await friends(aliceAgain, 'remove', bob, 'unavailable');
  alice.unavailable = false;
  alice.revoked = true;
  await friends(aliceAgain, 'remove', bob, 'login_required');
  alice.revoked = false;
  assert.deepEqual((await friends(bobAgain)).friends, [friend(alice, true, true)]);
  const kicked = event(bobAgain, 'room error');
  assert.deepEqual(await friends(aliceAgain, 'remove', bob), empty);
  assert.equal((await kicked).code, 'invalid_room');
  assert.deepEqual(await friends(bobAgain), empty);
  await friends(bobAgain, 'visit', alice, 'visit_unavailable');
  await join(bobAgain, reopenedRoom, true);
  console.log('PASS stable identity after rename, blocked stale session, removal invalidates current and future visits');

  disconnect();
  await gameInvites();
} finally {
  disconnect();
  await fixture.close();
}

async function gameInvites() {
  const [host, peer, guest3, sameAccount] = await Promise.all([alice,bob,carlos,alice].map(connect));
  const tag = bob.account.tag;
  const arena = 'main.3PYQ4SWXE789';
  const night = {tag, game:'nightshift', arena};
  await friends(host, 'play', night, 'game_unavailable');
  await friends(host, 'request', bob);
  await friends(host, 'play', night, 'game_unavailable');
  await friends(peer, 'accept', alice);
  await friends(peer, 'settings', {online:false, visits:true});
  await friends(host, 'play', night, 'game_unavailable');
  await friends(peer, 'settings', settings);
  const changed = event(peer, 'friends changed');
  const sent = await friends(host, 'play', night);
  assert.equal(await changed, true);
  assert(!JSON.stringify(sent).includes(arena));
  const [out] = sent.games;
  assert.match(out.id, /^[0-9a-f]{32}$/);
  assert(out.sent && out.tag === tag && out.game === 'nightshift' && out.ttl <= 120 && out.ttl > 110);
  const invite = {invitation:out.id};
  const inbox = await friends(peer);
  assert(!JSON.stringify(inbox).includes(arena));
  assert.deepEqual(inbox.games, [{...out, sent:false, tag:alice.account.tag, ttl:inbox.games[0].ttl}]);
  assert.deepEqual(await friends(guest3), empty);
  await friends(guest3, 'join_game', invite, 'invite_expired');
  await friends(host, 'join_game', invite, 'invite_expired');
  await friends(peer, 'cancel_game', invite, 'invite_expired');
  alice.revoked = true;
  await friends(peer, 'join_game', invite, 'invite_expired');
  alice.revoked = false;
  const secondDevice = await connect(bob);
  const results = await Promise.all([peer,secondDevice].map(s =>
    send(s, 'friends request', {accountId:s.accountId, op:'join_game', ...invite})));
  assert.deepEqual(results.find(r => !r.error), {game:'nightshift', arena});
  assert.equal(results.find(r => r.error)?.error, 'invite_expired');
  await friends(host, 'play', night, 'rate_limited');
  assert.equal((await friends(sameAccount)).games, undefined);
  console.log('PASS visible friends only, private lobby address, authorized one-shot join across devices');

  const duel = {tag:alice.account.tag, game:'duel', arena:'b'.repeat(32)};
  const challenge = (await friends(secondDevice, 'play', duel)).games[0];
  const declined = event(secondDevice, 'game declined');
  await friends(sameAccount, 'decline_game', {invitation:challenge.id});
  assert.equal(await declined, challenge.id);
  await friends(sameAccount, 'join_game', {invitation:challenge.id}, 'invite_expired');
  await friends(sameAccount, 'request', carlos);
  await friends(guest3, 'accept', alice);
  const shared = {game:'life', tag:carlos.account.tag};
  const sentAgain = (await friends(sameAccount,'play',shared)).games[0];
  const secondHost = await connect(alice);
  assert.equal((await friends(secondHost,'leave_game')).games[0].id, sentAgain.id);
  const cleared = event(guest3, 'friends changed');
  sameAccount.disconnect();
  assert.equal(await cleared,true);
  await friends(guest3, 'join_game', {invitation:sentAgain.id}, 'invite_expired');
  assert.equal((await friends(guest3)).games, undefined);
  const pending = (await friends(guest3,'play',duel)).games[0];
  const loggedOut = event(secondHost,'friends changed');
  assert.equal((await send(guest3,'ekza request',{op:'logout'})).ok,true);
  await loggedOut;
  await friends(secondHost, 'join_game', {invitation:pending.id}, 'invite_expired');
  console.log('PASS decline, sender socket binding, disconnect and logout invalidate remaining invites');
}
