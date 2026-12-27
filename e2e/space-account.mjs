// Isolated contract test: real Space binary + two Socket.IO clients + local Registry/RPC fixtures.
// Run from the umbrella: node ekza-rust-server/e2e/space-account.mjs
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdtemp, rm, readFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createRequire } from 'node:module';
const require = createRequire(new URL('../../core/package.json', import.meta.url));
const { io } = require('socket.io-client');
const root = fileURLToPath(new URL('../../', import.meta.url));
const pause = ms => new Promise(r => setTimeout(r, ms));
const temp = await mkdtemp(join(tmpdir(), 'ekza-space-e2e-'));
const sockets = [];
let child;
let configKey;
let outage = false, empty = false, revoked = false;
let registry;
const bytes = await readFile(join(root,'ekza-registry/deploy/runtime/passport-roundtrip/robert-source.vrm')).catch(() => {
  // Transport/integrity tests do not require a private local asset. --serve visual
  // verification uses Robert when present; this minimal envelope is not a renderer fixture.
  const value=Buffer.alloc(20);value.writeUInt32LE(0x46546c67,0);value.writeUInt32LE(2,4);value.writeUInt32LE(20,8);return value;
});
const sha = createHash('sha256').update(bytes).digest('hex');
const token = 'space-session-token-'.repeat(4);
const id = 'ekza:avatar:11111111-1111-4111-8111-111111111111';
const revisionId = '22222222-2222-4222-8222-222222222222';
const account = {id:'33333333-3333-4333-8333-333333333333',username:'SpacePlayer'};
let avatar, savedAvatar = null;
const mock = createServer(async (req,res) => {
  res.setHeader('Access-Control-Allow-Origin','*');
  let raw=''; for await (const chunk of req) raw += chunk;
  const body = raw ? JSON.parse(raw) : {};
  const reply = (value,status=200) => { res.writeHead(status,{'Content-Type':'application/json'}); res.end(JSON.stringify(value)); };
  if (req.url === '/rpc') {
    configKey ??= body.params?.[0];
    const data=Buffer.alloc(144); data.writeUInt32LE(1,136);
    return reply({jsonrpc:'2.0',id:body.id,result:{value:body.params?.[0]===configKey ? {data:[data.toString('base64'),'base64']} : null}});
  }
  if (req.url.startsWith('/v1/studio/assets/')) { res.writeHead(200,{'Content-Type':'model/gltf-binary','Content-Length':bytes.length}); return res.end(bytes); }
  if (req.url.startsWith('/v2/avatars')) return outage ? reply({},503) : reply({schema:'ekza.avatar.catalog.v2',count:empty?0:1,items:empty?[]:[avatar]});
  if (req.url === '/v1/account/device') {
    assert.equal(body.scope,'space-session'); assert.equal(body.projectId,'ekza-space');
    return reply({deviceCode:'d'.repeat(48),userCode:'ABCDEFGH',verificationUrl:`${registry}/confirm`,expiresAt:new Date(Date.now()+600000).toISOString(),interval:3});
  }
  if (req.url === '/v1/account/device/poll') return reply({status:'approved',scope:'space-session',projectId:'ekza-space',accessToken:token,expiresAt:new Date(Date.now()+600000).toISOString()});
  if (req.url === '/v1/account/session') {
    if (req.headers.authorization!==`Bearer ${token}` || revoked) return reply({},401);
    return reply({projectId:'ekza-space',expiresAt:new Date(Date.now()+600000).toISOString(),account});
  }
  if (req.url === '/v1/account/space/member-date') {
    assert.equal(req.headers.authorization,'Bearer '+token);
    return reply({registeredOn:'2026-04-14',email:'private'});
  }
  if (req.url === '/v1/account/library') return reply({account,schema:'ekza.account.library.v1',projectId:'ekza-space',items:[avatar]});
  if (req.url === '/v1/account/space/wardrobe') {
    assert.equal(req.headers.authorization,'Bearer '+token);
    assert.equal(body.accountId,account.id);
    if (body.action === 'save') savedAvatar = body.avatar;
    return reply({avatar:savedAvatar});
  }
  if (req.url === '/v1/account/space/worlds') {
    if (body.action === 'open') assert.equal(req.headers.authorization, undefined);
    else assert.equal(req.headers.authorization, 'Bearer ' + token);
    return reply({room:1,code:'oi1-1AAA'});
  }
  if (req.url === '/v1/account/space/trails') {
    if (body.action === 'open') {
      assert.equal(req.headers.authorization, undefined);
      return reply({room:1,code:'sky1-'+'A'.repeat(63)});
    }
    assert.equal(req.headers.authorization, 'Bearer ' + token);
    assert.equal(body.accountId,account.id);
    if (body.action === 'save') return reply({},409);
    assert.deepEqual(body,{action:'load',accountId:account.id,room:1});
    return reply({item:null});
  }
  if (req.url === '/confirm') { res.end('Test fixture: return to Space. Approval is simulated only in this isolated test.'); return; }
  reply({},404);
});
const listen = server => new Promise(r => server.listen(0,'127.0.0.1',()=>r(server.address().port)));
function event(s,name,match=()=>true,timeout=20000) {
  return new Promise((resolve,reject)=>{ const timer=setTimeout(()=>{s.off(name,listener);reject(new Error(`Timeout: ${name}`));},timeout); const listener=p=>{if(match(p)){clearTimeout(timer);s.off(name,listener);resolve(p);}}; s.on(name,listener); });
}
async function rpc(s,payload) {
  for(let n=0;n<4;n++) {
    const v = await new Promise((resolve,reject)=>s.timeout(20000).emit('ekza request',payload,(err,res)=>err?reject(err):resolve(res)));
    if(v.status!==429) return v;
    await pause(1100);
  }
  throw new Error('Unexpected persistent rate limit');
}
async function connect(url) { const s=io(url,{autoConnect:false,transports:['websocket'],forceNew:true}); sockets.push(s); const ready=event(s,'auth nonce'); s.connect(); await ready; return s; }
async function joinRoom(s) { const ready=event(s,'presence ready'); const clients=event(s,'existing clients'); s.emit('join-space',{roomId:'1',claimId:1}); await ready; return clients; }
try {
  registry=`http://127.0.0.1:${await listen(mock)}`;
  avatar={id,name:'Robert',access:'free',origin:{kind:'studio',revisionId},license:{text:'Test fixture',attribution:'Local verification'},renditions:[{platform:'universal',profile:'vrm-humanoid-v1',format:'vrm0',sha256:sha,sizeBytes:bytes.length,downloadUrl:`${registry}/v1/studio/assets/${sha}/rendition`}],projectSupport:[{projectId:'ekza-space',platform:'universal',profile:'vrm-humanoid-v1',status:'approved'}]};
  const probe=createServer();const port=await listen(probe);await new Promise(r=>probe.close(r));
  const url=`http://127.0.0.1:${port}`;
  child=spawn(join(root,'ekza-rust-server/target/debug/server'),[],{cwd:temp,env:{PATH:process.env.PATH,HOST:'127.0.0.1',PORT:String(port),LOG_LEVEL:'warn',DATA_DIR:join(temp,'rooms'),EKZA_REGISTRY_URL:registry,SOLANA_RPC_URL:`${registry}/rpc`,CORS_ALLOWED_ORIGINS:'http://127.0.0.1:7117',STATIC_DIR:join(temp,'static')}});
  let logs='';child.stderr.on('data',chunk=>{logs+=chunk;});
  let ready=false;
  for(let i=0;i<100;i++){try{ if((await fetch(`${url}/health`)).ok){ready=true;break;} }catch{} await pause(100);}
  assert.ok(ready,`Space did not start: ${logs}`);
  if (process.argv.includes('--serve')) { console.log(JSON.stringify({server:url,registry,solana:`${registry}/rpc`},null,2)); await new Promise(resolve=>{process.once('SIGINT',resolve);process.once('SIGTERM',resolve);}); }
  else {
    const observer=await connect(url); await joinRoom(observer);
    const player=await connect(url); await joinRoom(player);
    let latest;
    observer.on('new user',v=>{if(v.id===player.id){latest=v.userData;assert.ok(!JSON.stringify(v).includes(token));assert.ok(!JSON.stringify(v).includes(account.id));}});
    assert.equal((await rpc(player,{op:'session',token:'legacy-library-token'.repeat(4)})).status,401);
    assert.equal((await rpc(player,{op:'catalogue'})).data.items.length,1);
    const orbit = '/avatars/defaults/orbit.glb';
    const witch = '/avatars/defaults/witch.glb';
    const external = 'https://example.test/avatars/defaults/witch.glb';
    assert.equal((await rpc(observer,{op:'equip',id,revisionId,sha256:sha})).status,401);
    assert.equal((await rpc(observer,{op:'clear',avatar:external})).status,401);
    const guestLook = async avatar => {
      // An earlier rejected clear may still be in flight on the other socket.
      const packet = event(player,'new user',v=>v.id===observer.id && v.userData.nickname==='Guest 1010');
      observer.emit('set user data',{nickname:'Guest 1010',avatar,avatarHeightScale:2});
      return (await packet).userData;
    };
    assert.equal((await guestLook(witch)).avatar,witch);
    const blocked = await guestLook(external);
    assert.equal(blocked.avatar,orbit);
    assert.equal(blocked.avatarHeightScale,undefined);
    assert.equal((await guestLook(witch)).avatar,witch);
    const delayed = event(observer,'profile deferred');
    observer.emit('set user data',{nickname:'Guest 1010',avatar:orbit});
    const retryAfter = await delayed;
    assert.ok(retryAfter > 0 && retryAfter <= 10000);
    console.log('PASS guest built-ins, direct profile fallback, deferred profiles, clear and equip checks');
    const device=(await rpc(player,{op:'device'})).data;
    const grant=(await rpc(player,{op:'poll',deviceCode:device.deviceCode})).data;
    assert.equal((await rpc(player,{op:'session',token:grant.accessToken})).data.account.username,'SpacePlayer');
    const card = {op:'playerCard',target:player.id};
    assert.deepEqual((await rpc(player,{op:'playerCard',target:observer.id})).data,{member:false});
    const outsider=await connect(url);
    assert.equal((await rpc(outsider,card)).status,404);
    outsider.disconnect();
    const settings = {bio:"I play piano",showDate:true,showLibrary:true};
    const save = {op:"saveCard",accountId:account.id,settings};
    assert.equal((await rpc(observer,save)).status,401);
    assert.equal((await rpc(player,{...save,accountId:revisionId})).status,403);
    assert.equal((await rpc(player,{...save,settings:{...settings,bio:"a".repeat(241)}})).status,422);
    const hidden=(await rpc(observer,card)).data;
    assert.equal(hidden.avatars,null);
    assert.equal(hidden.registeredOn,null);
    assert.equal((await rpc(player,save)).ok,true);
    const shared=(await rpc(observer,card)).data;
    assert.deepEqual(shared,{member:true,username:account.username,...settings,registeredOn:"2026-04-14",avatars:[{id,name:"Robert"}]});
    assert.equal((await rpc(player,{...save,settings:{bio:"",showDate:false,showLibrary:false}})).ok,true);
    assert.deepEqual((await rpc(observer,card)).data,hidden);
    console.log("PASS same-room cards, owner-only settings, opt-in and withdrawal");
    assert.equal((await rpc(player,{op:'library'})).data.items[0].id,id);
    assert.equal((await rpc(player,{op:'equip',id,revisionId,sha256:'f'.repeat(64)})).status,409);
    const equipped=await rpc(player,{op:'equip',id,revisionId,sha256:sha}); assert.equal(equipped.ok,true);
    await pause(100); assert.equal(latest.avatar,equipped.data.networkAvatar); assert.equal(latest.nickname,'SpacePlayer');
    const descriptor=JSON.parse(latest.avatar.slice('ekza-v2:'.length));
    assert.equal(createHash('sha256').update(Buffer.from(await (await fetch(descriptor.downloadUrl)).arrayBuffer())).digest('hex'),descriptor.sha256);
    // Delayed guest profile messages cannot overwrite the server's admitted avatar or account name.
    player.emit('set user data',{nickname:'Forged',avatar:'/old-default.vrm'}); await pause(100);
    assert.equal(latest.avatar,equipped.data.networkAvatar); assert.equal(latest.nickname,'SpacePlayer');
    const access=event(player,'room access');player.emit('join-space',{roomId:'1',claimId:2});assert.equal((await access).canEdit,false);
    // A second socket cannot bypass equip by copying the public network descriptor.
    const impostor=await connect(url); await joinRoom(impostor);
    const wardrobe = (socket,operation) => rpc(socket,{op:'spaceWardrobe',operation});
    const look = {action:'load',accountId:account.id};
    assert.equal((await wardrobe(impostor,look)).status,401);
    assert.equal((await wardrobe(impostor,{...look,token})).status,400);
    assert.equal((await wardrobe(impostor,{...look,action:'save',avatar:external})).status,422);
    assert.equal((await wardrobe(player,{...look,accountId:revisionId})).status,401);
    assert.deepEqual((await wardrobe(player,{...look,action:'save',avatar:id})).data,{avatar:id});
    const trail = (socket,operation) => rpc(socket,{op:'spaceTrail',operation});
    const load = {action:'load',accountId:account.id,room:1};
    assert.equal((await trail(impostor,load)).status,401);
    assert.equal((await trail(impostor,{...load,token})).status,400);
    assert.equal((await trail(player,{...load,accountId:revisionId})).status,401);
    assert.deepEqual((await trail(player,load)).data,{item:null});
    assert.equal((await trail(player,{...load,action:'save',revision:0,code:'sky1-'+'A'.repeat(63)})).status,409);
    assert.equal((await trail(impostor,{action:'open',shareId:revisionId})).data.room,1);
    console.log('PASS private trail identity, guest link and revision conflict');
    const world = (socket,operation) => rpc(socket,{op:'spaceWorld',operation});
    assert.equal((await world(impostor,load)).status,401);
    assert.equal((await world(player,{...load,room:4})).status,422);
    assert.equal((await world(player,{...load,action:'save',revision:0,code:'oi1-2ABC'})).status,422);
    assert.equal((await world(player,load)).data.code,'oi1-1AAA');
    assert.equal((await world(impostor,{action:'open',shareId:revisionId})).data.code,'oi1-1AAA');
    console.log('PASS Orbit Isles validation and identity isolation');
    const forged=event(observer,'new user',v=>v.id===impostor.id);
    impostor.emit('set user data',{nickname:'Copy',avatar:equipped.data.networkAvatar}); assert.equal((await forged).userData.avatar,orbit);
    // Reconnect requires reauthentication, then restores the exact selected release.
    player.disconnect(); const connected=event(player,'auth nonce');player.connect();await connected;
    assert.equal((await rpc(player,{op:'library'})).status,401);
    assert.equal((await rpc(player,{op:'session',token})).ok,true); await joinRoom(player);
    assert.equal((await rpc(player,{op:'equip',id,revisionId,sha256:sha})).ok,true);
    assert.deepEqual((await wardrobe(player,look)).data,{avatar:id});
    console.log('PASS private wardrobe restoration over a new session');
    console.log('PASS device/session/library, two-player verified avatar, spoof rejection, reconnect and no room-edit privilege');
    outage=true;
    await pause(62000); // Covers the real periodic refresh, without accelerating production timers.
    assert.equal((await rpc(player,{op:'catalogue'})).status,503);
    assert.equal(latest.avatar,equipped.data.networkAvatar,'outage removed an already equipped avatar');
    console.log('PASS Registry outage preserves the active avatar');
    outage=false;empty=true;
    assert.equal((await rpc(player,{op:'catalogue'})).data.items.length,0);
    const revokedAvatar=event(player,'ekza revoked',v=>v.kind==='avatar',65000);await revokedAvatar;
    await pause(100);assert.equal(latest.avatar,orbit);
    revoked=true;
    assert.equal((await rpc(player,{op:'library'})).status,401);await pause(100);assert.equal(latest.nickname,'Guest');
    assert.equal((await rpc(player,{op:'session',token})).status,401);
    console.log('PASS healthy withdrawal and account revocation clear identity/avatar');
  }
} finally {
  for(const s of sockets)s.disconnect();
  if(child && child.exitCode===null){child.kill('SIGTERM');await new Promise(r=>child.once('exit',r));}
  await new Promise(r=>mock.close(r));
  await rm(temp,{recursive:true,force:true});
}
